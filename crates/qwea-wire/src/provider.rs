use std::fmt;
use std::str::FromStr;

use http::header::{self, InvalidHeaderValue};
use http::{HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};

/// Upstream API an account belongs to. An enum, not a trait: three known providers, so enum
/// dispatch stays simpler; revisit when another one has a different shape.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    /// Anthropic Messages API (`x-api-key`).
    #[default]
    Anthropic,
    /// OpenAI API (`Authorization: Bearer`).
    OpenAi,
    /// Native ChatGPT subscription.
    ChatGpt,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Provider>() == 1);

/// `FromStr` input that names no provider.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("unknown provider `{0}` (expected `anthropic`, `chatgpt` or `openai`)")]
pub struct ParseProviderError(String);

impl Provider {
    /// Provider that serves `model`: `chatgpt/` selects subscriptions, ids starting with `claude-` go to Anthropic, every other id
    /// to OpenAI.
    #[must_use]
    pub fn for_model(model: &str) -> Self {
        if model.starts_with("chatgpt/") {
            Self::ChatGpt
        } else if model.starts_with("claude-") {
            Self::Anthropic
        } else {
            Self::OpenAi
        }
    }

    /// Config and display name: `anthropic`, `chatgpt` or `openai`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::ChatGpt => "chatgpt",
        }
    }

    /// Request header that carries the account key.
    #[must_use]
    pub fn auth_header(self) -> HeaderName {
        match self {
            Self::Anthropic => HeaderName::from_static("x-api-key"),
            Self::OpenAi | Self::ChatGpt => header::AUTHORIZATION,
        }
    }

    /// Value of [`auth_header`](Self::auth_header) for the raw account `key`.
    ///
    /// # Errors
    /// [`InvalidHeaderValue`] when the key contains bytes a header cannot carry.
    pub fn auth_value(self, key: &str) -> Result<HeaderValue, InvalidHeaderValue> {
        match self {
            Self::Anthropic => HeaderValue::from_str(key),
            Self::OpenAi | Self::ChatGpt => HeaderValue::from_str(&format!("Bearer {key}")),
        }
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Provider {
    type Err = ParseProviderError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "anthropic" => Ok(Self::Anthropic),
            "openai" => Ok(Self::OpenAi),
            "chatgpt" => Ok(Self::ChatGpt),
            other => Err(ParseProviderError(other.to_owned())),
        }
    }
}

#[cfg(test)]
mod test {
    use http::header;

    use super::Provider;

    #[test]
    fn model_prefix_picks_the_provider() {
        assert_eq!(
            Provider::for_model("claude-sonnet-5-20260101"),
            Provider::Anthropic
        );
        assert_eq!(Provider::for_model("chatgpt/gpt-5"), Provider::ChatGpt);
        for m in ["ChatGPT/gpt-5", "gpt-4o", "o3", "claude", "Claude-x", ""] {
            assert_eq!(Provider::for_model(m), Provider::OpenAi, "{m}");
        }
    }

    #[test]
    fn names_roundtrip_and_default_is_anthropic() {
        assert_eq!(Provider::default(), Provider::Anthropic);
        for p in [Provider::Anthropic, Provider::OpenAi, Provider::ChatGpt] {
            assert_eq!(p.to_string().parse(), Ok(p));
        }
        assert!("gemini".parse::<Provider>().is_err());
    }

    #[test]
    fn auth_header_and_value_per_provider() {
        assert_eq!(Provider::Anthropic.auth_header(), "x-api-key");
        assert_eq!(Provider::OpenAi.auth_header(), header::AUTHORIZATION);
        assert_eq!(Provider::Anthropic.auth_value("k").expect("valid"), "k");
        assert_eq!(Provider::OpenAi.auth_value("k").expect("valid"), "Bearer k");
        assert!(Provider::OpenAi.auth_value("k\n").is_err());
    }
}
