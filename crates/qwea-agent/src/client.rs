use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use qwea_oauth::{OAuthCredential, chatgpt::ChatGpt};
use secrecy::ExposeSecret as _;
#[derive(Clone, Debug)]
enum Stored {
    Claude(OAuthCredential),
    ChatGpt(OAuthCredential<ChatGpt>, String),
}

use qwea_oauth::anthropic::{
    DEFAULT_CLAUDE_CODE_VERSION, billing_suffix, first_user_message_text, is_oauth_token,
    oauth_headers, shape_oauth_request,
};
use qwea_wire::ErrorBody;
use reqwest::header::{self, HeaderMap, HeaderValue};
use reqwest::{Response, StatusCode, Url};
use serde::Deserialize;

use crate::agent_error::AgentError;
use crate::loopback::is_loopback;
use crate::sink::{AgentEvent, Sink};
use crate::stream_reader::{self, Turn};

/// Attempts after the first one.
const MAX_RETRIES: usize = 3;
/// Longest `retry-after` honoured.
const MAX_WAIT: Duration = Duration::from_secs(60);
/// Backoff without a `retry-after` header.
const BACKOFF: [Duration; MAX_RETRIES] = [
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
];
/// Error bodies are read up to this size.
const MAX_ERROR_BODY: usize = 1024 * 1024;

/// Streaming client of an Anthropic-compatible `/v1/messages` endpoint (the qwea router or the
/// API itself).
#[derive(Clone, Debug)]
pub struct Client {
    http: reqwest::Client,
    url: Box<str>,
    key: HeaderValue,
    stored: Option<Stored>,
    /// OAuth mode: send Claude Code headers and shape request bodies.
    oauth: bool,
    /// Billing suffix pinned for this conversation's OAuth requests.
    suffix: Arc<Mutex<Option<Box<str>>>>,
    /// The model can see images.
    pub(crate) vision: bool,
}

fn retryable(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.as_u16() == 529 || status.is_server_error()
}

impl Client {
    /// Client for the API at `base` (`http://host:port`) authenticating with `key`.
    ///
    /// # Errors
    /// [`AgentError::BadUrl`] when `base` is not an `http` or `https` URL, [`AgentError::BadKey`]
    /// when `key` cannot be a header value, [`AgentError::Http`] when the HTTP client cannot be
    /// built.
    pub fn new(base: &str, key: &str) -> Result<Self, AgentError> {
        Self::build(base, key, is_oauth_token(key))
    }

    /// Client authenticating with an Anthropic OAuth token. Unlike [`Client::new`], OAuth mode
    /// is used even when the token does not carry the usual `sk-ant-oat` prefix.
    ///
    /// # Errors
    /// The same as [`Client::new`].
    pub fn oauth(base: &str, token: &str) -> Result<Self, AgentError> {
        Self::build(base, token, true)
    }

    fn build(base: &str, key: &str, oauth: bool) -> Result<Self, AgentError> {
        let url = format!("{}/v1/messages", base.trim_end_matches('/'));
        let parsed = Url::parse(&url)
            .ok()
            .filter(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some())
            .ok_or_else(|| AgentError::BadUrl(base.into()))?;
        let mut key = HeaderValue::from_str(key).map_err(|_| AgentError::BadKey)?;
        key.set_sensitive(true);
        // Redirects are refused: reqwest would forward the custom `x-api-key` header to any host.
        let mut http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(300))
            .user_agent(concat!("qwea-agent/", env!("CARGO_PKG_VERSION")));
        if is_loopback(&parsed) {
            // A configured HTTP proxy must not swallow requests to a local router.
            http = http.no_proxy();
        }
        Ok(Self {
            http: http.build()?,
            url: url.into(),
            key,
            stored: None,
            oauth,
            suffix: Arc::new(Mutex::new(None)),
            vision: true,
        })
    }

    /// Use a rotating Claude subscription at its official origin.
    /// # Errors
    /// HTTP client construction failed.
    pub fn stored_claude(c: OAuthCredential) -> Result<Self, AgentError> {
        let mut client = Self::build("https://api.anthropic.com", "", true)?;
        client.stored = Some(Stored::Claude(c));
        Ok(client)
    }
    /// Use a rotating ChatGPT subscription without a router.
    /// # Errors
    /// HTTP client construction failed.
    pub fn chatgpt(c: OAuthCredential<ChatGpt>, model: &str) -> Result<Self, AgentError> {
        let mut client = Self::build("https://chatgpt.com", "", false)?;
        client.stored = Some(Stored::ChatGpt(c, model.into()));
        Ok(client)
    }
    /// Whether this client talks to Anthropic with an OAuth token.
    #[must_use]
    pub fn is_oauth(&self) -> bool {
        self.oauth
    }

    fn token_str(&self) -> &str {
        self.key.to_str().unwrap_or_default()
    }

    /// A copy for a forked conversation, with its own pinned billing suffix.
    pub(crate) fn fork(&self) -> Self {
        let mut copy = self.clone();
        copy.suffix = Arc::new(Mutex::new(None));
        copy
    }

    /// Ask the server's model list about `model` (llama.cpp answers): whether it sees images,
    /// which is remembered, and its real context window. `None` when the server does not say,
    /// or does not answer soon.
    pub async fn probe(&mut self, model: &str) -> Option<u64> {
        if self.stored.is_some() {
            return None;
        }
        #[derive(Deserialize)]
        struct Models {
            data: Vec<Entry>,
        }
        #[derive(Deserialize)]
        struct Entry {
            id: String,
            #[serde(default)]
            aliases: Vec<String>,
            meta: Option<Meta>,
            architecture: Option<Architecture>,
        }
        #[derive(Deserialize)]
        struct Architecture {
            input_modalities: Vec<String>,
        }
        #[derive(Deserialize)]
        struct Meta {
            n_ctx: Option<u64>,
        }
        let mut request = self
            .http
            .get(self.url.strip_suffix("messages")?.to_owned() + "models")
            .timeout(Duration::from_secs(3));
        if self.oauth {
            let headers =
                oauth_headers(self.token_str(), false, DEFAULT_CLAUDE_CODE_VERSION).ok()?;
            request = request.headers(headers);
        } else {
            request = request.header("x-api-key", &self.key);
        }
        let body = request.send().await.ok()?.bytes().await.ok()?;
        let entry = serde_json::from_slice::<Models>(&body)
            .ok()?
            .data
            .into_iter()
            .find(|m| m.id == model || m.aliases.iter().any(|a| a == model))?;
        if let Some(a) = entry.architecture {
            self.vision = a.input_modalities.iter().any(|m| m == "image");
        }
        entry.meta?.n_ctx.filter(|&n| n > 0)
    }

    /// POST `body` and read the streamed answer. Connect errors, 429, 529 and 5xx are retried
    /// up to three times, only while no response byte has been read.
    pub(crate) async fn turn(&self, body: Bytes, sink: &Sink) -> Result<Turn, AgentError> {
        let body = if matches!(self.stored, Some(Stored::ChatGpt(..))) {
            Bytes::from(
                qwea_translate::messages_to_chat(&body)
                    .and_then(|chat| qwea_translate::chat_to_codex(&chat))
                    .map_err(|_| AgentError::Stream("unsupported ChatGPT request"))?,
            )
        } else if self.oauth {
            let suffix = {
                let mut pinned = self
                    .suffix
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if pinned.is_none() {
                    let suffix = billing_suffix(
                        &first_user_message_text(&body),
                        DEFAULT_CLAUDE_CODE_VERSION,
                    );
                    *pinned = Some(suffix.into_boxed_str());
                }
                pinned.as_deref().unwrap_or_default().to_owned()
            };
            Bytes::from(shape_oauth_request(
                &body,
                DEFAULT_CLAUDE_CODE_VERSION,
                Some(&suffix),
            )?)
        } else {
            body
        };
        let mut attempt = 0;
        loop {
            let sent = if let Some(Stored::ChatGpt(c, _)) = &self.stored {
                let access = c.access().await.map_err(|_| AgentError::BadKey)?;
                let request = qwea_oauth::chatgpt::request(&self.http, &access, body.clone())
                    .map_err(|_| AgentError::BadKey)?;
                self.http.execute(request).await
            } else if self.oauth {
                let stored;
                let token = if let Some(Stored::Claude(c)) = &self.stored {
                    stored = c.access_token().await.map_err(|_| AgentError::BadKey)?;
                    stored.expose_secret()
                } else {
                    self.token_str()
                };
                let mut headers = oauth_headers(token, true, DEFAULT_CLAUDE_CODE_VERSION)
                    .map_err(|_| AgentError::BadKey)?;
                headers.insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                );
                self.http
                    .post(&*self.url)
                    .headers(headers)
                    .body(body.clone())
                    .send()
                    .await
            } else {
                self.http
                    .post(&*self.url)
                    .header("x-api-key", &self.key)
                    .header("anthropic-version", "2023-06-01")
                    .header("content-type", "application/json")
                    .header("accept", "text/event-stream")
                    .body(body.clone())
                    .send()
                    .await
            };
            let (wait, reason) = match sent {
                Ok(resp) if resp.status().is_success() => {
                    if let Some(Stored::ChatGpt(_, model)) = &self.stored {
                        return codex_turn(resp, model, sink).await;
                    }
                    return stream_reader::read_turn(resp, sink, self.oauth).await;
                }
                Ok(resp) if retryable(resp.status()) && attempt < MAX_RETRIES => (
                    wait_for(resp.headers(), attempt),
                    format!("HTTP {}", resp.status().as_u16()),
                ),
                Ok(resp) if matches!(self.stored, Some(Stored::ChatGpt(..))) => {
                    return Err(AgentError::Api {
                        status: resp.status().as_u16(),
                        kind: "api_error".into(),
                        message: "subscription request failed".into(),
                    });
                }
                Ok(resp) => return Err(api_error(resp).await),
                Err(e) if e.is_connect() && attempt < MAX_RETRIES => {
                    (BACKOFF[attempt], AgentError::Http(e).to_string())
                }
                Err(e) => return Err(e.into()),
            };
            sink.emit(&AgentEvent::Retry {
                wait_secs: wait.as_secs(),
                reason: &reason,
            });
            tokio::time::sleep(wait).await;
            attempt += 1;
        }
    }
}

async fn codex_turn(mut resp: Response, model: &str, sink: &Sink) -> Result<Turn, AgentError> {
    let mut decoder = qwea_translate::CodexToChatStream::new(
        model,
        jiff::Timestamp::now().as_second().unsigned_abs(),
    );
    let mut messages = qwea_translate::ChatToMessagesStream::new();
    let mut reader = stream_reader::Reader::new(sink);
    let failed = |_| AgentError::Stream("invalid ChatGPT stream");
    while let Some(chunk) = resp.chunk().await? {
        let chat = decoder.push(&chunk).map_err(failed)?;
        reader.push(&messages.push(&chat))?;
    }
    decoder.finish().map_err(failed)?;
    reader.push(&messages.finish())?;
    reader.finish()
}
fn wait_for(headers: &HeaderMap, attempt: usize) -> Duration {
    qwea_wire::retry_after(headers).map_or(BACKOFF[attempt], |d| d.min(MAX_WAIT))
}

async fn api_error(mut resp: Response) -> AgentError {
    let status = resp.status();
    let mut body = Vec::new();
    // A failed read leaves a short body; the status alone still describes the error.
    while body.len() < MAX_ERROR_BODY {
        match resp.chunk().await {
            Ok(Some(c)) => body.extend_from_slice(&c),
            _ => break,
        }
    }
    body.truncate(MAX_ERROR_BODY);
    let (kind, message) = match ErrorBody::parse(&body) {
        Some(e) if !e.error_type.is_empty() => (e.error_type, e.message),
        _ => (
            "api_error".to_owned(),
            status.canonical_reason().unwrap_or("error").to_owned(),
        ),
    };
    AgentError::Api {
        status: status.as_u16(),
        kind: kind.into(),
        message: message.into(),
    }
}

#[cfg(test)]
mod test {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axum::Router;
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::response::{IntoResponse as _, Response};
    use axum::routing::post;

    use super::{Client, wait_for};
    use crate::content_block::ContentBlock;
    use crate::sink::Sink;

    const SSE: &str = "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n\
data: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":3}}\n\n\
data: {\"type\":\"message_stop\"}\n\n";

    async fn serve(first_status: StatusCode) -> (String, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let app = Router::new().route(
            "/v1/messages",
            post(move |headers: HeaderMap| async move {
                assert_eq!(headers["x-api-key"], "k");
                assert_eq!(headers["anthropic-version"], "2023-06-01");
                if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                    return (
                        first_status,
                        [(header::RETRY_AFTER, "0")],
                        r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#,
                    )
                        .into_response();
                }
                Response::builder()
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(axum::body::Body::from(SSE))
                    .expect("response")
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = l.local_addr().expect("addr");
        tokio::spawn(async move { axum::serve(l, app).await.expect("serve") });
        (format!("http://{addr}"), calls)
    }

    #[tokio::test]
    async fn retries_529_once_then_streams() {
        let (base, calls) = serve(StatusCode::from_u16(529).expect("status")).await;
        let client = Client::new(&base, "k").expect("client");
        let t = client.turn("{}".into(), &Sink::Null).await.expect("turn");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "one failed call, one retry"
        );
        assert_eq!(t.counts.output, 3);
        assert!(matches!(&t.message.content[..], [ContentBlock::Text { text }] if &**text == "ok"));
    }

    #[tokio::test]
    async fn client_errors_are_not_retried() {
        let (base, calls) = serve(StatusCode::UNAUTHORIZED).await;
        let client = Client::new(&base, "k").expect("client");
        let err = client
            .turn("{}".into(), &Sink::Null)
            .await
            .err()
            .expect("err");
        assert_eq!(err.to_string(), "overloaded_error (401): busy");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn wait_is_retry_after_capped_at_60s_else_backoff() {
        let mut h = HeaderMap::new();
        assert_eq!(wait_for(&h, 0), Duration::from_secs(2));
        assert_eq!(wait_for(&h, 1), Duration::from_secs(4));
        assert_eq!(wait_for(&h, 2), Duration::from_secs(8));
        h.insert("retry-after", "9999".parse().expect("value"));
        assert_eq!(wait_for(&h, 0), Duration::from_secs(60));
        h.insert("retry-after", "5".parse().expect("value"));
        assert_eq!(wait_for(&h, 2), Duration::from_secs(5));
    }

    #[tokio::test]
    async fn retry_emits_one_event_with_reason() {
        let (base, _) = serve(StatusCode::from_u16(529).expect("status")).await;
        let client = Client::new(&base, "k").expect("client");
        let log = Arc::new(Mutex::new(Vec::new()));
        client
            .turn("{}".into(), &Sink::Capture(log.clone()))
            .await
            .expect("turn");
        let log = log.lock().expect("lock");
        assert_eq!(
            *log,
            [
                "Retry { wait_secs: 0, reason: \"HTTP 529\" }",
                "TextDelta(\"ok\")"
            ]
        );
    }

    #[tokio::test]
    async fn cut_stream_is_not_retried() {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let app = Router::new().route(
            "/v1/messages",
            post(move || async move {
                seen.fetch_add(1, Ordering::SeqCst);
                Response::builder()
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(axum::body::Body::from(
                        SSE.replace("data: {\"type\":\"message_stop\"}\n\n", ""),
                    ))
                    .expect("response")
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = l.local_addr().expect("addr");
        tokio::spawn(async move { axum::serve(l, app).await.expect("serve") });
        let client = Client::new(&format!("http://{addr}"), "k").expect("client");
        let err = client
            .turn("{}".into(), &Sink::Null)
            .await
            .err()
            .expect("err");
        assert!(err.is_transient(), "{err}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn rejects_bad_url_and_key() {
        assert!(Client::new("ftp://x", "k").is_err());
        assert!(Client::new("nonsense", "k").is_err());
        assert!(Client::new("http://x", "bad\nkey").is_err());
        assert!(
            Client::new("http://x", "sk-ant-oat01-tok")
                .expect("oauth")
                .is_oauth()
        );
        assert!(!Client::new("http://x", "k").expect("key").is_oauth());
        assert!(
            Client::oauth("http://x", "plain")
                .expect("explicit oauth")
                .is_oauth()
        );
    }

    const OAUTH_SSE: &str = "event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n\
event: content_block_start\n\
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"mcp_read\",\"input\":{}}}\n\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"a\\\"}\"}}\n\n\
event: content_block_stop\n\
data: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":2}}\n\n\
event: message_stop\n\
data: {\"type\":\"message_stop\"}\n\n";

    #[tokio::test]
    async fn oauth_sends_claude_code_headers_shapes_body_pins_suffix_and_strips_mcp() {
        use qwea_oauth::anthropic::{CLAUDE_CODE_SYSTEM_PROMPT, billing_suffix};

        let seen: Arc<Mutex<Vec<(HeaderMap, serde_json::Value)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let record = seen.clone();
        let app = Router::new().route(
            "/v1/messages",
            post(move |headers: HeaderMap, body: String| {
                let record = record.clone();
                async move {
                    let value: serde_json::Value =
                        serde_json::from_str(&body).expect("request JSON");
                    record.lock().expect("lock").push((headers, value));
                    Response::builder()
                        .header(header::CONTENT_TYPE, "text/event-stream")
                        .body(axum::body::Body::from(OAUTH_SSE))
                        .expect("response")
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = l.local_addr().expect("addr");
        tokio::spawn(async move { axum::serve(l, app).await.expect("serve") });
        let client = Client::new(&format!("http://{addr}"), "sk-ant-oat01-secret").expect("client");

        let body = |first: &str| {
            serde_json::json!({
                "model": "claude-sonnet-5",
                "max_tokens": 16,
                "stream": true,
                "system": "be nice",
                "tools": [{"name": "read", "input_schema": {}}],
                "messages": [{"role": "user", "content": first}]
            })
            .to_string()
            .into_bytes()
        };
        let first = "first message text long enough";
        let turn = client
            .turn(body(first).into(), &Sink::Null)
            .await
            .expect("turn");
        let [ContentBlock::ToolUse { name, input, .. }] = &turn.message.content[..] else {
            panic!("blocks: {:?}", turn.message.content);
        };
        assert_eq!(&**name, "read");
        assert_eq!(input.get(), r#"{"path":"a"}"#);

        // A second request with different first-message text keeps the pinned suffix.
        client
            .turn(body("different message text").into(), &Sink::Null)
            .await
            .expect("second turn");
        client
            .fork()
            .turn(body("different message text").into(), &Sink::Null)
            .await
            .expect("forked turn");

        let seen = seen.lock().expect("lock");
        assert_eq!(seen.len(), 3);
        let (headers, value) = &seen[0];
        assert_eq!(headers["authorization"], "Bearer sk-ant-oat01-secret");
        assert!(headers.get("x-api-key").is_none());
        assert_eq!(headers["anthropic-version"], "2023-06-01");
        assert_eq!(headers["accept"], "text/event-stream");
        assert_eq!(
            headers["user-agent"],
            format!(
                "claude-cli/{} (external, cli)",
                qwea_oauth::anthropic::DEFAULT_CLAUDE_CODE_VERSION
            )
        );
        assert_eq!(headers["x-app"], "cli");
        let beta = headers["anthropic-beta"].to_str().expect("beta");
        for flag in qwea_oauth::anthropic::OAUTH_BETAS {
            assert!(beta.contains(flag), "{beta}");
        }
        let suffix = billing_suffix(first, qwea_oauth::anthropic::DEFAULT_CLAUDE_CODE_VERSION);
        let system = value["system"].as_array().expect("system");
        assert_eq!(system.len(), 3);
        assert_eq!(
            system[0]["text"],
            format!(
                "x-anthropic-billing-header: cc_version={}.{suffix}; cc_entrypoint=sdk-cli;",
                qwea_oauth::anthropic::DEFAULT_CLAUDE_CODE_VERSION
            )
        );
        assert_eq!(system[1]["text"], CLAUDE_CODE_SYSTEM_PROMPT);
        assert_eq!(system[2]["text"], "be nice");
        assert_eq!(value["tools"][0]["name"], "mcp_read");
        assert_eq!(seen[1].1["system"][0]["text"], system[0]["text"]);
        let version = qwea_oauth::anthropic::DEFAULT_CLAUDE_CODE_VERSION;
        let fork_suffix = billing_suffix("different message text", version);
        assert_eq!(
            seen[2].1["system"][0]["text"],
            qwea_oauth::anthropic::billing_header_text(version, &fork_suffix)
        );
    }
}

#[cfg(test)]
#[tokio::test]
async fn codex_stream_reaches_agent() {
    let response = axum::http::Response::new(reqwest::Body::from(
        r#"data: {"type":"response.created","response":{"id":"resp_1"}}

data: {"type":"response.output_text.delta","output_index":0,"delta":"hello"}

data: {"type":"response.completed","response":{"usage":{"input_tokens":5,"output_tokens":3,"input_tokens_details":{"cached_tokens":2}}}}

"#,
    ));
    let turn = codex_turn(response.into(), "chatgpt/gpt-5", &Sink::Null)
        .await
        .expect("turn");
    assert_eq!(turn.counts.output, 3);
}
