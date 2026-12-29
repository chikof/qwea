//! Anthropic OAuth login, token refresh and SQLite credential storage.
//!
//! The interactive flow is PKCE S256 with a 32-byte random verifier and an independent state.
//! Access tokens and refresh tokens are kept as [`SecretString`]s; a credential refreshes five
//! minutes before expiry under a per-credential async mutex, rotates the refresh token and
//! persists the new pair atomically before releasing the lock.

use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jiff::{SignedDuration, Timestamp};
use rusqlite::{Connection, OpenFlags, OptionalExtension as _, TransactionBehavior, params};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::sync::Mutex;

use crate::LedgerError;
use crate::ledger::open_database;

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
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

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
    /// Reading or writing stored credentials failed.
    #[error("OAuth credential storage: {0}")]
    Storage(#[from] LedgerError),
}

/// OAuth access/refresh token pair and its expiry.
#[derive(Clone)]
pub struct OAuthTokens {
    access_token: SecretString,
    refresh_token: SecretString,
    expires_at: Timestamp,
}

impl fmt::Debug for OAuthTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthTokens")
            .field("access_token", &"[redacted]")
            .field("refresh_token", &"[redacted]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

impl OAuthTokens {
    /// Pair from explicit parts.
    #[must_use]
    pub fn new(
        access_token: SecretString,
        refresh_token: SecretString,
        expires_at: Timestamp,
    ) -> Self {
        Self {
            access_token,
            refresh_token,
            expires_at,
        }
    }

    /// The access token.
    #[must_use]
    pub fn access_token(&self) -> &str {
        self.access_token.expose_secret()
    }

    /// The refresh token.
    #[must_use]
    pub fn refresh_token(&self) -> &str {
        self.refresh_token.expose_secret()
    }

    /// Server-reported expiry.
    #[must_use]
    pub fn expires_at(&self) -> Timestamp {
        self.expires_at
    }
}

/// Where the OAuth browser flow sends the user back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OAuthRedirect {
    /// Manual copy of `code#state`: `https://platform.claude.com/oauth/code/callback`.
    Manual,
    /// Loopback listener: `http://localhost:53692/callback`.
    Local,
}

impl OAuthRedirect {
    /// The redirect URI for this kind of callback.
    #[must_use]
    pub fn uri(self) -> &'static str {
        match self {
            Self::Manual => OAUTH_REDIRECT_URI,
            Self::Local => OAUTH_LOCAL_REDIRECT_URI,
        }
    }
}

/// One pending PKCE login.
#[derive(Clone)]
pub struct OAuthLogin {
    verifier: String,
    state: String,
    redirect_uri: String,
    scopes: String,
}

impl fmt::Debug for OAuthLogin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthLogin")
            .field("verifier", &"[redacted]")
            .field("state", &self.state)
            .field("redirect_uri", &self.redirect_uri)
            .field("scopes", &self.scopes)
            .finish()
    }
}

impl OAuthLogin {
    /// Start a login for `redirect` with the standard scopes (plus `org:create_api_key` when
    /// `org_scope` is set).
    ///
    /// # Errors
    /// [`OAuthError::Random`] when the OS random source fails.
    pub fn new(org_scope: bool, redirect: OAuthRedirect) -> Result<Self, OAuthError> {
        Self::with_redirect_uri(org_scope, redirect.uri())
    }

    /// Start a login with a custom redirect URI.
    ///
    /// # Errors
    /// [`OAuthError::Random`] when the OS random source fails.
    pub fn with_redirect_uri(org_scope: bool, redirect_uri: &str) -> Result<Self, OAuthError> {
        Ok(Self {
            verifier: random_token(32)?,
            state: random_token(32)?,
            redirect_uri: redirect_uri.to_owned(),
            scopes: if org_scope {
                OAUTH_SCOPES_ORG.to_owned()
            } else {
                OAUTH_SCOPES.to_owned()
            },
        })
    }

    /// The browser URL to open.
    #[must_use]
    pub fn authorize_url(&self) -> String {
        let challenge = pkce_challenge(&self.verifier);
        let query = [
            ("code", "true".to_owned()),
            ("client_id", OAUTH_CLIENT_ID.to_owned()),
            ("response_type", "code".to_owned()),
            ("redirect_uri", self.redirect_uri.clone()),
            ("scope", self.scopes.clone()),
            ("state", self.state.clone()),
            ("code_challenge", challenge),
            ("code_challenge_method", "S256".to_owned()),
        ]
        .into_iter()
        .map(|(k, v)| format!("{k}={}", percent_encode(&v)))
        .collect::<Vec<_>>()
        .join("&");
        format!("{OAUTH_AUTHORIZE_URL}?{query}")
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
        &self.redirect_uri
    }

    /// Exchange an authorization code for tokens at [`OAUTH_TOKEN_URL`].
    ///
    /// # Errors
    /// [`OAuthError`] on transport, endpoint or response failure.
    pub async fn exchange_code(&self, code: &str) -> Result<OAuthTokens, OAuthError> {
        self.exchange_code_at(code, OAUTH_TOKEN_URL).await
    }

    /// Like [`exchange_code`](Self::exchange_code), against a custom token endpoint.
    ///
    /// # Errors
    /// [`OAuthError`] on transport, endpoint or response failure.
    pub async fn exchange_code_at(
        &self,
        code: &str,
        token_url: &str,
    ) -> Result<OAuthTokens, OAuthError> {
        let body = json!({
            "grant_type": "authorization_code",
            "client_id": OAUTH_CLIENT_ID,
            "code": code,
            "state": self.state,
            "redirect_uri": self.redirect_uri,
            "code_verifier": self.verifier,
        });
        let http = token_http_client()?;
        let response = post_token(&http, token_url, &body).await?;
        tokens_from_response(&response, None)
    }
}

/// PKCE S256 challenge for `verifier`.
#[must_use]
pub fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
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
        let url = reqwest::Url::parse(input).map_err(|_| OAuthError::MissingCode)?;
        let mut code = None;
        let mut state = None;
        for (k, v) in url.query_pairs() {
            match k.as_ref() {
                "code" => code = Some(v.into_owned()),
                "state" if v != expected_state => return Err(OAuthError::StateMismatch),
                "state" => state = Some(v.into_owned()),
                _ => {}
            }
        }
        if let Some(fragment) = url.fragment() {
            if let Some((frag_code, frag_state)) = fragment.split_once('#') {
                code.get_or_insert_with(|| frag_code.to_owned());
                state.get_or_insert_with(|| frag_state.to_owned());
            } else if code.is_none() && !fragment.contains('=') {
                code = Some(fragment.to_owned());
            } else if state.is_none() && !fragment.contains('=') {
                state = Some(fragment.to_owned());
            } else {
                for (k, v) in reqwest::Url::parse(&format!("http://x/?{fragment}"))
                    .map_err(|_| OAuthError::MissingCode)?
                    .query_pairs()
                {
                    match k.as_ref() {
                        "code" => code = Some(v.into_owned()),
                        "state" if v != expected_state => return Err(OAuthError::StateMismatch),
                        "state" => state = Some(v.into_owned()),
                        _ => {}
                    }
                }
            }
        }
        let code = code
            .filter(|c| !c.is_empty())
            .ok_or(OAuthError::MissingCode)?;
        if state.as_deref() != Some(expected_state) {
            return Err(OAuthError::StateMismatch);
        }
        return Ok(code);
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

/// SQLite-backed store of OAuth credentials, keyed by account label.
#[derive(Clone, Debug)]
pub struct OAuthStore {
    path: Arc<Path>,
}

impl OAuthStore {
    /// Open the database at `path` and apply schema migrations.
    ///
    /// # Errors
    /// [`LedgerError`] on directory/file/schema failure.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, LedgerError> {
        let path = path.as_ref();
        open_database(path)?;
        Ok(Self {
            path: Arc::from(path),
        })
    }

    pub(crate) fn from_path(path: Arc<Path>) -> Self {
        Self { path }
    }

    /// Load the credential for `label`, or `None` when absent.
    ///
    /// # Errors
    /// [`LedgerError`] on database failure or a malformed stored timestamp.
    pub fn load(&self, label: &str) -> Result<Option<OAuthTokens>, LedgerError> {
        let conn = Connection::open_with_flags(
            &*self.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        let row = conn
            .query_row(
                "SELECT access_token, refresh_token, expires_at FROM oauth_credentials WHERE label = ?1",
                params![label],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()?;
        row.map(|(access, refresh, expires_at)| {
            let expires_at = Timestamp::from_second(expires_at).map_err(|e| {
                LedgerError::OAuth(format!("account `{label}`: invalid expires_at: {e}"))
            })?;
            Ok(OAuthTokens::new(
                SecretString::from(access),
                SecretString::from(refresh),
                expires_at,
            ))
        })
        .transpose()
    }

    /// Atomically write the token pair for `label`.
    ///
    /// # Errors
    /// [`LedgerError`] on database failure.
    pub fn save(&self, label: &str, tokens: &OAuthTokens) -> Result<(), LedgerError> {
        let mut conn = Connection::open(&*self.path)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO oauth_credentials (label, access_token, refresh_token, expires_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(label) DO UPDATE SET
                access_token = excluded.access_token,
                refresh_token = excluded.refresh_token,
                expires_at = excluded.expires_at",
            params![
                label,
                tokens.access_token.expose_secret(),
                tokens.refresh_token.expose_secret(),
                tokens.expires_at.as_second(),
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Delete the credential for `label`; returns whether a row existed.
    ///
    /// # Errors
    /// [`LedgerError`] on database failure.
    pub fn delete(&self, label: &str) -> Result<bool, LedgerError> {
        let conn = Connection::open(&*self.path)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        Ok(conn.execute(
            "DELETE FROM oauth_credentials WHERE label = ?1",
            params![label],
        )? > 0)
    }

    /// Path of the database file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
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
    token_url: &str,
    body: &Value,
) -> Result<TokenResponse, OAuthError> {
    let resp = http
        .post(token_url)
        .header(reqwest::header::ACCEPT, "application/json")
        .json(body)
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        return Err(OAuthError::Status {
            status: status.as_u16(),
        });
    }
    Ok(resp.json::<TokenResponse>().await?)
}

fn tokens_from_response(
    response: &TokenResponse,
    previous_refresh: Option<&SecretString>,
) -> Result<OAuthTokens, OAuthError> {
    let access = response
        .access_token
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| OAuthError::Response("missing access_token".to_owned()))?;
    let refresh = match response.refresh_token.as_deref().filter(|s| !s.is_empty()) {
        Some(r) => SecretString::from(r.to_owned()),
        None => match previous_refresh {
            Some(r) => r.clone(),
            None => {
                return Err(OAuthError::Response("missing refresh_token".to_owned()));
            }
        },
    };
    let expires_in = response
        .expires_in
        .unwrap_or(DEFAULT_EXPIRES_IN_SECS)
        .max(0);
    let expires_at = Timestamp::now()
        .checked_add(SignedDuration::from_secs(expires_in))
        .map_err(|e| OAuthError::Response(format!("invalid expires_in: {e}")))?;
    Ok(OAuthTokens::new(
        SecretString::from(access.to_owned()),
        refresh,
        expires_at,
    ))
}

async fn refresh_at(
    http: &reqwest::Client,
    token_url: &str,
    refresh_token: &SecretString,
) -> Result<OAuthTokens, OAuthError> {
    let body = json!({
        "grant_type": "refresh_token",
        "client_id": OAUTH_CLIENT_ID,
        "refresh_token": refresh_token.expose_secret(),
    });
    let response = post_token(http, token_url, &body).await?;
    tokens_from_response(&response, Some(refresh_token))
}

fn needs_refresh(expires_at: Timestamp, now: Timestamp) -> bool {
    expires_at.duration_since(now).as_secs() <= REFRESH_SKEW_SECS
}

fn random_token(bytes: usize) -> Result<String, OAuthError> {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf)?;
    Ok(URL_SAFE_NO_PAD.encode(buf))
}

fn percent_encode(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len() * 3);
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(b >> 4)]));
            out.push(char::from(HEX[usize::from(b & 0x0f)]));
        }
    }
    out
}

/// A stored OAuth credential with a per-credential refresh lock.
#[derive(Clone)]
pub struct OAuthCredential {
    label: Arc<str>,
    store: OAuthStore,
    http: reqwest::Client,
    token_url: Arc<str>,
    state: Arc<Mutex<OAuthTokens>>,
}

impl fmt::Debug for OAuthCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthCredential")
            .field("label", &self.label)
            .field("store", &self.store)
            .finish_non_exhaustive()
    }
}

impl OAuthCredential {
    /// Build a credential for `label` backed by `store`; the caller has already loaded `tokens`.
    ///
    /// # Errors
    /// [`OAuthError::Http`] when the token HTTP client cannot be built.
    pub fn new(
        label: impl Into<Arc<str>>,
        tokens: OAuthTokens,
        store: OAuthStore,
    ) -> Result<Self, OAuthError> {
        Ok(Self {
            label: label.into(),
            store,
            http: token_http_client()?,
            token_url: Arc::from(OAUTH_TOKEN_URL),
            state: Arc::new(Mutex::new(tokens)),
        })
    }

    /// Override the token endpoint, for tests.
    #[cfg(test)]
    fn with_token_url(mut self, token_url: &str) -> Self {
        self.token_url = Arc::from(token_url);
        self
    }

    /// Account label.
    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Return a usable access token, refreshing it five minutes early when needed.
    ///
    /// Refresh is serialized per credential by an async mutex. A rotated token pair is written
    /// to SQLite before the mutex is released and before the in-memory state is replaced.
    ///
    /// # Errors
    /// [`OAuthError`] when refresh fails, the endpoint answers an error, or persistence fails.
    pub async fn access_token(&self) -> Result<SecretString, OAuthError> {
        let mut state = self.state.lock().await;
        if !needs_refresh(state.expires_at, Timestamp::now()) {
            return Ok(state.access_token.clone());
        }
        let rotated = refresh_at(&self.http, &self.token_url, &state.refresh_token).await?;
        self.store.save(&self.label, &rotated)?;
        *state = rotated;
        Ok(state.access_token.clone())
    }

    /// Current server-reported expiry, waiting for any refresh already in progress.
    pub async fn expires_at(&self) -> Timestamp {
        self.state.lock().await.expires_at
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
        OAuthRedirect, OAuthStore, OAuthTokens, parse_callback, pkce_challenge,
    };

    #[test]
    fn pkce_is_s256_base64url_no_pad_of_a_32_byte_verifier() {
        let login = OAuthLogin::new(false, OAuthRedirect::Manual).expect("login");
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
        let other = OAuthLogin::new(false, OAuthRedirect::Manual).expect("login");
        assert_ne!(other.verifier(), login.verifier());
        assert_ne!(other.state(), login.state());
    }

    #[test]
    fn authorize_url_carries_pkce_state_redirect_and_scopes() {
        let login = OAuthLogin::new(true, OAuthRedirect::Manual).expect("login");
        let url = login.authorize_url();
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
        let local = OAuthLogin::new(false, OAuthRedirect::Local).expect("login");
        assert!(local.authorize_url().contains(&format!(
            "redirect_uri={}",
            super::percent_encode(OAUTH_LOCAL_REDIRECT_URI)
        )));
    }

    #[test]
    fn callback_parses_code_hash_state_and_verifies_state() {
        let login = OAuthLogin::new(false, OAuthRedirect::Manual).expect("login");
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

        let login = OAuthLogin::new(false, OAuthRedirect::Manual).expect("login");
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
        let tokens = login
            .exchange_code_at("test-code", &endpoint)
            .await
            .expect("exchange");
        let soon = tokens.expires_at();
        store.save("a", &tokens).expect("save");
        let credential = OAuthCredential::new("a", tokens, store.clone())
            .expect("credential")
            .with_token_url(&endpoint);
        let (first, second) = tokio::join!(credential.access_token(), credential.access_token());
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
