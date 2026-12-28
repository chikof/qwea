//! Errors shown to the user as `error: <message>` with exit code 1.

use std::path::PathBuf;

use qwea_router::{ConfigError, ServeError};

#[derive(Debug, thiserror::Error)]
pub(crate) enum CliError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Serve(#[from] ServeError),
    #[error(transparent)]
    Ledger(#[from] qwea_ledger::LedgerError),
    #[error(transparent)]
    OAuth(#[from] qwea_ledger::OAuthError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("not an Anthropic OAuth token (expected `sk-ant-oat...`)")]
    NotOAuthToken,
    #[error("cannot install signal handler: {0}")]
    Signal(std::io::Error),
    #[error("cannot read the current directory: {0}")]
    Cwd(std::io::Error),
    #[error("cannot read stdin: {0}")]
    Stdin(std::io::Error),
    #[error("stdin is a terminal: pipe the key on stdin (e.g. `qwea account add {0} < keyfile`)")]
    StdinIsTerminal(String),
    #[error("no API key on stdin")]
    EmptyKey,
    #[error("API key must be one line of printable ASCII (no spaces), at most 4096 bytes")]
    BadKey,
    #[error("{kind} `{label}` already exists in {path}")]
    Duplicate {
        kind: &'static str,
        label: String,
        path: PathBuf,
    },
    #[error("no {kind} `{label}` in {path}")]
    NotFound {
        kind: &'static str,
        label: String,
        path: PathBuf,
    },
    #[error(transparent)]
    Agent(#[from] qwea_agent::AgentError),
    #[error("cannot read {0}: {1}")]
    Image(PathBuf, std::io::Error),
    #[error("profile {0}: {1}")]
    Profile(PathBuf, String),
    #[error("{0}: {1}")]
    Settings(PathBuf, String),
    #[error("cannot read the key in {0}: {1}")]
    KeyFile(PathBuf, std::io::Error),
    #[error("cannot read the sessions in {0}: {1}")]
    Sessions(PathBuf, std::io::Error),
    #[error("sandbox: {0}")]
    Sandbox(std::io::Error),
    #[error("empty prompt")]
    EmptyPrompt,
    #[error("no client key: set QWEA_KEY or pass --key")]
    NoClientKey,
    #[error("no admin key: set QWEA_ADMIN_KEY or pass --key")]
    NoAdminKey,
    #[error("bad router URL {0}")]
    BadUrl(String),
    #[error("request to {url} failed: {source}")]
    Request { url: String, source: reqwest::Error },
    #[error("router answered {status}: {message}")]
    Api { status: u16, message: String },
    #[error("unexpected response from router: {0}")]
    BadResponse(reqwest::Error),
    #[error("cannot write to stdout: {0}")]
    Stdout(std::io::Error),
    #[error("cannot lock {path}: {source}")]
    Lock {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("--resume needs a session id without --tui")]
    NoSessionId,
    #[error("--tui needs a terminal")]
    TuiNeedsTerminal,
    #[error("terminal error: {0}")]
    Terminal(std::io::Error),
}
