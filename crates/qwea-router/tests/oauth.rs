//! OAuth account forwarding, Claude Code request shaping and `mcp_` tool-name rewriting.
#![allow(clippy::unwrap_used, missing_docs)]

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::post;
use bytes::Bytes;
use qwea_ledger::{FootprintTable, Ledger, OAuthStore, OAuthTokens, PriceTable};
use qwea_oauth::anthropic::{CLAUDE_CODE_SYSTEM_PROMPT, billing_suffix};
use qwea_router::{App, RouterConfig, auth, router};
use secrecy::SecretString;

const SSE: &str = "event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-sonnet-5\",\"usage\":{\"input_tokens\":25,\"output_tokens\":1}}}\n\n\
event: content_block_start\n\
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"mcp_read\"}}\n\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{}\"}}\n\n\
event: content_block_stop\n\
data: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":2}}\n\n\
event: message_stop\n\
data: {\"type\":\"message_stop\"}\n\n";

const JSON: &str = r#"{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5","content":[{"type":"tool_use","id":"t1","name":"mcp_read","input":{}}],"stop_reason":"tool_use","usage":{"input_tokens":10,"output_tokens":2}}"#;

#[derive(Clone)]
struct Seen {
    headers: HeaderMap,
    body: Vec<u8>,
}

#[derive(Default)]
struct Fake {
    seen: Mutex<Vec<Seen>>,
}

async fn upstream(State(fake): State<Arc<Fake>>, headers: HeaderMap, body: Bytes) -> Response {
    fake.seen.lock().unwrap().push(Seen {
        headers: headers.clone(),
        body: body.to_vec(),
    });
    let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
    if request["model"] == "claude-large" {
        return Response::builder()
            .header("content-type", "application/json")
            .body(Body::from(format!(
                r#"{{"text":"{}"}}"#,
                "z".repeat(8 * 1024 * 1024)
            )))
            .unwrap();
    }
    let stream = request["stream"].as_bool().unwrap_or(false);
    let (body, content_type) = if stream {
        (SSE, "text/event-stream")
    } else {
        (JSON, "application/json")
    };
    let mut r = Response::new(Body::from(body));
    r.headers_mut()
        .insert("content-type", HeaderValue::from_static(content_type));
    r
}

static COUNTER: AtomicU32 = AtomicU32::new(0);

struct Harness {
    base: String,
    fake: Arc<Fake>,
    dir: std::path::PathBuf,
    http: reqwest::Client,
    user_key: String,
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn start(account: &str) -> Harness {
    let fake = Arc::new(Fake::default());
    let upstream = Router::new()
        .route("/v1/messages", post(upstream))
        .route("/v1/messages/count_tokens", post(upstream))
        .with_state(fake.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, upstream).await.unwrap() });

    let (user_key, user_hash) = auth::generate();
    let toml = format!(
        "[server]\nupstream_timeout_secs = 5\n[upstream]\nanthropic_base_url = \"http://{up_addr}\"\n\
         claude_code_version = \"9.9.9\"\n\
         [[client_key]]\nlabel = \"u\"\nsha256 = \"{user_hash}\"\n{account}"
    );
    let cfg: RouterConfig = toml::from_str(&toml).unwrap();
    cfg.validate().unwrap();
    let dir = std::env::temp_dir().join(format!(
        "qwea-oauth-router-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let (ledger, writer) = Ledger::open(&dir.join("ledger.db")).unwrap();
    std::thread::spawn(move || writer.run());
    let app = App::new(
        &cfg,
        ledger,
        PriceTable::load(PriceTable::EMBEDDED, None).unwrap(),
        FootprintTable::load(FootprintTable::EMBEDDED, None).unwrap(),
    )
    .unwrap();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, router(app)).await.unwrap() });
    Harness {
        base: format!("http://{addr}"),
        fake,
        dir,
        http: reqwest::Client::builder().no_proxy().build().unwrap(),
        user_key,
    }
}

fn request(stream: bool) -> String {
    format!(
        r#"{{"model":"claude-sonnet-5","max_tokens":16,"stream":{stream},"system":["raw system"],"tools":[{{"name":"read","input_schema":{{}}}},{{"name":"mcp_keep","input_schema":{{}}}}],"tool_choice":{{"type":"tool","name":"read"}},"messages":[{{"role":"user","content":"hello world, this is a long first message"}},{{"role":"assistant","content":[{{"type":"tool_use","id":"t0","name":"read","input":{{}}}}]}},{{"role":"user","content":"next"}}]}}"#
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn static_oauth_shapes_headers_and_body_and_strips_stream_tool_names() {
    let h = start("[[account]]\nlabel = \"oa\"\napi_key = \"sk-ant-oat01-static\"\n").await;
    let r = h
        .http
        .post(format!("{}/v1/messages", h.base))
        .header("x-api-key", &h.user_key)
        .header("content-type", "application/json")
        .header(
            "anthropic-beta",
            "prompt-caching-2024-07-31,oauth-2025-04-20",
        )
        .body(request(true))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let text = r.text().await.unwrap();
    let seen = h.fake.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let headers = &seen[0].headers;
    assert_eq!(headers["authorization"], "Bearer sk-ant-oat01-static");
    assert!(headers.get("x-api-key").is_none());
    assert_eq!(headers["anthropic-version"], "2023-06-01");
    assert_eq!(headers["accept"], "text/event-stream");
    assert_eq!(headers["user-agent"], "claude-cli/9.9.9 (external, cli)");
    assert_eq!(headers["x-app"], "cli");
    let beta = headers["anthropic-beta"].to_str().unwrap();
    assert_eq!(beta.matches("oauth-2025-04-20").count(), 1);
    assert!(beta.contains("prompt-caching-2024-07-31"));
    assert!(beta.contains("claude-code-20250219"));
    assert!(beta.contains("interleaved-thinking-2025-05-14"));
    assert!(beta.contains("fine-grained-tool-streaming-2025-05-14"));

    let v: serde_json::Value = serde_json::from_slice(&seen[0].body).unwrap();
    let system = v["system"].as_array().unwrap();
    assert_eq!(system.len(), 3);
    let first_user = "hello world, this is a long first message";
    let suffix = billing_suffix(first_user, "9.9.9");
    assert_eq!(
        system[0]["text"],
        format!("x-anthropic-billing-header: cc_version=9.9.9.{suffix}; cc_entrypoint=sdk-cli;")
    );
    assert_eq!(system[1]["text"], CLAUDE_CODE_SYSTEM_PROMPT);
    assert_eq!(system[2]["text"], "raw system");
    assert_eq!(v["tools"][0]["name"], "mcp_read");
    assert_eq!(v["tools"][1]["name"], "mcp_keep");
    assert_eq!(v["tool_choice"]["name"], "mcp_read");
    assert_eq!(v["messages"][1]["content"][0]["name"], "mcp_read");
    assert!(!text.contains("mcp_read"), "{text}");
    assert!(text.contains("\"name\":\"read\""), "{text}");
}

#[tokio::test]
async fn count_tokens_and_messages_share_the_session_billing_suffix() {
    let h = start("[[account]]\nlabel = \"oa\"\napi_key = \"sk-ant-oat01-static\"\n").await;
    // The session key includes the first message; the billing sample uses the first user turn.
    for (path, text) in [
        ("messages", "abcde"),
        ("messages/count_tokens", "different"),
    ] {
        let body = serde_json::json!({
            "model":"claude-sonnet-5",
            "max_tokens":16,
            "messages":[{"role":"assistant","content":"welcome"},{"role":"user","content":text}]
        });
        let r = h
            .http
            .post(format!("{}/v1/{path}", h.base))
            .header("x-api-key", &h.user_key)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        r.bytes().await.unwrap();
    }
    let expected =
        qwea_oauth::anthropic::billing_header_text("9.9.9", &billing_suffix("abcde", "9.9.9"));
    let seen = h.fake.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    for request in &*seen {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["system"][0]["text"], expected);
        assert_eq!(request.headers["accept"], "application/json");
    }
}

#[tokio::test]
async fn chat_tools_round_trip_through_oauth_json_and_sse() {
    let h = start("[[account]]\nlabel = \"oa\"\napi_key = \"sk-ant-oat01-static\"\n").await;
    for stream in [false, true] {
        let r = h.http.post(format!("{}/v1/chat/completions", h.base))
            .header("x-api-key", &h.user_key)
            .json(&serde_json::json!({
                "model":"claude-sonnet-5", "stream":stream, "max_tokens":16,
                "messages":[{"role":"user","content":"read a file"}],
                "tools":[{"type":"function","function":{"name":"read","parameters":{"type":"object"}}}],
                "tool_choice":{"type":"function","function":{"name":"read"}}
            })).send().await.unwrap();
        let status = r.status();
        let text = r.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(!text.contains("mcp_read"), "{text}");
        let name = if stream {
            assert!(text.contains("data: [DONE]"), "{text}");
            text.lines()
                .filter_map(|line| {
                    let chunk: serde_json::Value =
                        serde_json::from_str(line.strip_prefix("data: ")?).ok()?;
                    chunk["choices"][0]["delta"]["tool_calls"][0]["function"]["name"]
                        .as_str()
                        .map(str::to_owned)
                })
                .next()
                .unwrap()
        } else {
            let value: serde_json::Value = serde_json::from_str(&text).unwrap();
            value["choices"][0]["message"]["tool_calls"][0]["function"]["name"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert_eq!(name, "read");
        let seen = h.fake.seen.lock().unwrap();
        let sent = seen.last().unwrap();
        assert_eq!(
            sent.headers["accept"],
            if stream {
                "text/event-stream"
            } else {
                "application/json"
            }
        );
        let body: serde_json::Value = serde_json::from_slice(&sent.body).unwrap();
        assert_eq!(body["tools"][0]["name"], "mcp_read");
        assert_eq!(body["tool_choice"]["name"], "mcp_read");
        assert_eq!(body["system"][1]["text"], CLAUDE_CODE_SYSTEM_PROMPT);
    }
}

#[tokio::test]
async fn oversized_native_oauth_json_preserves_buffered_prefix_and_tail() {
    let h = start("[[account]]\nlabel = \"oa\"\napi_key = \"sk-ant-oat01-static\"\n").await;
    let r = h
        .http
        .post(format!("{}/v1/messages", h.base))
        .header("x-api-key", &h.user_key)
        .body(request(false).replace("claude-sonnet-5", "claude-large"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let body = r.bytes().await.unwrap();
    let text = body
        .strip_prefix(b"{\"text\":\"")
        .unwrap()
        .strip_suffix(b"\"}")
        .unwrap();
    assert_eq!(text.len(), 8 * 1024 * 1024);
    assert!(text.iter().all(|&b| b == b'z'));
}

#[tokio::test(flavor = "multi_thread")]
async fn stored_oauth_and_non_stream_json_tool_names() {
    let fake = Arc::new(Fake::default());
    let upstream_srv = Router::new()
        .route("/v1/messages", post(upstream))
        .with_state(fake.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, upstream_srv).await.unwrap() });
    let (user_key, user_hash) = auth::generate();
    let toml = format!(
        "[server]\nupstream_timeout_secs = 5\n[upstream]\nanthropic_base_url = \"http://{up_addr}\"\n\
         [[client_key]]\nlabel = \"u\"\nsha256 = \"{user_hash}\"\n\
         [[account]]\nlabel = \"oa\"\noauth = true\n"
    );
    let cfg: RouterConfig = toml::from_str(&toml).unwrap();
    cfg.validate().unwrap();
    let dir = std::env::temp_dir().join(format!(
        "qwea-oauth-stored-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let (ledger, writer) = Ledger::open(&dir.join("ledger.db")).unwrap();
    std::thread::spawn(move || writer.run());
    let store = OAuthStore::open(dir.join("ledger.db")).unwrap();
    store
        .save(
            "oa",
            &OAuthTokens::new(
                SecretString::from("stored-access"),
                SecretString::from("stored-refresh"),
                jiff::Timestamp::now() + std::time::Duration::from_secs(3600),
            ),
        )
        .unwrap();
    let app = App::new(
        &cfg,
        ledger,
        PriceTable::load(PriceTable::EMBEDDED, None).unwrap(),
        FootprintTable::load(FootprintTable::EMBEDDED, None).unwrap(),
    )
    .unwrap();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, router(app)).await.unwrap() });
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let r = http
        .post(format!("http://{addr}/v1/messages"))
        .header("x-api-key", &user_key)
        .header("content-type", "application/json")
        .body(request(false))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let text = r.text().await.unwrap();
    assert!(text.contains("\"name\":\"read\""), "{text}");
    assert!(!text.contains("mcp_read"), "{text}");
    let seen = fake.seen.lock().unwrap();
    assert_eq!(seen[0].headers["authorization"], "Bearer stored-access");
    assert_eq!(seen[0].headers["accept"], "application/json");
    let _ = std::fs::remove_dir_all(&dir);
}
