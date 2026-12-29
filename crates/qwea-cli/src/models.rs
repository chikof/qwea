//! `agent.toml`: the user's defaults for `qwea agent`, and the models they call by name.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use qwea_agent::{Agent, Client, Mode, Provider, Styles, is_loopback};
use qwea_router::RouterConfig;
use secrecy::ExposeSecret as _;
use serde::{Deserialize, Deserializer, de};

use crate::admin_client::{default_base, key_on_argv};
use crate::cli::AgentArgs;
use crate::cli_error::CliError;

const DEFAULT: &str = "claude-sonnet-5-5";

/// The file, next to `router.toml`. It is never read from a project: it says where
/// conversations are sent.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Settings {
    /// The model to begin with: a name in `models`, else a model name.
    model: Option<String>,
    #[serde(deserialize_with = "parsed")]
    pub(crate) mode: Option<Mode>,
    #[serde(deserialize_with = "parsed")]
    pub(crate) style: Option<Styles>,
    pub(crate) tui: bool,
    /// Say so when qwea waits and the user is not there.
    pub(crate) notify: Option<bool>,
    models: BTreeMap<String, Entry>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Entry {
    /// Name of the model where it runs, when that is another one.
    model: Option<String>,
    claude_code: bool,
    account: Option<String>,
    url: Option<String>,
    key_file: Option<PathBuf>,
    context: Option<u64>,
}

fn parsed<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: FromStr<Err: fmt::Display>,
{
    let text = String::deserialize(d)?;
    text.parse().map(Some).map_err(de::Error::custom)
}

fn is_local(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|u| is_loopback(&u))
}

fn direct_client(url: &str, key: Option<&str>) -> Result<Client, CliError> {
    if let Some(key) = key {
        return Ok(Client::new(url, key)?);
    }
    if is_local(url) {
        // A server on this machine often wants no key, but the header needs a value.
        return Ok(Client::new(url, "local")?);
    }
    // An arbitrary compatible server (including a remote router) must not get ambient credentials.
    if url
        .trim_end_matches('/')
        .eq_ignore_ascii_case("https://api.anthropic.com")
        && let Some(token) = qwea_oauth::env_oauth_token()
    {
        return Ok(Client::oauth(url, token.expose_secret())?);
    }
    Err(CliError::NoClientKey)
}

impl Settings {
    /// Read the file at `path`; without one everything is at its default.
    pub(crate) fn load(path: &Path) -> Result<Self, CliError> {
        let failed = |e: String| CliError::Settings(path.to_owned(), e);
        let text = match std::fs::read_to_string(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            text => text.map_err(|e| failed(e.to_string()))?,
        };
        let mut settings: Self = toml::from_str(&text).map_err(|e| failed(e.to_string()))?;
        for (name, e) in &mut settings.models {
            e.check()
                .map_err(|e| failed(format!("models.{name}: {e}")))?;
            if let Some(file) = &mut e.key_file {
                *file = match file.strip_prefix("~").ok().zip(std::env::home_dir()) {
                    Some((rest, home)) => home.join(rest),
                    // Not from the project qwea runs in.
                    None => path.with_file_name(&*file),
                };
            }
        }
        Ok(settings)
    }

    fn target(&self, name: &str) -> Option<Target> {
        let e = self.models.get(name)?;
        Some(Target {
            model: e.model.clone().unwrap_or_else(|| name.to_owned()),
            source: match &e.url {
                _ if e.account.is_some() => Source::Account(e.account.clone().unwrap_or_default()),
                _ if e.claude_code => Source::ClaudeCode,
                Some(url) => Source::Url {
                    url: url.clone(),
                    key_file: e.key_file.clone(),
                },
                None => Source::Router,
            },
            context: e.context,
        })
    }
}

impl Entry {
    fn check(&self) -> Result<(), &'static str> {
        if self.account.is_some()
            && (self.url.is_some() || self.key_file.is_some() || self.claude_code)
        {
            return Err("account conflicts with url, key_file or claude_code");
        }
        match &self.url {
            Some(_) if self.claude_code => Err("claude_code and url exclude each other"),
            Some(url) if self.key_file.is_none() && !is_local(url) => {
                // Not the key of another service.
                Err("a url that is not on this machine needs key_file")
            }
            None if self.key_file.is_some() => Err("key_file needs url"),
            _ if self.context.is_some_and(|c| c < 4096) => Err("context must be at least 4096"),
            _ => Ok(()),
        }
    }
}

/// A model and where it runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) model: String,
    source: Source,
    context: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Source {
    Account(String),
    ClaudeCode,
    /// The one in `router.toml`.
    Router,
    Url {
        url: String,
        /// `None`: `QWEA_KEY` or `--key`.
        key_file: Option<PathBuf>,
    },
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.source {
            Source::Account(label) => write!(f, "{} through account {label}", self.model),
            Source::ClaudeCode => write!(f, "{} through Claude Code", self.model),
            Source::Router => write!(f, "{} through the router", self.model),
            Source::Url { url, .. } => write!(f, "{} at {url}", self.model),
        }
    }
}

/// What answers for a [`Target`].
pub(crate) struct Connection {
    pub(crate) provider: Provider,
    /// Tokens it can hold.
    pub(crate) window: u64,
    pub(crate) warnings: Vec<String>,
}

/// The models of one run of the agent.
pub(crate) struct Models {
    settings: Settings,
    /// In use now.
    pub(crate) current: Target,
    router: PathBuf,
    /// Where the router is, when `--url` says it.
    url: Option<String>,
    claude: PathBuf,
    key: Option<String>,
}

/// Context window of `model` in tokens, going by its name.
fn window_of(model: &str) -> u64 {
    if model.contains("[1m]") || model.contains("-1m") {
        1_000_000
    } else {
        200_000
    }
}

fn read_key(path: &Path) -> Result<String, CliError> {
    match std::fs::read_to_string(path) {
        Ok(key) => Ok(key.trim().to_owned()),
        Err(e) => Err(CliError::KeyFile(path.to_owned(), e)),
    }
}

impl Models {
    /// `args` win over `settings`. `router`: the router's config file, `claude`: the Claude Code
    /// binary.
    pub(crate) fn new(
        settings: Settings,
        args: &AgentArgs,
        router: PathBuf,
        claude: PathBuf,
    ) -> Result<Self, CliError> {
        let name = args.model.as_deref().or(settings.model.as_deref());
        let name = name.unwrap_or(DEFAULT);
        let mut current = settings.target(name).unwrap_or_else(|| Target {
            model: name.to_owned(),
            source: Source::Router,
            context: None,
        });
        if (args.account.is_some() && settings.models.contains_key(name))
            || (matches!(current.source, Source::Account(_))
                && (args.url.is_some() || args.claude_code))
            || ((args.account.is_some() || matches!(current.source, Source::Account(_)))
                && key_on_argv())
        {
            return Err(CliError::Settings(
                router,
                "account conflicts with named model overrides, --key, --url or --claude-code"
                    .into(),
            ));
        }
        if let Some(label) = &args.account {
            current.source = Source::Account(label.clone());
        } else if args.claude_code {
            current.source = Source::ClaudeCode;
        } else if let Some(url) = &args.url {
            current.source = Source::Url {
                url: url.clone(),
                key_file: None,
            };
        }
        current.context = args.context.or(current.context);
        Ok(Self {
            settings,
            current,
            router,
            url: args.url.clone(),
            claude,
            key: args.key.clone(),
        })
    }

    /// Whether the full-screen UI sends notifications.
    pub(crate) fn notify(&self) -> bool {
        self.settings.notify.unwrap_or(true)
    }

    /// The command that switches to each named model, and what that is.
    pub(crate) fn commands(&self) -> Vec<(String, String)> {
        let names = self.settings.models.keys();
        names
            .filter_map(|n| Some((format!("/model {n}"), self.settings.target(n)?.to_string())))
            .collect()
    }

    /// What `/model` answers.
    pub(crate) fn list(&self) -> String {
        let mut text = format!("model: {}", self.current);
        for (command, what) in self.commands() {
            text += &format!("\n{command}: {what}");
        }
        text
    }

    /// Let `agent` go on with the model called `name`. Another name than those in the settings is
    /// a model where the current one runs. `Ok`: its context window and what to tell the user.
    pub(crate) async fn switch(
        &mut self,
        agent: &mut Agent,
        name: &str,
    ) -> Result<(u64, Vec<String>), CliError> {
        let target = self.settings.target(name).unwrap_or_else(|| Target {
            model: name.to_owned(),
            context: None,
            ..self.current.clone()
        });
        let c = self.connect(&target).await?;
        agent.set_model(c.provider, target.model.as_str().into(), c.window);
        let mut lines = c.warnings;
        lines.push(format!("model: {target}, {} tokens of context", c.window));
        self.current = target;
        Ok((c.window, lines))
    }

    /// What answers for `target`. Nothing is sent to it apart from a question about its window.
    pub(crate) async fn connect(&self, target: &Target) -> Result<Connection, CliError> {
        let model = target.model.as_str();
        let mut warnings = Vec::new();
        let chatgpt = model.starts_with("chatgpt/");
        let invalid = || {
            CliError::Settings(self.router.clone(),"expected matching stored OAuth account and model; chatgpt/<model> requires an account or the router".into())
        };
        if chatgpt
            && (model.trim_end() == "chatgpt/"
                || self.url.is_some()
                || matches!(target.source, Source::Url { .. } | Source::ClaudeCode))
        {
            return Err(invalid());
        }
        let (base, mut client) = match &target.source {
            Source::Account(label) => {
                if self.url.is_some() || key_on_argv() {
                    return Err(invalid());
                }
                let cfg = RouterConfig::load_for_edit(&self.router)?;
                let account = cfg
                    .accounts
                    .iter()
                    .find(|a| a.label == *label && a.oauth && a.api_key.is_none())
                    .ok_or_else(invalid)?;
                let store =
                    qwea_ledger::OAuthStore::open(RouterConfig::data_dir().join("ledger.db"))?;
                let client = match account.provider {
                    qwea_wire::Provider::Anthropic if model.starts_with("claude-") => {
                        Client::stored_claude(qwea_oauth::OAuthCredential::new(
                            qwea_oauth::Anthropic::default(),
                            label.as_str(),
                            store,
                        )?)?
                    }
                    qwea_wire::Provider::ChatGpt if chatgpt => Client::chatgpt(
                        qwea_oauth::OAuthCredential::new(
                            qwea_oauth::chatgpt::ChatGpt::default(),
                            label.as_str(),
                            store,
                        )?,
                        model,
                    )?,
                    _ => return Err(invalid()),
                };
                return Ok(Connection {
                    provider: client.into(),
                    window: target.context.unwrap_or_else(|| window_of(model)),
                    warnings,
                });
            }
            Source::ClaudeCode => {
                return Ok(Connection {
                    provider: Provider::claude_code(self.claude.clone()),
                    window: target.context.unwrap_or_else(|| window_of(model)),
                    warnings,
                });
            }
            Source::Url {
                url,
                key_file: Some(file),
            } => (url.clone(), Client::new(url, &read_key(file)?)?),
            Source::Url {
                url,
                key_file: None,
            } => (url.clone(), direct_client(url, self.key.as_deref())?),
            Source::Router => {
                // Before the file is read: without a key it does not matter.
                let key = self.key.as_deref().ok_or(CliError::NoClientKey)?;
                let base = if let Some(url) = &self.url {
                    url.clone()
                } else {
                    default_base(&RouterConfig::load_for_edit(&self.router)?.server.listen)
                };
                let client = Client::new(&base, key)?;
                (base, client)
            }
        };
        if key_on_argv() {
            warnings.push(
                "warning: --key is visible in `ps` and shell history; set QWEA_KEY instead".into(),
            );
        }
        let plain = reqwest::Url::parse(&base).is_ok_and(|u| u.scheme() == "http");
        if plain && !is_local(&base) {
            warnings.push(
                "warning: sending the client key over plain http to a non-loopback host".into(),
            );
        }
        // The API says neither the window nor that Claude sees images, so asking only costs time.
        let claude = model.starts_with("claude");
        let probed = if claude || chatgpt {
            None
        } else {
            client.probe(model).await
        };
        let window = target.context.or(probed).unwrap_or_else(|| {
            let window = window_of(model);
            // Too large a guess means that the conversation outgrows the model before it is
            // compacted.
            if !claude {
                warnings.push(format!(
                    "warning: the server did not say how much context {model} has; assuming {window} tokens (--context sets it)"
                ));
            }
            window
        });
        Ok(Connection {
            provider: client.into(),
            window,
            warnings,
        })
    }
}

#[cfg(test)]
mod test {
    use clap::Parser as _;

    use super::*;
    use crate::cli::{Cli, Command};

    const FILE: &str = r#"
        model = "qwen"
        mode = "chat"
        tui = true

        [models.qwen]
        model = "qwen4"
        url = "http://127.0.0.1:11434"
        context = 65536

        [models.claude-opus-5-6]
        claude_code = true
    "#;

    fn load(text: &str) -> Result<Settings, String> {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("qwea-models-{}-{n}.toml", std::process::id());
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, text).expect("write");
        let settings = Settings::load(&path).map_err(|e| e.to_string());
        std::fs::remove_file(&path).expect("cleanup");
        settings
    }

    fn models(args: &[&str]) -> Models {
        let line = ["qwea", "agent", "--key", "k"].iter().chain(args);
        let Command::Agent(args) = Cli::try_parse_from(line).expect("args").command else {
            panic!("not the agent");
        };
        let settings = load(FILE).expect("settings");
        Models::new(settings, &args, PathBuf::new(), "claude".into()).expect("models")
    }

    #[test]
    fn flags_win_over_the_file() {
        let shown = |args: &[&str]| models(args).current.to_string();
        assert_eq!(shown(&[]), "qwen4 at http://127.0.0.1:11434");
        assert_eq!(models(&[]).current.context, Some(65536));
        assert_eq!(models(&["--context", "8192"]).current.context, Some(8192));
        assert_eq!(
            shown(&["--model", "claude-opus-5-6"]),
            "claude-opus-5-6 through Claude Code"
        );
        assert_eq!(shown(&["--model", "other"]), "other through the router");
        assert_eq!(
            shown(&["--model", "qwen", "--url", "http://localhost:1"]),
            "qwen4 at http://localhost:1"
        );
    }

    #[test]
    fn mistakes_in_the_file_are_named() {
        let error = |text: &str| load(text).expect_err("mistake");
        assert!(error("modle = 'x'").contains("unknown field `modle`"));
        assert!(error("mode = 'fast'").contains("expected chat, code or orchestrate"));
        let both = error("[models.a]\nclaude_code = true\nurl = 'http://localhost'");
        assert!(both.contains("models.a: claude_code and url"), "{both}");
        let key = error("[models.a]\nurl = 'https://api.example.com'");
        assert!(key.contains("needs key_file"), "{key}");
        let file = load("[models.a]\nurl = 'https://a.example'\nkey_file = 'keys/a'").expect("ok");
        let key = file.models["a"].key_file.as_deref();
        assert_eq!(key, Some(&*std::env::temp_dir().join("keys/a")));
        let missing = Path::new("/nonexistent/agent.toml");
        assert!(!Settings::load(missing).expect("defaults").tui);
    }
}
