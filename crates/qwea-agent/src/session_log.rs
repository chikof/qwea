use std::fs::{DirBuilder, File, OpenOptions, TryLockError};
use std::io::{self, BufRead as _, BufReader, Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, FileExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};

use crate::agent_error::AgentError;
use crate::content_block::{ContentBlock, Message, Role, forget_reasoning};
use crate::event::Event;

/// Append-only JSONL record of a conversation: one [`Message`] per line, so that
/// `qwea agent --resume <id>` can continue it, and between them one event per line for
/// whoever studies the session.
#[derive(Debug)]
pub struct SessionLog {
    id: Box<str>,
    /// Directory next to the log for the session's full command outputs.
    outputs: PathBuf,
    file: File,
    torn: bool,
    /// The model that wrote the last answers; `None` when the log does not say.
    model: Option<Box<str>>,
}

/// What a list of sessions shows of one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionInfo {
    /// Its id, for [`SessionLog::open`].
    pub id: Box<str>,
    /// The first message of the user, on one line and cut.
    pub title: Box<str>,
    /// The model it began with.
    pub model: Box<str>,
    /// Where it began; `None` in sessions from before that was logged.
    pub cwd: Option<PathBuf>,
    /// When something was last added.
    pub modified: SystemTime,
}

/// A sub-agent of an earlier turn, as the log of its parent knows it.
#[derive(Debug, Deserialize)]
pub(crate) struct PastAgent {
    pub(crate) worker: u32,
    pub(crate) title: Box<str>,
    pub(crate) task: Box<str>,
    pub(crate) model: Box<str>,
    pub(crate) window: Option<u64>,
    /// `None`: it still waited for a slot.
    #[serde(skip)]
    pub(crate) run: Option<PastRun>,
    /// `None`: it was interrupted.
    #[serde(skip)]
    pub(crate) end: Option<PastEnd>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct PastRun {
    worker: u32,
    pub(crate) session: Option<Box<str>>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct PastEnd {
    worker: u32,
    pub(crate) ms: u64,
    pub(crate) context: u64,
    pub(crate) error: Option<Box<str>>,
}

/// Bytes read of a session to describe it.
const HEAD: u64 = 1024 * 1024;
/// Words of a title.
const TITLE: usize = 40;
/// Characters of a title, for text without spaces.
const TITLE_CHARS: usize = 200;

/// Two programs that add to one session would mix two conversations. A file system without locks
/// is no reason to refuse.
fn lock(file: &File) -> Result<(), AgentError> {
    // A program that is being started holds all open files for a moment.
    for _ in 0..10 {
        match file.try_lock() {
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(50)),
            Ok(()) | Err(TryLockError::Error(_)) => return Ok(()),
        }
    }
    Err(AgentError::Session("it is open in another qwea".into()))
}

fn describe(dir: &Path, id: &str) -> Option<SessionInfo> {
    #[derive(Deserialize)]
    struct Line {
        event: Option<Box<str>>,
        model: Option<Box<str>>,
        cwd: Option<PathBuf>,
    }
    let file = File::open(dir.join(format!("{id}.jsonl"))).ok()?;
    let modified = file.metadata().ok()?.modified().ok()?;
    let mut reader = BufReader::new(file.take(HEAD));
    let (mut model, mut cwd) = (Box::default(), None);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line).ok()? == 0 {
            return None;
        }
        let Ok(l) = serde_json::from_slice::<Line>(&line) else {
            if reader.get_ref().limit() > 0 {
                continue;
            }
            // Longer than what is read of it.
            return Some(SessionInfo {
                id: id.into(),
                title: "(a very long message)".into(),
                model,
                cwd,
                modified,
            });
        };
        if l.event.as_deref() == Some("config") {
            model = l.model.unwrap_or_default();
            cwd = l.cwd;
        }
        if l.event.is_some() {
            continue;
        }
        let m = serde_json::from_slice::<Message>(&line).ok()?;
        let text = m.content.iter().find_map(|b| match b {
            ContentBlock::Text { text } if m.role == Role::User => Some(text),
            _ => None,
        });
        let words = text.map_or("(an image)", |t| t).split_whitespace();
        let title = words.take(TITLE).collect::<Vec<_>>().join(" ");
        let title: String = title.chars().take(TITLE_CHARS).collect();
        return Some(SessionInfo {
            id: id.into(),
            title: title.into(),
            model,
            cwd,
            modified,
        });
    }
}

pub(crate) fn valid_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Apply one line to the conversation. Events change nothing, also those of a kind this version
/// does not know, except a compaction, which holds the whole conversation from there on.
///
/// The reasoning in an answer is dropped once another `model` goes on.
fn apply(
    line: &[u8],
    history: &mut Vec<Message>,
    model: &mut Option<Box<str>>,
) -> Result<(), serde_json::Error> {
    #[derive(Deserialize)]
    struct Probe {
        event: Option<IgnoredAny>,
    }
    #[derive(Deserialize)]
    struct Compact {
        history: Vec<Message>,
        /// Missing in older logs.
        model: Option<Box<str>>,
    }
    #[derive(Deserialize)]
    struct Config {
        model: Box<str>,
    }
    let head = &line[..line.len().min(64)];
    if serde_json::from_slice::<Probe>(line)?.event.is_none() {
        history.push(serde_json::from_slice(line)?);
    } else if memchr::memmem::find(head, COMPACT).is_some() {
        let c = serde_json::from_slice::<Compact>(line)?;
        *history = c.history;
        *model = c.model.or(model.take());
    } else if memchr::memmem::find(head, CONFIG).is_some() {
        let next = Some(serde_json::from_slice::<Config>(line)?.model);
        if *model != next {
            forget_reasoning(history);
        }
        *model = next;
    }
    Ok(())
}

/// What follows the time in the line of an event.
const COMPACT: &[u8] = br#","event":"compact","#;
const CONFIG: &[u8] = br#","event":"config","#;
/// In a compaction line that is none, before the conversation.
const REWOUND: &[u8] = br#"},"rewound":true,"history":"#;
const TURN_START: &[u8] = br#","event":"turn_start""#;
const TURN_END: &[u8] = br#","event":"turn_end""#;
const WORKER_START: &[u8] = br#","event":"worker_start","#;
const WORKER_RUN: &[u8] = br#","event":"worker_run","#;
const WORKER_END: &[u8] = br#","event":"worker_end","#;

/// How far back earlier sub-agents are looked for.
const LOOK_BACK: u64 = 64 * 1024 * 1024;

/// Where the last compaction line that starts before `end` starts; 0 without one.
fn last_compaction(file: &File, end: u64) -> io::Result<u64> {
    Ok(last_event(file, 0, end, COMPACT)?.unwrap_or(0))
}

/// Where the last line of the event `mark` that starts between `floor` and `end` starts.
/// Searches from the end, so that resuming a long session does not read all of it.
fn last_event(file: &File, floor: u64, end: u64, mark: &[u8]) -> io::Result<Option<u64>> {
    const CHUNK: u64 = 1024 * 1024;
    /// Longest start of the line: `{"ts":` and the digits.
    const START: u64 = 32;
    let overlap = START + mark.len() as u64;
    let mut buf = Vec::new();
    let mut hi = end;
    while hi > floor {
        let lo = hi.saturating_sub(CHUNK).max(floor);
        buf.resize(usize::try_from(hi - lo).unwrap_or(0), 0);
        file.read_exact_at(&mut buf, lo)?;
        for at in memchr::memmem::rfind_iter(&buf, mark) {
            let start = memchr::memrchr(b'\n', &buf[..at]).map_or(0, |n| n + 1);
            // The text can also occur inside a tool input; only a line start counts.
            if (start > 0 || lo == 0)
                && buf[start..at]
                    .strip_prefix(br#"{"ts":"#)
                    .is_some_and(|ts| ts.iter().all(u8::is_ascii_digit))
            {
                return Ok(Some(lo + start as u64));
            }
        }
        if lo == floor {
            break;
        }
        hi = lo + overlap;
    }
    Ok(None)
}

/// A conversation read from a log.
struct Loaded {
    history: Vec<Message>,
    /// The last one the lines name.
    model: Option<Box<str>>,
    /// Offset behind the last complete line.
    valid_len: u64,
    /// The last line was cut short.
    torn: bool,
    /// The last line ends in a newline.
    whole: bool,
}

/// Read the lines from offset `start` on.
fn load(file: &File, start: u64) -> Result<Loaded, AgentError> {
    let mut reader = BufReader::new(file);
    reader.seek(SeekFrom::Start(start))?;
    let mut out = Loaded {
        history: Vec::new(),
        model: None,
        valid_len: start,
        torn: false,
        whole: true,
    };
    let mut line = Vec::new();
    for n in 1_u64.. {
        line.clear();
        let len = reader.read_until(b'\n', &mut line)?;
        if len == 0 {
            break;
        }
        let ended = line.ends_with(b"\n");
        if !line.trim_ascii().is_empty() {
            match apply(&line, &mut out.history, &mut out.model) {
                Ok(()) => {}
                // A crash or a full disk can cut the last line short. It has no newline;
                // drop it so the next append starts on a fresh line.
                Err(_) if !ended => {
                    out.torn = true;
                    break;
                }
                Err(e) => {
                    let from = if start > 0 {
                        " after the last compaction"
                    } else {
                        ""
                    };
                    return Err(AgentError::Session(format!("line {n}{from}: {e}").into()));
                }
            }
        }
        out.valid_len += len as u64;
        out.whole = ended;
    }
    Ok(out)
}

impl Drop for SessionLog {
    /// A session in which nothing was said leaves no file.
    fn drop(&mut self) {
        if self.file.metadata().is_ok_and(|m| m.len() == 0) {
            let _ = std::fs::remove_file(self.outputs.with_extension("jsonl"));
            // An image that was attached and never sent.
            let _ = std::fs::remove_dir_all(&self.outputs);
        }
    }
}

impl SessionLog {
    /// Start a new session in `dir`, created `0700` if missing; the file is `0600`.
    ///
    /// # Errors
    /// [`AgentError::Io`] when the directory or file cannot be created, [`AgentError::Session`]
    /// when no random id can be drawn.
    pub fn create(dir: &Path) -> Result<Self, AgentError> {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let mut raw = [0_u8; 8];
        getrandom::fill(&mut raw).map_err(|e| AgentError::Session(e.to_string().into()))?;
        let id: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join(format!("{id}.jsonl")))?;
        lock(&file)?;
        Ok(Self {
            outputs: dir.join(&id),
            id: id.into(),
            file,
            torn: false,
            model: None,
        })
    }

    /// The sessions in `dir` with at least one message, the newest first.
    #[must_use]
    pub fn list(dir: &Path) -> Vec<SessionInfo> {
        let files = std::fs::read_dir(dir).into_iter().flatten().flatten();
        let mut all: Vec<_> = files
            .filter_map(|f| {
                let name = f.file_name();
                let id = name.to_str()?.strip_suffix(".jsonl")?;
                valid_id(id).then(|| describe(dir, id)).flatten()
            })
            .collect();
        all.sort_by_key(|s| std::cmp::Reverse(s.modified));
        all
    }

    /// Reopen session `id` in `dir` for appending and return its messages.
    ///
    /// # Errors
    /// [`AgentError::Session`] for an id that is not 16 lowercase hex digits or a malformed
    /// line, [`AgentError::Io`] when the file cannot be read.
    pub fn open(dir: &Path, id: &str) -> Result<(Self, Vec<Message>), AgentError> {
        if !valid_id(id) {
            return Err(AgentError::Session("bad session id".into()));
        }
        let path = dir.join(format!("{id}.jsonl"));
        let log = OpenOptions::new().read(true).append(true).open(&path);
        let mut log = log.map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => AgentError::Session(format!("no session {id}").into()),
            _ => AgentError::Io(e),
        })?;
        lock(&log)?;
        let mut start = last_compaction(&log, log.metadata()?.len())?;
        let mut loaded = load(&log, start)?;
        if loaded.torn && loaded.valid_len == start && start > 0 {
            // The compaction itself was cut short: what it would have replaced still counts.
            start = last_compaction(&log, start)?;
            loaded = load(&log, start)?;
        }
        let Loaded {
            history,
            model,
            valid_len,
            torn,
            whole,
        } = loaded;
        if torn {
            log.set_len(valid_len)?;
        }
        // A last line that parsed but lost its newline would swallow the next append.
        if !whole {
            log.write_all(b"\n")?;
        }
        Ok((
            Self {
                outputs: dir.join(id),
                id: id.into(),
                file: log,
                torn,
                model,
            },
            history,
        ))
    }

    /// The sub-agents of the last turn that had any, since the user last went back.
    pub(crate) fn past_agents(&self) -> io::Result<Vec<PastAgent>> {
        let end = self.file.metadata()?.len();
        let mut floor = end.saturating_sub(LOOK_BACK);
        let mut before = end;
        while let Some(at) = last_event(&self.file, floor, before, COMPACT)? {
            let mut head = [0; 512];
            let n = self.file.read_at(&mut head, at)?;
            if memchr::memmem::find(&head[..n], REWOUND).is_some() {
                floor = at;
                break;
            }
            before = at;
        }
        let Some(last) = last_event(&self.file, floor, end, WORKER_START)? else {
            return Ok(Vec::new());
        };
        let turn = last_event(&self.file, floor, last, TURN_START)?.unwrap_or(last);
        let mut reader = BufReader::new(&self.file);
        reader.seek(SeekFrom::Start(turn))?;
        let mut all: Vec<PastAgent> = Vec::new();
        let mut line = Vec::new();
        for n in 0_u64.. {
            line.clear();
            if reader.read_until(b'\n', &mut line)? == 0 {
                break;
            }
            let head = &line[..line.len().min(64)];
            let is =
                |mark| head.starts_with(br#"{"ts":"#) && memchr::memmem::find(head, mark).is_some();
            if is(TURN_END) || (n > 0 && is(TURN_START)) {
                break;
            }
            if is(WORKER_START) {
                all.extend(serde_json::from_slice::<PastAgent>(&line));
            } else if is(WORKER_RUN)
                && let Ok(run) = serde_json::from_slice::<PastRun>(&line)
            {
                let mut of = all.iter_mut();
                if let Some(a) = of.find(|a| a.worker == run.worker) {
                    a.run = Some(run);
                }
            } else if is(WORKER_END)
                && let Ok(end) = serde_json::from_slice::<PastEnd>(&line)
            {
                let mut of = all.iter_mut();
                if let Some(a) = of.find(|a| a.worker == end.worker) {
                    a.end = Some(end);
                }
            }
        }
        Ok(all)
    }

    /// The messages of session `id` in `dir`, only to look at them.
    pub(crate) fn read(dir: &Path, id: &str) -> Result<Vec<Message>, AgentError> {
        if !valid_id(id) {
            return Err(AgentError::Session("bad session id".into()));
        }
        let file = File::open(dir.join(format!("{id}.jsonl")))?;
        let start = last_compaction(&file, file.metadata()?.len())?;
        Ok(load(&file, start)?.history)
    }

    /// Write `m` as one line and flush.
    ///
    /// # Errors
    /// [`AgentError::Json`] or [`AgentError::Io`].
    pub fn append(&mut self, m: &Message) -> Result<(), AgentError> {
        self.line(m)
    }

    /// Write `e` as one line with the time in Unix milliseconds, and flush.
    pub(crate) fn event(&mut self, e: &Event<'_>) -> Result<(), AgentError> {
        #[derive(Serialize)]
        struct Stamped<'a> {
            ts: i64,
            #[serde(flatten)]
            event: &'a Event<'a>,
        }
        self.line(&Stamped {
            ts: jiff::Timestamp::now().as_millisecond(),
            event: e,
        })
    }

    fn line(&mut self, v: &impl Serialize) -> Result<(), AgentError> {
        // One `write_all` of a complete line keeps lines from interleaving, but a crash or a
        // full disk can still leave a cut last line; `open` drops such a line.
        let mut line = serde_json::to_vec(v)?;
        line.push(b'\n');
        self.file.write_all(&line)?;
        self.file.flush()?;
        Ok(())
    }

    pub(crate) fn outputs(&self) -> &Path {
        &self.outputs
    }

    /// The model that wrote the last answers; `None` when the log does not say.
    pub(crate) fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    /// Whether [`SessionLog::open`] dropped a cut last line (an unfinished write).
    #[must_use]
    pub fn torn(&self) -> bool {
        self.torn
    }

    /// The session id.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }
}

#[cfg(test)]
mod test {
    #[test]
    fn a_session_without_a_word_leaves_no_file() {
        let dir = std::env::temp_dir().join(format!("qwea-log-empty-{}", std::process::id()));
        let files = || std::fs::read_dir(&dir).expect("dir").count();
        let log = SessionLog::create(&dir).expect("create");
        assert_eq!(files(), 1);
        drop(log);
        assert_eq!(files(), 0);
        let mut log = SessionLog::create(&dir).expect("create");
        log.event(&crate::event::Event::TurnStart).expect("event");
        drop(log);
        assert_eq!(files(), 1);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::SessionLog;
    use crate::content_block::{ContentBlock, Message, Role};

    static N: AtomicU32 = AtomicU32::new(0);

    #[test]
    fn round_trip_and_bad_id() {
        let dir = std::env::temp_dir().join(format!(
            "qwea-session-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let mut log = SessionLog::create(&dir).expect("create");
        let mode =
            |p: &std::path::Path| std::fs::metadata(p).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        let id = log.id().to_owned();
        assert_eq!(mode(&dir.join(format!("{id}.jsonl"))), 0o600);
        assert_eq!(id.len(), 16);
        let msg = |role, t: &str| Message {
            role,
            content: vec![ContentBlock::Text { text: t.into() }],
        };
        log.append(&msg(Role::User, "hi")).expect("append");
        log.append(&msg(Role::Assistant, "yo")).expect("append");
        drop(log);

        let (mut log, history) = SessionLog::open(&dir, &id).expect("open");
        assert_eq!(history.len(), 2);
        assert_eq!(history[1].role, Role::Assistant);
        log.append(&msg(Role::User, "again")).expect("append");
        let taken = SessionLog::open(&dir, &id).expect_err("open elsewhere");
        assert_eq!(taken.to_string(), "session: it is open in another qwea");
        drop(log);
        assert_eq!(SessionLog::open(&dir, &id).expect("reopen").1.len(), 3);

        for bad in [
            "../etc/passwd",
            "ABCDEF0123456789",
            "abc",
            "0123456789abcdeg",
        ] {
            assert_eq!(
                SessionLog::open(&dir, bad).expect_err("bad id").to_string(),
                "session: bad session id"
            );
        }
        assert_eq!(
            SessionLog::open(&dir, "0123456789abcdef")
                .expect_err("unknown")
                .to_string(),
            "session: no session 0123456789abcdef"
        );
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn a_list_describes_the_sessions() {
        let dir = std::env::temp_dir().join(format!("qwea-session-list-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create");
        let write = |id: &str, lines: &[&str]| {
            std::fs::write(dir.join(format!("{id}.jsonl")), lines.join("\n")).expect("write");
        };
        let config = r#"{"ts":1,"event":"config","model":"qwen4","cwd":"/w"}"#;
        let first = r#"{"role":"user","content":[{"type":"text","text":"fix\n  the bug"}]}"#;
        write("00000000000000aa", &[config, first, "torn"]);
        write("00000000000000bb", &[first]);
        write("00000000000000cc", &[]);
        write("00000000000000dd", &[config]);
        write("notes", &[first]);
        let long = first.replace("fix", &"x".repeat(2_000_000));
        write("00000000000000ee", &[config, &long]);
        let wide = first.replace("fix", &"語".repeat(9000));
        write("00000000000000ff", &[&wide]);
        let old = std::time::SystemTime::UNIX_EPOCH;
        let bb = super::File::options()
            .write(true)
            .open(dir.join("00000000000000bb.jsonl"));
        bb.expect("open").set_modified(old).expect("time");
        let all = SessionLog::list(&dir);
        let ids: Vec<_> = all.iter().map(|s| &*s.id).collect();
        assert_eq!(ids.last(), Some(&"00000000000000bb"), "the oldest one");
        assert_eq!(ids.len(), 4);
        let get = |end: &str| all.iter().find(|s| s.id.ends_with(end)).expect("listed");
        assert_eq!(
            (&*get("aa").title, &*get("aa").model),
            ("fix the bug", "qwen4")
        );
        assert_eq!(get("aa").cwd.as_deref(), Some(std::path::Path::new("/w")));
        assert_eq!(get("bb").cwd, None);
        assert_eq!(&*get("ee").title, "(a very long message)");
        assert_eq!(get("ff").title.chars().count(), 200);
        std::fs::remove_dir_all(&dir).expect("cleanup");
        assert!(SessionLog::list(&dir).is_empty());
    }

    #[test]
    fn cut_last_line_is_dropped_on_open() {
        let dir = std::env::temp_dir().join(format!(
            "qwea-session-cut-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let mut log = SessionLog::create(&dir).expect("create");
        let id = log.id().to_owned();
        let user = Message {
            role: Role::User,
            content: vec![ContentBlock::Text { text: "hi".into() }],
        };
        log.append(&user).expect("append");
        drop(log);
        let path = dir.join(format!("{id}.jsonl"));
        let mut text = std::fs::read_to_string(&path).expect("read");
        text.push_str(r#"{"role":"assistant","con"#);
        std::fs::write(&path, text).expect("write");
        let (mut log, history) = SessionLog::open(&dir, &id).expect("open");
        assert_eq!(history.len(), 1);
        assert!(log.torn());
        log.append(&user).expect("append");
        drop(log);
        let (log, history) = SessionLog::open(&dir, &id).expect("reopen");
        assert_eq!(history.len(), 2);
        assert!(!log.torn());
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn resume_starts_at_the_last_whole_compaction() {
        let dir = std::env::temp_dir().join(format!(
            "qwea-session-compact-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let log = SessionLog::create(&dir).expect("create");
        let id = log.id().to_owned();
        drop(log);
        let path = dir.join(format!("{id}.jsonl"));
        let user =
            |t: &str| format!(r#"{{"role":"user","content":[{{"type":"text","text":"{t}"}}]}}"#);
        let compact = |t: &str| {
            format!(
                r#"{{"ts":1798392367000,"event":"compact","ms":1,"history":[{}]}}"#,
                user(t)
            )
        };
        // A tool input that looks like a compaction, more than one search chunk from the end.
        let fake = r#"{"role":"assistant","content":[{"type":"tool_use","id":"i","name":"write","input":{"ts":1,"event":"compact","history":[]}}]}"#;
        let big = user(&"x".repeat(3 * 1024 * 1024));
        let texts = |text: &str| -> (Vec<String>, bool) {
            std::fs::write(&path, text).expect("write");
            let (log, history) = SessionLog::open(&dir, &id).expect("open");
            let texts = history
                .iter()
                .map(|m| match &m.content[0] {
                    ContentBlock::Text { text } => text.chars().take(9).collect(),
                    _ => "tool".to_owned(),
                })
                .collect();
            (texts, log.torn())
        };
        let whole = [
            "not json".to_owned(),
            compact("first"),
            user("a"),
            compact("second"),
            fake.to_owned(),
            big,
        ]
        .join("\n")
            + "\n";
        let want = vec!["second".to_owned(), "tool".to_owned(), "x".repeat(9)];
        assert_eq!(texts(&whole), (want.clone(), false));
        let cut = format!("{whole}{}", &compact("third")[..70]);
        assert_eq!(texts(&cut), (want.clone(), true));
        assert_eq!(std::fs::read_to_string(&path).expect("read"), whole);
        assert_eq!(texts(&whole), (want, false));
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn past_agents_are_those_of_the_last_turn_with_any() {
        let dir = std::env::temp_dir().join(format!("qwea-session-past-{}", std::process::id()));
        let id = SessionLog::create(&dir).expect("create").id().to_owned();
        let start = |n: u32, t: &str| {
            format!(
                r#"{{"ts":1,"event":"worker_start","worker":{n},"title":"{t}","task":"t","model":"m"}}"#
            )
        };
        let turn = r#"{"ts":1,"event":"turn_start"}"#;
        let big = format!(
            r#"{{"role":"user","content":[{{"type":"text","text":"{}"}}]}}"#,
            "x".repeat(3 * 1024 * 1024)
        );
        // Text of a tool that looks like an event is no event.
        let fake = format!(
            r#"{{"role":"assistant","content":[{{"type":"tool_use","id":"i","name":"write","input":{}}}]}}"#,
            start(9, "fake")
        );
        let lines = [
            turn,
            &start(1, "old"),
            r#"{"ts":1,"event":"turn_end"}"#,
            turn,
            &start(2, "done"),
            &start(3, "cut"),
            r#"{"ts":1,"event":"worker_run","worker":2,"session":"00000000000000aa"}"#,
            &big,
            &fake,
            r#"{"ts":1,"event":"worker_end","worker":2,"ms":5,"context":7}"#,
            r#"{"ts":1,"event":"worker_later","worker":2}"#,
            // Interrupted: this turn has no end.
            turn,
            &big,
        ];
        std::fs::write(dir.join(format!("{id}.jsonl")), lines.join("\n") + "\n").expect("write");
        let (mut log, _) = SessionLog::open(&dir, &id).expect("open");
        let all = log.past_agents().expect("read");
        let seen: Vec<_> = all
            .iter()
            .map(|a| {
                let session = a.run.as_ref().and_then(|r| r.session.as_deref());
                (
                    &*a.title,
                    session,
                    a.end.as_ref().map(|e| (e.ms, e.context)),
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                ("done", Some("00000000000000aa"), Some((5, 7))),
                ("cut", None, None)
            ]
        );
        for (rewound, left) in [(false, 2), (true, 0), (false, 0)] {
            log.event(&crate::event::Event::Compact {
                model: "m",
                ms: 0,
                before: 0,
                tokens: qwea_wire::TokenCounts::default().into(),
                rewound,
                history: &[],
            })
            .expect("event");
            assert_eq!(log.past_agents().expect("read").len(), left);
        }
        let new = SessionLog::create(&dir).expect("create");
        assert!(new.past_agents().expect("readable").is_empty());
        assert!(SessionLog::read(&dir, "../x").is_err());
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn valid_last_line_without_newline_gets_one() {
        let dir = std::env::temp_dir().join(format!(
            "qwea-session-nl-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let mut log = SessionLog::create(&dir).expect("create");
        let id = log.id().to_owned();
        let user = Message {
            role: Role::User,
            content: vec![ContentBlock::Text { text: "hi".into() }],
        };
        log.append(&user).expect("append");
        drop(log);
        let path = dir.join(format!("{id}.jsonl"));
        let text = std::fs::read_to_string(&path).expect("read");
        std::fs::write(&path, text.trim_end()).expect("write");
        let (mut log, history) = SessionLog::open(&dir, &id).expect("open");
        assert_eq!(history.len(), 1);
        assert!(!log.torn());
        log.append(&user).expect("append");
        drop(log);
        assert_eq!(SessionLog::open(&dir, &id).expect("reopen").1.len(), 2);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
