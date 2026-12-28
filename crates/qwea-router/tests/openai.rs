//! End-to-end tests of `/v1/chat/completions`: real router over loopback against an in-process
//! fake OpenAI upstream.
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
use qwea_ledger::{FootprintTable, Ledger, PriceTable};
use qwea_router::{App, RouterConfig, auth, router};
use serde_json::{Value, json};

const JSON_BODY: &str = r#"{"id":"chatcmpl-1","object":"chat.completion","model":"gpt-4o-2024-08-06","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1200,"completion_tokens":300,"total_tokens":1500,"prompt_tokens_details":{"cached_tokens":1000},"completion_tokens_details":{"reasoning_tokens":128}}}"#;
/// Content part of a stream, `\n\n` separated chunks without the usage chunk and `[DONE]`.
const SSE_CONTENT: &str = "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o-2024-08-06\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hi\"}}],\"usage\":null}\n\n\
data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o-2024-08-06\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":null}\n\n";
const SSE_USAGE: &str = "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o-2024-08-06\",\"choices\":[],\"usage\":{\"prompt_tokens\":1200,\"completion_tokens\":42,\"total_tokens\":1242,\"prompt_tokens_details\":{\"cached_tokens\":1000}}}\n\n";
const SSE_DONE: &str = "data: [DONE]\n\n";
const QUOTA: &str = r#"{"error":{"message":"You exceeded your current quota","type":"insufficient_quota","param":null,"code":"insufficient_quota"}}"#;
const RATE: &str = r#"{"error":{"message":"Rate limit reached for gpt-4o","type":"tokens","param":null,"code":"rate_limit_exceeded"}}"#;
const BAD_KEY: &str = r#"{"error":{"message":"Incorrect API key provided","type":"invalid_request_error","param":null,"code":"invalid_api_key"}}"#;

#[derive(Clone, Copy)]
enum Mode {
    Ok,
    /// 429 with `x-ratelimit-*` headers and no `retry-after`: the tokens bucket is empty for 6m.
    RateLimited,
    Quota,
    Unauthorized,
}

#[derive(Default)]
struct Fake {
    modes: Mutex<HashMap<String, Mode>>,
    hits: Mutex<HashMap<String, u32>>,
    /// Body and headers of every upstream request, in arrival order.
    seen: Mutex<Vec<(Bytes, HeaderMap)>>,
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
}

fn reply(status: u16, content_type: &'static str, body: impl Into<Body>) -> Response {
    let mut r = Response::new(body.into());
    *r.status_mut() = StatusCode::from_u16(status).unwrap();
    r.headers_mut()
        .insert("content-type", HeaderValue::from_static(content_type));
    r
}

async fn fake_chat(State(f): State<Arc<Fake>>, headers: HeaderMap, body: Bytes) -> Response {
    let key = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("")
        .to_owned();
    *f.hits.lock().unwrap().entry(key.clone()).or_default() += 1;
    f.seen.lock().unwrap().push((body.clone(), headers));
    let mode = f
        .modes
        .lock()
        .unwrap()
        .get(&key)
        .copied()
        .unwrap_or(Mode::Ok);
    let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let mut r = match mode {
        Mode::RateLimited => {
            let mut r = reply(429, "application/json", RATE);
            for (k, v) in [
                ("x-ratelimit-limit-requests", "500"),
                ("x-ratelimit-remaining-requests", "499"),
                ("x-ratelimit-reset-requests", "120ms"),
                ("x-ratelimit-limit-tokens", "30000"),
                ("x-ratelimit-remaining-tokens", "0"),
                ("x-ratelimit-reset-tokens", "6m0s"),
            ] {
                r.headers_mut().insert(k, HeaderValue::from_static(v));
            }
            return r;
        }
        Mode::Quota => return reply(429, "application/json", QUOTA),
        Mode::Unauthorized => return reply(401, "application/json", BAD_KEY),
        Mode::Ok if req["stream"].as_bool() == Some(true) => {
            // Like OpenAI: the usage chunk exists only when `include_usage` was set.
            let usage = req["stream_options"]["include_usage"].as_bool() == Some(true);
            let full = format!(
                "{SSE_CONTENT}{}{SSE_DONE}",
                if usage { SSE_USAGE } else { "" }
            );
            let chunks: Vec<Result<Bytes, std::convert::Infallible>> = full
                .as_bytes()
                .chunks(13)
                .map(|c| Ok(Bytes::copy_from_slice(c)))
                .collect();
            reply(
                200,
                "text/event-stream",
                Body::from_stream(futures_util::stream::iter(chunks)),
            )
        }
        Mode::Ok => reply(200, "application/json", JSON_BODY),
    };
    r.headers_mut()
        .insert("x-request-id", HeaderValue::from_static("req_fake"));
    r.headers_mut().insert(
        "x-ratelimit-remaining-requests",
        HeaderValue::from_static("498"),
    );
    r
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
    admin_key: String,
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

/// A label starting `o-` is an OpenAI account, anything else an Anthropic one (never reached:
/// the fake only serves the OpenAI path).
async fn start(accounts: &[&str]) -> Harness {
    start_with(accounts, "").await
}

/// `server` is spliced into the `[server]` table.
async fn start_with(accounts: &[&str], server: &str) -> Harness {
    let fake = Arc::new(Fake::default());
    let url = serve_on_loopback(
        Router::new()
            .route("/v1/chat/completions", post(fake_chat))
            .with_state(fake.clone()),
    )
    .await;
    let (user_key, user_hash) = auth::generate();
    let (admin_key, admin_hash) = auth::generate();
    let mut toml = format!(
        "[server]\nqueue_wait_secs = 1\n{server}\n[upstream]\nanthropic_base_url = \"{url}\"\nopenai_base_url = \"{url}\"\n\
         [[client_key]]\nlabel = \"user\"\nsha256 = \"{user_hash}\"\n\
         [[client_key]]\nlabel = \"root\"\nsha256 = \"{admin_hash}\"\nadmin = true\n"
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
        "qwea-openai-{}-{}",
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
        admin_key,
    }
}

impl Harness {
    fn chat(&self, model: &str, extra: &str) -> String {
        format!(r#"{{"model":"{model}","messages":[{{"role":"user","content":"hi"}}]{extra}}}"#)
    }

    /// OpenAI SDKs authenticate with `Authorization: Bearer`.
    async fn post(&self, body: String) -> reqwest::Response {
        self.http
            .post(format!("{}/v1/chat/completions", self.base))
            .header("authorization", format!("Bearer {}", self.user_key))
            .header("content-type", "application/json")
            .body(body)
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

    async fn account_health(&self, label: &str) -> Value {
        let s: Value = self
            .http
            .get(format!("{}/admin/status", self.base))
            .header("x-api-key", &self.admin_key)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        s["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["label"] == label)
            .unwrap()
            .clone()
    }

    /// Last request body the fake saw, parsed.
    fn last_upstream_json(&self) -> Value {
        let seen = self.fake.seen.lock().unwrap();
        serde_json::from_slice(&seen.last().unwrap().0).unwrap()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_non_stream_is_byte_identical_and_priced_as_openai() {
    let h = start(&["o-a"]).await;
    let body = h.chat("gpt-4o", "");
    let r = h.post(body.clone()).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["x-request-id"], "req_fake");
    assert!(
        r.headers()
            .keys()
            .all(|k| !k.as_str().starts_with("x-ratelimit")),
        "account limits are not the client's"
    );
    assert_eq!(r.bytes().await.unwrap(), JSON_BODY.as_bytes());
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
    // Sent as is, with the pooled key and not the client's.
    let (sent, headers) = h.fake.seen.lock().unwrap()[0].clone();
    assert_eq!(sent, body.as_bytes());
    assert_eq!(headers["authorization"], "Bearer key-o-a");
    assert!(headers.get("x-api-key").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn b_stream_the_client_asked_usage_for_is_relayed_untouched() {
    let h = start(&["o-a"]).await;
    let body = h.chat(
        "gpt-4o",
        r#","stream":true,"stream_options":{"include_usage":true}"#,
    );
    let r = h.post(body.clone()).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["x-accel-buffering"], "no");
    assert_eq!(
        r.bytes().await.unwrap(),
        format!("{SSE_CONTENT}{SSE_USAGE}{SSE_DONE}").as_bytes()
    );
    assert_eq!(
        h.fake.seen.lock().unwrap()[0].0,
        body.as_bytes(),
        "a body that already asks for usage is not rewritten"
    );
    let row = &h.rows(1).await[0];
    assert!(row.stream);
    assert_eq!((row.input, row.cache_read, row.output), (200, 1000, 42));
    // 200 in at $2.50 + 1000 cached at $1.25 + 42 out at $10 per MTok.
    assert_eq!(row.cost_nusd, 2_170_000);
    assert_eq!(row.status, 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn c_injected_usage_is_recorded_but_its_chunk_is_not_relayed() {
    let h = start(&["o-a"]).await;
    let body = r#"{ "model": "gpt-4o", "stream": true, "temperature": 0.5e0, "messages": [{"role":"user","content":"h\u00e9"}] }"#;
    let r = h.post(body.to_owned()).await;
    assert_eq!(r.status(), 200);
    assert_eq!(
        r.bytes().await.unwrap(),
        format!("{SSE_CONTENT}{SSE_DONE}").as_bytes(),
        "everything but the usage chunk is byte-identical"
    );
    let sent = h.last_upstream_json();
    assert_eq!(sent["stream_options"], json!({"include_usage": true}));
    assert_eq!(sent["model"], "gpt-4o");
    assert_eq!(sent["messages"][0]["content"], "hé");
    let raw = String::from_utf8(h.fake.seen.lock().unwrap()[0].0.to_vec()).unwrap();
    assert!(
        raw.contains("0.5e0"),
        "other members keep their text: {raw}"
    );
    let row = &h.rows(1).await[0];
    assert_eq!((row.input, row.cache_read, row.output), (200, 1000, 42));
    assert_eq!((row.cost_nusd, row.status), (2_170_000, 200));
}

#[tokio::test(flavor = "multi_thread")]
async fn c2_explicit_false_include_usage_is_overridden_and_still_stripped() {
    let h = start(&["o-a"]).await;
    let body = h.chat(
        "gpt-4o",
        r#","stream":true,"stream_options":{"include_usage":false}"#,
    );
    let r = h.post(body).await;
    assert_eq!(
        r.bytes().await.unwrap(),
        format!("{SSE_CONTENT}{SSE_DONE}").as_bytes()
    );
    assert_eq!(
        h.last_upstream_json()["stream_options"],
        json!({"include_usage": true})
    );
    assert_eq!(h.rows(1).await[0].output, 42);
}

#[tokio::test(flavor = "multi_thread")]
async fn d_rate_limit_with_openai_headers_fails_over() {
    let h = start(&["o-a", "o-b"]).await;
    h.fake.set("key-o-a", Mode::RateLimited);
    let r = h.post(h.chat("gpt-4o", "")).await;
    assert_eq!(r.status(), 200);
    r.bytes().await.unwrap();
    let rows = h.rows(1).await;
    assert_eq!((rows[0].account.as_str(), rows[0].attempts), ("o-b", 2));
    assert_eq!((h.fake.hits("key-o-a"), h.fake.hits("key-o-b")), (1, 1));
    let r = h.post(h.chat("gpt-4o", r#","user":"other""#)).await;
    assert_eq!(r.status(), 200);
    r.bytes().await.unwrap();
    assert_eq!(h.fake.hits("key-o-a"), 1, "o-a cools down for the 6m reset");
    assert_eq!(h.fake.hits("key-o-b"), 2);
    let a = h.account_health("o-a").await;
    assert_eq!(
        a["health"], "active",
        "a rate limit never takes the account out"
    );
    let cooldown = a["models"][0]["cooldown_secs"].as_u64().unwrap();
    assert!(
        (300..=360).contains(&cooldown),
        "cooldown from x-ratelimit-reset-tokens: {cooldown}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn e_insufficient_quota_caps_the_account() {
    let h = start(&["o-a", "o-b"]).await;
    h.fake.set("key-o-a", Mode::Quota);
    let r = h.post(h.chat("gpt-4o", "")).await;
    assert_eq!(r.status(), 200);
    r.bytes().await.unwrap();
    let r = h.post(h.chat("gpt-4o", r#","user":"other""#)).await;
    r.bytes().await.unwrap();
    assert_eq!(h.fake.hits("key-o-a"), 1, "capped account is not retried");
    let a = h.account_health("o-a").await;
    assert_eq!(a["health"], "spend_capped");
    let secs = a["retry_in_secs"].as_u64().unwrap();
    assert!(
        (3500..=3600).contains(&secs),
        "probed again in an hour: {secs}"
    );
    assert_eq!(h.account_health("o-b").await["health"], "active");
}

#[tokio::test(flavor = "multi_thread")]
async fn f_unauthorized_account_is_invalid_and_never_passed_through() {
    let h = start(&["o-a", "o-b"]).await;
    h.fake.set("key-o-a", Mode::Unauthorized);
    for i in 0..2 {
        let r = h
            .post(h.chat("gpt-4o", &format!(r#","user":"u{i}""#)))
            .await;
        assert_eq!(r.status(), 200);
        r.bytes().await.unwrap();
    }
    assert_eq!((h.fake.hits("key-o-a"), h.fake.hits("key-o-b")), (1, 2));
    assert_eq!(h.account_health("o-a").await["health"], "invalid");

    let h = start_with(&["o-a"], "max_attempts = 1").await;
    h.fake.set("key-o-a", Mode::Unauthorized);
    let r = h.post(h.chat("gpt-4o", "")).await;
    assert_eq!(r.status(), 502, "the client's own key is fine");
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["error"]["message"], "upstream account rejected");
    assert!(
        v.get("type").is_none(),
        "OpenAI envelope, not Anthropic's: {v}"
    );
    assert_eq!(h.rows(1).await[0].status, 502);
}

#[tokio::test(flavor = "multi_thread")]
async fn h_gpt_model_without_openai_accounts_is_400_and_never_falls_back() {
    let h = start(&["a"]).await;
    let r = h.post(h.chat("gpt-4o", "")).await;
    assert_eq!(r.status(), 400);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["error"]["type"], "invalid_request_error");
    assert_eq!(v["error"]["message"], "no account serves model gpt-4o");
    assert_eq!(h.fake.total_hits(), 0);
    let rows = h.rows(1).await;
    assert_eq!(
        (
            rows[0].status,
            rows[0].attempts,
            rows[0].account.as_str(),
            rows[0].backend.as_str()
        ),
        (400, 0, "-", "openai")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn j_auth_and_bad_bodies_answer_in_the_openai_envelope() {
    let h = start(&["o-a"]).await;
    let r = h
        .http
        .post(format!("{}/v1/chat/completions", h.base))
        .header("content-type", "application/json")
        .body(h.chat("gpt-4o", ""))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["error"]["code"], "invalid_api_key");
    // The `x-api-key` header works as on /v1/messages.
    let r = h
        .http
        .post(format!("{}/v1/chat/completions", h.base))
        .header("x-api-key", &h.user_key)
        .header("content-type", "application/json")
        .body(h.chat("gpt-4o", ""))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    r.bytes().await.unwrap();
    for bad in [
        "not json",
        r#"{"model":"gpt-4o","messages":[]}"#,
        r#"{"messages":[{}]}"#,
    ] {
        let r = h.post(bad.to_owned()).await;
        assert_eq!(r.status(), 400, "{bad}");
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["error"]["type"], "invalid_request_error");
        assert!(v.get("type").is_none());
    }
    assert_eq!(h.fake.total_hits(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn k_usage_report_counts_openai_cost_as_spend() {
    let h = start(&["o-a"]).await;
    h.post(h.chat("gpt-4o", "")).await.bytes().await.unwrap();
    h.rows(1).await;
    let v: Value = h
        .http
        .get(format!("{}/admin/usage?group_by=backend", h.base))
        .header("x-api-key", &h.admin_key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = &v["rows"][0];
    assert_eq!(row["key"], "openai");
    assert_eq!(row["cost_usd"], "0.004750");
    assert_eq!(row["value_usd"], "0.000000");
}
