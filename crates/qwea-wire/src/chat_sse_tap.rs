use std::mem;

use bytes::Bytes;
use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::TapResult;
use crate::chat_usage_wire::ChatUsageWire;

/// Longest line, joined `data` payload and held event the tap keeps. A usage chunk is far
/// smaller, so a bigger event is relayed untouched and never parsed.
const MAX_EVENT: usize = 1 << 20;

#[derive(Deserialize)]
struct Chunk {
    model: Option<String>,
    choices: Option<Vec<IgnoredAny>>,
    usage: Option<ChatUsageWire>,
    error: Option<ChunkError>,
}

#[derive(Deserialize)]
struct ChunkError {
    #[serde(rename = "type", default)]
    kind: Option<String>,
}

/// Incremental reader of an OpenAI Chat Completions SSE stream. It extracts model and usage
/// and, when asked to, removes the final usage-only chunk (`choices: []`, `usage` set) that the
/// router requested with `stream_options.include_usage` but the client did not.
///
/// Chunks may split lines and events anywhere. Lines end in `\n`, `\r\n` or `\r`; multi-line
/// `data` is joined with `\n` and parsed on the blank line ending the event. Without stripping
/// every chunk is returned as it came in. With stripping an event is held back until its blank
/// line and then relayed byte for byte, except a usage-only one, which is dropped whole; an
/// event over 1 MiB is relayed as it arrives. `data: [DONE]` marks a completed stream; an
/// event carrying an `error` object records its type. Unparsable input is ignored; the tap
/// never fails.
#[allow(clippy::struct_excessive_bools)] // independent parser flags; a state enum adds nothing
pub struct ChatSseTap {
    strip_usage: bool,
    /// Content of the current line, `None` once it exceeded [`MAX_EVENT`].
    line: Option<Vec<u8>>,
    /// Bytes in the current line, terminator excluded; 0 means a blank line.
    line_len: usize,
    /// Last byte was `\r`, so a following `\n` ends nothing.
    prev_cr: bool,
    /// The blank line ending the event ended in `\r`; a `\n` may still follow.
    await_lf: bool,
    data: Vec<u8>,
    /// The event is too big to parse.
    over: bool,
    /// Raw bytes of the current event, kept only while stripping.
    raw: Vec<u8>,
    /// The current event is being relayed as it arrives (it grew past [`MAX_EVENT`]).
    relaying: bool,
    usage: Option<ChatUsageWire>,
    model: Option<String>,
    error_type: Option<String>,
    done: bool,
}

impl ChatSseTap {
    /// New tap. `strip_usage` removes the usage-only chunk from the relayed bytes.
    #[must_use]
    pub fn new(strip_usage: bool) -> Self {
        Self {
            strip_usage,
            line: Some(Vec::new()),
            line_len: 0,
            prev_cr: false,
            await_lf: false,
            data: Vec::new(),
            over: false,
            raw: Vec::new(),
            relaying: false,
            usage: None,
            model: None,
            error_type: None,
            done: false,
        }
    }

    /// Feed the next chunk of the response body; returns what to relay to the client. Without
    /// stripping that is `chunk` itself. With stripping it may be empty (an event is held) or
    /// hold several events.
    pub fn push(&mut self, chunk: Bytes) -> Bytes {
        let mut out = Vec::new();
        for &b in &chunk {
            self.byte(b, &mut out);
        }
        if self.strip_usage {
            Bytes::from(out)
        } else {
            chunk
        }
    }

    /// The body ended: returns the bytes still held back (an event without its blank line).
    pub fn flush(&mut self) -> Bytes {
        let mut out = Vec::new();
        if mem::take(&mut self.await_lf) {
            self.finish_event(&mut out);
        }
        out.append(&mut self.raw);
        Bytes::from(out)
    }

    /// Result so far; callable at any time, also after a client abort.
    #[must_use]
    pub fn finish(&self) -> TapResult {
        TapResult {
            counts: self
                .usage
                .map(ChatUsageWire::into_counts)
                .unwrap_or_default(),
            model: self.model.clone(),
            error_type: self.error_type.clone(),
            completed: self.done,
        }
    }

    /// Whether a `usage` object was seen. Without one the counts are unknown, not zero.
    #[must_use]
    pub fn has_usage(&self) -> bool {
        self.usage.is_some()
    }

    fn keep(&mut self, b: u8, out: &mut Vec<u8>) {
        if !self.strip_usage {
            return;
        }
        if self.relaying {
            out.push(b);
            return;
        }
        self.raw.push(b);
        if self.raw.len() > MAX_EVENT {
            out.append(&mut self.raw);
            self.relaying = true;
        }
    }

    fn byte(&mut self, b: u8, out: &mut Vec<u8>) {
        if mem::take(&mut self.await_lf) {
            if b == b'\n' {
                self.prev_cr = false;
                self.keep(b, out);
                self.finish_event(out);
                return;
            }
            self.finish_event(out);
        }
        self.keep(b, out);
        if mem::take(&mut self.prev_cr) && b == b'\n' {
            return;
        }
        match b {
            b'\n' | b'\r' => {
                self.prev_cr = b == b'\r';
                if self.line_len > 0 {
                    self.end_line();
                } else if b == b'\r' {
                    self.await_lf = true;
                } else {
                    self.finish_event(out);
                }
            }
            _ => {
                self.line_len += 1;
                if let Some(line) = &mut self.line {
                    if line.len() < MAX_EVENT {
                        line.push(b);
                    } else {
                        self.line = None;
                        self.over = true;
                    }
                }
            }
        }
    }

    fn end_line(&mut self) {
        self.line_len = 0;
        // An oversize line was dropped (`None`): `over` is already set.
        let mut line = self.line.take().unwrap_or_default();
        if let Some(value) = line.strip_prefix(b"data:") {
            let value = value.strip_prefix(b" ").unwrap_or(value);
            if self.data.len() + 1 + value.len() > MAX_EVENT {
                self.over = true;
            } else {
                if !self.data.is_empty() {
                    self.data.push(b'\n');
                }
                self.data.extend_from_slice(value);
            }
        }
        line.clear();
        self.line = Some(line);
    }

    /// The blank line ending the event has been read and is part of `raw`.
    fn finish_event(&mut self, out: &mut Vec<u8>) {
        let usage_only = !self.over && self.apply();
        if self.strip_usage && !(usage_only && !self.relaying) {
            out.append(&mut self.raw);
        } else {
            self.raw.clear();
        }
        self.relaying = false;
        self.over = false;
        self.data.clear();
        self.line_len = 0;
    }

    /// Read the event data; true when it is a usage-only chunk.
    fn apply(&mut self) -> bool {
        if self.data == b"[DONE]" {
            self.done = true;
            return false;
        }
        let Ok(c) = serde_json::from_slice::<Chunk>(&self.data) else {
            return false;
        };
        if let Some(m) = c.model.filter(|m| !m.is_empty()) {
            self.model.get_or_insert(m);
        }
        if let Some(e) = c.error {
            self.error_type = Some(e.kind.unwrap_or_default());
        }
        let has_usage = c.usage.is_some();
        if has_usage {
            self.usage = c.usage;
        }
        has_usage && c.choices.is_some_and(|c| c.is_empty())
    }
}

#[cfg(test)]
mod test {
    use bytes::Bytes;

    use super::ChatSseTap;
    use crate::TokenCounts;

    const CONTENT: &str = "data: {\"id\":\"c1\",\"model\":\"gpt-4o-2024-08-06\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hi\"}}],\"usage\":null}\n\n\
data: {\"id\":\"c1\",\"model\":\"gpt-4o-2024-08-06\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":null}\n\n";
    const USAGE: &str = "data: {\"id\":\"c1\",\"model\":\"gpt-4o-2024-08-06\",\"choices\":[],\"usage\":{\"prompt_tokens\":1200,\"completion_tokens\":42,\"prompt_tokens_details\":{\"cached_tokens\":1000}}}\n\n";
    const DONE: &str = "data: [DONE]\n\n";

    fn run(strip: bool, stream: &str, split: usize) -> (Vec<u8>, ChatSseTap) {
        let mut tap = ChatSseTap::new(strip);
        let mut out = Vec::new();
        for c in stream.as_bytes().chunks(split) {
            out.extend_from_slice(&tap.push(Bytes::copy_from_slice(c)));
        }
        out.extend_from_slice(&tap.flush());
        (out, tap)
    }

    fn full() -> String {
        format!("{CONTENT}{USAGE}{DONE}")
    }

    #[test]
    fn reads_usage_model_and_done() {
        let (out, tap) = run(false, &full(), 7);
        assert_eq!(out, full().as_bytes(), "untouched without stripping");
        let r = tap.finish();
        assert!(tap.has_usage() && r.completed && r.error_type.is_none());
        assert_eq!(r.model.as_deref(), Some("gpt-4o-2024-08-06"));
        assert_eq!(
            r.counts,
            TokenCounts {
                input: 200,
                cache_write_5m: 0,
                cache_write_1h: 0,
                cache_read: 1000,
                output: 42
            }
        );
    }

    #[test]
    fn stripping_drops_only_the_usage_event_at_every_split() {
        let expected = format!("{CONTENT}{DONE}");
        for split in [1, 2, 3, 5, 11, 64, 10_000] {
            let (out, tap) = run(true, &full(), split);
            assert_eq!(
                String::from_utf8(out).expect("utf8"),
                expected,
                "split {split}"
            );
            let r = tap.finish();
            assert!(
                r.completed && tap.has_usage(),
                "usage still read, split {split}"
            );
            assert_eq!(r.counts.output, 42);
        }
    }

    #[test]
    fn stripping_keeps_other_line_endings_and_extra_lines() {
        let crlf = full().replace('\n', "\r\n");
        let (out, _) = run(true, &crlf, 3);
        assert_eq!(
            String::from_utf8(out).expect("utf8"),
            format!("{CONTENT}{DONE}").replace('\n', "\r\n")
        );
        let cr = full().replace('\n', "\r");
        let (out, tap) = run(true, &cr, 1);
        assert_eq!(
            String::from_utf8(out).expect("utf8"),
            format!("{CONTENT}{DONE}").replace('\n', "\r")
        );
        assert!(tap.has_usage());
        let with_comment = format!(": keep-alive\n\n{CONTENT}event: usage\n{USAGE}{DONE}");
        let (out, _) = run(true, &with_comment, 4);
        assert_eq!(
            String::from_utf8(out).expect("utf8"),
            format!(": keep-alive\n\n{CONTENT}{DONE}")
        );
    }

    #[test]
    fn content_chunk_with_usage_is_never_dropped() {
        let inline = "data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n";
        let (out, tap) = run(true, inline, 5);
        assert_eq!(out, inline.as_bytes());
        assert_eq!(tap.finish().counts.output, 2);
    }

    #[test]
    fn unterminated_tail_is_relayed_and_truncation_is_visible() {
        let cut = format!("{CONTENT}data: {{\"choices\":[],\"usa");
        let (out, tap) = run(true, &cut, 9);
        assert_eq!(out, cut.as_bytes());
        let r = tap.finish();
        assert!(!r.completed && !tap.has_usage());
        let (out, tap) = run(
            true,
            "data: {\"error\":{\"message\":\"x\",\"type\":\"server_error\"}}\n\n",
            4,
        );
        assert!(!out.is_empty());
        assert_eq!(tap.finish().error_type.as_deref(), Some("server_error"));
    }

    #[test]
    fn oversize_event_is_relayed_and_not_parsed() {
        let big = format!(
            "data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":1}},\"pad\":\"{}\"}}\n\n{DONE}",
            "x".repeat(2 << 20)
        );
        let (out, tap) = run(true, &big, 100_000);
        assert_eq!(out, big.as_bytes());
        assert!(!tap.has_usage() && tap.finish().completed);
    }
}
