//! `/claude-cli`: a text-only `/v1/messages` served by the local, unmodified `claude` binary,
//! which uses its own subscription login. qwea never sees that credential.

use std::borrow::Cow;
use std::convert::Infallible;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, StatusCode, header};
use qwea_ledger::Backend;
use qwea_wire::TokenCounts;
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::value::RawValue;
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, AsyncReadExt as _};
use tokio::io::{AsyncWriteExt as _, BufReader};
use tokio::process::{Child, ChildStderr, Command};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::accounting::{CLIENT_CLOSED, ClientGoneGuard, RecordTemplate, millis};
use crate::api_error::api_error;
use crate::app::App;
use crate::config::ClaudeCliConfig;
use crate::proxy::{MAX_REQUEST_BYTES, unauthorized};
use crate::tap_body::{BodyKind, TapBody};

/// The CLI's own stdin limit.
const MAX_PROMPT_BYTES: usize = 10 * 1024 * 1024;
/// Linux `MAX_ARG_STRLEN` (128 KiB, including the NUL) minus the `--system-prompt=` prefix.
const MAX_SYSTEM_BYTES: usize = 128 * 1024 - 1 - "--system-prompt=".len();
/// Longest accepted model id; real ones are under 100 bytes.
const MAX_MODEL_BYTES: usize = 1024;
/// Largest `--output-format json` result read.
const MAX_RESULT_BYTES: usize = 32 * 1024 * 1024;
/// Longest `stream-json` stdout line kept; longer lines are skipped.
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
/// Tail of the CLI's stderr kept for error messages.
const STDERR_TAIL_BYTES: usize = 2048;
/// How long the process group gets after SIGTERM before SIGKILL.
const TERM_GRACE: Duration = Duration::from_secs(2);
/// Ledger account label of every claude-cli row.
const ACCOUNT: &str = "claude-cli";
/// Used when the request has no `system`: the CLI would otherwise use its own coding-agent prompt,
/// and an empty `--system-prompt` is not documented to be accepted.
const DEFAULT_SYSTEM: &str = "You are a helpful assistant.";
/// The configured binary and its concurrency slots.
pub(crate) struct ClaudeCli {
    binary: PathBuf,
    slots: Arc<Semaphore>,
}

impl ClaudeCli {
    pub(crate) fn new(cfg: &ClaudeCliConfig) -> Self {
        Self {
            binary: cfg.binary.clone(),
            slots: Arc::new(Semaphore::new(cfg.max_concurrency)),
        }
    }
}

#[derive(Deserialize)]
struct CliRequest {
    model: String,
    #[serde(default)]
    stream: bool,
    system: Option<Content>,
    messages: Vec<Message>,
    tools: Option<Vec<IgnoredAny>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Role {
    User,
    Assistant,
}

#[derive(Deserialize)]
struct Message {
    role: Role,
    content: Content,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Content {
    Text(String),
    Blocks(Vec<Block>),
}

#[derive(Deserialize)]
struct Block {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    text: String,
}

impl Content {
    /// The plain text. Thinking blocks are dropped; any other non-text block is refused.
    fn text(&self) -> Result<Cow<'_, str>, String> {
        let blocks = match self {
            Self::Text(s) => return Ok(Cow::Borrowed(s)),
            Self::Blocks(b) => b,
        };
        let mut parts = Vec::with_capacity(blocks.len());
        for b in blocks {
            match b.kind.as_str() {
                "text" => parts.push(b.text.as_str()),
                "thinking" | "redacted_thinking" => {}
                other => {
                    return Err(format!(
                        "`{other}` content blocks are not supported by the claude-cli backend (text only)"
                    ));
                }
            }
        }
        Ok(Cow::Owned(parts.join("\n")))
    }
}

/// One user message is sent as is; a conversation becomes `Human:` / `Assistant:` blocks. Lossy:
/// the model sees one user turn.
fn flatten(messages: &[Message]) -> Result<String, String> {
    if let [only] = messages
        && matches!(only.role, Role::User)
    {
        return Ok(only.content.text()?.into_owned());
    }
    let mut out = String::new();
    for m in messages {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(match m.role {
            Role::User => "Human: ",
            Role::Assistant => "Assistant: ",
        });
        out.push_str(&m.content.text()?);
    }
    Ok(out)
}

/// A request that failed, before any response byte (JSON error) or mid-stream (SSE `error`).
struct Failure {
    status: StatusCode,
    kind: &'static str,
    message: String,
}

impl Failure {
    fn api(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_GATEWAY,
            kind: "api_error",
            message: message.into(),
        }
    }

    fn timeout() -> Self {
        Self {
            status: StatusCode::GATEWAY_TIMEOUT,
            kind: "timeout_error",
            message: "claude did not finish within upstream_timeout_secs".to_owned(),
        }
    }

    /// A CLI-reported failure, classified by the API status of the error that ended the turn
    /// (`api_error_status`), else by the CLI's error category (`rate_limit`, `overloaded`), so
    /// clients apply their usual retry rules. Anything else stays `502`.
    fn cli(api_status: Option<u16>, category: Option<&str>, message: String) -> Self {
        let (status, kind) = if api_status == Some(429) || category == Some("rate_limit") {
            (StatusCode::TOO_MANY_REQUESTS, "rate_limit_error")
        } else if api_status == Some(529) || category == Some("overloaded") {
            (
                StatusCode::from_u16(529).unwrap_or(StatusCode::BAD_GATEWAY),
                "overloaded_error",
            )
        } else {
            (StatusCode::BAD_GATEWAY, "api_error")
        };
        Self {
            status,
            kind,
            message,
        }
    }

    fn response(&self) -> Response {
        api_error(self.status, self.kind, &self.message)
    }

    /// The same error as an SSE `error` event, for a stream already under way.
    fn sse(&self) -> Bytes {
        let body = serde_json::json!({
            "type": "error",
            "error": { "type": self.kind, "message": self.message },
        });
        Bytes::from(format!("event: error\ndata: {body}\n\n"))
    }
}

/// Removed with everything in it when dropped.
struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new() -> std::io::Result<Self> {
        let n = getrandom::u64().map_err(std::io::Error::other)?;
        let path = std::env::temp_dir().join(format!("qwea-claude-{n:016x}"));
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A spawned `claude` and what it holds. Fields drop in order: the slot and the working
/// directory go only after the process is gone.
struct Proc {
    child: Child,
    /// The group id, kept from spawn: after the leader is reaped, `child.id()` is `None`
    /// but processes it started may still be running in the group.
    pgid: u32,
    stderr: Option<JoinHandle<Vec<u8>>>,
    _permit: OwnedSemaphorePermit,
    _dir: ScratchDir,
}

impl Proc {
    /// End the run: see [`qwea_proc::terminate_group`].
    async fn terminate(&mut self) {
        qwea_proc::terminate_group(&mut self.child, self.pgid, TERM_GRACE).await;
    }

    /// The last [`STDERR_TAIL_BYTES`] of stderr, once the process has ended.
    async fn stderr_tail(&mut self) -> String {
        let Some(h) = self.stderr.take() else {
            return String::new();
        };
        // A grandchild may hold stderr open; do not wait for it.
        match tokio::time::timeout(Duration::from_millis(200), h).await {
            Ok(Ok(b)) => String::from_utf8_lossy(&b).trim().to_owned(),
            _ => String::new(),
        }
    }

    async fn exited(&mut self, status: ExitStatus, what: &str) -> Failure {
        let tail = self.stderr_tail().await;
        if !tail.is_empty() {
            tracing::warn!(%status, stderr = %tail, "claude failed");
        }
        let mut m = if status.success() {
            format!("claude {what}")
        } else {
            format!("claude exited with {status}")
        };
        if !tail.is_empty() {
            m.push_str(": ");
            m.push_str(&tail);
        }
        Failure::api(m)
    }
}

impl Drop for Proc {
    /// Backstop for a panicking or cancelled [`drive`]: `kill_on_drop` reaches only the
    /// leader, so also SIGKILL the group. After a normal [`Proc::terminate`] the group is
    /// already empty and this is an ESRCH no-op.
    fn drop(&mut self) {
        let _ = qwea_proc::kill_group(self.pgid, qwea_proc::SIGKILL);
    }
}

/// Keep the last [`STDERR_TAIL_BYTES`] of `r`.
async fn tail(mut r: ChildStderr) -> Vec<u8> {
    let mut keep = Vec::new();
    let mut buf = [0u8; 4096];
    while let Ok(n @ 1..) = r.read(&mut buf).await {
        keep.extend_from_slice(&buf[..n]);
        if keep.len() > STDERR_TAIL_BYTES {
            keep.drain(..keep.len() - STDERR_TAIL_BYTES);
        }
    }
    keep
}

/// A `--output-format stream-json` stdout line, or the `--output-format json` result.
#[derive(Deserialize)]
struct CliLine<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(borrow)]
    subtype: Option<Cow<'a, str>>,
    #[serde(borrow)]
    event: Option<&'a RawValue>,
    #[serde(borrow)]
    parent_tool_use_id: Option<&'a RawValue>,
    #[serde(default)]
    is_error: bool,
    result: Option<String>,
    /// HTTP status of the API error that ended the turn (`result`).
    api_error_status: Option<u16>,
    /// Error category on `assistant` and `system`/`api_retry` lines.
    #[serde(borrow)]
    error: Option<&'a RawValue>,
    session_id: Option<String>,
    stop_reason: Option<String>,
    #[serde(borrow)]
    usage: Option<&'a RawValue>,
}

impl CliLine<'_> {
    fn failure(&self, category: Option<&str>) -> Failure {
        let what = self
            .result
            .as_deref()
            .or(self.subtype.as_deref())
            .unwrap_or("unknown error");
        Failure::cli(
            self.api_error_status,
            category,
            format!("claude failed: {what}"),
        )
    }

    fn category(&self) -> Option<String> {
        serde_json::from_str::<String>(self.error?.get()).ok()
    }
}

/// The Anthropic `usage` fields of the CLI's result; its own extras are dropped.
#[derive(Deserialize, Default)]
struct ResultUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    cache_creation_input_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct EventKind<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
}

/// What a stream has shown so far.
#[derive(Default)]
struct Seen {
    /// Last error category reported by an `assistant` or `api_retry` line.
    category: Option<String>,
    /// `message_stop` was relayed.
    completed: bool,
    /// The final `result` line arrived; nothing after it matters.
    finished: bool,
}

enum Frame {
    Event(Bytes),
    Failed(Failure),
}

/// Re-frame one stdout line: a main-session `stream_event` becomes its SSE event, an `is_error`
/// result a failure; everything else (`system`, `assistant`, a good `result`, invalid JSON or
/// UTF-8) is skipped.
fn frame(line: &[u8], seen: &mut Seen) -> Option<Frame> {
    let l: CliLine<'_> = serde_json::from_slice(line).ok()?;
    match &*l.kind {
        "stream_event" if l.parent_tool_use_id.is_none_or(|p| p.get() == "null") => {
            let ev = l.event?;
            let k: EventKind<'_> = serde_json::from_str(ev.get()).ok()?;
            if k.kind.contains(['\n', '\r']) {
                return None;
            }
            seen.completed |= k.kind == "message_stop";
            Some(Frame::Event(Bytes::from(format!(
                "event: {}\ndata: {}\n\n",
                k.kind,
                ev.get()
            ))))
        }
        "result" if l.is_error => Some(Frame::Failed(l.failure(seen.category.as_deref()))),
        "result" => {
            seen.finished = true;
            None
        }
        "assistant" | "system" => {
            if let Some(c) = l.category() {
                seen.category = Some(c);
            }
            None
        }
        _ => None,
    }
}

/// Read the next line into `buf` without its `\n`; `false` at end of input. A line longer than
/// `cap` comes back empty, so it is skipped rather than buffered without bound.
async fn next_line<R: AsyncBufRead + Unpin>(
    r: &mut R,
    buf: &mut Vec<u8>,
    cap: usize,
) -> std::io::Result<bool> {
    buf.clear();
    let mut over = false;
    loop {
        let avail = r.fill_buf().await?;
        if avail.is_empty() {
            return Ok(!buf.is_empty() || over);
        }
        let nl = avail.iter().position(|&b| b == b'\n');
        let chunk = &avail[..nl.unwrap_or(avail.len())];
        if !over && buf.len() + chunk.len() <= cap {
            buf.extend_from_slice(chunk);
        } else {
            over = true;
            buf.clear();
        }
        let used = nl.map_or(avail.len(), |i| i + 1);
        r.consume(used);
        if nl.is_some() {
            if over {
                tracing::warn!(cap, "skipped an over-long claude stdout line");
            }
            return Ok(true);
        }
    }
}

/// Build the Anthropic Message from the `--output-format json` result.
fn message(r: &CliLine<'_>, model: &str) -> Bytes {
    let u: ResultUsage = r
        .usage
        .and_then(|u| serde_json::from_str(u.get()).ok())
        .unwrap_or_default();
    let mut usage = serde_json::json!({
        "input_tokens": u.input_tokens,
        "output_tokens": u.output_tokens,
    });
    if let Some(n) = u.cache_creation_input_tokens {
        usage["cache_creation_input_tokens"] = n.into();
    }
    if let Some(n) = u.cache_read_input_tokens {
        usage["cache_read_input_tokens"] = n.into();
    }
    let msg = serde_json::json!({
        "id": format!("msg_cli_{}", r.session_id.as_deref().unwrap_or_default()),
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": [{ "type": "text", "text": r.result.as_deref().unwrap_or_default() }],
        "stop_reason": r.stop_reason.as_deref().unwrap_or("end_turn"),
        "stop_sequence": null,
        "usage": usage,
    });
    Bytes::from(msg.to_string())
}

/// What the driver needs besides the process.
struct Job {
    prompt: String,
    model: String,
    stream: bool,
    deadline: Instant,
}

/// Feed the prompt and relay output: SSE events (stream) or the one Message (non-stream). `Ok`
/// means the run finished cleanly; [`drive`] reaps the child afterwards either way, so a
/// finished result is delivered without waiting for the CLI to exit.
async fn relay(
    p: &mut Proc,
    mut stdin: tokio::process::ChildStdin,
    stdout: tokio::process::ChildStdout,
    job: &Job,
    tx: &mpsc::Sender<Bytes>,
) -> Result<(), Failure> {
    // A CLI that exits early (bad flag) closes stdin; its exit status tells why.
    let _ = stdin.write_all(job.prompt.as_bytes()).await;
    drop(stdin);
    let gone = |_| Failure::api("client went away");
    let read_err = |e: std::io::Error| Failure::api(format!("reading claude: {e}"));
    let mut out = BufReader::new(stdout);
    if !job.stream {
        // `json` prints one line. Stop at its newline, not at EOF: something the CLI left
        // running can hold stdout open until the deadline.
        let mut buf = Vec::new();
        next_line(&mut out, &mut buf, MAX_RESULT_BYTES)
            .await
            .map_err(read_err)?;
        let Ok(r) = serde_json::from_slice::<CliLine<'_>>(&buf) else {
            let status = p.child.wait().await.map_err(read_err)?;
            return Err(p.exited(status, "printed no result").await);
        };
        if r.is_error || r.kind != "result" {
            return Err(r.failure(None));
        }
        return tx.send(message(&r, &job.model)).await.map_err(gone);
    }
    let mut seen = Seen::default();
    let mut line = Vec::new();
    while next_line(&mut out, &mut line, MAX_LINE_BYTES)
        .await
        .map_err(read_err)?
    {
        match frame(&line, &mut seen) {
            Some(Frame::Event(b)) => tx.send(b).await.map_err(gone)?,
            Some(Frame::Failed(f)) => return Err(f),
            // The `result` line is the CLI's last; see the json branch for why not EOF.
            None if seen.finished => break,
            None => {}
        }
    }
    if seen.completed {
        return Ok(());
    }
    let status = p.child.wait().await.map_err(read_err)?;
    Err(p
        .exited(status, "ended the stream without message_stop")
        .await)
}

/// Own the process for its whole life, independent of whether anyone polls the response body:
/// the deadline and a client disconnect (receiver dropped) end it even when the client stalls.
/// The outcome is sent on `end` before cleanup, so the client is not kept waiting for it.
async fn drive(
    mut p: Proc,
    stdin: tokio::process::ChildStdin,
    stdout: tokio::process::ChildStdout,
    job: Job,
    tx: mpsc::Sender<Bytes>,
    end: oneshot::Sender<Option<Failure>>,
) {
    let outcome = tokio::select! {
        r = relay(&mut p, stdin, stdout, &job, &tx) => r,
        () = tokio::time::sleep_until(job.deadline) => Err(Failure::timeout()),
        () = tx.closed() => Err(Failure::api("client went away")),
    };
    drop(tx);
    let _ = end.send(outcome.err());
    p.terminate().await;
}

/// The receiving side of a [`drive`]: events, then the outcome.
struct Output {
    rx: mpsc::Receiver<Bytes>,
    end: oneshot::Receiver<Option<Failure>>,
}

/// Take a slot, spawn the CLI and hand it to a [`drive`] task.
fn spawn(
    cli: &ClaudeCli,
    req: &CliRequest,
    system: &str,
    job: Job,
    permit: OwnedSemaphorePermit,
) -> Result<Output, Failure> {
    let dir = ScratchDir::new().map_err(|e| Failure::api(format!("scratch dir: {e}")))?;
    let mut cmd = Command::new(&cli.binary);
    cmd.arg("--print")
        .arg("--output-format")
        .arg(if req.stream { "stream-json" } else { "json" });
    if req.stream {
        cmd.args(["--verbose", "--include-partial-messages"]);
    }
    // `=` forms, so a value starting with `-` is never read as an option.
    cmd.args([
        "--tools",
        "",
        "--no-session-persistence",
        "--safe-mode",
        "--strict-mcp-config",
        "--disable-slash-commands",
    ])
    .arg(format!("--model={}", req.model))
    .arg(format!("--system-prompt={system}"))
    .current_dir(&dir.0)
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    // Its own group, so ending it also ends anything it started.
    .process_group(0)
    // Backstop only: `drive` normally ends and reaps the process itself.
    .kill_on_drop(true);
    qwea_proc::scrub_claude_env(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| Failure::api(format!("cannot start {}: {e}", cli.binary.display())))?;
    let (Some(pgid), Some(stdin), Some(stdout), Some(stderr)) = (
        child.id(),
        child.stdin.take(),
        child.stdout.take(),
        child.stderr.take(),
    ) else {
        return Err(Failure::api("claude pipes missing"));
    };
    let p = Proc {
        child,
        pgid,
        stderr: Some(tokio::spawn(tail(stderr))),
        _permit: permit,
        _dir: dir,
    };
    let (tx, rx) = mpsc::channel(64);
    let (end_tx, end) = oneshot::channel();
    tokio::spawn(drive(p, stdin, stdout, job, tx, end_tx));
    Ok(Output { rx, end })
}

enum Started {
    Stream { first: Bytes, out: Output },
    Message(Bytes),
}

/// Wait for a slot, start the CLI and wait for its first event (stream) or its Message.
async fn start(
    app: &App,
    cli: &ClaudeCli,
    req: &CliRequest,
    system: &str,
    prompt: String,
) -> Result<Started, Failure> {
    let limits = &app.s.limits;
    let Ok(Ok(permit)) =
        tokio::time::timeout(limits.queue_wait, cli.slots.clone().acquire_owned()).await
    else {
        return Err(Failure {
            status: StatusCode::TOO_MANY_REQUESTS,
            kind: "rate_limit_error",
            message: "all claude-cli slots are busy".to_owned(),
        });
    };
    let job = Job {
        prompt,
        model: req.model.clone(),
        stream: req.stream,
        deadline: Instant::now() + limits.upstream_timeout,
    };
    let mut out = spawn(cli, req, system, job, permit)?;
    let Some(first) = out.rx.recv().await else {
        return Err(match out.end.await {
            Ok(Some(f)) => f,
            _ => Failure::api("claude ended without output"),
        });
    };
    Ok(if req.stream {
        Started::Stream { first, out }
    } else {
        Started::Message(first)
    })
}

fn bad_request(message: &str) -> Response {
    api_error(StatusCode::BAD_REQUEST, "invalid_request_error", message)
}

fn too_large(message: &str) -> Response {
    api_error(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large", message)
}

/// `POST /claude-cli/v1/messages`.
pub(crate) async fn messages(State(app): State<App>, headers: HeaderMap, body: Body) -> Response {
    let client = match admin(&app, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let Some(cli) = app.s.claude_cli.as_ref() else {
        return not_found();
    };
    let Ok(bytes) = axum::body::to_bytes(body, MAX_REQUEST_BYTES).await else {
        return too_large("request body too large");
    };
    let req: CliRequest = match serde_json::from_slice(&bytes) {
        Ok(r) => r,
        Err(e) => return bad_request(&format!("invalid JSON body: {e}")),
    };
    drop(bytes);
    if req.model.is_empty() {
        return bad_request("missing model");
    }
    if req.model.contains('\0') {
        return bad_request("model must not contain NUL");
    }
    if req.model.len() > MAX_MODEL_BYTES {
        return too_large("model id exceeds 1 KiB");
    }
    if req.messages.is_empty() {
        return bad_request("messages must not be empty");
    }
    if req.tools.as_ref().is_some_and(|t| !t.is_empty()) {
        return bad_request("tools are not supported by the claude-cli backend");
    }
    let prompt = match flatten(&req.messages) {
        Ok(p) => p,
        Err(e) => return bad_request(&e),
    };
    if prompt.trim().is_empty() {
        return bad_request("the prompt has no text");
    }
    if prompt.len() > MAX_PROMPT_BYTES {
        return too_large("prompt exceeds the claude CLI's 10 MB stdin limit");
    }
    let system = match req.system.as_ref().map(Content::text).transpose() {
        Ok(s) => s
            .filter(|s| !s.is_empty())
            .unwrap_or(Cow::Borrowed(DEFAULT_SYSTEM)),
        Err(e) => return bad_request(&e),
    };
    if system.contains('\0') {
        return bad_request("system must not contain NUL");
    }
    if system.len() > MAX_SYSTEM_BYTES {
        return too_large("system prompt exceeds the 128 KiB command-line argument limit");
    }

    let started = std::time::Instant::now();
    let ts_ms = RecordTemplate::now_ms();
    let model: Arc<str> = req.model.as_str().into();
    let template = |status: u16, ttfb_ms: u64| RecordTemplate {
        started,
        ts_ms,
        client: client.clone(),
        account: ACCOUNT.into(),
        model: model.clone(),
        status,
        stream: req.stream,
        attempts: 1,
        ttfb_ms,
        request_id: None,
        backend: Backend::ClaudeCli,
    };
    // Dropping the handler (client gone) drops the driver's receivers, which ends the process,
    // and records a 499 row.
    let mut gone = ClientGoneGuard::new(template(CLIENT_CLOSED, 0), app.s.accounting.clone());
    let result = start(&app, cli, &req, &system, prompt).await;
    gone.disarm();
    let ttfb_ms = millis(started.elapsed());
    let started_run = match result {
        Ok(s) => s,
        Err(f) => {
            app.s.accounting.record(
                &template(f.status.as_u16(), ttfb_ms),
                Some(TokenCounts::default()),
                None,
                true,
            );
            return f.response();
        }
    };
    let t = template(StatusCode::OK.as_u16(), ttfb_ms);
    let accounting = app.s.accounting.clone();
    let (tap, content_type) = match started_run {
        Started::Stream { first, out } => {
            let rest = futures_util::stream::unfold(Some(out), |out| async move {
                let mut out = out?;
                if let Some(b) = out.rx.recv().await {
                    return Some((b, Some(out)));
                }
                // The driver ended; a failure (deadline, crash, `is_error`) is the last event.
                match out.end.await {
                    Ok(Some(f)) => Some((f.sse(), None)),
                    _ => None,
                }
            });
            let body = futures_util::StreamExt::map(
                futures_util::StreamExt::chain(futures_util::stream::iter([first]), rest),
                Ok::<_, Infallible>,
            );
            let tap = TapBody::new(
                body,
                app.drained(),
                BodyKind::MessagesSse,
                None,
                t,
                accounting,
            );
            (tap, "text/event-stream")
        }
        Started::Message(msg) => {
            let body = futures_util::stream::iter([Ok::<_, Infallible>(msg)]);
            let tap = TapBody::new(
                body,
                app.drained(),
                BodyKind::MessagesJson,
                None,
                t,
                accounting,
            );
            (tap, "application/json")
        }
    };
    let mut r = Response::new(Body::from_stream(tap));
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if req.stream {
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    }
    r
}

/// The admin client's label, else the 401 or 403 answer. Checked first on every `/claude-cli`
/// route, so an unauthenticated caller cannot tell whether the backend is configured.
fn admin(app: &App, headers: &HeaderMap) -> Result<Arc<str>, Box<Response>> {
    let Some(client) = app.s.keys.authenticate(headers) else {
        return Err(Box::new(unauthorized()));
    };
    if !client.admin {
        return Err(Box::new(api_error(
            StatusCode::FORBIDDEN,
            "permission_error",
            "the claude-cli backend is limited to admin keys",
        )));
    }
    Ok(client.label.clone())
}

fn not_found() -> Response {
    api_error(
        StatusCode::NOT_FOUND,
        "not_found_error",
        "not supported by the claude-cli backend",
    )
}

/// `count_tokens` and `models` under `/claude-cli`: the CLI has no equivalent.
pub(crate) async fn not_supported(State(app): State<App>, headers: HeaderMap) -> Response {
    admin(&app, &headers).map_or_else(|r| *r, |_| not_found())
}

#[cfg(test)]
mod test {
    use tokio::io::BufReader;

    use super::{Failure, Frame, MAX_LINE_BYTES, Message, Seen, flatten, frame, next_line};

    fn msgs(json: &str) -> Vec<Message> {
        serde_json::from_str(json).expect("messages")
    }

    #[test]
    fn single_user_message_is_sent_as_is() {
        let m = msgs(r#"[{"role":"user","content":[{"type":"text","text":"hi"}]}]"#);
        assert_eq!(flatten(&m).expect("flat"), "hi");
    }

    #[test]
    fn conversation_becomes_human_assistant_blocks() {
        let m = msgs(
            r#"[{"role":"user","content":"q1"},
                {"role":"assistant","content":[{"type":"thinking","thinking":"x"},{"type":"text","text":"a1"}]},
                {"role":"user","content":"q2"}]"#,
        );
        assert_eq!(
            flatten(&m).expect("flat"),
            "Human: q1\n\nAssistant: a1\n\nHuman: q2"
        );
    }

    #[test]
    fn tool_blocks_are_refused() {
        let m = msgs(
            r#"[{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"x"}]}]"#,
        );
        assert!(flatten(&m).expect_err("refused").contains("tool_result"));
    }

    #[test]
    fn only_main_session_stream_events_are_reframed() {
        let mut seen = Seen::default();
        let mut frame = |s: &str| frame(s.as_bytes(), &mut seen);
        let ev = r#"{"type":"stream_event","event":{"type":"ping"},"parent_tool_use_id":null}"#;
        let Some(Frame::Event(b)) = frame(ev) else {
            panic!("event expected");
        };
        assert_eq!(&b[..], b"event: ping\ndata: {\"type\":\"ping\"}\n\n");
        let sub = r#"{"type":"stream_event","event":{"type":"ping"},"parent_tool_use_id":"t"}"#;
        assert!(frame(sub).is_none());
        assert!(frame(r#"{"type":"system","subtype":"init"}"#).is_none());
        assert!(frame(r#"{"type":"result","is_error":false}"#).is_none());
        assert!(matches!(
            frame(r#"{"type":"result","is_error":true,"result":"boom"}"#),
            Some(Frame::Failed(Failure { status, .. })) if status == 502
        ));
        assert!(frame("not json").is_none());
        let stop = r#"{"type":"stream_event","event":{"type":"message_stop"}}"#;
        assert!(frame(stop).is_some());
        assert!(seen.completed);
    }

    #[test]
    fn cli_errors_map_to_api_statuses() {
        let mut seen = Seen::default();
        let status = |line: &str, seen: &mut Seen| match frame(line.as_bytes(), seen) {
            Some(Frame::Failed(f)) => (f.status.as_u16(), f.kind),
            _ => panic!("failure expected"),
        };
        let failed = r#"{"type":"result","is_error":true,"result":"x"}"#;
        assert_eq!(status(failed, &mut seen), (502, "api_error"));
        let by_status =
            r#"{"type":"result","is_error":true,"api_error_status":429,"result":"limit"}"#;
        assert_eq!(status(by_status, &mut seen), (429, "rate_limit_error"));
        let retry =
            r#"{"type":"system","subtype":"api_retry","error_status":529,"error":"overloaded"}"#;
        assert!(frame(retry.as_bytes(), &mut seen).is_none());
        assert_eq!(status(failed, &mut seen), (529, "overloaded_error"));
        let limit = r#"{"type":"assistant","message":{},"error":"rate_limit"}"#;
        assert!(frame(limit.as_bytes(), &mut seen).is_none());
        assert_eq!(status(failed, &mut seen), (429, "rate_limit_error"));
    }

    #[tokio::test]
    async fn long_and_invalid_lines_are_skipped() {
        let mut input = b"a\n".to_vec();
        input.resize(input.len() + MAX_LINE_BYTES + 1, b'x');
        input.extend_from_slice(b"\n\xff{}\nlast");
        // Small buffer, so lines span many `fill_buf` calls.
        let mut r = BufReader::with_capacity(64, &input[..]);
        let mut buf = Vec::new();
        let mut lines = Vec::new();
        while next_line(&mut r, &mut buf, MAX_LINE_BYTES)
            .await
            .expect("read")
        {
            lines.push(buf.clone());
        }
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], b"a");
        assert!(lines[1].is_empty(), "over-long line dropped");
        assert!(
            frame(&lines[2], &mut Seen::default()).is_none(),
            "invalid UTF-8 skipped"
        );
        assert_eq!(lines[3], b"last");
    }
}
