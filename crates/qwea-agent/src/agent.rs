mod rewind;

pub use rewind::{PastPrompt, Rewound};

use std::borrow::Cow;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use qwea_wire::TokenCounts;
use serde_json::value::RawValue;
use sha2::{Digest as _, Sha256};

use crate::agent_error::AgentError;
use crate::approval::Approval;
use crate::content_block::{ContentBlock, Message, Role, ToolContent, forget_reasoning};
use crate::event::Event;
use crate::feedback_log::FeedbackLog;
use crate::image_file::{ImageFile, prepare};
use crate::inbox::Inbox;
use crate::instructions::Instructions;
use crate::jobs::{Wake, headline, is_result};
use crate::mcp::{Mcp, McpTool};
use crate::meter::{Cost, Meter};
use crate::mode::Mode;
use crate::outputs::Outputs;
use crate::profile::Profile;
use crate::provider::Provider;
use crate::recorder::Recorder;
use crate::reminders::is_reminder;
use crate::request::{self, ToolDef};
use crate::sandbox::Sandbox;
use crate::session_log::SessionLog;
use crate::sink::{AgentEvent, Sink, UiEvent};
use crate::snapshot::{Snapshot, Snapshots, Undone};
use crate::step::describe;
use crate::stream_reader::Turn;
use crate::style::Styles;
use crate::tool::{self, Tool, ToolCtx};
use crate::tools::bash;
use crate::tools::tasks::{self, Task};
use crate::truncate::head_tail;
use crate::worker::Workers;

/// Model calls one turn may make before it is stopped.
const MAX_STEPS: u32 = 100;
const WAITING: &str = "\nTo wait for something or do it later, never `sleep` in `bash`: call `remind`, tell the user and end your turn. The note starts your next turn.\nRun a server, or a command that may take more than about a minute, with `background` in `bash`, then go on or end your turn. Its result comes to you by itself: do not poll for it.";
/// Between the results of a turn that failed and the next message.
const FAILED: &str = "[The turn before this message failed here.]";
/// Start of the copy of what a turn is about, next to a summary made in the middle of it.
const REQUEST_HEAD: &str = "[The request you are working on]\n";
/// Start of the note about files that were put back.
const UNDONE: &str = "[The user undid file changes.";
const STOPPED: &str = "[The user stopped you here. What you were running may have been done in part. Do not go on with it unless the user asks.]";
/// Messages of a resumed session shown to the user again.
const REPLAYED: usize = 1000;
/// Bytes per token when only the text is known. Low on purpose, so that estimates are high.
const BYTES_PER_TOKEN: u64 = 3;
/// Tokens of one image; the API counts about this much for the largest one qwea sends.
const IMAGE_TOKENS: usize = 1600;
/// Longest user request repeated word for word next to a summary.
const REQUEST_MAX: usize = 8 * 1024;
const COMPACT_PROMPT: &str = include_str!("../prompts/compact.md");
/// First line of the message that replaces a compacted conversation.
const SUMMARY_HEAD: &str = "[Summary of the conversation so far; the original was removed]";

/// Everything [`Agent::new`] needs.
pub struct AgentConfig {
    /// What answers the model calls.
    pub provider: Provider,
    /// Model name.
    pub model: Box<str>,
    /// Starting mode.
    pub mode: Mode,
    /// Output styles; native workers inherit them.
    pub styles: Styles,
    /// Working directory of the tools and shown to the model.
    pub cwd: PathBuf,
    /// Where progress goes.
    pub sink: Sink,
    /// Session log to append every message to.
    pub log: Option<SessionLog>,
    /// Messages of a resumed session; empty for a new one.
    pub history: Vec<Message>,
    /// Who may let tools write files and run commands.
    pub approval: Approval,
    /// Sub-agents `spawn_agent` may run at once.
    pub max_workers: NonZeroUsize,
    /// The `claude` binary of `claude-code` workers.
    pub claude_binary: PathBuf,
    /// How long one worker may run.
    pub worker_timeout: Duration,
    /// Tokens the model can hold; the conversation is compacted before it outgrows them.
    pub context_window: u64,
    /// Limits where `write`, `edit` and `bash` can change files; `None` for no limit.
    /// `claude-code` workers follow their own rules.
    pub sandbox: Option<Sandbox>,
    /// What the user and the project tell the agent; native workers get it too.
    pub instructions: Instructions,
    /// Prompts, tool descriptions and limits; native workers use it too.
    pub profile: Profile,
    /// Adds up what this agent and its sub-agents cost.
    pub meter: Arc<Meter>,
}

/// Result of one user turn.
#[derive(Clone, Debug)]
pub struct TurnSummary {
    /// Text blocks of the final assistant message, concatenated.
    pub text: Box<str>,
    /// Tokens this turn used, over every model call it made.
    pub counts: TokenCounts,
    /// What they cost.
    pub cost: Cost,
}

/// A conversation with a model.
pub struct Agent {
    provider: Provider,
    model: Box<str>,
    mode: Mode,
    styles: Styles,
    cwd: PathBuf,
    /// Images for the next prompt.
    attached: Vec<ImageFile>,
    history: Vec<Message>,
    /// Messages at the front of `history` that the session log already holds.
    logged: usize,
    /// Blocks of the last of them it holds: a prompt can join a message that is logged already.
    logged_blocks: usize,
    /// Shared with the workers, which log their start and end.
    recorder: Arc<Recorder>,
    /// The profile of the last [`Event::Config`] in the session log.
    logged_profile: Option<String>,
    sink: Sink,
    approval: Approval,
    total: TokenCounts,
    meter: Arc<Meter>,
    /// `None` for sub-agents: they cannot spawn.
    workers: Option<Workers>,
    /// Where long command output is kept whole; `None` without a session log.
    outputs: Option<Arc<Outputs>>,
    sandbox: Option<Arc<Sandbox>>,
    instructions: Arc<Instructions>,
    profile: Arc<Profile>,
    /// Tools of the user's MCP servers, for code mode.
    mcp: Mcp,
    /// What the user says while a turn runs.
    inbox: Inbox,
    /// `None` where nothing can wake the agent between turns.
    wake: Option<Wake>,
    /// Takes the files before a turn changes them; `None` outside a git repository, without a
    /// session, and for sub-agents, whose changes belong to the turn of the parent.
    snapshots: Option<Snapshots>,
    /// The files before each turn that could change some, for [`Agent::undo`]. `None`: that turn
    /// has no snapshot.
    undo: Vec<Option<Snapshot>>,
    /// For each turn that a message of the user began, how many entries `undo` had then.
    marks: Vec<rewind::Mark>,
    /// The same for messages from before this run.
    before: rewind::Mark,
    /// This turn has its snapshot, or cannot have one.
    snapped: bool,
    /// What the model must learn with the next prompt.
    notes: Vec<Box<str>>,
    /// Still set when a turn starts: the user stopped the one before.
    in_turn: bool,
    context_window: u64,
    /// Tokens the history takes: counted by the last model call, estimated for what came after.
    used: u64,
    /// A model call has accepted this history (up to its last messages), so it fits.
    fits: bool,
}

/// Tokens of `messages`, estimated from their size.
pub(crate) fn estimate(messages: &[Message]) -> u64 {
    let bytes: usize = messages
        .iter()
        .flat_map(|m| &m.content)
        .map(|b| match b {
            ContentBlock::Text { text } => text.len(),
            ContentBlock::Thinking {
                thinking,
                signature,
            } => thinking.len() + signature.len(),
            ContentBlock::RedactedThinking { data } => data.len(),
            ContentBlock::ToolUse { input, .. } => input.get().len(),
            ContentBlock::ToolResult { content, .. } => {
                content.text.len() + content.images.len() * IMAGE_TOKENS * BYTES_PER_TOKEN as usize
            }
            ContentBlock::Image { .. } => IMAGE_TOKENS * BYTES_PER_TOKEN as usize,
        })
        .sum();
    bytes as u64 / BYTES_PER_TOKEN
}

fn show_result(sink: &Sink, text: &str) {
    sink.send(UiEvent::Line {
        worker: None,
        line: headline(text).into(),
    });
}

/// Send the end of an earlier conversation to a UI sink. The task of a sub-agent, its only
/// user text, is not part of it.
pub(crate) fn show_history(sink: &Sink, history: &[Message]) {
    let skipped = history.len().saturating_sub(REPLAYED);
    if skipped > 0 {
        sink.emit(&AgentEvent::Warning(&format!(
            "{skipped} earlier messages are not shown"
        )));
    }
    let mut open: Vec<(&str, &str, &RawValue)> = Vec::new();
    for m in &history[skipped..] {
        for b in &m.content {
            match b {
                ContentBlock::Text { text } if text.starts_with(SUMMARY_HEAD) => {
                    sink.emit(&AgentEvent::Warning(
                        "older messages were compacted; the session log still has them",
                    ));
                }
                ContentBlock::Text { .. } if m.role == Role::User && sink.of_worker() => {}
                ContentBlock::Text { text } if m.role == Role::User => {
                    let text = text.strip_prefix(REQUEST_HEAD).unwrap_or(text);
                    if is_result(text) || is_reminder(text) {
                        show_result(sink, text);
                    } else if rewind::is_typed(text) {
                        sink.send(UiEvent::Prompt(text.into()));
                    }
                }
                ContentBlock::Text { text } => sink.emit(&AgentEvent::TextDelta(text)),
                ContentBlock::ToolUse { id, name, input } => {
                    open.push((id, name, input));
                    sink.emit(&AgentEvent::ToolStart {
                        id,
                        name,
                        summary: &tool::summary(name, input),
                    });
                }
                ContentBlock::Image { source } => {
                    sink.images(std::slice::from_ref(source));
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    is_error,
                    content,
                } => {
                    sink.images(&content.images);
                    // `claude` reports calls it makes together as messages of their own.
                    let call = open.iter().rposition(|(id, ..)| *id == &**tool_use_id);
                    if let Some((id, name, input)) = call.map(|i| open.remove(i)) {
                        let (note, detail) = describe(name, input, &content.text, *is_error);
                        sink.emit(&AgentEvent::ToolEnd {
                            id,
                            name,
                            is_error: *is_error,
                            ms: None,
                            note: &note,
                            detail: &detail,
                        });
                    }
                }
                ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. } => {}
            }
        }
    }
}

fn short_hash(bytes: &[u8]) -> String {
    let hash = Sha256::digest(bytes);
    hash[..8].iter().map(|b| format!("{b:02x}")).collect()
}

fn has_results(m: &Message) -> bool {
    m.content
        .iter()
        .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
}

fn text_block(text: impl Into<Box<str>>) -> ContentBlock {
    ContentBlock::Text { text: text.into() }
}

pub(crate) fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

pub(crate) fn add(total: &mut TokenCounts, c: TokenCounts) {
    total.input += c.input;
    total.cache_write_5m += c.cache_write_5m;
    total.cache_write_1h += c.cache_write_1h;
    total.cache_read += c.cache_read;
    total.output += c.output;
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.close();
    }
}

impl Agent {
    /// Agent over `cfg`; `cfg.history` is the conversation so far.
    #[must_use]
    pub fn new(mut cfg: AgentConfig) -> Self {
        if let Some(log) = &cfg.log
            && log.model() != Some(&*cfg.model)
        {
            forget_reasoning(&mut cfg.history);
        }
        let outputs = cfg
            .log
            .as_ref()
            .map(|l| Arc::new(Outputs::new(l.outputs().to_owned())));
        // Not one that a sandboxed command could have put into a directory of `PATH`.
        let git = match &cfg.sandbox {
            Some(s) => s.program(Path::new("git")),
            None => Some("git".into()),
        };
        let log = cfg.log.as_ref();
        let snapshots = log.and_then(|l| Snapshots::new(&cfg.cwd, l.outputs(), git?));
        let sessions = log.map(|l| l.outputs().join("workers"));
        let recorder = Arc::new(Recorder::new(cfg.log, cfg.sink.clone()));
        let sandbox = cfg.sandbox.map(Arc::new);
        let instructions = Arc::new(cfg.instructions);
        let profile = Arc::new(cfg.profile);
        let workers = Workers::new(
            cfg.provider.fork(),
            cfg.model.clone(),
            cfg.cwd.clone(),
            cfg.approval,
            cfg.styles,
            cfg.sink.clone(),
            cfg.max_workers.get(),
            cfg.claude_binary,
            cfg.worker_timeout,
            outputs.clone(),
            sessions,
            recorder.clone(),
            cfg.context_window,
            sandbox.clone(),
            instructions.clone(),
            profile.clone(),
            cfg.meter.clone(),
        );
        Self {
            provider: cfg.provider,
            model: cfg.model,
            mode: cfg.mode,
            styles: cfg.styles,
            cwd: cfg.cwd,
            attached: Vec::new(),
            logged: cfg.history.len(),
            logged_blocks: cfg.history.last().map_or(0, |m| m.content.len()),
            used: estimate(&cfg.history),
            fits: false,
            context_window: cfg.context_window,
            history: cfg.history,
            recorder,
            logged_profile: None,
            sink: cfg.sink,
            approval: cfg.approval,
            total: TokenCounts::default(),
            meter: cfg.meter,
            workers: Some(workers),
            sandbox,
            instructions,
            profile,
            mcp: Mcp::default(),
            inbox: Inbox::default(),
            wake: None,
            snapshots,
            undo: Vec::new(),
            marks: Vec::new(),
            before: rewind::Mark::default(),
            snapped: false,
            notes: Vec::new(),
            in_turn: false,
            outputs,
        }
    }

    /// A fresh coding agent for a worker: no history, and no workers of its own.
    #[allow(
        clippy::too_many_arguments,
        reason = "one call site, a struct would only rename them"
    )]
    pub(crate) fn sub(
        provider: Provider,
        model: Box<str>,
        cwd: PathBuf,
        sink: Sink,
        log: Option<SessionLog>,
        approval: Approval,
        styles: Styles,
        outputs: Option<Arc<Outputs>>,
        context_window: u64,
        sandbox: Option<Arc<Sandbox>>,
        instructions: Arc<Instructions>,
        profile: Arc<Profile>,
        meter: Arc<Meter>,
    ) -> Self {
        Self {
            provider,
            model,
            mode: Mode::Code,
            styles,
            cwd,
            attached: Vec::new(),
            logged: 0,
            logged_blocks: 0,
            history: Vec::new(),
            recorder: Arc::new(Recorder::new(log, sink.clone())),
            logged_profile: None,
            sink,
            approval,
            total: TokenCounts::default(),
            meter,
            workers: None,
            sandbox,
            instructions,
            profile,
            mcp: Mcp::default(),
            inbox: Inbox::default(),
            wake: None,
            snapshots: None,
            undo: Vec::new(),
            marks: Vec::new(),
            before: rewind::Mark::default(),
            snapped: false,
            notes: Vec::new(),
            in_turn: false,
            outputs,
            context_window,
            used: 0,
            fits: false,
        }
    }

    /// What commands in the background gave, a quarter of the context window at most: a
    /// summary keeps the last message whole, so it must fit.
    fn take_results(&self) -> Vec<Box<str>> {
        let all = self.wake.as_ref().map(|w| w.jobs.take_done());
        let mut all = all.unwrap_or_default();
        let share = self.context_window * BYTES_PER_TOKEN / 4 / all.len().max(1) as u64;
        for text in &mut all {
            show_result(&self.sink, text);
            let max = usize::try_from(share).unwrap_or(usize::MAX);
            if let Cow::Owned(cut) = head_tail(text, max) {
                *text = cut.into();
            }
        }
        all
    }

    /// Send the end of a resumed conversation to a UI sink, as it looked when it happened, and
    /// the sub-agents of its last turn that had any.
    pub fn replay(&self) {
        self.show_used();
        show_history(&self.sink, &self.history);
        let tasks = self.tasks();
        if !tasks.is_empty() {
            self.sink.send(UiEvent::Tasks(tasks));
        }
        if let Some(w) = &self.workers {
            w.replay();
        }
    }

    /// The model's task list; empty without one.
    #[must_use]
    pub fn tasks(&self) -> Vec<Task> {
        tasks::last(&self.history)
    }

    /// Tokens in the context, partly estimated.
    pub(crate) fn used(&self) -> u64 {
        self.used
    }

    /// Get the next answers from `model` of `provider`, which holds `context_window` tokens; the
    /// history is kept. Sub-agents started from now on use it too.
    pub fn set_model(&mut self, provider: Provider, model: Box<str>, context_window: u64) {
        if self.model != model {
            forget_reasoning(&mut self.history);
            if self.logged == self.history.len() {
                self.logged_blocks = self.history.last().map_or(0, |m| m.content.len());
            }
        }
        if let Some(w) = &mut self.workers {
            w.set_model(provider.fork(), model.clone(), context_window);
        }
        // Dropping the old one ends its process.
        self.provider = provider;
        self.model = model;
        self.context_window = context_window;
        self.used = estimate(&self.history);
        self.fits = false;
        // The hash of the harness does not cover the model.
        self.logged_profile = None;
        self.show_used();
    }

    /// Switch mode; the history is kept.
    pub fn set_mode(&mut self, m: Mode) {
        self.mode = m;
    }

    /// Replace the output styles; the history is kept. Applies from the next turn.
    pub fn set_styles(&mut self, s: Styles) {
        self.styles = s;
    }

    /// The output styles in effect.
    #[must_use]
    pub fn styles(&self) -> Styles {
        self.styles
    }

    /// Tokens used since this agent was created.
    #[must_use]
    pub fn total(&self) -> TokenCounts {
        self.total
    }

    /// Where notes of the user about this session go.
    #[must_use]
    pub fn feedback(&self) -> FeedbackLog {
        FeedbackLog(self.recorder.clone())
    }

    /// Adds up what this agent and its sub-agents cost.
    #[must_use]
    pub fn meter(&self) -> &Arc<Meter> {
        &self.meter
    }

    /// Send the image in `bytes` (PNG, JPEG, GIF or WebP) with the next prompt.
    ///
    /// # Errors
    /// [`AgentError::Image`] when it cannot be read or the model cannot see,
    /// [`AgentError::Io`] when it cannot be kept in the session.
    pub async fn attach(&mut self, bytes: Vec<u8>) -> Result<(), AgentError> {
        if !self.provider.vision() {
            return Err(AgentError::Image("this model cannot see images".into()));
        }
        let prepared = tokio::task::spawn_blocking(|| prepare(bytes))
            .await
            .unwrap_or_else(|e| Err(AgentError::Image(e.to_string().into())))?;
        let outputs = self.outputs.as_ref();
        let outputs = outputs.ok_or_else(|| AgentError::Image("images need a session".into()))?;
        let image = outputs.image(&prepared)?;
        self.sink.images(std::slice::from_ref(&image));
        self.attached.push(image);
        Ok(())
    }

    /// Put the files of the repository back as they were before the last turn that could change
    /// some. That includes changes somebody else made since. Call again to go back further. The
    /// model is told with the next prompt.
    ///
    /// # Errors
    /// [`AgentError::Undo`] when there is nothing to go back to, or git fails.
    pub async fn undo(&mut self) -> Result<Undone, AgentError> {
        let failed = |e: &str| AgentError::Undo(e.into());
        let Some(s) = self.snapshots.clone() else {
            return Err(failed("it needs a git repository"));
        };
        let then = match self.undo.last() {
            Some(Some(t)) => t.clone(),
            Some(None) => {
                self.pop_undo();
                return Err(failed(
                    "there is no snapshot of the last turn. Another /undo goes back to the turn before and takes back both",
                ));
            }
            None => return Err(failed("no turn of this run could change files")),
        };
        let done = tokio::task::spawn_blocking(move || s.restore(&then))
            .await
            .unwrap_or_else(|e| Err(e.to_string()))
            .map_err(|e| failed(&e))?;
        self.pop_undo();
        if !done.restored.is_empty() {
            self.notes.push(
                format!(
                    "{UNDONE} Back to an earlier state: {}]",
                    done.restored.join(", ")
                )
                .into(),
            );
        }
        Ok(done)
    }

    fn pop_undo(&mut self) {
        let lost = matches!(self.undo.pop(), Some(None));
        let left = self.undo.len();
        for m in self.marks.iter_mut().chain([&mut self.before]) {
            if m.undo > left {
                // The files are as they were before that turn.
                *m = rewind::Mark {
                    undo: left,
                    lost: false,
                };
            }
            m.lost |= lost && m.undo == left;
        }
    }

    /// Take a snapshot before the first call of a turn that can change files.
    async fn snapshot(&mut self, message: &Message) {
        let changes = message.content.iter().any(|b| match b {
            ContentBlock::ToolUse { name, .. } => {
                self.tools()
                    .any(|t| t.name() == &**name && t.changes_files())
                    || self.mcp_tool(name).is_some()
            }
            _ => false,
        });
        if self.snapped || !changes || self.approval == Approval::ReadOnly {
            return;
        }
        self.snapped = true;
        let Some(s) = self.snapshots.clone() else {
            return;
        };
        let taken = tokio::task::spawn_blocking(move || s.take())
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        if let Err(e) = &taken {
            self.sink.emit(&AgentEvent::Warning(&format!(
                "/undo cannot take back this turn: {e}"
            )));
        }
        self.undo.push(taken.ok());
    }

    /// Where to leave messages for the running turn.
    #[must_use]
    pub fn inbox(&self) -> Inbox {
        self.inbox.clone()
    }

    /// Offer the `remind` tool and commands in the background. The caller waits for
    /// [`Wake::next`] while no turn runs and starts one with what it returns; a turn takes what
    /// has come by itself.
    pub fn enable_wake(&mut self) -> Wake {
        self.wake.get_or_insert_default().clone()
    }

    /// The tools the model has now.
    fn tools(&self) -> impl Iterator<Item = Tool> {
        let remind = self.wake.is_some() && self.mode != Mode::Chat;
        let tools = self.mode.tools().iter().copied();
        tools.chain(remind.then_some(Tool::Remind))
    }

    /// Offer the tools of the user's MCP servers in code mode, and to native sub-agents.
    pub fn set_mcp(&mut self, mcp: Mcp) {
        if let Some(w) = &mut self.workers {
            w.set_mcp(mcp.fork());
        }
        self.mcp = mcp;
    }

    fn mcp_tool(&self, name: &str) -> Option<&McpTool> {
        self.mcp.find(name).filter(|_| self.mode == Mode::Code)
    }

    fn defs(&self) -> Vec<ToolDef> {
        let mut defs: Vec<_> = self.tools().map(|t| t.def(&self.profile)).collect();
        if self.wake.is_some()
            && let Some(d) = defs.iter_mut().find(|d| *d.name == *Tool::Bash.name())
        {
            d.input_schema = bash::background_schema();
        }
        if self.mode == Mode::Code {
            defs.extend(self.mcp.defs());
        }
        defs
    }

    /// What the system prompt says about `remind`. With the tool alone, models still block the
    /// session with `sleep`.
    fn waiting(&self) -> &'static str {
        if self.tools().any(|t| t == Tool::Remind) {
            WAITING
        } else {
            ""
        }
    }

    fn system(&self) -> String {
        let mut system = self.mode.system_prompt(
            self.styles,
            &self.profile,
            &self.instructions.text,
            &self.cwd,
            jiff::ZonedDateTime::now().date(),
        );
        system.push_str(self.waiting());
        system.push_str(&self.workers_tools());
        system
    }

    /// What the system prompt of an orchestrator says about tools that only its sub-agents have.
    fn workers_tools(&self) -> String {
        let mut names = self.mcp.names().peekable();
        if self.mode != Mode::Orchestrate || names.peek().is_none() {
            return String::new();
        }
        let names = names.collect::<Vec<_>>().join(", ");
        format!("\nNative sub-agents also have these tools, which you do not: {names}.")
    }

    /// End the processes that belong to this agent. Call it before `std::process::exit`, which
    /// drops nothing. The tools of MCP servers are gone after it.
    pub fn close(&mut self) {
        self.mcp = Mcp::default();
        self.provider.close();
        self.recorder.close();
        if let Some(w) = &self.wake {
            let _ = w.jobs.stop(None);
        }
    }

    /// Tell the UI how full the context is.
    fn show_used(&self) {
        self.sink.usage(TokenCounts {
            input: self.used,
            ..TokenCounts::default()
        });
    }

    /// Count one model call, for the session and in `counts`.
    fn count(&mut self, counts: &mut TokenCounts, turn: &Turn) {
        add(&mut self.total, turn.counts);
        add(counts, turn.counts);
        let models = turn.model.as_deref().into_iter().chain([&*self.model]);
        let plan = self.provider.is_claude_code();
        self.meter.call(models, &turn.counts, plan);
    }

    /// Replace the conversation by a summary now, whatever its size.
    ///
    /// # Errors
    /// API and stream errors; the conversation is unchanged then.
    pub async fn compact(&mut self) -> Result<TurnSummary, AgentError> {
        if !self.history.is_empty() {
            self.record_config()?;
        }
        let before = self.meter.total();
        let counts = self.replace_by_summary().await?;
        Ok(TurnSummary {
            text: "".into(),
            counts,
            cost: self.meter.since(before),
        })
    }

    /// Compact when the history fills too much of the context window.
    async fn compact_if_full(&mut self) -> Result<TokenCounts, AgentError> {
        if self.used <= self.context_window * self.profile.compact_at / 100 {
            return Ok(TokenCounts::default());
        }
        self.replace_by_summary().await
    }

    /// Have the model summarize the history and continue from the summary. The step in flight
    /// (tool calls and their results, or a prompt nobody answered) stays as it is.
    ///
    /// Cancel-safe: the history changes only after the summary is complete.
    async fn replace_by_summary(&mut self) -> Result<TokenCounts, AgentError> {
        let len = self.history.len();
        let in_step = self.history.last().is_some_and(has_results);
        let keep = match self.history.last() {
            Some(_) if in_step => len.saturating_sub(2),
            Some(m) if m.role == Role::User => len - 1,
            _ => len,
        };
        // One message before the step is a prompt or a summary: nothing to gain.
        if keep <= 1 {
            return Ok(TokenCounts::default());
        }
        let mut from = 0;
        if !self.fits {
            // Resumed, maybe with a smaller window: summarize what fits. The estimate is high,
            // so a history that was just below `compact_at` is not cut here.
            let mut size = 0;
            from = keep;
            for i in (0..keep).rev() {
                size += estimate(&self.history[i..=i]);
                if size > self.context_window {
                    break;
                }
                if !has_results(&self.history[i]) {
                    from = i;
                }
            }
            if from == keep {
                return Err(AgentError::Session(
                    "the last step does not fit the model's context window".into(),
                ));
            }
        }
        self.sink.emit(&AgentEvent::Compacting);
        let mut messages = Vec::with_capacity(keep - from + 2);
        if from > 0 {
            messages.push(Message {
                role: Role::User,
                content: vec![text_block("[The start of the conversation is missing.]")],
            });
        }
        messages.extend_from_slice(&self.history[from..keep]);
        match messages.last_mut() {
            Some(m) if m.role == Role::User => m.content.push(text_block(COMPACT_PROMPT)),
            _ => messages.push(Message {
                role: Role::User,
                content: vec![text_block(COMPACT_PROMPT)],
            }),
        }
        let system = self.system();
        let defs = self.defs();
        let start = Instant::now();
        let mut counts = TokenCounts::default();
        let mut summary = String::new();
        let mut failed = AgentError::Stream("the model did not finish a summary");
        // With the tools the request hits the prompt cache, but the model may call one instead
        // of answering; without them it cannot.
        for defs in [&defs[..], &[]] {
            let turn = self
                .provider
                .turn(&self.model, &system, &messages, defs, &Sink::Null)
                .await;
            let turn = match turn {
                Ok(turn) => turn,
                Err(e) => {
                    failed = e;
                    break;
                }
            };
            self.count(&mut counts, &turn);
            if turn.stop_reason.as_deref() == Some("end_turn") {
                summary = turn.message.text();
            }
            if !summary.trim().is_empty() {
                break;
            }
        }
        drop(messages);
        if summary.trim().is_empty() {
            if counts != TokenCounts::default() {
                // Paid for, although nothing came of it.
                self.recorder.event(&Event::Call {
                    ms: millis(start.elapsed()),
                    stop: None,
                    tokens: counts.into(),
                });
            }
            return Err(failed);
        }
        let mut first = vec![text_block(format!("{SUMMARY_HEAD}\n\n{}", summary.trim()))];
        // With the start of a turn at its end the history says itself what it is about.
        if in_step && rewind::request(&self.history[len - 1..]).is_none() {
            // The last message, or its copy when this turn was summarized before.
            let copies = self.history.first().into_iter().flat_map(|m| &m.content);
            let mut copies = copies.filter_map(|b| match b {
                ContentBlock::Text { text } => text.strip_prefix(REQUEST_HEAD),
                _ => None,
            });
            if let Some(request) = rewind::request(&self.history[..keep]).or_else(|| copies.next())
            {
                let request = head_tail(request, REQUEST_MAX);
                first.push(text_block(format!("{REQUEST_HEAD}{request}")));
            }
        }
        first.extend(tasks::note(&self.history).map(text_block));
        // Blocks at the end of the last message that the log does not hold.
        let unlogged = self.history.last().map_or(0, |m| {
            if self.logged == len {
                m.content.len() - self.logged_blocks
            } else {
                m.content.len()
            }
        });
        let mut tail = self.history.split_off(keep);
        if let Some(m) = tail.first_mut()
            && m.role == Role::User
        {
            first.append(&mut m.content);
            tail.remove(0);
        }
        self.history.clear();
        self.history.push(Message {
            role: Role::User,
            content: first,
        });
        self.history.append(&mut tail);
        // A prompt nobody answered yet may still be rejected, so it is not logged here.
        let mut held = Vec::new();
        if let Some(last) = self.history.last_mut() {
            held = last.content.split_off(last.content.len() - unlogged);
            self.logged_blocks = last.content.len();
        }
        self.logged = self.history.len();
        self.recorder.event(&Event::Compact {
            model: &self.model,
            ms: millis(start.elapsed()),
            before: self.used,
            tokens: counts.into(),
            rewound: false,
            history: &self.history,
        });
        if let Some(last) = self.history.last_mut() {
            last.content.append(&mut held);
        }
        self.used = estimate(&self.history);
        self.show_used();
        Ok(counts)
    }

    /// Hash of what the harness adds to a conversation: prompt, tools and limits. Sessions with
    /// the same profile, model and qwea version can be compared.
    fn profile(&self) -> Result<String, AgentError> {
        let input = serde_json::to_vec(&(
            self.mode.prompt(self.styles, &self.profile) + self.waiting() + &self.workers_tools(),
            self.defs(),
            &*self.profile,
            request::MAX_TOKENS,
            MAX_STEPS,
            (COMPACT_PROMPT, self.context_window),
        ))?;
        Ok(short_hash(&input))
    }

    /// Log the setup when it is not the one the log already has.
    fn record_config(&mut self) -> Result<(), AgentError> {
        if !self.recorder.enabled() {
            return Ok(());
        }
        let profile = self.profile()?;
        if self.logged_profile.as_ref() == Some(&profile) {
            return Ok(());
        }
        self.recorder.event(&Event::Config {
            version: env!("CARGO_PKG_VERSION"),
            profile: &profile,
            model: &self.model,
            mode: self.mode.to_string(),
            styles: self.styles.to_string(),
            approval: self.approval.name(),
            cwd: &self.cwd,
            instructions: (self.mode != Mode::Chat && !self.instructions.text.is_empty())
                .then(|| short_hash(self.instructions.text.as_bytes())),
        });
        self.logged_profile = Some(profile);
        Ok(())
    }

    /// Send `user` and run the model, and the tools it asks for, until it is done.
    ///
    /// Cancel-safe: dropping the future keeps the user message in the history, and a model
    /// message with tool calls enters the history only together with the results of its calls,
    /// so the history never ends in a call nobody answered. When the history ends in a user
    /// message (a cancelled or failed turn), `user` is appended to it as another text block, so
    /// roles keep alternating.
    ///
    /// A failure of the first model call that would repeat on every retry (see
    /// [`AgentError::is_transient`]) removes `user` again, so one bad request cannot poison the
    /// conversation. A failure after the first call keeps everything so far: the tools already
    /// ran, and the model must learn what they did.
    ///
    /// The session log gets the user message once the first model call succeeded, then each
    /// further message as it enters the history, so it never holds a rejected message and
    /// never a tool call without its result. A log write failure is reported through the sink,
    /// ends logging for this agent and does not discard the reply.
    ///
    /// # Errors
    /// [`AgentError::MaxSteps`] when the model keeps calling tools, plus API and stream errors.
    pub async fn run_turn(&mut self, user: String) -> Result<TurnSummary, AgentError> {
        self.record_config()?;
        self.recorder.event(&Event::TurnStart);
        if std::mem::replace(&mut self.in_turn, true) {
            // Otherwise the model sees an open request and takes it up again.
            self.notes.push(STOPPED.into());
        }
        let result = self.answer(user).await;
        self.in_turn = false;
        self.recorder.event(&Event::turn_end(&result));
        result
    }

    /// [`Agent::run_turn`] without its start and end in the log.
    async fn answer(&mut self, user: String) -> Result<TurnSummary, AgentError> {
        self.snapped = false;
        let mut prompt = Message {
            role: Role::User,
            content: std::mem::take(&mut self.attached)
                .into_iter()
                .map(|source| ContentBlock::Image { source })
                .collect(),
        };
        let mut notes = std::mem::take(&mut self.notes);
        if self.history.last().is_some_and(has_results)
            && !notes.iter().any(|n| rewind::is_break(n))
        {
            notes.insert(0, FAILED.into());
        }
        // Of commands the user stopped, or that ended while nothing may start a turn.
        notes.extend(self.take_results());
        let result_text = is_result(&user).then(|| user.as_str().into());
        prompt.content.extend(notes.iter().cloned().map(text_block));
        prompt.content.push(text_block(user));
        let size = estimate(std::slice::from_ref(&prompt));
        let blocks = prompt.content.len();
        let known = rewind::count(&self.history);
        match self.history.last_mut() {
            Some(last) if last.role == Role::User => last.content.append(&mut prompt.content),
            _ => self.history.push(prompt),
        }
        // Counted by what will be found later, so that the marks fit to it.
        let typed = rewind::count(&self.history) > known;
        if typed {
            self.marks.push(rewind::Mark {
                undo: self.undo.len(),
                lost: false,
            });
        }
        self.used += size;
        let mut calls = 0;
        let result = self.run_loop(&mut calls).await;
        if let Err(e) = &result
            && calls == 0
            && !e.is_transient()
        {
            if typed {
                self.marks.pop();
            }
            // The prompt is at the end, also after a compaction moved it.
            if let Some(last) = self.history.last_mut() {
                let rest = last.content.len().saturating_sub(blocks);
                // The images and notes go with the next prompt instead.
                self.notes = notes;
                self.notes.extend(result_text);
                let prompt = last.content.split_off(rest).into_iter();
                self.attached.extend(prompt.filter_map(|b| match b {
                    ContentBlock::Image { source } => Some(source),
                    _ => None,
                }));
                if last.content.is_empty() {
                    self.history.pop();
                }
            }
            self.used = self.used.saturating_sub(size);
        }
        result
    }

    /// Model calls and tool runs until the model stops asking for tools. `calls` counts the
    /// model calls that succeeded.
    async fn run_loop(&mut self, calls: &mut u32) -> Result<TurnSummary, AgentError> {
        let system = self.system();
        let defs = self.defs();
        let before = self.meter.total();
        let mut counts = self.compact_if_full().await?;
        while *calls < MAX_STEPS {
            let start = Instant::now();
            let mut turn = self
                .provider
                .turn(&self.model, &system, &self.history, &defs, &self.sink)
                .await?;
            self.recorder.event(&Event::Call {
                ms: millis(start.elapsed()),
                stop: turn.stop_reason.as_deref(),
                tokens: turn.counts.into(),
            });
            *calls += 1;
            self.count(&mut counts, &turn);
            self.sink.usage(turn.counts);
            self.used = if turn.counts.total_input() > 0 {
                turn.counts.total_input() + turn.counts.output
            } else {
                // The server does not count.
                estimate(&self.history) + estimate(std::slice::from_ref(&turn.message))
            };
            self.fits = true;
            if *calls == 1 {
                self.flush_log();
            }
            if turn.stop_reason.as_deref() == Some("max_tokens") {
                self.sink
                    .emit(&AgentEvent::Warning("response hit max_tokens"));
            }
            let calls_tools = turn.stop_reason.as_deref() == Some("tool_use")
                && turn
                    .message
                    .content
                    .iter()
                    .any(|b| matches!(b, ContentBlock::ToolUse { .. }));
            if !calls_tools {
                // A call that was cut off must not stay in the history unanswered.
                let content = &mut turn.message.content;
                if content
                    .iter()
                    .any(|b| matches!(b, ContentBlock::ToolUse { .. }))
                {
                    content.retain(|b| !matches!(b, ContentBlock::ToolUse { .. }));
                    if content.is_empty() {
                        content.push(ContentBlock::Text {
                            text: "[response cut off]".into(),
                        });
                    }
                }
                let text = turn.message.text();
                self.history.push(turn.message);
                self.flush_log();
                return Ok(TurnSummary {
                    text: text.into(),
                    counts,
                    cost: self.meter.since(before),
                });
            }
            self.snapshot(&turn.message).await;
            let (mut results, tool_counts) = self.run_tools(&turn.message).await;
            // The model reads what the user said meanwhile together with the results.
            for text in self.inbox.take() {
                self.sink.send(UiEvent::Prompt(text.clone()));
                results.push(text_block(text));
            }
            results.extend(self.take_results().into_iter().map(text_block));
            for text in self.wake.iter().flat_map(|w| w.reminders.take_due()) {
                show_result(&self.sink, &text);
                results.push(text_block(text));
            }
            add(&mut self.total, tool_counts);
            add(&mut counts, tool_counts);
            // No `await` between these pushes: the pair enters the history or neither does.
            self.history.push(turn.message);
            self.history.push(Message {
                role: Role::User,
                content: results,
            });
            self.flush_log();
            self.used += self
                .history
                .last()
                .map_or(0, |m| estimate(std::slice::from_ref(m)));
            add(&mut counts, self.compact_if_full().await?);
        }
        Err(AgentError::MaxSteps(MAX_STEPS))
    }

    /// Run every tool call of `message`; one result per call, in the order of the calls. When
    /// every call is `spawn_agent` they run at the same time, otherwise one after another.
    async fn run_tools(&self, message: &Message) -> (Vec<ContentBlock>, TokenCounts) {
        let calls: Vec<_> = message
            .content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::ToolUse { id, name, input } => Some((&**id, &**name, &**input)),
                _ => None,
            })
            .collect();
        // The results of one step take at most half of the context window and a single one a
        // quarter, so that the step always fits next to a summary.
        let share = 4.max(calls.len().saturating_mul(2)) as u64;
        let budget = self.context_window * BYTES_PER_TOKEN / share;
        let budget = usize::try_from(budget)
            .unwrap_or(usize::MAX)
            .min(self.provider.result_limit());
        // Keeping the list must not cost the sub-agents their parallel run.
        let parallel = [Tool::SpawnAgent.name(), Tool::Tasks.name()];
        let done = if calls.iter().all(|(_, name, _)| parallel.contains(name)) {
            join_all(
                calls
                    .into_iter()
                    .map(|(id, name, input)| self.call(id, name, input, budget)),
            )
            .await
        } else {
            let mut done = Vec::with_capacity(calls.len());
            for (id, name, input) in calls {
                done.push(self.call(id, name, input, budget).await);
            }
            done
        };
        let mut total = TokenCounts::default();
        let results = done
            .into_iter()
            .map(|(block, c)| {
                add(&mut total, c);
                block
            })
            .collect();
        (results, total)
    }

    /// One tool call and its result block of about `budget` bytes at most.
    async fn call(
        &self,
        id: &str,
        name: &str,
        input: &RawValue,
        budget: usize,
    ) -> (ContentBlock, TokenCounts) {
        let ctx = ToolCtx {
            cwd: &self.cwd,
            approval: self.approval,
            sink: &self.sink,
            workers: self.workers.as_ref(),
            asked: OnceLock::new(),
            outputs: self.outputs.as_ref(),
            sandbox: self.sandbox.as_deref(),
            budget,
            vision: self.provider.vision(),
            bash: self.profile.bash,
            wake: self.wake.as_ref(),
        };
        let found = self.tools().find(|t| t.name() == name);
        let mcp = self.mcp_tool(name);
        self.recorder.event(&Event::ToolStart { id, name });
        let start = Instant::now();
        self.sink.emit(&AgentEvent::ToolStart {
            id,
            name,
            summary: &match mcp {
                Some(_) => tool::brief(input.get()),
                None => tool::summary(name, input),
            },
        });
        let out = match (found, mcp) {
            (Some(t), _) => t.run(input, &ctx).await,
            (None, Some(t)) => t.run(input, &ctx).await,
            (None, None) => tool::ToolOutput::err(format!("unknown tool {name}")),
        };
        let content = match head_tail(&out.content, budget) {
            Cow::Owned(cut) => cut.into(),
            Cow::Borrowed(_) => out.content,
        };
        let asked = ctx.asked.get();
        self.recorder.event(&Event::ToolEnd {
            id,
            ms: millis(start.elapsed()),
            ask_ms: asked.map(|a| millis(a.wait)),
            denied: asked.is_some_and(|a| a.denied),
            error: out.is_error,
            exit: out.exit,
            bytes: content.len(),
            tokens: (out.counts != TokenCounts::default()).then(|| out.counts.into()),
            session: out.session.as_deref(),
        });
        let waited = asked.map_or(Duration::ZERO, |a| a.wait);
        let (note, detail) = describe(name, input, &content, out.is_error);
        self.sink.emit(&AgentEvent::ToolEnd {
            id,
            name,
            is_error: out.is_error,
            ms: Some(millis(start.elapsed().saturating_sub(waited))),
            note: &note,
            detail: &detail,
        });
        self.sink.images(&out.images);
        (
            ContentBlock::ToolResult {
                tool_use_id: id.into(),
                content: ToolContent {
                    text: content,
                    images: out.images.into(),
                },
                is_error: out.is_error,
            },
            out.counts,
        )
    }

    /// Append what the log does not hold yet. A message it already holds cannot be rewritten:
    /// blocks that joined it become a message of their own, and the API joins consecutive user
    /// messages on resume.
    fn flush_log(&mut self) {
        let from = self.logged.min(self.history.len());
        if let Some(m) = from.checked_sub(1).map(|i| &self.history[i])
            && m.content.len() > self.logged_blocks
        {
            self.recorder.message(&Message {
                role: m.role,
                content: m.content[self.logged_blocks..].to_vec(),
            });
        }
        for m in &self.history[from..] {
            self.recorder.message(m);
        }
        self.logged = self.history.len();
        self.logged_blocks = self.history.last().map_or(0, |m| m.content.len());
    }
}
