use serde::Deserialize;

use crate::TokenCounts;

/// `usage.cache_creation` breakdown by cache lifetime.
#[derive(Deserialize, Default, Clone, Copy, Debug)]
pub(crate) struct CacheCreationWire {
    /// Tokens written to the 5 minute cache.
    #[serde(default)]
    pub(crate) ephemeral_5m_input_tokens: Option<u64>,
    /// Tokens written to the 1 hour cache.
    #[serde(default)]
    pub(crate) ephemeral_1h_input_tokens: Option<u64>,
}

/// Anthropic `usage` object, also printed by `claude --output-format json`. Every field is
/// optional so a streaming `message_delta` can be merged over `message_start` field by field.
#[derive(Deserialize, Default, Clone, Copy, Debug)]
pub struct UsageWire {
    /// Uncached input tokens.
    #[serde(default)]
    pub(crate) input_tokens: Option<u64>,
    /// Output tokens.
    #[serde(default)]
    pub(crate) output_tokens: Option<u64>,
    /// All cache-write tokens (no lifetime split).
    #[serde(default)]
    pub(crate) cache_creation_input_tokens: Option<u64>,
    /// Cache-read tokens.
    #[serde(default)]
    pub(crate) cache_read_input_tokens: Option<u64>,
    /// Cache-write tokens split by lifetime, when the API reports it.
    #[serde(default)]
    pub(crate) cache_creation: Option<CacheCreationWire>,
}

impl UsageWire {
    /// Overwrite each field of `self` that is present in `other`.
    pub(crate) fn merge(&mut self, other: &UsageWire) {
        fn pick(dst: &mut Option<u64>, src: Option<u64>) {
            if src.is_some() {
                *dst = src;
            }
        }
        pick(&mut self.input_tokens, other.input_tokens);
        pick(&mut self.output_tokens, other.output_tokens);
        pick(
            &mut self.cache_creation_input_tokens,
            other.cache_creation_input_tokens,
        );
        pick(
            &mut self.cache_read_input_tokens,
            other.cache_read_input_tokens,
        );
        if let Some(cc) = other.cache_creation {
            let mine = self
                .cache_creation
                .get_or_insert_with(CacheCreationWire::default);
            pick(
                &mut mine.ephemeral_5m_input_tokens,
                cc.ephemeral_5m_input_tokens,
            );
            pick(
                &mut mine.ephemeral_1h_input_tokens,
                cc.ephemeral_1h_input_tokens,
            );
        }
    }

    /// Billing-class counts. With a `cache_creation` breakdown that has a field, 5m/1h come from
    /// it; without, all cache writes are billed as 5m.
    #[must_use]
    pub fn into_counts(self) -> TokenCounts {
        let (w5, w1) = match self.cache_creation {
            Some(cc)
                if cc.ephemeral_5m_input_tokens.is_some()
                    || cc.ephemeral_1h_input_tokens.is_some() =>
            {
                (
                    cc.ephemeral_5m_input_tokens.unwrap_or(0),
                    cc.ephemeral_1h_input_tokens.unwrap_or(0),
                )
            }
            _ => (self.cache_creation_input_tokens.unwrap_or(0), 0),
        };
        TokenCounts {
            input: self.input_tokens.unwrap_or(0),
            cache_write_5m: w5,
            cache_write_1h: w1,
            cache_read: self.cache_read_input_tokens.unwrap_or(0),
            output: self.output_tokens.unwrap_or(0),
        }
    }
}

/// Model and usage of a non-streaming `/v1/messages` response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageUsage {
    /// Model the API reports having served.
    pub model: Option<String>,
    /// Token counts.
    pub counts: TokenCounts,
}

#[derive(Deserialize)]
struct MessageWire {
    model: Option<String>,
    usage: Option<UsageWire>,
}

/// Read model and usage from a non-streaming response body. `None` when the body is not a
/// message object with a `usage` field.
#[must_use]
pub fn parse_message_usage(body: &[u8]) -> Option<MessageUsage> {
    let m: MessageWire = serde_json::from_slice(body).ok()?;
    Some(MessageUsage {
        model: m.model,
        counts: m.usage?.into_counts(),
    })
}

#[cfg(test)]
mod test {
    use super::{UsageWire, parse_message_usage};
    use crate::TokenCounts;

    fn counts(json: &str) -> TokenCounts {
        serde_json::from_str::<UsageWire>(json)
            .expect("valid json")
            .into_counts()
    }

    #[test]
    fn without_breakdown_all_writes_are_5m() {
        let c = counts(
            r#"{"input_tokens":10,"output_tokens":5,"cache_creation_input_tokens":7,"cache_read_input_tokens":3}"#,
        );
        assert_eq!(
            c,
            TokenCounts {
                input: 10,
                cache_write_5m: 7,
                cache_write_1h: 0,
                cache_read: 3,
                output: 5
            }
        );
    }

    #[test]
    fn empty_breakdown_falls_back_to_aggregate() {
        let c = counts(r#"{"cache_creation_input_tokens":7,"cache_creation":{}}"#);
        assert_eq!((c.cache_write_5m, c.cache_write_1h), (7, 0));
    }

    #[test]
    fn breakdown_overrides_aggregate() {
        let c = counts(
            r#"{"input_tokens":1,"output_tokens":2,"cache_creation_input_tokens":9,
                "cache_creation":{"ephemeral_5m_input_tokens":4,"ephemeral_1h_input_tokens":5}}"#,
        );
        assert_eq!((c.cache_write_5m, c.cache_write_1h), (4, 5));
    }

    #[test]
    fn message_response_with_and_without_usage() {
        let m = parse_message_usage(
            br#"{"model":"claude-x","usage":{"input_tokens":2,"output_tokens":3}}"#,
        )
        .expect("usage");
        assert_eq!(m.model.as_deref(), Some("claude-x"));
        assert_eq!((m.counts.input, m.counts.output), (2, 3));
        assert!(parse_message_usage(br#"{"type":"error"}"#).is_none());
        assert!(parse_message_usage(b"not json").is_none());
    }
}
