use std::mem;

use qwea_wire::SseEvents;
use serde_json::{Value, json};

use crate::mapping::{Counts, message_id, stop_reason, tool_input};
use crate::util::sse_event;

/// Most tool-call argument bytes held back at once; more is a stream error.
const MAX_BUFFERED: usize = 4 * 1024 * 1024;

/// Where an upstream tool call is in its life.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// No `tool_use` block emitted yet (name or id not seen, or an earlier call is still open).
    Pending,
    /// Its `content_block_start` was sent; the arguments are still being collected.
    Open,
    /// Its arguments were sent and its block stopped.
    Closed,
}

/// Where a call's arguments are, as far as the scan can tell.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Shape {
    /// Nothing but whitespace yet.
    #[default]
    Empty,
    /// Inside the top-level object.
    Open,
    /// The top-level object closed.
    Closed,
    /// Cannot be one JSON object: a first byte other than `{`, or non-blank bytes after the
    /// object closed.
    Junk,
}

/// Incremental scan of a call's arguments: finds, without re-reading the buffer, the byte at
/// which the top-level JSON object closes. Each byte is looked at once, so the cost over a call
/// is linear in its size however many deltas it arrives in.
#[derive(Default)]
struct Scan {
    shape: Shape,
    /// Open `{` and `[` outside strings.
    depth: u32,
    in_string: bool,
    escaped: bool,
    /// Result of the one full parse, made once the object closed.
    valid: Option<bool>,
}

impl Scan {
    fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if self.shape == Shape::Junk {
                return;
            }
            if self.in_string {
                match (self.escaped, b) {
                    (true, _) => self.escaped = false,
                    (false, b'\\') => self.escaped = true,
                    (false, b'"') => self.in_string = false,
                    _ => {}
                }
                continue;
            }
            if b.is_ascii_whitespace() {
                continue;
            }
            if self.shape == Shape::Closed || (self.shape == Shape::Empty && b != b'{') {
                self.shape = Shape::Junk;
                return;
            }
            self.shape = Shape::Open;
            match b {
                b'"' => self.in_string = true,
                b'{' | b'[' => self.depth += 1,
                b'}' | b']' => {
                    self.depth = self.depth.saturating_sub(1);
                    if self.depth == 0 {
                        self.shape = Shape::Closed;
                    }
                }
                _ => {}
            }
        }
    }

    /// Whether `args` (everything fed so far) is one complete JSON object. Parses at most once.
    fn complete(&mut self, args: &str) -> bool {
        if self.shape != Shape::Closed {
            return false;
        }
        *self
            .valid
            .get_or_insert_with(|| serde_json::from_str::<Value>(args).is_ok_and(|v| v.is_object()))
    }
}

/// One upstream tool call, identified by its `index` and (when the backend sends one) `id`.
struct Call {
    index: u64,
    id: String,
    name: String,
    /// Arguments received so far. They are held back until the call is complete: that is the
    /// only way to emit valid JSON, or to wrap cut-off arguments (see [`tool_input`]).
    args: String,
    scan: Scan,
    phase: Phase,
}

/// Incremental translator from an OpenAI Chat Completions SSE stream to an Anthropic Messages
/// SSE stream.
///
/// Feed upstream body bytes to [`push`](Self::push) as they arrive (chunks may split lines and
/// events anywhere) and write the returned bytes to the client; call
/// [`finish`](Self::finish) when the upstream body ends. The first chunk emits `message_start`
/// (its `input_tokens` is 0: OpenAI reports usage only at the end). Text deltas become
/// `text_delta` events of a `text` block as they arrive.
///
/// Each call's arguments are emitted as ONE `input_json_delta`, once the call is complete (never
/// as the upstream's small fragments), so an Anthropic client sees the whole input at once.
/// Completeness is tracked with an incremental scan (brace depth, string and escape state), so
/// total work is linear in the arguments however many deltas carry them.
///
/// Tool calls are keyed by `index`; a different `id` on a known index starts a new call. Calls
/// become `tool_use` blocks in order of first appearance, one block open at a time. A block
/// opens as soon as its call has an `id` and a `name` (neither is ever invented: a call still
/// missing one at the end is an error). Its arguments are held back and sent as one
/// `input_json_delta` when the call is complete: when a later call has appeared and the
/// arguments parse as a JSON object, when text follows, or at `finish_reason`. Arguments that
/// are not a JSON object become `{"_partial_arguments": "<raw>"}` if `finish_reason` is
/// `length` and an error otherwise (same rule as
/// [`chat_to_message`](crate::chat_to_message)). Up to 4 MiB of arguments are held at once.
/// A delta for a call that already finished, or text after a call whose `id` or `name` is
/// missing, is an error.
///
/// `finish_reason` and the usage chunk (`stream_options.include_usage`) are held until
/// `data: [DONE]`, then one `message_delta` carries `stop_reason` and the full usage (input,
/// cache read, output) and `message_stop` follows. `reasoning_content` deltas are ignored.
/// An upstream `error` object, an event that is not JSON, or a stream that ends before
/// `[DONE]` or a `finish_reason`, becomes an Anthropic `error` event, after which the stream
/// is over.
pub struct ChatToMessagesStream {
    sse: SseEvents,
    started: bool,
    done: bool,
    text_open: bool,
    calls: Vec<Call>,
    buffered: usize,
    next_block: u64,
    id: String,
    model: String,
    stop_reason: Option<&'static str>,
    usage: Counts,
}

impl Default for ChatToMessagesStream {
    fn default() -> Self {
        Self::new()
    }
}

impl ChatToMessagesStream {
    /// Translator for a fresh stream.
    #[must_use]
    pub fn new() -> Self {
        Self {
            sse: SseEvents::new(),
            started: false,
            done: false,
            text_open: false,
            calls: Vec::new(),
            buffered: 0,
            next_block: 0,
            id: String::new(),
            model: String::new(),
            stop_reason: None,
            usage: Counts::default(),
        }
    }

    /// Feed the next bytes of the OpenAI body; returns the Anthropic SSE bytes they complete
    /// (possibly empty).
    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut sse = mem::take(&mut self.sse);
        sse.push(chunk, |_, data| self.event(data, &mut out));
        self.sse = sse;
        out
    }

    /// The upstream body ended; returns the closing events still owed. Call exactly once.
    pub fn finish(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        if !self.done {
            if self.stop_reason.is_some() {
                self.complete(&mut out);
            } else {
                self.start_if_needed(&mut out);
                self.error("api_error", "upstream stream ended early", &mut out);
            }
        }
        out
    }

    fn event(&mut self, data: &[u8], out: &mut Vec<u8>) {
        if self.done {
            return;
        }
        if data == b"[DONE]" {
            if self.stop_reason.is_some() {
                self.complete(out);
            } else {
                self.start_if_needed(out);
                self.error("api_error", "upstream stream ended early", out);
            }
            return;
        }
        let Ok(chunk) = serde_json::from_slice::<Value>(data) else {
            self.start_if_needed(out);
            self.error("api_error", "unparsable event in upstream stream", out);
            return;
        };
        if let Some(e) = chunk.get("error").filter(|e| e.is_object()) {
            let kind = e["type"].as_str().unwrap_or("api_error");
            let msg = e["message"].as_str().unwrap_or("upstream error");
            self.start_if_needed(out);
            self.error(kind, msg, out);
            return;
        }
        self.start(&chunk, out);
        if let Some(u) = chunk.get("usage").filter(|u| u.is_object()) {
            self.usage = Counts::from_chat(u);
        }
        let Some(choice) = chunk.get("choices").and_then(|c| c.get(0)) else {
            return;
        };
        let delta = &choice["delta"];
        for key in ["content", "refusal"] {
            if let Some(t) = delta
                .get(key)
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
            {
                if !self.flush_calls(false, out) {
                    return;
                }
                self.text(t, out);
            }
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for c in calls {
                if !self.tool_call(c, out) {
                    return;
                }
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            if !self.flush_calls(reason == "length", out) {
                return;
            }
            self.close_text(out);
            self.stop_reason = Some(stop_reason(reason));
        }
    }

    fn start(&mut self, chunk: &Value, out: &mut Vec<u8>) {
        if self.started {
            return;
        }
        self.id = message_id(chunk["id"].as_str().unwrap_or(""));
        self.model = chunk["model"].as_str().unwrap_or("").to_owned();
        self.start_if_needed(out);
    }

    fn start_if_needed(&mut self, out: &mut Vec<u8>) {
        if self.started {
            return;
        }
        self.started = true;
        let message = json!({
            "id": self.id,
            "type": "message",
            "role": "assistant",
            "model": self.model,
            "content": [],
            "stop_reason": null,
            "stop_sequence": null,
            "usage": Counts::default().to_anthropic(),
        });
        sse_event(
            out,
            "message_start",
            &json!({ "type": "message_start", "message": message }),
        );
    }

    fn text(&mut self, text: &str, out: &mut Vec<u8>) {
        if !self.text_open {
            self.text_open = true;
            self.block_start(json!({ "type": "text", "text": "" }), out);
        }
        self.block_delta(json!({ "type": "text_delta", "text": text }), out);
    }

    fn close_text(&mut self, out: &mut Vec<u8>) {
        if self.text_open {
            self.text_open = false;
            self.block_stop(out);
        }
    }

    /// Apply one `tool_calls` delta entry. `false` when the stream was ended with an error.
    fn tool_call(&mut self, c: &Value, out: &mut Vec<u8>) -> bool {
        let index = c["index"].as_u64().unwrap_or(0);
        let id = c["id"].as_str().filter(|s| !s.is_empty());
        let known = self.calls.iter().rposition(|k| k.index == index);
        let slot = match known {
            // Same index, no new id: more of the same call, unless it already finished.
            Some(i)
                if id.is_none_or(|id| self.calls[i].id.is_empty() || self.calls[i].id == id) =>
            {
                if self.calls[i].phase == Phase::Closed {
                    self.error(
                        "api_error",
                        "upstream sent tool call data after the call finished",
                        out,
                    );
                    return false;
                }
                i
            }
            // New index, or a new id on a used index: a new call.
            _ => {
                self.calls.push(Call {
                    index,
                    id: String::new(),
                    name: String::new(),
                    args: String::new(),
                    scan: Scan::default(),
                    phase: Phase::Pending,
                });
                self.calls.len() - 1
            }
        };
        let call = &mut self.calls[slot];
        if let Some(id) = id {
            id.clone_into(&mut call.id);
        }
        let f = &c["function"];
        if let Some(name) = f["name"].as_str() {
            call.name.push_str(name);
        }
        if let Some(args) = f["arguments"].as_str() {
            call.scan.feed(args.as_bytes());
            call.args.push_str(args);
            self.buffered += args.len();
            if self.buffered > MAX_BUFFERED {
                self.error(
                    "api_error",
                    "tool call arguments too large to translate",
                    out,
                );
                return false;
            }
        }
        self.pump(out)
    }

    /// Open the first unfinished call when it is ready; close it when a later call exists and
    /// its arguments are complete; repeat.
    fn pump(&mut self, out: &mut Vec<u8>) -> bool {
        while let Some(at) = self.calls.iter().position(|k| k.phase != Phase::Closed) {
            let call = &self.calls[at];
            if call.phase == Phase::Pending {
                if call.id.is_empty() || call.name.is_empty() {
                    return true;
                }
                self.open_call(at, out);
            }
            let later = at + 1 < self.calls.len();
            let call = &mut self.calls[at];
            if !(later && call.scan.complete(&call.args)) {
                return true;
            }
            if !self.close_call(at, false, out) {
                return false;
            }
        }
        true
    }

    /// Finish every unfinished call. `truncated` is whether `finish_reason` was `length`.
    fn flush_calls(&mut self, truncated: bool, out: &mut Vec<u8>) -> bool {
        while let Some(at) = self.calls.iter().position(|k| k.phase != Phase::Closed) {
            let call = &self.calls[at];
            if call.id.is_empty() || call.name.is_empty() {
                self.error(
                    "api_error",
                    "upstream tool call without an id or a name",
                    out,
                );
                return false;
            }
            if call.phase == Phase::Pending {
                self.open_call(at, out);
            }
            if !self.close_call(at, truncated, out) {
                return false;
            }
        }
        true
    }

    fn open_call(&mut self, at: usize, out: &mut Vec<u8>) {
        self.close_text(out);
        let call = &mut self.calls[at];
        call.phase = Phase::Open;
        let block = json!({ "type": "tool_use", "id": call.id, "name": call.name, "input": {} });
        self.block_start(block, out);
    }

    fn close_call(&mut self, at: usize, truncated: bool, out: &mut Vec<u8>) -> bool {
        let args = mem::take(&mut self.calls[at].args);
        self.buffered = self.buffered.saturating_sub(args.len());
        let Some(input) = tool_input(&args, truncated) else {
            self.error(
                "api_error",
                "upstream tool call arguments are not a JSON object",
                out,
            );
            return false;
        };
        self.calls[at].phase = Phase::Closed;
        // Valid arguments go out as the model wrote them; `{}` stands for none.
        let partial = if input.get("_partial_arguments").is_some() || args.trim().is_empty() {
            input.to_string()
        } else {
            args
        };
        self.block_delta(
            json!({ "type": "input_json_delta", "partial_json": partial }),
            out,
        );
        self.block_stop(out);
        true
    }

    fn block_start(&self, block: Value, out: &mut Vec<u8>) {
        let ev = json!({ "type": "content_block_start", "index": self.next_block, "content_block": block });
        sse_event(out, "content_block_start", &ev);
    }

    fn block_delta(&self, delta: Value, out: &mut Vec<u8>) {
        let ev = json!({ "type": "content_block_delta", "index": self.next_block, "delta": delta });
        sse_event(out, "content_block_delta", &ev);
    }

    fn block_stop(&mut self, out: &mut Vec<u8>) {
        let ev = json!({ "type": "content_block_stop", "index": self.next_block });
        sse_event(out, "content_block_stop", &ev);
        self.next_block += 1;
    }

    fn complete(&mut self, out: &mut Vec<u8>) {
        self.close_text(out);
        let ev = json!({
            "type": "message_delta",
            "delta": { "stop_reason": self.stop_reason, "stop_sequence": null },
            "usage": self.usage.to_anthropic(),
        });
        sse_event(out, "message_delta", &ev);
        sse_event(out, "message_stop", &json!({ "type": "message_stop" }));
        self.done = true;
    }

    /// Stop whatever block is open, send the `error` event, end the stream.
    fn error(&mut self, kind: &str, message: &str, out: &mut Vec<u8>) {
        self.close_text(out);
        if self.calls.iter().any(|k| k.phase == Phase::Open) {
            self.block_stop(out);
        }
        self.calls = Vec::new();
        self.buffered = 0;
        let ev = json!({ "type": "error", "error": { "type": kind, "message": message } });
        sse_event(out, "error", &ev);
        self.done = true;
    }
}
