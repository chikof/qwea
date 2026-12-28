use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::image_file::ImageFile;

/// One block of a message, in the Anthropic Messages wire shape.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(try_from = "Wire", tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    /// Plain text.
    Text {
        /// The text.
        text: Box<str>,
    },
    /// Model reasoning; `signature` must be echoed back unchanged.
    Thinking {
        /// Reasoning text.
        thinking: Box<str>,
        /// Opaque signature.
        signature: Box<str>,
    },
    /// Reasoning the API redacted.
    RedactedThinking {
        /// Opaque payload.
        data: Box<str>,
    },
    /// The model asks to run a tool.
    ToolUse {
        /// Call id, echoed by the matching `ToolResult`.
        id: Box<str>,
        /// Tool name.
        name: Box<str>,
        /// Tool input, kept as the JSON text the model produced.
        input: Box<RawValue>,
    },
    /// The answer to a `ToolUse`.
    ToolResult {
        /// Id of the `ToolUse` this answers.
        tool_use_id: Box<str>,
        /// Output text and images.
        content: ToolContent,
        /// The tool failed.
        #[serde(default, skip_serializing_if = "is_false")]
        is_error: bool,
    },
    /// An image the user attached.
    Image {
        /// The file.
        source: ImageFile,
    },
}

/// What a tool returned: a plain string, or with images a list of blocks.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(from = "ToolContentWire", into = "ToolContentWire")]
pub struct ToolContent {
    /// Output text.
    pub text: Box<str>,
    /// Images, shown after the text.
    pub images: Box<[ImageFile]>,
}

impl<T: Into<Box<str>>> From<T> for ToolContent {
    fn from(text: T) -> Self {
        Self {
            text: text.into(),
            images: Box::default(),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum ToolContentWire {
    Text(Box<str>),
    Blocks(Vec<ToolBlock>),
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ToolBlock {
    Text { text: Box<str> },
    Image { source: ImageFile },
}

impl From<ToolContentWire> for ToolContent {
    fn from(w: ToolContentWire) -> Self {
        let blocks = match w {
            ToolContentWire::Text(text) => return text.into(),
            ToolContentWire::Blocks(b) => b,
        };
        let mut text = String::new();
        let mut images = Vec::new();
        for b in blocks {
            match b {
                ToolBlock::Text { text: t } => text.push_str(&t),
                ToolBlock::Image { source } => images.push(source),
            }
        }
        Self {
            text: text.into(),
            images: images.into(),
        }
    }
}

impl From<ToolContent> for ToolContentWire {
    fn from(c: ToolContent) -> Self {
        if c.images.is_empty() {
            return Self::Text(c.text);
        }
        let images = c.images.into_iter();
        let images = images.map(|source| ToolBlock::Image { source });
        Self::Blocks(
            [ToolBlock::Text { text: c.text }]
                .into_iter()
                .chain(images)
                .collect(),
        )
    }
}

// Rust >= 1.98 niche-packs this to 56 bytes: the largest variants hold 3 fat pointers.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<ContentBlock>() <= 56);

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if signature"
)]
fn is_false(b: &bool) -> bool {
    !*b
}

/// Flat view of any block. `RawValue` cannot be read through serde's buffered internally
/// tagged enums, so the derive on [`ContentBlock`] converts from this instead.
#[derive(Deserialize)]
struct Wire {
    #[serde(rename = "type")]
    kind: String,
    text: Option<Box<str>>,
    thinking: Option<Box<str>>,
    signature: Option<Box<str>>,
    data: Option<Box<str>>,
    id: Option<Box<str>>,
    name: Option<Box<str>>,
    input: Option<Box<RawValue>>,
    tool_use_id: Option<Box<str>>,
    content: Option<ToolContent>,
    #[serde(default)]
    is_error: bool,
    source: Option<ImageFile>,
}

impl TryFrom<Wire> for ContentBlock {
    type Error = String;

    fn try_from(w: Wire) -> Result<Self, String> {
        let missing = |field| format!("`{}` block without `{field}`", w.kind);
        Ok(match w.kind.as_str() {
            "text" => Self::Text {
                text: w.text.ok_or_else(|| missing("text"))?,
            },
            "thinking" => Self::Thinking {
                thinking: w.thinking.ok_or_else(|| missing("thinking"))?,
                signature: w.signature.ok_or_else(|| missing("signature"))?,
            },
            "redacted_thinking" => Self::RedactedThinking {
                data: w.data.ok_or_else(|| missing("data"))?,
            },
            "tool_use" => Self::ToolUse {
                id: w.id.ok_or_else(|| missing("id"))?,
                name: w.name.ok_or_else(|| missing("name"))?,
                input: w.input.ok_or_else(|| missing("input"))?,
            },
            "tool_result" => Self::ToolResult {
                tool_use_id: w.tool_use_id.ok_or_else(|| missing("tool_use_id"))?,
                content: w.content.ok_or_else(|| missing("content"))?,
                is_error: w.is_error,
            },
            "image" => Self::Image {
                source: w.source.ok_or_else(|| missing("source"))?,
            },
            other => return Err(format!("unknown block type `{other}`")),
        })
    }
}

/// Who wrote a message.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// The human, and tool results.
    User,
    /// The model.
    Assistant,
}

/// One conversation message.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Message {
    /// Author.
    pub role: Role,
    /// Blocks in order.
    pub content: Vec<ContentBlock>,
}

impl Message {
    /// Its text blocks, concatenated.
    pub(crate) fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(&**text),
                _ => None,
            })
            .collect()
    }
}

/// Drop the reasoning in `history`. It is signed for the model that wrote it, and the API refuses
/// a conversation that carries it to another one.
pub(crate) fn forget_reasoning(history: &mut [Message]) {
    for m in history {
        let before = m.content.len();
        m.content.retain(|b| {
            !matches!(
                b,
                ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. }
            )
        });
        if m.content.is_empty() && before > 0 {
            // The roles must keep alternating.
            m.content.push(ContentBlock::Text {
                text: "[no answer]".into(),
            });
        }
    }
}

#[cfg(test)]
mod test {
    use super::{ContentBlock, Message};

    #[test]
    fn every_block_round_trips() {
        let json = r#"{"role":"assistant","content":[{"type":"text","text":"a"},{"type":"thinking","thinking":"t","signature":"s"},{"type":"redacted_thinking","data":"d"},{"type":"tool_use","id":"i","name":"read","input":{"path":"x"}},{"type":"tool_result","tool_use_id":"i","content":"c","is_error":true}]}"#;
        let m: Message = serde_json::from_str(json).expect("parse");
        assert_eq!(serde_json::to_string(&m).expect("encode"), json);
        let json = r#"{"role":"user","content":[{"type":"image","source":{"type":"file","path":"/a.png","media_type":"image/png"}},{"type":"tool_result","tool_use_id":"i","content":[{"type":"text","text":"c"},{"type":"image","source":{"type":"file","path":"/b.png","media_type":"image/png"}}]}]}"#;
        let m: Message = serde_json::from_str(json).expect("parse");
        assert_eq!(serde_json::to_string(&m).expect("encode"), json);
        let err = serde_json::from_str::<ContentBlock>(r#"{"type":"video"}"#).expect_err("unknown");
        assert!(err.to_string().contains("unknown block type"));
    }
}
