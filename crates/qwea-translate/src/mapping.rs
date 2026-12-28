//! Field mappings both directions share: usage counts, stop reasons, ids.

use serde_json::{Value, json};

/// Token counts in Anthropic terms. OpenAI `prompt_tokens` includes cached tokens; Anthropic
/// `input_tokens` does not.
#[derive(Clone, Copy, Default)]
pub(crate) struct Counts {
    pub(crate) input: u64,
    pub(crate) cache_read: u64,
    pub(crate) cache_write: u64,
    pub(crate) output: u64,
}

fn num(v: &Value, key: &str) -> Option<u64> {
    v.get(key).and_then(Value::as_u64)
}

impl Counts {
    /// From an OpenAI `usage` object.
    pub(crate) fn from_chat(u: &Value) -> Self {
        let cached = u["prompt_tokens_details"]["cached_tokens"]
            .as_u64()
            .unwrap_or(0);
        Self {
            input: num(u, "prompt_tokens").unwrap_or(0).saturating_sub(cached),
            cache_read: cached,
            cache_write: 0,
            output: num(u, "completion_tokens").unwrap_or(0),
        }
    }

    /// Overwrite each count present in an Anthropic `usage` object (stream events carry partial
    /// objects, later ones win).
    pub(crate) fn merge_anthropic(&mut self, u: &Value) {
        let write = num(u, "cache_creation_input_tokens").or_else(|| {
            let cc = u.get("cache_creation")?;
            let parts = [
                num(cc, "ephemeral_5m_input_tokens"),
                num(cc, "ephemeral_1h_input_tokens"),
            ];
            parts
                .iter()
                .any(Option::is_some)
                .then(|| parts.iter().flatten().sum())
        });
        for (dst, src) in [
            (&mut self.input, num(u, "input_tokens")),
            (&mut self.cache_read, num(u, "cache_read_input_tokens")),
            (&mut self.cache_write, write),
            (&mut self.output, num(u, "output_tokens")),
        ] {
            if let Some(n) = src {
                *dst = n;
            }
        }
    }

    /// As an Anthropic `usage` object.
    pub(crate) fn to_anthropic(self) -> Value {
        json!({
            "input_tokens": self.input,
            "output_tokens": self.output,
            "cache_creation_input_tokens": self.cache_write,
            "cache_read_input_tokens": self.cache_read,
        })
    }

    /// As an OpenAI `usage` object: `prompt_tokens` counts uncached, cache-read and cache-write
    /// input; `cached_tokens` is the cache-read part.
    pub(crate) fn to_chat(self) -> Value {
        let prompt = self
            .input
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write);
        json!({
            "prompt_tokens": prompt,
            "completion_tokens": self.output,
            "total_tokens": prompt.saturating_add(self.output),
            "prompt_tokens_details": { "cached_tokens": self.cache_read },
        })
    }
}

/// OpenAI `finish_reason` to Anthropic `stop_reason`. `content_filter` becomes `refusal`;
/// unknown values become `end_turn`.
pub(crate) fn stop_reason(finish_reason: &str) -> &'static str {
    match finish_reason {
        "length" => "max_tokens",
        "tool_calls" | "function_call" => "tool_use",
        "content_filter" => "refusal",
        _ => "end_turn",
    }
}

/// Anthropic `stop_reason` to OpenAI `finish_reason`. `refusal` becomes `content_filter`,
/// `max_tokens` and `model_context_window_exceeded` become `length`; everything else
/// (`end_turn`, `stop_sequence`, `pause_turn`, unknown) becomes `stop`.
pub(crate) fn finish_reason(stop_reason: &str) -> &'static str {
    match stop_reason {
        "max_tokens" | "model_context_window_exceeded" => "length",
        "tool_use" => "tool_calls",
        "refusal" => "content_filter",
        _ => "stop",
    }
}

/// `chatcmpl-x` to `msg_x`.
pub(crate) fn message_id(chat_id: &str) -> String {
    format!(
        "msg_{}",
        chat_id.strip_prefix("chatcmpl-").unwrap_or(chat_id)
    )
}

/// `msg_x` to `chatcmpl-x`.
pub(crate) fn chat_id(message_id: &str) -> String {
    format!(
        "chatcmpl-{}",
        message_id.strip_prefix("msg_").unwrap_or(message_id)
    )
}

/// Tool-call `arguments` as an Anthropic `input` object. Empty arguments are `{}`. Arguments
/// that are not a JSON object are kept as `{"_partial_arguments": "<raw>"}` when the model was
/// cut off (`truncated`, `finish_reason: length`), because the text is all the model produced;
/// otherwise `None` and the caller reports an upstream fault.
pub(crate) fn tool_input(args: &str, truncated: bool) -> Option<Value> {
    if args.trim().is_empty() {
        return Some(json!({}));
    }
    match serde_json::from_str::<Value>(args) {
        Ok(v) if v.is_object() => Some(v),
        _ if truncated => Some(json!({ "_partial_arguments": args })),
        _ => None,
    }
}
