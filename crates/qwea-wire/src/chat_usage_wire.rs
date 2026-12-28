use serde::Deserialize;

use crate::{MessageUsage, TokenCounts};

/// `usage.prompt_tokens_details` of a Chat Completions response.
#[derive(Deserialize, Default, Clone, Copy, Debug)]
struct PromptDetails {
    /// Prompt tokens served from the cache (billed at the cached-input rate).
    #[serde(default)]
    cached_tokens: Option<u64>,
    /// Prompt tokens written to the cache (GPT-5.6 and later bill these above the input rate).
    #[serde(default)]
    cache_write_tokens: Option<u64>,
}

/// OpenAI Chat Completions `usage` object. Fields are optional because compatible gateways
/// leave some out; `null` reads as absent.
#[derive(Deserialize, Default, Clone, Copy, Debug)]
pub(crate) struct ChatUsageWire {
    #[serde(default)]
    prompt_tokens: Option<u64>,
    #[serde(default)]
    completion_tokens: Option<u64>,
    #[serde(default)]
    prompt_tokens_details: Option<PromptDetails>,
}

impl ChatUsageWire {
    /// Billing-class counts. `prompt_tokens` includes the cached and written tokens, so both are
    /// subtracted to get the uncached `input`. `completion_tokens` already includes reasoning
    /// tokens. Cache writes land in `cache_write_5m` (Chat Completions has no 12 hour lifetime).
    pub(crate) fn into_counts(self) -> TokenCounts {
        let d = self.prompt_tokens_details.unwrap_or_default();
        let cached = d.cached_tokens.unwrap_or(0);
        let written = d.cache_write_tokens.unwrap_or(0);
        TokenCounts {
            input: self
                .prompt_tokens
                .unwrap_or(0)
                .saturating_sub(cached)
                .saturating_sub(written),
            cache_write_5m: written,
            cache_write_1h: 0,
            cache_read: cached,
            output: self.completion_tokens.unwrap_or(0),
        }
    }
}

#[derive(Deserialize)]
struct CompletionWire {
    model: Option<String>,
    usage: Option<ChatUsageWire>,
}

/// Read model and usage from a non-streaming Chat Completions response body. `None` when the
/// body is not a completion object with a `usage` field.
#[must_use]
pub fn parse_chat_usage(body: &[u8]) -> Option<MessageUsage> {
    let c: CompletionWire = serde_json::from_slice(body).ok()?;
    Some(MessageUsage {
        model: c.model,
        counts: c.usage?.into_counts(),
    })
}

#[cfg(test)]
mod test {
    use super::parse_chat_usage;
    use crate::TokenCounts;

    #[test]
    fn cached_tokens_are_split_out_of_the_prompt() {
        let m = parse_chat_usage(
            br#"{"model":"gpt-4o-2024-08-06","usage":{"prompt_tokens":1200,"completion_tokens":300,
                "total_tokens":1500,"prompt_tokens_details":{"cached_tokens":1000,"audio_tokens":0},
                "completion_tokens_details":{"reasoning_tokens":128}}}"#,
        )
        .expect("usage");
        assert_eq!(m.model.as_deref(), Some("gpt-4o-2024-08-06"));
        assert_eq!(
            m.counts,
            TokenCounts {
                input: 200,
                cache_write_5m: 0,
                cache_write_1h: 0,
                cache_read: 1000,
                output: 300
            }
        );
    }

    #[test]
    fn cache_writes_are_not_counted_as_plain_input() {
        let m = parse_chat_usage(
            br#"{"usage":{"prompt_tokens":12000,"completion_tokens":1,
                "prompt_tokens_details":{"cached_tokens":4000,"cache_write_tokens":7000}}}"#,
        )
        .expect("usage");
        assert_eq!(
            (m.counts.input, m.counts.cache_write_5m, m.counts.cache_read),
            (1000, 7000, 4000)
        );
    }

    #[test]
    fn missing_details_and_odd_bodies() {
        let m = parse_chat_usage(
            br#"{"usage":{"prompt_tokens":5,"completion_tokens":7,"prompt_tokens_details":null}}"#,
        )
        .expect("usage");
        assert_eq!((m.counts.input, m.counts.output), (5, 7));
        // More cached than prompt (gateway quirk) never underflows.
        let m = parse_chat_usage(
            br#"{"usage":{"prompt_tokens":1,"prompt_tokens_details":{"cached_tokens":9}}}"#,
        )
        .expect("usage");
        assert_eq!((m.counts.input, m.counts.cache_read), (0, 9));
        assert!(parse_chat_usage(br#"{"error":{"message":"x"}}"#).is_none());
        assert!(parse_chat_usage(br#"{"usage":null}"#).is_none());
        assert!(parse_chat_usage(b"nope").is_none());
    }
}
