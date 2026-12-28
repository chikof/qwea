use std::mem;

use serde::Deserialize;

use crate::{TokenCounts, UsageWire};

/// Longest line, and longest joined `data` payload, the tap keeps. Usage events are far smaller.
const MAX_LINE: usize = 1 << 20;
/// Bytes needed to tell `event:` and `data:` lines from the rest.
const PREFIX: usize = b"event:".len();

/// What the tap learned from a stream.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TapResult {
    /// Merged token counts.
    pub counts: TokenCounts,
    /// Model from `message_start`.
    pub model: Option<String>,
    /// `error.type` of an `error` event.
    pub error_type: Option<String>,
    /// A `message_stop` event was seen.
    pub completed: bool,
}

#[derive(Deserialize)]
struct Event {
    #[serde(rename = "type", default)]
    kind: String,
    message: Option<StartMessage>,
    usage: Option<UsageWire>,
    error: Option<EventError>,
}

#[derive(Deserialize)]
struct StartMessage {
    model: Option<String>,
    usage: Option<UsageWire>,
}

#[derive(Deserialize)]
struct EventError {
    #[serde(rename = "type", default)]
    kind: String,
}

/// What happens to the line being read.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum LineState {
    /// Fewer than [`PREFIX`] bytes seen; field not known yet.
    #[default]
    Undecided,
    /// An `event:` line, or a `data:` line of an event the tap reads.
    Keep,
    /// Any other line, or one longer than [`MAX_LINE`]; its bytes are dropped.
    Skip,
}

/// Whether the data of the current event is read, decided by its `event:` name.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum EventFilter {
    /// No `event:` line yet: read the data and look at its `type`.
    #[default]
    Unnamed,
    /// `message_start`, `message_delta`, `message_stop` or `error`.
    Usage,
    /// Any other event, or a data payload over [`MAX_LINE`].
    Other,
}

/// Facts gathered from dispatched events.
#[derive(Clone, Default)]
struct Seen {
    usage: UsageWire,
    model: Option<String>,
    error_type: Option<String>,
    completed: bool,
}

impl Seen {
    fn apply(&mut self, data: &[u8]) {
        let Ok(ev) = serde_json::from_slice::<Event>(data) else {
            return;
        };
        match ev.kind.as_str() {
            "message_start" => {
                if let Some(m) = ev.message {
                    self.model = m.model.or(self.model.take());
                    if let Some(u) = m.usage {
                        self.usage.merge(&u);
                    }
                }
            }
            "message_delta" => {
                if let Some(u) = ev.usage {
                    self.usage.merge(&u);
                }
            }
            "message_stop" => self.completed = true,
            "error" => self.error_type = ev.error.map(|e| e.kind),
            _ => {}
        }
    }
}

/// Incremental reader of an Anthropic SSE stream that extracts usage. Chunks may split lines
/// and events anywhere. Lines end in `\n`, `\r\n` or `\r`; multi-line `data` is joined with
/// `\n` and parsed on the blank line ending the event. Lines and event data over 1 MiB are
/// dropped, which bounds memory.
/// Unparsable input is ignored; the tap never fails.
#[derive(Default)]
pub struct SseUsageTap {
    line: Vec<u8>,
    line_state: LineState,
    /// Last byte was `\r`, so a leading `\n` of the next chunk ends nothing.
    prev_cr: bool,
    filter: EventFilter,
    data: Vec<u8>,
    seen: Seen,
}

fn field_value(v: &[u8]) -> &[u8] {
    v.strip_prefix(b" ").unwrap_or(v)
}

impl SseUsageTap {
    /// Empty tap.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed the next chunk of the response body.
    pub fn push(&mut self, mut chunk: &[u8]) {
        while let Some(&first) = chunk.first() {
            if mem::take(&mut self.prev_cr) && first == b'\n' {
                chunk = &chunk[1..];
                continue;
            }
            let end = chunk.iter().position(|&b| b == b'\n' || b == b'\r');
            let (head, rest) = chunk.split_at(end.unwrap_or(chunk.len()));
            self.append(head);
            let Some(&term) = rest.first() else {
                break;
            };
            self.prev_cr = term == b'\r';
            self.end_line();
            chunk = &rest[1..];
        }
    }

    fn append(&mut self, mut bytes: &[u8]) {
        if self.line_state == LineState::Undecided {
            let n = bytes.len().min(PREFIX.saturating_sub(self.line.len()));
            self.line.extend_from_slice(&bytes[..n]);
            bytes = &bytes[n..];
            if self.line.len() < PREFIX {
                return;
            }
            self.decide();
        }
        if self.line_state == LineState::Keep {
            if self.line.len() + bytes.len() > MAX_LINE {
                self.line_state = LineState::Skip;
                self.line.clear();
            } else {
                self.line.extend_from_slice(bytes);
            }
        }
    }

    fn decide(&mut self) {
        let keep = self.line.starts_with(b"event:")
            || (self.line.starts_with(b"data:") && self.filter != EventFilter::Other);
        self.line_state = if keep {
            LineState::Keep
        } else {
            LineState::Skip
        };
    }

    fn end_line(&mut self) {
        if self.line_state == LineState::Undecided {
            if self.line.is_empty() {
                self.dispatch();
                return;
            }
            self.decide();
        }
        if self.line_state == LineState::Keep {
            self.field();
        }
        self.line.clear();
        self.line_state = LineState::Undecided;
    }

    fn field(&mut self) {
        if let Some(name) = self.line.strip_prefix(b"event:") {
            self.filter = match field_value(name) {
                b"message_start" | b"message_delta" | b"message_stop" | b"error" => {
                    EventFilter::Usage
                }
                _ => EventFilter::Other,
            };
        } else if let Some(value) = self.line.strip_prefix(b"data:") {
            let value = field_value(value);
            if self.data.len() + 1 + value.len() > MAX_LINE {
                self.filter = EventFilter::Other;
                self.data.clear();
                return;
            }
            if !self.data.is_empty() {
                self.data.push(b'\n');
            }
            self.data.extend_from_slice(value);
        }
    }

    fn dispatch(&mut self) {
        if self.filter != EventFilter::Other && !self.data.is_empty() {
            self.seen.apply(&self.data);
        }
        self.data.clear();
        self.filter = EventFilter::Unnamed;
    }

    /// Result so far; callable at any time, also after a client abort. Data of an event whose
    /// blank line has not arrived yet is included.
    #[must_use]
    pub fn finish(&self) -> TapResult {
        let mut seen = self.seen.clone();
        if self.filter != EventFilter::Other && !self.data.is_empty() {
            seen.apply(&self.data);
        }
        TapResult {
            counts: seen.usage.into_counts(),
            model: seen.model,
            error_type: seen.error_type,
            completed: seen.completed,
        }
    }
}

#[cfg(test)]
mod test {
    use super::SseUsageTap;
    use crate::TokenCounts;

    const STREAM: &str = "event: message_start\r\n\
data: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-sonnet-5\",\"usage\":{\"input_tokens\":25,\"cache_creation_input_tokens\":10,\"cache_read_input_tokens\":100,\"output_tokens\":1}}}\r\n\r\n\
event: ping\ndata: {\"type\":\"ping\"}\n\n\
data: {not json\n\n\
data: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"hi\"}}\n\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":42}}\n\n\
event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

    #[test]
    fn delta_overrides_only_present_fields() {
        let mut t = SseUsageTap::new();
        t.push(STREAM.as_bytes());
        let r = t.finish();
        assert_eq!(
            r.counts,
            TokenCounts {
                input: 25,
                cache_write_5m: 10,
                cache_write_1h: 0,
                cache_read: 100,
                output: 42
            }
        );
        assert_eq!(r.model.as_deref(), Some("claude-sonnet-5"));
        assert!(r.completed);
        assert_eq!(r.error_type, None);
    }

    #[test]
    fn identical_result_for_every_two_way_split() {
        let whole = {
            let mut t = SseUsageTap::new();
            t.push(STREAM.as_bytes());
            t.finish()
        };
        let bytes = STREAM.as_bytes();
        for i in 1..bytes.len() {
            let mut t = SseUsageTap::new();
            t.push(&bytes[..i]);
            t.push(&bytes[i..]);
            assert_eq!(t.finish(), whole, "split at {i}");
        }
        let mut t = SseUsageTap::new();
        for b in bytes {
            t.push(std::slice::from_ref(b));
        }
        assert_eq!(t.finish(), whole, "byte at a time");
    }

    #[test]
    fn error_event_and_incomplete_stream() {
        let mut t = SseUsageTap::new();
        t.push(b"data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"x\"}}\n\n");
        let r = t.finish();
        assert_eq!(r.error_type.as_deref(), Some("overloaded_error"));
        assert!(!r.completed);
    }

    #[test]
    fn oversize_line_is_dropped_and_later_events_still_parsed() {
        let mut t = SseUsageTap::new();
        t.push(b"data: ");
        let junk = vec![b'x'; 64 * 1024];
        for _ in 0..(2 * super::MAX_LINE / junk.len()) {
            t.push(&junk);
        }
        // Growth may round capacity up, but never to the 2 MiB pushed.
        assert!(t.line.capacity() < 2 * super::MAX_LINE && t.data.is_empty());
        t.push(b"\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n");
        assert!(t.finish().completed);
    }

    #[test]
    fn cr_only_terminators() {
        let mut t = SseUsageTap::new();
        t.push(STREAM.replace("\r\n", "\n").replace('\n', "\r").as_bytes());
        let mut lf = SseUsageTap::new();
        lf.push(STREAM.as_bytes());
        assert_eq!(t.finish(), lf.finish());
    }

    #[test]
    fn crlf_split_across_chunks_is_one_terminator() {
        let mut t = SseUsageTap::new();
        t.push(b"event: message_delta\r\ndata: {\"type\":\"message_delta\",\r");
        // A second line end here would dispatch the half event and drop its usage.
        t.push(b"\ndata: \"usage\":{\"output_tokens\":7}}\r\n\r\n");
        assert_eq!(t.finish().counts.output, 7);
    }

    #[test]
    fn multi_line_data_is_joined() {
        let mut t = SseUsageTap::new();
        t.push(b"event: message_delta\ndata: {\"type\":\"message_delta\",\ndata: \"usage\":{\"output_tokens\":9}}\n\n");
        assert_eq!(t.finish().counts.output, 9);
    }

    #[test]
    fn data_of_non_usage_events_is_not_parsed() {
        let mut t = SseUsageTap::new();
        t.push(b"event: ping\ndata: {\"type\":\"message_stop\"}\n\n");
        assert!(!t.finish().completed);
        t.push(b"data: {\"type\":\"message_stop\"}\n\n");
        assert!(t.finish().completed, "unnamed event falls back to type");
    }
}
