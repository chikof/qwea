//! Follows `claude --print --output-format stream-json`, so that a `claude-code` worker shows its
//! steps while it works and leaves a session as a native one does.

use std::collections::HashMap;
use std::time::Instant;

use qwea_wire::UsageWire;
use serde::Deserialize;
use serde_json::value::RawValue;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, BufReader};

use crate::approval::visible;
use crate::content_block::{self, ContentBlock, Role};
use crate::recorder::Recorder;
use crate::sink::{AgentEvent, Sink};
use crate::step::describe;
use crate::tool::summary;

/// Longest output line read whole. A longer one, such as a big image, is skipped.
const LINE_MAX: u64 = 16 * 1024 * 1024;

#[derive(Deserialize)]
struct Line {
    #[serde(rename = "type")]
    kind: Box<str>,
    message: Option<Message>,
    /// Set for what a sub-agent of `claude` itself does.
    parent_tool_use_id: Option<Box<str>>,
}

#[derive(Deserialize)]
struct Message {
    /// Blocks, or plain text.
    content: Option<Box<RawValue>>,
    usage: Option<UsageWire>,
}

#[derive(Deserialize)]
struct Block {
    #[serde(rename = "type")]
    kind: Box<str>,
    text: Option<Box<str>>,
    id: Option<Box<str>>,
    name: Option<Box<str>>,
    input: Option<Box<RawValue>>,
    tool_use_id: Option<Box<str>>,
    is_error: Option<bool>,
    content: Option<Box<RawValue>>,
}

struct Call {
    name: String,
    input: Box<RawValue>,
    start: Instant,
}

/// What [`follow`] keeps of the output.
#[derive(Debug, Default)]
pub(crate) struct Seen {
    /// The line with the result.
    pub(crate) result: Vec<u8>,
    /// Tokens of the last model call.
    pub(crate) context: u64,
}

/// Show the steps in `out` on `sink` until it ends, and record them.
pub(crate) async fn follow(
    out: impl AsyncRead + Unpin,
    sink: &Sink,
    recorder: &Recorder,
    seen: &mut Seen,
) {
    let mut out = BufReader::new(out);
    let mut calls = HashMap::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        match (&mut out).take(LINE_MAX).read_until(b'\n', &mut line).await {
            Ok(n) if n > 0 => {}
            _ => return,
        }
        let Ok(l) = serde_json::from_slice::<Line>(&line) else {
            continue;
        };
        if &*l.kind == "result" {
            seen.result.clone_from(&line);
        } else if let (Some(m), None) = (l.message, l.parent_tool_use_id) {
            let role = match &*l.kind {
                "assistant" => Role::Assistant,
                _ => Role::User,
            };
            let content = show(m.content, role == Role::Assistant, &mut calls, sink);
            if !content.is_empty() {
                recorder.message(&content_block::Message { role, content });
            }
            if let Some(counts) = m.usage.map(UsageWire::into_counts) {
                seen.context = counts.total_input().saturating_add(counts.output);
                sink.usage(counts);
            }
        }
    }
}

/// `own`: what `claude` says, not what it is told. Returns what was shown.
fn show(
    content: Option<Box<RawValue>>,
    own: bool,
    calls: &mut HashMap<Box<str>, Call>,
    sink: &Sink,
) -> Vec<ContentBlock> {
    let mut shown = Vec::new();
    let content = content.as_deref().map_or("[]", RawValue::get);
    let blocks: Vec<Block> = serde_json::from_str(content).unwrap_or_default();
    for b in blocks {
        match (&*b.kind, b.id, b.name, b.input, b.tool_use_id) {
            ("thinking", ..) => sink.emit(&AgentEvent::ThinkingDelta("")),
            ("text", ..) if own => {
                let text: Box<str> = format!("{}\n", b.text.unwrap_or_default()).into();
                sink.emit(&AgentEvent::TextDelta(&text));
                shown.push(ContentBlock::Text { text });
            }
            ("tool_use", Some(id), Some(name), Some(input), _) => {
                // `Read` and `Bash` do what qwea's tools of that name do.
                let name = visible(&name.to_lowercase());
                sink.emit(&AgentEvent::ToolStart {
                    id: &id,
                    name: &name,
                    summary: &summary(&name, &input),
                });
                shown.push(ContentBlock::ToolUse {
                    id: id.clone(),
                    name: name.as_str().into(),
                    input: input.clone(),
                });
                let start = Instant::now();
                calls.insert(id, Call { name, input, start });
            }
            ("tool_result", _, _, _, Some(id)) => {
                let Some(call) = calls.remove(&id) else {
                    continue;
                };
                let is_error = b.is_error.unwrap_or(false);
                let mut result = plain(b.content.as_deref());
                if let Some(rest) = result.strip_prefix("Exit code ") {
                    // As qwea's `bash` says it.
                    result = format!("exit: {rest}");
                }
                match (&*call.name, result.trim()) {
                    ("grep", "No matches found") => result = "no matches".into(),
                    ("glob", "No files found") => result = "no files".into(),
                    _ => {}
                }
                let (note, detail) = describe(&call.name, &call.input, &result, is_error);
                sink.emit(&AgentEvent::ToolEnd {
                    id: &id,
                    name: &call.name,
                    is_error,
                    ms: u64::try_from(call.start.elapsed().as_millis()).ok(),
                    note: &note,
                    detail: &detail,
                });
                shown.push(ContentBlock::ToolResult {
                    tool_use_id: id,
                    content: result.into(),
                    is_error,
                });
            }
            _ => {}
        }
    }
    shown
}

/// The text of a tool result: a string, or a list of blocks.
fn plain(content: Option<&RawValue>) -> String {
    let json = content.map_or("\"\"", RawValue::get);
    if let Ok(text) = serde_json::from_str(json) {
        return text;
    }
    let blocks: Vec<Block> = serde_json::from_str(json).unwrap_or_default();
    let texts: Vec<_> = blocks.into_iter().filter_map(|b| b.text).collect();
    texts.join("\n")
}

#[cfg(test)]
mod test {
    use super::{Seen, follow};
    use crate::recorder::Recorder;
    use crate::sink::{Sink, UiEvent};

    #[tokio::test]
    async fn steps_of_claude_are_shown_and_the_result_is_kept() {
        let out = concat!(
            r#"{"type":"system","subtype":"init"}"#,
            "\nno json\n",
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Edit","input":{"file_path":"a.py","old_string":"x = 1","new_string":"x = 2"}}],"usage":{"input_tokens":8,"output_tokens":1}}}"#,
            "\n",
            r#"{"type":"assistant","parent_tool_use_id":"t9","message":{"content":[{"type":"text","text":"inner"}]}}"#,
            "\n",
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":[{"type":"text","text":"updated"}]}]}}"#,
            "\n",
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t2","name":"Bash","input":{"command":"ls nope"}}]}}"#,
            "\n",
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t2","is_error":true,"content":"Exit code 2\nls: no nope"}]}}"#,
            "\n",
            r#"{"type":"user","message":{"content":[{"type":"text","text":"told"}]}}"#,
            "\n",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Done."}]}}"#,
            "\n",
            r#"{"type":"result","result":"Done."}"#,
            "\n",
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = Sink::Channel {
            tx,
            worker: Some(4),
        };
        let mut kept = Seen::default();
        let recorder = Recorder::new(None, Sink::Null);
        follow(out.as_bytes(), &sink, &recorder, &mut kept).await;
        drop(sink);
        assert_eq!(kept.result, b"{\"type\":\"result\",\"result\":\"Done.\"}\n");
        assert_eq!(kept.context, 9);
        let mut seen = Vec::new();
        while let Some(e) = rx.recv().await {
            seen.push(match e {
                UiEvent::Worker { worker: 4, event } => match *event {
                    UiEvent::Step { name, what, .. } => format!("{name} {what}"),
                    UiEvent::StepEnd { is_error, note, .. } => format!("{is_error} {note}"),
                    UiEvent::Text(t) => t.into(),
                    e => panic!("{e:?}"),
                },
                UiEvent::Usage {
                    worker: Some(4),
                    counts,
                } => format!("{} tokens", counts.input),
                e => panic!("{e:?}"),
            });
        }
        assert_eq!(
            seen,
            [
                "edit a.py",
                "8 tokens",
                "false +1 -1",
                "bash ls nope",
                "true exit 2",
                "Done.\n"
            ]
        );
    }
}
