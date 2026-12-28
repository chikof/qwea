//! End-to-end tests of cross-format routing: `/v1/messages` clients served by OpenAI accounts and
//! `/v1/chat/completions` clients served by Anthropic accounts, against one in-process fake
//! upstream that speaks both provider APIs.
#![allow(clippy::unwrap_used, missing_docs)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::post;
use bytes::Bytes;
use futures_util::StreamExt as _;
use qwea_ledger::{FootprintTable, Ledger, PriceTable};
use qwea_router::{App, RouterConfig, auth, router};
use serde_json::{Value, json};

const OPENAI_JSON: &str = r#"{"id":"chatcmpl-1","object":"chat.completion","model":"gpt-4o-2024-08-06","choices":[{"index":0,"message":{"role":"assistant","content":"hi from openai"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1200,"completion_tokens":300,"total_tokens":1500,"prompt_tokens_details":{"cached_tokens":1000}}}"#;
const ANTHROPIC_JSON: &str = r#"{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5","content":[{"type":"text","text":"hi from claude"}],"stop_reason":"end_turn","usage":{"input_tokens":1000,"output_tokens":400}}"#;
const OPENAI_RATE: &str = r#"{"error":{"message":"Rate limit reached for gpt-4o","type":"tokens","param":null,"code":"rate_limit_exceeded"}}"#;
const ANTHROPIC_RATE: &str =
    r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#;
const OPENAI_BAD: &str = r#"{"error":{"message":"openai says no","type":"invalid_request_error","param":"messages","code":null}}"#;
const ANTHROPIC_BAD: &str =
    r#"{"type":"error","error":{"type":"invalid_request_error","message":"claude says no"}}"#;

#[derive(Clone, Copy)]
enum Mode {
    Ok,
    /// 429 with `retry-after`, so the account cools down.
    RateLimited,
    /// 400 with the provider's error body.
    BadRequest,
    /// 200 whose body arrives in two halves, 2 s apart.
    Slow,
    /// 200 with a body over the router's cross-format cap (non-stream only).
    Huge,
    /// Stream: starts, then ends cleanly without its terminator.
    Truncated,
    /// Stream (or body): starts, then the connection breaks.
    Broken,
}

/// First part of a body or stream, then (after `pause`) the rest or an error.
fn staged(
    first: String,
    rest: Result<String, ()>,
    pause: Duration,
    content_type: &'static str,
) -> Response {
    let s = futures_util::stream::iter([Ok(first), rest.map_err(|()| "cut")]).then(
        move |part| async move {
            if part.is_err() || pause > Duration::ZERO {
                tokio::time::sleep(pause).await;
            }
            part.map(Bytes::from).map_err(std::io::Error::other)
        },
    );
    reply(200, content_type, Body::from_stream(s))
}

struct Seen {
    path: &'static str,
    body: Bytes,
    headers: HeaderMap,
}

#[derive(Default)]
struct Fake {
    modes: Mutex<HashMap<String, Mode>>,
    hits: Mutex<HashMap<String, u32>>,
    seen: Mutex<Vec<Seen>>,
}

impl Fake {
    fn hits(&self, key: &str) -> u32 {
        self.hits.lock().unwrap().get(key).copied().unwrap_or(0)
    }
    fn total_hits(&self) -> u32 {
        self.hits.lock().unwrap().values().sum()
    }
    fn set(&self, key: &str, m: Mode) {
        self.modes.lock().unwrap().insert(key.to_owned(), m);
    }
    fn last(&self) -> (&'static str, Value, HeaderMap) {
        let seen = self.seen.lock().unwrap();
        let s = seen.last().unwrap();
        (
            s.path,
            serde_json::from_slice(&s.body).unwrap(),
            s.headers.clone(),
        )
    }
}

fn reply(status: u16, content_type: &'static str, body: impl Into<Body>) -> Response {
    let mut r = Response::new(body.into());
    *r.status_mut() = StatusCode::from_u16(status).unwrap();
    r.headers_mut()
        .insert("content-type", HeaderValue::from_static(content_type));
    r
}

/// `events` as a stream cut into 11 byte pieces, so events are split anywhere.
fn sse(events: &str) -> Response {
    let chunks: Vec<Result<Bytes, std::convert::Infallible>> = events
        .as_bytes()
        .chunks(11)
        .map(|c| Ok(Bytes::copy_from_slice(c)))
        .collect();
    reply(
        200,
        "text/event-stream",
        Body::from_stream(futures_util::stream::iter(chunks)),
    )
}

fn data(v: &Value) -> String {
    format!("data: {v}\n\n")
}

fn event(name: &str, v: &Value) -> String {
    format!("event: {name}\ndata: {v}\n\n")
}

/// The mode of the account that sent `headers` (key in `key_header`), after counting the hit.
fn enter(f: &Fake, headers: &HeaderMap, key: &str, path: &'static str, body: &Bytes) -> Mode {
    let key = match key {
        "authorization" => headers["authorization"]
            .to_str()
            .unwrap()
            .strip_prefix("Bearer ")
            .unwrap()
            .to_owned(),
        k => headers[k].to_str().unwrap().to_owned(),
    };
    *f.hits.lock().unwrap().entry(key.clone()).or_default() += 1;
    f.seen.lock().unwrap().push(Seen {
        path,
        body: body.clone(),
        headers: headers.clone(),
    });
    f.modes
        .lock()
        .unwrap()
        .get(&key)
        .copied()
        .unwrap_or(Mode::Ok)
}

async fn fake_chat(State(f): State<Arc<Fake>>, headers: HeaderMap, body: Bytes) -> Response {
    let mode = enter(&f, &headers, "authorization", "/v1/chat/completions", &body);
    let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    match mode {
        Mode::RateLimited => {
            let mut r = reply(429, "application/json", OPENAI_RATE);
            r.headers_mut()
                .insert("retry-after", HeaderValue::from_static("60"));
            return r;
        }
        Mode::BadRequest => return reply(400, "application/json", OPENAI_BAD),
        Mode::Ok | Mode::Slow | Mode::Huge | Mode::Truncated | Mode::Broken => {}
    }
    let streaming = req["stream"].as_bool() == Some(true);
    if !streaming {
        return match mode {
            Mode::Slow => {
                let (a, b) = OPENAI_JSON.split_at(40);
                staged(
                    a.into(),
                    Ok(b.into()),
                    Duration::from_secs(2),
                    "application/json",
                )
            }
            Mode::Huge => reply(200, "application/json", vec![b' '; 9 * 1024 * 1024]),
            Mode::Broken => staged(
                OPENAI_JSON[..40].into(),
                Err(()),
                Duration::ZERO,
                "application/json",
            ),
            _ => reply(200, "application/json", OPENAI_JSON),
        };
    }
    if matches!(mode, Mode::Truncated | Mode::Broken) {
        let first = data(&json!({
            "id": "c1", "object": "chat.completion.chunk", "model": "gpt-4o-2024-08-06",
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": "hi"},
                         "finish_reason": null}], "usage": null,
        }));
        let rest = if matches!(mode, Mode::Broken) {
            Err(())
        } else {
            Ok(String::new())
        };
        return staged(first, rest, Duration::ZERO, "text/event-stream");
    }
    let chunk = |delta: Value, finish: Value| {
        data(&json!({
            "id": "c1", "object": "chat.completion.chunk", "model": "gpt-4o-2024-08-06",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}], "usage": null,
        }))
    };
    let mut out = String::new();
    if req.get("tools").is_some() {
        out += &chunk(
            json!({"role": "assistant", "content": null, "tool_calls": [
                {"index": 0, "id": "call_1", "type": "function",
                 "function": {"name": "get_weather", "arguments": ""}}]}),
            Value::Null,
        );
        for part in ["{\"city\":", "\"Paris\"}"] {
            out += &chunk(
                json!({"tool_calls": [{"index": 0, "function": {"arguments": part}}]}),
                Value::Null,
            );
        }
        out += &chunk(json!({}), json!("tool_calls"));
    } else {
        out += &chunk(json!({"role": "assistant", "content": "hi"}), Value::Null);
        out += &chunk(json!({}), json!("stop"));
    }
    // Like OpenAI: the usage chunk exists only when `include_usage` was set.
    if req["stream_options"]["include_usage"].as_bool() == Some(true) {
        out += &data(&json!({
            "id": "c1", "object": "chat.completion.chunk", "model": "gpt-4o-2024-08-06",
            "choices": [],
            "usage": {"prompt_tokens": 1200, "completion_tokens": 42, "total_tokens": 1242,
                      "prompt_tokens_details": {"cached_tokens": 1000}},
        }));
    }
    out += "data: [DONE]\n\n";
    sse(&out)
}

async fn fake_messages(State(f): State<Arc<Fake>>, headers: HeaderMap, body: Bytes) -> Response {
    let mode = enter(&f, &headers, "x-api-key", "/v1/messages", &body);
    let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    match mode {
        Mode::RateLimited => {
            let mut r = reply(429, "application/json", ANTHROPIC_RATE);
            r.headers_mut()
                .insert("retry-after", HeaderValue::from_static("60"));
            return r;
        }
        Mode::BadRequest => return reply(400, "application/json", ANTHROPIC_BAD),
        Mode::Ok | Mode::Slow | Mode::Huge | Mode::Truncated | Mode::Broken => {}
    }
    let streaming = req["stream"].as_bool() == Some(true);
    if !streaming {
        return match mode {
            Mode::Slow => {
                let (a, b) = ANTHROPIC_JSON.split_at(40);
                staged(
                    a.into(),
                    Ok(b.into()),
                    Duration::from_secs(2),
                    "application/json",
                )
            }
            Mode::Huge => reply(200, "application/json", vec![b' '; 9 * 1024 * 1024]),
            Mode::Broken => staged(
                ANTHROPIC_JSON[..40].into(),
                Err(()),
                Duration::ZERO,
                "application/json",
            ),
            _ => reply(200, "application/json", ANTHROPIC_JSON),
        };
    }
    if matches!(mode, Mode::Truncated | Mode::Broken) {
        let mut first = event(
            "message_start",
            &json!({"type": "message_start", "message": {
                "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-sonnet-5",
                "content": [], "stop_reason": null,
                "usage": {"input_tokens": 25, "cache_read_input_tokens": 100, "output_tokens": 1}}}),
        );
        first += &event(
            "content_block_start",
            &json!({"type": "content_block_start", "index": 0,
                    "content_block": {"type": "text", "text": ""}}),
        );
        let rest = if matches!(mode, Mode::Broken) {
            Err(())
        } else {
            Ok(String::new())
        };
        return staged(first, rest, Duration::ZERO, "text/event-stream");
    }
    let mut out = event(
        "message_start",
        &json!({"type": "message_start", "message": {
            "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-sonnet-5",
            "content": [], "stop_reason": null,
            "usage": {"input_tokens": 25, "cache_read_input_tokens": 100, "output_tokens": 1}}}),
    );
    let stop = if req.get("tools").is_some() {
        out += &event(
            "content_block_start",
            &json!({"type": "content_block_start", "index": 0, "content_block": {
                "type": "tool_use", "id": "toolu_1", "name": "get_weather", "input": {}}}),
        );
        for part in ["{\"city\":", "\"Paris\"}"] {
            out += &event(
                "content_block_delta",
                &json!({"type": "content_block_delta", "index": 0,
                        "delta": {"type": "input_json_delta", "partial_json": part}}),
            );
        }
        "tool_use"
    } else {
        out += &event(
            "content_block_start",
            &json!({"type": "content_block_start", "index": 0,
                    "content_block": {"type": "text", "text": ""}}),
        );
        out += &event(
            "content_block_delta",
            &json!({"type": "content_block_delta", "index": 0,
                    "delta": {"type": "text_delta", "text": "hi"}}),
        );
        "end_turn"
    };
    out += &event(
        "content_block_stop",
        &json!({"type": "content_block_stop", "index": 0}),
    );
    out += &event(
        "message_delta",
        &json!({"type": "message_delta", "delta": {"stop_reason": stop},
                "usage": {"output_tokens": 42}}),
    );
    out += &event("message_stop", &json!({"type": "message_stop"}));
    sse(&out)
}

#[derive(Debug)]
struct Row {
    account: String,
    status: i64,
    stream: bool,
    attempts: i64,
    input: i64,
    cache_read: i64,
    output: i64,
    cost_nusd: i64,
    priced: bool,
    backend: String,
}

struct Harness {
    base: String,
    fake: Arc<Fake>,
    db: PathBuf,
    http: reqwest::Client,
    user_key: String,
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.db.parent().unwrap());
    }
}

static COUNTER: AtomicU32 = AtomicU32::new(0);

async fn serve_on_loopback(app: Router) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://{addr}")
}

/// A label starting `o-` is an OpenAI account, anything else an Anthropic one.
async fn start(accounts: &[&str]) -> Harness {
    let fake = Arc::new(Fake::default());
    let url = serve_on_loopback(
        Router::new()
            .route("/v1/chat/completions", post(fake_chat))
            .route("/v1/messages", post(fake_messages))
            .with_state(fake.clone()),
    )
    .await;
    let (user_key, user_hash) = auth::generate();
    let mut toml = format!(
        "[server]\nqueue_wait_secs = 1\n[upstream]\nanthropic_base_url = \"{url}\"\nopenai_base_url = \"{url}\"\n\
         [[client_key]]\nlabel = \"user\"\nsha256 = \"{user_hash}\"\n"
    );
    for a in accounts {
        let provider = if a.starts_with("o-") {
            "openai"
        } else {
            "anthropic"
        };
        toml.push_str(&format!(
            "[[account]]\nlabel = \"{a}\"\nprovider = \"{provider}\"\napi_key = \"key-{a}\"\n"
        ));
    }
    let cfg: RouterConfig = toml::from_str(&toml).unwrap();
    let dir = std::env::temp_dir().join(format!(
        "qwea-cross-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let db = dir.join("ledger.db");
    let (ledger, writer) = Ledger::open(&db).unwrap();
    std::thread::spawn(move || writer.run());
    let app = App::new(
        &cfg,
        ledger,
        PriceTable::load(PriceTable::EMBEDDED, None).unwrap(),
        FootprintTable::load(FootprintTable::EMBEDDED, None).unwrap(),
    )
    .unwrap();
    let base = serve_on_loopback(router(app)).await;
    Harness {
        base,
        fake,
        db,
        http: reqwest::Client::builder().no_proxy().build().unwrap(),
        user_key,
    }
}

const WEATHER_SCHEMA: &str = r#"{"type":"object","properties":{"city":{"type":"string"}}}"#;

impl Harness {
    /// Anthropic Messages client.
    async fn messages(&self, body: &str) -> reqwest::Response {
        self.http
            .post(format!("{}/v1/messages", self.base))
            .header("x-api-key", &self.user_key)
            .header("content-type", "application/json")
            .body(body.to_owned())
            .send()
            .await
            .unwrap()
    }

    /// OpenAI Chat Completions client.
    async fn chat(&self, body: &str) -> reqwest::Response {
        self.http
            .post(format!("{}/v1/chat/completions", self.base))
            .header("authorization", format!("Bearer {}", self.user_key))
            .header("content-type", "application/json")
            .body(body.to_owned())
            .send()
            .await
            .unwrap()
    }

    async fn rows(&self, n: usize) -> Vec<Row> {
        for _ in 0..100 {
            if let Ok(conn) = rusqlite::Connection::open_with_flags(
                &self.db,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            ) {
                let mut st = conn
                    .prepare(
                        "SELECT account, status, stream, attempts, input_tokens, cache_read, \
                         output_tokens, cost_nusd, priced, backend FROM usage ORDER BY rowid",
                    )
                    .unwrap();
                let rows: Vec<Row> = st
                    .query_map([], |r| {
                        Ok(Row {
                            account: r.get(0)?,
                            status: r.get(1)?,
                            stream: r.get(2)?,
                            attempts: r.get(3)?,
                            input: r.get(4)?,
                            cache_read: r.get(5)?,
                            output: r.get(6)?,
                            cost_nusd: r.get(7)?,
                            priced: r.get(8)?,
                            backend: r.get(9)?,
                        })
                    })
                    .unwrap()
                    .map(Result::unwrap)
                    .collect();
                if rows.len() >= n {
                    return rows;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("ledger never reached {n} rows");
    }
}

fn messages_body(model: &str, extra: &str) -> String {
    format!(
        r#"{{"model":"{model}","max_tokens":100,"messages":[{{"role":"user","content":"hi"}}]{extra}}}"#
    )
}

fn messages_tool_body(model: &str) -> String {
    messages_body(
        model,
        &format!(
            r#","stream":true,"tools":[{{"name":"get_weather","description":"d","input_schema":{WEATHER_SCHEMA}}}]"#
        ),
    )
}

fn chat_body(model: &str, extra: &str) -> String {
    format!(r#"{{"model":"{model}","messages":[{{"role":"user","content":"hi"}}]{extra}}}"#)
}

fn chat_tool_body(model: &str, extra: &str) -> String {
    chat_body(
        model,
        &format!(
            r#","stream":true{extra},"tools":[{{"type":"function","function":{{"name":"get_weather","parameters":{WEATHER_SCHEMA}}}}}]"#
        ),
    )
}

/// JSON payloads of the `data:` lines of an SSE body, `[DONE]` left out.
fn payloads(body: &str) -> Vec<Value> {
    body.split("\n\n")
        .filter_map(|e| {
            e.lines()
                .find_map(|l| l.strip_prefix("data: "))
                .filter(|d| *d != "[DONE]")
                .map(|d| serde_json::from_str(d).unwrap())
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_messages_client_non_stream_text_through_openai() {
    let h = start(&["o-a"]).await;
    let r = h.messages(&messages_body("gpt-4o", "")).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "application/json");
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["type"], "message");
    assert_eq!(v["role"], "assistant");
    assert_eq!(v["model"], "gpt-4o-2024-08-06");
    assert_eq!(
        v["content"],
        json!([{"type": "text", "text": "hi from openai"}])
    );
    assert_eq!(v["stop_reason"], "end_turn");

    let (path, sent, headers) = h.fake.last();
    assert_eq!(path, "/v1/chat/completions");
    assert_eq!(headers["authorization"], "Bearer key-o-a");
    assert!(headers.get("x-api-key").is_none());
    assert_eq!(sent["model"], "gpt-4o");
    assert_eq!(sent["max_completion_tokens"], 100);
    assert_eq!(sent["messages"], json!([{"role": "user", "content": "hi"}]));

    // Usage is read from the OpenAI body: 200 uncached + 1000 cached in, 300 out.
    let rows = h.rows(1).await;
    let row = &rows[0];
    assert_eq!(
        (
            row.account.as_str(),
            row.status,
            row.stream,
            row.attempts,
            row.backend.as_str()
        ),
        ("o-a", 200, false, 1, "openai")
    );
    assert_eq!((row.input, row.cache_read, row.output), (200, 1000, 300));
    // gpt-4o: 200 in at $2.50 + 1000 cached at $1.25 + 300 out at $10 per MTok.
    assert_eq!(row.cost_nusd, 4_750_000);
    assert!(row.priced);
}

#[tokio::test(flavor = "multi_thread")]
async fn b_messages_client_stream_with_tool_call_through_openai() {
    let h = start(&["o-a"]).await;
    let r = h.messages(&messages_tool_body("gpt-4o")).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["x-accel-buffering"], "no");
    let body = r.text().await.unwrap();
    assert!(body.starts_with("event: message_start\n"), "{body}");
    let events = payloads(&body);
    let kinds: Vec<&str> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(kinds.first(), Some(&"message_start"));
    assert_eq!(kinds.last(), Some(&"message_stop"));
    assert!(!kinds.contains(&"error"), "{body}");

    let start = events
        .iter()
        .find(|e| e["type"] == "content_block_start")
        .unwrap();
    assert_eq!(start["content_block"]["type"], "tool_use");
    assert_eq!(start["content_block"]["id"], "call_1");
    assert_eq!(start["content_block"]["name"], "get_weather");
    let args: String = events
        .iter()
        .filter(|e| e["delta"]["type"] == "input_json_delta")
        .map(|e| e["delta"]["partial_json"].as_str().unwrap())
        .collect();
    assert_eq!(
        serde_json::from_str::<Value>(&args).unwrap(),
        json!({"city": "Paris"}),
        "tool input is rebuilt from the fragments"
    );
    let delta = events
        .iter()
        .find(|e| e["type"] == "message_delta")
        .unwrap();
    assert_eq!(delta["delta"]["stop_reason"], "tool_use");

    // The request that left the router asked OpenAI for the usage chunk.
    let (path, sent, _) = h.fake.last();
    assert_eq!(path, "/v1/chat/completions");
    assert_eq!(sent["stream"], true);
    assert_eq!(sent["stream_options"], json!({"include_usage": true}));
    assert_eq!(sent["tools"][0]["function"]["name"], "get_weather");

    let rows = h.rows(1).await;
    let row = &rows[0];
    assert!(row.stream);
    assert_eq!((row.status, row.backend.as_str()), (200, "openai"));
    assert_eq!((row.input, row.cache_read, row.output), (200, 1000, 42));
    // 200 in at $2.50 + 1000 cached at $1.25 + 42 out at $10 per MTok.
    assert_eq!(row.cost_nusd, 2_170_000);
    assert!(row.priced);
}

#[tokio::test(flavor = "multi_thread")]
async fn c_chat_client_non_stream_text_through_anthropic() {
    let h = start(&["a"]).await;
    let r = h.chat(&chat_body("claude-sonnet-5", "")).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "application/json");
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["object"], "chat.completion");
    assert_eq!(v["model"], "claude-sonnet-5");
    assert!(v["created"].as_u64().unwrap() > 1_700_000_000);
    assert_eq!(v["choices"][0]["message"]["content"], "hi from claude");
    assert_eq!(v["choices"][0]["finish_reason"], "stop");
    assert_eq!(v["usage"]["prompt_tokens"], 1000);
    assert_eq!(v["usage"]["completion_tokens"], 400);

    let (path, sent, headers) = h.fake.last();
    assert_eq!(path, "/v1/messages");
    assert_eq!(headers["x-api-key"], "key-a");
    assert_eq!(headers["anthropic-version"], "2023-06-01");
    assert!(headers.get("authorization").is_none());
    assert_eq!(sent["model"], "claude-sonnet-5");
    assert_eq!(
        sent["max_tokens"], 4096,
        "Anthropic requires max_tokens, the translator defaults it"
    );
    assert_eq!(sent["messages"], json!([{"role": "user", "content": "hi"}]));

    let rows = h.rows(1).await;
    let row = &rows[0];
    assert_eq!(
        (row.account.as_str(), row.status, row.backend.as_str()),
        ("a", 200, "api")
    );
    assert_eq!((row.input, row.output), (1000, 400));
    assert_eq!(row.cost_nusd, 6_000_000, "1000 in at $2 + 400 out at $10");
    assert!(row.priced);
}

async fn chat_stream_with_tool(usage: Option<bool>) -> (String, Harness) {
    let h = start(&["a"]).await;
    let extra = usage.map_or(String::new(), |u| {
        format!(r#","stream_options":{{"include_usage":{u}}}"#)
    });
    let r = h.chat(&chat_tool_body("claude-sonnet-5", &extra)).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["x-accel-buffering"], "no");
    let body = r.text().await.unwrap();
    assert!(body.ends_with("data: [DONE]\n\n"), "{body}");
    (body, h)
}

fn assert_chat_tool_stream(body: &str) {
    let chunks = payloads(body);
    assert!(chunks.iter().all(|c| c.get("error").is_none()), "{body}");
    assert_eq!(chunks[0]["choices"][0]["delta"]["role"], "assistant");
    let calls: Vec<&Value> = chunks
        .iter()
        .filter_map(|c| c["choices"][0]["delta"]["tool_calls"].get(0))
        .collect();
    assert_eq!(calls[0]["id"], "toolu_1");
    assert_eq!(calls[0]["function"]["name"], "get_weather");
    let args: String = calls
        .iter()
        .filter_map(|c| c["function"]["arguments"].as_str())
        .collect();
    assert_eq!(
        serde_json::from_str::<Value>(&args).unwrap(),
        json!({"city": "Paris"})
    );
    assert!(
        chunks
            .iter()
            .any(|c| c["choices"][0]["finish_reason"] == "tool_calls")
    );
}

fn usage_chunks(body: &str) -> Vec<Value> {
    payloads(body)
        .into_iter()
        .filter(|c| c["usage"].is_object() && c["choices"] == json!([]))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn d_chat_client_stream_tool_use_with_include_usage() {
    let (body, h) = chat_stream_with_tool(Some(true)).await;
    assert_chat_tool_stream(&body);
    let usage = usage_chunks(&body);
    assert_eq!(usage.len(), 1, "{body}");
    assert_eq!(usage[0]["usage"]["completion_tokens"], 42);
    assert_eq!(usage[0]["usage"]["prompt_tokens"], 125);

    // `stream_options` is the client's concern, not Anthropic's.
    let (path, sent, _) = h.fake.last();
    assert_eq!(path, "/v1/messages");
    assert_eq!(sent["stream"], true);
    assert!(sent.get("stream_options").is_none());
    assert_eq!(sent["tools"][0]["name"], "get_weather");

    let rows = h.rows(1).await;
    let row = &rows[0];
    assert!(row.stream);
    assert_eq!((row.status, row.backend.as_str()), (200, "api"));
    assert_eq!((row.input, row.cache_read, row.output), (25, 100, 42));
    // 25 in at $2 + 100 cached at $0.20 + 42 out at $10 per MTok.
    assert_eq!(row.cost_nusd, 490_000);
}

#[tokio::test(flavor = "multi_thread")]
async fn e_chat_client_stream_without_include_usage_gets_no_usage_chunk_but_is_priced() {
    for usage in [None, Some(false)] {
        let (body, h) = chat_stream_with_tool(usage).await;
        assert_chat_tool_stream(&body);
        assert!(usage_chunks(&body).is_empty(), "{body}");
        let rows = h.rows(1).await;
        assert_eq!(
            (rows[0].input, rows[0].cache_read, rows[0].output),
            (25, 100, 42),
            "usage is recorded from the Anthropic stream either way"
        );
        assert_eq!(rows[0].cost_nusd, 490_000);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn f_chat_client_plain_text_stream_through_anthropic() {
    let h = start(&["a"]).await;
    let r = h
        .chat(&chat_body("claude-sonnet-5", r#","stream":true"#))
        .await;
    let body = r.text().await.unwrap();
    let text: String = payloads(&body)
        .iter()
        .filter_map(|c| c["choices"][0]["delta"]["content"].as_str())
        .collect();
    assert_eq!(text, "hi");
    assert!(usage_chunks(&body).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn g_untranslatable_requests_are_400_in_the_clients_envelope_and_never_sent() {
    let h = start(&["o-a", "a"]).await;
    // Anthropic client, OpenAI model: `thinking` has no Chat Completions form.
    let r = h
        .messages(&messages_body(
            "gpt-4o",
            r#","thinking":{"type":"enabled","budget_tokens":2048}"#,
        ))
        .await;
    assert_eq!(r.status(), 400);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["type"], "error", "Anthropic envelope: {v}");
    assert_eq!(v["error"]["type"], "invalid_request_error");
    assert!(
        v["error"]["message"].as_str().unwrap().contains("thinking"),
        "{v}"
    );

    // OpenAI client, Claude model: `n > 1` has no Messages form.
    let r = h.chat(&chat_body("claude-sonnet-5", r#","n":2"#)).await;
    assert_eq!(r.status(), 400);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["error"]["type"], "invalid_request_error", "{v}");
    assert!(v.get("type").is_none(), "OpenAI envelope, not Anthropic's");
    assert!(v["error"]["message"].as_str().unwrap().contains('n'));

    // An unknown field is refused by name too.
    let r = h
        .chat(&chat_body("claude-sonnet-5", r#","made_up_field":1"#))
        .await;
    assert_eq!(r.status(), 400);
    let v: Value = r.json().await.unwrap();
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("made_up_field")
    );
    assert_eq!(h.fake.total_hits(), 0, "the upstream never saw them");
}

#[tokio::test(flavor = "multi_thread")]
async fn h_rate_limited_account_fails_over_in_both_directions() {
    let h = start(&["o-a", "o-b", "a", "b"]).await;
    h.fake.set("key-o-a", Mode::RateLimited);
    h.fake.set("key-a", Mode::RateLimited);

    let r = h.messages(&messages_body("gpt-4o", "")).await;
    assert_eq!(r.status(), 200);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["content"][0]["text"], "hi from openai");
    assert_eq!((h.fake.hits("key-o-a"), h.fake.hits("key-o-b")), (1, 1));

    let r = h.chat(&chat_body("claude-sonnet-5", "")).await;
    assert_eq!(r.status(), 200);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["choices"][0]["message"]["content"], "hi from claude");
    assert_eq!((h.fake.hits("key-a"), h.fake.hits("key-b")), (1, 1));

    let rows = h.rows(2).await;
    assert_eq!(
        (
            rows[0].account.as_str(),
            rows[0].attempts,
            rows[0].backend.as_str()
        ),
        ("o-b", 2, "openai")
    );
    assert_eq!(
        (
            rows[1].account.as_str(),
            rows[1].attempts,
            rows[1].backend.as_str()
        ),
        ("b", 2, "api")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn i_upstream_errors_arrive_in_the_clients_envelope() {
    let h = start(&["o-a", "a"]).await;
    h.fake.set("key-o-a", Mode::BadRequest);
    h.fake.set("key-a", Mode::BadRequest);

    let r = h.messages(&messages_body("gpt-4o", "")).await;
    assert_eq!(r.status(), 400);
    assert_eq!(r.headers()["content-type"], "application/json");
    let v: Value = r.json().await.unwrap();
    assert_eq!(
        v,
        json!({"type": "error", "error": {"type": "invalid_request_error", "message": "openai says no"}})
    );

    let r = h.chat(&chat_body("claude-sonnet-5", "")).await;
    assert_eq!(r.status(), 400);
    let v: Value = r.json().await.unwrap();
    assert_eq!(
        v,
        json!({"error": {"message": "claude says no", "type": "invalid_request_error",
                         "param": null, "code": "invalid_request_error"}})
    );
    assert_eq!((h.fake.hits("key-o-a"), h.fake.hits("key-a")), (1, 1));

    let rows = h.rows(2).await;
    assert_eq!(
        (rows[0].status, rows[0].backend.as_str(), rows[0].priced),
        (400, "openai", true)
    );
    assert_eq!((rows[1].status, rows[1].backend.as_str()), (400, "api"));
}

#[tokio::test(flavor = "multi_thread")]
async fn j_routing_rules_around_the_provider_split_hold() {
    // A `claude-` model on /v1/messages stays a byte passthrough to Anthropic accounts.
    let h = start(&["o-a", "a"]).await;
    let body = messages_body("claude-sonnet-5", "");
    let r = h.messages(&body).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.bytes().await.unwrap(), ANTHROPIC_JSON.as_bytes());
    assert_eq!(h.fake.last().0, "/v1/messages");

    // Only OpenAI accounts: no account serves a `claude-` model on either endpoint.
    let h = start(&["o-a"]).await;
    let r = h.chat(&chat_body("claude-sonnet-5", "")).await;
    assert_eq!(r.status(), 400);
    let v: Value = r.json().await.unwrap();
    assert_eq!(
        v["error"]["message"],
        "no account serves model claude-sonnet-5"
    );
    assert_eq!(h.fake.total_hits(), 0);

    // No OpenAI account: a non-`claude-` id on /v1/messages still goes to Anthropic untouched.
    let h = start(&["a"]).await;
    let r = h.messages(&messages_body("my-gateway-model", "")).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.bytes().await.unwrap(), ANTHROPIC_JSON.as_bytes());
    assert_eq!(h.fake.last().0, "/v1/messages");
}

#[tokio::test(flavor = "multi_thread")]
async fn k_client_leaving_while_the_body_is_read_is_recorded_as_499() {
    for (model, openai) in [("gpt-4o", true), ("claude-sonnet-5", false)] {
        let h = start(&["o-a", "a"]).await;
        h.fake
            .set(if openai { "key-o-a" } else { "key-a" }, Mode::Slow);
        let req = h
            .http
            .post(format!(
                "{}{}",
                h.base,
                if openai {
                    "/v1/messages"
                } else {
                    "/v1/chat/completions"
                }
            ))
            .header("x-api-key", &h.user_key)
            .header("content-type", "application/json")
            .timeout(Duration::from_millis(500))
            .body(if openai {
                messages_body(model, "")
            } else {
                chat_body(model, "")
            });
        assert!(req.send().await.is_err(), "the client gave up");
        let rows = h.rows(1).await;
        assert_eq!(rows[0].status, 499, "{model}");
        assert_eq!(rows[0].backend, if openai { "openai" } else { "api" });
        assert_eq!(rows[0].attempts, 1);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn l_over_cap_or_broken_non_stream_bodies_are_502_with_a_clear_message() {
    let h = start(&["o-a", "a"]).await;
    for (mode, want) in [
        (Mode::Huge, "upstream answer too large"),
        (Mode::Broken, "upstream read failed"),
    ] {
        h.fake.set("key-o-a", mode);
        h.fake.set("key-a", mode);
        let r = h.messages(&messages_body("gpt-4o", "")).await;
        assert_eq!(r.status(), 502);
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["type"], "error", "Anthropic envelope: {v}");
        assert_eq!(v["error"]["message"], want);
        let r = h.chat(&chat_body("claude-sonnet-5", "")).await;
        assert_eq!(r.status(), 502);
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["error"]["message"], want, "{v}");
    }
    let rows = h.rows(4).await;
    assert!(rows.iter().all(|r| r.status == 502 && !r.stream));
}

#[tokio::test(flavor = "multi_thread")]
async fn m_cut_streams_end_with_an_error_event_in_the_clients_format() {
    for mode in [Mode::Truncated, Mode::Broken] {
        let h = start(&["o-a", "a"]).await;
        h.fake.set("key-o-a", mode);
        h.fake.set("key-a", mode);

        // Messages client: the OpenAI stream stops before `finish_reason` and `[DONE]`.
        let r = h
            .messages(&messages_body("gpt-4o", r#","stream":true"#))
            .await;
        assert_eq!(r.status(), 200);
        let body = r.text().await.unwrap();
        let kinds: Vec<String> = payloads(&body)
            .iter()
            .map(|e| e["type"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(kinds.last().map(String::as_str), Some("error"), "{body}");
        assert!(body.contains("event: error\n"), "{body}");
        assert!(!kinds.contains(&"message_stop".to_owned()), "{body}");

        // Chat client: the Anthropic stream stops before `message_stop`.
        let r = h
            .chat(&chat_body("claude-sonnet-5", r#","stream":true"#))
            .await;
        assert_eq!(r.status(), 200);
        let body = r.text().await.unwrap();
        let chunks = payloads(&body);
        assert!(chunks.last().unwrap()["error"].is_object(), "{body}");
        assert!(body.ends_with("data: [DONE]\n\n"), "{body}");

        let rows = h.rows(2).await;
        assert!(
            rows.iter().all(|r| r.status == 502 && r.stream),
            "the ledger records the cut provider stream: {rows:?}"
        );
    }
}
