use std::io::Write as _;
use std::net::SocketAddr;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use qwea_oauth::anthropic::{DEFAULT_CLAUDE_CODE_VERSION, is_oauth_token};
use qwea_wire::Provider;
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize, Serializer};

/// Config problems.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// Reading or writing the config file failed.
    #[error("{path}: {source}")]
    Io {
        /// File involved.
        path: PathBuf,
        /// Underlying error.
        source: std::io::Error,
    },
    /// The file is not valid TOML for this schema.
    #[error("{path}: {source}")]
    Parse {
        /// File involved.
        path: PathBuf,
        /// Underlying error.
        source: toml::de::Error,
    },
    /// Serializing the config failed.
    #[error("cannot serialize config: {0}")]
    Serialize(#[from] toml::ser::Error),
    /// A semantic rule is violated.
    #[error("invalid config: {0}")]
    Invalid(String),
}

/// `[server]` table.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[serde(default)]
pub struct ServerConfig {
    /// Listen address.
    pub listen: String,
    /// Longest total time a request waits for a cooling account before getting a 429.
    pub queue_wait_secs: u64,
    /// Upstream sends per request, including the first.
    pub max_attempts: u8,
    /// Longest wait for upstream response headers, and for each body read after them. A
    /// non-streaming request sends no header until the whole message is generated, so keep it
    /// above the slowest expected generation. A timeout returns 504 and is never retried on
    /// another account, since the upstream may still be generating (and billing) the message.
    /// For `/claude-cli` it is instead a deadline on the whole `claude` run.
    pub upstream_timeout_secs: u64,
    /// After a shutdown signal, how long in-flight requests and streams may finish before they
    /// are cut (recorded as status 499) so the ledger can be flushed and closed.
    pub shutdown_grace_secs: u64,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:7878".to_owned(),
            queue_wait_secs: 20,
            max_attempts: 3,
            upstream_timeout_secs: 600,
            shutdown_grace_secs: 30,
        }
    }
}

/// `[upstream]` table.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[serde(default)]
pub struct UpstreamConfig {
    /// Anthropic API base URL.
    pub anthropic_base_url: String,
    /// OpenAI API base URL.
    pub openai_base_url: String,
    /// Claude Code version put in OAuth `User-Agent` and billing header.
    #[serde(skip_serializing_if = "is_default_claude_code_version")]
    pub claude_code_version: String,
}

fn is_default_claude_code_version(version: &str) -> bool {
    version == DEFAULT_CLAUDE_CODE_VERSION
}

impl Default for UpstreamConfig {
    fn default() -> Self {
        Self {
            anthropic_base_url: "https://api.anthropic.com".to_owned(),
            openai_base_url: "https://api.openai.com".to_owned(),
            claude_code_version: DEFAULT_CLAUDE_CODE_VERSION.to_owned(),
        }
    }
}

fn expose_opt<S: Serializer>(key: &Option<SecretString>, s: S) -> Result<S::Ok, S::Error> {
    match key {
        Some(key) => s.serialize_str(key.expose_secret()),
        None => s.serialize_none(),
    }
}

// serde needs `&bool`.
#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_false(b: &bool) -> bool {
    !*b
}

// serde needs `&Provider`.
#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_default_provider(p: &Provider) -> bool {
    *p == Provider::default()
}

/// One pooled account (`[[account]]`): an API key, a static `sk-ant-oat...` OAuth token, or an
/// OAuth credential stored by `qwea account login`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AccountConfig {
    /// Unique label, shown in status and the ledger.
    pub label: String,
    /// Which upstream the key belongs to; omitted means `anthropic`.
    #[serde(default, skip_serializing_if = "is_default_provider")]
    pub provider: Provider,
    /// The API key or static OAuth token. Never printed by `Debug`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "expose_opt"
    )]
    pub api_key: Option<SecretString>,
    /// Use the OAuth credential stored in the ledger for this label.
    #[serde(default, skip_serializing_if = "is_false")]
    pub oauth: bool,
}

/// One client allowed to use the router (`[[client_key]]`). Only the hash is stored.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClientKeyConfig {
    /// Unique label, shown in the ledger.
    pub label: String,
    /// Lowercase hex SHA-256 of the full plaintext key.
    pub sha256: String,
    /// May call `/admin/*`.
    #[serde(default)]
    pub admin: bool,
}

/// The whole `router.toml`.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RouterConfig {
    /// `[server]`.
    #[serde(default)]
    pub server: ServerConfig,
    /// `[upstream]`.
    #[serde(default)]
    pub upstream: UpstreamConfig,
    /// `[[account]]`.
    #[serde(default, rename = "account")]
    pub accounts: Vec<AccountConfig>,
    /// `[[client_key]]`.
    #[serde(default, rename = "client_key")]
    pub client_keys: Vec<ClientKeyConfig>,
    /// `[claude_cli]`; absent means the `/claude-cli` routes are disabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_cli: Option<ClaudeCliConfig>,
    /// Directory of the loaded file, where optional `prices.toml` / `footprint.toml` overrides
    /// live. Not part of the file format.
    #[serde(skip)]
    pub base_dir: Option<PathBuf>,
}

/// `[claude_cli]` table: serve `/claude-cli/v1/messages` through the local, unmodified `claude`
/// binary, which uses its own subscription login.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[serde(default)]
pub struct ClaudeCliConfig {
    /// Program name looked up on `PATH`, or an absolute path.
    pub binary: PathBuf,
    /// Most `claude` processes running at once; more requests queue up to `queue_wait_secs`.
    pub max_concurrency: usize,
}

impl Default for ClaudeCliConfig {
    fn default() -> Self {
        Self {
            binary: PathBuf::from("claude"),
            max_concurrency: 1,
        }
    }
}

fn unique<'a>(what: &str, labels: impl Iterator<Item = &'a str>) -> Result<(), ConfigError> {
    let mut seen = std::collections::HashSet::new();
    for l in labels {
        if l.is_empty() {
            return Err(ConfigError::Invalid(format!("empty {what} label")));
        }
        if !seen.insert(l) {
            return Err(ConfigError::Invalid(format!(
                "duplicate {what} label `{l}`"
            )));
        }
    }
    Ok(())
}

impl RouterConfig {
    /// `$QWEA_CONFIG`, else `<config dir>/qwea/router.toml`.
    #[must_use]
    pub fn default_path() -> PathBuf {
        std::env::var_os("QWEA_CONFIG").map_or_else(
            || {
                dirs::config_dir()
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join("qwea")
                    .join("router.toml")
            },
            PathBuf::from,
        )
    }

    /// `<data dir>/qwea`, home of `ledger.db`.
    #[must_use]
    pub fn data_dir() -> PathBuf {
        dirs::data_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("qwea")
    }

    /// Read, parse and [`validate`](Self::validate) the file. Zero accounts is valid here; `serve`
    /// refuses to start without one unless `[claude_cli]` is configured.
    ///
    /// # Errors
    /// [`ConfigError`] on I/O, parse or validation failure.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let cfg = Self::read(path)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Like [`load`](Self::load) for editing commands: a missing file yields the default config
    /// and the "at least one client key" rule is not enforced.
    ///
    /// # Errors
    /// [`ConfigError`] on I/O or parse failure.
    pub fn load_for_edit(path: &Path) -> Result<Self, ConfigError> {
        match Self::read(path) {
            Err(ConfigError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                Ok(Self::default())
            }
            other => other,
        }
    }

    fn read(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.to_owned(),
            source,
        })?;
        let mut cfg: Self = toml::from_str(&text).map_err(|source| ConfigError::Parse {
            path: path.to_owned(),
            source,
        })?;
        cfg.base_dir = path.parent().map(Path::to_owned);
        Ok(cfg)
    }

    /// Check unique labels, at least one client key, parsable `listen`, `max_attempts >= 1`,
    /// `upstream_timeout_secs >= 1`, well-formed key hashes and, with `[claude_cli]`, a loopback
    /// `listen` and `max_concurrency >= 1`.
    ///
    /// # Errors
    /// [`ConfigError::Invalid`] naming the first violated rule.
    pub fn validate(&self) -> Result<(), ConfigError> {
        unique("account", self.accounts.iter().map(|a| a.label.as_str()))?;
        for a in &self.accounts {
            if a.provider == Provider::ChatGpt && !a.oauth {
                return Err(ConfigError::Invalid("chatgpt requires stored OAuth".into()));
            }
            match (a.oauth, &a.api_key) {
                (true, Some(_)) => {
                    return Err(ConfigError::Invalid(format!(
                        "account `{}`: oauth and api_key exclude each other",
                        a.label
                    )));
                }
                (false, None) => {
                    return Err(ConfigError::Invalid(format!(
                        "account `{}`: needs api_key or oauth = true",
                        a.label
                    )));
                }
                (true, None) if a.provider == Provider::OpenAi => {
                    return Err(ConfigError::Invalid(format!(
                        "account `{}`: oauth is only supported for anthropic or chatgpt accounts",
                        a.label
                    )));
                }
                (false, Some(key))
                    if a.provider != Provider::Anthropic && is_oauth_token(key.expose_secret()) =>
                {
                    return Err(ConfigError::Invalid(format!(
                        "account `{}`: Anthropic OAuth tokens need provider \"anthropic\"",
                        a.label
                    )));
                }
                _ => {}
            }
        }
        let version = &self.upstream.claude_code_version;
        if version.is_empty() || !version.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(ConfigError::Invalid(
                "upstream.claude_code_version must be one line of printable ASCII".to_owned(),
            ));
        }
        unique(
            "client_key",
            self.client_keys.iter().map(|k| k.label.as_str()),
        )?;
        if self.client_keys.is_empty() {
            return Err(ConfigError::Invalid(
                "at least one [[client_key]] is required (qwea key create <label>)".to_owned(),
            ));
        }
        for k in &self.client_keys {
            let ok = k.sha256.len() == 64
                && k.sha256
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
            if !ok {
                return Err(ConfigError::Invalid(format!(
                    "client_key `{}`: sha256 must be 64 lowercase hex characters",
                    k.label
                )));
            }
        }
        if self.server.listen.parse::<SocketAddr>().is_err() {
            return Err(ConfigError::Invalid(format!(
                "server.listen `{}` is not host:port",
                self.server.listen
            )));
        }
        if self.server.max_attempts == 0 {
            return Err(ConfigError::Invalid(
                "server.max_attempts must be >= 1".to_owned(),
            ));
        }
        if self.server.upstream_timeout_secs == 0 {
            return Err(ConfigError::Invalid(
                "server.upstream_timeout_secs must be >= 1".to_owned(),
            ));
        }
        if let Some(c) = &self.claude_cli {
            if c.max_concurrency == 0 {
                return Err(ConfigError::Invalid(
                    "claude_cli.max_concurrency must be >= 1".to_owned(),
                ));
            }
            // The subscription is the operator's own: it must not be reachable from the network.
            let loopback = self
                .server
                .listen
                .parse::<SocketAddr>()
                .is_ok_and(|a| a.ip().is_loopback());
            if !loopback {
                return Err(ConfigError::Invalid(format!(
                    "[claude_cli] requires a loopback server.listen, got `{}`",
                    self.server.listen
                )));
            }
        }
        Ok(())
    }

    /// Atomically write the file: a per-process temp file created `0600` with `create_new`,
    /// fsynced, renamed over the target, then the directory fsynced, so a world-readable window
    /// never exists and the rename survives a crash. The temp file is removed on failure.
    ///
    /// # Errors
    /// [`ConfigError`] on serialization or I/O failure.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        let io = |source| ConfigError::Io {
            path: path.to_owned(),
            source,
        };
        let text = toml::to_string_pretty(self)?;
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).map_err(io)?;
        }
        // Unique per process so concurrent CLI saves do not clobber each other's temp file.
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(format!(".tmp.{}", std::process::id()));
        let tmp = PathBuf::from(tmp);
        // A stale temp file from a crashed run with a reused pid would defeat create_new.
        match std::fs::remove_file(&tmp) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(io(e)),
            _ => {}
        }
        let written = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .and_then(|mut f| {
                f.write_all(text.as_bytes())?;
                f.sync_all()
            })
            .and_then(|()| std::fs::rename(&tmp, path));
        if let Err(e) = written {
            // The temp file holds secrets; never leave it behind.
            let _ = std::fs::remove_file(&tmp);
            return Err(io(e));
        }
        let dir = path
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        std::fs::File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(io)
    }
}

#[cfg(test)]
mod test {
    use std::os::unix::fs::PermissionsExt as _;

    use qwea_wire::Provider;

    use super::{ConfigError, RouterConfig};

    const HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn parse(extra: &str) -> RouterConfig {
        toml::from_str(&format!(
            "[[client_key]]\nlabel=\"k\"\nsha256=\"{HASH}\"\n{extra}"
        ))
        .expect("parses")
    }

    fn invalid(cfg: &RouterConfig) -> String {
        match cfg.validate() {
            Err(ConfigError::Invalid(m)) => m,
            other => panic!("expected Invalid, got {other:?}"),
        }
    }

    #[test]
    fn defaults_validate_and_zero_accounts_ok() {
        let c = parse("");
        c.validate().expect("valid");
        assert_eq!(
            (c.server.listen.as_str(), c.server.max_attempts),
            ("127.0.0.1:7878", 3)
        );
        assert!(c.accounts.is_empty() && !c.client_keys[0].admin);
    }

    #[test]
    fn account_provider_defaults_to_anthropic_and_base_urls_have_defaults() {
        let c = parse(
            "[[account]]\nlabel=\"a\"\napi_key=\"x\"\n\
             [[account]]\nlabel=\"o\"\nprovider=\"openai\"\napi_key=\"y\"\n",
        );
        assert_eq!(c.accounts[0].provider, Provider::Anthropic);
        assert_eq!(c.accounts[1].provider, Provider::OpenAi);
        assert_eq!(c.upstream.openai_base_url, "https://api.openai.com");
        assert_eq!(c.upstream.anthropic_base_url, "https://api.anthropic.com");
        let err = toml::from_str::<RouterConfig>(
            "[[account]]\nlabel=\"a\"\nprovider=\"gemini\"\napi_key=\"x\"\n",
        )
        .expect_err("unknown provider");
        assert!(err.to_string().contains("gemini"), "{err}");
        // Saving keeps default-provider accounts free of a `provider` line.
        let text = toml::to_string_pretty(&c).expect("serialize");
        assert_eq!(text.matches("provider").count(), 1, "{text}");
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let err = toml::from_str::<RouterConfig>("[server]\nqueue_wait_sec = 5\n")
            .expect_err("typo must not silently default");
        assert!(err.to_string().contains("queue_wait_sec"), "{err}");
        assert!(toml::from_str::<RouterConfig>("bogus = 1\n").is_err());
        assert!(
            toml::from_str::<RouterConfig>(
                "[[account]]\nlabel=\"a\"\napi_key=\"x\"\nprovdier=\"openai\"\n"
            )
            .is_err()
        );
    }

    #[test]
    fn rejects_bad_configs() {
        assert!(invalid(&RouterConfig::default()).contains("client_key"));
        let mut c = parse("");
        c.server.max_attempts = 0;
        assert!(invalid(&c).contains("max_attempts"));
        let mut c = parse("");
        c.server.upstream_timeout_secs = 0;
        assert!(invalid(&c).contains("upstream_timeout_secs"));
        let mut c = parse("");
        c.server.listen = "nope".into();
        assert!(invalid(&c).contains("listen"));
        let mut c = parse("");
        c.client_keys[0].sha256 = "ABC".into();
        assert!(invalid(&c).contains("sha256"));
        let mut c = parse(
            "[[account]]\nlabel=\"a\"\napi_key=\"x\"\n[[account]]\nlabel=\"a\"\napi_key=\"y\"\n",
        );
        assert!(invalid(&c).contains("duplicate account"));
        c.accounts.pop();
        c.validate().expect("valid after dedupe");
        let mut c = parse("[claude_cli]\n");
        c.validate().expect("loopback default listen is fine");
        assert_eq!(c.claude_cli.as_ref().map(|c| c.max_concurrency), Some(1));
        c.server.listen = "0.0.0.0:7878".into();
        assert!(invalid(&c).contains("loopback"));
        let mut c = parse("[claude_cli]\nmax_concurrency = 0\n");
        assert!(invalid(&c).contains("max_concurrency"));
        c.claude_cli = None;
        c.server.listen = "0.0.0.0:7878".into();
        c.validate()
            .expect("non-loopback is fine without claude_cli");
    }

    #[test]
    fn save_is_0600_roundtrips_and_secret_is_not_debug_printed() {
        let dir = std::env::temp_dir().join(format!("qwea-cfg-{}", std::process::id()));
        let path = dir.join("router.toml");
        let c = parse("[[account]]\nlabel=\"a\"\napi_key=\"sk-ant-secret\"\n");
        assert!(!format!("{c:?}").contains("sk-ant-secret"));
        c.save(&path).expect("save");
        c.save(&path).expect("save over existing");
        assert_eq!(
            std::fs::read_dir(&dir).expect("dir").count(),
            1,
            "no temp file left behind"
        );
        let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let back = RouterConfig::load(&path).expect("load");
        assert_eq!(
            back.accounts[0]
                .api_key
                .as_ref()
                .map(secrecy::ExposeSecret::expose_secret),
            Some("sk-ant-secret")
        );
        assert_eq!(
            back.base_dir.as_deref(),
            Some(dir.as_path()),
            "overrides live next to the file"
        );
        assert!(
            RouterConfig::load_for_edit(&dir.join("absent.toml"))
                .expect("default")
                .accounts
                .is_empty()
        );
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
