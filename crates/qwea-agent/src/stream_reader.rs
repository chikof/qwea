use std::borrow::Cow;

use qwea_oauth::anthropic::strip_mcp_tool_prefix;
use qwea_wire::{SseEvents, SseUsageTap, TokenCounts};
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::agent_error::{AgentError, STREAM_CUT};
use crate::content_block::{ContentBlock, Message, Role};
use crate::sink::{AgentEvent, Sink};

/// Largest content block index accepted; the API sends a handful.
const MAX_BLOCKS: usize = 1024;

const BAD_TOOL_JSON: &str = "invalid tool input JSON";

/// One finished model response.
pub(crate) struct Turn {
    pub(crate) message: Message,
    pub(crate) stop_reason: Option<Box<str>>,
    pub(crate) counts: TokenCounts,
    /// The model that answered: the request can name an alias.
    pub(crate) model: Option<String>,
}

/// A JSON string borrowed from the event when it has no escapes. `Option<Cow<str>>` with
/// `#[serde(borrow)]` would not borrow: serde only does so for a `Cow` field itself.
#[derive(Deserialize)]
struct Str<'a>(#[serde(borrow)] Cow<'a, str>);

fn opt<'s>(s: Option<&'s Str<'_>>) -> &'s str {
    s.map_or("", |s| &s.0)
}

// Borrowed where possible: a text delta is copied once, into its block, not twice.
#[derive(Deserialize)]
struct Event<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    index: Option<usize>,
    #[serde(borrow)]
    content_block: Option<BlockStart<'a>>,
    #[serde(borrow)]
    delta: Option<Delta<'a>>,
    error: Option<ApiError>,
}

#[derive(Deserialize)]
struct BlockStart<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    id: Option<Box<str>>,
    name: Option<Box<str>>,
    data: Option<Box<str>>,
}

#[derive(Deserialize)]
struct Delta<'a> {
    #[serde(rename = "type", default, borrow)]
    kind: Cow<'a, str>,
    #[serde(borrow)]
    text: Option<Str<'a>>,
    #[serde(borrow)]
    thinking: Option<Str<'a>>,
    signature: Option<Box<str>>,
    #[serde(borrow)]
    partial_json: Option<Str<'a>>,
    stop_reason: Option<Box<str>>,
}

#[derive(Deserialize)]
struct ApiError {
    #[serde(rename = "type", default)]
    kind: Box<str>,
    #[serde(default)]
    message: Box<str>,
}

/// A block while its deltas arrive.
enum Slot {
    Text(String),
    Thinking {
        thinking: String,
        signature: Box<str>,
    },
    Redacted(Box<str>),
    Tool {
        id: Box<str>,
        name: Box<str>,
        json: String,
    },
    Done(ContentBlock),
    /// A block of a type this version does not know: its deltas are ignored and it is left out
    /// of the message.
    Skipped,
}

impl Slot {
    fn finish(self) -> Result<Option<ContentBlock>, AgentError> {
        Ok(Some(match self {
            Self::Text(text) => ContentBlock::Text { text: text.into() },
            Self::Thinking {
                thinking,
                signature,
            } => ContentBlock::Thinking {
                thinking: thinking.into(),
                signature,
            },
            Self::Redacted(data) => ContentBlock::RedactedThinking { data },
            Self::Tool { id, name, json } => {
                let json = if json.trim().is_empty() {
                    "{}".to_owned()
                } else {
                    json
                };
                let input =
                    RawValue::from_string(json).map_err(|_| AgentError::Stream(BAD_TOOL_JSON))?;
                ContentBlock::ToolUse { id, name, input }
            }
            Self::Done(block) => block,
            Self::Skipped => return Ok(None),
        }))
    }
}

/// Folds SSE chunks into a [`Turn`].
pub(crate) struct Reader<'a> {
    sink: &'a Sink,
    events: SseEvents,
    usage: SseUsageTap,
    blocks: Vec<Option<Slot>>,
    stop_reason: Option<Box<str>>,
    done: bool,
    failed: Option<AgentError>,
    /// A tool input did not parse. Fine when `max_tokens` cut it off (the block is dropped),
    /// a protocol error otherwise; `stop_reason` arrives after the block.
    cut_tool: bool,
    /// OAuth response: strip the outbound `mcp_` prefix from tool names.
    strip_mcp: bool,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(sink: &'a Sink) -> Self {
        Self {
            sink,
            events: SseEvents::new(),
            usage: SseUsageTap::new(),
            blocks: Vec::new(),
            stop_reason: None,
            done: false,
            failed: None,
            cut_tool: false,
            strip_mcp: false,
        }
    }

    /// Strip a leading `mcp_` from inbound tool names (OAuth account).
    pub(crate) fn with_strip_mcp(mut self, strip_mcp: bool) -> Self {
        self.strip_mcp = strip_mcp;
        self
    }

    /// The message is complete.
    pub(crate) fn is_done(&self) -> bool {
        self.done
    }

    /// Feed one body chunk; the first protocol error is returned and ends the stream.
    pub(crate) fn push(&mut self, chunk: &[u8]) -> Result<(), AgentError> {
        self.usage.push(chunk);
        // `SseEvents` borrows `self.events` mutably while the callback needs the rest of `self`.
        let mut events = std::mem::take(&mut self.events);
        events.push(chunk, |_, data| {
            if self.failed.is_none()
                && !self.done
                && let Err(e) = self.event(data)
            {
                self.failed = Some(e);
            }
        });
        self.events = events;
        self.failed.take().map_or(Ok(()), Err)
    }

    fn slot(&mut self, index: Option<usize>) -> Result<&mut Slot, AgentError> {
        index
            .and_then(|i| self.blocks.get_mut(i))
            .and_then(Option::as_mut)
            .ok_or(AgentError::Stream("event for a block that was not started"))
    }

    fn event(&mut self, data: &[u8]) -> Result<(), AgentError> {
        let ev: Event =
            serde_json::from_slice(data).map_err(|_| AgentError::Stream("invalid event JSON"))?;
        match &*ev.kind {
            "content_block_start" => self.start(&ev)?,
            "content_block_delta" => self.delta(&ev)?,
            "content_block_stop" => {
                let slot = self.slot(ev.index)?;
                let taken = std::mem::replace(slot, Slot::Skipped);
                if let Some(block) = self.finish_slot(taken)? {
                    *self.slot(ev.index)? = Slot::Done(block);
                }
            }
            "message_delta" => {
                if let Some(reason) = ev.delta.and_then(|d| d.stop_reason) {
                    self.stop_reason = Some(reason);
                }
            }
            "error" => {
                let e = ev.error.unwrap_or(ApiError {
                    kind: "api_error".into(),
                    message: "".into(),
                });
                return Err(AgentError::Api {
                    status: 200,
                    kind: e.kind,
                    message: e.message,
                });
            }
            "message_stop" => self.done = true,
            // `message_start`, `ping` and event types added later carry nothing we need.
            _ => {}
        }
        Ok(())
    }

    /// Finish a block; a tool input that is not JSON is remembered in `cut_tool` and the block
    /// dropped.
    fn finish_slot(&mut self, slot: Slot) -> Result<Option<ContentBlock>, AgentError> {
        match slot.finish() {
            Err(AgentError::Stream(BAD_TOOL_JSON)) => {
                self.cut_tool = true;
                Ok(None)
            }
            r => r,
        }
    }

    fn start(&mut self, ev: &Event<'_>) -> Result<(), AgentError> {
        let i = ev
            .index
            .filter(|&i| i < MAX_BLOCKS)
            .ok_or(AgentError::Stream("bad block index"))?;
        let b = ev
            .content_block
            .as_ref()
            .ok_or(AgentError::Stream("block start without block"))?;
        let slot = match &*b.kind {
            "text" => Slot::Text(String::new()),
            "thinking" => Slot::Thinking {
                thinking: String::new(),
                signature: "".into(),
            },
            "redacted_thinking" => Slot::Redacted(b.data.clone().unwrap_or_default()),
            "tool_use" => {
                let name = b
                    .name
                    .clone()
                    .ok_or(AgentError::Stream("tool_use without name"))?;
                let name = if self.strip_mcp {
                    strip_mcp_tool_prefix(&name).into()
                } else {
                    name
                };
                Slot::Tool {
                    id: b
                        .id
                        .clone()
                        .ok_or(AgentError::Stream("tool_use without id"))?,
                    name,
                    json: String::new(),
                }
            }
            _ => Slot::Skipped,
        };
        if self.blocks.len() <= i {
            self.blocks.resize_with(i + 1, || None);
        }
        if self.blocks[i].is_some() {
            return Err(AgentError::Stream("block index started twice"));
        }
        self.blocks[i] = Some(slot);
        Ok(())
    }

    fn delta(&mut self, ev: &Event<'_>) -> Result<(), AgentError> {
        let sink = self.sink;
        let d = ev
            .delta
            .as_ref()
            .ok_or(AgentError::Stream("delta event without delta"))?;
        let bad = AgentError::Stream("delta does not match its block");
        match (&*d.kind, self.slot(ev.index)?) {
            (_, Slot::Skipped) => {}
            ("text_delta", Slot::Text(t)) => {
                let s = opt(d.text.as_ref());
                t.push_str(s);
                sink.emit(&AgentEvent::TextDelta(s));
            }
            ("thinking_delta", Slot::Thinking { thinking, .. }) => {
                let s = opt(d.thinking.as_ref());
                thinking.push_str(s);
                sink.emit(&AgentEvent::ThinkingDelta(s));
            }
            ("signature_delta", Slot::Thinking { signature, .. }) => {
                *signature = d.signature.clone().unwrap_or_default();
            }
            ("input_json_delta", Slot::Tool { json, .. }) => {
                json.push_str(opt(d.partial_json.as_ref()));
            }
            ("text_delta" | "thinking_delta" | "signature_delta" | "input_json_delta", _) => {
                return Err(bad);
            }
            // Delta types added later (citations, ...) carry nothing we keep.
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn finish(mut self) -> Result<Turn, AgentError> {
        if !self.done {
            return Err(AgentError::Stream(STREAM_CUT));
        }
        let mut content = Vec::new();
        for slot in std::mem::take(&mut self.blocks).into_iter().flatten() {
            content.extend(self.finish_slot(slot)?);
        }
        if self.cut_tool && self.stop_reason.as_deref() != Some("max_tokens") {
            return Err(AgentError::Stream(BAD_TOOL_JSON));
        }
        if content.is_empty() && self.cut_tool {
            content.push(ContentBlock::Text {
                text: "[response cut off]".into(),
            });
        }
        if content.is_empty() {
            return Err(AgentError::Stream("response had no content"));
        }
        let usage = self.usage.finish();
        Ok(Turn {
            message: Message {
                role: Role::Assistant,
                content,
            },
            stop_reason: self.stop_reason,
            counts: usage.counts,
            model: usage.model,
        })
    }
}

/// Read a 2xx streaming response to its end. Text and thinking deltas go to `sink` as they
/// arrive; usage comes from the stream's own `usage` fields.
pub(crate) async fn read_turn(
    mut resp: reqwest::Response,
    sink: &Sink,
    strip_mcp: bool,
) -> Result<Turn, AgentError> {
    let mut reader = Reader::new(sink).with_strip_mcp(strip_mcp);
    while !reader.done {
        let Some(chunk) = resp.chunk().await? else {
            break;
        };
        reader.push(&chunk)?;
    }
    reader.finish()
}

#[cfg(test)]
mod test {
    use qwea_wire::TokenCounts;

    use super::Reader;
    use crate::content_block::ContentBlock;
    use crate::sink::Sink;

    const STREAM: &str = "event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":25,\"cache_read_input_tokens\":100,\"output_tokens\":1}}}\n\n\
event: content_block_start\n\
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hel\"}}\n\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"lo\"}}\n\n\
data: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_1\",\"name\":\"read\",\"input\":{}}}\n\n\
data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"pa\"}}\n\n\
data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"th\\\":\"}}\n\n\
data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"a.rs\\\"}\"}}\n\n\
data: {\"type\":\"content_block_stop\",\"index\":1}\n\n\
event: ping\ndata: {\"type\":\"ping\"}\n\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":42}}\n\n\
data: {\"type\":\"message_stop\"}\n\n";

    fn read(stream: &str, step: usize) -> Result<super::Turn, crate::AgentError> {
        let sink = Sink::Null;
        let mut r = Reader::new(&sink);
        for chunk in stream.as_bytes().chunks(step) {
            r.push(chunk)?;
        }
        r.finish()
    }

    #[test]
    fn text_and_split_tool_input_become_one_message() {
        for step in [1, 7, STREAM.len()] {
            let t = read(STREAM, step).expect("turn");
            assert_eq!(t.stop_reason.as_deref(), Some("tool_use"));
            assert_eq!(
                t.counts,
                TokenCounts {
                    input: 25,
                    cache_read: 100,
                    output: 42,
                    ..TokenCounts::default()
                }
            );
            let [
                ContentBlock::Text { text },
                ContentBlock::ToolUse { id, name, input },
            ] = &t.message.content[..]
            else {
                panic!("blocks: {:?}", t.message.content);
            };
            assert_eq!((&**text, &**id, &**name), ("Hello", "tu_1", "read"));
            assert_eq!(input.get(), r#"{"path":"a.rs"}"#);
        }
    }

    fn ev(json: &str) -> String {
        format!("data: {json}\n\n")
    }

    #[test]
    fn thinking_redacted_and_sparse_indices() {
        let s = [
            ev(r#"{"type":"content_block_start","index":2,"content_block":{"type":"thinking","thinking":""}}"#),
            ev(r#"{"type":"content_block_delta","index":2,"delta":{"type":"thinking_delta","thinking":"hm"}}"#),
            ev(r#"{"type":"content_block_delta","index":2,"delta":{"type":"signature_delta","signature":"sig"}}"#),
            ev(r#"{"type":"content_block_stop","index":2}"#),
            ev(r#"{"type":"content_block_start","index":5,"content_block":{"type":"redacted_thinking","data":"xx"}}"#),
            ev(r#"{"type":"content_block_stop","index":5}"#),
            ev(r#"{"type":"message_stop"}"#),
        ]
        .concat();
        let t = read(&s, 5).expect("turn");
        let [
            ContentBlock::Thinking {
                thinking,
                signature,
            },
            ContentBlock::RedactedThinking { data },
        ] = &t.message.content[..]
        else {
            panic!("blocks: {:?}", t.message.content);
        };
        assert_eq!((&**thinking, &**signature, &**data), ("hm", "sig", "xx"));
    }

    #[test]
    fn tool_input_cut_by_max_tokens_is_dropped() {
        let cut = [
            ev(r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#),
            ev(r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"let me"}}"#),
            ev(r#"{"type":"content_block_stop","index":0}"#),
            ev(r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"t","name":"write","input":{}}}"#),
            ev(r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"a\",\"con"}}"#),
            ev(r#"{"type":"content_block_stop","index":1}"#),
        ]
        .concat();
        let stop = |reason: &str| {
            format!(
                "{cut}{}{}",
                ev(&format!(
                    r#"{{"type":"message_delta","delta":{{"stop_reason":"{reason}"}}}}"#
                )),
                ev(r#"{"type":"message_stop"}"#)
            )
        };
        let t = read(&stop("max_tokens"), 11).expect("turn");
        assert_eq!(t.stop_reason.as_deref(), Some("max_tokens"));
        let [ContentBlock::Text { text }] = &t.message.content[..] else {
            panic!("blocks: {:?}", t.message.content);
        };
        assert_eq!(&**text, "let me");
        // Broken JSON without a cut is still a protocol error.
        assert_eq!(
            read(&stop("tool_use"), 64).err().expect("err").to_string(),
            "bad response stream: invalid tool input JSON"
        );
    }

    #[test]
    fn unknown_block_and_delta_types_are_skipped() {
        let s = [
            ev(r#"{"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","id":"x","name":"web"}}"#),
            ev(r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}"#),
            ev(r#"{"type":"content_block_stop","index":0}"#),
            ev(r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#),
            ev(r#"{"type":"content_block_delta","index":1,"delta":{"type":"citations_delta","citation":{}}}"#),
            ev(r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"a\nb"}}"#),
            ev(r#"{"type":"content_block_stop","index":1}"#),
            ev(r#"{"type":"message_stop"}"#),
        ]
        .concat();
        let t = read(&s, 9).expect("turn");
        let [ContentBlock::Text { text }] = &t.message.content[..] else {
            panic!("blocks: {:?}", t.message.content);
        };
        assert_eq!(&**text, "a\nb");
    }

    #[test]
    fn strings_borrow_unless_escaped() {
        use std::borrow::Cow;
        let plain: super::Str<'_> = serde_json::from_str(r#""abc""#).expect("plain");
        assert!(matches!(plain.0, Cow::Borrowed("abc")));
        let escaped: super::Str<'_> = serde_json::from_str(r#""a\nb""#).expect("escaped");
        assert!(matches!(escaped.0, Cow::Owned(_)));
    }

    #[test]
    fn bad_indices_and_events_are_errors() {
        let start =
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#;
        let delta_first = ev(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"x"}}"#,
        );
        assert!(read(&delta_first, 64).is_err(), "delta before start");
        let twice = [ev(start), ev(start)].concat();
        assert_eq!(
            read(&twice, 64).err().expect("err").to_string(),
            "bad response stream: block index started twice"
        );
        let wild = ev(
            r#"{"type":"content_block_start","index":99999,"content_block":{"type":"text","text":""}}"#,
        );
        assert!(read(&wild, 64).is_err(), "index past the cap");
        let mismatch = [
            ev(start),
            ev(r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}"#),
        ]
        .concat();
        assert!(read(&mismatch, 64).is_err(), "delta of the wrong kind");
    }

    #[test]
    fn error_after_partial_content_and_events_after_stop() {
        let text = [
            ev(r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#),
            ev(r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"x"}}"#),
        ]
        .concat();
        let err = [
            text.clone(),
            ev(r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#),
        ]
        .concat();
        let e = read(&err, 64).err().expect("err");
        assert_eq!(e.to_string(), "overloaded_error (200): busy");
        assert!(e.is_transient());
        // Anything after `message_stop` is ignored, even garbage.
        let ok = [
            text,
            ev(r#"{"type":"content_block_stop","index":0}"#),
            ev(r#"{"type":"message_stop"}"#),
            "data: {not json\n\n".to_owned(),
        ]
        .concat();
        assert_eq!(read(&ok, 3).expect("turn").message.content.len(), 1);
    }

    #[test]
    fn protocol_violations_are_errors() {
        let cut = STREAM.replace("data: {\"type\":\"message_stop\"}\n\n", "");
        assert_eq!(
            read(&cut, 64).err().expect("err").to_string(),
            "bad response stream: stream ended without message_stop"
        );
        let bad_json = STREAM.replace("{\\\"pa", "{{");
        assert!(read(&bad_json, 64).is_err());
        let api = "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n";
        assert_eq!(
            read(api, 64).err().expect("err").to_string(),
            "overloaded_error (200): Overloaded"
        );
    }
}
