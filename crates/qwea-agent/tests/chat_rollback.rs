//! A rejected request must not poison the conversation; a transient failure keeps the message.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use qwea_agent::{Agent, AgentConfig, Client, Mode, SessionLog, Sink};

const SSE: &str = "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n\
data: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":3}}\n\n\
data: {\"type\":\"message_stop\"}\n\n";

/// Fake API: answers the scripted statuses in order, then `200` with `SSE`. Records bodies.
async fn serve(script: Vec<u16>) -> (String, Arc<Mutex<Vec<String>>>) {
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let state = (bodies.clone(), Arc::new(Mutex::new(script.into_iter())));
    let app = Router::new().route(
        "/v1/messages",
        post(move |body: Bytes| {
            let (bodies, script) = state.clone();
            async move {
                bodies
                    .lock()
                    .expect("lock")
                    .push(String::from_utf8(body.to_vec()).expect("utf8"));
                let status = script.lock().expect("lock").next().unwrap_or(200);
                if status == 200 {
                    return Response::builder()
                        .header(header::CONTENT_TYPE, "text/event-stream")
                        .body(axum::body::Body::from(SSE))
                        .expect("response");
                }
                (
                    StatusCode::from_u16(status).expect("status"),
                    r#"{"type":"error","error":{"type":"invalid_request_error","message":"nope"}}"#,
                )
                    .into_response()
            }
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = l.local_addr().expect("addr");
    tokio::spawn(async move { axum::serve(l, app).await.expect("serve") });
    (format!("http://{addr}"), bodies)
}

fn agent(base: &str, log: SessionLog) -> Agent {
    Agent::new(AgentConfig {
        provider: Client::new(base, "k").expect("client").into(),
        model: "m".into(),
        mode: Mode::Chat,
        styles: qwea_agent::Styles::default(),
        cwd: ".".into(),
        sink: Sink::Null,
        log: Some(log),
        history: Vec::new(),
        approval: qwea_agent::Approval::Ask,
        max_workers: std::num::NonZeroUsize::MIN,
        claude_binary: "claude".into(),
        worker_timeout: std::time::Duration::from_secs(60),
        context_window: 200_000,
        sandbox: None,
        instructions: qwea_agent::Instructions::default(),
        profile: qwea_agent::Profile::default(),
        meter: Arc::default(),
    })
}

fn temp_dir(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("qwea-agent-{name}-{}", std::process::id()))
}

/// Number of `"type":"text"` user blocks in the last request body.
fn user_texts(body: &str) -> Vec<String> {
    let v: serde_json::Value = serde_json::from_str(body).expect("json");
    v["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .flat_map(|m| m["content"].as_array().expect("content").iter())
        .map(|b| b["text"].as_str().unwrap_or_default().to_owned())
        .collect()
}

#[tokio::test]
async fn rejected_request_is_rolled_back_from_history_and_log() {
    let dir = temp_dir("rollback");
    let (base, bodies) = serve(vec![400]).await;
    let log = SessionLog::create(&dir).expect("log");
    let id = log.id().to_owned();
    let mut agent = agent(&base, log);

    let err = agent
        .run_turn("too long".into())
        .await
        .expect_err("rejected");
    assert_eq!(err.to_string(), "invalid_request_error (400): nope");
    assert!(!err.is_transient());

    agent.run_turn("fine".into()).await.expect("turn");
    let bodies = bodies.lock().expect("lock");
    assert_eq!(
        user_texts(&bodies[1]),
        ["fine"],
        "rejected text left the history"
    );
    drop(agent);
    let (_, history) = SessionLog::open(&dir, &id).expect("reopen");
    assert_eq!(history.len(), 2, "log holds only the answered exchange");
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn transient_failure_keeps_the_message_and_merges_the_next() {
    let dir = temp_dir("transient");
    // 408 is transient but not retried by the client, so the first turn fails at once.
    let (base, bodies) = serve(vec![408]).await;
    let log = SessionLog::create(&dir).expect("log");
    let id = log.id().to_owned();
    let mut agent = agent(&base, log);

    let err = agent.run_turn("first".into()).await.expect_err("timeout");
    assert!(err.is_transient());
    agent.run_turn("second".into()).await.expect("turn");
    let bodies = bodies.lock().expect("lock");
    assert_eq!(user_texts(&bodies[1]), ["first", "second"]);
    drop(agent);
    let (_, history) = SessionLog::open(&dir, &id).expect("reopen");
    assert_eq!(history.len(), 2, "merged user message and the answer");
    assert_eq!(history[0].content.len(), 2);
    std::fs::remove_dir_all(&dir).expect("cleanup");
}
