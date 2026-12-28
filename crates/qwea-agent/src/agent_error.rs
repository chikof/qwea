use std::error::Error as _;

/// `reqwest` hides the cause (`connection refused`) behind a generic message; join the chain.
pub(crate) fn chain(e: &reqwest::Error) -> String {
    let mut out = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        out.push_str(": ");
        out.push_str(&s.to_string());
        source = s.source();
    }
    out
}

/// Everything that can end an agent turn.
#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    /// Transport failure: connect, TLS, timeout or a broken body.
    #[error("{}", chain(.0))]
    Http(#[from] reqwest::Error),
    /// The API (or the router) answered with an error.
    #[error("{kind} ({status}): {message}")]
    Api {
        /// HTTP status; 200 for an `error` event inside a stream.
        status: u16,
        /// Anthropic error type, e.g. `rate_limit_error`.
        kind: Box<str>,
        /// Human readable message.
        message: Box<str>,
    },
    /// The response stream violated the Messages protocol.
    #[error("bad response stream: {0}")]
    Stream(&'static str),
    /// Local file I/O.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// A request or session record could not be encoded.
    #[error("cannot encode JSON: {0}")]
    Json(#[from] serde_json::Error),
    /// The base URL is not an `http` or `https` URL.
    #[error("bad API URL {0}")]
    BadUrl(Box<str>),
    /// The API key cannot be sent as a header value.
    #[error("API key is not a valid header value")]
    BadKey,
    /// The `claude` process failed, or reported a failed model call.
    #[error("claude: {0}")]
    Claude(Box<str>),
    /// An image that cannot be used.
    #[error("image: {0}")]
    Image(Box<str>),
    /// Files could not be put back.
    #[error("cannot undo: {0}")]
    Undo(Box<str>),
    /// The model kept asking for tools past the step limit.
    #[error("stopped after {0} model calls")]
    MaxSteps(u32),
    /// Session log or mode problem.
    #[error("session: {0}")]
    Session(Box<str>),
}

/// Message of the [`AgentError::Stream`] raised when the connection drops mid-answer.
pub(crate) const STREAM_CUT: &str = "stream ended without message_stop";

impl AgentError {
    /// Whether sending the same request again may succeed: network trouble, rate limits,
    /// overload and server errors. Everything else (4xx, malformed input or output, local
    /// failures) will fail the same way again.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        match self {
            // `claude` does not say which kind it was; keeping the prompt loses nothing.
            Self::Http(_) | Self::Claude(_) => true,
            Self::Api {
                status: 200, kind, ..
            } => {
                matches!(
                    &**kind,
                    "overloaded_error" | "api_error" | "rate_limit_error" | "timeout_error"
                )
            }
            Self::Api { status, .. } => matches!(status, 408 | 429 | 500..),
            Self::Stream(m) => *m == STREAM_CUT,
            Self::Io(_)
            | Self::Json(_)
            | Self::BadUrl(_)
            | Self::BadKey
            | Self::Image(_)
            | Self::Undo(_)
            | Self::MaxSteps(_)
            | Self::Session(_) => false,
        }
    }
}
