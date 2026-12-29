use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::State;
use axum::response::{IntoResponse as _, Response};
use bytes::Bytes;
use futures_util::StreamExt as _;
use http::Uri;
use http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use jiff::Timestamp;
use qwea_ledger::Backend;
use qwea_oauth::OAuthError;
use qwea_oauth::anthropic::{shape_oauth_request, strip_mcp_tool_names_json};
use qwea_pool::{AccountId, Lease, ModelKey, Outcome, Pick};
use qwea_translate::{TranslateError, chat_to_messages, chat_wants_usage, messages_to_chat};
use qwea_wire::{ChatProbe, Provider, RequestProbe, TokenCounts, force_include_usage};

use crate::accounting::{CLIENT_CLOSED, ClientGoneGuard, RecordTemplate, millis};
use crate::api_error::{Wire, api_error, client_headers, wire_error};
use crate::app::App;
use crate::cross::Cross;
use crate::tap_body::{BodyKind, TapBody};
use crate::upstream::{classify, is_retryable};

pub(crate) const MAX_REQUEST_BYTES: usize = 32 * 1024 * 1024;
const MAX_ERROR_BYTES: usize = 1024 * 1024;
/// Largest non-streaming provider body that is translated whole.
const MAX_CROSS_BYTES: usize = 8 * 1024 * 1024;
/// Model key of the endpoints that carry no model (`/v1/models`, unparsable `count_tokens`).
const NO_MODEL: &str = "*";

/// Result of the attempt loop.
enum Served {
    /// Upstream answered 2xx; nothing has been sent to the client yet.
    Ok {
        lease: Lease,
        account: Arc<str>,
        resp: reqwest::Response,
        attempts: u8,
        ttfb_ms: u64,
        /// Selected account uses OAuth: rewrite `mcp_` tool names in the response.
        oauth: bool,
    },
    /// Final non-2xx answer (upstream's or ours).
    Failed {
        response: Response,
        account: Option<Arc<str>>,
        status: StatusCode,
        attempts: u8,
        ttfb_ms: u64,
    },
}

impl Served {
    fn ours(wire: Wire, status: StatusCode, kind: &str, msg: &str, attempts: u8) -> Self {
        Self::Failed {
            response: wire_error(wire, status, kind, msg),
            account: None,
            status,
            attempts,
            ttfb_ms: 0,
        }
    }
}

async fn read_capped(resp: reqwest::Response, cap: usize) -> Bytes {
    let mut buf = Vec::new();
    let mut s = resp.bytes_stream();
    while let Some(Ok(chunk)) = s.next().await {
        let room = cap - buf.len();
        buf.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if buf.len() >= cap {
            break;
        }
    }
    Bytes::from(buf)
}

/// Why [`read_whole`] did not return the complete body.
#[derive(Clone, Copy)]
enum ReadFailure {
    TooLarge,
    Broken,
}

impl ReadFailure {
    fn message(self) -> &'static str {
        match self {
            Self::TooLarge => "upstream answer too large",
            Self::Broken => "upstream read failed",
        }
    }
}

/// The whole body, or what was read of it and why that is not all.
async fn read_whole(resp: reqwest::Response, cap: usize) -> (Bytes, Option<ReadFailure>) {
    let mut buf = Vec::new();
    let mut s = resp.bytes_stream();
    while let Some(next) = s.next().await {
        let Ok(chunk) = next else {
            return (Bytes::from(buf), Some(ReadFailure::Broken));
        };
        if buf.len() + chunk.len() > cap {
            return (Bytes::from(buf), Some(ReadFailure::TooLarge));
        }
        buf.extend_from_slice(&chunk);
    }
    (Bytes::from(buf), None)
}

/// Pick an account of `provider`, send, and fail over. Failover happens strictly before any byte
/// reaches the client: only a 2xx is returned as a live response. `wire` is the client's API
/// format, which shapes the errors the router makes itself. `pending`, when given, tracks the
/// account and attempt count for the caller's [`ClientGoneGuard`] row.
#[allow(clippy::too_many_arguments)] // one call per endpoint; a parameter struct adds nothing
async fn dispatch(
    app: &App,
    wire: Wire,
    method: &Method,
    path: &str,
    inbound: &HeaderMap,
    body: &Bytes,
    provider: Provider,
    cross: Option<Cross>,
    model: &ModelKey,
    session: Option<u64>,
    stream: bool,
    shape_oauth: bool,
    mut pending: Option<&mut RecordTemplate>,
) -> Served {
    let s = &app.s;
    let mut exclude: Vec<AccountId> = Vec::new();
    let mut attempts: u8 = 0;
    let mut waited = Duration::ZERO;
    loop {
        let now = Instant::now();
        let lease = match s.pool.pick(provider, model, session, &exclude, now) {
            Pick::Ready(l) => l,
            Pick::Empty | Pick::WaitUntil(_) if !exclude.is_empty() => {
                // Every remaining account already failed this request or is cooling down. An
                // excluded account may still be healthy (one 5xx), so ask again over all of them
                // before waiting (WaitUntil) or giving up (Empty).
                exclude.clear();
                continue;
            }
            // Accounts exist, but none of this provider's: a `claude-` model with only OpenAI
            // accounts, or the reverse on `/v1/chat/completions`.
            Pick::NoProvider => {
                let msg = if model.as_str() == NO_MODEL {
                    "no anthropic account configured".to_owned()
                } else {
                    format!("no account serves model {model}")
                };
                return Served::ours(
                    wire,
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    &msg,
                    attempts,
                );
            }
            Pick::Empty => {
                return Served::ours(
                    wire,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "api_error",
                    "no usable upstream accounts",
                    attempts,
                );
            }
            Pick::WaitUntil(t) => {
                let wait = t.saturating_duration_since(now);
                if waited + wait <= s.limits.queue_wait {
                    tokio::time::sleep(wait).await;
                    waited += wait;
                    exclude.clear();
                    continue;
                }
                let mut r = wire_error(
                    wire,
                    StatusCode::TOO_MANY_REQUESTS,
                    "rate_limit_error",
                    "all upstream accounts are rate limited",
                );
                if let Ok(v) = HeaderValue::from_str(&retry_after_secs(wait).to_string()) {
                    r.headers_mut().insert("retry-after", v);
                }
                return Served::Failed {
                    response: r,
                    account: None,
                    status: StatusCode::TOO_MANY_REQUESTS,
                    attempts,
                    ttfb_ms: 0,
                };
            }
        };
        attempts += 1;
        let last = attempts >= s.limits.max_attempts;
        let label = lease.account().clone();
        let Some(entry) = s.accounts.get(&label) else {
            // Unreachable: the pool is built from the same account list.
            return Served::ours(
                wire,
                StatusCode::INTERNAL_SERVER_ERROR,
                "api_error",
                "account key missing",
                attempts,
            );
        };
        if let Some(t) = pending.as_deref_mut() {
            t.account = entry.label.clone();
            t.attempts = attempts;
        }
        let resolved = match entry.auth.resolve().await {
            Ok(auth) => auth,
            Err(e) => {
                tracing::error!(account = %label, error = %e, "upstream OAuth credential failed");
                let permanent = matches!(&e, OAuthError::Status { status: 400..=403 });
                let outcome = if permanent {
                    Outcome::Invalid
                } else {
                    Outcome::ServerFault
                };
                lease.report(model, outcome, Instant::now(), Timestamp::now());
                if !last {
                    exclude.push(label);
                    continue;
                }
                let msg = if permanent {
                    "upstream account rejected"
                } else {
                    "upstream OAuth token refresh failed"
                };
                return Served::Failed {
                    response: wire_error(wire, StatusCode::BAD_GATEWAY, "api_error", msg),
                    account: Some(entry.label.clone()),
                    status: StatusCode::BAD_GATEWAY,
                    attempts,
                    ttfb_ms: 0,
                };
            }
        };
        let send_body = if entry.auth.is_oauth() && shape_oauth {
            let version = s.upstream.claude_code_version();
            let suffix = s.pinned_oauth_suffix(session, body, version);
            match shape_oauth_request(body, version, Some(&suffix)) {
                Ok(shaped) => Bytes::from(shaped),
                Err(e) => {
                    return Served::Failed {
                        response: wire_error(
                            wire,
                            StatusCode::BAD_REQUEST,
                            "invalid_request_error",
                            &format!("invalid request body: {e}"),
                        ),
                        account: Some(entry.label.clone()),
                        status: StatusCode::BAD_REQUEST,
                        attempts,
                        ttfb_ms: 0,
                    };
                }
            }
        } else {
            body.clone()
        };
        let sent = Instant::now();
        let resp = match s
            .upstream
            .send(
                provider,
                method.clone(),
                path,
                &resolved,
                inbound,
                send_body,
                stream,
            )
            .await
        {
            Ok(r) => r,
            // Connect timeouts are connect errors too, so this arm comes first.
            Err(e) if e.is_connect() => {
                tracing::warn!(account = %label, error = %e, "upstream connect failed");
                lease.report(
                    model,
                    Outcome::ServerFault,
                    Instant::now(),
                    Timestamp::now(),
                );
                if last {
                    return Served::ours(
                        wire,
                        StatusCode::BAD_GATEWAY,
                        "api_error",
                        "upstream unreachable",
                        attempts,
                    );
                }
                exclude.push(label);
                continue;
            }
            // The request was sent: upstream may still be generating and billing it, so another
            // account must not run it again, and a slow answer is no fault of the account.
            Err(e) if e.is_timeout() => {
                tracing::warn!(account = %label, error = %e, "upstream response timed out");
                return Served::Failed {
                    response: wire_error(
                        wire,
                        StatusCode::GATEWAY_TIMEOUT,
                        "timeout_error",
                        "upstream response timed out",
                    ),
                    account: Some(entry.label.clone()),
                    status: StatusCode::GATEWAY_TIMEOUT,
                    attempts,
                    ttfb_ms: 0,
                };
            }
            Err(e) => {
                tracing::warn!(account = %label, error = %e, "upstream request failed");
                lease.report(
                    model,
                    Outcome::ServerFault,
                    Instant::now(),
                    Timestamp::now(),
                );
                return Served::Failed {
                    response: wire_error(
                        wire,
                        StatusCode::BAD_GATEWAY,
                        "api_error",
                        "upstream request failed",
                    ),
                    account: Some(entry.label.clone()),
                    status: StatusCode::BAD_GATEWAY,
                    attempts,
                    ttfb_ms: 0,
                };
            }
        };
        let ttfb_ms = millis(sent.elapsed());
        let status = resp.status();
        if status.is_success() {
            // The body is relayed live, so 2xx is classified on headers alone.
            let outcome = classify(provider, status, resp.headers(), &[], Timestamp::now());
            lease.report(model, outcome, Instant::now(), Timestamp::now());
            return Served::Ok {
                lease,
                account: entry.label.clone(),
                resp,
                attempts,
                ttfb_ms,
                oauth: provider == Provider::Anthropic && entry.auth.is_oauth(),
            };
        }
        let headers = resp.headers().clone();
        let bytes = read_capped(resp, MAX_ERROR_BYTES).await;
        let outcome = classify(provider, status, &headers, &bytes, Timestamp::now());
        lease.report(model, outcome, Instant::now(), Timestamp::now());
        if is_retryable(&outcome) && !last {
            exclude.push(label);
            continue;
        }
        if outcome == Outcome::Invalid {
            // The pooled key was rejected, not the client's: passing the 401 through would
            // tell the client its own qwea key is bad.
            tracing::error!(account = %label, %status, "upstream rejected the account key");
            return Served::Failed {
                response: wire_error(
                    wire,
                    StatusCode::BAD_GATEWAY,
                    "api_error",
                    "upstream account rejected",
                ),
                account: Some(entry.label.clone()),
                status: StatusCode::BAD_GATEWAY,
                attempts,
                ttfb_ms,
            };
        }
        if provider == Provider::ChatGpt {
            return Served::Failed {
                response: wire_error(wire, status, "api_error", "subscription request failed"),
                account: Some(entry.label.clone()),
                status,
                attempts,
                ttfb_ms,
            };
        }
        let mut r = match cross {
            // The client expects its own envelope, whatever the provider's error looked like.
            Some(c) => Response::new(Body::from(c.error(status.as_u16(), &bytes))),
            None => Response::new(Body::from(bytes)),
        };
        *r.status_mut() = status;
        *r.headers_mut() = client_headers(&headers);
        if cross.is_some() {
            r.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
        }
        return Served::Failed {
            response: r,
            account: Some(entry.label.clone()),
            status,
            attempts,
            ttfb_ms,
        };
    }
}

/// Whole seconds for our own `retry-after`, rounded up so a client never retries early.
fn retry_after_secs(wait: Duration) -> u64 {
    (wait.as_secs() + u64::from(wait.subsec_nanos() > 0)).max(1)
}

/// The inbound path with its query (`/v1/models?limit=2`), forwarded verbatim. The router is not
/// nested, so this is the path the client sent.
fn path_and_query(uri: &Uri) -> &str {
    uri.path_and_query().map_or(uri.path(), |p| p.as_str())
}

/// The client's error envelope for a translation failure: its own request was wrong (`400`) or
/// the provider's answer could not be expressed in the client's API (`502`).
fn untranslatable(wire: Wire, e: &TranslateError) -> Response {
    match e {
        TranslateError::Upstream(_) => {
            tracing::warn!(error = %e, "upstream response could not be translated");
            wire_error(wire, StatusCode::BAD_GATEWAY, "api_error", &e.to_string())
        }
        _ => wire_error(
            wire,
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            &e.to_string(),
        ),
    }
}

/// Answer a non-stream cross-format request: read the provider's whole body, record usage from
/// it as received, then relay it translated. Usage is recorded even when the translation
/// fails, since the provider billed the request. A body over `MAX_CROSS_BYTES` answers `502`
/// "upstream answer too large", a read error `502` "upstream read failed"; usage is taken from
/// what was read (a cut JSON body rarely has any). A client that leaves while the body is read
/// is recorded as `CLIENT_CLOSED`, like on every other path.
async fn cross_json_answer(
    app: &App,
    wire: Wire,
    cross: Cross,
    resp: reqwest::Response,
    lease: Lease,
    mut t: RecordTemplate,
    oauth: bool,
) -> Response {
    let status = resp.status();
    let mut headers = client_headers(resp.headers());
    // The request is billed whether or not the client waits for the answer.
    t.status = CLIENT_CLOSED;
    let mut gone = ClientGoneGuard::new(t, app.s.accounting.clone());
    let (body, failure) = read_whole(resp, MAX_CROSS_BYTES).await;
    drop(lease);
    let bad_gateway = StatusCode::BAD_GATEWAY;
    let out = match failure {
        Some(f) => {
            tracing::warn!(reason = f.message(), "upstream answer not read");
            wire_error(wire, bad_gateway, "api_error", f.message())
        }
        None => {
            let rewritten = oauth
                .then(|| strip_mcp_tool_names_json(&body).ok())
                .flatten();
            let upstream = rewritten.as_deref().unwrap_or(&body);
            match cross.body(upstream) {
                Ok(b) => {
                    headers.insert(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    let mut r = Response::new(Body::from(b));
                    *r.status_mut() = status;
                    *r.headers_mut() = headers;
                    r
                }
                Err(e) => untranslatable(wire, &e),
            }
        }
    };
    if let Some(t) = gone.template.as_mut() {
        t.status = out.status().as_u16();
    }
    let (counts, model) = cross
        .upstream_usage(&body)
        .map_or((None, None), |m| (Some(m.counts), m.model));
    if let Some(t) = gone.template.take() {
        app.s.accounting.record(&t, counts, model.as_deref(), false);
    }
    out
}

fn request_id(h: &HeaderMap) -> Option<Arc<str>> {
    h.get("request-id")
        .or_else(|| h.get("x-request-id"))
        .and_then(|v| v.to_str().ok())
        .map(Arc::from)
}

pub(crate) fn unauthorized() -> Response {
    unauthorized_for(Wire::Messages)
}

fn unauthorized_for(wire: Wire) -> Response {
    wire_error(
        wire,
        StatusCode::UNAUTHORIZED,
        "authentication_error",
        "invalid or missing qwea API key",
    )
}

/// The request body, or the `413` answer in the endpoint's error format.
async fn read_body(wire: Wire, body: Body) -> Result<Bytes, Box<Response>> {
    axum::body::to_bytes(body, MAX_REQUEST_BYTES)
        .await
        .map_err(|_| {
            Box::new(wire_error(
                wire,
                StatusCode::PAYLOAD_TOO_LARGE,
                "request_too_large",
                "request body too large",
            ))
        })
}

/// One accepted request on a ledger-recorded endpoint, ready to be dispatched.
struct Call {
    wire: Wire,
    /// Provider whose accounts serve it.
    provider: Provider,
    client: Arc<str>,
    model: String,
    stream: bool,
    session: u64,
    /// Body to send upstream.
    body: Bytes,
    /// Remove the usage-only chunk of the response stream (Chat Completions only).
    strip_usage: bool,
    /// Client and provider speak different APIs: the body is already translated, the answer
    /// is translated back.
    cross: Option<Cross>,
}

/// Dispatch `call`, relay the answer and record the usage row.
async fn normalize_codex(
    resp: reqwest::Response,
    model: &str,
    stream: bool,
) -> Result<reqwest::Response, ()> {
    use qwea_translate::CodexToChatStream;
    let created = Timestamp::now().as_second().unsigned_abs();
    let mut chunks = resp.bytes_stream();
    let (body, mime) = if stream {
        let mut decoder = CodexToChatStream::new(model, created);
        let mapped = chunks
            .map(Some)
            .chain(futures_util::stream::once(async { None }))
            .map(move |part| match part {
                Some(Ok(bytes)) => decoder.push(&bytes).map_err(std::io::Error::other),
                Some(Err(e)) => Err(std::io::Error::other(e)),
                None => decoder
                    .finish()
                    .map(|()| Vec::new())
                    .map_err(std::io::Error::other),
            });
        (reqwest::Body::wrap_stream(mapped), "text/event-stream")
    } else {
        let mut decoder = CodexToChatStream::collecting(model, created);
        while let Some(chunk) = chunks.next().await {
            decoder.push(&chunk.map_err(|_| ())?).map_err(|_| ())?;
        }
        (
            reqwest::Body::from(decoder.into_json().map_err(|_| ())?),
            "application/json",
        )
    };
    let mut response = http::Response::new(body);
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    Ok(response.into())
}
async fn relay(app: App, uri: Uri, headers: HeaderMap, call: Call) -> Response {
    let Call {
        wire,
        provider,
        client,
        model: requested,
        stream,
        session,
        body,
        strip_usage,
        cross,
    } = call;
    let body = if provider == Provider::ChatGpt {
        match qwea_translate::chat_to_codex(&body) {
            Ok(b) => Bytes::from(b),
            Err(e) => return untranslatable(wire, &e),
        }
    } else {
        body
    };
    let model = ModelKey::new(&requested);
    let requested: Arc<str> = requested.as_str().into();
    let backend = match provider {
        Provider::Anthropic => Backend::Api,
        Provider::OpenAi => Backend::OpenAi,
        Provider::ChatGpt => Backend::ChatGpt,
    };
    let started = Instant::now();
    let ts_ms = RecordTemplate::now_ms();
    let template =
        |account: Arc<str>, status: u16, attempts: u8, ttfb_ms: u64, request_id| RecordTemplate {
            started,
            ts_ms,
            client: client.clone(),
            account,
            model: requested.clone(),
            status,
            stream,
            attempts,
            ttfb_ms,
            request_id,
            backend,
        };

    let mut gone = ClientGoneGuard::new(
        template("-".into(), CLIENT_CLOSED, 0, 0, None),
        app.s.accounting.clone(),
    );
    let served = dispatch(
        &app,
        wire,
        &Method::POST,
        match cross {
            Some(c) => c.path(),
            None => path_and_query(&uri),
        },
        &headers,
        &body,
        provider,
        cross,
        &model,
        Some(session),
        stream,
        provider == Provider::Anthropic,
        gone.template.as_mut(),
    )
    .await;
    gone.disarm();
    match served {
        Served::Failed {
            response,
            account,
            status,
            attempts,
            ttfb_ms,
        } => {
            let rid = request_id(response.headers());
            let t = template(
                account.unwrap_or_else(|| "-".into()),
                status.as_u16(),
                attempts,
                ttfb_ms,
                rid,
            );
            app.s
                .accounting
                .record(&t, Some(TokenCounts::default()), None, true);
            response
        }
        Served::Ok {
            lease,
            account,
            resp,
            attempts,
            ttfb_ms,
            oauth,
        } => {
            let status = resp.status();
            let resp = if provider == Provider::ChatGpt {
                let mut guard = ClientGoneGuard::new(
                    template(account.clone(), CLIENT_CLOSED, attempts, ttfb_ms, None),
                    app.s.accounting.clone(),
                );
                let result = normalize_codex(resp, &requested, stream).await;
                guard.disarm();
                match result {
                    Ok(r) => r,
                    Err(()) => {
                        app.s.accounting.record(
                            &template(account, 502, attempts, ttfb_ms, None),
                            None,
                            None,
                            false,
                        );
                        return wire_error(
                            wire,
                            StatusCode::BAD_GATEWAY,
                            "api_error",
                            "invalid subscription response",
                        );
                    }
                }
            } else {
                resp
            };
            let mut out_headers = client_headers(resp.headers());
            let rid = request_id(&out_headers);
            if stream {
                out_headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
            }
            let t = template(account, status.as_u16(), attempts, ttfb_ms, rid);
            let kind = match (provider, stream) {
                (Provider::Anthropic, true) => BodyKind::MessagesSse,
                (Provider::Anthropic, false) => BodyKind::MessagesJson,
                (Provider::OpenAi | Provider::ChatGpt, true) => BodyKind::ChatSse { strip_usage },
                (Provider::OpenAi | Provider::ChatGpt, false) => BodyKind::ChatJson,
            };
            if let Some(c) = cross.filter(|_| !stream) {
                return cross_json_answer(&app, wire, c, resp, lease, t, oauth).await;
            }
            let mut tap = TapBody::new(
                resp.bytes_stream(),
                app.drained(),
                kind,
                Some(lease),
                t,
                app.s.accounting.clone(),
            );
            if oauth {
                tap = tap.with_oauth_rewrite();
            }
            if let Some(c) = cross {
                tap = tap.with_translator(c.stream());
            }
            let mut r = Response::new(Body::from_stream(tap));
            *r.status_mut() = status;
            *r.headers_mut() = out_headers;
            r
        }
    }
}

/// `POST /v1/messages`.
pub(crate) async fn messages(
    State(app): State<App>,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let wire = Wire::Messages;
    let Some(client) = app.s.keys.authenticate(&headers) else {
        return unauthorized_for(wire);
    };
    let client = client.label.clone();
    let bytes = match read_body(wire, body).await {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let probe = match RequestProbe::parse(&bytes) {
        Ok(p) => p,
        Err(e) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                &e.to_string(),
            );
        }
    };
    // A non-`claude-` id with OpenAI accounts configured belongs to OpenAI: translate to Chat
    // Completions and the answer back. With none configured it goes to Anthropic as it did
    // before providers existed (compatible gateways with their own ids). The session key is
    // taken from the client's request, so one conversation keeps its account whichever
    // provider serves it.
    let (stream, session) = (probe.stream, probe.session_key());
    let model = probe.model;
    let (provider, cross, body) = if Provider::for_model(&model) == Provider::ChatGpt
        || (Provider::for_model(&model) == Provider::OpenAi && app.s.has_openai)
    {
        match messages_to_chat(&bytes) {
            Ok(b) => (
                Provider::for_model(&model),
                Some(Cross::ToMessages),
                Bytes::from(b),
            ),
            Err(e) => return untranslatable(wire, &e),
        }
    } else {
        (Provider::Anthropic, None, bytes)
    };
    let call = Call {
        wire,
        provider,
        cross,
        client,
        stream,
        session,
        model,
        body,
        strip_usage: false,
    };
    relay(app, uri, headers, call).await
}

/// `POST /v1/chat/completions`. A non-`claude-` model goes to the OpenAI accounts with the bytes
/// passed through; a streaming request that did not ask for usage gets
/// `stream_options.include_usage` injected so the ledger can price it, and the usage-only chunk
/// that answers is not relayed. A `claude-` model is translated to Messages and served by the
/// Anthropic accounts; nothing is injected or stripped there, the client's
/// `stream_options.include_usage` alone decides whether the translator sends a usage chunk.
pub(crate) async fn chat_completions(
    State(app): State<App>,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let wire = Wire::Chat;
    let Some(client) = app.s.keys.authenticate(&headers) else {
        return unauthorized_for(wire);
    };
    let client = client.label.clone();
    let bytes = match read_body(wire, body).await {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let probe = match ChatProbe::parse(&bytes) {
        Ok(p) => p,
        Err(e) => {
            return wire_error(
                wire,
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                &e.to_string(),
            );
        }
    };
    let (stream, wants_usage) = (probe.stream(), probe.wants_usage());
    let (model, session) = (probe.model.clone(), probe.session_key());
    drop(probe);
    let (provider, cross, body, strip_usage) = if Provider::for_model(&model) == Provider::ChatGpt {
        (Provider::ChatGpt, None, bytes, stream && !wants_usage)
    } else if Provider::for_model(&model) == Provider::OpenAi {
        // When the rewrite is impossible (upstream will reject the odd `stream_options` itself)
        // the body goes unchanged and the stream is relayed whole.
        let injected = (stream && !wants_usage)
            .then(|| force_include_usage(&bytes))
            .flatten();
        let strip_usage = injected.is_some();
        (
            Provider::OpenAi,
            None,
            injected.map_or(bytes, Bytes::from),
            strip_usage,
        )
    } else {
        // A `claude-` model: translate to Messages and the answer back. The usage chunk is the
        // client's choice here, not the router's, so nothing is injected or stripped.
        let wants_usage = chat_wants_usage(&bytes);
        let body = match chat_to_messages(&bytes) {
            Ok(b) => b,
            Err(e) => return untranslatable(wire, &e),
        };
        let created = u64::try_from(Timestamp::now().as_second()).unwrap_or_default();
        (
            Provider::Anthropic,
            Some(Cross::ToChat {
                wants_usage,
                created,
            }),
            Bytes::from(body),
            false,
        )
    };
    let call = Call {
        wire,
        provider,
        cross,
        client,
        model,
        stream,
        session,
        body,
        strip_usage,
    };
    relay(app, uri, headers, call).await
}

/// Shared by the endpoints that are forwarded without a ledger row.
async fn forward_simple(
    app: App,
    method: Method,
    uri: &Uri,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if app.s.keys.authenticate(&headers).is_none() {
        return unauthorized();
    }
    let Ok(bytes) = axum::body::to_bytes(body, MAX_REQUEST_BYTES).await else {
        return api_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request_too_large",
            "request body too large",
        );
    };
    if RequestProbe::parse(&bytes).is_ok_and(|p| p.model.starts_with("chatgpt/")) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "count_tokens unsupported for chatgpt",
        );
    }
    let (model, session) = RequestProbe::parse(&bytes).map_or_else(
        |_| (ModelKey::new(NO_MODEL), None),
        |p| (ModelKey::new(&p.model), Some(p.session_key())),
    );
    match dispatch(
        &app,
        Wire::Messages,
        &method,
        path_and_query(uri),
        &headers,
        &bytes,
        // Both endpoints exist only in the Anthropic API.
        Provider::Anthropic,
        None,
        &model,
        session,
        false,
        method == Method::POST,
        None,
    )
    .await
    {
        Served::Failed { response, .. } => response,
        Served::Ok { resp, .. } => {
            let status = resp.status();
            let h = client_headers(resp.headers());
            match resp.bytes().await {
                Ok(b) => {
                    let mut r = b.into_response();
                    *r.status_mut() = status;
                    *r.headers_mut() = h;
                    r
                }
                Err(_) => api_error(
                    StatusCode::BAD_GATEWAY,
                    "api_error",
                    "upstream body read failed",
                ),
            }
        }
    }
}

/// `POST /v1/messages/count_tokens`.
pub(crate) async fn count_tokens(
    State(app): State<App>,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Response {
    forward_simple(app, Method::POST, &uri, headers, body).await
}

/// `GET /v1/models`.
pub(crate) async fn models(State(app): State<App>, uri: Uri, headers: HeaderMap) -> Response {
    forward_simple(app, Method::GET, &uri, headers, Body::empty()).await
}

#[cfg(test)]
mod test {
    use std::time::Duration;

    use super::retry_after_secs;

    #[test]
    fn retry_after_rounds_up() {
        assert_eq!(retry_after_secs(Duration::from_millis(59_900)), 60);
        assert_eq!(retry_after_secs(Duration::from_secs(60)), 60);
        assert_eq!(retry_after_secs(Duration::ZERO), 1);
    }
}
