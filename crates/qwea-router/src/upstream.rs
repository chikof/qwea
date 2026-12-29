use std::time::Duration;

use bytes::Bytes;
use http::header::InvalidHeaderValue;
use http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use jiff::{Span, Timestamp, tz::TimeZone};
use qwea_oauth::anthropic::{merge_beta_header, oauth_headers};
use qwea_pool::Outcome;
use qwea_wire::{
    ErrorBody, OpenAiErrorBody, Provider, RateLimitSnapshot, openai_retry_after, retry_after,
};
use secrecy::ExposeSecret as _;

use crate::app::ResolvedAuth;
use crate::serve_error::ServeError;

/// Probe interval for the 400 "reached your specified" spend message, which states a resume time
/// in prose that is not parsed.
const PROSE_SPEND_RETRY: Duration = Duration::from_secs(3600);

/// The upstream APIs: one shared HTTP client, one base URL per provider.
#[derive(Debug)]
pub(crate) struct Upstream {
    client: reqwest::Client,
    anthropic_base: String,
    openai_base: String,
    claude_code_version: String,
    #[cfg(test)]
    pub(crate) codex_url: Option<reqwest::Url>,
}

/// Failure while building or sending an upstream request.
pub(crate) enum SendError {
    Auth,
    /// The request could not be sent.
    Http(reqwest::Error),
    /// A generated header value was not valid.
    Header(InvalidHeaderValue),
}

impl From<reqwest::Error> for SendError {
    fn from(e: reqwest::Error) -> Self {
        Self::Http(e)
    }
}

impl From<InvalidHeaderValue> for SendError {
    fn from(e: InvalidHeaderValue) -> Self {
        Self::Header(e)
    }
}

impl SendError {
    pub(crate) fn is_connect(&self) -> bool {
        matches!(self, Self::Http(e) if e.is_connect())
    }

    pub(crate) fn is_timeout(&self) -> bool {
        matches!(self, Self::Http(e) if e.is_timeout())
    }
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http(e) => write!(f, "{e}"),
            Self::Auth => f.write_str("invalid subscription authentication"),
            Self::Header(e) => write!(f, "{e}"),
        }
    }
}

fn checked_base(key: &'static str, base: &str) -> Result<String, ServeError> {
    reqwest::Url::parse(base).map_err(|e| ServeError::BaseUrl {
        key,
        reason: e.to_string(),
    })?;
    Ok(base.trim_end_matches('/').to_owned())
}

impl Upstream {
    /// `read_timeout` bounds the wait for response headers and each later body read.
    pub(crate) fn new(
        anthropic_base: &str,
        openai_base: &str,
        read_timeout: Duration,
        claude_code_version: &str,
    ) -> Result<Self, ServeError> {
        let anthropic_base = checked_base("upstream.anthropic_base_url", anthropic_base)?;
        let openai_base = checked_base("upstream.openai_base_url", openai_base)?;
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(read_timeout)
            // reqwest strips `authorization` on a cross-host redirect but not `x-api-key`.
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("qwea-router/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            client,
            anthropic_base,
            openai_base,
            claude_code_version: claude_code_version.to_owned(),
            #[cfg(test)]
            codex_url: None,
        })
    }

    /// Configured Claude Code version for OAuth headers and request shaping.
    pub(crate) fn claude_code_version(&self) -> &str {
        &self.claude_code_version
    }

    /// Send to `provider` with the resolved account auth. API-key requests copy only
    /// `content-type` and `accept` from the client's headers, plus `anthropic-version` and
    /// `anthropic-beta` for Anthropic. OAuth requests use the Claude Code header set instead;
    /// every other inbound header (client credentials, cookies, host, forwarded-for) is dropped.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send(
        &self,
        provider: Provider,
        method: Method,
        path: &str,
        auth: &ResolvedAuth,
        inbound: &HeaderMap,
        body: Bytes,
        stream: bool,
    ) -> Result<reqwest::Response, SendError> {
        let (base, h) = match auth {
            ResolvedAuth::ChatGpt(access) => {
                let req = qwea_oauth::chatgpt::request(&self.client, access, body)
                    .map_err(|_| SendError::Auth)?;
                #[cfg(test)]
                let req = {
                    let mut r = req;
                    if let Some(url) = &self.codex_url {
                        *r.url_mut() = url.clone();
                    }
                    r
                };
                return Ok(self.client.execute(req).await?);
            }
            ResolvedAuth::ApiKey(account_auth) => {
                let mut h = HeaderMap::new();
                let base = match provider {
                    Provider::Anthropic => {
                        let version = inbound
                            .get("anthropic-version")
                            .cloned()
                            .unwrap_or_else(|| HeaderValue::from_static("2023-06-01"));
                        h.insert("anthropic-version", version);
                        for v in inbound.get_all("anthropic-beta") {
                            h.append("anthropic-beta", v.clone());
                        }
                        &self.anthropic_base
                    }
                    Provider::OpenAi => &self.openai_base,
                    Provider::ChatGpt => return Err(SendError::Auth),
                };
                for name in [header::CONTENT_TYPE, header::ACCEPT] {
                    if let Some(v) = inbound.get(&name) {
                        h.insert(name, v.clone());
                    }
                }
                if method == Method::POST && !h.contains_key(header::CONTENT_TYPE) {
                    h.insert(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                }
                h.insert(provider.auth_header(), account_auth.clone());
                (base, h)
            }
            ResolvedAuth::OAuth(token) => {
                let mut h =
                    oauth_headers(token.expose_secret(), stream, &self.claude_code_version)?;
                if inbound.contains_key("anthropic-beta") {
                    let merged = merge_beta_header(inbound);
                    h.insert("anthropic-beta", HeaderValue::from_str(&merged)?);
                }
                if let Some(v) = inbound.get(header::CONTENT_TYPE) {
                    h.insert(header::CONTENT_TYPE, v.clone());
                } else if method == Method::POST {
                    h.insert(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                }
                (&self.anthropic_base, h)
            }
        };
        let mut req = self
            .client
            .request(method.clone(), format!("{base}{path}"))
            .headers(h);
        if method == Method::POST {
            req = req.body(body);
        }
        Ok(req.send().await?)
    }
}

/// Time from `now` to 00:00 UTC on the first day of the next month.
fn until_next_month(now: Timestamp) -> Duration {
    let next = now
        .to_zoned_datetime(TimeZone::UTC)
        .date()
        .first_of_month()
        .checked_add(Span::new().months(1))
        .ok()
        .and_then(|d| d.to_zoned_datetime(TimeZone::UTC).ok());
    next.map_or(PROSE_SPEND_RETRY, |n| {
        n.timestamp().duration_since(now).unsigned_abs()
    })
}

/// Map an upstream response to a scheduling [`Outcome`].
pub(crate) fn classify(
    provider: Provider,
    status: StatusCode,
    headers: &HeaderMap,
    body: &[u8],
    now_wall: Timestamp,
) -> Outcome {
    match provider {
        Provider::Anthropic => classify_anthropic(status, headers, body, now_wall),
        Provider::ChatGpt if status == StatusCode::FORBIDDEN => Outcome::Invalid,
        Provider::OpenAi | Provider::ChatGpt => classify_openai(status, headers, body, now_wall),
    }
}

/// OpenAI `insufficient_quota` (credits or monthly budget used up) is probed again after this.
/// OpenAI states no resume time and an operator can top up at any moment, so a long wait would
/// hide a fixed account; one hour matches the Anthropic prose spend cap.
const OPENAI_QUOTA_RETRY: Duration = PROSE_SPEND_RETRY;

fn classify_openai(
    status: StatusCode,
    headers: &HeaderMap,
    body: &[u8],
    now_wall: Timestamp,
) -> Outcome {
    let limits = Some(RateLimitSnapshot::from_openai_headers(headers, now_wall));
    match status.as_u16() {
        200..=299 => Outcome::Success { limits },
        429 => {
            // `insufficient_quota` is a 429 too, but waiting a minute never fixes it.
            let quota = OpenAiErrorBody::parse(body).is_some_and(|e| {
                e.code.as_deref() == Some("insufficient_quota")
                    || e.error_type == "insufficient_quota"
            });
            if quota {
                Outcome::SpendCapped {
                    retry_in: OPENAI_QUOTA_RETRY,
                }
            } else {
                Outcome::RateLimited {
                    retry_after: openai_retry_after(headers),
                    limits,
                }
            }
        }
        // A 401 means the key itself is bad. A 403 is per request (unsupported region for the
        // model, no access to a model), so it must not take the account out for everyone.
        401 => Outcome::Invalid,
        // "The engine is currently overloaded" (and `Slow Down`): provider-wide, like 529.
        503 => Outcome::Overloaded,
        500..=599 => Outcome::ServerFault,
        _ => Outcome::Neutral { limits },
    }
}

fn classify_anthropic(
    status: StatusCode,
    headers: &HeaderMap,
    body: &[u8],
    now_wall: Timestamp,
) -> Outcome {
    let limits = Some(RateLimitSnapshot::from_anthropic_headers(headers));
    match status.as_u16() {
        200..=299 => Outcome::Success { limits },
        429 => {
            let spend = ErrorBody::parse(body)
                .is_some_and(|e| e.error_code.as_deref() == Some("enforced_spend_limit_reached"));
            if spend {
                Outcome::SpendCapped {
                    retry_in: until_next_month(now_wall),
                }
            } else {
                Outcome::RateLimited {
                    retry_after: retry_after(headers),
                    limits,
                }
            }
        }
        400 if ErrorBody::parse(body)
            .is_some_and(|e| e.message.starts_with("You have reached your specified")) =>
        {
            Outcome::SpendCapped {
                retry_in: PROSE_SPEND_RETRY,
            }
        }
        // A 401 means the key itself is bad. A 403 can be per request (a model or beta the
        // organization lacks), so it must not take the account out for everyone.
        401 => Outcome::Invalid,
        529 => Outcome::Overloaded,
        500..=599 => Outcome::ServerFault,
        _ => Outcome::Neutral { limits },
    }
}

/// Whether another account may serve the request after this outcome.
pub(crate) fn is_retryable(o: &Outcome) -> bool {
    matches!(
        o,
        Outcome::RateLimited { .. }
            | Outcome::SpendCapped { .. }
            | Outcome::Invalid
            | Outcome::ServerFault
            | Outcome::Overloaded
    )
}

#[cfg(test)]
mod test {
    use std::str::FromStr as _;
    use std::time::Duration;

    use http::{HeaderMap, HeaderValue, StatusCode};
    use jiff::Timestamp;
    use qwea_pool::Outcome;
    use qwea_wire::Provider;

    use super::{classify, is_retryable, until_next_month};

    fn ts(s: &str) -> Timestamp {
        Timestamp::from_str(s).expect("timestamp")
    }

    fn classify_for(provider: Provider, status: u16, headers: &HeaderMap, body: &str) -> Outcome {
        classify(
            provider,
            StatusCode::from_u16(status).expect("status"),
            headers,
            body.as_bytes(),
            ts("2026-10-31T12:00:00Z"),
        )
    }

    fn run(status: u16, headers: &HeaderMap, body: &str) -> Outcome {
        classify_for(Provider::Anthropic, status, headers, body)
    }

    #[test]
    fn month_boundary_math() {
        assert_eq!(
            until_next_month(ts("2026-10-31T12:00:00Z")),
            Duration::from_secs(12 * 3600)
        );
        assert_eq!(
            until_next_month(ts("2026-12-31T23:00:00Z")),
            Duration::from_secs(3600)
        );
        assert_eq!(
            until_next_month(ts("2026-02-01T00:00:00Z")),
            Duration::from_secs(28 * 86400)
        );
    }

    #[test]
    fn classification_table() {
        let none = HeaderMap::new();
        let mut ra = HeaderMap::new();
        ra.insert("retry-after", HeaderValue::from_static("7"));
        assert!(matches!(run(200, &none, ""), Outcome::Success { .. }));
        assert!(matches!(
            run(429, &ra, r#"{"type":"error","error":{"type":"rate_limit_error","message":"x"}}"#),
            Outcome::RateLimited { retry_after: Some(d), .. } if d == Duration::from_secs(7)
        ));
        let spend = r#"{"type":"error","error":{"type":"rate_limit_error","message":"x","details":{"error_code":"enforced_spend_limit_reached"}}}"#;
        assert_eq!(
            run(429, &none, spend),
            Outcome::SpendCapped {
                retry_in: Duration::from_secs(12 * 3600)
            }
        );
        let prose = r#"{"type":"error","error":{"type":"invalid_request_error","message":"You have reached your specified API usage limits. You will regain access on 2026-11-01"}}"#;
        assert_eq!(
            run(400, &none, prose),
            Outcome::SpendCapped {
                retry_in: Duration::from_secs(3600)
            }
        );
        let other400 =
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad"}}"#;
        assert!(matches!(run(400, &none, other400), Outcome::Neutral { .. }));
        assert_eq!(run(401, &none, ""), Outcome::Invalid);
        assert!(matches!(run(403, &none, ""), Outcome::Neutral { .. }));
        assert_eq!(run(529, &none, ""), Outcome::Overloaded);
        assert_eq!(run(500, &none, ""), Outcome::ServerFault);
        assert_eq!(run(503, &none, ""), Outcome::ServerFault);
        assert!(matches!(run(404, &none, ""), Outcome::Neutral { .. }));
    }

    #[test]
    fn openai_classification_table() {
        let run = |status, headers: &HeaderMap, body| {
            classify_for(Provider::OpenAi, status, headers, body)
        };
        let none = HeaderMap::new();
        let mut h = HeaderMap::new();
        h.insert(
            "x-ratelimit-remaining-tokens",
            HeaderValue::from_static("0"),
        );
        h.insert("x-ratelimit-reset-tokens", HeaderValue::from_static("6m0s"));
        h.insert("x-ratelimit-limit-tokens", HeaderValue::from_static("1000"));
        let rate = r#"{"error":{"message":"Rate limit reached","type":"tokens","code":"rate_limit_exceeded"}}"#;
        assert!(
            matches!(run(200, &h, ""), Outcome::Success { limits: Some(l) } if l.input_tokens.is_some())
        );
        assert!(matches!(
            run(429, &h, rate),
            Outcome::RateLimited { retry_after: Some(d), .. } if d == Duration::from_secs(360)
        ));
        assert!(matches!(
            run(429, &none, rate),
            Outcome::RateLimited {
                retry_after: None,
                ..
            }
        ));
        let quota = r#"{"error":{"message":"You exceeded your current quota","type":"insufficient_quota","code":"insufficient_quota"}}"#;
        assert_eq!(
            run(429, &none, quota),
            Outcome::SpendCapped {
                retry_in: Duration::from_secs(3600)
            }
        );
        assert_eq!(run(401, &none, ""), Outcome::Invalid);
        assert_eq!(run(503, &none, ""), Outcome::Overloaded);
        assert_eq!(run(500, &none, ""), Outcome::ServerFault);
        assert_eq!(run(502, &none, ""), Outcome::ServerFault);
        for neutral in [400, 403, 404, 413, 422] {
            assert!(
                matches!(run(neutral, &none, ""), Outcome::Neutral { .. }),
                "{neutral}"
            );
        }
        // An Anthropic spend body is not an OpenAI quota error.
        let anthropic = r#"{"type":"error","error":{"type":"rate_limit_error","message":"x","details":{"error_code":"enforced_spend_limit_reached"}}}"#;
        assert!(matches!(
            run(429, &none, anthropic),
            Outcome::RateLimited { .. }
        ));
    }
    #[test]
    fn retryable_set() {
        assert!(is_retryable(&Outcome::Overloaded));
        assert!(is_retryable(&Outcome::Invalid));
        assert!(!is_retryable(&Outcome::Neutral { limits: None }));
        assert!(!is_retryable(&Outcome::Success { limits: None }));
    }
}
