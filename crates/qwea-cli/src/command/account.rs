//! `qwea account add|login|import|list|remove`.

use std::io::{IsTerminal as _, Read as _, Write as _};
use std::path::Path;

use qwea_ledger::{OAuthStore, OAuthTokens};
use qwea_oauth::anthropic::is_oauth_token;
use qwea_oauth::{
    OAuthError, OAuthLogin, OAuthProvider, RedirectMode, parse_callback, parse_redirect,
};
use qwea_router::{AccountConfig, RouterConfig};
use qwea_wire::Provider;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::edit_config;
use crate::cli_error::CliError;

/// Most stdin bytes accepted; real API keys are about 110 bytes.
const MAX_KEY_INPUT: u64 = 4096;

/// The key comes from stdin only: an argv key would land in shell history and `ps`.
fn read_key(label: &str) -> Result<SecretString, CliError> {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        return Err(CliError::StdinIsTerminal(label.to_owned()));
    }
    let mut input = String::new();
    stdin
        .lock()
        .take(MAX_KEY_INPUT + 1)
        .read_to_string(&mut input)
        .map_err(CliError::Stdin)?;
    let mut lines = input.lines();
    let key = lines.next().unwrap_or_default().trim();
    if key.is_empty() {
        return Err(CliError::EmptyKey);
    }
    // Printable ASCII on one line only: rejects spaces, control characters, a BOM, a second
    // line and oversized input.
    let one_line = lines.all(|l| l.trim().is_empty());
    let fits = input.len() as u64 <= MAX_KEY_INPUT;
    if !key.bytes().all(|b| b.is_ascii_graphic()) || !one_line || !fits {
        return Err(CliError::BadKey);
    }
    Ok(SecretString::from(key.to_owned()))
}

/// `****` plus the last 4 characters; keys under 12 characters are masked fully.
fn mask(key: &str) -> String {
    if key.len() < 12 || !key.is_ascii() {
        return "****".to_owned();
    }
    format!("****{}", &key[key.len() - 4..])
}

pub(crate) fn add(config: &Path, label: &str, provider: Provider) -> Result<(), CliError> {
    add_key(config, label, provider, read_key(label)?)?;
    eprintln!("added account `{label}` (restart the router to pick it up)");
    Ok(())
}

fn add_key(
    config: &Path,
    label: &str,
    provider: Provider,
    api_key: SecretString,
) -> Result<(), CliError> {
    edit_config(config, |cfg| {
        if cfg.accounts.iter().any(|a| a.label == label) {
            return Err(CliError::Duplicate {
                kind: "account",
                label: label.to_owned(),
                path: config.to_owned(),
            });
        }
        cfg.accounts.push(AccountConfig {
            label: label.to_owned(),
            provider,
            api_key: Some(api_key),
            oauth: false,
        });
        Ok(())
    })
}

/// Add a static OAuth token read from stdin (validated to start with `sk-ant-oat`).
pub(crate) fn import(config: &Path, label: &str) -> Result<(), CliError> {
    let token = read_key(label)?;
    if !is_oauth_token(token.expose_secret()) {
        return Err(CliError::NotOAuthToken);
    }
    add_key(config, label, Provider::Anthropic, token)?;
    eprintln!("imported OAuth token for account `{label}` (restart the router to pick it up)");
    Ok(())
}

/// Read a manual OAuth callback (`code#state` or the full redirect URL) from stdin.
fn read_callback() -> Result<String, CliError> {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        eprint!("paste callback (`code#state` or redirect URL): ");
        let _ = std::io::stderr().flush();
    }
    let mut input = String::new();
    if stdin.is_terminal() {
        stdin.read_line(&mut input).map_err(CliError::Stdin)?;
    } else {
        stdin
            .lock()
            .take(MAX_KEY_INPUT + 1)
            .read_to_string(&mut input)
            .map_err(CliError::Stdin)?;
    }
    if input.len() as u64 > MAX_KEY_INPUT {
        return Err(CliError::BadKey);
    }
    if input.trim().is_empty() {
        return Err(OAuthError::MissingCode.into());
    }
    Ok(input)
}

/// Accept one localhost callback request and return its authorization code when the state matches.
async fn wait_callback(
    listener: &tokio::net::TcpListener,
    redirect: &str,
    expected_state: &str,
) -> Result<String, CliError> {
    let mut stream = {
        let (stream, _) = listener.accept().await.map_err(CliError::Io)?;
        stream
    };
    let mut request = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = stream.read(&mut buf).await.map_err(CliError::Io)?;
        if n == 0 {
            break;
        }
        request.extend_from_slice(&buf[..n]);
        if request.windows(4).any(|w| w == b"\r\n\r\n") || request.len() >= 32 * 1024 {
            break;
        }
    }
    if request.len() > 32 * 1024 || !request.windows(4).any(|w| w == b"\r\n\r\n") {
        return Err(OAuthError::MissingCode.into());
    }
    let text = std::str::from_utf8(&request).map_err(|_| OAuthError::MissingCode)?;
    let (authority, path) = redirect
        .trim_start_matches("http://")
        .split_once('/')
        .ok_or(OAuthError::MissingCode)?;
    let mut hosts = text
        .lines()
        .filter_map(|line| line.split_once(':'))
        .filter(|(name, _)| name.eq_ignore_ascii_case("host"));
    let outcome = text
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("GET /"))
        .and_then(|rest| rest.split_once(' '))
        .and_then(|(target, _)| target.split_once('?'))
        .filter(|(p, _)| {
            *p == path
                && hosts.next().is_some_and(|(_, v)| v.trim() == authority)
                && hosts.next().is_none()
        })
        .ok_or(OAuthError::MissingCode)
        .and_then(|(_, query)| {
            parse_redirect(&format!("{redirect}?{query}"), redirect, expected_state)
        });
    let (status, body) = match &outcome {
        Ok(_) => (
            "200 OK",
            "qwea: callback received; check the terminal for the login result.\n",
        ),
        Err(_) => (
            "400 Bad Request",
            "qwea: login callback was invalid or its state did not match.\n",
        ),
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
    outcome.map_err(CliError::OAuth)
}

/// Ensure the account is configured as an OAuth account and store the refreshed token pair.
async fn save_login(config: &Path, label: &str, tokens: &OAuthTokens) -> Result<(), CliError> {
    let store = OAuthStore::open(RouterConfig::data_dir().join("ledger.db"))?;
    let _lock = qwea_oauth::lock_label(&store, label).await?;
    let mut inserted = false;
    let result = edit_config(config, |cfg| {
        if cfg.accounts.iter().any(|a| a.label == label) || store.load(label)?.is_some() {
            return Err(CliError::Duplicate {
                kind: "account",
                label: label.into(),
                path: config.into(),
            });
        }
        cfg.accounts.push(AccountConfig {
            label: label.into(),
            provider: tokens.provider,
            api_key: None,
            oauth: true,
        });
        store.save(label, tokens)?;
        inserted = true;
        Ok(())
    });
    if inserted && result.is_err() {
        store.delete(label)?;
    }
    result
}

/// `qwea account login`: PKCE OAuth login, store tokens in SQLite and configure the account.
pub(crate) async fn login(
    config: &Path,
    label: &str,
    provider: Provider,
    org: bool,
    local: bool,
    manual: bool,
) -> Result<(), CliError> {
    use qwea_oauth::chatgpt::ChatGpt;
    use tokio::net::TcpListener;
    if provider == Provider::OpenAi || (org && provider != Provider::Anthropic) {
        return Err(OAuthError::Response(
            "login requires anthropic or chatgpt; --org is Claude-only".into(),
        )
        .into());
    }
    if RouterConfig::load_for_edit(config)?
        .accounts
        .iter()
        .any(|a| a.label == label)
        || OAuthStore::open(RouterConfig::data_dir().join("ledger.db"))?
            .load(label)?
            .is_some()
    {
        return Err(CliError::Duplicate {
            kind: "account",
            label: label.into(),
            path: config.into(),
        });
    }
    let tokens = if provider == Provider::ChatGpt {
        let mut registration = ChatGpt::default();
        let listener = if manual {
            None
        } else {
            Some(match TcpListener::bind(("127.0.0.1", 1455)).await {
                Ok(listener) => listener,
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                    registration.alternate_port = true;
                    TcpListener::bind(("127.0.0.1", 1457)).await?
                }
                Err(e) => return Err(e.into()),
            })
        };
        authorize(registration, listener).await?
    } else {
        let listener = if local {
            Some(TcpListener::bind(("127.0.0.1", 53692)).await?)
        } else {
            None
        };
        authorize(
            qwea_oauth::Anthropic {
                org,
                ..Default::default()
            },
            listener,
        )
        .await?
    };
    save_login(config, label, &tokens).await?;
    eprintln!("logged in account `{label}` (restart the router to pick it up)");
    Ok(())
}

async fn authorize<P: OAuthProvider>(
    provider: P,
    listener: Option<tokio::net::TcpListener>,
) -> Result<OAuthTokens, CliError> {
    let claude = provider.provider() == Provider::Anthropic;
    let login = OAuthLogin::new(
        provider,
        if listener.is_some() {
            RedirectMode::Local
        } else {
            RedirectMode::Manual
        },
    )?;
    println!("{}", login.authorize_url()?);
    let code = if let Some(listener) = listener {
        tokio::time::timeout(
            std::time::Duration::from_secs(300),
            wait_callback(&listener, login.redirect_uri(), login.state()),
        )
        .await
        .map_err(|_| OAuthError::Response("callback timeout".into()))??
    } else {
        let input = read_callback()?;
        if claude && !input.trim().contains("://") {
            parse_callback(&input, login.state())?
        } else {
            parse_redirect(&input, login.redirect_uri(), login.state())?
        }
    };
    Ok(login.exchange_code(&code).await?)
}

pub(crate) fn list(config: &Path) -> Result<(), CliError> {
    for a in &RouterConfig::load_for_edit(config)?.accounts {
        let shown = if a.oauth
            || a.api_key
                .as_ref()
                .is_some_and(|k| is_oauth_token(k.expose_secret()))
        {
            "oauth".to_owned()
        } else {
            a.api_key
                .as_ref()
                .map_or_else(|| "(none)".to_owned(), |k| mask(k.expose_secret()))
        };
        println!("{}\t{}\t{}", a.label, a.provider, shown);
    }
    Ok(())
}

pub(crate) async fn remove(config: &Path, label: &str) -> Result<(), CliError> {
    let store = OAuthStore::open(RouterConfig::data_dir().join("ledger.db"))?;
    let _lock = qwea_oauth::lock_label(&store, label).await?;
    let stored = edit_config(config, |cfg| {
        let Some(index) = cfg.accounts.iter().position(|a| a.label == label) else {
            return Err(CliError::NotFound {
                kind: "account",
                label: label.to_owned(),
                path: config.to_owned(),
            });
        };
        Ok(cfg.accounts.remove(index).oauth)
    })?;
    if stored {
        store.delete(label)?;
    }
    eprintln!("removed account `{label}` (restart the router to apply)");
    Ok(())
}

#[cfg(test)]
mod test {
    use super::mask;

    #[tokio::test]
    async fn local_callback_requires_the_registered_path_and_state() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        for (target, valid) in [
            ("/callback?code=a%2Fb&state=expected", true),
            ("/callback?code=a", false),
            ("/callback?code=a&code=b&state=expected", false),
            ("/callback?code=a&state=expected&error=denied", false),
            ("/other?code=a&state=expected", false),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let browser = async {
                let mut socket =
                    tokio::net::TcpStream::connect(listener.local_addr().expect("address"))
                        .await
                        .expect("connect");
                socket
                    .write_all(
                        format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes(),
                    )
                    .await
                    .expect("GET");
                let mut response = String::new();
                socket
                    .read_to_string(&mut response)
                    .await
                    .expect("response");
                response
            };
            let (code, response) = tokio::join!(
                super::wait_callback(&listener, "http://localhost/callback", "expected"),
                browser
            );
            if valid {
                assert_eq!(code.expect("code"), "a/b");
                assert!(response.starts_with("HTTP/1.1 200"));
            } else {
                assert!(code.is_err());
                assert!(response.starts_with("HTTP/1.1 400"));
            }
        }
    }

    #[test]
    fn masks_short_keys_fully() {
        assert_eq!(mask("x"), "****");
        assert_eq!(mask("abcdefghijk"), "****");
        assert_eq!(mask("sk-ant-api03-SECRET1234"), "****1234");
    }
}
