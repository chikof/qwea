use crate::config::ConfigError;

/// Why the router could not start or stop cleanly.
#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    /// Config could not be loaded or is invalid.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// Ledger could not be opened, or its writer failed.
    #[error("ledger: {0}")]
    Ledger(#[from] qwea_ledger::LedgerError),
    /// Binding the listener or spawning the writer thread failed.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// The HTTP client for the upstream could not be built.
    #[error("upstream client: {0}")]
    Client(#[from] reqwest::Error),
    /// A configured upstream base URL is not a URL.
    #[error("{key}: {reason}")]
    BaseUrl {
        /// Config key, e.g. `upstream.openai_base_url`.
        key: &'static str,
        /// Parser message.
        reason: String,
    },
    /// An account key cannot be sent as an HTTP header value.
    #[error("account `{0}`: api_key is not a valid header value")]
    BadAccountKey(String),
    /// A stored OAuth account could not be loaded or started.
    #[error("account `{label}`: {source}")]
    AccountOAuth {
        /// Account label.
        label: String,
        /// Underlying OAuth error.
        #[source]
        source: Box<qwea_ledger::OAuthError>,
    },
    /// `serve` needs at least one account, or `[claude_cli]`.
    #[error("no accounts configured (qwea account add <label> < keyfile)")]
    NoAccounts,
}
