//! `qwea agent`: chat with a model through the router or the API.

use std::io::{IsTerminal as _, Write as _};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use qwea_agent::{
    Agent, AgentConfig, Approval, Cost, FeedbackLog, Instructions, Mcp, Mode, Profile, Sandbox,
    SessionLog, Sink, Styles, TokenCounts, Undone,
};
use qwea_router::RouterConfig;
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::signal::unix::{SignalKind, signal};

use crate::cli::AgentArgs;
use crate::cli_error::CliError;
use crate::cost;
use crate::models::{Models, Settings, Target};
use crate::saved_approvals::SavedApprovals;

pub(crate) fn usage_line(c: &TokenCounts, cost: &Cost) -> String {
    let cost = cost::long(cost).map(|c| format!(", {c}"));
    format!(
        "[in {} cache-read {} cache-write {} out {}{}]",
        c.input,
        c.cache_read,
        c.cache_write_5m + c.cache_write_1h,
        c.output,
        cost.unwrap_or_default()
    )
}

/// End the answer line. A closed stdout (`qwea agent -p hi | head -c1`) is not an error.
fn end_answer() {
    let _ = writeln!(std::io::stdout());
}

/// `/feedback`, with what follows it.
pub(crate) fn note(log: &FeedbackLog, text: &str) -> Result<&'static str, &'static str> {
    if text.is_empty() {
        Err("say what bothers you: /feedback <text>")
    } else if log.add(text) {
        Ok("noted; `qwea report` lists it")
    } else {
        Err("not kept: this session is not recorded")
    }
}

/// What `/undo` answers.
pub(crate) fn undone(u: &Undone) -> String {
    let list = |what: &str, names: &[String]| {
        (!names.is_empty()).then(|| format!("{what}: {}", names.join(", ")))
    };
    let parts = [
        list("put back", &u.restored),
        list("left alone", &u.skipped),
    ];
    let parts: Vec<_> = parts.into_iter().flatten().collect();
    if parts.is_empty() {
        "nothing to put back: the files are as they were".to_owned()
    } else {
        parts.join("; ")
    }
}

/// `instructions: AGENTS.md, a/AGENTS.md; 3 skills`, or nothing without any.
fn sources(i: &Instructions, cwd: &Path) -> Option<String> {
    let files = i.files.iter();
    let files: Vec<_> = files
        .map(|f| f.strip_prefix(cwd).unwrap_or(f).display().to_string())
        .collect();
    let skills = match i.skills {
        0 => None,
        1 => Some("1 skill".to_owned()),
        n => Some(format!("{n} skills")),
    };
    let parts: Vec<_> = (!files.is_empty())
        .then(|| files.join(", "))
        .into_iter()
        .chain(skills)
        .collect();
    (!parts.is_empty()).then(|| format!("instructions: {}", parts.join("; ")))
}

pub(crate) async fn run(config: &Path, args: &AgentArgs) -> Result<(), CliError> {
    let mut hangup = signal(SignalKind::hangup()).map_err(CliError::Signal)?;
    let mut term = signal(SignalKind::terminate()).map_err(CliError::Signal)?;
    // The session is dropped before a handler runs, which ends the processes it started: they
    // have groups of their own and do not get the signal.
    let code = tokio::select! {
        r = sessions(config, args) => return r,
        _ = hangup.recv() => 129,
        () = async {
            term.recv().await;
            // The full-screen UI ends by itself.
            if crate::tui::running() {
                std::future::pending::<()>().await;
            }
        } => 143,
    };
    if crate::tui::running() {
        crate::tui::restore();
    }
    // Not `return`: a read of stdin that nobody waits for would keep the program alive.
    std::process::exit(code)
}

/// Another session to go on with, in the same terminal.
pub(crate) struct Resume {
    pub(crate) id: Box<str>,
    /// Where it began.
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) mode: Mode,
    pub(crate) styles: Styles,
    /// The last line of its log was cut short and was dropped.
    pub(crate) torn: bool,
}

/// What the next session of the same program must know of those before it.
#[derive(Default)]
struct Before {
    sandbox: Option<Sandbox>,
    torn: bool,
    /// The last one that ended well.
    id: Option<String>,
    /// The model it had at the end.
    target: Option<Target>,
}

/// One session after another, until the user leaves.
async fn sessions(config: &Path, args: &AgentArgs) -> Result<(), CliError> {
    // The next one can be in another directory.
    let absolute = |p: &mut PathBuf| {
        if let Ok(a) = std::path::absolute(&*p) {
            *p = a;
        }
    };
    let (mut config, mut args) = (config.to_owned(), args.clone());
    absolute(&mut config);
    args.profile.iter_mut().for_each(absolute);
    args.allow_write.iter_mut().for_each(absolute);
    if args.claude.components().count() > 1 {
        absolute(&mut args.claude);
    }
    let mut home = RouterConfig::default_path();
    absolute(&mut home);
    let settings = Settings::load(&home.with_file_name("agent.toml"))?;
    args.mode = args.mode.or(settings.mode);
    args.style = args.style.or(settings.style);
    // Only a flag insists on a terminal.
    let terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    args.tui |= settings.tui && args.prompt.is_none() && terminal;
    let mut before = Before::default();
    loop {
        let next = match session(&config, &home, &settings, &args, &mut before).await {
            Ok(Some(next)) => next,
            Ok(None) => return Ok(()),
            Err(e) => {
                if let Some(id) = before.id {
                    eprintln!("session: {id}");
                }
                return Err(e);
            }
        };
        if let Some(dir) = &next.cwd
            && let Err(e) = std::env::set_current_dir(dir)
        {
            eprintln!("session: {}", before.id.unwrap_or_default());
            return Err(CliError::Cwd(e));
        }
        before.torn = next.torn;
        args.resume = Some(next.id.into());
        args.mode = Some(next.mode);
        args.style = Some(next.styles);
        args.image.clear();
    }
}

/// `Some`: the user chose another session.
async fn session(
    config: &Path,
    home: &Path,
    settings: &Settings,
    args: &AgentArgs,
    before: &mut Before,
) -> Result<Option<Resume>, CliError> {
    if args.prompt.as_deref().is_some_and(|p| p.trim().is_empty()) {
        return Err(CliError::EmptyPrompt);
    }
    if args.tui && !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
        return Err(CliError::TuiNeedsTerminal);
    }
    let choose = args.resume.as_deref() == Some("");
    if choose && !args.tui {
        return Err(CliError::NoSessionId);
    }
    // Keeps `bash` children from reading the key out of `/proc/$PPID/environ`.
    if let Err(e) = qwea_proc::set_non_dumpable() {
        eprintln!("warning: could not hide the agent's /proc files from tools: {e}");
    }
    let profile = match &args.profile {
        Some(path) => std::fs::read_to_string(path)
            .map_err(|e| e.to_string())
            .and_then(|t| Profile::parse(&t))
            .map_err(|e| CliError::Profile(path.clone(), e))?,
        None => Profile::default(),
    };
    let mode = args.mode.unwrap_or(Mode::Code);
    let cwd = std::env::current_dir().map_err(CliError::Cwd)?;
    let mut notices = Vec::new();
    let sandbox = if args.no_sandbox {
        None
    } else if qwea_proc::can_confine_writes() {
        // The running program, also after its file was replaced: a build inside the sandbox can
        // do that when qwea works on itself.
        let exe = "/proc/self/exe".into();
        if std::env::home_dir().is_some_and(|h| h.starts_with(&cwd)) {
            notices.push("warning: started in or above your home directory, so the sandbox leaves all of it open to changes".to_owned());
        }
        let mut sandbox = Sandbox::new(exe, &cwd, &args.allow_write).map_err(CliError::Sandbox)?;
        if let Some(earlier) = &before.sandbox {
            sandbox.follow(earlier);
        }
        before.sandbox = Some(sandbox.clone());
        Some(sandbox)
    } else {
        notices.push(
            "warning: no sandbox on this system (it needs Linux 6.2 with Landlock)".to_owned(),
        );
        None
    };
    // Fixed now: what runs in the sandbox could plant another one in a directory of `PATH`.
    let claude = match &sandbox {
        Some(s) => s.program(&args.claude).unwrap_or_else(|| {
            format!("{} (not found outside the sandbox)", args.claude.display()).into()
        }),
        None => args.claude.clone(),
    };
    let (meter, warning) = cost::meter(config);
    notices.extend(warning);
    let mut models = Models::new(settings.clone(), args, config.to_owned(), claude.clone())?;
    if let Some(target) = before.target.take() {
        models.current = target;
    }
    // Before a session file is created: a bad URL or key ends here.
    let connection = models.connect(&models.current).await?;
    notices.extend_from_slice(&connection.warnings);
    let dir = RouterConfig::data_dir().join("sessions");
    let (log, history) = match &args.resume {
        Some(id) if !choose => SessionLog::open(&dir, id)?,
        _ => (SessionLog::create(&dir)?, Vec::new()),
    };
    if log.torn() || std::mem::take(&mut before.torn) {
        notices.push(
            "warning: the last line of the session log was cut short and was dropped".to_owned(),
        );
    }
    if !args.tui {
        eprintln!("session: {}", log.id());
    }
    let approval = if args.yes {
        Approval::Yes
    } else if args.read_only {
        Approval::ReadOnly
    } else {
        Approval::Ask
    };
    let session = log.id().to_owned();
    let (sink, rx) = if args.tui {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (Sink::Channel { tx, worker: None }, Some(rx))
    } else {
        (
            Sink::Terminal {
                prefix: None,
                deltas: true,
            },
            None,
        )
    };
    let config = home.parent().unwrap_or(Path::new(""));
    let mcp_config = config.join("mcp.json");
    let mut term = signal(SignalKind::terminate()).map_err(CliError::Signal)?;
    let (mcp, notes) = tokio::select! {
        r = Mcp::start(&mcp_config, &cwd, sandbox.as_ref()) => r,
        _ = tokio::signal::ctrl_c() => {
            drop(log);
            std::process::exit(130)
        }
        _ = term.recv() => {
            drop(log);
            std::process::exit(143)
        }
    };
    notices.extend(notes);
    if !args.tui {
        for n in &notices {
            eprintln!("{n}");
        }
    }
    let instructions = if args.no_instructions {
        Instructions::default()
    } else {
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        Instructions::load(&cwd, config, home.as_deref())
    };
    let sources = sources(&instructions, &cwd);
    let mut agent = Agent::new(AgentConfig {
        provider: connection.provider,
        model: models.current.model.as_str().into(),
        mode,
        styles: args.style.unwrap_or_default(),
        cwd: cwd.clone(),
        sink,
        log: Some(log),
        history,
        approval,
        max_workers: NonZeroUsize::new(args.max_workers as usize).unwrap_or(NonZeroUsize::MIN),
        claude_binary: claude,
        worker_timeout: Duration::from_secs(args.worker_timeout_mins.saturating_mul(60)),
        context_window: connection.window,
        sandbox: sandbox.clone(),
        instructions,
        profile,
        meter: Arc::new(meter),
    });
    agent.set_mcp(mcp);
    if let Some(s) = sources.as_ref().filter(|_| !args.tui) {
        eprintln!("{s}");
    }
    for path in &args.image {
        let bytes = std::fs::read(path).map_err(|e| CliError::Image(path.clone(), e))?;
        agent.attach(bytes).await?;
    }
    if let Some(prompt) = &args.prompt {
        // The losing branch is dropped before the handler runs, which kills the process
        // group of a running `bash` tool; only then does the process exit.
        let summary = tokio::select! {
            r = agent.run_turn(prompt.clone()) => r?,
            _ = tokio::signal::ctrl_c() => {
                agent.close();
                eprintln!("\ncancelled");
                std::process::exit(130);
            }

        };
        end_answer();
        eprintln!("{}", usage_line(&summary.counts, &summary.cost));
        return Ok(None);
    }
    if let Some(rx) = rx {
        agent.replay();
        let (model, window) = (&models.current.model, connection.window);
        let mut state = crate::tui::State::new(&session, mode, model, window, &cwd);
        if let Some(s) = &sources {
            state.info(s);
        }
        for n in &notices {
            state.info(n);
        }
        let data = RouterConfig::data_dir();
        let saved = SavedApprovals::new(&data, &cwd, sandbox.as_ref());
        if let Some(saved) = saved.filter(|_| approval == Approval::Ask) {
            state.remember(saved);
        }
        let next = crate::tui::run(
            &mut agent,
            &mut models,
            rx,
            state,
            &dir,
            &cwd,
            sandbox,
            approval,
            choose,
        );
        let next = next.await?;
        before.target = Some(models.current);
        if next.is_some() {
            drop(agent);
            before.id = Some(session.clone());
        }
        return Ok(next);
    }
    repl(&mut agent, &mut models).await.map(|()| None)
}

async fn repl(agent: &mut Agent, models: &mut Models) -> Result<(), CliError> {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        eprint!("> ");
        let line = tokio::select! {
            l = lines.next_line() => l.map_err(CliError::Stdin)?,
            _ = tokio::signal::ctrl_c() => {
                agent.close();
                eprintln!();
                // Dropping the read future does not stop tokio's stdin thread, which stays in
                // `read(2)` until the user presses Enter and would keep the runtime from
                // shutting down. Every session message is already flushed to the log.
                std::process::exit(130);
            }
        };
        let Some(line) = line else {
            return Ok(());
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let compact = line == "/compact";
        if !compact && let Some(cmd) = line.strip_prefix('/') {
            let (name, rest) = cmd.split_once(' ').unwrap_or((cmd, ""));
            match name {
                "exit" => return Ok(()),
                "mode" => match rest.trim().parse::<Mode>() {
                    Ok(m) => agent.set_mode(m),
                    Err(e) => eprintln!("{e}"),
                },
                "style" => match rest.trim() {
                    "" => eprintln!("style: {}", agent.styles()),
                    list => match list.parse::<Styles>() {
                        Ok(s) => agent.set_styles(s),
                        Err(e) => eprintln!("{e}"),
                    },
                },
                "usage" => eprintln!("{}", usage_line(&agent.total(), &agent.meter().total())),
                "model" if rest.trim().is_empty() => eprintln!("{}", models.list()),
                "model" => match models.switch(agent, rest.trim()).await {
                    Ok((_, lines)) => eprintln!("{}", lines.join("\n")),
                    Err(e) => eprintln!("{e}"),
                },
                "feedback" => {
                    let answer = note(&agent.feedback(), rest.trim());
                    eprintln!("{}", answer.unwrap_or_else(|e| e));
                }
                "undo" => match agent.undo().await {
                    Ok(u) => eprintln!("{}", undone(&u)),
                    Err(e) => eprintln!("{e}"),
                },
                _ => eprintln!("unknown command"),
            }
            continue;
        }
        let turn = tokio::select! {
            r = async {
                if compact {
                    agent.compact().await
                } else {
                    agent.run_turn(line.to_owned()).await
                }
            } => Some(r),
            _ = tokio::signal::ctrl_c() => {
                if qwea_agent::prompt_pending() {
                    // The approval prompt's stdin read cannot be cancelled and would take the
                    // next line typed. Every session message is already flushed to the log.
                    agent.close();
                    eprintln!();
                    std::process::exit(130);
                }
                None
            }
        };
        match turn {
            Some(Ok(summary)) => {
                end_answer();
                eprintln!("{}", usage_line(&summary.counts, &summary.cost));
            }
            // A failed turn must not end the session: report it and keep the prompt.
            Some(Err(e)) => eprintln!("\nerror: {e}"),
            None => eprintln!("\ncancelled"),
        }
    }
}
