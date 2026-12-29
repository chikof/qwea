//! Native ChatGPT subscription grants and Codex transport.
use super::{
    Access, Authorization, Grant, OAuthError, OAuthProvider, RedirectMode, SubscriptionAuth,
    invalid, tokens_from_response,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use http::{HeaderMap, HeaderValue, header};
use jiff::Timestamp;
use qwea_ledger::OAuthTokens;
use qwea_wire::Provider;
use secrecy::ExposeSecret as _;
use serde_json::Value;
const CLIENT: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const TOKEN: &str = "https://auth.openai.com/oauth/token";
const ENDPOINT: &str = "https://chatgpt.com/backend-api/codex/responses";
/// Public Codex registration with one of its registered loopback ports.
#[derive(Clone, Copy, Default)]
pub struct ChatGpt {
    /// Use port 1457 when 1455 was busy.
    pub alternate_port: bool,
}
impl OAuthProvider for ChatGpt {
    const VERIFIER_BYTES: usize = 64;
    fn provider(&self) -> Provider {
        Provider::ChatGpt
    }
    fn redirect_uri(&self, _: RedirectMode) -> Result<&'static str, OAuthError> {
        Ok(if self.alternate_port {
            "http://127.0.0.1:1457/auth/callback"
        } else {
            "http://127.0.0.1:1455/auth/callback"
        })
    }
    fn authorize_url(&self, r: &Authorization<'_>) -> Result<reqwest::Url, OAuthError> {
        reqwest::Url::parse_with_params(
            "https://auth.openai.com/oauth/authorize",
            [
                ("response_type", "code"),
                ("client_id", CLIENT),
                ("scope", "openid profile email offline_access"),
                ("redirect_uri", r.redirect_uri),
                ("state", r.state),
                ("code_challenge", r.challenge),
                ("code_challenge_method", "S256"),
                ("id_token_add_organizations", "true"),
                ("codex_cli_simplified_flow", "true"),
                ("originator", "qwea"),
            ],
        )
        .map_err(|_| invalid())
    }
    fn grant(
        &self,
        http: &reqwest::Client,
        grant: Grant<'_>,
    ) -> Result<reqwest::Request, OAuthError> {
        let mut form = reqwest::Url::parse(TOKEN).map_err(|_| invalid())?;
        {
            let mut pairs = form.query_pairs_mut();
            pairs.append_pair("client_id", CLIENT);
            match grant {
                Grant::Exchange {
                    code,
                    verifier,
                    redirect_uri,
                    ..
                } => pairs.extend_pairs([
                    ("grant_type", "authorization_code"),
                    ("code", code),
                    ("redirect_uri", redirect_uri),
                    ("code_verifier", verifier),
                ]),
                Grant::Refresh { refresh_token } => pairs.extend_pairs([
                    ("grant_type", "refresh_token"),
                    ("refresh_token", refresh_token),
                ]),
            };
        }
        Ok(http
            .post(TOKEN)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(form.query().ok_or_else(invalid)?.to_owned())
            .build()?)
    }
    fn parse_tokens(
        &self,
        body: &[u8],
        now: Timestamp,
        previous: Option<&OAuthTokens>,
    ) -> Result<OAuthTokens, OAuthError> {
        let mut tokens = tokens_from_response(body, now, previous, None)?;
        // Routing metadata only. The upstream verifies the bearer.
        let mut parts = tokens.access_token().split('.');
        let (Some(h), Some(payload), Some(sig), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(invalid());
        };
        if h.is_empty() || sig.is_empty() {
            return Err(invalid());
        }
        let claims: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).map_err(|_| invalid())?)
                .map_err(|_| invalid())?;
        let id = claims["https://api.openai.com/auth"]["chatgpt_account_id"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(invalid)?;
        if previous.is_some_and(|p| p.account_id.as_deref() != Some(id))
            || HeaderValue::from_str(id).is_err()
        {
            return Err(invalid());
        }
        tokens.provider = self.provider();
        tokens.account_id = Some(id.into());
        Ok(tokens)
    }
}
impl SubscriptionAuth for ChatGpt {
    fn headers(&self, a: &Access, _: bool) -> Result<HeaderMap, OAuthError> {
        let mut h = HeaderMap::new();
        let mut auth = self
            .provider()
            .auth_value(a.bearer.expose_secret())
            .map_err(|_| invalid())?;
        auth.set_sensitive(true);
        let mut id = HeaderValue::from_str(a.account_id.as_deref().ok_or_else(invalid)?)
            .map_err(|_| invalid())?;
        id.set_sensitive(true);
        h.insert(header::AUTHORIZATION, auth);
        h.insert("chatgpt-account-id", id);
        h.insert("originator", HeaderValue::from_static("qwea"));
        h.insert(
            header::USER_AGENT,
            HeaderValue::from_static(concat!("qwea/", env!("CARGO_PKG_VERSION"))),
        );
        h.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        h.insert(
            header::ACCEPT,
            HeaderValue::from_static("text/event-stream"),
        );
        Ok(h)
    }
}
/// Build a subscription request. The client must disable redirects.
/// # Errors
/// Invalid subscription headers or body.
pub fn request(
    http: &reqwest::Client,
    access: &Access,
    body: impl Into<reqwest::Body>,
) -> Result<reqwest::Request, OAuthError> {
    Ok(http
        .post(ENDPOINT)
        .headers(ChatGpt::default().headers(access, true)?)
        .body(body)
        .build()?)
}
#[cfg(test)]
mod test {
    use super::{ChatGpt, Grant, OAuthProvider as _, RedirectMode, URL_SAFE_NO_PAD};
    use base64::Engine as _;
    use serde_json::json;
    #[test]
    fn registration_grants_and_claims() {
        let p = ChatGpt::default();
        let login = crate::OAuthLogin::new(p, RedirectMode::Manual).expect("login");
        assert_eq!(login.verifier().len(), 86);
        assert_eq!(login.state().len(), 43);
        let url = login.authorize_url().expect("url");
        assert_eq!(url.host_str(), Some("auth.openai.com"));
        let http = crate::token_http_client().expect("client");
        let grant = p
            .grant(
                &http,
                Grant::Refresh {
                    refresh_token: "a+b",
                },
            )
            .expect("grant");
        assert!(
            std::str::from_utf8(
                grant
                    .body()
                    .and_then(reqwest::Body::as_bytes)
                    .expect("form")
            )
            .expect("utf8")
            .contains("refresh_token=a%2Bb")
        );
        let body = |id: &str| {
            let payload = URL_SAFE_NO_PAD.encode(
                json!({"https://api.openai.com/auth":{"chatgpt_account_id":id}}).to_string(),
            );
            json!({"access_token":format!("x.{payload}.s"),"refresh_token":"r","expires_in":3600})
                .to_string()
        };
        let now = jiff::Timestamp::now();
        let row = p
            .parse_tokens(body("a").as_bytes(), now, None)
            .expect("tokens");
        assert!(
            p.parse_tokens(body("b").as_bytes(), now, Some(&row))
                .is_err()
        );
        assert!(p.parse_tokens(body("").as_bytes(), now, None).is_err());
        let req = super::request(&http, &row.into(), "{}").expect("request");
        assert_eq!(req.headers()["chatgpt-account-id"], "a");
        assert!(req.headers()["authorization"].is_sensitive());
        assert_eq!(req.url().as_str(), super::ENDPOINT);
    }
}
