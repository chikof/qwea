//! What the screen shows, and how agent events and keys change it.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use qwea_agent::{Agent, Approval, Meter, Mode, SessionInfo, Styles, UiEvent};

use super::agents::Agents;
use super::ask::{Armed, Ask, AskView, Grants};
use super::git::GitInfo;
use super::input::Input;
use super::log::{Kind, Log, Scroll};
use super::look::clean;
use super::mention::Mention;
use super::menu::{self, Menu};
use super::picture::{Method, Pictures};
use super::rewind::{Chosen, Rewind};
use super::sessions::{Picked, Picker};
use super::status_line;
use super::tasks::Tasks;

use crate::command::agent::usage_line;
use crate::cost;
use crate::saved_approvals::SavedApprovals;

/// Transcript rows kept; older ones are dropped.
pub(super) const MAX_ROWS: usize = 10_000;
/// Key presses this soon after an ask appears are dropped, so type-ahead cannot answer it.
pub(super) const ASK_GUARD: Duration = Duration::from_millis(300);
/// Lines one step of the wheel moves.
pub(super) const WHEEL: usize = 3;

/// What a key press asks the loop to do.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum KeyAction {
    /// Nothing more than a state change.
    None,
    /// Ctrl-C.
    Interrupt,
    /// Ctrl-D on an empty input.
    Exit,
    /// Enter with a non-blank input.
    Submit(String),
    /// Enter while a turn runs: tell the running turn.
    Tell(String),
    /// Go on with this session.
    Resume(SessionInfo),
    /// Go back to before this message.
    Rewind(usize),
    /// The list of sessions or messages was closed.
    Closed,
    /// Ctrl-V: attach the image in the clipboard.
    Clipboard,
    /// A command that needs only the UI, so it also works while a turn runs.
    Local(String),
}

/// Everything the screen shows.
#[derive(Debug)]
pub(crate) struct State {
    /// Session id, shown as the title until the first prompt.
    pub(super) session: String,
    /// Current mode.
    pub(super) mode: Mode,
    /// Model name.
    pub(super) model: String,
    /// Context window of the model in tokens.
    pub(super) context_window: u64,
    /// Prompt size of the last main-agent model call (input, cache and output tokens).
    pub(super) last_prompt_tokens: u64,
    /// The first prompt of the session, shown in the status line.
    pub(super) title: Option<String>,
    /// What the session cost so far.
    pub(super) meter: Arc<Meter>,
    /// Branch and change counts of the working directory; `None` outside a git repository.
    pub(super) git: Option<GitInfo>,
    /// Last component of the working directory.
    pub(super) cwd_name: String,
    /// The conversation so far.
    pub(super) log: Log,
    /// Sub-agents of the current or last turn.
    pub(super) agents: Agents,
    /// What the model set out to do.
    pub(super) tasks: Tasks,
    /// Pending approval questions, oldest first.
    pub(super) asks: VecDeque<Ask>,
    /// When the front ask was first on screen; until then every key is ignored.
    pub(super) ask_since: Option<Instant>,
    /// All of the front ask has been on screen; until then `y` must not approve it.
    pub(super) ask_shown: bool,
    /// `a` and `p` are offered with it.
    pub(super) ask_standing: bool,
    pub(super) ask_view: AskView,
    /// What Enter does to the front ask.
    pub(super) ask_armed: Armed,
    pub(super) approval: Approval,
    /// What needs no question in this session.
    pub(super) grants: Grants,
    /// Where approvals for the project are kept.
    pub(super) saved: Option<SavedApprovals>,
    /// The commands that match the input.
    pub(super) menu: Menu,
    /// Commands that switch to a named model, and what that is.
    pub(super) models: Vec<(String, String)>,
    /// The files that match an `@` in the input.
    pub(super) mention: Mention,
    /// The message being written.
    pub(super) input: Input,
    /// The list of sessions, in place of everything else.
    pub(super) picker: Option<Picker>,
    /// The list of earlier messages, in place of everything else.
    pub(super) rewind: Option<Rewind>,
    /// Images that go with the next prompt.
    pub(super) attached: Vec<Vec<u8>>,
    /// Images still being read; Enter waits for them.
    pub(super) fetching: usize,
    /// Messages the running turn has not read yet.
    pub(super) waiting: usize,
    /// Draws the images of the transcript.
    pub(super) pictures: Pictures,
    /// A turn is running.
    pub(super) running: bool,
    /// When it began.
    pub(super) turn_start: Instant,
    /// Commands that run in the background.
    pub(super) jobs: usize,
}

impl State {
    /// An empty screen.
    pub(crate) fn new(
        session: &str,
        mode: Mode,
        model: &str,
        context_window: u64,
        cwd: &Path,
    ) -> Self {
        Self {
            session: session.to_owned(),
            mode,
            model: model.to_owned(),
            context_window,
            last_prompt_tokens: 0,
            title: None,
            meter: Arc::default(),
            git: None,
            cwd_name: clean(
                &cwd.file_name().map_or_else(
                    || cwd.display().to_string(),
                    |n| n.to_string_lossy().into_owned(),
                ),
                false,
            ),
            log: Log::new(MAX_ROWS),
            agents: Agents::default(),
            tasks: Tasks::default(),
            asks: VecDeque::new(),
            ask_since: None,
            ask_shown: false,
            ask_standing: false,
            ask_view: AskView::default(),
            ask_armed: Armed::No,
            approval: Approval::Ask,
            grants: Grants::default(),
            saved: None,
            menu: Menu::default(),
            models: Vec::new(),
            mention: Mention::default(),
            input: Input::default(),
            picker: None,
            rewind: None,
            attached: Vec::new(),
            fetching: 0,
            waiting: 0,
            pictures: Pictures::new(Method::Blocks),
            running: false,
            turn_start: Instant::now(),
            jobs: 0,
        }
    }

    /// Follow what was allowed in earlier sessions of the project, and keep what will be.
    pub(crate) fn remember(&mut self, saved: SavedApprovals) {
        match saved.load() {
            Ok(kinds) => self.grants.project = kinds,
            Err(e) => self.info(&format!("warning: cannot read the saved approvals: {e}")),
        }
        if !self.grants.project.is_empty() {
            self.info(&format!("{} (/approvals reset asks again)", self.grants));
        }
        self.saved = Some(saved);
    }

    /// Whether `p` is offered.
    pub(super) fn can_save(&self) -> bool {
        self.saved.as_ref().is_some_and(SavedApprovals::safe)
    }

    /// Append a line about the session itself.
    pub(crate) fn info(&mut self, text: &str) {
        self.push(Kind::Info, text);
    }

    pub(super) fn push(&mut self, kind: Kind, text: &str) {
        self.log.push(kind, text);
    }

    /// The log that the page keys and the wheel move.
    pub(super) fn shown_log(&mut self) -> &mut Log {
        match self.agents.selected() {
            Some(i) if self.agents.open => {
                // Stay with the one the user reads when it ends.
                self.agents.choose(i);
                &mut self.agents.workers[i].log
            }
            _ => &mut self.log,
        }
    }

    /// Append an image, or a line that says why it cannot be shown.
    pub(super) fn push_image(&mut self, path: &str) {
        match self.pictures.open(Path::new(path)) {
            Ok(None) => self.push(Kind::Info, &format!("[image {path}]")),
            Ok(Some(p)) => {
                self.push(Kind::Info, "");
                if let Some(row) = self.log.rows.back_mut() {
                    row.picture = Some(p);
                }
            }
            Err(e) => self.push(Kind::Info, &format!("[image {path}: {e}]")),
        }
    }

    /// Fold one agent event into the screen.
    pub(super) fn apply(&mut self, e: UiEvent) {
        if let UiEvent::Usage { worker: None, .. } = e {
            self.log.end_thinking();
        }
        let Some(e) = self.log.apply(e) else {
            return;
        };
        match e {
            UiEvent::Prompt(t) => {
                // Of a resumed session; the input has the others already.
                if self.waiting == 0 {
                    self.input.remember(&clean(&t, true));
                }
                self.waiting = self.waiting.saturating_sub(1);
                self.push(Kind::Prompt, &t);
                self.set_title(&t);
            }
            UiEvent::Image(i) => self.push_image(&i.path),
            UiEvent::Line { worker: None, line } => self.push(Kind::Progress, &line),
            UiEvent::Line {
                worker: Some(n),
                line,
            } => {
                let line = clean(&line, false);
                self.agents.get(n).log.push(Kind::Progress, &line);
            }
            UiEvent::Worker { worker, event } => {
                self.agents.get(worker).log.apply(*event);
            }
            UiEvent::WorkerStart {
                worker,
                title,
                task,
                model,
                window,
            } => self.agents.start(worker, &title, &task, &model, window),
            UiEvent::Tasks(list) => self.tasks.set(list),
            UiEvent::WorkerRun { worker } => self.agents.get(worker).run(),
            UiEvent::WorkerEnd { worker, ms, error } => {
                let took = ms.map(Duration::from_millis);
                self.agents.get(worker).end(took, error.as_deref());
            }
            UiEvent::Allows { kind, reply } => {
                let _ = reply.send(self.grants.covers(&kind));
            }
            UiEvent::Ask {
                worker,
                kind,
                what,
                reply,
            } => {
                if self.grants.covers(&kind) {
                    let _ = reply.send(true);
                    return;
                }
                self.asks.push_back(Ask {
                    worker,
                    kind: clean(&kind, false),
                    what: clean(&what, false),
                    reply,
                });
            }
            UiEvent::Usage {
                worker: None,
                counts,
            } => self.last_prompt_tokens = counts.total_input().saturating_add(counts.output),
            // They do not move the context bar; /usage has the session total.
            UiEvent::Usage {
                worker: Some(n),
                counts,
            } => {
                let w = self.agents.get(n);
                w.log.end_thinking();
                w.tokens = counts.total_input().saturating_add(counts.output);
            }
            // The log took these.
            UiEvent::Text(_)
            | UiEvent::Thinking
            | UiEvent::Step { .. }
            | UiEvent::StepEnd { .. } => {}
        }
    }

    /// What the status line shows.
    pub(super) fn status_ctx(&self) -> status_line::Ctx<'_> {
        status_line::Ctx {
            mode: self.mode,
            model: &self.model,
            cwd_name: &self.cwd_name,
            git: self.git.as_ref(),
            cost: cost::short(&self.meter.total()),
            context_tokens: self.last_prompt_tokens,
            context_window: self.context_window,
            title: self.title.as_deref().map_or_else(
                || Cow::Owned(format!("session {}", self.session)),
                Cow::Borrowed,
            ),
            running: self.running,
            jobs: self.jobs,
            workers: self.agents.running(),
        }
    }

    /// Use the first submitted prompt as the session title.
    pub(super) fn set_title(&mut self, prompt: &str) {
        if self.title.is_none() {
            self.title = Some(clean(prompt, false));
        }
    }

    /// The conversation is another one: forget what it showed.
    pub(super) fn restart(&mut self) {
        self.log = Log::new(MAX_ROWS);
        self.agents = Agents::default();
        self.tasks = Tasks::default();
        self.title = None;
        // What is left of the conversation comes again.
        self.input.forget();
    }

    /// A turn starts: forget the last turn's workers and follow the output.
    pub(super) fn begin_turn(&mut self) {
        self.agents.clear();
        self.running = true;
        self.turn_start = Instant::now();
        self.log.scroll = Scroll::Follow;
    }

    /// A turn stops without its workers reporting: they will not finish anymore.
    pub(super) fn fail_running(&mut self) {
        self.agents.stop();
        self.log.stop();
        // The transcript says what happened.
        self.agents.open = false;
    }

    /// The front question is not on screen yet, or only just.
    pub(super) fn guarded(&self, now: Instant) -> bool {
        self.ask_since
            .is_none_or(|since| now.saturating_duration_since(since) < ASK_GUARD)
    }

    /// One step of the mouse wheel: through a question that does not fit, else the transcript.
    pub(super) fn wheel(&mut self, up: bool, now: Instant) {
        if let Some(p) = &mut self.picker {
            p.step(up, 1);
        } else if let Some(r) = &mut self.rewind {
            r.step(up, 1);
        } else if self.asks.is_empty() || self.ask_view.page == 0 {
            self.shown_log().scroll_by(up, WHEEL);
        } else if self.guarded(now) {
            // Still meant for the transcript; it must not count as reading the question.
        } else if up {
            self.ask_view.top = self.ask_view.top.saturating_sub(WHEEL);
        } else {
            self.ask_view.top += WHEEL;
        }
    }

    /// Allow `kind` in this and later sessions of the project.
    fn allow_in_project(&mut self, kind: String) {
        match self.saved.as_ref().map(|s| s.add(&kind)) {
            Some(Ok(())) => {
                self.grants.project.insert(kind);
            }
            r => {
                if let Some(Err(e)) = r {
                    let text = format!("allowed only for this session, it could not be saved: {e}");
                    self.push(Kind::Error, &text);
                }
                self.grants.kinds.insert(kind);
            }
        }
    }

    /// Allow the open questions that a new grant covers.
    pub(super) fn answer_granted(&mut self) {
        let (covered, open): (VecDeque<_>, _) = std::mem::take(&mut self.asks)
            .into_iter()
            .partition(|a| self.grants.covers(&a.kind));
        self.asks = open;
        for a in covered {
            let _ = a.reply.send(true);
        }
    }

    /// `/approvals`, with its argument.
    pub(super) fn approvals(&mut self, arg: &str) {
        let fixed = match self.approval {
            Approval::Ask => None,
            Approval::Yes => Some("started with --yes: nothing is asked"),
            Approval::ReadOnly => Some("started with --read-only: nothing is allowed"),
        };
        if let Some(text) = fixed {
            self.push(Kind::Info, text);
            return;
        }
        match arg {
            "all" => {
                self.grants.all = true;
                self.reset_ask();
                self.answer_granted();
            }
            "reset" => {
                self.grants = Grants::default();
                if let Some(Err(e)) = self.saved.as_ref().map(SavedApprovals::clear) {
                    let text = format!("the approvals of this project are still saved: {e}");
                    self.push(Kind::Error, &text);
                }
            }
            _ => {}
        }
        self.push(Kind::Info, &self.grants.to_string());
    }

    /// The front ask changed: the next one is neither on screen nor armed yet.
    pub(super) fn reset_ask(&mut self) {
        self.ask_since = None;
        self.ask_shown = false;
        self.ask_standing = false;
        self.ask_view = AskView::default();
        self.ask_armed = Armed::No;
    }

    /// Drop asks nobody waits for anymore.
    pub(super) fn sync_asks(&mut self) {
        if self.asks.front().is_none_or(|a| a.reply.is_closed()) {
            self.reset_ask();
        }
        self.asks.retain(|a| !a.reply.is_closed());
    }

    /// The screen was drawn at `now`: the front ask's guard window starts with its first draw.
    pub(super) fn drawn(&mut self, now: Instant) {
        if !self.asks.is_empty() && self.ask_since.is_none() {
            self.ask_since = Some(now);
        }
    }

    /// Insert pasted text into the input, unless an ask is open.
    pub(super) fn paste(&mut self, s: &str) {
        if let Some(p) = &mut self.picker {
            p.search(s);
        } else if self.asks.is_empty() && self.rewind.is_none() {
            self.menu = Menu::default();
            self.mention.close();
            let s = s.replace("\r\n", "\n").replace('\r', "\n");
            self.input.insert(&clean(&s.replace('\t', "    "), true));
        }
    }

    /// Handle a key press at time `now`.
    pub(super) fn key(&mut self, k: KeyEvent, now: Instant) -> KeyAction {
        if let Some(r) = &mut self.rewind {
            let chosen = r.key(k);
            if !matches!(chosen, Chosen::Nothing) {
                self.rewind = None;
            }
            return match chosen {
                Chosen::Nothing => KeyAction::None,
                Chosen::Closed => KeyAction::Closed,
                Chosen::Prompt(i) => KeyAction::Rewind(i),
            };
        }
        if let Some(p) = &mut self.picker {
            return match p.key(k) {
                Picked::Nothing => KeyAction::None,
                Picked::Closed => {
                    self.picker = None;
                    KeyAction::Closed
                }
                Picked::Session(s) => KeyAction::Resume(s),
            };
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && k.code == KeyCode::Char('c') {
            return KeyAction::Interrupt;
        }
        if ctrl && k.code == KeyCode::Char('o') {
            // Also behind a question: what the agent did helps to answer it.
            self.agents.open = !self.agents.open;
            return KeyAction::None;
        }
        self.sync_asks();
        if !self.asks.is_empty() {
            // Not on screen yet, or too soon after: the press was typed ahead, not an answer.
            if self.guarded(now) {
                return KeyAction::None;
            }
            if self.ask_view.page == 0
                && let KeyCode::PageUp | KeyCode::PageDown = k.code
            {
                // The question fits: look at what led to it.
                self.shown_log().scroll_page(k.code == KeyCode::PageUp);
                return KeyAction::None;
            }
            if let KeyCode::Left | KeyCode::Right | KeyCode::Tab = k.code
                && self.agents.key(k)
            {
                // Another log on the map, not an answer.
                return KeyAction::None;
            }
            let v = &mut self.ask_view;
            // The next draw keeps `top` in range.
            match k.code {
                KeyCode::PageDown => v.top += v.page,
                KeyCode::PageUp => v.top = v.top.saturating_sub(v.page),
                KeyCode::Down => v.top += 1,
                KeyCode::Up => v.top = v.top.saturating_sub(1),
                _ => {}
            }
            if let KeyCode::PageDown | KeyCode::PageUp | KeyCode::Down | KeyCode::Up = k.code {
                return KeyAction::None;
            }
            let plain = !ctrl && !k.modifiers.contains(KeyModifiers::ALT);
            let enter = plain && k.code == KeyCode::Enter;
            let arm = match k.code {
                _ if !plain => None,
                KeyCode::Char('y' | 'Y') => Some(Armed::Once),
                KeyCode::Char('a' | 'A') => Some(Armed::Session),
                KeyCode::Char('p' | 'P') => Some(Armed::Project),
                _ => None,
            };
            // The whole question has not been shown: neither approval nor denial.
            if (arm.is_some() || enter) && !self.ask_shown {
                return KeyAction::None;
            }
            let offered = match arm {
                Some(Armed::Session) => self.ask_standing,
                Some(Armed::Project) => self.ask_standing && self.can_save(),
                _ => true,
            };
            if !offered {
                return KeyAction::None;
            }
            // A letter alone only arms, so a held or typed-ahead key never approves.
            if let Some(armed) = arm {
                self.ask_armed = armed;
                return KeyAction::None;
            }
            let confirm = self.ask_armed != Armed::No && enter;
            if let Some(ask) = self.asks.pop_front() {
                let _ = ask.reply.send(confirm);
                match self.ask_armed {
                    Armed::Session if confirm => {
                        self.grants.kinds.insert(ask.kind);
                    }
                    Armed::Project if confirm => self.allow_in_project(ask.kind),
                    _ => {}
                }
                self.answer_granted();
            }
            self.reset_ask();
            return KeyAction::None;
        }
        if self.mention.key(k, &mut self.input) {
            return KeyAction::None;
        }
        let mut text = self.input.text().to_owned();
        let taken = self.menu.key(k, &mut text, &self.models);
        if text != self.input.text() {
            self.input.set(text);
        }
        // With a text, the arrow keys move in it.
        let on_map = self.input.is_empty() || matches!(k.code, KeyCode::Esc | KeyCode::Tab);
        if taken || (on_map && self.agents.key(k)) || self.input.key(k) {
            return KeyAction::None;
        }
        match k.code {
            KeyCode::Char('d') if ctrl => return KeyAction::Exit,
            KeyCode::Char('u') if ctrl => {
                self.input.clear();
                self.attached.clear();
            }
            KeyCode::Char('v') if ctrl => return KeyAction::Clipboard,
            KeyCode::Backspace => {
                self.attached.pop();
            }
            KeyCode::Up | KeyCode::Down => {
                if self.input.vertical(k.code == KeyCode::Up) {
                    // Up and Down go on to the next message, not through the commands.
                    self.menu.close();
                }
            }
            KeyCode::Enter if self.fetching == 0 && !self.input.text().trim().is_empty() => {
                let line = self.input.text().trim();
                let local = menu::is_local(line);
                if self.running && !local && (line.starts_with('/') || !self.attached.is_empty()) {
                    // Commands and images wait for the end of the turn.
                    return KeyAction::None;
                }
                let line = self.input.take();
                self.input.remember(line.trim());
                if local {
                    return KeyAction::Local(line.trim().to_owned());
                }
                if !self.running {
                    return KeyAction::Submit(line);
                }
                self.waiting += 1;
                return KeyAction::Tell(line);
            }
            KeyCode::PageUp | KeyCode::PageDown => {
                self.shown_log().scroll_page(k.code == KeyCode::PageUp);
            }
            KeyCode::Home => self.shown_log().set_top(0),
            KeyCode::End => self.shown_log().scroll = Scroll::Follow,
            _ => {}
        }
        KeyAction::None
    }

    /// Run a slash command (the text after `/`). `true`: leave.
    pub(super) fn command(&mut self, agent: &mut Agent, cmd: &str) -> bool {
        let (name, rest) = cmd.split_once(' ').unwrap_or((cmd, ""));
        match name {
            "exit" => return true,
            "mode" => match rest.trim().parse::<Mode>() {
                Ok(m) => {
                    agent.set_mode(m);
                    self.mode = m;
                }
                Err(e) => self.push(Kind::Error, &e.to_string()),
            },
            "style" => match rest.trim() {
                "" => self.push(Kind::Info, &format!("style: {}", agent.styles())),
                list => match list.parse::<Styles>() {
                    Ok(s) => agent.set_styles(s),
                    Err(e) => self.push(Kind::Error, &e.to_string()),
                },
            },
            "usage" => self.push(
                Kind::Info,
                &usage_line(&agent.total(), &agent.meter().total()),
            ),
            _ => self.push(Kind::Error, "unknown command"),
        }
        false
    }
}
