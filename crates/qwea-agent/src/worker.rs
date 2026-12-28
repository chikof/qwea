use std::path::PathBuf;
use std::pin::pin;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use qwea_proc::{SIGKILL, kill_group, scrub_claude_env, terminate_group};
use qwea_wire::{TokenCounts, UsageWire};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::Command;
use tokio::sync::Semaphore;

use crate::agent::{Agent, estimate, millis, show_history};
use crate::approval::Approval;
use crate::claude_stream::{Seen, follow};
use crate::content_block::{ContentBlock, Message, Role};
use crate::event::Event;
use crate::group_guard::GroupGuard;
use crate::instructions::Instructions;
use crate::mcp::Mcp;
use crate::meter::Meter;
use crate::outputs::Outputs;
use crate::profile::Profile;
use crate::provider::Provider;
use crate::recorder::Recorder;
use crate::sandbox::Sandbox;
use crate::session_log::{PastAgent, SessionLog};
use crate::sink::{AgentEvent, Sink, UiEvent};
use crate::style::Styles;
use crate::tool::ToolOutput;
use crate::truncate::head_tail;

/// Longest report handed back to the orchestrator.
const REPORT_MAX: usize = 32 * 1024;
/// Last bytes of `claude` stderr quoted in an error.
const STDERR_TAIL: usize = 2048;
/// How long output still in the pipes is awaited after `claude` exited, e.g. when a helper
/// that escaped the process group holds them open.
const DRAIN_GRACE: Duration = Duration::from_secs(2);

/// What runs a sub-agent.
#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Backend {
    /// A qwea coding agent in this process.
    #[default]
    Native,
    /// The user's own Claude Code CLI.
    ClaudeCode,
}

/// Runs the sub-agents an orchestrator spawns. Sub-agents get none: no nesting.
pub(crate) struct Workers {
    provider: Provider,
    model: Box<str>,
    cwd: PathBuf,
    approval: Approval,
    /// Native workers use the parent's output styles.
    styles: Styles,
    /// The parent's sink: workers show progress the same way (nothing for [`Sink::Null`]).
    sink: Sink,
    slots: Semaphore,
    next: AtomicU32,
    claude: PathBuf,
    timeout: Duration,
    /// Native workers keep long command output with the parent's.
    outputs: Option<Arc<Outputs>>,
    /// Directory for the sessions of workers; `None` when the parent has none.
    sessions: Option<PathBuf>,
    /// The log of the parent.
    recorder: Arc<Recorder>,
    context_window: u64,
    sandbox: Option<Arc<Sandbox>>,
    instructions: Arc<Instructions>,
    profile: Arc<Profile>,
    meter: Arc<Meter>,
    /// Not started: each native worker gets a copy.
    mcp: Mcp,
}

#[derive(Deserialize)]
struct ClaudeResult {
    #[serde(rename = "type")]
    kind: Box<str>,
    #[serde(default)]
    is_error: bool,
    result: Option<Box<str>>,
    usage: Option<UsageWire>,
    /// At API prices, also under a plan.
    total_cost_usd: Option<f64>,
}

impl Workers {
    #[allow(
        clippy::too_many_arguments,
        reason = "one call site, a struct would only rename them"
    )]
    pub(crate) fn new(
        provider: Provider,
        model: Box<str>,
        cwd: PathBuf,
        approval: Approval,
        styles: Styles,
        sink: Sink,
        max_workers: usize,
        claude: PathBuf,
        timeout: Duration,
        outputs: Option<Arc<Outputs>>,
        sessions: Option<PathBuf>,
        recorder: Arc<Recorder>,
        context_window: u64,
        sandbox: Option<Arc<Sandbox>>,
        instructions: Arc<Instructions>,
        profile: Arc<Profile>,
        meter: Arc<Meter>,
    ) -> Self {
        Self {
            provider,
            model,
            cwd,
            approval,
            styles,
            sink,
            // `Semaphore::new` panics above the limit.
            slots: Semaphore::new(max_workers.min(Semaphore::MAX_PERMITS)),
            next: AtomicU32::new(0),
            claude,
            timeout,
            outputs,
            sessions,
            recorder,
            context_window,
            sandbox,
            instructions,
            profile,
            meter,
            mcp: Mcp::default(),
        }
    }

    pub(crate) fn set_mcp(&mut self, mcp: Mcp) {
        self.mcp = mcp;
    }

    /// What native workers use from now on.
    pub(crate) fn set_model(&mut self, provider: Provider, model: Box<str>, context_window: u64) {
        self.provider = provider;
        self.model = model;
        self.context_window = context_window;
    }

    /// Run one worker to its report, once a slot is free. Failures are results.
    pub(crate) async fn run(
        &self,
        title: Option<&str>,
        task: &str,
        backend: Backend,
        model: Option<&str>,
    ) -> ToolOutput {
        // Another model may hold less than the parent's; 200k is what every Claude model has.
        let window = match model {
            Some(m) if *m != *self.model => self.context_window.min(200_000),
            _ => self.context_window,
        };
        let (name, known) = match backend {
            Backend::Native => (model.unwrap_or(&self.model), Some(window)),
            Backend::ClaudeCode => (model.unwrap_or("Claude Code"), None),
        };
        let n = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let title = title.or(task.lines().next()).unwrap_or_default();
        self.recorder.event(&Event::WorkerStart {
            worker: n,
            title,
            task,
            model: name,
            window: known,
        });
        self.sink.send(UiEvent::WorkerStart {
            worker: n,
            title: title.into(),
            task: task.into(),
            model: name.into(),
            window: known,
        });
        // The semaphore is never closed.
        let Ok(_slot) = self.slots.acquire().await else {
            return ToolOutput::err("spawn_agent unavailable");
        };
        let sink = self.sink.worker(n);
        let log = match self.sessions.as_deref().map(SessionLog::create).transpose() {
            Ok(log) => log,
            Err(e) => {
                sink.emit(&AgentEvent::Warning(&format!(
                    "the session of this sub-agent is not recorded: {e}"
                )));
                None
            }
        };
        let session: Option<Box<str>> = log.as_ref().map(|l| l.id().into());
        self.recorder.event(&Event::WorkerRun {
            worker: n,
            session: session.as_deref(),
        });
        self.sink.send(UiEvent::WorkerRun { worker: n });
        let start = Instant::now();
        let (out, context, usd) = match backend {
            Backend::Native => {
                let (out, context) = self.native(task, model, window, sink, log).await;
                (out, context, None)
            }
            Backend::ClaudeCode => {
                let recorder = Recorder::new(log, sink.clone());
                let mut seen = Seen::default();
                let out = self.claude_code(task, model, &sink, &recorder, &mut seen);
                let out = out.await.unwrap_or_else(|| self.timed_out());
                (out, seen.context, cost(&seen.result))
            }
        };
        let ms = millis(start.elapsed());
        self.recorder.event(&Event::WorkerEnd {
            worker: n,
            ms,
            context,
            usd,
            error: out
                .is_error
                .then(|| out.content.lines().next().unwrap_or_default()),
        });
        self.sink.send(UiEvent::WorkerEnd {
            worker: n,
            ms: Some(ms),
            error: out.is_error.then(|| out.content.clone()),
        });
        ToolOutput { session, ..out }
    }

    /// Show the sub-agents of the last turn that had any to a UI, as they ended.
    pub(crate) fn replay(&self) {
        match self.recorder.past_agents() {
            Ok(all) => all.into_iter().for_each(|a| self.replay_one(a)),
            Err(e) => self.sink.emit(&AgentEvent::Warning(&format!(
                "cannot show earlier sub-agents: {e}"
            ))),
        }
    }

    fn replay_one(&self, a: PastAgent) {
        let worker = a.worker;
        let sink = self.sink.worker(worker);
        self.sink.send(UiEvent::WorkerStart {
            worker,
            title: a.title,
            task: a.task,
            model: a.model,
            window: a.window,
        });
        let mut context = 0;
        if let Some(run) = a.run {
            self.sink.send(UiEvent::WorkerRun { worker });
            if let (Some(dir), Some(id)) = (&self.sessions, run.session) {
                match SessionLog::read(dir, &id) {
                    Ok(history) => {
                        show_history(&sink, &history);
                        context = estimate(&history);
                    }
                    Err(e) => sink.emit(&AgentEvent::Warning(&format!(
                        "what this sub-agent did cannot be read: {e}"
                    ))),
                }
            }
        }
        sink.usage(TokenCounts {
            input: a.end.as_ref().map_or(context, |e| e.context),
            ..TokenCounts::default()
        });
        self.sink.send(match a.end {
            Some(e) => UiEvent::WorkerEnd {
                worker,
                ms: Some(e.ms),
                error: e.error,
            },
            None => UiEvent::WorkerEnd {
                worker,
                ms: None,
                error: Some("stopped before it finished".into()),
            },
        });
    }

    fn timed_out(&self) -> ToolOutput {
        ToolOutput::err(format!(
            "worker timed out after {}s",
            self.timeout.as_secs()
        ))
    }

    /// The report, and the tokens in the context at the end.
    async fn native(
        &self,
        task: &str,
        model: Option<&str>,
        window: u64,
        sink: Sink,
        log: Option<SessionLog>,
    ) -> (ToolOutput, u64) {
        let mut provider = self.provider.fork();
        if model.is_some_and(|m| *m != *self.model && !m.starts_with("claude")) {
            // Nobody asked the server whether this one sees.
            provider.blind();
        }
        let mut sub = Agent::sub(
            provider,
            model.unwrap_or(&self.model).into(),
            self.cwd.clone(),
            sink,
            log,
            self.approval,
            self.styles,
            self.outputs.clone(),
            window,
            self.sandbox.clone(),
            self.instructions.clone(),
            self.profile.clone(),
            self.meter.clone(),
        );
        sub.set_mcp(self.mcp.fork());
        // Boxed: `run_turn` runs tools, one of which runs `run_turn` again.
        let turn = Box::pin(sub.run_turn(task.to_owned()));
        let out = match tokio::time::timeout(self.timeout, turn).await {
            Ok(Ok(s)) => ToolOutput::ok(head_tail(&s.text, REPORT_MAX)),
            Ok(Err(e)) => ToolOutput::err(e.to_string()),
            Err(_) => self.timed_out(),
        };
        // Also of a worker that failed.
        let counts = sub.total();
        (ToolOutput { counts, ..out }, sub.used())
    }

    fn claude_command(&self, model: Option<&str>) -> Command {
        let mode = if self.approval == Approval::Yes {
            "acceptEdits"
        } else {
            "dontAsk"
        };
        let mut cmd = Command::new(&self.claude);
        cmd.args([
            "--print",
            "--output-format",
            "stream-json",
            // `--print` takes `stream-json` only with it.
            "--verbose",
            "--no-session-persistence",
            "--permission-mode",
            mode,
        ]);
        if let Some(m) = model {
            cmd.arg(format!("--model={m}"));
        }
        if self.approval == Approval::ReadOnly {
            cmd.args(["--tools", ""]);
        }
        cmd.current_dir(&self.cwd)
            // Uses the user's own subscription login: never an API key or the router.
            // The client keys must not reach the CLI or the tools it runs.
            .env_remove("QWEA_KEY")
            .env_remove("QWEA_ADMIN_KEY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        scrub_claude_env(&mut cmd);
        cmd
    }

    /// `None`: timed out.
    async fn claude_code(
        &self,
        task: &str,
        model: Option<&str>,
        sink: &Sink,
        recorder: &Recorder,
        seen: &mut Seen,
    ) -> Option<ToolOutput> {
        recorder.message(&Message {
            role: Role::User,
            content: vec![ContentBlock::Text { text: task.into() }],
        });
        let mut child = match self.claude_command(model).spawn() {
            Ok(c) => c,
            Err(e) => {
                return Some(ToolOutput::err(format!(
                    "cannot start {}: {e}",
                    self.claude.display()
                )));
            }
        };
        let mut bill = self.meter.claude_run();
        let Some(pgid) = child.id() else {
            return Some(ToolOutput::err("claude exited before it could be watched"));
        };
        let _guard = GroupGuard(pgid);
        let (Some(mut stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Some(ToolOutput::err("cannot capture claude output"));
        };
        let mut err = Vec::new();
        let run = async {
            let mut io = pin!(async {
                tokio::join!(
                    // A write error means claude stopped reading; its output says why.
                    async {
                        stdin.write_all(task.as_bytes()).await.ok();
                        // End of input: claude reads the task to EOF.
                        drop(stdin);
                    },
                    follow(stdout, sink, recorder, seen),
                    tail(stderr, &mut err),
                );
            });
            tokio::select! {
                status = child.wait() => {
                    // Helpers hold the pipes open; end them so the readers finish.
                    let _ = kill_group(pgid, SIGKILL);
                    let _ = tokio::time::timeout(DRAIN_GRACE, &mut io).await;
                    status
                }
                () = &mut io => child.wait().await,
            }
        };
        let ended = tokio::time::timeout(self.timeout, run).await;
        bill.usd = cost(&seen.result);
        match ended {
            Ok(Ok(_)) => Some(report(&seen.result, &err)),
            Ok(Err(e)) => Some(ToolOutput::err(format!("cannot wait for claude: {e}"))),
            Err(_) => {
                terminate_group(&mut child, pgid, Duration::from_secs(2)).await;
                None
            }
        }
    }
}

/// Keep the last `STDERR_TAIL` bytes of `pipe`.
pub(crate) async fn tail(mut pipe: impl AsyncRead + Unpin, buf: &mut Vec<u8>) {
    let mut chunk = [0_u8; 4096];
    while let Ok(n) = pipe.read(&mut chunk).await
        && n > 0
    {
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > 2 * STDERR_TAIL {
            let cut = buf.len() - STDERR_TAIL;
            buf.drain(..cut);
        }
    }
}

/// What the run cost, from the last line that `claude` printed.
fn cost(line: &[u8]) -> Option<f64> {
    serde_json::from_slice::<ClaudeResult>(line)
        .ok()?
        .total_cost_usd
}

/// The worker's report from the last line that `claude` printed.
fn report(line: &[u8], stderr: &[u8]) -> ToolOutput {
    match serde_json::from_slice::<ClaudeResult>(line) {
        Ok(r) if &*r.kind == "result" => {
            let counts = r.usage.map(UsageWire::into_counts).unwrap_or_default();
            let out = if r.is_error {
                ToolOutput::err(
                    r.result
                        .unwrap_or_else(|| "claude reported an error".into()),
                )
            } else {
                ToolOutput::ok(head_tail(
                    r.result.as_deref().unwrap_or_default(),
                    REPORT_MAX,
                ))
            };
            ToolOutput { counts, ..out }
        }
        _ => {
            let from = stderr.len().saturating_sub(STDERR_TAIL);
            ToolOutput::err(format!(
                "claude printed no result\n{}",
                String::from_utf8_lossy(&stderr[from..]).trim()
            ))
        }
    }
}

#[cfg(test)]
mod test {
    use std::time::Duration;

    use super::{Workers, report};
    use crate::approval::Approval;
    use crate::client::Client;
    use crate::recorder::Recorder;
    use crate::sink::Sink;

    #[test]
    fn report_reads_the_result_line() {
        let ok = report(b"{\"type\":\"result\",\"result\":\"done\"}\n", b"");
        assert_eq!((&*ok.content, ok.is_error), ("done", false));
        let bad = report(
            b"{\"type\":\"result\",\"is_error\":true,\"result\":\"boom\"}\n",
            b"",
        );
        assert_eq!((&*bad.content, bad.is_error), ("boom", true));
        let none = report(b"{\"type\":\"system\"}\n", b"oops\n");
        assert_eq!(&*none.content, "claude printed no result\noops");
        assert!(none.is_error);
        assert!(report(b"", b"").is_error);
        let used = report(
            b"{\"type\":\"result\",\"result\":\"x\",\"usage\":{\"input_tokens\":1,\"output_tokens\":2,\"cache_read_input_tokens\":3,\"cache_creation_input_tokens\":4}}\n",
            b"",
        );
        assert_eq!(
            (
                used.counts.input,
                used.counts.output,
                used.counts.cache_read,
                used.counts.cache_write_5m
            ),
            (1, 2, 3, 4)
        );
        let real = report(
            b"{\"type\":\"result\",\"result\":\"x\",\"usage\":{\"input_tokens\":6,\"cache_creation_input_tokens\":24148,\"cache_read_input_tokens\":79120,\"output_tokens\":472,\"cache_creation\":{\"ephemeral_1h_input_tokens\":24148,\"ephemeral_5m_input_tokens\":0}}}\n",
            b"",
        );
        assert_eq!(
            (real.counts.cache_write_1h, real.counts.cache_write_5m),
            (24148, 0)
        );
        assert_eq!(ok.counts, Default::default());
    }

    #[test]
    fn huge_worker_limit_does_not_panic_and_null_sinks_stay_null() {
        let w = Workers::new(
            Client::new("http://127.0.0.1:1", "k")
                .expect("client")
                .into(),
            "m".into(),
            ".".into(),
            Approval::Yes,
            crate::style::Styles::default(),
            Sink::Null,
            usize::MAX,
            "claude".into(),
            Duration::from_secs(1),
            None,
            None,
            Recorder::new(None, Sink::Null).into(),
            200_000,
            None,
            std::sync::Arc::default(),
            std::sync::Arc::default(),
            std::sync::Arc::default(),
        );
        assert_eq!(
            w.slots.available_permits(),
            tokio::sync::Semaphore::MAX_PERMITS
        );
        assert!(matches!(w.sink.worker(1), Sink::Null));
        let t = Sink::Terminal {
            prefix: None,
            deltas: true,
        };
        assert_eq!(t.worker(2).prefix(), "[a2] ");
    }

    #[test]
    fn claude_env_drops_client_keys_and_subscription_overrides() {
        let w = Workers::new(
            Client::new("http://127.0.0.1:1", "k")
                .expect("client")
                .into(),
            "m".into(),
            ".".into(),
            Approval::ReadOnly,
            crate::style::Styles::default(),
            crate::sink::Sink::Null,
            1,
            "claude".into(),
            Duration::from_secs(1),
            None,
            None,
            Recorder::new(None, Sink::Null).into(),
            200_000,
            None,
            std::sync::Arc::default(),
            std::sync::Arc::default(),
            std::sync::Arc::default(),
        );
        let cmd = w.claude_command(Some("opus"));
        let std = cmd.as_std();
        let args: Vec<_> = std.get_args().map(|a| a.to_string_lossy()).collect();
        assert!(
            args.windows(2)
                .any(|w| w == ["--permission-mode", "dontAsk"])
        );
        assert!(args.contains(&"--model=opus".into()));
        assert!(args.windows(2).any(|w| w == ["--tools", ""]));
        let envs: Vec<_> = std.get_envs().collect();
        for key in ["QWEA_KEY", "QWEA_ADMIN_KEY"] {
            assert!(envs.iter().any(|(k, v)| *k == key && v.is_none()));
        }
    }
}
