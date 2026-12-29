use std::mem;

/// Longest joined `data` payload [`SseEvents`] keeps. Tool inputs and thinking deltas can be
/// large; anything bigger is dropped to bound memory.
const MAX_EVENT: usize = 8 * 1024 * 1024;

/// Longest `event:` name kept; real names are under 32 bytes.
const MAX_NAME: usize = 256;

/// Bytes needed to tell `event: ` and `data: ` apart from every ignored field.
const PREFIX: usize = 7;

/// What the line being read is.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum LineState {
    /// Fewer than [`PREFIX`] bytes seen; they sit in `prefix`.
    #[default]
    Undecided,
    /// `event:` line, value goes to `event`.
    Event,
    /// `data:` line, value goes to `data`.
    Data,
    /// Comment, `id:`, `retry:` or unknown field: bytes are discarded unstored.
    Ignore,
    /// Oversize or belongs to a dropped event: bytes are discarded unstored.
    Skip,
}

/// Incremental parser of an Anthropic SSE stream that yields every event. Chunks may split
/// lines and events anywhere. Lines end in `\n`, `\r\n` or `\r`; multi-line `data` is joined
/// with `\n`. An event is delivered on the blank line ending it, when its `data` is not
/// empty. Fields other than `event:` and `data:` are ignored without being stored, so they
/// never count against a limit. An event whose joined `data` exceeds 8 MiB, or whose
/// `event:` name exceeds 256 bytes, is dropped whole; the next event is unaffected.
/// Same framing rules as [`SseUsageTap`](crate::SseUsageTap), which keeps only usage.
#[derive(Default)]
pub struct SseEvents {
    prefix: [u8; PREFIX],
    prefix_len: usize,
    state: LineState,
    /// Last byte was `\r`, so a leading `\n` of the next chunk ends nothing.
    prev_cr: bool,
    event: Vec<u8>,
    data: Vec<u8>,
    /// The event being read exceeded a limit; it is not delivered.
    skip_event: bool,
    overflowed: bool,
}

fn field_value(v: &[u8]) -> &[u8] {
    v.strip_prefix(b" ").unwrap_or(v)
}

impl SseEvents {
    /// Whether any event exceeded a framing limit.
    #[must_use]
    pub fn overflowed(&self) -> bool {
        self.overflowed
    }
    /// Empty parser.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed the next chunk of the response body; `on_event` gets the event name (empty when
    /// the event has none) and the data of every event completed by this chunk.
    pub fn push(&mut self, mut chunk: &[u8], mut on_event: impl FnMut(&[u8], &[u8])) {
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
            self.end_line(&mut on_event);
            chunk = &rest[1..];
        }
    }

    fn append(&mut self, mut bytes: &[u8]) {
        if self.state == LineState::Undecided {
            let n = bytes.len().min(PREFIX - self.prefix_len);
            self.prefix[self.prefix_len..self.prefix_len + n].copy_from_slice(&bytes[..n]);
            self.prefix_len += n;
            bytes = &bytes[n..];
            if self.prefix_len < PREFIX {
                return;
            }
            self.decide();
        }
        self.value(bytes);
    }

    /// Classify the line from its first bytes and store the value part already buffered.
    fn decide(&mut self) {
        let buf = self.prefix;
        let line = &buf[..self.prefix_len];
        if let Some(v) = line.strip_prefix(b"event:") {
            if self.skip_event {
                self.state = LineState::Skip;
            } else {
                self.state = LineState::Event;
                self.event.clear();
                self.value(field_value(v));
            }
        } else if let Some(v) = line.strip_prefix(b"data:") {
            if self.skip_event {
                self.state = LineState::Skip;
            } else {
                self.state = LineState::Data;
                if !self.data.is_empty() {
                    self.data.push(b'\n');
                }
                self.value(field_value(v));
            }
        } else {
            self.state = LineState::Ignore;
        }
    }

    /// Store value bytes of the current line, dropping the event when a limit is hit.
    fn value(&mut self, bytes: &[u8]) {
        let (buf, max) = match self.state {
            LineState::Event => (&mut self.event, MAX_NAME),
            LineState::Data => (&mut self.data, MAX_EVENT),
            _ => return,
        };
        if buf.len() + bytes.len() > max {
            self.skip_event = true;
            self.overflowed = true;
            self.state = LineState::Skip;
            self.event.clear();
            // Release the memory now, not at the blank line.
            self.data = Vec::new();
        } else {
            buf.extend_from_slice(bytes);
        }
    }

    fn end_line(&mut self, on_event: &mut impl FnMut(&[u8], &[u8])) {
        if self.state == LineState::Undecided {
            if self.prefix_len == 0 {
                self.dispatch(on_event);
            } else {
                self.decide();
            }
        }
        self.state = LineState::Undecided;
        self.prefix_len = 0;
    }

    fn dispatch(&mut self, on_event: &mut impl FnMut(&[u8], &[u8])) {
        if !self.skip_event && !self.data.is_empty() {
            on_event(&self.event, &self.data);
        }
        self.event.clear();
        self.data.clear();
        self.skip_event = false;
    }
}

#[cfg(test)]
mod test {
    use super::{MAX_EVENT, SseEvents};

    type Events = Vec<(Vec<u8>, Vec<u8>)>;

    const STREAM: &str = "event: message_start\r\n\
data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":25}}}\r\n\r\n\
event: content_block_start\n\
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hel\"}}\n\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"lo\"}}\n\n\
event: content_block_start\n\
data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"read\"}}\n\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"pa\"}}\n\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"th\\\":\"}}\n\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"a\\\"}\"}}\n\n\
event: content_block_stop\n\
data: {\"type\":\"content_block_stop\",\"index\":1}\n\n\
event: ping\r\ndata: {\"type\":\"ping\"}\r\n\r\n\
: a comment line\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":42}}\n\n\
event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

    fn collect(chunks: &[&[u8]]) -> Events {
        let mut parser = SseEvents::new();
        let mut out = Events::new();
        for chunk in chunks {
            parser.push(chunk, |e, d| out.push((e.to_vec(), d.to_vec())));
        }
        out
    }

    #[test]
    fn whole_stream_yields_every_event() {
        let events = collect(&[STREAM.as_bytes()]);
        assert_eq!(events.len(), 12);
        assert_eq!(events[0].0, b"message_start");
        assert_eq!(events[8].1, br#"{"type":"content_block_stop","index":1}"#);
        assert_eq!(events[9].0, b"ping");
        assert_eq!(events[11].0, b"message_stop");
    }

    #[test]
    fn identical_events_for_every_two_way_split() {
        let bytes = STREAM.as_bytes();
        let whole = collect(&[bytes]);
        for i in 1..bytes.len() {
            assert_eq!(collect(&[&bytes[..i], &bytes[i..]]), whole, "split at {i}");
        }
        let singles: Vec<&[u8]> = bytes.chunks(1).collect();
        assert_eq!(collect(&singles), whole, "byte at a time");
    }

    #[test]
    fn cr_only_stream_identical_for_every_split() {
        let cr = STREAM.replace("\r\n", "\n").replace('\n', "\r");
        let bytes = cr.as_bytes();
        let whole = collect(&[STREAM.as_bytes()]);
        for i in 1..bytes.len() {
            assert_eq!(collect(&[&bytes[..i], &bytes[i..]]), whole, "split at {i}");
        }
    }

    #[test]
    fn id_retry_and_comment_fields_are_ignored() {
        let events = collect(&[b"id: 7\nretry: 100\n: note\nevent: x\ndata: a\nfoo: bar\n\n"]);
        assert_eq!(events, [(b"x".to_vec(), b"a".to_vec())]);
    }

    #[test]
    fn oversize_ignored_line_drops_nothing() {
        let mut input = b"event: keep\n: ".to_vec();
        input.resize(input.len() + MAX_EVENT + 1, b'z');
        input.extend_from_slice(b"\ndata: a\nid: 1\n\nevent: next\ndata: ok\n\n");
        let mut parser = SseEvents::new();
        let mut out = Events::new();
        for chunk in input.chunks(64 * 1024) {
            parser.push(chunk, |e, d| out.push((e.to_vec(), d.to_vec())));
        }
        assert_eq!(
            out,
            [
                (b"keep".to_vec(), b"a".to_vec()),
                (b"next".to_vec(), b"ok".to_vec())
            ]
        );
        assert!(parser.data.capacity() < 1024 && parser.event.capacity() < 1024);
    }

    #[test]
    fn oversize_event_name_drops_its_event_only() {
        let long = "n".repeat(300);
        let input = format!("event: {long}\ndata: lost\n\nevent: next\ndata: ok\n\n");
        assert_eq!(
            collect(&[input.as_bytes()]),
            [(b"next".to_vec(), b"ok".to_vec())]
        );
    }

    #[test]
    fn empty_chunk_between_cr_and_lf() {
        let events = collect(&[b"data: a\r", b"", b"\n\r", b"", b"\n", b"data: b\r\n\r\n"]);
        assert_eq!(
            events,
            [(Vec::new(), b"a".to_vec()), (Vec::new(), b"b".to_vec())]
        );
    }

    #[test]
    fn cr_and_lf_in_three_separate_chunks() {
        let events = collect(&[b"event: x\ndata: a", b"\r", b"\n", b"\r", b"\n"]);
        assert_eq!(events, [(b"x".to_vec(), b"a".to_vec())]);
    }

    #[test]
    fn identical_events_for_every_pair_of_splits() {
        // Short stream: every pair of split positions is about 2000 runs.
        let small = "id: 1\r\nevent: ab\r\ndata: x\r\ndata: y\r\n\r\n: c\rdata:z\r\r";
        for variant in [
            small.to_string(),
            small.replace("\r\n", "\n"),
            small.replace("\r\n", "\r"),
        ] {
            let bytes = variant.as_bytes();
            let whole = collect(&[bytes]);
            assert!(!whole.is_empty());
            for i in 0..=bytes.len() {
                for j in i..=bytes.len() {
                    let got = collect(&[&bytes[..i], &bytes[i..j], &bytes[j..]]);
                    assert_eq!(got, whole, "splits at {i}, {j} of {variant:?}");
                }
            }
        }
    }

    #[test]
    fn crlf_split_across_chunks_is_one_terminator() {
        // A second line end here would dispatch the half event.
        let events = collect(&[b"event: x\r\ndata: a\r", b"\ndata: b\r\n\r\n"]);
        assert_eq!(events, [(b"x".to_vec(), b"a\nb".to_vec())]);
    }

    #[test]
    fn data_without_event_name_and_without_leading_space() {
        let events = collect(&[b"data:a\n\ndata:  b\n\n"]);
        assert_eq!(
            events,
            [(Vec::new(), b"a".to_vec()), (Vec::new(), b" b".to_vec())]
        );
    }

    #[test]
    fn event_without_data_is_not_delivered_and_name_resets() {
        let events = collect(&[b"event: x\n\ndata: a\n\n"]);
        assert_eq!(events, [(Vec::new(), b"a".to_vec())]);
    }

    #[test]
    fn oversize_data_is_dropped_and_next_event_delivered() {
        let mut parser = SseEvents::new();
        let mut out = Events::new();
        let mut push = |parser: &mut SseEvents, chunk: &[u8]| {
            parser.push(chunk, |e, d| out.push((e.to_vec(), d.to_vec())));
        };
        push(&mut parser, b"event: big\ndata: ");
        let junk = vec![b'x'; 64 * 1024];
        for _ in 0..(2 * MAX_EVENT / junk.len()) {
            push(&mut parser, &junk);
        }
        // Held bytes are released as soon as the limit is hit, not at the blank line.
        assert_eq!(parser.data.capacity(), 0);
        push(&mut parser, b"\ndata: tail\n\n");
        push(&mut parser, b"event: next\ndata: ok\n\n");
        assert_eq!(out, [(b"next".to_vec(), b"ok".to_vec())]);
    }

    #[test]
    fn oversize_joined_data_drops_event() {
        let line = format!("data: {}\n", "y".repeat(MAX_EVENT / 2));
        let mut input = line.repeat(3).into_bytes();
        input.extend_from_slice(b"\nevent: next\ndata: ok\n\n");
        assert_eq!(collect(&[&input]), [(b"next".to_vec(), b"ok".to_vec())]);
    }
}
