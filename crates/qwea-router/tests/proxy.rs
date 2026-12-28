//! End-to-end tests: real router over loopback against an in-process fake Anthropic upstream.
#![allow(clippy::unwrap_used, missing_docs)]

use std::collections::HashMap;
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::Response;
use axum::routing::{get, post};
use bytes::Bytes;
use futures_util::StreamExt as _;
use qwea_ledger::{FootprintTable, Ledger, PriceTable};
use qwea_router::{App, RouterConfig, auth, router};

const JSON_BODY: &str = r#"{"id":"msg_1","type":"message","model":"claude-sonnet-5","content":[],"usage":{"input_tokens":1000,"output_tokens":400}}"#;
const SSE: &str = "event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-sonnet-5\",\"usage\":{\"input_tokens\":25,\"cache_read_input_tokens\":100,\"output_tokens\":1}}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"hi\"}}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":42}}\n\n\
event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
const SPEND: &str = r#"{"type":"error","error":{"type":"rate_limit_error","message":"cap","details":{"error_code":"enforced_spend_limit_reached"}}}"#;
const API_ERROR: &str = r#"{"type":"error","error":{"type":"api_error","message":"boom"}}"#;
const RATE: &str = r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#;

#[derive(Clone)]
enum Mode {
    Ok,
    Limited {
        retry_after: u64,
        until: Option<Instant>,
    },
    Spend,
    /// 200 with `anthropic-ratelimit-requests-*` headers: this many remaining of 100.
    Headroom(u64),
    /// This status (with an Anthropic error body) for the next `n` requests, then `Ok`.
    Status {
        status: u16,
        n: u32,
    },
    /// Sleep this long before sending response headers.
    Delay(Duration),
    /// 307 to this URL.
    Redirect(String),
    /// Stream: SSE that stops before `message_stop`. JSON: a body larger than the usage cap.
    Truncated,
}

#[derive(Default)]
struct Fake {
    modes: Mutex<HashMap<String, Mode>>,
    hits: Mutex<HashMap<String, u32>>,
    seen: Mutex<Vec<HeaderMap>>,
    /// Path and query of every upstream request, in arrival order.
    uris: Mutex<Vec<String>>,
    slow_stream: bool,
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

fn error(status: u16, body: &'static str, retry_after: Option<u64>) -> Response {
    let mut r = Response::new(Body::from(body));
    *r.status_mut() = StatusCode::from_u16(status).unwrap();
    r.headers_mut()
        .insert("content-type", HeaderValue::from_static("application/json"));
    if let Some(s) = retry_after {
        r.headers_mut().insert(
            "retry-after",
            HeaderValue::from_str(&s.to_string()).unwrap(),
        );
    }
    r
}

/// `/v1/models` and `count_tokens`: record the URI, answer a fixed JSON body.
async fn fake_simple(State(f): State<Arc<Fake>>, uri: Uri) -> &'static str {
    f.uris.lock().unwrap().push(uri.to_string());
    r#"{"ok":true}"#
}

async fn fake_messages(
    State(f): State<Arc<Fake>>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    f.uris.lock().unwrap().push(uri.to_string());
    let key = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    *f.hits.lock().unwrap().entry(key.clone()).or_default() += 1;
    f.seen.lock().unwrap().push(headers);
    let mode = {
        let mut modes = f.modes.lock().unwrap();
        let mode = modes.get(&key).cloned().unwrap_or(Mode::Ok);
        if let Mode::Status { status, n } = mode {
            let next = if n > 1 {
                Mode::Status { status, n: n - 1 }
            } else {
                Mode::Ok
            };
            modes.insert(key.clone(), next);
        }
        mode
    };
    let want_stream = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| v["stream"].as_bool())
        .unwrap_or(false);
    let mut extra: Vec<(String, String)> = Vec::new();
    match mode {
        Mode::Limited { retry_after, until } => {
            if until.is_none_or(|u| Instant::now() < u) {
                return error(429, RATE, Some(retry_after));
            }
        }
        Mode::Spend => return error(429, SPEND, None),
        Mode::Status { status, .. } => return error(status, API_ERROR, None),
        Mode::Delay(d) => tokio::time::sleep(d).await,
        Mode::Redirect(to) => {
            let mut r = Response::new(Body::empty());
            *r.status_mut() = StatusCode::TEMPORARY_REDIRECT;
            r.headers_mut()
                .insert("location", HeaderValue::from_str(&to).unwrap());
            return r;
        }
        Mode::Headroom(remaining) => {
            let reset = jiff::Timestamp::now() + Duration::from_secs(60);
            extra.push(("anthropic-ratelimit-requests-limit".into(), "100".into()));
            extra.push((
                "anthropic-ratelimit-requests-remaining".into(),
                remaining.to_string(),
            ));
            extra.push((
                "anthropic-ratelimit-requests-reset".into(),
                reset.to_string(),
            ));
        }
        Mode::Truncated if !want_stream => {
            let mut r = Response::new(Body::from(vec![b' '; 9 * 1024 * 1024]));
            r.headers_mut()
                .insert("content-type", HeaderValue::from_static("application/json"));
            return r;
        }
        Mode::Truncated => {
            let cut = &SSE[..SSE.find("event: message_stop").unwrap()];
            let mut r = Response::new(Body::from(cut));
            r.headers_mut().insert(
                "content-type",
                HeaderValue::from_static("text/event-stream"),
            );
            return r;
        }
        Mode::Ok => {}
    }
    let mut r = if want_stream {
        let chunks: Vec<Bytes> = if f.slow_stream {
            let mut events: Vec<String> = SSE.split_inclusive("\n\n").map(str::to_owned).collect();
            let filler = events[1].clone();
            for _ in 0..40 {
                events.insert(1, filler.clone());
            }
            events.into_iter().map(Bytes::from).collect()
        } else {
            SSE.as_bytes()
                .chunks(7)
                .map(Bytes::copy_from_slice)
                .collect()
        };
        let delay = if f.slow_stream {
            Duration::from_millis(100)
        } else {
            Duration::ZERO
        };
        let s = futures_util::stream::iter(chunks.into_iter().enumerate()).then(
            move |(i, c)| async move {
                if i > 0 {
                    tokio::time::sleep(delay).await;
                }
                Ok::<_, Infallible>(c)
            },
        );
        let mut r = Response::new(Body::from_stream(s));
        r.headers_mut().insert(
            "content-type",
            HeaderValue::from_static("text/event-stream"),
        );
        r
    } else {
        let mut r = Response::new(Body::from(JSON_BODY));
        r.headers_mut()
            .insert("content-type", HeaderValue::from_static("application/json"));
        r
    };
    r.headers_mut()
        .insert("request-id", HeaderValue::from_static("req_fake"));
    for (k, v) in extra {
        r.headers_mut().insert(
            axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
            HeaderValue::from_str(&v).unwrap(),
        );
    }
    r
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

async fn start(accounts: &[&str], queue_wait_secs: u64, slow_stream: bool) -> Harness {
    start_with(
        accounts,
        &format!("queue_wait_secs = {queue_wait_secs}"),
        slow_stream,
    )
    .await
}

/// `server` is spliced into the `[server]` table.
async fn start_with(accounts: &[&str], server: &str, slow_stream: bool) -> Harness {
    start_at(accounts, server, slow_stream, None).await
}

/// `upstream` replaces the fake's URL (e.g. a closed port).
async fn start_at(
    accounts: &[&str],
    server: &str,
    slow_stream: bool,
    upstream: Option<&str>,
) -> Harness {
    let fake = Arc::new(Fake {
        slow_stream,
        ..Fake::default()
    });
    let upstream_url = serve_on_loopback(
        Router::new()
            .route("/v1/messages", post(fake_messages))
            .route("/v1/messages/count_tokens", post(fake_simple))
            .route("/v1/models", get(fake_simple))
            .with_state(fake.clone()),
    )
    .await;
    let upstream = upstream.map_or(upstream_url, str::to_owned);
    let (user_key, user_hash) = auth::generate();
    let (admin_key, admin_hash) = auth::generate();
    let mut toml = format!(
        "[server]\n{server}\n[upstream]\nanthropic_base_url = \"{upstream}\"\n\
         [[client_key]]\nlabel = \"user\"\nsha256 = \"{user_hash}\"\n\
         [[client_key]]\nlabel = \"root\"\nsha256 = \"{admin_hash}\"\nadmin = true\n"
    );
    for a in accounts {
        // A label starting with `o-` is an OpenAI account.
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
        "qwea-proxy-{}-{}",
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
}

impl Harness {
    fn body(&self, first: &str, turns: usize, stream: bool) -> String {
        let mut msgs = vec![format!(r#"{{"role":"user","content":"{first}"}}"#)];
        for i in 1..turns {
            msgs.push(format!(r#"{{"role":"assistant","content":"a{i}"}}"#));
            msgs.push(format!(r#"{{"role":"user","content":"u{i}"}}"#));
        }
        format!(
            r#"{{"model":"claude-sonnet-5-20260101","max_tokens":10,"stream":{stream},"messages":[{}]}}"#,
            msgs.join(",")
        )
    }

    async fn post(&self, body: String) -> reqwest::Response {
        self.http
            .post(format!("{}/v1/messages", self.base))
            .header("x-api-key", &self.user_key)
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .unwrap()
    }

    /// Wait for the async ledger writer, then read rows in insertion order.
    async fn rows(&self, n: usize) -> Vec<Row> {
        for _ in 0..100 {
            if let Ok(conn) = rusqlite::Connection::open_with_flags(
                &self.db,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            ) {
                let mut st = conn
                    .prepare(
                        "SELECT account, status, stream, attempts, input_tokens, cache_read, \
                         output_tokens, cost_nusd, priced FROM usage ORDER BY rowid",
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

#[tokio::test(flavor = "multi_thread")]
async fn a_non_stream_is_byte_identical_and_recorded() {
    let h = start(&["a"], 5, false).await;
    h.fake.set("key-a", Mode::Headroom(90));
    let r = h.post(h.body("hi", 1, false)).await;
    assert_eq!(r.status(), 200);
    assert!(
        r.headers()
            .keys()
            .all(|k| !k.as_str().starts_with("anthropic-ratelimit"))
    );
    assert_eq!(r.headers()["request-id"], "req_fake");
    assert_eq!(r.bytes().await.unwrap(), JSON_BODY.as_bytes());
    let rows = h.rows(1).await;
    let row = &rows[0];
    assert_eq!(
        (row.account.as_str(), row.status, row.stream, row.attempts),
        ("a", 200, false, 1)
    );
    assert_eq!((row.input, row.output), (1000, 400));
    assert_eq!(
        row.cost_nusd, 6_000_000,
        "1000 in at $2 + 400 out at $10 per MTok"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn b_sse_is_relayed_byte_identical_with_stream_usage() {
    let h = start(&["a"], 5, false).await;
    let r = h.post(h.body("hi", 1, true)).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["x-accel-buffering"], "no");
    assert_eq!(r.bytes().await.unwrap(), SSE.as_bytes());
    let row = &h.rows(1).await[0];
    assert!(row.stream);
    assert_eq!((row.input, row.cache_read, row.output), (25, 100, 42));
}

#[tokio::test(flavor = "multi_thread")]
async fn c_rate_limited_account_fails_over_and_is_skipped() {
    let h = start(&["a", "b"], 5, false).await;
    h.fake.set(
        "key-a",
        Mode::Limited {
            retry_after: 60,
            until: None,
        },
    );
    let r = h.post(h.body("one", 1, false)).await;
    assert_eq!(r.status(), 200);
    r.bytes().await.unwrap();
    let rows = h.rows(1).await;
    assert_eq!((rows[0].account.as_str(), rows[0].attempts), ("b", 2));
    assert_eq!((h.fake.hits("key-a"), h.fake.hits("key-b")), (1, 1));
    let r = h.post(h.body("two", 1, false)).await;
    assert_eq!(r.status(), 200);
    r.bytes().await.unwrap();
    assert_eq!(
        h.fake.hits("key-a"),
        1,
        "a is cooling down and must not be called"
    );
    assert_eq!(h.fake.hits("key-b"), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn d_all_limited_waits_when_short_and_429s_when_long() {
    let h = start(&["a", "b"], 3, false).await;
    let until = Some(Instant::now() + Duration::from_millis(900));
    for k in ["key-a", "key-b"] {
        h.fake.set(
            k,
            Mode::Limited {
                retry_after: 1,
                until,
            },
        );
    }
    let started = Instant::now();
    let r = h.post(h.body("wait", 1, false)).await;
    assert_eq!(r.status(), 200, "request must succeed after the wait");
    r.bytes().await.unwrap();
    assert!(
        started.elapsed() >= Duration::from_millis(800),
        "it actually waited"
    );

    let h = start(&["a", "b"], 3, false).await;
    for k in ["key-a", "key-b"] {
        h.fake.set(
            k,
            Mode::Limited {
                retry_after: 60,
                until: None,
            },
        );
    }
    let r = h.post(h.body("long", 1, false)).await;
    assert_eq!(r.status(), 429);
    let secs: u64 = r.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((50..=60).contains(&secs), "retry-after {secs}");
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!(v["error"]["type"], "rate_limit_error");
}

#[tokio::test(flavor = "multi_thread")]
async fn e_spend_cap_takes_account_out_for_the_month() {
    let h = start(&["a", "b"], 5, false).await;
    h.fake.set("key-a", Mode::Spend);
    let r = h.post(h.body("one", 1, false)).await;
    assert_eq!(r.status(), 200);
    r.bytes().await.unwrap();
    let r = h.post(h.body("two", 1, false)).await;
    r.bytes().await.unwrap();
    assert_eq!(h.fake.hits("key-a"), 1);
    let s: serde_json::Value = h
        .http
        .get(format!("{}/admin/status", h.base))
        .header("x-api-key", &h.admin_key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let a = s["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["label"] == "a")
        .unwrap();
    assert_eq!(a["health"], "spend_capped");
    // The month-boundary arithmetic is unit tested with fixed clocks (upstream.rs); the wall
    // clock may be in the last hour of a month here.
    assert!(
        a["retry_in_secs"].as_u64().unwrap() > 0,
        "capped for a while"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn f_foreign_credentials_get_401_and_never_reach_upstream() {
    let h = start(&["a"], 5, false).await;
    let attempts: [(&str, String); 3] = [
        ("x-api-key", "qwea-sk-wrong".to_owned()),
        ("x-api-key", "sk-ant-api03-realkey".to_owned()),
        (
            "authorization",
            "Bearer sk-ant-oat01-fake-oauth-token".to_owned(),
        ),
    ];
    for (name, value) in attempts {
        let r = h
            .http
            .post(format!("{}/v1/messages", h.base))
            .header(name, value)
            .body(h.body("hi", 1, false))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401);
        let v: serde_json::Value = r.json().await.unwrap();
        assert_eq!(v["error"]["type"], "authentication_error");
    }
    assert_eq!(h.fake.total_hits(), 0);
    let r = h
        .http
        .get(format!("{}/admin/status", h.base))
        .header("x-api-key", &h.user_key)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403, "non-admin key");
}

#[tokio::test(flavor = "multi_thread")]
async fn g_only_account_key_and_allowlisted_headers_go_upstream() {
    let h = start(&["a"], 5, false).await;
    let r = h
        .http
        .post(format!("{}/v1/messages", h.base))
        .header("authorization", format!("Bearer {}", h.user_key))
        .header("cookie", "session=secret")
        .header("x-forwarded-for", "1.2.3.4")
        .header("anthropic-beta", "prompt-caching-2024-07-31")
        .body(h.body("hi", 1, false))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    r.bytes().await.unwrap();
    let seen = h.fake.seen.lock().unwrap();
    let up = &seen[0];
    assert_eq!(up["x-api-key"], "key-a");
    assert_eq!(up["anthropic-version"], "2023-06-01", "default added");
    assert_eq!(up["anthropic-beta"], "prompt-caching-2024-07-31");
    for dropped in ["authorization", "cookie", "x-forwarded-for"] {
        assert!(!up.contains_key(dropped), "{dropped} leaked upstream");
    }
    assert!(
        up.values()
            .all(|v| !v.to_str().unwrap().contains(&h.user_key))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn h_client_disconnect_mid_stream_still_records_partial_usage() {
    let h = start(&["a"], 5, true).await;
    let mut r = h.post(h.body("hi", 1, true)).await;
    assert_eq!(r.status(), 200);
    let first = r.chunk().await.unwrap().unwrap();
    assert!(first.starts_with(b"event: message_start"));
    drop(r);
    let row = &h.rows(1).await[0];
    assert!(row.stream);
    assert_eq!(row.status, 499, "client cut the stream");
    assert_eq!((row.input, row.cache_read), (25, 100));
    assert!(
        row.output < 42,
        "stream was cut before message_delta, got {}",
        row.output
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn i_conversation_sticks_and_new_conversation_goes_to_roomier_account() {
    let h = start(&["a", "b"], 5, false).await;
    h.fake.set("key-a", Mode::Headroom(50));
    h.fake.set("key-b", Mode::Headroom(100));
    for turn in 1..=5 {
        let r = h.post(h.body("conversation X", turn, false)).await;
        assert_eq!(r.status(), 200);
        r.bytes().await.unwrap();
    }
    assert_eq!(
        (h.fake.hits("key-a"), h.fake.hits("key-b")),
        (5, 0),
        "X sticks to a at 0.5 headroom"
    );
    let r = h.post(h.body("conversation Y", 1, false)).await;
    r.bytes().await.unwrap();
    assert_eq!(
        (h.fake.hits("key-a"), h.fake.hits("key-b")),
        (5, 1),
        "Y lands on roomier b"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn j_one_fault_while_others_cool_retries_the_healthy_account() {
    let h = start(&["a", "b"], 5, false).await;
    h.fake.set(
        "key-a",
        Mode::Limited {
            retry_after: 60,
            until: None,
        },
    );
    let r = h.post(h.body("one", 1, false)).await;
    assert_eq!(r.status(), 200);
    r.bytes().await.unwrap();
    // a is now cooling for 60 s; b fails once, below the fault threshold.
    h.fake.set("key-b", Mode::Status { status: 500, n: 1 });
    let r = h.post(h.body("two", 1, false)).await;
    assert_eq!(r.status(), 200, "b is still healthy after one 500");
    r.bytes().await.unwrap();
    assert_eq!((h.fake.hits("key-a"), h.fake.hits("key-b")), (1, 3));
    let rows = h.rows(2).await;
    assert_eq!((rows[1].account.as_str(), rows[1].attempts), ("b", 2));
}

#[tokio::test(flavor = "multi_thread")]
async fn k_query_strings_reach_upstream() {
    let h = start(&["a"], 5, false).await;
    let r = h
        .http
        .post(format!("{}/v1/messages?beta=true", h.base))
        .header("x-api-key", &h.user_key)
        .body(h.body("hi", 1, false))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    r.bytes().await.unwrap();
    let r = h
        .http
        .get(format!("{}/v1/models?limit=2&after_id=m1", h.base))
        .header("x-api-key", &h.user_key)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.text().await.unwrap(), r#"{"ok":true}"#);
    let r = h
        .http
        .post(format!("{}/v1/messages/count_tokens?beta=true", h.base))
        .header("x-api-key", &h.user_key)
        .body(h.body("hi", 1, false))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    r.bytes().await.unwrap();
    assert_eq!(
        *h.fake.uris.lock().unwrap(),
        [
            "/v1/messages?beta=true",
            "/v1/models?limit=2&after_id=m1",
            "/v1/messages/count_tokens?beta=true",
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn l_header_timeout_is_504_without_failover() {
    let h = start_with(&["a", "b"], "upstream_timeout_secs = 1", false).await;
    for k in ["key-a", "key-b"] {
        h.fake.set(k, Mode::Delay(Duration::from_millis(1500)));
    }
    let r = h.post(h.body("slow", 1, false)).await;
    assert_eq!(r.status(), 504);
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!(v["error"]["type"], "timeout_error");
    assert_eq!(h.fake.total_hits(), 1, "a sent request is never re-run");
    let rows = h.rows(1).await;
    assert_eq!((rows[0].status, rows[0].attempts), (504, 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn m_rejected_account_key_is_skipped_and_never_passed_through() {
    let h = start(&["a", "b"], 5, false).await;
    h.fake.set("key-a", Mode::Status { status: 401, n: 99 });
    for i in 0..2 {
        let r = h.post(h.body(&format!("s{i}"), 1, false)).await;
        assert_eq!(r.status(), 200);
        r.bytes().await.unwrap();
    }
    assert_eq!(
        (h.fake.hits("key-a"), h.fake.hits("key-b")),
        (1, 2),
        "invalid a is skipped after its first 401"
    );

    let h = start_with(&["a"], "max_attempts = 1", false).await;
    h.fake.set("key-a", Mode::Status { status: 401, n: 99 });
    let r = h.post(h.body("x", 1, false)).await;
    assert_eq!(r.status(), 502, "the client's own key is fine");
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!(v["error"]["message"], "upstream account rejected");
    let r = h.post(h.body("y", 1, false)).await;
    assert_eq!(r.status(), 503, "every account is invalid");
    assert_eq!(h.fake.hits("key-a"), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn n_upstream_403_passes_through_and_keeps_the_account() {
    let h = start(&["a"], 5, false).await;
    h.fake.set("key-a", Mode::Status { status: 403, n: 1 });
    let r = h.post(h.body("x", 1, false)).await;
    assert_eq!(r.status(), 403);
    assert_eq!(r.text().await.unwrap(), API_ERROR);
    let r = h.post(h.body("y", 1, false)).await;
    assert_eq!(r.status(), 200, "a 403 does not take the account out");
    r.bytes().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn o_upstream_redirect_is_not_followed() {
    let h = start(&["a"], 5, false).await;
    let elsewhere = Arc::new(Fake::default());
    let other = serve_on_loopback(
        Router::new()
            .route("/v1/messages", post(fake_messages))
            .with_state(elsewhere.clone()),
    )
    .await;
    h.fake
        .set("key-a", Mode::Redirect(format!("{other}/v1/messages")));
    let r = h.post(h.body("x", 1, false)).await;
    assert_eq!(r.status(), 307);
    assert_eq!(elsewhere.total_hits(), 0, "account key must not follow");
}

#[tokio::test(flavor = "multi_thread")]
async fn p_client_gone_before_upstream_headers_still_records_a_row() {
    let h = start(&["a"], 5, false).await;
    h.fake.set("key-a", Mode::Delay(Duration::from_millis(500)));
    let req = h.post(h.body("bye", 1, false));
    assert!(
        tokio::time::timeout(Duration::from_millis(150), req)
            .await
            .is_err(),
        "client gives up while upstream is still thinking"
    );
    let rows = h.rows(1).await;
    assert_eq!(
        (rows[0].account.as_str(), rows[0].status, rows[0].attempts),
        ("a", 499, 1)
    );
    assert_eq!(h.fake.hits("key-a"), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn q_truncated_upstream_bodies_are_marked() {
    let h = start(&["a"], 5, false).await;
    h.fake.set("key-a", Mode::Truncated);
    let r = h.post(h.body("sse", 1, true)).await;
    assert_eq!(r.status(), 200, "headers were already relayed");
    r.bytes().await.unwrap();
    let r = h.post(h.body("json", 1, false)).await;
    assert_eq!(r.bytes().await.unwrap().len(), 9 * 1024 * 1024);
    let rows = h.rows(2).await;
    assert_eq!(
        (rows[0].status, rows[0].output, rows[0].priced),
        (502, 42, true),
        "stream ended without message_stop; partial usage kept"
    );
    assert_eq!(
        (rows[1].status, rows[1].input, rows[1].priced),
        (200, 0, false),
        "usage unreadable past the cap, so the row is unpriced"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn r_exhausting_attempts_passes_the_last_upstream_error_through() {
    let h = start_with(&["a", "b", "c"], "max_attempts = 2", false).await;
    for k in ["key-a", "key-b", "key-c"] {
        h.fake.set(k, Mode::Status { status: 529, n: 99 });
    }
    let r = h.post(h.body("x", 1, false)).await;
    assert_eq!(r.status(), 529);
    assert_eq!(r.text().await.unwrap(), API_ERROR);
    assert_eq!(h.fake.total_hits(), 2, "max_attempts caps the sends");
    let rows = h.rows(1).await;
    assert_eq!((rows[0].status, rows[0].attempts), (529, 2));
}

#[tokio::test(flavor = "multi_thread")]
async fn s_unreachable_upstream_is_502() {
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    let h = start_at(&["a", "b"], "max_attempts = 2", false, Some(&url)).await;
    let r = h.post(h.body("x", 1, false)).await;
    assert_eq!(r.status(), 502);
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!(v["error"]["message"], "upstream unreachable");
    let rows = h.rows(1).await;
    assert_eq!((rows[0].status, rows[0].attempts), (502, 2));
}

#[tokio::test(flavor = "multi_thread")]
async fn t_bad_and_oversized_requests_never_reach_upstream() {
    let h = start(&["a"], 5, false).await;
    let r = h.post("not json".to_owned()).await;
    assert_eq!(r.status(), 400);
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!(v["error"]["type"], "invalid_request_error");
    let r = h.post(" ".repeat(32 * 1024 * 1024 + 1)).await;
    assert_eq!(r.status(), 413);
    assert_eq!(h.fake.total_hits(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn t2_claude_model_with_only_openai_accounts_is_400_and_never_reaches_upstream() {
    let h = start(&["o-a"], 5, false).await;
    let body = r#"{"model":"claude-x","max_tokens":10,"messages":[{"role":"user","content":"x"}]}"#;
    let r = h.post(body.to_owned()).await;
    assert_eq!(r.status(), 400);
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!(v["type"], "error");
    assert_eq!(v["error"]["type"], "invalid_request_error");
    assert_eq!(v["error"]["message"], "no account serves model claude-x");
    assert_eq!(h.fake.total_hits(), 0);
    let rows = h.rows(1).await;
    assert_eq!(
        (rows[0].status, rows[0].attempts, rows[0].account.as_str()),
        (400, 0, "-")
    );
    let r = h
        .http
        .get(format!("{}/v1/models", h.base))
        .header("x-api-key", &h.user_key)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!(v["error"]["message"], "no anthropic account configured");
    assert_eq!(h.fake.total_hits(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn t3_non_claude_model_falls_back_to_anthropic_without_openai_accounts() {
    let h = start(&["a"], 5, false).await;
    let body = r#"{"model":"gpt-4o","max_tokens":10,"messages":[{"role":"user","content":"x"}]}"#;
    let r = h.post(body.to_owned()).await;
    assert_eq!(r.status(), 200);
    r.bytes().await.unwrap();
    assert_eq!(h.fake.hits("key-a"), 1);
    assert_eq!(h.rows(1).await[0].account, "a");
}

#[tokio::test(flavor = "multi_thread")]
async fn u_admin_usage_aggregates_recorded_rows() {
    let h = start(&["a"], 5, false).await;
    for i in 0..2 {
        let r = h.post(h.body(&format!("u{i}"), 1, false)).await;
        r.bytes().await.unwrap();
    }
    h.rows(2).await;
    let get = |q: &'static str| {
        h.http
            .get(format!("{}/admin/usage{q}", h.base))
            .header("x-api-key", &h.admin_key)
            .send()
    };
    let v: serde_json::Value = get("?since=1h&group_by=account")
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["group_by"], "account");
    let row = &v["rows"][0];
    assert_eq!(
        (row["key"].as_str(), row["requests"].as_u64()),
        (Some("a"), Some(2))
    );
    assert_eq!(row["input_tokens"], 2000);
    // API traffic is spend, never subscription value.
    assert_ne!(row["cost_usd"], "0.000000");
    assert_eq!(row["value_usd"], "0.000000");
    let by_backend: serde_json::Value = get("?group_by=backend")
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(by_backend["rows"][0]["key"], "api");
    assert_eq!(get("?since=1w").await.unwrap().status(), 400);
    assert_eq!(get("?group_by=nope").await.unwrap().status(), 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn v_concurrent_requests_spread_across_accounts() {
    let h = start(&["a", "b"], 5, true).await;
    let (r1, r2) = tokio::join!(
        h.post(h.body("first", 1, true)),
        h.post(h.body("second", 1, true))
    );
    assert_eq!((r1.status().as_u16(), r2.status().as_u16()), (200, 200));
    assert_eq!(
        (h.fake.hits("key-a"), h.fake.hits("key-b")),
        (1, 1),
        "the in-flight penalty sends the second request to the idle account"
    );
}
