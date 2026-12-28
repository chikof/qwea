use std::mem;

use qwea_wire::SseEvents;
use serde_json::{Value, json};

use crate::mapping::{Counts, chat_id, finish_reason};
use crate::message_to_chat::REDACTED;
use crate::util::sse_data;

/// Incremental translator from an Anthropic Messages SSE stream to an OpenAI Chat Completions
/// SSE stream.
///
/// Feed upstream body bytes to [`push`](Self::push) as they arrive (chunks may split lines and
/// events anywhere) and write the returned bytes to the client; call
/// [`finish`](Self::finish) when the upstream body ends. `message_start` becomes a chunk with
/// `delta.role`; `text_delta` becomes `delta.content`; `thinking_delta` becomes the
/// `delta.reasoning_content` (the DeepSeek convention that OpenAI-compatible servers and
/// clients share; OpenAI itself has no such field), and consecutive `redacted_thinking` blocks
/// send a single `[redacted]` marker there (signatures are not carried); each
/// `tool_use` block becomes a `tool_calls` entry (`index` counts tool calls from 0, the first
/// delta carries `id`, `type` and `name`, later `input_json_delta` events carry `arguments`);
/// `message_delta` becomes the chunk with `finish_reason`. `message_stop` emits the usage chunk
/// (empty `choices`, `usage` as in [`message_to_chat`](crate::message_to_chat)) only when the
/// translator was created with `include_usage`, then `data: [DONE]`.
///
/// An Anthropic `error` event, an event that is not JSON, a stream that ends early, or a
/// content block type with no Chat Completions form becomes `data: {"error":{...}}` followed by
/// `data: [DONE]`, after which the stream is over. (An event over the 8 MiB `SseEvents` cap is
/// dropped by the framing layer without notice.) State is O(1): Anthropic blocks arrive one at
/// a time.
pub struct MessagesToChatStream {
    sse: SseEvents,
    include_usage: bool,
    created: u64,
    done: bool,
    id: String,
    model: String,
    usage: Counts,
    /// OpenAI tool-call index of the open block, `None` when it emits no arguments.
    current: Option<u64>,
    tools: u64,
    /// The last thing sent was the `[redacted]` marker.
    redacted: bool,
}

impl MessagesToChatStream {
    /// Translator for a fresh stream. `include_usage` is whether the client asked for
    /// `stream_options.include_usage` (see [`chat_wants_usage`](crate::chat_wants_usage));
    /// `created` is the Unix time in seconds put in every chunk (this crate reads no clock).
    #[must_use]
    pub fn new(include_usage: bool, created: u64) -> Self {
        Self {
            sse: SseEvents::new(),
            include_usage,
            created,
            done: false,
            id: String::new(),
            model: String::new(),
            usage: Counts::default(),
            current: None,
            tools: 0,
            redacted: false,
        }
    }

    /// Feed the next bytes of the Anthropic body; returns the OpenAI SSE bytes they complete
    /// (possibly empty).
    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut sse = mem::take(&mut self.sse);
        sse.push(chunk, |_, data| self.event(data, &mut out));
        self.sse = sse;
        out
    }

    /// The upstream body ended; returns the closing bytes still owed. Call exactly once.
    pub fn finish(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        if !self.done {
            self.error("api_error", "upstream stream ended early", &mut out);
        }
        out
    }

    fn event(&mut self, data: &[u8], out: &mut Vec<u8>) {
        if self.done {
            return;
        }
        let Ok(ev) = serde_json::from_slice::<Value>(data) else {
            self.error("api_error", "unparsable event in upstream stream", out);
            return;
        };
        match ev["type"].as_str().unwrap_or("") {
            "message_start" => {
                let m = &ev["message"];
                self.id = chat_id(m["id"].as_str().unwrap_or(""));
                self.model = m["model"].as_str().unwrap_or("").to_owned();
                if let Some(u) = m.get("usage") {
                    self.usage.merge_anthropic(u);
                }
                self.chunk(json!({ "role": "assistant", "content": "" }), None, out);
            }
            "content_block_start" => self.block_start(&ev, out),
            "content_block_delta" => self.block_delta(&ev, out),
            "content_block_stop" => self.current = None,
            "message_delta" => {
                if let Some(u) = ev.get("usage") {
                    self.usage.merge_anthropic(u);
                }
                let reason = ev["delta"]["stop_reason"].as_str().unwrap_or("end_turn");
                self.chunk(json!({}), Some(finish_reason(reason)), out);
            }
            "message_stop" => {
                if self.include_usage {
                    let mut c = self.envelope(json!([]));
                    c["usage"] = self.usage.to_chat();
                    sse_data(out, &c);
                }
                out.extend_from_slice(b"data: [DONE]\n\n");
                self.done = true;
            }
            "error" => {
                let kind = ev["error"]["type"].as_str().unwrap_or("api_error");
                let msg = ev["error"]["message"].as_str().unwrap_or("upstream error");
                self.error(kind, msg, out);
            }
            _ => {}
        }
    }

    fn block_start(&mut self, ev: &Value, out: &mut Vec<u8>) {
        let b = &ev["content_block"];
        self.current = None;
        if b["type"] != "redacted_thinking" {
            self.redacted = false;
        }
        match b["type"].as_str().unwrap_or("") {
            "text" => {
                if let Some(t) = b["text"].as_str().filter(|t| !t.is_empty()) {
                    self.chunk(json!({ "content": t }), None, out);
                }
            }
            "tool_use" => {
                let n = self.tools;
                self.tools += 1;
                self.current = Some(n);
                let call = json!({
                    "index": n,
                    "id": b["id"],
                    "type": "function",
                    "function": { "name": b["name"], "arguments": "" },
                });
                self.chunk(json!({ "tool_calls": [call] }), None, out);
            }
            "thinking" => {
                if let Some(t) = b["thinking"].as_str().filter(|t| !t.is_empty()) {
                    self.chunk(json!({ "reasoning_content": t }), None, out);
                }
            }
            "redacted_thinking" => {
                if !self.redacted {
                    self.chunk(json!({ "reasoning_content": REDACTED }), None, out);
                    self.redacted = true;
                }
            }
            other => {
                let msg =
                    format!("content block type `{other}` cannot be expressed in Chat Completions");
                self.error("api_error", &msg, out);
            }
        }
    }

    fn block_delta(&mut self, ev: &Value, out: &mut Vec<u8>) {
        let d = &ev["delta"];
        match d["type"].as_str().unwrap_or("") {
            "text_delta" => {
                if let Some(t) = d["text"].as_str().filter(|t| !t.is_empty()) {
                    self.chunk(json!({ "content": t }), None, out);
                }
            }
            "thinking_delta" => {
                if let Some(t) = d["thinking"].as_str().filter(|t| !t.is_empty()) {
                    self.redacted = false;
                    self.chunk(json!({ "reasoning_content": t }), None, out);
                }
            }
            "input_json_delta" => {
                if let (Some(n), Some(args)) = (self.current, d["partial_json"].as_str()) {
                    let call = json!({ "index": n, "function": { "arguments": args } });
                    self.chunk(json!({ "tool_calls": [call] }), None, out);
                }
            }
            _ => {}
        }
    }

    fn envelope(&self, choices: Value) -> Value {
        json!({
            "id": self.id,
            "object": "chat.completion.chunk",
            "created": self.created,
            "model": self.model,
            "choices": choices,
        })
    }

    fn chunk(&self, delta: Value, finish: Option<&str>, out: &mut Vec<u8>) {
        let c = self.envelope(json!([{ "index": 0, "delta": delta, "finish_reason": finish }]));
        sse_data(out, &c);
    }

    fn error(&mut self, kind: &str, message: &str, out: &mut Vec<u8>) {
        sse_data(
            out,
            &json!({ "error": { "type": kind, "message": message } }),
        );
        out.extend_from_slice(b"data: [DONE]\n\n");
        self.done = true;
    }
}
