use std::fmt;

/// What served a request; stored as the `usage.backend` text column.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Backend {
    /// A pooled Anthropic API-key account. Its cost is real spend (`cost_usd`).
    Api,
    /// A pooled OpenAI API-key account. Its cost is real spend (`cost_usd`).
    OpenAi,
    /// Native ChatGPT subscription, never metered API-key spend.
    ChatGpt,
    /// The local `claude` binary on the operator's subscription. Its cost is list-price value
    /// (`value_usd`), never spend.
    ClaudeCli,
}

impl Backend {
    /// Column text: `api`, `openai` or `claude-cli`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Api => "api",
            Self::OpenAi => "openai",
            Self::ChatGpt => "chatgpt",
            Self::ClaudeCli => "claude-cli",
        }
    }
}

impl fmt::Display for Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
