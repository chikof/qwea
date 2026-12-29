//! Anthropic OAuth login, token refresh and SQLite credential storage.
//!
//! The interactive flow is PKCE S256 with a 32-byte random verifier and an independent state.
//! Access tokens and refresh tokens are kept as [`SecretString`]s; a credential refreshes five
//! minutes before expiry under a per-credential async mutex, rotates the refresh token and
//! persists the new pair atomically before releasing the lock.

use std::fmt;

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jiff::{SignedDuration, Timestamp};

use qwea_wire::Provider;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest as _, Sha256};
use tokio::sync::Mutex;

use qwea_ledger::{LedgerError, OAuthStore, OAuthTokens};

/// Claude subscription request conventions.
pub mod anthropic;
pub mod chatgpt;

/// Public OAuth client id used by Claude Code.
pub const OAUTH_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
/// Browser authorization endpoint.
pub const OAUTH_AUTHORIZE_URL: &str = "https://claude.com/oauth/authorize";
/// Token exchange and refresh endpoint.
pub const OAUTH_TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
/// Manual callback URI shown to the user as `code#state`.
pub const OAUTH_REDIRECT_URI: &str = "https://platform.claude.com/oauth/code/callback";
/// Optional loopback callback URI.
pub const OAUTH_LOCAL_REDIRECT_URI: &str = "http://localhost:53692/callback";
/// Scopes requested for Claude Code inference.
pub const OAUTH_SCOPES: &str = "user:profile user:inference user:sessions:claude_code";
/// Scopes when API-key creation is also requested.
pub const OAUTH_SCOPES_ORG: &str =
    "org:create_api_key user:profile user:inference user:sessions:claude_code";

/// Refresh this long before the stored expiry.
const REFRESH_SKEW_SECS: i64 = 300;
/// Fallback token lifetime when the token endpoint omits `expires_in`.
const DEFAULT_EXPIRES_IN_SECS: i64 = 8 * 60 * 60;

/// OAuth failure.
#[derive(Debug, thiserror::Error)]
pub enum OAuthError {
    /// The token endpoint could not be reached or its body could not be read.
    #[error("OAuth request failed: {0}")]
    Http(#[from] reqwest::Error),
    /// The token endpoint answered with a non-2xx status.
    #[error("OAuth endpoint answered {status}")]
    Status {
        /// HTTP status. The response body may echo credentials and must not enter logs.
        status: u16,
    },
    /// The token response was missing a required field or had an invalid expiry.
    #[error("OAuth response: {0}")]
    Response(String),
    /// The OS random source failed.
    #[error("OAuth random source: {0}")]
    Random(#[from] getrandom::Error),
    /// The callback state does not match the login's state.
    #[error("OAuth callback state does not match")]
    StateMismatch,
    /// The callback contained no authorization code.
    #[error("OAuth callback has no authorization code")]
    MissingCode,
    /// No stored credential exists for this account.
    #[error("no stored OAuth credential for account `{0}`")]
    MissingCredential(String),
    /// Credential lock failed.
    #[error("OAuth credential lock failed: {0}")]
    Lock(#[from] std::io::Error),
    /// Reading or writing stored credentials failed.
    #[error("OAuth credential storage: {0}")]
    Storage(#[from] LedgerError),
}

/// Where the OAuth browser flow sends the user back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RedirectMode {
    /// Manual copy of `code#state`: `https://platform.claude.com/oauth/code/callback`.
    Manual,
    /// Loopback listener: `http://localhost:53692/callback`.
    Local,
}

/// Data bound to a single browser request.
pub struct Authorization<'a> {
    /// Registered callback.
    pub redirect_uri: &'a str,
    /// S256 verifier digest.
    pub challenge: &'a str,
    /// Independent CSRF nonce.
    pub state: &'a str,
}
/// Parameters for an OAuth token request.
pub enum Grant<'a> {
    /// Redeem a browser authorization.
    Exchange {
        /// Authorization code.
        code: &'a str,
        /// PKCE secret.
        verifier: &'a str,
        /// Browser nonce.
        state: &'a str,
        /// Original callback.
        redirect_uri: &'a str,
    },
    /// Rotate an existing session.
    Refresh {
        /// Previous refresh secret.
        refresh_token: &'a str,
    },
}
/// Provider-specific registration and grant encoding.
pub trait OAuthProvider: Send + Sync {
    /// Random verifier size before base64url encoding.
    const VERIFIER_BYTES: usize = 32;
    /// Account partition.
    fn provider(&self) -> Provider;
    /// Registered callback.
    /// # Errors
    /// Unsupported callback mode.
    fn redirect_uri(&self, mode: RedirectMode) -> Result<&'static str, OAuthError>;
    /// Browser authorization URL.
    /// # Errors
    /// Invalid registration.
    fn authorize_url(&self, request: &Authorization<'_>) -> Result<reqwest::Url, OAuthError>;
    /// Build a token request without sending it.
    /// # Errors
    /// Request encoding failed.
    fn grant(
        &self,
        client: &reqwest::Client,
        grant: Grant<'_>,
    ) -> Result<reqwest::Request, OAuthError>;
    /// Validate token fields and compute expiry.
    /// # Errors
    /// Invalid or inconsistent credentials.
    fn parse_tokens(
        &self,
        body: &[u8],
        now: Timestamp,
        previous: Option<&OAuthTokens>,
    ) -> Result<OAuthTokens, OAuthError>;
}
/// Credentials for a single attempt.
#[derive(Clone)]
pub struct Access {
    /// Bearer secret.
    pub bearer: SecretString,
    /// Subscription routing metadata.
    pub account_id: Option<String>,
}
/// Authentication for inference requests.
pub trait SubscriptionAuth: OAuthProvider {
    /// Build trusted upstream headers.
    /// # Errors
    /// Missing or invalid header data.
    fn headers(&self, access: &Access, stream: bool) -> Result<http::HeaderMap, OAuthError>;
}
/// Claude subscription registration.
#[derive(Clone)]
pub struct Anthropic {
    /// Also request API key creation.
    pub org: bool,
    /// Claude Code fingerprint version.
    pub version: String,
}
impl Default for Anthropic {
    fn default() -> Self {
        Self {
            org: false,
            version: anthropic::DEFAULT_CLAUDE_CODE_VERSION.into(),
        }
    }
}
impl OAuthProvider for Anthropic {
    fn provider(&self) -> Provider {
        Provider::Anthropic
    }
    fn redirect_uri(&self, mode: RedirectMode) -> Result<&'static str, OAuthError> {
        Ok(match mode {
            RedirectMode::Manual => OAUTH_REDIRECT_URI,
            RedirectMode::Local => OAUTH_LOCAL_REDIRECT_URI,
        })
    }
    fn authorize_url(&self, r: &Authorization<'_>) -> Result<reqwest::Url, OAuthError> {
        reqwest::Url::parse_with_params(
            OAUTH_AUTHORIZE_URL,
            [
                ("code", "true"),
                ("client_id", OAUTH_CLIENT_ID),
                ("response_type", "code"),
                ("redirect_uri", r.redirect_uri),
                (
                    "scope",
                    if self.org {
                        OAUTH_SCOPES_ORG
                    } else {
                        OAUTH_SCOPES
                    },
                ),
                ("state", r.state),
                ("code_challenge", r.challenge),
                ("code_challenge_method", "S256"),
            ],
        )
        .map_err(|_| invalid())
    }
    fn grant(
        &self,
        client: &reqwest::Client,
        grant: Grant<'_>,
    ) -> Result<reqwest::Request, OAuthError> {
        let body = match grant {
            Grant::Exchange {
                code,
                verifier,
                state,
                redirect_uri,
            } => {
                json!({"grant_type":"authorization_code","client_id":OAUTH_CLIENT_ID,"code":code,"state":state,"redirect_uri":redirect_uri,"code_verifier":verifier})
            }
            Grant::Refresh { refresh_token } => {
                json!({"grant_type":"refresh_token","client_id":OAUTH_CLIENT_ID,"refresh_token":refresh_token})
            }
        };
        Ok(client
            .post(OAUTH_TOKEN_URL)
            .header(http::header::ACCEPT, "application/json")
            .json(&body)
            .build()?)
    }
    fn parse_tokens(
        &self,
        body: &[u8],
        now: Timestamp,
        previous: Option<&OAuthTokens>,
    ) -> Result<OAuthTokens, OAuthError> {
        tokens_from_response(body, now, previous, Some(DEFAULT_EXPIRES_IN_SECS))
    }
}
impl SubscriptionAuth for Anthropic {
    fn headers(&self, access: &Access, stream: bool) -> Result<http::HeaderMap, OAuthError> {
        anthropic::oauth_headers(access.bearer.expose_secret(), stream, &self.version)
            .map_err(|_| invalid())
    }
}
fn invalid() -> OAuthError {
    OAuthError::Response("invalid subscription credentials".into())
}
/// One pending PKCE login.
pub struct OAuthLogin<P: OAuthProvider> {
    provider: P,
    verifier: String,
    state: String,
    redirect_uri: &'static str,
}
impl<P: OAuthProvider> OAuthLogin<P> {
    /// Begin a browser grant.
    /// # Errors
    /// Randomness or callback selection failed.
    pub fn new(provider: P, mode: RedirectMode) -> Result<Self, OAuthError> {
        Ok(Self {
            redirect_uri: provider.redirect_uri(mode)?,
            provider,
            verifier: random_token(P::VERIFIER_BYTES)?,
            state: random_token(32)?,
        })
    }
    /// Browser URL for this session.
    /// # Errors
    /// Invalid registration.
    pub fn authorize_url(&self) -> Result<reqwest::Url, OAuthError> {
        self.provider.authorize_url(&Authorization {
            redirect_uri: self.redirect_uri,
            challenge: &pkce_challenge(&self.verifier),
            state: &self.state,
        })
    }
    /// Expected callback state.
    #[must_use]
    pub fn state(&self) -> &str {
        &self.state
    }

    /// PKCE code verifier.
    #[must_use]
    pub fn verifier(&self) -> &str {
        &self.verifier
    }

    /// Redirect URI used for this login.
    #[must_use]
    pub fn redirect_uri(&self) -> &str {
        self.redirect_uri
    }

    /// Exchange an authorization code for tokens at [`OAUTH_TOKEN_URL`].
    ///
    /// # Errors
    /// [`OAuthError`] on transport, endpoint or response failure.
    pub async fn exchange_code(&self, code: &str) -> Result<OAuthTokens, OAuthError> {
        let http = token_http_client()?;
        let request = self.provider.grant(
            &http,
            Grant::Exchange {
                code,
                verifier: &self.verifier,
                state: &self.state,
                redirect_uri: self.redirect_uri,
            },
        )?;
        let body = post_token(&http, request).await?;
        self.provider.parse_tokens(&body, Timestamp::now(), None)
    }
}

/// PKCE S256 challenge for `verifier`.
#[must_use]
pub fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Check the complete callback against the registered redirect and nonce.
/// # Errors
/// Unexpected redirect, missing or duplicate fields, denial or state mismatch.
pub fn parse_redirect(input: &str, redirect: &str, expected: &str) -> Result<String, OAuthError> {
    let input = input.trim();
    if input.split_once('?').map(|(base, _)| base) != Some(redirect) || input.contains('#') {
        return Err(OAuthError::StateMismatch);
    }
    let url = reqwest::Url::parse(input).map_err(|_| OAuthError::MissingCode)?;
    let mut code = None;
    let mut seen = false;
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "code" if code.is_none() && !value.trim().is_empty() => code = Some(value.into_owned()),
            "state" if !seen && value == expected => seen = true,
            "state" => return Err(OAuthError::StateMismatch),
            "error" | "code" => return Err(OAuthError::MissingCode),
            _ => {}
        }
    }
    if !seen {
        return Err(OAuthError::StateMismatch);
    }
    code.ok_or(OAuthError::MissingCode)
}
/// Extract the authorization code from `input`.
///
/// Accepts a full redirect URL (`?code=...&state=...`), `code#state` (verifying the state), or a
/// raw code. A wrong state fails with [`OAuthError::StateMismatch`].
///
/// # Errors
/// [`OAuthError::MissingCode`] for an empty input or URL without `code`;
/// [`OAuthError::StateMismatch`] for a redirect without state or a mismatched state.
pub fn parse_callback(input: &str, expected_state: &str) -> Result<String, OAuthError> {
    let input = input.trim();
    if input.is_empty() {
        return Err(OAuthError::MissingCode);
    }
    if input.starts_with("http://") || input.starts_with("https://") {
        let redirect = input.split_once('?').map_or(input, |(base, _)| base);
        if !matches!(redirect, OAUTH_REDIRECT_URI | OAUTH_LOCAL_REDIRECT_URI) {
            return Err(OAuthError::StateMismatch);
        }
        return parse_redirect(input, redirect, expected_state);
    }
    if let Some((code, state)) = input.split_once('#') {
        if state != expected_state {
            return Err(OAuthError::StateMismatch);
        }
        let code = code.trim();
        if code.is_empty() {
            return Err(OAuthError::MissingCode);
        }
        return Ok(code.to_owned());
    }
    Ok(input.to_owned())
}

/// `ANTHROPIC_OAUTH_TOKEN`, else `CLAUDE_CODE_OAUTH_TOKEN`, when set and non-empty.
#[must_use]
pub fn env_oauth_token() -> Option<SecretString> {
    ["ANTHROPIC_OAUTH_TOKEN", "CLAUDE_CODE_OAUTH_TOKEN"]
        .into_iter()
        .find_map(|key| {
            std::env::var(key)
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
                .map(SecretString::from)
        })
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
}

fn token_http_client() -> Result<reqwest::Client, OAuthError> {
    Ok(reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("qwea/", env!("CARGO_PKG_VERSION")))
        .build()?)
}

async fn post_token(
    http: &reqwest::Client,
    request: reqwest::Request,
) -> Result<Vec<u8>, OAuthError> {
    let response = http.execute(request).await?;
    if !response.status().is_success() {
        return Err(OAuthError::Status {
            status: response.status().as_u16(),
        });
    }
    Ok(response.bytes().await?.to_vec())
}
fn tokens_from_response(
    body: &[u8],
    now: Timestamp,
    previous: Option<&OAuthTokens>,
    fallback: Option<i64>,
) -> Result<OAuthTokens, OAuthError> {
    let response: TokenResponse = serde_json::from_slice(body).map_err(|_| invalid())?;
    let access = response
        .access_token
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(invalid)?;
    let refresh = response
        .refresh_token
        .or_else(|| previous.map(|p| p.refresh_token().to_owned()))
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(invalid)?;
    let secs = response
        .expires_in
        .or(fallback)
        .filter(|s| *s > 0)
        .ok_or_else(invalid)?;
    let expiry = now
        .checked_add(SignedDuration::from_secs(secs))
        .map_err(|_| invalid())?;
    Ok(OAuthTokens::new(access.into(), refresh.into(), expiry))
}
fn needs_refresh(expires_at: Timestamp, now: Timestamp) -> bool {
    expires_at.duration_since(now) <= SignedDuration::from_secs(REFRESH_SKEW_SECS)
}

fn random_token(bytes: usize) -> Result<String, OAuthError> {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf)?;
    Ok(URL_SAFE_NO_PAD.encode(buf))
}

/// Hold this file until the label's write or rotation is complete.
/// # Errors
/// The lock file could not be opened or locked.
pub async fn lock_label(store: &OAuthStore, label: &str) -> Result<std::fs::File, OAuthError> {
    use std::fmt::Write as _;
    let mut name = String::with_capacity(75);
    name.push_str("oauth-");
    for byte in Sha256::digest(label.as_bytes()) {
        let _ = write!(name, "{byte:02x}");
    }
    name.push_str(".lock");
    let path = store.path().with_file_name(name);
    tokio::task::spawn_blocking(move || {
        let mut options = std::fs::OpenOptions::new();
        options.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let file = options.open(path)?;
        file.lock()?;
        Ok(file)
    })
    .await
    .map_err(std::io::Error::other)?
}
/// A stored OAuth credential with a per-credential refresh lock.
#[derive(Clone)]
pub struct OAuthCredential<P: SubscriptionAuth = Anthropic> {
    provider: P,
    label: Arc<str>,
    store: OAuthStore,
    http: reqwest::Client,
    #[cfg(test)]
    token_url: Option<reqwest::Url>,
    state: Arc<Mutex<()>>,
}

impl<P: SubscriptionAuth> fmt::Debug for OAuthCredential<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthCredential")
            .field("label", &self.label)
            .field("store", &self.store)
            .finish_non_exhaustive()
    }
}

impl<P: SubscriptionAuth> OAuthCredential<P> {
    /// Build a credential for `label` backed by `store`.
    ///
    /// # Errors
    /// [`OAuthError::Http`] when the token HTTP client cannot be built.
    pub fn new(
        provider: P,
        label: impl Into<Arc<str>>,
        store: OAuthStore,
    ) -> Result<Self, OAuthError> {
        let credential = Self {
            label: label.into(),
            store,
            http: token_http_client()?,
            provider,
            #[cfg(test)]
            token_url: None,
            state: Arc::new(Mutex::new(())),
        };
        credential.load()?;
        Ok(credential)
    }

    /// Override the token endpoint, for tests.
    #[cfg(test)]
    fn with_token_url(mut self, token_url: &str) -> Self {
        self.token_url = Some(reqwest::Url::parse(token_url).expect("test URL"));
        self
    }

    /// Account label.
    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    fn load(&self) -> Result<OAuthTokens, OAuthError> {
        self.store
            .load(&self.label)?
            .filter(|t| t.provider == self.provider.provider())
            .ok_or_else(|| OAuthError::MissingCredential(self.label.to_string()))
    }
    /// Return a usable access token, refreshing it five minutes early when needed.
    ///
    /// Refresh is serialized per credential by an async mutex. A rotated token pair is written
    /// to SQLite before the mutex is released and before the in-memory state is replaced.
    ///
    /// # Errors
    /// [`OAuthError`] when refresh fails, the endpoint answers an error, or persistence fails.
    pub async fn access_token(&self) -> Result<SecretString, OAuthError> {
        Ok(self.access().await?.bearer)
    }
    /// Resolve bearer and account metadata from the same durable row.
    /// # Errors
    /// Missing credential, failed refresh or persistence.
    pub async fn access(&self) -> Result<Access, OAuthError> {
        let _guard = self.state.lock().await;
        let current = self.load()?;
        if !needs_refresh(current.expires_at(), Timestamp::now()) {
            return Ok(current.into());
        }
        let _file = lock_label(&self.store, &self.label).await?;
        let state = self.load()?;
        if !needs_refresh(state.expires_at(), Timestamp::now()) {
            return Ok(state.into());
        }
        let request = self.provider.grant(
            &self.http,
            Grant::Refresh {
                refresh_token: state.refresh_token(),
            },
        )?;
        #[cfg(test)]
        let request = {
            let mut req = request;
            if let Some(url) = &self.token_url {
                *req.url_mut() = url.clone();
            }
            req
        };
        let body = post_token(&self.http, request).await?;
        let rotated = self
            .provider
            .parse_tokens(&body, Timestamp::now(), Some(&state))?;
        self.store.save(&self.label, &rotated)?;
        Ok(rotated.into())
    }
}
impl From<OAuthTokens> for Access {
    fn from(tokens: OAuthTokens) -> Self {
        Self {
            bearer: tokens.access_token,
            account_id: tokens.account_id,
        }
    }
}

#[cfg(test)]
mod test {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use jiff::Timestamp;
    use secrecy::{ExposeSecret as _, SecretString};
    use sha2::{Digest as _, Sha256};

    use super::{
        OAUTH_CLIENT_ID, OAUTH_LOCAL_REDIRECT_URI, OAUTH_REDIRECT_URI, OAuthError, OAuthLogin,
        OAuthStore, OAuthTokens, RedirectMode, parse_callback, pkce_challenge,
    };

    #[test]
    fn pkce_is_s256_base64url_no_pad_of_a_32_byte_verifier() {
        let login =
            OAuthLogin::new(super::Anthropic::default(), RedirectMode::Manual).expect("login");
        assert_eq!(login.verifier().len(), 43, "32 bytes base64url no pad");
        assert!(
            login
                .verifier()
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
        let decoded = URL_SAFE_NO_PAD.decode(login.verifier()).expect("base64url");
        assert_eq!(decoded.len(), 32);
        let expected = URL_SAFE_NO_PAD.encode(Sha256::digest(login.verifier().as_bytes()));
        assert_eq!(pkce_challenge(login.verifier()), expected);
        assert_eq!(login.state().len(), 43);
        assert_ne!(login.state(), login.verifier());
        let other =
            OAuthLogin::new(super::Anthropic::default(), RedirectMode::Manual).expect("login");
        assert_ne!(other.verifier(), login.verifier());
        assert_ne!(other.state(), login.state());
    }

    #[test]
    fn authorize_url_carries_pkce_state_redirect_and_scopes() {
        let login = OAuthLogin::new(
            super::Anthropic {
                org: true,
                ..Default::default()
            },
            RedirectMode::Manual,
        )
        .expect("login");
        let url = login.authorize_url().expect("url").to_string();
        assert!(
            url.starts_with("https://claude.com/oauth/authorize?"),
            "{url}"
        );
        let parsed = reqwest::Url::parse(&url).expect("url");
        let q = parsed
            .query_pairs()
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(
            q.get("client_id").map(|v| v.as_ref()),
            Some(OAUTH_CLIENT_ID)
        );
        assert_eq!(q.get("response_type").map(|v| v.as_ref()), Some("code"));
        assert_eq!(q.get("code").map(|v| v.as_ref()), Some("true"));
        assert_eq!(
            q.get("redirect_uri").map(|v| v.as_ref()),
            Some(OAUTH_REDIRECT_URI)
        );
        assert_eq!(
            q.get("code_challenge_method").map(|v| v.as_ref()),
            Some("S256")
        );
        assert_eq!(
            q.get("code_challenge").map(|v| v.as_ref()),
            Some(pkce_challenge(login.verifier()).as_str())
        );
        assert_eq!(q.get("state").map(|v| v.as_ref()), Some(login.state()));
        let scope = q.get("scope").expect("scope");
        assert!(scope.contains("user:profile"), "{scope}");
        assert!(scope.contains("user:inference"), "{scope}");
        assert!(scope.contains("user:sessions:claude_code"), "{scope}");
        assert!(scope.contains("org:create_api_key"), "{scope}");
        let local =
            OAuthLogin::new(super::Anthropic::default(), RedirectMode::Local).expect("login");
        assert!(
            local
                .authorize_url()
                .expect("url")
                .query_pairs()
                .any(|(k, v)| k == "redirect_uri" && v == OAUTH_LOCAL_REDIRECT_URI)
        );
    }

    #[test]
    fn callback_parses_code_hash_state_and_verifies_state() {
        let login =
            OAuthLogin::new(super::Anthropic::default(), RedirectMode::Manual).expect("login");
        let state = login.state();
        assert_eq!(
            parse_callback(&format!("the-code#{state}"), state).expect("code"),
            "the-code"
        );
        assert!(matches!(
            parse_callback("the-code#wrong", state),
            Err(OAuthError::StateMismatch)
        ));
        assert_eq!(
            parse_callback(" raw-code \n", state).expect("raw"),
            "raw-code"
        );
        assert!(matches!(
            parse_callback("   ", state),
            Err(OAuthError::MissingCode)
        ));
        let url =
            format!("https://platform.claude.com/oauth/code/callback?code=abc%2Fdef&state={state}");
        assert_eq!(parse_callback(&url, state).expect("url"), "abc/def");
        let bad = "https://platform.claude.com/oauth/code/callback?code=abc&state=other";
        assert!(matches!(
            parse_callback(bad, state),
            Err(OAuthError::StateMismatch)
        ));
        for query in [
            "code=abc".to_owned(),
            format!("code=abc&state=wrong&state={state}"),
        ] {
            assert!(matches!(
                parse_callback(&format!("{OAUTH_LOCAL_REDIRECT_URI}?{query}"), state),
                Err(OAuthError::StateMismatch)
            ));
        }
    }

    #[test]
    fn store_roundtrips_credentials_and_rotates_atomically() {
        let dir = std::env::temp_dir().join(format!("qwea-oauth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("ledger.db");
        let store = OAuthStore::open(&path).expect("open");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
                .expect("legacy mode");
            OAuthStore::open(&path).expect("reopen");
            assert_eq!(
                path.metadata().expect("metadata").permissions().mode() & 0o777,
                0o600
            );
        }
        assert!(store.load("a").expect("load").is_none());
        let expiry = Timestamp::from_second(1_800_000_000).expect("ts");
        let tokens = OAuthTokens::new(
            SecretString::from("access-1"),
            SecretString::from("refresh-1"),
            expiry,
        );
        store.save("a", &tokens).expect("save");
        let loaded = store.load("a").expect("load").expect("present");
        assert_eq!(loaded.access_token(), "access-1");
        assert_eq!(loaded.refresh_token(), "refresh-1");
        assert_eq!(loaded.expires_at(), expiry);
        let tokens2 = OAuthTokens::new(
            SecretString::from("access-2"),
            SecretString::from("refresh-2"),
            expiry,
        );
        store.save("a", &tokens2).expect("save");
        let loaded = store.load("a").expect("load").expect("present");
        assert_eq!(loaded.access_token(), "access-2");
        assert_eq!(loaded.refresh_token(), "refresh-2");
        assert!(store.delete("a").expect("delete"));
        assert!(!store.delete("a").expect("delete"));
        assert!(!format!("{tokens:?}").contains("access-1"));
        assert!(!format!("{tokens:?}").contains("refresh-1"));
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn credential_refreshes_once_under_lock_and_persists_rotated_tokens() {
        use std::io::{Read as _, Write as _};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, mpsc};
        use std::time::Duration;

        use super::OAuthCredential;

        let login =
            OAuthLogin::new(super::Anthropic::default(), RedirectMode::Manual).expect("login");
        let exchange = serde_json::json!({
            "grant_type": "authorization_code",
            "client_id": OAUTH_CLIENT_ID,
            "code": "test-code",
            "state": login.state(),
            "redirect_uri": OAUTH_REDIRECT_URI,
            "code_verifier": login.verifier(),
        });

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        listener.set_nonblocking(true).expect("nonblocking");
        let count = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&count);
        let (stop, stopped) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            loop {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 4096];
                        loop {
                            let n = stream.read(&mut tmp).unwrap_or(0);
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                            let text = String::from_utf8_lossy(&buf);
                            if let Some(head_end) = text.find("\r\n\r\n") {
                                let head = &text[..head_end];
                                let len = head
                                    .lines()
                                    .find_map(|l| {
                                        let (k, v) = l.split_once(':')?;
                                        k.eq_ignore_ascii_case("content-length")
                                            .then(|| v.trim().parse::<usize>().ok())
                                            .flatten()
                                    })
                                    .unwrap_or(0);
                                if buf.len() >= head_end + 4 + len {
                                    break;
                                }
                            }
                        }
                        let request = String::from_utf8_lossy(&buf);
                        let (_, json) = request.split_once("\r\n\r\n").expect("HTTP body");
                        let grant: serde_json::Value = serde_json::from_str(json).expect("grant");
                        let body = if grant["grant_type"] == "authorization_code" {
                            assert_eq!(grant, exchange);
                            r#"{"access_token":"access-old","refresh_token":"refresh-1","expires_in":60}"#
                        } else {
                            assert_eq!(
                                grant,
                                serde_json::json!({
                                    "grant_type": "refresh_token",
                                    "client_id": OAUTH_CLIENT_ID,
                                    "refresh_token": "refresh-1",
                                })
                            );
                            seen.fetch_add(1, Ordering::SeqCst);
                            r#"{"access_token":"access-new","refresh_token":"refresh-new","expires_in":3600}"#
                        };
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if stopped.try_recv().is_ok() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        let dir = std::env::temp_dir().join(format!("qwea-oauth-refresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = OAuthStore::open(dir.join("ledger.db")).expect("store");
        let endpoint = format!("http://{addr}/v1/oauth/token");
        use super::OAuthProvider as _;
        let http = super::token_http_client().expect("client");
        let mut grant = login
            .provider
            .grant(
                &http,
                super::Grant::Exchange {
                    code: "test-code",
                    verifier: login.verifier(),
                    state: login.state(),
                    redirect_uri: login.redirect_uri(),
                },
            )
            .expect("request");
        *grant.url_mut() = endpoint.parse().expect("URL");
        let body = super::post_token(&http, grant).await.expect("exchange");
        let tokens = login
            .provider
            .parse_tokens(&body, Timestamp::now(), None)
            .expect("tokens");
        let soon = tokens.expires_at();
        store.save("a", &tokens).expect("save");
        let credential = OAuthCredential::new(super::Anthropic::default(), "a", store.clone())
            .expect("credential")
            .with_token_url(&endpoint);
        let other = OAuthCredential::new(
            super::Anthropic::default(),
            "a",
            OAuthStore::open(store.path()).expect("open"),
        )
        .expect("second credential")
        .with_token_url(&endpoint);
        let (first, second) = tokio::join!(credential.access_token(), other.access_token());
        assert_eq!(first.expect("first").expose_secret(), "access-new");
        assert_eq!(second.expect("second").expose_secret(), "access-new");
        assert_eq!(
            count.load(Ordering::SeqCst),
            1,
            "one refresh for both callers"
        );
        let stored = store.load("a").expect("load").expect("stored");
        assert_eq!(stored.access_token(), "access-new");
        assert_eq!(stored.refresh_token(), "refresh-new");
        assert!(stored.expires_at() > soon);
        let _ = stop.send(());
        server.join().expect("server thread");
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
