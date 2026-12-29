use qwea_wire::Provider;
use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::LedgerError;
use crate::ledger::open_database;
use jiff::Timestamp;
use rusqlite::{Connection, OpenFlags, OptionalExtension as _, TransactionBehavior, params};
use secrecy::{ExposeSecret as _, SecretString};

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// OAuth access/refresh token pair and its expiry.
#[derive(Clone)]
pub struct OAuthTokens {
    /// Provider partition.
    pub provider: Provider,
    /// Optional routing metadata.
    pub account_id: Option<String>,
    /// Bearer token.
    pub access_token: SecretString,
    refresh_token: SecretString,
    expires_at: Timestamp,
}

impl fmt::Debug for OAuthTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthTokens")
            .field("access_token", &"[redacted]")
            .field("refresh_token", &"[redacted]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

impl OAuthTokens {
    /// Pair from explicit parts.
    #[must_use]
    pub fn new(
        access_token: SecretString,
        refresh_token: SecretString,
        expires_at: Timestamp,
    ) -> Self {
        Self {
            provider: Provider::Anthropic,
            account_id: None,
            access_token,
            refresh_token,
            expires_at,
        }
    }

    /// The access token.
    #[must_use]
    pub fn access_token(&self) -> &str {
        self.access_token.expose_secret()
    }

    /// The refresh token.
    #[must_use]
    pub fn refresh_token(&self) -> &str {
        self.refresh_token.expose_secret()
    }

    /// Server-reported expiry.
    #[must_use]
    pub fn expires_at(&self) -> Timestamp {
        self.expires_at
    }
}

/// SQLite-backed store of OAuth credentials, keyed by account label.
#[derive(Clone, Debug)]
pub struct OAuthStore {
    path: Arc<Path>,
}

impl OAuthStore {
    /// Open the database at `path` and apply schema migrations.
    ///
    /// # Errors
    /// [`LedgerError`] on directory/file/schema failure.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, LedgerError> {
        let path = path.as_ref();
        open_database(path)?;
        Ok(Self {
            path: Arc::from(path),
        })
    }

    pub(crate) fn from_path(path: Arc<Path>) -> Self {
        Self { path }
    }

    /// Load the credential for `label`, or `None` when absent.
    ///
    /// # Errors
    /// [`LedgerError`] on database failure or a malformed stored timestamp.
    pub fn load(&self, label: &str) -> Result<Option<OAuthTokens>, LedgerError> {
        let conn = Connection::open_with_flags(
            &*self.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        let row = conn
            .query_row(
                "SELECT access_token, refresh_token, expires_at,provider,account_id FROM oauth_credentials WHERE label = ?1",
                params![label],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,r.get::<_,String>(3)?,r.get::<_,Option<String>>(4)?,
                    ))
                },
            )
            .optional()?;
        row.map(|(access, refresh, expires_at, provider, account_id)| {
            let expires_at = Timestamp::from_second(expires_at).map_err(|e| {
                LedgerError::OAuth(format!("account `{label}`: invalid expires_at: {e}"))
            })?;
            let mut tokens = OAuthTokens::new(
                SecretString::from(access),
                SecretString::from(refresh),
                expires_at,
            );
            tokens.provider = provider
                .parse()
                .map_err(|_| LedgerError::OAuth("invalid provider".into()))?;
            if tokens.access_token().trim().is_empty()
                || tokens.refresh_token().trim().is_empty()
                || !matches!(
                    (tokens.provider, account_id.as_deref()),
                    (Provider::Anthropic, None)
                ) && !(tokens.provider == Provider::ChatGpt
                    && account_id.as_ref().is_some_and(|id| !id.trim().is_empty()))
            {
                return Err(LedgerError::OAuth("invalid stored subscription".into()));
            }
            tokens.account_id = account_id;
            Ok(tokens)
        })
        .transpose()
    }

    /// Atomically write the token pair for `label`.
    ///
    /// # Errors
    /// [`LedgerError`] on database failure.
    pub fn save(&self, label: &str, tokens: &OAuthTokens) -> Result<(), LedgerError> {
        let mut conn = Connection::open(&*self.path)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO oauth_credentials (label, access_token, refresh_token, expires_at,provider,account_id)
             VALUES (?1, ?2, ?3, ?4,?5,?6)
             ON CONFLICT(label) DO UPDATE SET
                access_token = excluded.access_token,
                refresh_token = excluded.refresh_token,
                expires_at = excluded.expires_at,provider=excluded.provider,account_id=excluded.account_id",
            params![
                label,
                tokens.access_token.expose_secret(),
                tokens.refresh_token.expose_secret(),
                tokens.expires_at.as_second(),tokens.provider.as_str(),tokens.account_id,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Delete the credential for `label`; returns whether a row existed.
    ///
    /// # Errors
    /// [`LedgerError`] on database failure.
    pub fn delete(&self, label: &str) -> Result<bool, LedgerError> {
        let conn = Connection::open(&*self.path)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        Ok(conn.execute(
            "DELETE FROM oauth_credentials WHERE label = ?1",
            params![label],
        )? > 0)
    }

    /// Path of the database file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}
