use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use qwea_proc::{SIGKILL, SIGUSR2, kill_group, terminate_group};
use serde::Deserialize;
use serde_json::value::RawValue;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::{Child, Command};

use crate::approval::Approval;
use crate::compress::compress;
use crate::group_guard::GroupGuard;
use crate::outputs::{Outputs, Spill};
use crate::reminders::span;
use crate::tool::{ToolCtx, ToolOutput, approve, parse};
use crate::truncate::head_tail;

pub(crate) const DESCRIPTION: &str = "Run a shell command (`sh -c`) in the working directory. Returns the exit status, stdout and stderr; long output is truncated in the middle and the path of a file with all of it is given. ANSI escapes are stripped, a line redrawn with `\\r` shows its final state, and a run of 3 or more identical lines appears once with ` [×N]`. `Permission denied` when changing a file outside this repository or directory, /tmp and build caches is the sandbox: do not work around it, tell the user.";

pub(crate) const SCHEMA: &str = r#"{"type":"object","properties":{"command":{"type":"string"},"timeout_secs":{"type":"integer","minimum":1,"maximum":600,"description":"Default 120."}},"required":["command"]}"#;

/// [`SCHEMA`] with `background`, for an agent that something can wake.
pub(crate) fn background_schema() -> Box<RawValue> {
    let schema = r#"{"type":"object","properties":{"command":{"type":"string"},"timeout_secs":{"type":"integer","minimum":1,"maximum":86400,"description":"Default 120, at most 600. With background: default 3600."},"background":{"type":"boolean","description":"Return at once and get the result as a message when the command ends. To read output before that, redirect it to a file."}},"required":["command"]}"#;
    RawValue::from_string(schema.to_owned()).expect("schema is valid JSON")
}

const DEFAULT_TIMEOUT: u64 = 120;
const MAX_TIMEOUT: u64 = 600;
const DEFAULT_BACKGROUND: u64 = 60 * 60;
const MAX_BACKGROUND: u64 = 24 * 60 * 60;
/// First bytes kept per pipe: the command's own header or first error.
const HEAD_CAP: usize = 64 * 1024;
/// Last bytes kept per pipe: where a failed build or test run says what went wrong. What lies
/// between is read and dropped, so the child never blocks on a full pipe.
const TAIL_CAP: usize = 2 * 1024 * 1024;
/// How long output still in the pipes is awaited after the shell exited, e.g. when a daemon
/// that escaped the process group holds them open.
const DRAIN_GRACE: Duration = Duration::from_secs(2);

#[derive(Deserialize)]
struct In {
    command: String,
    timeout_secs: Option<u64>,
    #[serde(default)]
    background: bool,
}

/// Bytes of stdout and stderr the model gets.
#[derive(Clone, Copy)]
struct Limits {
    passed: (usize, usize),
    failed: (usize, usize),
}

impl Limits {
    fn of(ctx: &ToolCtx<'_>) -> Self {
        // Leaves room for the paths of the saved output, which must not be cut out.
        let limits =
            |stdout: usize, stderr: usize| (stdout.min(ctx.budget / 2), stderr.min(ctx.budget / 4));
        Self {
            passed: limits(ctx.bash.stdout, ctx.bash.stderr),
            failed: limits(ctx.bash.failed_stdout, ctx.bash.failed_stderr),
        }
    }
}

/// The start and the end of what a pipe delivered.
#[derive(Default)]
struct Capture<'a> {
    /// Where to keep everything once there is more than the given size, and the stream's name.
    outputs: Option<(&'a Outputs, &'static str, usize)>,
    spill: Option<Spill>,
    head: Vec<u8>,
    tail: Vec<u8>,
    /// Bytes dropped between `head` and `tail`.
    dropped: usize,
}

impl<'a> Capture<'a> {
    fn new(outputs: Option<&'a Outputs>, name: &'static str, max: usize) -> Self {
        Self {
            outputs: outputs.map(|o| (o, name, max)),
            ..Self::default()
        }
    }

    fn push(&mut self, mut bytes: &[u8]) {
        if let Some((outputs, name, max)) = self.outputs
            && self.head.len() + self.tail.len() + bytes.len() > max
        {
            self.outputs = None;
            self.spill = outputs.create(name);
            if let Some(s) = &mut self.spill {
                s.write(&self.head);
                s.write(&self.tail);
            }
        }
        if let Some(s) = &mut self.spill {
            s.write(bytes);
        }
        let room = HEAD_CAP - self.head.len();
        let (first, rest) = bytes.split_at(room.min(bytes.len()));
        self.head.extend_from_slice(first);
        bytes = rest;
        self.tail.extend_from_slice(bytes);
        // Trim in batches so the front is not shifted on every chunk.
        if self.tail.len() > 2 * TAIL_CAP {
            let cut = self.tail.len() - TAIL_CAP;
            self.tail.drain(..cut);
            self.dropped += cut;
        }
    }

    /// Head and tail joined, and the bytes between them that were dropped.
    fn finish(mut self) -> (Vec<u8>, usize) {
        if self.tail.len() > TAIL_CAP {
            let cut = self.tail.len() - TAIL_CAP;
            self.tail.drain(..cut);
            self.dropped += cut;
        }
        self.head.extend_from_slice(&self.tail);
        (self.head, self.dropped)
    }
}

async fn drain(mut pipe: impl AsyncRead + Unpin, cap: &mut Capture<'_>) {
    let mut chunk = [0_u8; 8192];
    while let Ok(n) = pipe.read(&mut chunk).await
        && n > 0
    {
        cap.push(&chunk[..n]);
    }
}

fn section(out: &mut String, title: &str, mut cap: Capture<'_>, max: usize) {
    let spill = cap.spill.take();
    let (bytes, dropped) = cap.finish();
    if bytes.is_empty() {
        return;
    }
    out.push_str("--- ");
    out.push_str(title);
    out.push_str(" ---\n");
    if dropped > 0 {
        out.push_str(&format!(
            "[{dropped} raw bytes dropped from the middle of the output]\n"
        ));
    }
    let text = String::from_utf8_lossy(&bytes);
    let text = compress(&text);
    out.push_str(&head_tail(&text, max));
    if !out.ends_with('\n') {
        out.push('\n');
    }
    if (dropped > 0 || text.len() > max)
        && let Some(note) = spill.and_then(Spill::keep)
    {
        out.push_str(&note);
    }
}

/// `cmd`, a shell, ready to start.
fn prepare(cmd: impl Into<Command>, cwd: &Path) -> Command {
    let mut cmd = cmd.into();
    cmd.current_dir(cwd)
        // The shell must not be able to read the keys back (`env`) and leak them into the
        // conversation and the session log.
        .env_remove("QWEA_KEY")
        .env_remove("QWEA_ADMIN_KEY")
        .env_remove("ANTHROPIC_OAUTH_TOKEN")
        .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
        // Bun, among others, prints shorter test reports to an agent.
        .env("AGENT", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    cmd
}

pub(crate) async fn run(input: &RawValue, ctx: &ToolCtx<'_>) -> ToolOutput {
    let i: In = match parse(input) {
        Ok(i) => i,
        Err(e) => return e,
    };
    let jobs = match (i.background, ctx.wake) {
        (false, _) => None,
        (true, Some(w)) if w.jobs.full() => {
            return ToolOutput::err("too many commands run in the background");
        }
        (true, Some(w)) => Some(&w.jobs),
        (true, None) => return ToolOutput::err("background is not available here"),
    };
    let how = if jobs.is_some() {
        "run in the background"
    } else {
        "run"
    };
    let limits = Limits::of(ctx);
    // Most commands only look. Such a one needs no question, and one that tries more is stopped
    // before it did anything.
    if let Some(sandbox) = ctx.sandbox
        && jobs.is_none()
        && ctx.approval == Approval::Ask
        && !ctx.sink.allows("commands").await
    {
        let cmd = prepare(sandbox.look_only(&i.command), ctx.cwd);
        let secs = i.timeout_secs.unwrap_or(DEFAULT_TIMEOUT);
        let outputs = ctx.outputs.map(|o| &**o);
        let secs = secs.clamp(1, MAX_TIMEOUT);
        if let Ok((child, pgid)) = start(cmd)
            && let Some(looked) = follow(child, pgid, outputs, limits, secs, true).await
        {
            return looked;
        }
    }
    if let Err(denied) = approve(ctx, "commands", &format!("{how}: {}", i.command)).await {
        return denied;
    }
    let (default, max) = if jobs.is_some() {
        (DEFAULT_BACKGROUND, MAX_BACKGROUND)
    } else {
        (DEFAULT_TIMEOUT, MAX_TIMEOUT)
    };
    let secs = i.timeout_secs.unwrap_or(default).clamp(1, max);
    let cmd = ctx.sandbox.map_or_else(
        || {
            let mut cmd = std::process::Command::new("sh");
            cmd.arg("-c").arg(&i.command);
            cmd
        },
        |s| s.shell(&i.command),
    );
    let (child, pgid) = match start(prepare(cmd, ctx.cwd)) {
        Ok(started) => started,
        Err(e) => return e,
    };
    let Some(jobs) = jobs else {
        let outputs = ctx.outputs.map(|o| &**o);
        return run_to_end(child, pgid, outputs, limits, secs).await;
    };
    let outputs = ctx.outputs.cloned();
    let id = jobs.start(pgid, &i.command, async move {
        run_to_end(child, pgid, outputs.as_deref(), limits, secs).await
    });
    ToolOutput::ok(format!(
        "Background job {id} started. You get its result when it ends, after {} at most. To stop it: kill -- -{pgid}",
        span(Duration::from_secs(secs))
    ))
}

/// The running shell and its process group.
fn start(mut cmd: Command) -> Result<(Child, u32), ToolOutput> {
    let child = cmd
        .spawn()
        .map_err(|e| ToolOutput::err(format!("cannot start sh: {e}")))?;
    let pgid = child
        .id()
        .ok_or_else(|| ToolOutput::err("command exited before it could be watched"))?;
    Ok((child, pgid))
}

async fn run_to_end(
    child: Child,
    pgid: u32,
    outputs: Option<&Outputs>,
    limits: Limits,
    secs: u64,
) -> ToolOutput {
    follow(child, pgid, outputs, limits, secs, false)
        .await
        .expect("only a look can be stopped for wanting more")
}

/// Read what `child`, the leader of group `pgid`, prints until it ends, for `secs` at most.
/// `None` when it may only `look` and wanted more.
async fn follow(
    mut child: Child,
    pgid: u32,
    outputs: Option<&Outputs>,
    Limits { passed, failed }: Limits,
    secs: u64,
    look: bool,
) -> Option<ToolOutput> {
    let _guard = GroupGuard(pgid);
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Some(ToolOutput::err("cannot capture command output"));
    };
    // Which of them applies shows only at the end; until then keep what either would cut.
    let mut out = Capture::new(outputs, "stdout", passed.0.min(failed.0));
    let mut err = Capture::new(outputs, "stderr", passed.1.min(failed.1));
    let run = async {
        let mut pipes = std::pin::pin!(async {
            tokio::join!(drain(stdout, &mut out), drain(stderr, &mut err));
        });
        tokio::select! {
            status = child.wait() => {
                // Background children hold the pipes open; end them so the readers finish.
                let _ = kill_group(pgid, SIGKILL);
                // A daemon that left the group still holds the pipes: take what arrived.
                let _ = tokio::time::timeout(DRAIN_GRACE, &mut pipes).await;
                status
            }
            () = &mut pipes => child.wait().await,
        }
    };
    let status = tokio::time::timeout(Duration::from_secs(secs), run).await;
    let mut content = String::new();
    let mut exit = None;
    let is_error = match status {
        // Killed: it ran out of memory, or the command got at what watches it.
        Ok(Ok(s)) if look && matches!(s.signal(), Some(SIGUSR2 | SIGKILL)) => return None,
        Ok(Ok(s)) => {
            exit = s.code();
            match (s.code(), s.signal()) {
                (Some(c), _) => content.push_str(&format!("exit: {c}\n")),
                (None, Some(sig)) => content.push_str(&format!("exit: signal {sig}\n")),
                (None, None) => content.push_str("exit: unknown\n"),
            }
            !s.success()
        }
        Ok(Err(e)) => {
            return Some(ToolOutput::err(format!("cannot wait for command: {e}")));
        }
        Err(_) => {
            terminate_group(&mut child, pgid, Duration::from_secs(2)).await;
            content.push_str(&format!("timed out after {secs}s\n"));
            true
        }
    };
    let (out_max, err_max) = if is_error { failed } else { passed };
    section(&mut content, "stdout", out, out_max);
    section(&mut content, "stderr", err, err_max);
    Some(ToolOutput {
        content: content.into(),
        images: Vec::new(),
        is_error,
        counts: Default::default(),
        exit,
        session: None,
    })
}

#[cfg(test)]
mod test {
    use std::path::Path;

    use super::{Capture, HEAD_CAP, TAIL_CAP, prepare};

    #[test]
    fn client_keys_are_removed_from_the_shell_env() {
        let cmd = prepare(std::process::Command::new("env"), Path::new("."));
        let envs: Vec<_> = cmd.as_std().get_envs().collect();
        for key in [
            "QWEA_KEY",
            "QWEA_ADMIN_KEY",
            "ANTHROPIC_OAUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
        ] {
            assert!(
                envs.iter().any(|(k, v)| *k == key && v.is_none()),
                "{key} not removed"
            );
        }
    }

    #[test]
    fn capture_keeps_head_and_tail() {
        let mut c = Capture::default();
        let total = HEAD_CAP + 5 * TAIL_CAP;
        let data: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
        for chunk in data.chunks(8192) {
            c.push(chunk);
        }
        let (bytes, dropped) = c.finish();
        assert_eq!(bytes.len() + dropped, total);
        assert_eq!(bytes[..HEAD_CAP], data[..HEAD_CAP]);
        assert_eq!(bytes[HEAD_CAP..], data[total - TAIL_CAP..]);
    }
}
