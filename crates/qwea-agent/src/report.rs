//! What the session logs say about how qwea was used: where time and tokens went, what failed,
//! and what the user noted.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{DirEntry, File};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::io::{self, BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use qwea_wire::TokenCounts;
use serde::Deserialize;

use crate::agent::add;
use crate::content_block::{ContentBlock, Message};
use crate::event::Tokens;
use crate::meter::{Cost, Meter, nanodollars};
use crate::session_log::valid_id;

/// The tool that runs sub-agents. Its time is theirs.
const SUB_AGENT: &str = "spawn_agent";

/// Totals over the sessions of a directory.
#[derive(Debug, Default)]
pub struct Report {
    /// Sessions with a turn or a note in the time asked for.
    pub sessions: usize,
    /// Turns that began.
    pub turns: usize,
    /// Of these, ended by an error.
    pub failed: usize,
    /// Of these, without an end: stopped, or still running.
    pub stopped: usize,
    /// By model, sub-agents included.
    pub models: BTreeMap<Box<str>, ModelUse>,
    /// By tool, sub-agents included.
    pub tools: BTreeMap<Box<str>, ToolUse>,
    /// Summaries that replaced a conversation.
    pub summaries: usize,
    /// What the user noted, the oldest first.
    pub feedback: Vec<Feedback>,
    /// Lines and files that could not be read.
    pub unreadable: usize,
}

/// What a model did.
#[derive(Debug, Default)]
pub struct ModelUse {
    /// Answered calls. A `claude-code` sub-agent counts as one.
    pub calls: usize,
    /// Time they took.
    pub time: Duration,
    /// Their tokens.
    pub tokens: TokenCounts,
    /// At API prices.
    pub cost: Cost,
}

/// How a tool was used.
#[derive(Debug, Default)]
pub struct ToolUse {
    /// Calls that ended.
    pub calls: usize,
    /// Of these, failed.
    pub failed: usize,
    /// Of these, refused by the user or `--read-only`.
    pub denied: usize,
    /// Time they ran.
    pub time: Duration,
    /// Time their questions waited for an answer.
    pub waited: Duration,
    /// Bytes of the results.
    pub bytes: u64,
    /// Calls that gave the model a result it already had, for the same input.
    pub repeated: usize,
    /// Of these, the first one was before a summary, which can have lost it.
    pub after_summary: usize,
    /// Bytes of the repeated results.
    pub repeated_bytes: u64,
}

/// A note of the user about how qwea behaved.
#[derive(Debug, PartialEq, Eq)]
pub struct Feedback {
    /// When, in Unix milliseconds.
    pub ts: i64,
    /// The session it is about.
    pub session: Box<str>,
    /// What the user wrote.
    pub text: Box<str>,
}

#[derive(Deserialize)]
struct Stamped {
    ts: i64,
    #[serde(flatten)]
    event: Event,
}

/// The part of [`crate::event::Event`] that counts here.
#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Event {
    Config {
        model: Box<str>,
    },
    TurnStart,
    TurnEnd {
        error: Option<Box<str>>,
    },
    Call {
        ms: u64,
        tokens: Tokens,
    },
    Compact {
        /// Missing in older logs.
        model: Option<Box<str>>,
        ms: u64,
        tokens: Tokens,
        #[serde(default)]
        rewound: bool,
    },
    ToolStart {
        id: Box<str>,
        name: Box<str>,
    },
    ToolEnd {
        id: Box<str>,
        ms: u64,
        #[serde(default)]
        ask_ms: u64,
        denied: bool,
        error: bool,
        bytes: u64,
        tokens: Option<Tokens>,
        session: Option<Box<str>>,
    },
    WorkerStart {
        worker: u32,
        model: Box<str>,
    },
    WorkerRun {
        worker: u32,
        session: Option<Box<str>>,
    },
    WorkerEnd {
        worker: u32,
        ms: u64,
        usd: Option<f64>,
    },
    Feedback {
        text: Box<str>,
    },
    #[serde(other)]
    Other,
}

/// A sub-agent, as its parent knows it.
struct Worker {
    model: Box<str>,
    session: Option<Box<str>>,
    /// Without the wait for a slot.
    ms: Option<u64>,
    /// What `claude` says it cost.
    usd: Option<f64>,
}

/// What is known of a session while its log is read.
#[derive(Default)]
struct Reading {
    /// Time of the last event, which also stands for the messages after it.
    ts: i64,
    model: Box<str>,
    /// Name of a started call by its id.
    started: HashMap<Box<str>, Box<str>>,
    /// By number.
    workers: HashMap<u32, Worker>,
    /// Name and input of a call by its id.
    asked: HashMap<Box<str>, (Box<str>, u64)>,
    /// Hash of the last result for an input, and how many summaries there were then.
    results: HashMap<u64, (u64, usize)>,
    summaries: usize,
    /// Its turn has not ended.
    open: bool,
    /// Something in it counts.
    used: bool,
}

/// `text` without where the whole output is, which is new each time.
fn without_path(text: &str) -> String {
    let notes = ["[full output: ", "[first 256 MiB of the output: "];
    let lines = text.lines();
    let lines = lines.filter(|l| !notes.iter().any(|n| l.starts_with(n)));
    lines.collect::<Vec<_>>().join("\n")
}

fn hash(parts: &[&str]) -> u64 {
    let mut h = DefaultHasher::new();
    parts.hash(&mut h);
    h.finish()
}

impl Report {
    /// Count what happened since `since` (Unix milliseconds) in the sessions in `dir`, priced by
    /// `meter`. Without the directory there is nothing.
    ///
    /// # Errors
    /// When `dir` exists and cannot be read.
    pub fn read(dir: &Path, since: i64, meter: &Meter) -> io::Result<Self> {
        let mut out = Self::default();
        let files = match std::fs::read_dir(dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
            files => files?,
        };
        let from = SystemTime::UNIX_EPOCH + Duration::from_millis(since.try_into().unwrap_or(0));
        let old = |f: &DirEntry| {
            let changed = f.metadata().and_then(|m| m.modified());
            changed.is_ok_and(|t| t < from)
        };
        for file in files.flatten() {
            let name = file.file_name();
            let Some(id) = name.to_str().and_then(|n| n.strip_suffix(".jsonl")) else {
                continue;
            };
            if !valid_id(id) || old(&file) {
                continue;
            }
            // The sub-agents first: those with events have their model calls in their own log.
            let workers = std::fs::read_dir(dir.join(id).join("workers"));
            let mut counted = HashSet::new();
            for w in workers.into_iter().flatten().flatten() {
                let path = w.path();
                if !old(&w)
                    && path.extension().is_some_and(|e| e == "jsonl")
                    && out.session(&path, None, &HashSet::new(), since, meter).ts != 0
                    && let Some(id) = path.file_stem().and_then(|s| s.to_str())
                {
                    counted.insert(id.into());
                }
            }
            let read = out.session(&file.path(), Some(id), &counted, since, meter);
            out.sessions += usize::from(read.used);
            out.stopped += usize::from(read.open);
        }
        out.feedback.sort_by_key(|f| f.ts);
        Ok(out)
    }

    /// Count one log. `id`: it is no sub-agent; `counted` are those of its own whose calls are
    /// known already.
    fn session(
        &mut self,
        path: &PathBuf,
        id: Option<&str>,
        counted: &HashSet<Box<str>>,
        since: i64,
        meter: &Meter,
    ) -> Reading {
        let mut r = Reading::default();
        let Ok(file) = File::open(path) else {
            self.unreadable += 1;
            return r;
        };
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => {
                    self.unreadable += 1;
                    break;
                }
            }
            let ok = if line.starts_with(br#"{"ts":"#) {
                serde_json::from_slice::<Stamped>(&line).map(|s| {
                    r.ts = s.ts;
                    self.event(&mut r, s.event, id, counted, s.ts >= since, meter);
                })
            } else {
                // A `claude-code` sub-agent has no times.
                let counts = r.ts >= since || (r.ts == 0 && id.is_none());
                serde_json::from_slice::<Message>(&line).map(|m| self.message(&mut r, m, counts))
            };
            // One without its end is being written, or was cut off.
            if ok.is_err() && line.ends_with(b"\n") && !line.trim_ascii().is_empty() {
                self.unreadable += 1;
            }
        }
        r
    }

    fn event(
        &mut self,
        r: &mut Reading,
        event: Event,
        id: Option<&str>,
        counted: &HashSet<Box<str>>,
        counts: bool,
        meter: &Meter,
    ) {
        match event {
            Event::Config { model } => r.model = model,
            Event::ToolStart { id, name } => {
                r.started.insert(id, name);
            }
            Event::WorkerStart { worker, model } => {
                let w = Worker {
                    model,
                    session: None,
                    ms: None,
                    usd: None,
                };
                r.workers.insert(worker, w);
            }
            Event::WorkerRun { worker, session } => {
                if let Some(w) = r.workers.get_mut(&worker) {
                    w.session = session;
                }
            }
            Event::WorkerEnd { worker, ms, usd } => {
                if let Some(w) = r.workers.get_mut(&worker) {
                    (w.ms, w.usd) = (Some(ms), usd);
                }
            }
            Event::Compact { rewound: true, .. } => {
                // The model does not have these results any more, as the user wished.
                r.results.clear();
            }
            Event::Compact {
                model, ms, tokens, ..
            } => {
                r.summaries += 1;
                if counts {
                    self.summaries += 1;
                    r.used = true;
                    let tokens = tokens.into();
                    let model = model.as_ref().unwrap_or(&r.model);
                    self.call(model, ms, tokens, meter.price(model, &tokens));
                }
            }
            Event::Call { ms, tokens } => {
                if counts {
                    r.used = true;
                    let tokens = tokens.into();
                    self.call(&r.model, ms, tokens, meter.price(&r.model, &tokens));
                }
            }
            Event::TurnStart if id.is_some() => {
                self.stopped += usize::from(std::mem::take(&mut r.open));
                if counts {
                    (r.open, r.used) = (true, true);
                    self.turns += 1;
                }
            }
            Event::TurnEnd { error } if std::mem::take(&mut r.open) => {
                self.failed += usize::from(error.is_some());
            }
            Event::ToolEnd {
                id,
                ms,
                ask_ms,
                denied,
                error,
                bytes,
                tokens,
                session,
            } => {
                let name = r.started.remove(&id).unwrap_or_default();
                if !counts {
                    return;
                }
                r.used = true;
                let known = session.as_ref().is_some_and(|s| counted.contains(s));
                if !known && (session.is_some() || tokens.is_some()) {
                    let mut workers = r.workers.values();
                    let w = workers.find(|w| session.is_some() && w.session == session);
                    let model = w.map_or("unknown", |w| &w.model);
                    let tokens: Option<TokenCounts> = tokens.map(Into::into);
                    let price = match (w.and_then(|w| w.usd), &tokens) {
                        (Some(usd), _) => Some(nanodollars(usd)),
                        (None, Some(tokens)) => meter.price(model, tokens),
                        // It was stopped before it said what it used.
                        (None, None) => None,
                    };
                    let ms = w.and_then(|w| w.ms).unwrap_or(ms);
                    self.call(model, ms, tokens.unwrap_or_default(), price);
                }
                let t = self.tools.entry(name).or_default();
                t.calls += 1;
                t.failed += usize::from(error && !denied);
                t.denied += usize::from(denied);
                t.time += Duration::from_millis(ms.saturating_sub(ask_ms));
                t.waited += Duration::from_millis(ask_ms);
                t.bytes += bytes;
            }
            Event::Feedback { text } if counts => {
                r.used = true;
                self.feedback.push(Feedback {
                    ts: r.ts,
                    session: id.unwrap_or_default().into(),
                    text,
                });
            }
            Event::TurnStart | Event::TurnEnd { .. } | Event::Feedback { .. } | Event::Other => {}
        }
    }

    fn call(&mut self, model: &str, ms: u64, tokens: TokenCounts, price: Option<u64>) {
        let m = self.models.entry(model.into()).or_default();
        m.calls += 1;
        m.time += Duration::from_millis(ms);
        add(&mut m.tokens, tokens);
        match price {
            Some(n) => m.cost.billed += n,
            None => m.cost.unpriced += 1,
        }
    }

    /// Look for results the model already had.
    fn message(&mut self, r: &mut Reading, m: Message, counts: bool) {
        for block in m.content {
            match block {
                ContentBlock::ToolUse { id, name, input } => {
                    let input = hash(&[&name, input.get()]);
                    r.asked.insert(id, (name, input));
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error: false,
                } if content.images.is_empty() => {
                    let Some((name, input)) = r.asked.remove(&tool_use_id) else {
                        continue;
                    };
                    let result = hash(&[&without_path(&content.text)]);
                    let before = r.results.insert(input, (result, r.summaries));
                    if let Some((_, summaries)) = before.filter(|b| counts && b.0 == result) {
                        let t = self.tools.entry(name).or_default();
                        t.repeated += 1;
                        t.after_summary += usize::from(summaries < r.summaries);
                        t.repeated_bytes += content.text.len() as u64;
                    }
                }
                _ => {}
            }
        }
    }

    /// Time of all model calls.
    #[must_use]
    pub fn model_time(&self) -> Duration {
        self.models.values().map(|m| m.time).sum()
    }

    /// Time tools ran, without those that only waited for a sub-agent.
    #[must_use]
    pub fn tool_time(&self) -> Duration {
        let tools = self.tools.iter().filter(|(name, _)| ***name != *SUB_AGENT);
        tools.map(|(_, t)| t.time).sum()
    }

    /// Time questions waited for the user.
    #[must_use]
    pub fn waited(&self) -> Duration {
        self.tools.values().map(|t| t.waited).sum()
    }
}

#[cfg(test)]
mod test {
    use std::time::Duration;

    use super::Report;
    use crate::meter::Meter;

    const TOKENS: &str =
        r#"{"input":1,"cache_write_5m":0,"cache_write_1h":0,"cache_read":10,"output":2}"#;

    fn read(id: &str, input: &str, result: &str) -> [String; 2] {
        [
            format!(
                r#"{{"role":"assistant","content":[{{"type":"tool_use","id":"{id}","name":"read","input":{input}}}]}}"#
            ),
            format!(
                r#"{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"{id}","content":"{result}"}}]}}"#
            ),
        ]
    }

    #[test]
    fn counts_time_repeats_sub_agents_and_notes() {
        let dir = std::env::temp_dir().join(format!("qwea-report-{}", std::process::id()));
        let meter = Meter::new(Box::new(|m, _| (m == "big").then_some(7)));
        let report = || Report::read(&dir, 100, &meter).expect("report");
        assert_eq!(report().sessions, 0);
        let (id, native, claude) = ("00000000000000aa", "00000000000000bb", "00000000000000cc");
        let workers = dir.join(id).join("workers");
        std::fs::create_dir_all(&workers).expect("mkdir");
        let config = |m: &str| format!(r#"{{"ts":5,"event":"config","model":"{m}"}}"#);
        let call = |ts: i64| {
            format!(r#"{{"ts":{ts},"event":"call","ms":1000,"stop":null,"tokens":{TOKENS}}}"#)
        };
        let end = |id: &str, name: &str, ask: &str, rest: &str| {
            [
                format!(r#"{{"ts":110,"event":"tool_start","id":"{id}","name":"{name}"}}"#),
                format!(
                    r#"{{"ts":120,"event":"tool_end","id":"{id}","ms":5000,{ask}"error":true,"bytes":3{rest}}}"#
                ),
            ]
        };
        let start = |ts: i64| format!(r#"{{"ts":{ts},"event":"turn_start"}}"#);
        let compact = |more: &str| {
            format!(
                r#"{{"ts":130,"event":"compact","model":"big","ms":500,"before":1,"tokens":{TOKENS}{more},"history":[]}}"#
            )
        };
        let worker = |n: u32, model: &str, session: &str| {
            [
                format!(
                    r#"{{"ts":105,"event":"worker_start","worker":{n},"title":"t","task":"t","model":"{model}"}}"#
                ),
                format!(r#"{{"ts":105,"event":"worker_run","worker":{n},"session":"{session}"}}"#),
            ]
        };
        let spent = |s: &str| format!(r#","tokens":{TOKENS},"session":"{s}""#);
        let none = r#""denied":false,"#;
        let lines = [
            vec![config("big"), start(50), call(60)],
            // Before the time asked for, but the model has the result.
            read(
                "1",
                r#"{"path":"a"}"#,
                r"aaaa\n[full output: /s/1-stdout.txt]",
            )
            .to_vec(),
            vec![start(101), call(102)],
            read(
                "2",
                r#"{"path":"a"}"#,
                r"aaaa\n[full output: /s/2-stdout.txt]",
            )
            .to_vec(),
            read("3", r#"{"path":"a"}"#, "changed").to_vec(),
            end("4", "bash", r#""ask_ms":4000,"denied":true,"#, "").to_vec(),
            end("5", "bash", none, r#","exit":1"#).to_vec(),
            worker(1, "small", native).to_vec(),
            worker(2, "opus", claude).to_vec(),
            vec![
                r#"{"ts":115,"event":"worker_end","worker":2,"ms":2000,"context":1,"usd":0.5}"#
                    .to_owned(),
            ],
            // Stopped by the time limit, and one without a log.
            worker(3, "opus", "00000000000000dd").to_vec(),
            end("0", "spawn_agent", none, r#","session":"00000000000000dd""#).to_vec(),
            end("00", "spawn_agent", none, &format!(r#","tokens":{TOKENS}"#)).to_vec(),
            end("6", "spawn_agent", none, &spent(native)).to_vec(),
            end("7", "spawn_agent", none, &spent(claude)).to_vec(),
            vec![compact("")],
            read("8", r#"{"path":"a"}"#, "changed").to_vec(),
            vec![compact(r#","rewound":true"#)],
            read("9", r#"{"path":"a"}"#, "changed").to_vec(),
            vec![
                r#"{"ts":140,"event":"turn_end","error":"overloaded"}"#.to_owned(),
                start(150),
                r#"{"ts":160,"event":"feedback","text":"read it twice"}"#.to_owned(),
                r#"{"ts":160,"event":"of a later version","x":1}"#.to_owned(),
                "{broken}".to_owned(),
                r#"{"ts":170,"ev"#.to_owned(),
            ],
        ]
        .concat();
        std::fs::write(dir.join(format!("{id}.jsonl")), lines.join("\n")).expect("write");
        let log = [config("small"), start(106), call(107)].join("\n");
        std::fs::write(workers.join(format!("{native}.jsonl")), log).expect("write");
        let log = read("1", "{}", "x").join("\n");
        std::fs::write(workers.join(format!("{claude}.jsonl")), log).expect("write");

        let r = report();
        assert_eq!((r.sessions, r.turns, r.failed, r.stopped), (1, 2, 1, 1));
        assert_eq!((r.summaries, r.unreadable), (1, 1));
        let models: Vec<_> = r
            .models
            .iter()
            .map(|(n, m)| {
                (
                    &**n,
                    m.calls,
                    m.tokens.cache_read,
                    m.cost.billed,
                    m.time.as_secs(),
                )
            })
            .collect();
        let want = [
            ("big", 2, 20, 14, 1),
            ("opus", 2, 10, 500_000_000, 7),
            ("small", 1, 10, 0, 1),
            ("unknown", 1, 10, 0, 5),
        ];
        assert_eq!(models, want);
        let bash = &r.tools["bash"];
        assert_eq!((bash.calls, bash.failed, bash.denied), (2, 1, 1));
        let again = &r.tools["read"];
        assert_eq!((again.repeated, again.after_summary), (2, 1));
        assert_eq!(again.repeated_bytes, 42);
        assert_eq!(r.tool_time(), Duration::from_secs(6));
        assert_eq!(r.waited(), Duration::from_secs(4));
        let notes: Vec<_> = r.feedback.iter().map(|f| (&*f.session, &*f.text)).collect();
        assert_eq!(notes, [(id, "read it twice")]);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
