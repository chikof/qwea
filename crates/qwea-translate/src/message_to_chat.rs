use serde_json::{Map, Value, json};

use crate::TranslateError;
use crate::mapping::{Counts, chat_id, finish_reason};
use crate::translate_error::upstream;
use crate::util;

/// What stands for a `redacted_thinking` block in `reasoning_content`.
pub(crate) const REDACTED: &str = "[redacted]";

/// Translate a non-streaming Anthropic Messages response body into an OpenAI Chat Completions
/// response body. `created` is the Unix time in seconds to report (Anthropic responses carry no
/// timestamp and this crate reads no clock).
///
/// `text` blocks are concatenated, without a separator, into `content` (`null` when there is
/// none), `tool_use` blocks become `tool_calls` (`arguments` is the input as a JSON string).
/// `thinking` blocks are concatenated into the non-standard `reasoning_content` string that
/// Chat-compatible clients read (the `reasoning_content` convention of DeepSeek and the many
/// OpenAI-compatible servers that copied it; OpenAI itself has no such field). Each
/// `redacted_thinking` block contributes one `[redacted]` marker, consecutive ones collapse to
/// a single marker. The signatures are not carried (Chat has nowhere to put them); a client that
/// echoes `reasoning_content` back in the history has it dropped by [`chat_to_messages`](crate::chat_to_messages).
/// `stop_reason` maps `end_turn` and `stop_sequence` to `stop`, `max_tokens` to
/// `length`, `tool_use` to `tool_calls` and `refusal` to `content_filter`. Usage:
/// `prompt_tokens` is `input_tokens` plus cache reads plus cache writes,
/// `prompt_tokens_details.cached_tokens` the cache reads, `completion_tokens` the output tokens.
///
/// # Errors
///
/// [`TranslateError::Upstream`] when the body is not a JSON object, `content` is not an array,
/// or a block has a type that Chat Completions cannot express (server tool results, citations
/// and so on). The router answers 502.
pub fn message_to_chat(resp: &[u8], created: u64) -> Result<Vec<u8>, TranslateError> {
    let r = util::response_object(resp)?;
    let blocks = r
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| upstream("response `content` must be an array"))?;
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut calls = Vec::new();
    for b in blocks {
        let kind = b.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "text" => text.push_str(b["text"].as_str().unwrap_or("")),
            "tool_use" => calls.push(json!({
                "id": b["id"],
                "type": "function",
                "function": {
                    "name": b["name"],
                    "arguments": serde_json::to_string(b.get("input").unwrap_or(&json!({})))
                        .map_err(|e| upstream(e.to_string()))?,
                },
            })),
            "thinking" => reasoning.push_str(b["thinking"].as_str().unwrap_or("")),
            "redacted_thinking" => {
                if !reasoning.ends_with(REDACTED) {
                    reasoning.push_str(REDACTED);
                }
            }
            other => {
                return Err(upstream(format!(
                    "content block type `{other}` cannot be expressed in Chat Completions"
                )));
            }
        }
    }
    let mut msg = Map::new();
    msg.insert("role".into(), "assistant".into());
    msg.insert(
        "content".into(),
        if text.is_empty() {
            Value::Null
        } else {
            text.into()
        },
    );
    if !reasoning.is_empty() {
        msg.insert("reasoning_content".into(), reasoning.into());
    }
    if !calls.is_empty() {
        msg.insert("tool_calls".into(), Value::Array(calls));
    }
    let mut usage = Counts::default();
    if let Some(u) = r.get("usage") {
        usage.merge_anthropic(u);
    }
    let out = json!({
        "id": chat_id(r.get("id").and_then(Value::as_str).unwrap_or("")),
        "object": "chat.completion",
        "created": created,
        "model": r.get("model").cloned().unwrap_or(Value::Null),
        "choices": [{
            "index": 0,
            "message": msg,
            "finish_reason": finish_reason(
                r.get("stop_reason").and_then(Value::as_str).unwrap_or("end_turn"),
            ),
        }],
        "usage": usage.to_chat(),
    });
    util::finish_response(&out)
}
