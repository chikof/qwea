use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use qwea_wire::TokenCounts;
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;

use crate::{Backend, GroupBy, LedgerError, Nanodollars, UsageRecord, UsageRow};

const QUEUE_CAPACITY: usize = 4096;
const BATCH_MAX: usize = 256;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Ordered schema migrations; `PRAGMA user_version` holds how many have been applied.
const MIGRATIONS: &[&str] = &[MIGRATION_V1, MIGRATION_V2, MIGRATION_V3, MIGRATION_V4];
const MIGRATION_V4: &str = "ALTER TABLE oauth_credentials ADD COLUMN provider TEXT NOT NULL DEFAULT 'anthropic'; ALTER TABLE oauth_credentials ADD COLUMN account_id TEXT;";

const MIGRATION_V1: &str = "
CREATE TABLE usage (
    ts_ms INTEGER NOT NULL,
    client TEXT NOT NULL,
    account TEXT NOT NULL,
    model TEXT NOT NULL,
    status INTEGER NOT NULL,
    stream INTEGER NOT NULL,
    attempts INTEGER NOT NULL,
    input_tokens INTEGER NOT NULL,
    cache_write_5m INTEGER NOT NULL,
    cache_write_1h INTEGER NOT NULL,
    cache_read INTEGER NOT NULL,
    output_tokens INTEGER NOT NULL,
    cost_nusd INTEGER NOT NULL,
    priced INTEGER NOT NULL,
    energy_uwh INTEGER NOT NULL,
    water_ul INTEGER NOT NULL,
    latency_ms INTEGER NOT NULL,
    ttfb_ms INTEGER NOT NULL,
    request_id TEXT
);
CREATE INDEX usage_ts_ms ON usage (ts_ms);
";

/// Rows from before v2 all came from pooled API keys.
const MIGRATION_V2: &str = "ALTER TABLE usage ADD COLUMN backend TEXT NOT NULL DEFAULT 'api';";

/// Stored Anthropic OAuth credentials for pooled accounts (v3).
const MIGRATION_V3: &str = "
CREATE TABLE oauth_credentials (
    label TEXT PRIMARY KEY,
    access_token TEXT NOT NULL,
    refresh_token TEXT NOT NULL,
    expires_at INTEGER NOT NULL
);
";

const INSERT: &str = "INSERT INTO usage (
    ts_ms, client, account, model, status, stream, attempts,
    input_tokens, cache_write_5m, cache_write_1h, cache_read, output_tokens,
    cost_nusd, priced, energy_uwh, water_ul, latency_ms, ttfb_ms, request_id, backend
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)";

/// SQLite stores signed 64-bit integers; counters above `i64::MAX` are not reachable in practice.
fn to_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn to_u64(v: i64) -> u64 {
    u64::try_from(v).unwrap_or(0)
}

/// Handle for recording and querying usage. Cheap to clone.
///
/// Recording never blocks: records are queued to a dedicated writer thread
/// (see [`LedgerWriter::run`]).
#[derive(Clone, Debug)]
pub struct Ledger {
    tx: mpsc::Sender<UsageRecord>,
    path: Arc<Path>,
    /// Records dropped on a full queue since the writer last reported them.
    dropped: Arc<AtomicU64>,
}

/// Owns the write connection and the receiving end of the queue.
///
/// Spawn [`LedgerWriter::run`] on a dedicated `std::thread`.
#[derive(Debug)]
pub struct LedgerWriter {
    conn: Connection,
    rx: mpsc::Receiver<UsageRecord>,
    dropped: Arc<AtomicU64>,
}

pub(crate) fn open_database(path: &Path) -> Result<Connection, LedgerError> {
    let io = |source| LedgerError::Io {
        path: path.to_owned(),
        source,
    };
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).map_err(io)?;
    }
    // SQLite derives journal permissions from the database. Older usage-only ledgers may
    // already exist with a permissive mode and an active WAL when an account logs in.
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

        if let Err(e) = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
        {
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(io(e));
            }
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(io)?;
        }
        for suffix in ["-wal", "-shm"] {
            let mut sidecar = path.as_os_str().to_owned();
            sidecar.push(suffix);
            if let Err(e) =
                std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(0o600))
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(io(e));
            }
        }
    }
    let mut conn = Connection::open(path)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    migrate(&mut conn)?;
    Ok(conn)
}

impl Ledger {
    /// Opens (creating if needed) the database at `path`, migrates it, and returns the queueing
    /// handle plus the writer to run on its own thread.
    ///
    /// # Errors
    /// Fails when the directory cannot be created or the database cannot be opened or migrated.
    pub fn open(path: &Path) -> Result<(Self, LedgerWriter), LedgerError> {
        Self::open_with_capacity(path, QUEUE_CAPACITY)
    }

    pub(crate) fn open_with_capacity(
        path: &Path,
        capacity: usize,
    ) -> Result<(Self, LedgerWriter), LedgerError> {
        let conn = open_database(path)?;
        let (tx, rx) = mpsc::channel(capacity);
        let dropped = Arc::new(AtomicU64::new(0));
        Ok((
            Self {
                tx,
                path: Arc::from(path),
                dropped: Arc::clone(&dropped),
            },
            LedgerWriter { conn, rx, dropped },
        ))
    }

    /// Store for OAuth credentials in the same database file.
    #[must_use]
    pub fn oauth_store(&self) -> crate::OAuthStore {
        crate::OAuthStore::from_path(Arc::clone(&self.path))
    }

    /// Queues `r` for writing. Never blocks: when the queue is full the record is dropped and
    /// counted (the writer logs the count after its next batch); when the writer is gone the
    /// record is dropped with a warning.
    pub fn record(&self, r: UsageRecord) {
        match self.tx.try_send(r) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Closed(r)) => {
                tracing::warn!(account = %r.account, model = %r.model, "ledger writer stopped, dropping usage record");
            }
        }
    }

    /// Aggregates all records with `ts_ms >= since_ms`, ordered by group key.
    ///
    /// Blocking: opens a short-lived read connection (WAL allows reading while the writer
    /// writes). Async callers should use `spawn_blocking`.
    ///
    /// # Errors
    /// Fails when the database cannot be opened or queried.
    pub fn usage(&self, since_ms: i64, group_by: GroupBy) -> Result<Vec<UsageRow>, LedgerError> {
        // The key expression is chosen here, never taken from caller text.
        let key = match group_by {
            GroupBy::Model => "model",
            GroupBy::Account => "account",
            GroupBy::Client => "client",
            GroupBy::Day => "strftime('%Y-%m-%d', ts_ms / 1000, 'unixepoch')",
            GroupBy::Backend => "backend",
        };
        // Subscription (claude-cli) usage is list-price value, never added to API spend; every
        // other backend (pooled API-key accounts) is spend.
        let cli = Backend::ClaudeCli.as_str();
        let sql = format!(
            "SELECT {key} AS k, COUNT(*), SUM(status >= 400),
                    SUM(input_tokens), SUM(cache_write_5m), SUM(cache_write_1h),
                    SUM(cache_read), SUM(output_tokens),
                    SUM(CASE WHEN backend != '{cli}' THEN cost_nusd ELSE 0 END),
                    SUM(priced = 0), SUM(energy_uwh), SUM(water_ul),
                    SUM(CASE WHEN backend = '{cli}' THEN cost_nusd ELSE 0 END)
             FROM usage WHERE ts_ms >= ?1 GROUP BY k ORDER BY k"
        );
        let conn = Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![since_ms], |row| {
            let n = |i| row.get::<_, i64>(i).map(to_u64);
            Ok(UsageRow {
                key: row.get(0)?,
                requests: n(1)?,
                errors: n(2)?,
                counts: TokenCounts {
                    input: n(3)?,
                    cache_write_5m: n(4)?,
                    cache_write_1h: n(5)?,
                    cache_read: n(6)?,
                    output: n(7)?,
                },
                cost: Nanodollars(n(8)?),
                value: Nanodollars(n(12)?),
                unpriced_requests: n(9)?,
                energy_uwh: n(10)?,
                water_ul: n(11)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Flushes and stops the writer: drops this handle's sender, then joins `writer_handle`.
    ///
    /// Every other clone of this `Ledger` must be dropped first, otherwise the writer keeps
    /// waiting for records and this call blocks.
    ///
    /// # Errors
    /// Fails when the writer thread panicked.
    pub fn close(self, writer_handle: JoinHandle<()>) -> Result<(), LedgerError> {
        drop(self);
        writer_handle
            .join()
            .map_err(|_| LedgerError::WriterPanicked)
    }
}

impl LedgerWriter {
    /// Writes queued records until every [`Ledger`] sender is dropped and the queue is drained.
    ///
    /// Takes up to 256 queued records per transaction. A failed batch is logged and discarded.
    /// After each batch, records dropped on a full queue since the last report are logged once.
    /// Must run on a plain thread, not inside an async runtime.
    pub fn run(mut self) {
        let mut batch = Vec::with_capacity(BATCH_MAX);
        while self.rx.blocking_recv_many(&mut batch, BATCH_MAX) > 0 {
            if let Err(error) = write_batch(&mut self.conn, &batch) {
                tracing::error!(%error, lost = batch.len(), "ledger write failed");
            }
            batch.clear();
            self.report_dropped();
        }
    }

    fn report_dropped(&self) {
        let dropped = self.dropped.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            tracing::warn!(dropped, "ledger queue was full, dropped usage records");
        }
    }
}

pub(crate) fn migrate(conn: &mut Connection) -> Result<(), LedgerError> {
    // IMMEDIATE takes the write lock up front, so concurrent opens wait on `busy_timeout`
    // and the loser sees the winner's `user_version` instead of re-running a migration.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let found: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let supported = i64::try_from(MIGRATIONS.len()).unwrap_or(i64::MAX);
    if found > supported {
        return Err(LedgerError::SchemaTooNew { found, supported });
    }
    for sql in &MIGRATIONS[usize::try_from(found).unwrap_or(0)..] {
        tx.execute_batch(sql)?;
    }
    tx.pragma_update(None, "user_version", supported)?;
    tx.commit()?;
    Ok(())
}

fn write_batch(conn: &mut Connection, batch: &[UsageRecord]) -> Result<(), rusqlite::Error> {
    let tx = conn.transaction()?;
    {
        let mut stmt = tx.prepare_cached(INSERT)?;
        for r in batch {
            stmt.execute(params![
                r.ts_ms,
                r.client,
                r.account,
                r.model,
                r.status,
                r.stream,
                r.attempts,
                to_i64(r.counts.input),
                to_i64(r.counts.cache_write_5m),
                to_i64(r.counts.cache_write_1h),
                to_i64(r.counts.cache_read),
                to_i64(r.counts.output),
                to_i64(r.cost.0),
                r.priced,
                to_i64(r.energy_uwh),
                to_i64(r.water_ul),
                to_i64(r.latency_ms),
                to_i64(r.ttfb_ms),
                r.request_id,
                r.backend.as_str(),
            ])?;
        }
    }
    tx.commit()
}

#[cfg(test)]
mod test {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, Instant};

    use qwea_wire::TokenCounts;

    use super::{Ledger, MIGRATION_V1, MIGRATIONS};
    use crate::{Backend, GroupBy, Nanodollars, UsageRecord};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "qwea-ledger-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).expect("mkdir");
            Self(dir)
        }

        fn db(&self) -> PathBuf {
            self.0.join("ledger.db")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn migrates_claude_subscription() {
        let dir = TempDir::new();
        let db = rusqlite::Connection::open(dir.db()).expect("db");
        for sql in &MIGRATIONS[..3] {
            db.execute_batch(sql).expect("schema");
        }
        db.execute_batch("PRAGMA user_version=3; INSERT INTO oauth_credentials(label,access_token,refresh_token,expires_at) VALUES ('a','access','refresh',100);").expect("seed");
        let store = crate::OAuthStore::open(dir.db()).expect("upgrade");
        let row = store.load("a").expect("load").expect("row");
        assert_eq!(row.provider, qwea_wire::Provider::Anthropic);
        assert_eq!(row.access_token(), "access");
        assert!(row.account_id.is_none());
    }
    fn rec(
        ts_ms: i64,
        account: &str,
        model: &str,
        status: u16,
        input: u64,
        priced: bool,
    ) -> UsageRecord {
        UsageRecord {
            ts_ms,
            client: "laptop".into(),
            account: account.into(),
            model: model.into(),
            status,
            stream: false,
            attempts: 1,
            backend: Backend::Api,
            counts: TokenCounts {
                input,
                cache_write_5m: 1,
                cache_write_1h: 2,
                cache_read: 3,
                output: 10,
            },
            cost: Nanodollars(input * 1000),
            priced,
            energy_uwh: 7,
            water_ul: 5,
            latency_ms: 100,
            ttfb_ms: 20,
            request_id: Some("req_1".into()),
        }
    }

    #[test]
    fn round_trip_groups_and_sums() {
        let dir = TempDir::new();
        let (ledger, writer) = Ledger::open(&dir.db()).expect("open");
        let handle = std::thread::spawn(move || writer.run());
        // 86_400_000 ms = 1970-01-02.
        ledger.record(rec(1_000, "a", "claude-opus-5-5", 200, 100, true));
        ledger.record(rec(86_400_000, "b", "claude-opus-5-5", 429, 50, true));
        ledger.record(rec(86_400_001, "a", "mystery", 200, 7, false));
        ledger.close(handle).expect("close flushes");
        let (reader, _w) = Ledger::open(&dir.db()).expect("reopen");

        let by_model = reader.usage(0, GroupBy::Model).expect("usage");
        assert_eq!(by_model.len(), 2);
        let (opus, mystery) = (&by_model[0], &by_model[1]);
        assert_eq!(opus.key, "claude-opus-5-5");
        assert_eq!(mystery.key, "mystery");
        assert_eq!(mystery.unpriced_requests, 1);
        assert_eq!(opus.requests, 2);
        assert_eq!(opus.errors, 1);
        assert_eq!(
            opus.counts,
            TokenCounts {
                input: 150,
                cache_write_5m: 2,
                cache_write_1h: 4,
                cache_read: 6,
                output: 20,
            }
        );
        assert_eq!(opus.cost, Nanodollars(150_000));
        assert_eq!(opus.unpriced_requests, 0);
        assert_eq!((opus.energy_uwh, opus.water_ul), (14, 10));

        let by_account = reader.usage(0, GroupBy::Account).expect("usage");
        assert_eq!(
            by_account
                .iter()
                .map(|r| (r.key.as_str(), r.requests))
                .collect::<Vec<_>>(),
            [("a", 2), ("b", 1)]
        );
        let by_day = reader.usage(0, GroupBy::Day).expect("usage");
        assert_eq!(
            by_day
                .iter()
                .map(|r| (r.key.as_str(), r.requests))
                .collect::<Vec<_>>(),
            [("1970-01-01", 1), ("1970-01-02", 2)]
        );
        let by_client = reader.usage(0, GroupBy::Client).expect("usage");
        assert_eq!(by_client.len(), 1);
        assert_eq!(by_client[0].requests, 3);
        // `since` is inclusive.
        assert_eq!(
            reader.usage(86_400_000, GroupBy::Client).expect("usage")[0].requests,
            2
        );
        assert!(
            reader
                .usage(86_400_002, GroupBy::Client)
                .expect("usage")
                .is_empty()
        );
    }

    #[test]
    fn full_queue_drops_without_blocking() {
        let dir = TempDir::new();
        let (ledger, writer) = Ledger::open_with_capacity(&dir.db(), 1).expect("open");
        // Writer not running yet, so the capacity-1 queue fills at once.
        let start = Instant::now();
        ledger.record(rec(1, "a", "m", 200, 1, true));
        ledger.record(rec(2, "a", "m", 200, 1, true));
        ledger.record(rec(3, "a", "m", 200, 1, true));
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(ledger.dropped.load(Ordering::Relaxed), 2);

        let dropped = Arc::clone(&ledger.dropped);
        let handle = std::thread::spawn(move || writer.run());
        ledger.close(handle).expect("close");
        assert_eq!(
            dropped.load(Ordering::Relaxed),
            0,
            "writer reported the drops"
        );
        let (reader, _w) = Ledger::open(&dir.db()).expect("reopen");
        let rows = reader.usage(0, GroupBy::Account).expect("usage");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].requests, 1, "only the first record fit");
    }

    #[test]
    fn large_burst_spans_several_batches() {
        let dir = TempDir::new();
        let (ledger, writer) = Ledger::open(&dir.db()).expect("open");
        for i in 0..700 {
            ledger.record(rec(i, "a", "m", 200, 1, true));
        }
        let handle = std::thread::spawn(move || writer.run());
        ledger.close(handle).expect("close");
        let (reader, _w) = Ledger::open(&dir.db()).expect("reopen");
        assert_eq!(
            reader.usage(0, GroupBy::Account).expect("usage")[0].requests,
            700
        );
    }

    #[test]
    fn reopen_keeps_rows_and_migration_is_idempotent() {
        let dir = TempDir::new();
        let (ledger, writer) = Ledger::open(&dir.db()).expect("open");
        let handle = std::thread::spawn(move || writer.run());
        ledger.record(rec(1, "a", "m", 200, 1, true));
        ledger.close(handle).expect("close");
        let (reader, _w) = Ledger::open(&dir.db()).expect("reopen");
        assert_eq!(
            reader.usage(0, GroupBy::Model).expect("usage")[0].requests,
            1
        );
    }

    #[test]
    fn concurrent_opens_of_unmigrated_db_all_migrate() {
        for _ in 0..20 {
            let dir = TempDir::new();
            let db = dir.db();
            // Empty WAL database: the opens below race only on migration.
            rusqlite::Connection::open(&db)
                .and_then(|c| c.pragma_update(None, "journal_mode", "WAL"))
                .expect("create");
            let barrier = std::sync::Barrier::new(8);
            std::thread::scope(|s| {
                let opens: Vec<_> = (0..8)
                    .map(|_| {
                        s.spawn(|| {
                            barrier.wait();
                            Ledger::open(&db).map(drop)
                        })
                    })
                    .collect();
                for open in opens {
                    open.join().expect("no panic").expect("open");
                }
            });
        }
    }

    #[test]
    fn group_by_model_plans_on_ts_ms_index() {
        let dir = TempDir::new();
        let (_ledger, writer) = Ledger::open(&dir.db()).expect("open");
        let plan: Vec<String> = writer
            .conn
            .prepare(
                "EXPLAIN QUERY PLAN SELECT model AS k, COUNT(*) FROM usage \
                 WHERE ts_ms >= ?1 GROUP BY k ORDER BY k",
            )
            .expect("prepare")
            .query_map([0_i64], |row| row.get(3))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows");
        assert!(
            plan.iter().any(|step| step.contains("usage_ts_ms")),
            "{plan:?}"
        );
    }

    #[test]
    fn v1_database_migrates_and_keeps_rows_as_api() {
        let dir = TempDir::new();
        let db = dir.db();
        let conn = rusqlite::Connection::open(&db).expect("create");
        conn.execute_batch(MIGRATION_V1).expect("v1 schema");
        conn.pragma_update(None, "user_version", 1)
            .expect("version");
        conn.execute(
            "INSERT INTO usage VALUES (5, 'laptop', 'a', 'm', 200, 0, 1, 1, 0, 0, 0, 2, \
             4000, 1, 0, 0, 10, 5, NULL)",
            [],
        )
        .expect("v1 row");
        drop(conn);

        let (reader, writer) = Ledger::open(&db).expect("migrate");
        let version: i64 = writer
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .expect("version");
        assert_eq!(version, i64::try_from(MIGRATIONS.len()).expect("fits"));
        let rows = reader.usage(0, GroupBy::Backend).expect("usage");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].key, "api");
        assert_eq!(rows[0].requests, 1);
        assert_eq!(rows[0].cost, Nanodollars(4000));
        assert_eq!(rows[0].value, Nanodollars(0));
    }

    #[test]
    fn claude_cli_cost_is_value_not_spend() {
        let dir = TempDir::new();
        let (ledger, writer) = Ledger::open(&dir.db()).expect("open");
        let handle = std::thread::spawn(move || writer.run());
        ledger.record(rec(1, "a", "m", 200, 100, true));
        let openai = UsageRecord {
            backend: Backend::OpenAi,
            ..rec(1, "o", "m", 200, 40, true)
        };
        ledger.record(openai);
        let cli = |input| UsageRecord {
            account: "-".into(),
            backend: Backend::ClaudeCli,
            ..rec(2, "a", "m", 200, input, true)
        };
        ledger.record(cli(30));
        ledger.record(cli(20));
        ledger.close(handle).expect("close");
        let (reader, _w) = Ledger::open(&dir.db()).expect("reopen");

        let by_model = reader.usage(0, GroupBy::Model).expect("usage");
        assert_eq!(by_model.len(), 1);
        assert_eq!(by_model[0].requests, 4);
        assert_eq!(
            by_model[0].cost,
            Nanodollars(140_000),
            "api and openai are spend"
        );
        assert_eq!(by_model[0].value, Nanodollars(50_000));

        let by_backend = reader.usage(0, GroupBy::Backend).expect("usage");
        let split: Vec<_> = by_backend
            .iter()
            .map(|r| (r.key.as_str(), r.requests, r.cost, r.value))
            .collect();
        assert_eq!(
            split,
            [
                ("api", 1, Nanodollars(100_000), Nanodollars(0)),
                ("claude-cli", 2, Nanodollars(0), Nanodollars(50_000)),
                ("openai", 1, Nanodollars(40_000), Nanodollars(0)),
            ]
        );
    }
}
