use std::borrow::Cow;
use std::collections::HashSet;

use bytes::Bytes;
use serde::ser::{SerializeSeq as _, SerializeStruct as _};
use serde::{Serialize, Serializer};
use serde_json::value::RawValue;
use serde_json::{Value, json};

use crate::agent_error::AgentError;
use crate::content_block::{ContentBlock, Message};
use crate::image_file::{ImageFile, sendable};

/// `max_tokens` of every request.
pub const MAX_TOKENS: u32 = 16_384;

/// A tool offered to the model.
#[derive(Serialize, Debug)]
pub struct ToolDef {
    /// Tool name.
    pub name: Cow<'static, str>,
    /// What the tool does, for the model.
    pub description: Cow<'static, str>,
    /// JSON Schema of the input object.
    pub input_schema: Box<RawValue>,
}

#[derive(Serialize)]
struct CacheControl {
    #[serde(rename = "type")]
    kind: &'static str,
}

const EPHEMERAL: CacheControl = CacheControl { kind: "ephemeral" };

#[derive(Serialize)]
struct Marked<'a> {
    #[serde(flatten)]
    block: &'a ContentBlock,
    cache_control: CacheControl,
}

#[derive(Serialize)]
struct SystemBlock<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    text: &'a str,
    cache_control: CacheControl,
}

/// A tool block written as text, for a request that offers no tools.
#[derive(Serialize)]
struct PlainText {
    #[serde(rename = "type")]
    kind: &'static str,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

/// A tool block as text; `None` for the other kinds.
pub(crate) fn as_text(block: &ContentBlock) -> Option<String> {
    Some(match block {
        ContentBlock::ToolUse { name, input, .. } => format!("[tool call {name}: {}]", input.get()),
        ContentBlock::ToolResult {
            content, is_error, ..
        } => format!(
            "[tool result{}]\n{}",
            if *is_error { " (error)" } else { "" },
            content.text
        ),
        _ => return None,
    })
}

fn plain(block: &ContentBlock, mark: bool) -> Option<PlainText> {
    Some(PlainText {
        kind: "text",
        text: as_text(block)?,
        cache_control: mark.then_some(EPHEMERAL),
    })
}

/// An image for the API, or a note when it cannot be sent or is not in `send`.
fn image(i: &ImageFile, send: &HashSet<&str>) -> Value {
    match send.contains(&*i.path).then(|| i.base64()).flatten() {
        Some(data) => json!({ "type": "image", "source": {
            "type": "base64", "media_type": i.media_type, "data": data,
        }}),
        None => json!({ "type": "text", "text": i.note() }),
    }
}

/// `block` with those of its images that are in `send` read in; `None` when it has none and is
/// sent as it is.
pub(crate) fn with_images(block: &ContentBlock, send: &HashSet<&str>) -> Option<Value> {
    match block {
        ContentBlock::Image { source } => Some(image(source, send)),
        ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
        } if !content.images.is_empty() => {
            let mut blocks = vec![json!({ "type": "text", "text": content.text })];
            blocks.extend(content.images.iter().map(|i| image(i, send)));
            Some(json!({
                "type": "tool_result",
                "tool_use_id": tool_use_id,
                "content": blocks,
                "is_error": is_error,
            }))
        }
        _ => None,
    }
}

/// The blocks of one message; with `mark_last` the final block carries `cache_control`, which
/// caches the whole prefix up to it. With `no_tools` tool calls and results are written as text.
struct BlocksSer<'a> {
    blocks: &'a [ContentBlock],
    mark_last: bool,
    no_tools: bool,
    images: &'a HashSet<&'a str>,
}

impl Serialize for BlocksSer<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut seq = s.serialize_seq(Some(self.blocks.len()))?;
        for (i, block) in self.blocks.iter().enumerate() {
            let mark = self.mark_last && i + 1 == self.blocks.len();
            if let Some(text) = self.no_tools.then(|| plain(block, mark)).flatten() {
                seq.serialize_element(&text)?;
            } else if let Some(mut v) = with_images(block, self.images) {
                if mark {
                    v["cache_control"] = json!(EPHEMERAL);
                }
                seq.serialize_element(&v)?;
            } else if mark {
                seq.serialize_element(&Marked {
                    block,
                    cache_control: EPHEMERAL,
                })?;
            } else {
                seq.serialize_element(block)?;
            }
        }
        seq.end()
    }
}

struct MessagesSer<'a> {
    messages: &'a [Message],
    no_tools: bool,
    /// Paths of the images to send; the others become notes.
    images: HashSet<&'a str>,
}

impl Serialize for MessagesSer<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        struct One<'a> {
            message: &'a Message,
            mark_last: bool,
            no_tools: bool,
            images: &'a HashSet<&'a str>,
        }
        impl Serialize for One<'_> {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                let mut st = s.serialize_struct("Message", 2)?;
                st.serialize_field("role", &self.message.role)?;
                st.serialize_field(
                    "content",
                    &BlocksSer {
                        blocks: &self.message.content,
                        mark_last: self.mark_last,
                        no_tools: self.no_tools,
                        images: self.images,
                    },
                )?;
                st.end()
            }
        }
        let mut seq = s.serialize_seq(Some(self.messages.len()))?;
        for (i, message) in self.messages.iter().enumerate() {
            seq.serialize_element(&One {
                message,
                mark_last: i + 1 == self.messages.len(),
                no_tools: self.no_tools,
                images: &self.images,
            })?;
        }
        seq.end()
    }
}

#[derive(Serialize)]
struct Body<'a> {
    model: &'a str,
    max_tokens: u32,
    stream: bool,
    system: [SystemBlock<'a>; 1],
    messages: MessagesSer<'a>,
    #[serde(skip_serializing_if = "<[ToolDef]>::is_empty")]
    tools: &'a [ToolDef],
}

/// Streaming Messages request body. The system prompt and the last content block are marked for
/// prompt caching. Without `tools` the API rejects tool blocks in the history (a chat turn after
/// a code session), so those are sent as text: the model still sees what happened and cannot
/// call anything. Without `vision` images are sent as a note.
pub(crate) fn body(
    model: &str,
    system: &str,
    messages: &[Message],
    tools: &[ToolDef],
    vision: bool,
) -> Result<Bytes, AgentError> {
    let body = Body {
        model,
        max_tokens: MAX_TOKENS,
        stream: true,
        system: [SystemBlock {
            kind: "text",
            text: system,
            cache_control: EPHEMERAL,
        }],
        messages: MessagesSer {
            messages,
            no_tools: tools.is_empty(),
            images: if vision {
                sendable(messages)
            } else {
                HashSet::new()
            },
        },
        tools,
    };
    Ok(Bytes::from(serde_json::to_vec(&body)?))
}

#[cfg(test)]
mod test {
    use serde_json::Value;
    use serde_json::value::RawValue;

    use super::{ToolDef, body};
    use crate::content_block::{ContentBlock, Message, Role};

    fn text(t: &str) -> ContentBlock {
        ContentBlock::Text { text: t.into() }
    }

    fn msg(role: Role, content: Vec<ContentBlock>) -> Message {
        Message { role, content }
    }

    fn parse(messages: &[Message], tools: &[ToolDef]) -> Value {
        serde_json::from_slice(&body("m", "sys", messages, tools, true).expect("body"))
            .expect("json")
    }

    #[test]
    fn marks_system_and_only_the_last_block_of_the_last_message() {
        let msgs = [
            msg(Role::User, vec![text("a")]),
            msg(Role::Assistant, vec![text("b")]),
            msg(Role::User, vec![text("c"), text("d")]),
        ];
        let out = body("m", "sys", &msgs, &[], true).expect("body");
        assert_eq!(
            std::str::from_utf8(&out).expect("utf8"),
            r#"{"model":"m","max_tokens":16384,"stream":true,"system":[{"type":"text","text":"sys","cache_control":{"type":"ephemeral"}}],"messages":[{"role":"user","content":[{"type":"text","text":"a"}]},{"role":"assistant","content":[{"type":"text","text":"b"}]},{"role":"user","content":[{"type":"text","text":"c"},{"type":"text","text":"d","cache_control":{"type":"ephemeral"}}]}]}"#
        );
    }

    #[test]
    fn tool_blocks_can_carry_the_marker() {
        let call = ContentBlock::ToolUse {
            id: "i".into(),
            name: "read".into(),
            input: RawValue::from_string(r#"{"path":"x"}"#.into()).expect("json"),
        };
        let result = ContentBlock::ToolResult {
            tool_use_id: "i".into(),
            content: "c".into(),
            is_error: false,
        };
        let tools = [ToolDef {
            name: "read".into(),
            description: "d".into(),
            input_schema: RawValue::from_string("{}".into()).expect("json"),
        }];
        let v = parse(&[msg(Role::Assistant, vec![call])], &tools);
        let last = &v["messages"][0]["content"][0];
        assert_eq!(last["input"]["path"], "x");
        assert_eq!(last["cache_control"]["type"], "ephemeral");
        let v = parse(&[msg(Role::User, vec![result.clone(), result])], &tools);
        let blocks = &v["messages"][0]["content"];
        assert!(blocks[0].get("cache_control").is_none());
        assert_eq!(blocks[1]["cache_control"]["type"], "ephemeral");
        assert!(blocks[1].get("is_error").is_none());
    }

    #[test]
    fn tool_blocks_become_text_when_no_tools_are_offered() {
        let call = ContentBlock::ToolUse {
            id: "i".into(),
            name: "bash".into(),
            input: RawValue::from_string(r#"{"command":"ls"}"#.into()).expect("json"),
        };
        let result = ContentBlock::ToolResult {
            tool_use_id: "i".into(),
            content: "a.txt".into(),
            is_error: true,
        };
        let msgs = [
            msg(Role::User, vec![text("go")]),
            msg(Role::Assistant, vec![call]),
            msg(Role::User, vec![result]),
        ];
        let v = parse(&msgs, &[]);
        let blocks: Vec<&Value> = v["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .flat_map(|m| m["content"].as_array().expect("content"))
            .collect();
        assert!(blocks.iter().all(|b| b["type"] == "text"), "{blocks:?}");
        assert_eq!(blocks[1]["text"], r#"[tool call bash: {"command":"ls"}]"#);
        assert_eq!(blocks[2]["text"], "[tool result (error)]\na.txt");
        assert_eq!(blocks[2]["cache_control"]["type"], "ephemeral");
        assert!(blocks[1].get("cache_control").is_none());
    }

    #[test]
    fn tools_are_listed_only_when_given() {
        let msgs = [msg(Role::User, vec![text("a")])];
        assert!(parse(&msgs, &[]).get("tools").is_none());
        let tools = [ToolDef {
            name: "read".into(),
            description: "d".into(),
            input_schema: RawValue::from_string(r#"{"type":"object"}"#.into()).expect("json"),
        }];
        assert_eq!(
            parse(&msgs, &tools)["tools"][0]["input_schema"]["type"],
            "object"
        );
    }
}
