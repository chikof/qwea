use serde_json::{Value, json};

use crate::TranslateError;
use crate::mapping::{Counts, message_id, stop_reason, tool_input};
use crate::translate_error::upstream;
use crate::util;

/// Translate a non-streaming OpenAI Chat Completions response body into an Anthropic Messages
/// response body.
///
/// Only the first choice is read (requests with `n` above 1 are refused on the way in).
/// `content` becomes a `text` block, a `refusal` a second `text` block, `tool_calls` become
/// `tool_use` blocks (`arguments` parsed). `finish_reason` maps `stop` to `end_turn`, `length`
/// to `max_tokens`, `tool_calls` to `tool_use` and `content_filter` to `refusal`; other values
/// become `end_turn`. Usage: `prompt_tokens` minus `prompt_tokens_details.cached_tokens` is
/// `input_tokens`, the cached part `cache_read_input_tokens`, `completion_tokens`
/// `output_tokens`. OpenAI reports no cache writes, so `cache_creation_input_tokens` is 0.
///
/// Tool-call `arguments` the model did not finish or got wrong are not valid JSON objects.
/// When `finish_reason` is `length` (the model was cut off) the raw text is kept as
/// `input: {"_partial_arguments": "<raw>"}` so the response, its text and its usage survive;
/// any other finish reason is [`TranslateError::Upstream`]. The stream translator applies the
/// same rule. A tool call without an `id` or a `name` is also an upstream fault (the stream
/// translator refuses it too). A `reasoning_content` field on the message is ignored
/// (Anthropic thinking blocks need a signature OpenAI cannot supply).
///
/// # Errors
///
/// [`TranslateError::Upstream`] when the body is not a JSON object, has no choice, or a tool
/// call has no `id` or `name` or its `arguments` are invalid and the response was not cut
/// off by `length`. The router
/// answers 502.
pub fn chat_to_message(resp: &[u8]) -> Result<Vec<u8>, TranslateError> {
    let r = util::response_object(resp)?;
    let choice = r
        .get("choices")
        .and_then(|c| c.get(0))
        .ok_or_else(|| upstream("response has no choices"))?;
    let msg = &choice["message"];
    let finish = choice["finish_reason"].as_str().unwrap_or("stop");

    let mut content = Vec::new();
    for key in ["content", "refusal"] {
        if let Some(t) = msg
            .get(key)
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
        {
            content.push(json!({ "type": "text", "text": t }));
        }
    }
    if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
        for c in calls {
            let (id, name) = (c["id"].as_str(), c["function"]["name"].as_str());
            if id.is_none_or(str::is_empty) || name.is_none_or(str::is_empty) {
                return Err(upstream("tool call without an id or a name"));
            }
            let args = c["function"]["arguments"].as_str().unwrap_or("");
            let input = tool_input(args, finish == "length")
                .ok_or_else(|| upstream("tool call `arguments` is not a JSON object"))?;
            content.push(json!({
                "type": "tool_use",
                "id": id,
                "name": name,
                "input": input,
            }));
        }
    }
    let usage = r.get("usage").map(Counts::from_chat).unwrap_or_default();
    let out = json!({
        "id": message_id(r.get("id").and_then(Value::as_str).unwrap_or("")),
        "type": "message",
        "role": "assistant",
        "model": r.get("model").cloned().unwrap_or(Value::Null),
        "content": content,
        "stop_reason": stop_reason(finish),
        "stop_sequence": Value::Null,
        "usage": usage.to_anthropic(),
    });
    util::finish_response(&out)
}
