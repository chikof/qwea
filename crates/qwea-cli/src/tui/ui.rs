//! The terminal with its inputs, and the loop that waits for them.

use std::io::Write as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{Event, EventStream, KeyEventKind, MouseButton, MouseEventKind};
use futures_util::StreamExt as _;
use qwea_agent::{
    AgentError, FeedbackLog, Inbox, Jobs, Reminders, Sandbox, SessionInfo, SessionLog, TurnSummary,
    UiEvent, Wake, project_files, span,
};
use ratatui::DefaultTerminal;
use tokio::signal::unix::Signal;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use super::clipboard;
use super::git::{GitInfo, git_info};
use super::log::Kind;
use super::mention::Entry;
use super::notice::{self, Notice};
use super::screen::render;
use super::sessions::Picker;
use super::state::{KeyAction, State};

use crate::cli_error::CliError;
use crate::command::agent::note;

/// Largest image file attached, as for the `read` tool.
const MAX_IMAGE: u64 = 32 * 1024 * 1024;
/// Redraws of a running turn, for the spinner and the clock.
const TICK: Duration = Duration::from_millis(120);

/// What ended one `drive` call.
pub(super) enum Next {
    /// The user entered a line (only while idle).
    Submit(String),
    /// The turn finished.
    Done(Result<TurnSummary, AgentError>),
    /// Ctrl-C during a turn; the turn is dropped.
    Cancelled,
    /// Go on with another session (only while idle).
    Resume(SessionInfo),
    /// Go back to before this message (only while idle).
    Rewind(usize),
    /// Ctrl-C or Ctrl-D while idle, or Ctrl-D during a turn.
    Exit,
    /// SIGTERM or SIGINT, with the exit code it stands for.
    Signalled(i32),
}

/// The terminal, its inputs and the screen state.
pub(super) struct Ui {
    /// The terminal.
    pub(super) terminal: DefaultTerminal,
    /// Key and resize events.
    pub(super) events: EventStream,
    /// Events from the agent.
    pub(super) rx: UnboundedReceiver<UiEvent>,
    /// SIGTERM.
    pub(super) sigterm: Signal,
    /// SIGINT from outside; the Ctrl-C key arrives as a key event.
    pub(super) sigint: Signal,
    /// What is shown.
    pub(super) state: State,
    pub(super) notice: Notice,
    /// Where the sessions are.
    pub(super) sessions: PathBuf,
    /// Working directory, for `git`.
    pub(super) cwd: PathBuf,
    /// Limits the programs started for the user interface.
    pub(super) sandbox: Option<Sandbox>,
    /// Sends the result of a background `git` lookup.
    pub(super) git_tx: UnboundedSender<Option<GitInfo>>,
    /// Receives the result of a background `git` lookup.
    pub(super) git_rx: UnboundedReceiver<Option<GitInfo>>,
    /// A `git` lookup is running.
    pub(super) git_busy: bool,
    /// Messages for the running turn.
    pub(super) inbox: Inbox,
    /// Where `/feedback` goes.
    pub(super) feedback: FeedbackLog,
    /// What starts a turn without the user.
    pub(super) wake: Wake,
    /// Images read for the input, or why there is none.
    pub(super) image_tx: UnboundedSender<Result<Vec<u8>, String>>,
    pub(super) image_rx: UnboundedReceiver<Result<Vec<u8>, String>>,
    /// The files of the project, for `@`.
    pub(super) files_tx: UnboundedSender<Vec<Entry>>,
    pub(super) files_rx: UnboundedReceiver<Vec<Entry>>,
    /// They are being listed.
    pub(super) files_busy: bool,
}

impl Ui {
    /// Draw the screen.
    pub(super) fn draw(&mut self) -> Result<(), CliError> {
        self.state.sync_asks();
        self.state.jobs = self.wake.jobs.running().len();
        self.terminal
            .draw(|f| render(f, &mut self.state))
            .map_err(CliError::Terminal)?;
        // Drawing decoded the pictures that came into view; their cells fill in now.
        if !self.state.pictures.pending.is_empty() {
            let bytes = std::mem::take(&mut self.state.pictures.pending);
            let mut out = std::io::stdout().lock();
            out.write_all(&bytes)
                .and_then(|()| out.flush())
                .map_err(CliError::Terminal)?;
        }
        let now = Instant::now();
        self.state.drawn(now);
        if self.notice.question(self.state.ask_since, now) {
            self.notify("waits for your answer");
        }
        if !self.files_busy && self.state.mention.wants_files() {
            self.files_busy = true;
            let (tx, cwd) = (self.files_tx.clone(), self.cwd.clone());
            // Not a task of the runtime, which would wait for it at the end.
            std::thread::spawn(move || {
                let files = project_files(&cwd);
                let _ = tx.send(files.into_iter().map(Entry::from).collect());
            });
        }
        Ok(())
    }

    /// Send `what` as a notification of the desktop.
    pub(super) fn notify(&self, what: &str) {
        let set = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
        let text = format!("qwea in {}: {what}", self.state.cwd_name);
        let bytes = notice::escape(&text, set("KITTY_WINDOW_ID"), set("TMUX"));
        let mut out = std::io::stdout().lock();
        // Best effort: a terminal that is gone shows up with the next draw.
        let _ = out.write_all(bytes.as_bytes()).and_then(|()| out.flush());
    }

    /// Start a background `git` lookup unless one is running. The result arrives on `git_rx`.
    pub(super) fn probe_git(&mut self) {
        if self.git_busy {
            return;
        }
        self.git_busy = true;
        let (tx, cwd) = (self.git_tx.clone(), self.cwd.clone());
        let sandbox = self.sandbox.clone();
        tokio::spawn(async move {
            let _ = tx.send(git_info(&cwd, sandbox.as_ref()).await);
        });
    }

    /// Read an image in the background: the file at `path`, else the clipboard.
    pub(super) fn fetch_image(&mut self, path: Option<PathBuf>) {
        self.state.fetching += 1;
        let tx = self.image_tx.clone();
        let sandbox = self.sandbox.clone();
        tokio::spawn(async move {
            let image = match path {
                Some(p) => match tokio::fs::metadata(&p).await {
                    Ok(m) if m.len() > MAX_IMAGE => Err(format!("{} is too large", p.display())),
                    _ => tokio::fs::read(&p)
                        .await
                        .map_err(|e| format!("cannot read {}: {e}", p.display())),
                },
                None => clipboard::image(sandbox.as_ref()).await,
            };
            let _ = tx.send(image);
        });
    }

    /// Run a command of [`is_local`](super::menu::is_local).
    pub(super) fn local(&mut self, line: &str) {
        if line == "/agents" {
            self.state.agents.open = !self.state.agents.open;
            return;
        }
        // The answer goes to the transcript.
        self.state.agents.open = false;
        self.state.push(Kind::Prompt, line);
        let (name, arg) = line.split_once(' ').unwrap_or((line, ""));
        if let Some(text) = super::menu::feedback(line) {
            match note(&self.feedback, text) {
                Ok(answer) => self.state.push(Kind::Info, answer),
                Err(why) => self.state.push(Kind::Error, why),
            }
        } else if name == "/approvals" {
            self.state.approvals(arg);
        } else {
            let text = if name == "/jobs" {
                background(&self.wake.jobs, arg)
            } else {
                remembered(&self.wake.reminders, arg == "clear")
            };
            for line in text.lines() {
                self.state.push(Kind::Info, line);
            }
        }
    }

    /// Open the list of sessions, with `query` in its search field.
    pub(super) async fn list_sessions(&mut self, query: &str) {
        let dir = self.sessions.clone();
        let all = tokio::task::spawn_blocking(move || SessionLog::list(&dir)).await;
        let mut all = all.unwrap_or_default();
        all.retain(|s| *s.id != *self.state.session);
        let jobs = self.wake.jobs.running().len();
        let notes = self.wake.reminders.waiting().len();
        let images = self.state.attached.len() + self.state.fetching;
        let lost = [
            (jobs, "background commands"),
            (self.wake.jobs.waiting(), "their unread results"),
            (notes, "reminders"),
            (images, "attached images"),
        ];
        let lost = lost.iter().filter(|(n, _)| *n > 0);
        let lost: Vec<_> = lost.map(|(n, what)| format!("{what} ({n})")).collect();
        let warning =
            (!lost.is_empty()).then(|| format!("Another session drops these: {}", lost.join(", ")));
        self.state.picker = Some(Picker::new(all, &self.cwd, query, warning));
    }

    /// Why session `s` cannot go on, or whether its last line was cut short.
    pub(super) fn refusal(&self, s: &SessionInfo) -> Result<bool, String> {
        if let Some(d) = s.cwd.as_ref().filter(|d| !d.is_dir()) {
            return Err(format!("its directory {} is gone", d.display()));
        }
        let open = SessionLog::open(&self.sessions, &s.id);
        open.map(|(log, _)| log.torn()).map_err(|e| e.to_string())
    }

    /// Fold in every event already queued.
    pub(super) fn drain(&mut self) {
        while let Ok(e) = self.rx.try_recv() {
            self.state.apply(e);
        }
    }
}

/// Redraw and wait for input, agent events, a signal or `turn`, until one of them ends the call.
/// While idle, `turn` is `pending()`.
pub(super) async fn drive(
    ui: &mut Ui,
    turn: impl Future<Output = Result<TurnSummary, AgentError>>,
) -> Result<Next, CliError> {
    tokio::pin!(turn);
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ui.draw()?;
        tokio::select! {
            biased;
            ev = ui.events.next() => {
                if let Some(Ok(Event::Key(_) | Event::Mouse(_) | Event::Paste(_))) = &ev {
                    ui.notice.active(Instant::now());
                }
                match ev {
                Some(Ok(Event::Key(k))) if k.kind == KeyEventKind::Press => {
                    match ui.state.key(k, Instant::now()) {
                        KeyAction::None => {}
                        KeyAction::Clipboard => ui.fetch_image(None),
                        KeyAction::Tell(line) => ui.inbox.push(line.trim().into()),
                        KeyAction::Local(line) => ui.local(&line),
                        KeyAction::Submit(line) => return Ok(Next::Submit(line)),
                        KeyAction::Resume(s) => return Ok(Next::Resume(s)),
                        KeyAction::Rewind(i) => return Ok(Next::Rewind(i)),
                        // What waited for the list goes on.
                        KeyAction::Closed => return Ok(Next::Cancelled),
                        KeyAction::Exit => return Ok(Next::Exit),
                        KeyAction::Interrupt if ui.state.running => return Ok(Next::Cancelled),
                        KeyAction::Interrupt => return Ok(Next::Exit),
                    }
                }
                Some(Ok(Event::Mouse(m))) => match m.kind {
                    MouseEventKind::ScrollUp => ui.state.wheel(true, Instant::now()),
                    MouseEventKind::ScrollDown => ui.state.wheel(false, Instant::now()),
                    MouseEventKind::Down(MouseButton::Left) => {
                        ui.state.agents.click(m.column, m.row);
                    }
                    _ => {}
                },
                Some(Ok(Event::Paste(s))) => match clipboard::image_path(&s) {
                    Some(p) if ui.state.asks.is_empty() => ui.fetch_image(Some(p)),
                    _ => ui.state.paste(&s),
                },
                Some(Ok(Event::FocusGained)) => ui.notice.focus(true),
                Some(Ok(Event::FocusLost)) => ui.notice.focus(false),
                // Resize and the rest: the redraw at the top of the loop is all they need.
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(CliError::Terminal(e)),
                None => return Ok(Next::Exit),
                }
            },
            Some(e) = ui.rx.recv() => {
                ui.state.apply(e);
                ui.drain();
            }
            Some(image) = ui.image_rx.recv() => {
                ui.state.fetching = ui.state.fetching.saturating_sub(1);
                match image {
                    Ok(bytes) => ui.state.attached.push(bytes),
                    Err(e) => ui.state.push(Kind::Error, &e),
                }
            }
            Some(files) = ui.files_rx.recv() => {
                ui.files_busy = false;
                ui.state.mention.set_files(files);
            }
            Some(g) = ui.git_rx.recv() => {
                ui.git_busy = false;
                // `None`: `git` failed or timed out; keep what the bar shows.
                if g.is_some() {
                    ui.state.git = g;
                }
            }
            _ = ui.sigterm.recv() => return Ok(Next::Signalled(143)),
            _ = ui.sigint.recv() => return Ok(Next::Signalled(130)),
            r = &mut turn => return Ok(Next::Done(r)),
            // Drawing again moves the spinner and the clock.
            _ = tick.tick(), if ui.state.running => {}
        }
    }
}

/// What `/reminders` and `/reminders clear` answer.
fn remembered(reminders: &Reminders, clear: bool) -> String {
    if clear {
        return format!("reminders cleared: {}", reminders.clear());
    }
    let lines: Vec<_> = reminders
        .waiting()
        .iter()
        .map(|(left, note)| format!("in {}: {note}", span(*left)))
        .collect();
    if lines.is_empty() {
        return "no reminders".to_owned();
    }
    lines.join("\n")
}

/// What `/jobs`, `/jobs stop` and `/jobs stop <number>` answer.
fn background(jobs: &Jobs, arg: &str) -> String {
    if let Some(id) = arg.strip_prefix("stop") {
        let id = id.trim();
        return match id.parse() {
            _ if id.is_empty() => format!("stopped: {}", jobs.stop(None)),
            Ok(n) if jobs.stop(Some(n)) > 0 => format!("stopped job {n}"),
            _ => format!("no job {id}"),
        };
    }
    let lines: Vec<_> = jobs
        .running()
        .iter()
        .map(|(id, age, command)| format!("{id}: {} {command}", span(*age)))
        .collect();
    if lines.is_empty() {
        return "nothing runs in the background".to_owned();
    }
    lines.join("\n")
}
