//! A session on the screen: the idle prompt and the turns, one after another.

use std::io::{self, Write as _};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crossterm::event::{
    EnableBracketedPaste, EnableFocusChange, EventStream, KeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use qwea_agent::{
    Agent, AgentError, Approval, Mode, Sandbox, SessionInfo, TurnSummary, UiEvent, Wake, headline,
    span,
};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use super::log::Kind;
use super::look::clean;
use super::notice::Notice;
use super::picture::{Method, Pictures};
use super::rewind::Rewind;
use super::state::State;
use super::step::clock;
use super::terminal::{MOUSE_ON, RUNNING, input_modes_off, running};
use super::ui::{Next, Ui, drive};

use crate::cli_error::CliError;
use crate::command::agent::{Resume, undone, usage_line};
use crate::models::Models;

/// Turns that reminders may start one after another without the user.
const MAX_WAKES: u32 = 25;
/// When a reminder comes back whose turn failed.
const RETRY: Duration = Duration::from_secs(60);

/// Whether a reminder may start a turn.
#[derive(Debug, Default)]
struct Wakes {
    /// Turns started by reminders since the user's last prompt.
    count: u32,
    /// The user stopped a turn: nothing starts again by itself.
    stopped: bool,
}

impl Wakes {
    fn allowed(&self, mode: Mode) -> bool {
        !self.stopped && self.count < MAX_WAKES && mode != Mode::Chat
    }

    /// A turn starts, by a reminder or by the user.
    fn turn(&mut self, woken: bool) {
        if woken {
            self.count += 1;
        } else {
            *self = Self::default();
        }
    }
}

/// The next message to the model that does not come from the user, in the shape [`drive`] waits
/// for.
async fn unasked(wake: &Wake) -> Result<TurnSummary, AgentError> {
    Ok(TurnSummary {
        text: wake.next().await.into(),
        counts: qwea_agent::TokenCounts::default(),
        cost: qwea_agent::Cost::default(),
    })
}

/// `/model`, with its argument.
async fn choose_model(ui: &mut Ui, agent: &mut Agent, models: &mut Models, name: &str) {
    let lines = if name.is_empty() {
        models.list().lines().map(str::to_owned).collect()
    } else {
        match models.switch(agent, name).await {
            Ok((window, lines)) => {
                ui.state.model.clone_from(&models.current.model);
                ui.state.context_window = window;
                lines
            }
            Err(e) => {
                ui.state.push(Kind::Error, &format!("the model stays: {e}"));
                return;
            }
        }
    };
    for line in lines {
        ui.state.push(Kind::Info, &line);
    }
}

/// Go back to before message `index` and show the conversation as it is then.
async fn go_back(ui: &mut Ui, agent: &mut Agent, index: usize) -> Result<(), CliError> {
    ui.state.push(Kind::Info, "going back…");
    ui.draw()?;
    let back = match agent.rewind(index).await {
        Ok(back) => back,
        Err(e) => {
            ui.state.push(Kind::Error, &format!("error: {e}"));
            return Ok(());
        }
    };
    ui.drain();
    ui.state.restart();
    agent.replay();
    ui.drain();
    ui.probe_git();
    match &back.files {
        Ok(files) => ui.state.push(Kind::Info, &undone(files)),
        Err(why) => ui.state.push(Kind::Info, why),
    }
    if back.images {
        ui.state
            .push(Kind::Info, "attach the images again if you need them");
    }
    ui.state.input.give_back(clean(&back.text, true).trim());
    Ok(())
}

/// How the full-screen UI ends.
enum Leave {
    Exit,
    /// With this exit code.
    Signalled(i32),
    /// `true`: its last line was cut short.
    Resume(SessionInfo, bool),
}

/// Idle prompt, slash commands and turns, until the user leaves. `Some`: a signal ended it, with
/// the exit code it stands for.
async fn session_loop(
    ui: &mut Ui,
    agent: &mut Agent,
    models: &mut Models,
) -> Result<Leave, CliError> {
    // What the last turn did not get to read.
    let mut unread = None;
    let wake = ui.wake.clone();
    let mut wakes = Wakes::default();
    loop {
        let mut automatic = unread.is_some();
        let mut woken = false;
        let allowed =
            wakes.allowed(ui.state.mode) && ui.state.picker.is_none() && ui.state.rewind.is_none();
        let next = async {
            if !allowed {
                std::future::pending::<()>().await;
            }
            unasked(&wake).await
        };
        let line = match unread.take() {
            Some(line) => line,
            None => match drive(ui, next).await? {
                Next::Submit(line) => line,
                Next::Done(Ok(note)) => {
                    automatic = true;
                    woken = true;
                    note.text.into()
                }
                Next::Signalled(code) => return Ok(Leave::Signalled(code)),
                Next::Exit => return Ok(Leave::Exit),
                Next::Resume(s) => match ui.refusal(&s) {
                    Ok(torn) => return Ok(Leave::Resume(s, torn)),
                    Err(why) => {
                        ui.state.picker = None;
                        ui.state
                            .push(Kind::Error, &format!("cannot continue it: {why}"));
                        continue;
                    }
                },
                Next::Rewind(i) => {
                    go_back(ui, agent, i).await?;
                    continue;
                }
                Next::Done(Err(_)) | Next::Cancelled => continue,
            },
        };
        let line = line.trim().to_owned();
        if let Some(query) = line.strip_prefix("/resume")
            && (query.is_empty() || query.starts_with(' '))
        {
            ui.list_sessions(query.trim()).await;
            continue;
        }
        if line == "/rewind" {
            let prompts = agent.prompts();
            if prompts.is_empty() {
                let text = "there is no message to go back to since the conversation began or was summarized";
                ui.state.push(Kind::Info, text);
            } else {
                ui.state.rewind = Some(Rewind::new(prompts));
            }
            continue;
        }
        // Only what the user wrote looks like it.
        let kind = if woken { Kind::Progress } else { Kind::Prompt };
        ui.state.push(kind, headline(&line));
        if !woken {
            ui.state.agents.open = false;
        }
        if !line.starts_with('/') && !woken {
            ui.state.set_title(&line);
        }
        if let Some(name) = line.strip_prefix("/model")
            && (name.is_empty() || name.starts_with(' '))
        {
            choose_model(ui, agent, models, name.trim()).await;
            continue;
        }
        let compact = line == "/compact";
        let undo = line == "/undo";
        if !compact
            && !undo
            && let Some(cmd) = line.strip_prefix('/')
        {
            if ui.state.command(agent, cmd) {
                return Ok(Leave::Exit);
            }
            continue;
        }
        let prompt = line.clone();
        let again = line.clone();
        let scroll = ui.state.log.scroll;
        ui.state.begin_turn();
        if woken {
            // The user may be reading something further up.
            ui.state.log.scroll = scroll;
        }
        if !compact && !undo {
            ui.state.tasks.turn_begins();
            wakes.turn(woken);
        }
        // The turn future holds `agent` until `drive` returns and drops it, which kills a
        // running `bash` tool's process group before anything below runs.
        let next = if compact {
            drive(ui, agent.compact()).await?
        } else if undo {
            let undo = async {
                agent.undo().await.map(|u| TurnSummary {
                    text: undone(&u).into(),
                    counts: qwea_agent::TokenCounts::default(),
                    cost: qwea_agent::Cost::default(),
                })
            };
            drive(ui, undo).await?
        } else {
            // Images wait for the prompt the user is still writing.
            let images = if automatic {
                Vec::new()
            } else {
                std::mem::take(&mut ui.state.attached)
            };
            let turn = async {
                for bytes in images {
                    agent.attach(bytes).await?;
                }
                agent.run_turn(line).await
            };
            drive(ui, turn).await?
        };
        ui.state.running = false;
        let took = ui.state.turn_start.elapsed();
        ui.drain();
        if matches!(next, Next::Done(Ok(_))) {
            ui.state.log.end_thinking();
        }
        ui.state.asks.clear();
        ui.probe_git();
        ui.state.waiting = 0;
        let rest = ui.inbox.take().join("\n");
        if !rest.is_empty() {
            if matches!(next, Next::Done(Ok(_))) {
                unread = Some(rest);
            } else {
                // The turn was stopped or failed: the user decides what to do with it.
                ui.state.input.give_back(clean(&rest, true).trim());
            }
        }
        if let Next::Done(r) = &next
            // What the user said meanwhile starts the next turn.
            && unread.is_none()
            && ui.notice.turn(took, Instant::now())
        {
            let end = if r.is_ok() { "done" } else { "failed" };
            ui.notify(&format!("{end} after {}", clock(took)));
        }
        match next {
            Next::Done(Ok(s)) if undo => ui.state.push(Kind::Info, &s.text),
            Next::Done(Ok(summary)) => ui
                .state
                .push(Kind::Info, &usage_line(&summary.counts, &summary.cost)),
            Next::Done(Err(e)) => {
                ui.state.fail_running();
                if matches!(e, AgentError::Image(_)) {
                    // Nothing was sent: let the user try without the image.
                    ui.state.input.give_back(&prompt);
                }
                ui.state.push(Kind::Error, &format!("error: {e}"));
                // The conversation, or the next prompt, still has the output of a command.
                let note = match headline(&again) {
                    whole if whole == again => again,
                    job => format!("{job} The turn about it failed. Look at its result above."),
                };
                if woken && wake.reminders.add(RETRY, note.into()) {
                    let text = format!("the reminder comes back in {}", span(RETRY));
                    ui.state.push(Kind::Info, &text);
                }
            }
            Next::Cancelled => {
                ui.state.fail_running();
                // The step that was stopped is not part of the conversation.
                ui.state.tasks.set(agent.tasks());
                ui.state.push(Kind::Error, "cancelled");
                wakes.stopped = true;
            }
            Next::Exit => return Ok(Leave::Exit),
            Next::Signalled(code) => return Ok(Leave::Signalled(code)),
            Next::Submit(_) | Next::Resume(_) | Next::Rewind(_) => {}
        }
        if !wakes.allowed(Mode::Code)
            && !(wake.reminders.waiting().is_empty() && wake.jobs.running().is_empty())
        {
            let text =
                "reminders and background commands do not start a turn until your next message";
            ui.state.push(Kind::Info, text);
        }
    }
}

/// Run the full-screen UI until the user leaves or, with `Some`, wants another session. `choose`:
/// begin with the list of them. The terminal is restored on every exit path.
#[allow(
    clippy::too_many_arguments,
    reason = "one call site, a struct would only rename them"
)]
pub(crate) async fn run(
    agent: &mut Agent,
    models: &mut Models,
    rx: UnboundedReceiver<UiEvent>,
    mut state: State,
    sessions: &Path,
    cwd: &Path,
    sandbox: Option<Sandbox>,
    approval: Approval,
    choose: bool,
) -> Result<Option<Resume>, CliError> {
    state.pictures = Pictures::new(Method::detect(sandbox.as_ref()));
    state.approval = approval;
    state.meter = agent.meter().clone();
    state.models = models.commands();
    let session = state.session.clone();
    let sigterm = signal(SignalKind::terminate()).map_err(CliError::Signal)?;
    let sigint = signal(SignalKind::interrupt()).map_err(CliError::Signal)?;
    RUNNING.store(true, Ordering::Relaxed);
    // Installs a panic hook that restores the terminal.
    let terminal = ratatui::try_init().map_err(CliError::Terminal)?;
    let mut out = io::stdout();
    // Terminals that know it tell Shift-Enter from Enter; the others ignore it.
    let keys = PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES);
    let modes = crossterm::execute!(out, EnableBracketedPaste, EnableFocusChange, keys)
        .and_then(|()| out.write_all(MOUSE_ON.as_bytes()))
        .and_then(|()| out.flush());
    if let Err(e) = modes {
        input_modes_off();
        ratatui::restore();
        return Err(CliError::Terminal(e));
    }
    // ratatui's panic hook restores the terminal but leaves bracketed paste on.
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if running() {
                input_modes_off();
            }
            prev(info);
        }));
    });
    let (git_tx, git_rx) = unbounded_channel();
    let (image_tx, image_rx) = unbounded_channel();
    let (files_tx, files_rx) = unbounded_channel();
    let mut ui = Ui {
        terminal,
        events: EventStream::new(),
        rx,
        sigterm,
        sigint,
        state,
        notice: Notice::new(models.notify(), Instant::now()),
        sessions: sessions.to_path_buf(),
        cwd: cwd.to_path_buf(),
        sandbox,
        git_tx,
        git_rx,
        git_busy: false,
        inbox: agent.inbox(),
        feedback: agent.feedback(),
        wake: agent.enable_wake(),
        image_tx,
        image_rx,
        files_tx,
        files_rx,
        files_busy: false,
    };
    ui.probe_git();
    if choose {
        ui.list_sessions("").await;
    }
    let r = session_loop(&mut ui, agent, models).await;
    let mode = ui.state.mode;
    // Best effort: a terminal that is gone needs no cleanup.
    let _ = std::io::stdout().write_all(&ui.state.pictures.clear());
    // Dropping the terminal shows the cursor again; `exit` below would skip that.
    drop(ui);
    input_modes_off();
    ratatui::restore();
    RUNNING.store(false, Ordering::Relaxed);
    match r {
        Ok(Leave::Resume(s, torn)) => {
            return Ok(Some(Resume {
                id: s.id,
                cwd: s.cwd,
                mode,
                styles: agent.styles(),
                torn,
            }));
        }
        // Without a word in it there is nothing to resume.
        _ if std::fs::metadata(sessions.join(format!("{session}.jsonl")))
            .is_ok_and(|m| m.len() > 0) =>
        {
            eprintln!("session: {session}");
        }
        _ => {}
    }
    if let Leave::Signalled(code) = r? {
        agent.close();
        std::process::exit(code);
    }
    Ok(None)
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn reminders_stop_waking_without_the_user() {
        let mut w = Wakes::default();
        assert!(w.allowed(Mode::Code) && !w.allowed(Mode::Chat));
        for _ in 0..25 {
            assert!(w.allowed(Mode::Code));
            w.turn(true);
        }
        assert!(!w.allowed(Mode::Code));
        w.turn(false);
        assert!(w.allowed(Mode::Orchestrate));
        w.stopped = true;
        assert!(!w.allowed(Mode::Code));
    }
}
