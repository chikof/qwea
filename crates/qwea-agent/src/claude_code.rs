//! Model calls through the user's own, unmodified `claude` binary and its login, which qwea
//! never sees.
//!
//! `claude` runs with its built-in tools off and qwea's offered over its control protocol, on the
//! same pipes. It loops by itself: it asks for a tool, waits for the answer and calls the model
//! again. [`ClaudeCode::turn`] returns when one model answer is complete and answers the open
//! tool calls at the start of the next turn, from the history. So the agent's own loop decides
//! what runs and what is logged, as with the API.
//!
//! The process holds the conversation. When the history is not what it has seen plus one new
//! message (resume, compaction, a cancelled turn, another mode), a new process gets the history
//! replayed.

use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Stdio;

use serde::{Deserialize, Serialize};
use serde_json::json;
use serde_json::value::RawValue;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;

use crate::agent_error::AgentError;
use crate::content_block::{ContentBlock, Message, Role};
use crate::group_guard::GroupGuard;
use crate::image_file::sendable;
use crate::request::{ToolDef, as_text, with_images};
use crate::sink::Sink;
use crate::stream_reader::{Reader, Turn};
use crate::worker::tail;

/// How `claude` names the tools of the server `qwea`.
const PREFIX: &str = "mcp__qwea__";
/// Largest tool result shown to the model; it writes larger ones to a file under `~/.claude`.
/// 500k characters is the most it accepts.
pub(crate) const RESULT_MAX: usize = 500_000;

/// Starts and feeds the `claude` process of one conversation.
#[derive(Debug)]
pub(crate) struct ClaudeCode {
    binary: PathBuf,
    /// Taken out while a turn runs, so that a dropped turn also ends the process.
    process: Option<Process>,
}

#[derive(Debug)]
struct Process {
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    stderr: JoinHandle<Vec<u8>>,
    line: Vec<u8>,
    /// Model, system prompt and tools it was started with.
    setup: [u8; 32],
    /// Messages of the history it holds, and their digest.
    seen: usize,
    history: [u8; 32],
    /// Its last answer asked for tools; it waits for their results.
    waiting: bool,
    /// Tool calls it asked for that have no result yet. They come before the end of the answer
    /// that holds them, because `claude` starts a tool as soon as its input is complete.
    open: Vec<Open>,
    /// Calls whose results are in the history but have not been asked for.
    unsent: Vec<Box<str>>,
    _guard: GroupGuard,
    _child: Child,
}

#[derive(Debug)]
struct Open {
    request_id: String,
    rpc_id: serde_json::Value,
    call: String,
}

/// The parts of an output line that matter here.
#[derive(Deserialize)]
struct Line<'a> {
    #[serde(rename = "type")]
    kind: String,
    #[serde(borrow)]
    event: Option<&'a RawValue>,
    request_id: Option<String>,
    request: Option<Control>,
    #[serde(default)]
    is_error: bool,
    result: Option<String>,
    #[serde(default)]
    errors: Vec<String>,
    subtype: Option<String>,
}

#[derive(Deserialize)]
struct Control {
    subtype: String,
    message: Option<Rpc>,
}

#[derive(Deserialize)]
struct Rpc {
    id: Option<serde_json::Value>,
    method: String,
    #[serde(default)]
    params: serde_json::Value,
}

fn digest<'a>(messages: impl Iterator<Item = &'a Message>) -> Result<[u8; 32], AgentError> {
    let mut hash = Sha256::new();
    for m in messages {
        hash.update(serde_json::to_vec(m)?);
    }
    Ok(hash.finalize().into())
}

/// `m` for `claude`: the tool names as it knows them, and the images in `send` read in. Without
/// `tools` tool blocks are written as text, because the API refuses them then.
fn wire(
    m: &Message,
    tools: &[ToolDef],
    send: &HashSet<&str>,
) -> Result<serde_json::Value, AgentError> {
    let mut content = Vec::with_capacity(m.content.len());
    for b in &m.content {
        let text = tools.is_empty().then(|| as_text(b)).flatten();
        content.push(match b {
            _ if text.is_some() => json!({ "type": "text", "text": text }),
            ContentBlock::ToolUse { id, name, input } => json!({
                "type": "tool_use", "id": id, "name": format!("{PREFIX}{name}"), "input": input,
            }),
            b => match with_images(b, send) {
                Some(v) => v,
                None => serde_json::to_value(b)?,
            },
        });
    }
    Ok(json!({ "role": m.role, "content": content }))
}

fn images(messages: &[Message]) -> usize {
    let blocks = messages.iter().flat_map(|m| &m.content);
    blocks
        .map(|b| match b {
            ContentBlock::Image { .. } => 1,
            ContentBlock::ToolResult { content, .. } => content.images.len(),
            _ => 0,
        })
        .sum()
}

fn has_results(m: &Message) -> bool {
    m.content
        .iter()
        .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
}

impl ClaudeCode {
    pub(crate) fn new(binary: PathBuf) -> Self {
        Self {
            binary,
            process: None,
        }
    }

    /// The same binary for another conversation.
    pub(crate) fn fork(&self) -> Self {
        Self::new(self.binary.clone())
    }

    /// End the process.
    pub(crate) fn close(&mut self) {
        self.process = None;
    }

    /// Answer `messages`, whose last one is the user's.
    pub(crate) async fn turn(
        &mut self,
        model: &str,
        system: &str,
        messages: &[Message],
        tools: &[ToolDef],
        sink: &Sink,
    ) -> Result<Turn, AgentError> {
        let Some((last, before)) = messages.split_last() else {
            return Err(AgentError::Claude("nothing to answer".into()));
        };
        let send = sendable(messages);
        let setup = Sha256::digest(serde_json::to_vec(&(model, system, tools))?).into();
        let fresh = match self.process.take() {
            Some(p)
                if p.setup == setup
                    && p.seen == before.len()
                    && p.waiting == has_results(last)
                    // Too many images for one request: a new process gets the newest ones.
                    && images(messages) == sendable(messages).len()
                    && (!p.waiting
                        || last
                            .content
                            .iter()
                            .all(|b| matches!(b, ContentBlock::ToolResult { .. })))
                    && p.history == digest(before.iter())? =>
            {
                Some(p)
            }
            _ => None,
        };
        let mut p = match fresh {
            Some(mut p) => {
                p.unsent = results_of(last);
                for open in std::mem::take(&mut p.open) {
                    p.finish_call(open, last).await?;
                }
                p
            }
            None => {
                self.restart(model, system, setup, before, tools, &send)
                    .await?
            }
        };
        if !p.waiting {
            p.ask(last, tools, &send).await?;
        }
        let mut reader = Reader::new(sink);
        while !reader.is_done() {
            p.read_line().await?;
            let l = p.parse()?;
            match l.kind.as_str() {
                "stream_event" => {
                    let event = l.event.map_or("", RawValue::get);
                    if !p.unsent.is_empty() && event.contains("\"type\":\"message_start\"") {
                        // It refused a call by itself (a name without the prefix, say) and went
                        // on without the result of what qwea ran. Tell a new one what happened.
                        drop(p);
                        p = self
                            .restart(model, system, setup, before, tools, &send)
                            .await?;
                        p.ask(last, tools, &send).await?;
                        continue;
                    }
                    let name = format!("\"name\":\"{PREFIX}");
                    let event = event.replace(&name, "\"name\":\"");
                    reader.push(format!("data: {event}\n\n").as_bytes())?;
                }
                "control_request" => p.answer(tools, last).await?,
                // The model call failed: there is no complete answer.
                "result" => return Err(failure(l)),
                _ => {}
            }
        }
        let turn = reader.finish()?;
        match turn.stop_reason.as_deref() {
            Some("tool_use") => p.waiting = true,
            Some("end_turn") => {
                p.until("result", tools, last).await?;
                p.waiting = false;
            }
            // `claude` would go on by itself (it does after `max_tokens`).
            _ => return Ok(turn),
        }
        if turn.stop_reason.as_deref() == Some("tool_use") {
            // It has no such tool when qwea offers none.
            p.waiting = !tools.is_empty();
        }
        p.seen = messages.len() + 1;
        p.history = digest(messages.iter().chain([&turn.message]))?;
        self.process = Some(p);
        Ok(turn)
    }

    /// A new process that holds `messages`.
    async fn restart(
        &self,
        model: &str,
        system: &str,
        setup: [u8; 32],
        messages: &[Message],
        tools: &[ToolDef],
        send: &HashSet<&str>,
    ) -> Result<Process, AgentError> {
        let mut p = self.start(model, system, setup)?;
        p.replay(messages, tools, send).await?;
        Ok(p)
    }

    fn start(&self, model: &str, system: &str, setup: [u8; 32]) -> Result<Process, AgentError> {
        let failed = |e: String| {
            AgentError::Claude(format!("cannot start {}: {e}", self.binary.display()).into())
        };
        let servers = json!({ "mcpServers": { "qwea": { "type": "sdk", "name": "qwea" } } });
        let mut cmd = Command::new(&self.binary);
        cmd.args([
            "--print",
            "--input-format=stream-json",
            "--output-format=stream-json",
            "--verbose",
            "--include-partial-messages",
            "--replay-user-messages",
            "--no-session-persistence",
            "--disable-slash-commands",
            "--permission-mode=dontAsk",
            "--setting-sources=",
            "--strict-mcp-config",
            "--tools",
            "",
        ])
        .arg(format!("--allowedTools={PREFIX}*"))
        .arg(format!("--mcp-config={servers}"))
        .arg(format!("--model={model}"))
        .arg(format!("--system-prompt={system}"))
        .env_remove("QWEA_KEY")
        .env_remove("QWEA_ADMIN_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
        qwea_proc::scrub_claude_env(&mut cmd);
        // qwea compacts, limits results and lets the user take their time to approve. Memory
        // would reach the model without qwea. The fallback for a broken stream sends an answer
        // without the stream events that `turn` reads.
        cmd.env("DISABLE_AUTO_COMPACT", "1")
            .env("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1")
            .env("CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK", "1")
            .env("MAX_MCP_OUTPUT_TOKENS", "10000000")
            .env("MCP_TOOL_TIMEOUT", "86400000");
        let mut child = cmd.spawn().map_err(|e| failed(e.to_string()))?;
        let (Some(pgid), Some(stdin), Some(stdout), Some(stderr)) = (
            child.id(),
            child.stdin.take(),
            child.stdout.take(),
            child.stderr.take(),
        ) else {
            return Err(failed("no pipes".into()));
        };
        Ok(Process {
            stdin,
            stdout: BufReader::new(stdout),
            stderr: tokio::spawn(async move {
                let mut buf = Vec::new();
                tail(stderr, &mut buf).await;
                buf
            }),
            line: Vec::new(),
            setup,
            seen: 0,
            history: [0; 32],
            waiting: false,
            open: Vec::new(),
            unsent: Vec::new(),
            _guard: GroupGuard(pgid),
            _child: child,
        })
    }
}

/// The calls `m` holds results for.
fn results_of(m: &Message) -> Vec<Box<str>> {
    m.content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
            _ => None,
        })
        .collect()
}

fn failure(l: Line<'_>) -> AgentError {
    let message = l
        .result
        .filter(|r| !r.is_empty())
        .or_else(|| (!l.errors.is_empty()).then(|| l.errors.join("; ")))
        .or(l.subtype)
        .unwrap_or_else(|| "ended without an answer".to_owned());
    // The same prompt would fail again, so it must not stay in the history.
    if message.starts_with("Prompt is too long") || message.contains("API Error: 400") {
        return AgentError::Api {
            status: 400,
            kind: "claude".into(),
            message: message.into(),
        };
    }
    AgentError::Claude(message.into())
}

impl Process {
    /// Hand over a conversation. Each message is awaited before the next one is sent: `claude`
    /// loses tool results that arrive faster than it takes them in.
    async fn replay(
        &mut self,
        messages: &[Message],
        tools: &[ToolDef],
        send: &HashSet<&str>,
    ) -> Result<(), AgentError> {
        self.send(&json!({
            "type": "control_request",
            "request_id": "init",
            "request": { "subtype": "initialize", "sdkMcpServers": ["qwea"] },
        }))
        .await?;
        let none = Message {
            role: Role::User,
            content: Vec::new(),
        };
        self.until("control_response", tools, &none).await?;
        for m in messages {
            let (kind, done) = match m.role {
                Role::User => ("user", "result"),
                Role::Assistant => ("assistant", "assistant"),
            };
            self.send(
                &json!({ "type": kind, "message": wire(m, tools, send)?, "shouldQuery": false }),
            )
            .await?;
            self.until(done, tools, &none).await?;
        }
        Ok(())
    }

    /// Have it answer `m`.
    async fn ask(
        &mut self,
        m: &Message,
        tools: &[ToolDef],
        send: &HashSet<&str>,
    ) -> Result<(), AgentError> {
        self.send(&json!({ "type": "user", "message": wire(m, tools, send)? }))
            .await
    }

    async fn send(&mut self, v: &impl Serialize) -> Result<(), AgentError> {
        let mut line = serde_json::to_vec(v)?;
        line.push(b'\n');
        if self.stdin.write_all(&line).await.is_err() || self.stdin.flush().await.is_err() {
            return Err(self.gone().await);
        }
        Ok(())
    }

    /// The next output line, into `self.line`.
    async fn read_line(&mut self) -> Result<(), AgentError> {
        self.line.clear();
        match self.stdout.read_until(b'\n', &mut self.line).await {
            Ok(n) if n > 0 => Ok(()),
            _ => Err(self.gone().await),
        }
    }

    fn parse(&self) -> Result<Line<'_>, AgentError> {
        serde_json::from_slice(&self.line)
            .map_err(|_| AgentError::Claude("unexpected output, not JSON".into()))
    }

    /// Read up to a line of type `kind`, answering requests on the way.
    async fn until(
        &mut self,
        kind: &str,
        tools: &[ToolDef],
        results: &Message,
    ) -> Result<(), AgentError> {
        loop {
            self.read_line().await?;
            let l = self.parse()?;
            if l.kind == "result" && l.is_error {
                return Err(failure(l));
            }
            if l.kind == "control_request" {
                self.answer(tools, results).await?;
            } else if l.kind == kind {
                return Ok(());
            }
        }
    }

    /// Answer the control request in `self.line`. A tool call without its result in `results`
    /// stays open until the next turn.
    async fn answer(&mut self, tools: &[ToolDef], results: &Message) -> Result<(), AgentError> {
        let l = self.parse()?;
        let id = l.request_id.unwrap_or_default();
        let rpc = l
            .request
            .filter(|r| r.subtype == "mcp_message")
            .and_then(|r| r.message);
        let Some(rpc) = rpc else {
            return self
                .send(&json!({ "type": "control_response", "response": {
                    "subtype": "error", "request_id": id, "error": "not supported",
                }}))
                .await;
        };
        let rpc_id = rpc.id.unwrap_or_else(|| json!(0));
        let result = match rpc.method.as_str() {
            "initialize" => json!({
                "protocolVersion": rpc.params["protocolVersion"],
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "qwea", "version": env!("CARGO_PKG_VERSION") },
            }),
            "tools/list" => json!({ "tools": tools.iter().map(|t| json!({
                "name": t.name,
                "description": t.description,
                "inputSchema": t.input_schema,
                "_meta": { "anthropic/maxResultSizeChars": RESULT_MAX },
            })).collect::<Vec<_>>() }),
            "tools/call" => {
                let call = rpc.params["_meta"]["claudecode/toolUseId"]
                    .as_str()
                    .ok_or_else(|| {
                        AgentError::Claude("a tool call without an id; is this version new?".into())
                    })?;
                let open = Open {
                    request_id: id,
                    rpc_id,
                    call: call.to_owned(),
                };
                return self.finish_call(open, results).await;
            }
            _ => json!({}),
        };
        self.respond(&id, &rpc_id, &result).await
    }

    /// Answer a tool call from `results`, or keep it open.
    async fn finish_call(&mut self, open: Open, results: &Message) -> Result<(), AgentError> {
        let result = results.content.iter().find_map(|b| match b {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } if **tool_use_id == *open.call => {
                let mut blocks = vec![json!({ "type": "text", "text": content.text })];
                blocks.extend(content.images.iter().map(|i| match i.base64() {
                    Some(data) => {
                        json!({ "type": "image", "data": data, "mimeType": i.media_type })
                    }
                    None => json!({ "type": "text", "text": i.note() }),
                }));
                Some(json!({ "content": blocks, "isError": is_error }))
            }
            _ => None,
        });
        let Some(result) = result else {
            self.open.push(open);
            return Ok(());
        };
        self.unsent.retain(|id| **id != *open.call);
        self.respond(&open.request_id, &open.rpc_id, &result).await
    }

    async fn respond(
        &mut self,
        request_id: &str,
        rpc_id: &serde_json::Value,
        result: &serde_json::Value,
    ) -> Result<(), AgentError> {
        self.send(&json!({ "type": "control_response", "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": { "mcp_response": { "jsonrpc": "2.0", "id": rpc_id, "result": result } },
        }}))
        .await
    }

    /// Why the process ended, from its stderr.
    async fn gone(&mut self) -> AgentError {
        let _ = qwea_proc::kill_group(self._guard.0, qwea_proc::SIGKILL);
        let err = (&mut self.stderr).await.unwrap_or_default();
        let err = String::from_utf8_lossy(&err);
        AgentError::Claude(match err.trim() {
            "" => "the process ended".into(),
            e => e.into(),
        })
    }
}

#[cfg(test)]
mod test {
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::PathBuf;

    use serde_json::value::RawValue;

    use super::ClaudeCode;
    use crate::content_block::{ContentBlock, Message, Role};
    use crate::request::ToolDef;
    use crate::sink::Sink;

    /// Speaks the protocol from a script: a prompt with `use tool` gets a tool call, a tool
    /// result gets `got it`, `die` ends it, anything else gets `hello`. Logs its input.
    const FAKE: &str = r#"#!/bin/sh
cd "$(dirname "$0")"
echo START >> log
ev() { printf '{"type":"stream_event","event":%s}\n' "$1"; }
say() {
  ev '{"type":"message_start","message":{"usage":{"input_tokens":5}}}'
  ev '{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}'
  ev "{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"$1\"}}"
  ev '{"type":"content_block_stop","index":0}'
  ev '{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}'
  ev '{"type":"message_stop"}'
  echo '{"type":"result","is_error":false,"result":"x"}'
}
while read -r l; do
  printf '%s\n' "$l" >> log
  case "$l" in
    *'"subtype":"initialize"'*) echo '{"type":"control_response"}' ;;
    *'"shouldQuery":false'*'"type":"assistant"'*) echo '{"type":"assistant"}' ;;
    *'"shouldQuery":false'*) echo '{"type":"result","is_error":false}' ;;
    *'"type":"control_response"'*) say 'got it' ;;
    *'use tool'*)
      ev '{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tu_9","name":"mcp__qwea__read","input":{}}}'
      ev '{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"a\"}"}}'
      ev '{"type":"content_block_stop","index":0}'
      echo '{"type":"control_request","request_id":"r1","request":{"subtype":"mcp_message","message":{"id":3,"method":"tools/call","params":{"name":"read","_meta":{"claudecode/toolUseId":"tu_9"}}}}}'
      ev '{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":2}}'
      ev '{"type":"message_stop"}' ;;
    *'"tool_result"'*) say 'after replay' ;;
    *refused*)
      ev '{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tu_7","name":"read","input":{}}}'
      ev '{"type":"content_block_stop","index":0}'
      ev '{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":2}}'
      ev '{"type":"message_stop"}'
      say 'no such tool' ;;
    *'too long'*) echo '{"type":"result","is_error":true,"result":"Prompt is too long"}' ;;
    *odd*) echo '{"type":"result","is_error":true,"errors":["e1","e2"]}' ;;
    *die*) echo boom >&2; exit 1 ;;
    *limit*) echo '{"type":"result","is_error":true,"result":"usage limit reached"}' ;;
    *) say hello ;;
  esac
done
"#;

    struct Fake {
        dir: PathBuf,
        claude: ClaudeCode,
        history: Vec<Message>,
    }

    impl Fake {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("qwea-claude-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("mkdir");
            let bin = dir.join("claude");
            std::fs::write(&bin, FAKE).expect("write");
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
            Self {
                dir,
                claude: ClaudeCode::new(bin),
                history: Vec::new(),
            }
        }

        /// One turn; the answer joins the history as the agent would add it.
        async fn turn(&mut self, content: ContentBlock) -> Result<Message, String> {
            let tools = [ToolDef {
                name: "read".into(),
                description: "d".into(),
                input_schema: RawValue::from_string("{}".into()).expect("json"),
            }];
            self.turn_with(content, &tools).await
        }

        async fn turn_with(
            &mut self,
            content: ContentBlock,
            tools: &[ToolDef],
        ) -> Result<Message, String> {
            self.history.push(Message {
                role: Role::User,
                content: vec![content],
            });
            let t = self
                .claude
                .turn("m", "sys", &self.history, tools, &Sink::Null)
                .await
                .map_err(|e| e.to_string())?;
            assert!(t.counts.output == 2);
            self.history.push(t.message.clone());
            Ok(t.message)
        }

        fn log(&self) -> String {
            std::fs::read_to_string(self.dir.join("log")).expect("log")
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn text(t: &str) -> ContentBlock {
        ContentBlock::Text { text: t.into() }
    }

    #[tokio::test]
    async fn one_process_serves_prompts_and_tool_results() {
        let mut f = Fake::new("tools");
        assert_eq!(f.turn(text("hi")).await.expect("turn").text(), "hello");
        let call = f.turn(text("use tool")).await.expect("turn");
        let [ContentBlock::ToolUse { id, name, input }] = &call.content[..] else {
            panic!("{call:?}");
        };
        assert_eq!(
            (&**id, &**name, input.get()),
            ("tu_9", "read", r#"{"path":"a"}"#)
        );
        assert_eq!(f.turn(result("tu_9")).await.expect("turn").text(), "got it");
        assert_eq!(f.turn(text("bye")).await.expect("turn").text(), "hello");
        let log = f.log();
        assert_eq!(log.matches("START").count(), 1);
        assert!(log.contains(r#""text":"file text""#), "{log}");
        assert!(!log.contains("shouldQuery"));
    }

    fn result(id: &str) -> ContentBlock {
        ContentBlock::ToolResult {
            tool_use_id: id.into(),
            content: "file text".into(),
            is_error: false,
        }
    }

    #[tokio::test]
    async fn the_result_of_a_call_claude_refused_is_not_lost() {
        let mut f = Fake::new("refused");
        f.turn(text("refused")).await.expect("turn");
        let answer = f.turn(result("tu_7")).await.expect("turn");
        assert_eq!(answer.text(), "after replay", "not the stale answer");
        let log = f.log();
        let second = log.split("START\n").nth(2).expect("second process");
        assert!(second.contains(r#""name":"mcp__qwea__read""#), "{second}");
        assert_eq!(second.matches("file text").count(), 1);
    }

    #[tokio::test]
    async fn without_tools_earlier_calls_are_sent_as_text() {
        let mut f = Fake::new("chat");
        f.turn(text("use tool")).await.expect("turn");
        f.turn(result("tu_9")).await.expect("turn");
        f.turn_with(text("so?"), &[]).await.expect("turn");
        let log = f.log();
        let second = log.split("START\n").nth(2).expect("second process");
        assert!(second.contains("[tool call read: "), "{second}");
        assert!(second.contains("[tool result]\\nfile text"), "{second}");
        assert!(!second.contains("tool_use"), "{second}");
    }

    #[tokio::test]
    async fn a_changed_history_is_replayed_to_a_new_process() {
        let mut f = Fake::new("replay");
        f.turn(text("one")).await.expect("turn");
        f.history[0].content = vec![text("summary")];
        f.turn(text("two")).await.expect("turn");
        let log = f.log();
        let second = log.split("START\n").nth(2).expect("second process");
        let lines: Vec<&str> = second.lines().collect();
        assert_eq!(lines.len(), 4, "{second}");
        assert!(lines[1].contains("summary") && lines[1].contains("\"shouldQuery\":false"));
        assert!(lines[2].contains("hello") && lines[2].contains("\"shouldQuery\":false"));
        assert!(lines[3].contains("two") && !lines[3].contains("shouldQuery"));
    }

    #[tokio::test]
    async fn failures_say_why_and_the_next_turn_starts_over() {
        let mut f = Fake::new("fail");
        let e = f.turn(text("die")).await.expect_err("dead");
        assert_eq!(e, "claude: boom");
        f.history.clear();
        let e = f.turn(text("limit")).await.expect_err("limit");
        assert_eq!(e, "claude: usage limit reached");
        f.history.clear();
        let e = f.turn(text("too long")).await.expect_err("rejected");
        assert_eq!(e, "claude (400): Prompt is too long");
        f.history.clear();
        let e = f.turn(text("odd")).await.expect_err("errors");
        assert_eq!(e, "claude: e1; e2");
        f.history.clear();
        assert_eq!(f.turn(text("hi")).await.expect("turn").text(), "hello");
        f.claude.binary = "/nonexistent/claude".into();
        f.history.clear();
        let e = f.turn(text("hi")).await.expect_err("missing");
        assert!(e.starts_with("claude: cannot start /nonexistent/claude"));
    }
}
