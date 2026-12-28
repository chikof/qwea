//! Tool loop against a scripted fake Messages API.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Barrier;

use axum::Router;
use axum::body::Bytes;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use qwea_agent::{
    Agent, AgentConfig, Approval, Client, Cost, Meter, Mode, SessionLog, Sink, Styles, UiEvent,
};
use serde_json::Value;

/// One scripted answer.
enum Reply {
    Text(&'static str),
    /// Reasoning, then this text.
    Thought(&'static str),
    /// `tool_use` blocks as `(name, input JSON)`.
    Tools(Vec<(&'static str, String)>),
    Status(u16),
    /// Text, then a `write` call whose input `max_tokens` cut short.
    CutTool,
}

fn sse(reply: &Reply) -> Response {
    let mut out = String::new();
    let mut ev = |json: String| out.push_str(&format!("data: {json}\n\n"));
    let stop = match reply {
        Reply::Text(t) => {
            ev(r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#.into());
            ev(format!(
                r#"{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":{}}}}}"#,
                serde_json::to_string(t).expect("json")
            ));
            ev(r#"{"type":"content_block_stop","index":0}"#.into());
            "end_turn"
        }
        Reply::Thought(t) => {
            ev(r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#.into());
            ev(r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}"#.into());
            ev(r#"{"type":"content_block_stop","index":0}"#.into());
            ev(format!(
                r#"{{"type":"content_block_start","index":1,"content_block":{{"type":"text","text":{}}}}}"#,
                serde_json::to_string(t).expect("json")
            ));
            ev(r#"{"type":"content_block_stop","index":1}"#.into());
            "end_turn"
        }
        Reply::Tools(calls) => {
            for (i, (name, input)) in calls.iter().enumerate() {
                ev(format!(
                    r#"{{"type":"content_block_start","index":{i},"content_block":{{"type":"tool_use","id":"tu_{i}","name":"{name}","input":{{}}}}}}"#
                ));
                ev(format!(
                    r#"{{"type":"content_block_delta","index":{i},"delta":{{"type":"input_json_delta","partial_json":{}}}}}"#,
                    serde_json::to_string(input).expect("json")
                ));
                ev(format!(r#"{{"type":"content_block_stop","index":{i}}}"#));
            }
            "tool_use"
        }
        Reply::CutTool => {
            ev(r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#.into());
            ev(r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"writing"}}"#.into());
            ev(r#"{"type":"content_block_stop","index":0}"#.into());
            ev(r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"tu_1","name":"write","input":{}}}"#.into());
            ev(r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"a\",\"con"}}"#.into());
            ev(r#"{"type":"content_block_stop","index":1}"#.into());
            "max_tokens"
        }
        Reply::Status(_) => unreachable!("handled by the caller"),
    };
    ev(format!(
        r#"{{"type":"message_delta","delta":{{"stop_reason":"{stop}"}},"usage":{{"output_tokens":3}}}}"#
    ));
    ev(r#"{"type":"message_stop"}"#.into());
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(axum::body::Body::from(out))
        .expect("response")
}

/// Fake API replaying `script` in order; records every request body.
async fn serve(script: Vec<Reply>) -> (String, Arc<Mutex<Vec<Value>>>) {
    serve_with(script, None).await
}

/// Like `serve`; requests of a coding agent (the system prompt of `code` mode) are answered `w1`,
/// `w2`, … by arrival order, outside `script`, once `barrier` released them.
async fn serve_with(
    script: Vec<Reply>,
    barrier: Option<Arc<Barrier>>,
) -> (String, Arc<Mutex<Vec<Value>>>) {
    let arrived = Arc::new(Mutex::new(0_u32));
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let state = (
        bodies.clone(),
        Arc::new(Mutex::new(script.into_iter())),
        barrier,
        arrived,
    );
    let app = Router::new().route(
        "/v1/messages",
        post(move |body: Bytes| {
            let (bodies, script, barrier, arrived) = state.clone();
            async move {
                let body: Value = serde_json::from_slice(&body).expect("json body");
                let worker = body["system"][0]["text"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("You are qwea, a coding agent"));
                bodies.lock().expect("lock").push(body);
                if let (true, Some(b)) = (worker, &barrier) {
                    // Sequential workers never meet at the barrier.
                    tokio::time::timeout(Duration::from_secs(5), b.wait())
                        .await
                        .expect("workers run in parallel");
                    let mut n = arrived.lock().expect("lock");
                    *n += 1;
                    return sse(&Reply::Text(if *n == 1 { "w1" } else { "w2" }));
                }
                match script.lock().expect("lock").next().expect("script ran out") {
                    Reply::Status(s) => (
                        StatusCode::from_u16(s).expect("status"),
                        r#"{"type":"error","error":{"type":"invalid_request_error","message":"nope"}}"#,
                    )
                        .into_response(),
                    r => sse(&r),
                }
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

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("qwea-loop-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir
}

fn agent(base: &str, cwd: &Path, approval: Approval, log: Option<SessionLog>) -> Agent {
    agent_with(base, cwd, approval, log, Mode::Code, "claude".into())
}

fn agent_with(
    base: &str,
    cwd: &Path,
    approval: Approval,
    log: Option<SessionLog>,
    mode: Mode,
    claude_binary: PathBuf,
) -> Agent {
    Agent::new(AgentConfig {
        log,
        approval,
        ..config(base, cwd, mode, claude_binary)
    })
}

fn config(base: &str, cwd: &Path, mode: Mode, claude_binary: PathBuf) -> AgentConfig {
    AgentConfig {
        provider: Client::new(base, "k").expect("client").into(),
        model: "m".into(),
        mode,
        styles: Styles::default(),
        cwd: cwd.to_path_buf(),
        sink: Sink::Null,
        log: None,
        history: Vec::new(),
        approval: Approval::Yes,
        max_workers: std::num::NonZeroUsize::new(4).expect("4 > 0"),
        claude_binary,
        worker_timeout: Duration::from_secs(60),
        context_window: 200_000,
        sandbox: None,
        instructions: qwea_agent::Instructions::default(),
        profile: qwea_agent::Profile::default(),
        meter: Arc::default(),
    }
}

fn bash(command: &str) -> Reply {
    Reply::Tools(vec![(
        "bash",
        serde_json::json!({ "command": command }).to_string(),
    )])
}

/// The `tool_result` blocks of the last message of a request body.
fn results(body: &Value) -> Vec<Value> {
    let last = body["messages"]
        .as_array()
        .expect("messages")
        .last()
        .expect("last");
    last["content"]
        .as_array()
        .expect("content")
        .iter()
        .filter(|b| b["type"] == "tool_result")
        .cloned()
        .collect()
}

#[tokio::test]
async fn bash_result_goes_back_to_the_model() {
    let dir = temp_dir("bash");
    let (base, bodies) = serve(vec![bash("echo hi"), Reply::Text("done")]).await;
    let mut a = agent(&base, &dir, Approval::Yes, None);
    let summary = a.run_turn("say hi".into()).await.expect("turn");
    assert_eq!(&*summary.text, "done");
    assert_eq!(summary.counts.output, 6, "tokens of both calls");
    let bodies = bodies.lock().expect("lock");
    assert_eq!(bodies.len(), 2);
    assert!(bodies[0]["tools"].as_array().expect("tools").len() == 8);
    let r = results(&bodies[1]);
    assert_eq!(r.len(), 1);
    assert_eq!(r[0]["tool_use_id"], "tu_0");
    let content = r[0]["content"].as_str().expect("content");
    assert!(
        content.contains("exit: 0") && content.contains("hi"),
        "{content}"
    );
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn read_only_denies_writes() {
    let dir = temp_dir("readonly");
    let write = Reply::Tools(vec![(
        "write",
        r#"{"path":"new.txt","content":"x"}"#.to_owned(),
    )]);
    let (base, bodies) = serve(vec![write, Reply::Text("ok")]).await;
    let mut a = agent(&base, &dir, Approval::ReadOnly, None);
    a.run_turn("write it".into()).await.expect("turn");
    let r = results(&bodies.lock().expect("lock")[1]);
    assert_eq!(r[0]["is_error"], true);
    assert_eq!(r[0]["content"], "denied: read-only mode");
    assert!(!dir.join("new.txt").exists());
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn ambiguous_edit_is_an_error_result() {
    let dir = temp_dir("edit");
    std::fs::write(dir.join("f.txt"), "a a").expect("write");
    let edit = |extra: &str| {
        Reply::Tools(vec![(
            "edit",
            format!(r#"{{"path":"f.txt","old_string":"a","new_string":"b"{extra}}}"#),
        )])
    };
    let (base, bodies) = serve(vec![
        edit(""),
        edit(r#","replace_all":true"#),
        Reply::Text("ok"),
    ])
    .await;
    let mut a = agent(&base, &dir, Approval::Yes, None);
    a.run_turn("edit".into()).await.expect("turn");
    let bodies = bodies.lock().expect("lock");
    let first = &results(&bodies[1])[0];
    assert_eq!(first["is_error"], true);
    assert_eq!(
        first["content"],
        "old_string matches 2 times; add context or set replace_all"
    );
    assert_eq!(
        results(&bodies[2])[0]["content"],
        "replaced 2 occurrence(s)"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("f.txt")).expect("read"),
        "b b"
    );
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn bash_timeout_returns_promptly() {
    let dir = temp_dir("timeout");
    let call = Reply::Tools(vec![(
        "bash",
        r#"{"command":"sleep 30","timeout_secs":1}"#.to_owned(),
    )]);
    let (base, bodies) = serve(vec![call, Reply::Text("ok")]).await;
    let mut a = agent(&base, &dir, Approval::Yes, None);
    let start = Instant::now();
    a.run_turn("wait".into()).await.expect("turn");
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
    let r = results(&bodies.lock().expect("lock")[1]);
    assert_eq!(r[0]["is_error"], true);
    assert!(
        r[0]["content"]
            .as_str()
            .expect("content")
            .contains("timed out after 1s")
    );
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

fn roles_and_kinds(history: &[qwea_agent::Message]) -> Vec<String> {
    history
        .iter()
        .map(|m| {
            let v = serde_json::to_value(m).expect("json");
            format!(
                "{}:{}",
                v["role"].as_str().expect("role"),
                v["content"][0]["type"].as_str().expect("type")
            )
        })
        .collect()
}

#[tokio::test]
async fn session_log_holds_every_message_in_order() {
    let dir = temp_dir("log");
    let (base, _) = serve(vec![bash("echo hi"), Reply::Text("done")]).await;
    let log = SessionLog::create(&dir.join("sessions")).expect("log");
    let id = log.id().to_owned();
    let mut a = agent(&base, &dir, Approval::Yes, Some(log));
    a.run_turn("go".into()).await.expect("turn");
    drop(a);
    let (_, history) = SessionLog::open(&dir.join("sessions"), &id).expect("open");
    assert_eq!(
        roles_and_kinds(&history),
        [
            "user:text",
            "assistant:tool_use",
            "user:tool_result",
            "assistant:text"
        ]
    );
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

/// The events of session `id`, without times.
fn events(dir: &Path, id: &str) -> Vec<serde_json::Value> {
    std::fs::read_to_string(dir.join(format!("{id}.jsonl")))
        .expect("log")
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).expect("json"))
        .filter(|v| v.get("event").is_some())
        .map(|mut v| {
            assert!(v["ts"].as_i64().expect("ts") > 1_700_000_000_000);
            let o = v.as_object_mut().expect("object");
            o.remove("ts");
            o.remove("ms");
            v
        })
        .collect()
}

fn names(events: &[serde_json::Value]) -> Vec<&str> {
    events
        .iter()
        .map(|e| e["event"].as_str().expect("event"))
        .collect()
}

#[tokio::test]
async fn events_tell_what_each_step_did() {
    let dir = temp_dir("events");
    let sessions = dir.join("sessions");
    let (base, _) = serve(vec![
        bash("echo hi; exit 3"),
        Reply::Text("done"),
        Reply::Status(400),
    ])
    .await;
    let log = SessionLog::create(&sessions).expect("log");
    let id = log.id().to_owned();
    let mut a = agent(&base, &dir, Approval::Yes, Some(log));
    a.run_turn("go".into()).await.expect("turn");
    a.run_turn("again".into()).await.expect_err("rejected");
    let e = events(&sessions, &id);
    assert_eq!(
        names(&e),
        [
            "config",
            "turn_start",
            "call",
            "tool_start",
            "tool_end",
            "call",
            "turn_end",
            "turn_start",
            "turn_end"
        ],
        "an unchanged setup is logged once"
    );
    assert_eq!(e[0]["mode"], "code");
    assert_eq!(e[0]["approval"], "yes");
    assert_eq!(e[2]["stop"], "tool_use");
    assert!(e[2]["tokens"]["output"].is_u64());
    assert_eq!(e[3]["name"], "bash");
    assert_eq!(e[4]["id"], e[3]["id"]);
    assert_eq!(e[4]["exit"], 3);
    assert_eq!(e[4]["error"], true);
    assert_eq!(e[4]["denied"], false);
    assert!(e[4].get("ask_ms").is_none());
    assert_eq!(e[6], serde_json::json!({ "event": "turn_end" }));
    assert!(
        e[8]["error"].as_str().is_some_and(|m| m.contains("(400)")),
        "{e:?}"
    );
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn denied_and_interrupted_calls_are_told_apart() {
    let dir = temp_dir("denied");
    let sessions = dir.join("sessions");
    let (base, _) = serve(vec![bash("true"), Reply::Text("ok")]).await;
    let log = SessionLog::create(&sessions).expect("log");
    let id = log.id().to_owned();
    let mut a = agent(&base, &dir, Approval::ReadOnly, Some(log));
    a.run_turn("go".into()).await.expect("turn");
    let e = events(&sessions, &id);
    assert_eq!(e[4]["event"], "tool_end");
    assert_eq!(e[4]["denied"], true);
    assert!(e[4]["ask_ms"].is_u64());

    let (base, _) = serve(vec![bash("sleep 30")]).await;
    let log = SessionLog::create(&sessions).expect("log");
    let id = log.id().to_owned();
    let mut a = agent(&base, &dir, Approval::Yes, Some(log));
    let turn = tokio::time::timeout(Duration::from_millis(700), a.run_turn("go".into()));
    turn.await.expect_err("still running");
    drop(a);
    assert_eq!(
        names(&events(&sessions, &id)),
        ["config", "turn_start", "call", "tool_start"],
        "a start without its end is an interruption"
    );
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn profile_follows_the_harness_and_not_the_directory() {
    let dir = temp_dir("profile");
    let sessions = dir.join("sessions");
    let mut profiles = Vec::new();
    for cwd in [&dir, &sessions] {
        let (base, _) = serve(vec![Reply::Text("a"), Reply::Text("b")]).await;
        let log = SessionLog::create(&sessions).expect("log");
        let id = log.id().to_owned();
        let mut a = agent(&base, cwd, Approval::Yes, Some(log));
        a.run_turn("x".into()).await.expect("turn");
        a.set_styles("terse".parse().expect("style"));
        a.run_turn("y".into()).await.expect("turn");
        let of_session: Vec<_> = events(&sessions, &id)
            .into_iter()
            .filter(|e| e["event"] == "config")
            .map(|e| e["profile"].as_str().expect("profile").to_owned())
            .collect();
        assert_eq!(of_session.len(), 2);
        assert_ne!(of_session[0], of_session[1]);
        profiles.push(of_session);
    }
    assert_eq!(profiles[0], profiles[1]);
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn long_output_is_kept_whole_and_short_output_is_not() {
    let dir = temp_dir("outputs");
    let sessions = dir.join("sessions");
    let (base, bodies) = serve(vec![
        bash("echo short"),
        bash("seq 1 900000"),
        Reply::Text("done"),
    ])
    .await;
    let log = SessionLog::create(&sessions).expect("log");
    let kept = sessions.join(log.id());
    let mut a = agent(&base, &dir, Approval::Yes, Some(log));
    a.run_turn("go".into()).await.expect("turn");
    let files: Vec<_> = std::fs::read_dir(&kept)
        .expect("outputs")
        .map(|e| e.expect("entry").path())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let want: String = (1..=900_000).map(|n| format!("{n}\n")).collect();
    assert!(std::fs::read_to_string(&files[0]).expect("read") == want);
    let mode = |p: &Path| std::fs::metadata(p).expect("stat").permissions().mode() & 0o777;
    assert_eq!((mode(&kept), mode(&files[0])), (0o700, 0o600));
    let bodies = bodies.lock().expect("lock");
    let result = bodies[2]["messages"]
        .as_array()
        .and_then(|m| m.last())
        .and_then(|m| m["content"][0]["content"].as_str())
        .expect("result");
    let note = format!("[full output: {}]", files[0].display());
    assert!(result.trim_end().ends_with(&note), "{result}");
    assert!(result.len() < 20_000);
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn replay_shows_a_resumed_conversation() {
    let dir = temp_dir("replay");
    let sessions = dir.join("sessions");
    let (base, _) = serve(vec![bash("exit 1"), Reply::Text("done")]).await;
    let log = SessionLog::create(&sessions).expect("log");
    let id = log.id().to_owned();
    let mut a = agent(&base, &dir, Approval::Yes, Some(log));
    a.run_turn("go".into()).await.expect("turn");
    drop(a);
    let (log, history) = SessionLog::open(&sessions, &id).expect("open");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let a = Agent::new(AgentConfig {
        sink: Sink::Channel { tx, worker: None },
        log: Some(log),
        history,
        ..config(&base, &dir, Mode::Code, "claude".into())
    });
    a.replay();
    let mut seen = Vec::new();
    while let Ok(e) = rx.try_recv() {
        seen.push(match e {
            UiEvent::Prompt(t) => format!("> {t}"),
            UiEvent::Text(t) => t.into(),
            UiEvent::Step { name, what, .. } => format!("● {name} {what}"),
            UiEvent::StepEnd { is_error, note, .. } => format!("{is_error} {note}"),
            UiEvent::Usage { .. } => continue,
            other => format!("{other:?}"),
        });
    }
    assert_eq!(seen, ["> go", "● bash exit 1", "true exit 1", "done"]);
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

/// `(role, first 40 characters of each block's text, tool name or result)` per message.
fn shape(body: &Value) -> Vec<(String, Vec<String>)> {
    body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .map(|m| {
            let blocks = m["content"].as_array().expect("content").iter();
            (
                m["role"].as_str().expect("role").to_owned(),
                blocks
                    .map(|b| {
                        let s = [&b["text"], &b["name"], &b["content"]]
                            .into_iter()
                            .find_map(Value::as_str)
                            .expect("text");
                        s.replace('\n', " ").chars().take(40).collect()
                    })
                    .collect(),
            )
        })
        .collect()
}

#[tokio::test]
async fn full_context_is_compacted_within_a_turn_and_resumes() {
    let dir = temp_dir("compact");
    let sessions = dir.join("sessions");
    let big = || {
        (
            "bash",
            r#"{"command":"head -c 9000 /dev/zero | tr '\\0' 'a'"}"#.to_owned(),
        )
    };
    let plan = serde_json::json!({"tasks": [
        {"text": "look", "status": "completed"},
        {"text": "fix it", "status": "in_progress"},
    ]});
    let early = ("bash", r#"{"command":"echo early"}"#.to_owned());
    let (base, bodies) = serve(vec![
        Reply::Tools(vec![early, tool("tasks", plan)]),
        Reply::Tools(vec![big(), big(), big(), big()]),
        Reply::Tools(vec![big(), big(), big(), big()]),
        Reply::Tools(vec![big(), big(), big(), big()]),
        Reply::Text("the summary"),
        Reply::Text("done"),
        Reply::Text("next"),
    ])
    .await;
    let log = SessionLog::create(&sessions).expect("log");
    let id = log.id().to_owned();
    let open = |log, history, context_window| {
        Agent::new(AgentConfig {
            log: Some(log),
            history,
            context_window,
            ..config(&base, &dir, Mode::Code, "claude".into())
        })
    };
    let mut a = open(log, Vec::new(), 4096);
    let summary = a.run_turn("do it".into()).await.expect("turn");
    assert_eq!(&*summary.text, "done");
    assert_eq!(summary.counts.output, 18, "the summary call counts too");
    drop(a);

    let (log, history) = SessionLog::open(&sessions, &id).expect("open");
    let mut a = open(log, history, 200_000);
    a.run_turn("and now".into()).await.expect("turn");
    // The summary tells of the first request, so there is no going back to before it.
    let prompts = a.prompts();
    assert_eq!((prompts.len(), &*prompts[0].text), (1, "and now"));

    let bodies = bodies.lock().expect("lock");
    let ask = shape(&bodies[4]);
    assert_eq!(
        ask.len(),
        7,
        "the step in flight is not summarized: {ask:?}"
    );
    assert!(ask[6].1[4].starts_with("The conversation is about to outgrow"));
    let head = "[Summary of the conversation so far; the";
    let after = shape(&bodies[5]);
    let roles: Vec<_> = after.iter().map(|(r, _)| r.as_str()).collect();
    assert_eq!(roles, ["user", "assistant", "user"]);
    assert_eq!(
        after[0].1[..2],
        [head, "[The request you are working on] do it"]
    );
    let list = bodies[5]["messages"][0]["content"][2]["text"].as_str();
    let list = list.expect("the task list is carried over");
    assert!(list.ends_with("\n- [x] look\n- [>] fix it"), "{list}");
    assert_eq!(after[2].1.len(), 4, "every call keeps its result");
    let result = bodies[5]["messages"][2]["content"][0]["content"]
        .as_str()
        .expect("result");
    assert!(result.len() < 1700, "four results share half of the window");
    assert!(result.contains("[full output: "), "{result}");
    let resumed = shape(&bodies[6]);
    assert_eq!(resumed[..3], after[..]);
    assert_eq!(resumed[3].1, ["done"]);
    assert_eq!(resumed[4].1, ["and now"]);
    let log = std::fs::read_to_string(sessions.join(format!("{id}.jsonl"))).expect("log");
    assert!(log.contains("early"), "the original stays in the log");
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn failed_or_requested_compaction_keeps_a_valid_conversation() {
    let dir = temp_dir("compact-cmd");
    let (base, bodies) = serve(vec![
        Reply::Text("one"),
        Reply::Status(400),
        Reply::Text("the summary"),
        Reply::Text("two"),
    ])
    .await;
    let mut a = agent(&base, &dir, Approval::Yes, None);
    a.compact().await.expect("nothing to compact");
    a.run_turn("first".into()).await.expect("turn");
    a.compact().await.expect_err("rejected");
    a.compact().await.expect("compact");
    a.run_turn("second".into()).await.expect("turn");
    let bodies = bodies.lock().expect("lock");
    assert_eq!(
        shape(&bodies[1]),
        shape(&bodies[2]),
        "unchanged by a failure"
    );
    let last = shape(&bodies[3]);
    assert_eq!(last.len(), 1);
    assert_eq!(last[0].1[1], "second");
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

/// A conversation of about 3400 tokens, over the threshold of a 4096 token window.
fn full_history() -> Vec<qwea_agent::Message> {
    let text = |role, t: &str| qwea_agent::Message {
        role,
        content: vec![qwea_agent::ContentBlock::Text { text: t.into() }],
    };
    vec![
        text(qwea_agent::Role::User, "the task"),
        text(qwea_agent::Role::Assistant, &"x".repeat(5000)),
        text(qwea_agent::Role::User, "more"),
        text(qwea_agent::Role::Assistant, &"y".repeat(5200)),
    ]
}

#[tokio::test]
async fn prompts_survive_a_compaction_unless_they_are_rejected() {
    let dir = temp_dir("compact-prompt");
    let sessions = dir.join("sessions");
    let (base, bodies) = serve(vec![
        Reply::Status(408),
        Reply::Text("the summary"),
        Reply::Status(400),
        Reply::Status(408),
        Reply::Text("ok"),
    ])
    .await;
    let log = SessionLog::create(&sessions).expect("log");
    let id = log.id().to_owned();
    let mut a = Agent::new(AgentConfig {
        log: Some(log),
        history: full_history(),
        context_window: 4096,
        ..config(&base, &dir, Mode::Code, "claude".into())
    });
    a.run_turn("one".into()).await.expect_err("no summary");
    a.run_turn("two".into()).await.expect_err("rejected");
    a.run_turn("three".into()).await.expect_err("timed out");
    a.run_turn("four".into()).await.expect("turn");
    let bodies = bodies.lock().expect("lock");
    let ask = shape(&bodies[1]);
    assert_eq!(ask[0].1, ["the task"], "nothing that fits is left out");
    let head = "[Summary of the conversation so far; the";
    let last = shape(&bodies[4]);
    assert_eq!(last[0].1, [head, "one", "three", "four"]);
    let text = std::fs::read_to_string(sessions.join(format!("{id}.jsonl"))).expect("log");
    let record = text
        .lines()
        .find(|l| l.contains(r#""event":"compact""#))
        .expect("compact");
    assert!(!record.contains(r#""one""#), "unanswered prompts wait");
    drop(a);
    let (_, history) = SessionLog::open(&sessions, &id).expect("open");
    let resumed: Vec<String> = history
        .iter()
        .flat_map(|m| &m.content)
        .map(|b| match b {
            qwea_agent::ContentBlock::Text { text } => text.chars().take(40).collect(),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(resumed, [head, "one", "three", "four", "ok"]);
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn a_tool_call_is_not_taken_for_a_summary() {
    let dir = temp_dir("compact-tool");
    let (base, bodies) = serve(vec![
        Reply::CutTool,
        Reply::Text("the summary"),
        Reply::Text("ok"),
        Reply::CutTool,
        Reply::CutTool,
    ])
    .await;
    let mut a = Agent::new(AgentConfig {
        history: full_history(),
        ..config(&base, &dir, Mode::Code, "claude".into())
    });
    a.compact().await.expect("second attempt");
    a.run_turn("go".into()).await.expect("turn");
    a.compact().await.expect_err("no finished summary");
    let bodies = bodies.lock().expect("lock");
    assert!(bodies[0].get("tools").is_some());
    assert!(bodies[1].get("tools").is_none());
    let sent = bodies[2]["messages"][0]["content"][0]["text"].as_str();
    assert!(sent.is_some_and(|t| t.ends_with("the summary")), "{sent:?}");
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn resuming_with_a_smaller_window_summarizes_what_fits() {
    let dir = temp_dir("compact-small");
    let (base, bodies) = serve(vec![Reply::Text("the summary"), Reply::Text("ok")]).await;
    let text = |role, t: String| qwea_agent::Message {
        role,
        content: vec![qwea_agent::ContentBlock::Text { text: t.into() }],
    };
    let history = (0..10)
        .flat_map(|i| {
            [
                text(qwea_agent::Role::User, format!("q{i}")),
                text(qwea_agent::Role::Assistant, "x".repeat(3000)),
            ]
        })
        .collect();
    let mut a = Agent::new(AgentConfig {
        history,
        context_window: 4096,
        ..config(&base, &dir, Mode::Code, "claude".into())
    });
    a.run_turn("go".into()).await.expect("turn");
    let bodies = bodies.lock().expect("lock");
    let ask = shape(&bodies[0]);
    assert!(ask[0].1[0].starts_with("[The start of the conversation is"));
    assert!(ask.iter().any(|(_, t)| t[0] == "q9"), "{ask:?}");
    assert!(ask.iter().all(|(_, t)| t[0] != "q1"), "{ask:?}");
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn a_server_that_refuses_images_does_not_break_the_session() {
    let dir = temp_dir("blind");
    let sessions = dir.join("sessions");
    let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x02\0\0\0\x90wS\xde\0\0\0\x0cIDATx\x9cc\xf8\xcf\xc0\0\0\x03\x01\x01\0\xc9\xfe\x92\xef\0\0\0\0IEND\xaeB`\x82";
    std::fs::write(dir.join("a.png"), png).expect("write");
    let read = || Reply::Tools(vec![("read", r#"{"path":"a.png"}"#.to_owned())]);
    let (base, bodies) = serve(vec![
        read(),
        Reply::Status(400),
        Reply::Text("cannot see"),
        read(),
        Reply::Text("still not"),
    ])
    .await;
    let log = SessionLog::create(&sessions).expect("log");
    let mut a = agent(&base, &dir, Approval::Yes, Some(log));
    a.run_turn("look".into()).await.expect("turn");
    a.run_turn("again".into()).await.expect("turn");
    let bodies = bodies.lock().expect("lock");
    let last = |i: usize| results(&bodies[i])[0]["content"].clone();
    assert_eq!(last(1)[1]["type"], "image");
    assert_eq!(last(1)[1]["source"]["media_type"], "image/png");
    assert_eq!(last(2)[1]["type"], "text");
    assert!(
        last(4)
            .as_str()
            .is_some_and(|t| t.contains("cannot see images"))
    );
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn what_the_user_says_during_a_turn_reaches_the_next_step() {
    let dir = temp_dir("inbox");
    let (base, bodies) = serve(vec![bash("sleep 0.5"), Reply::Text("ok")]).await;
    let mut a = agent(&base, &dir, Approval::Yes, None);
    let inbox = a.inbox();
    let (turn, ()) = tokio::join!(a.run_turn("go".into()), async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        inbox.push("use tabs".into());
    });
    turn.expect("turn");
    let bodies = bodies.lock().expect("lock");
    let last = bodies[1]["messages"].as_array().and_then(|m| m.last());
    let blocks = &last.expect("last")["content"];
    assert_eq!(blocks[0]["type"], "tool_result");
    assert_eq!(blocks[1]["text"], "use tabs");
    assert!(inbox.take().is_empty());
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

fn in_background(command: &str) -> Reply {
    let input = format!(r#"{{"command":"{command}","background":true}}"#);
    Reply::Tools(vec![("bash", input)])
}

#[tokio::test]
async fn a_background_command_gives_its_result_later() {
    let dir = temp_dir("jobs");
    let script = vec![
        in_background("sleep 0.5; echo built; exit 3"),
        Reply::Text("waiting"),
        Reply::Text("seen"),
        in_background("sleep 60"),
        Reply::Text("on"),
        Reply::Text("ok"),
    ];
    let (base, bodies) = serve(script).await;
    let mut a = agent(&base, &dir, Approval::Yes, None);
    let wake = a.enable_wake();
    let start = std::time::Instant::now();
    a.run_turn("build".into()).await.expect("turn");
    assert!(start.elapsed() < Duration::from_millis(400), "did not wait");
    assert_eq!(wake.jobs.running().len(), 1);
    let text = wake.next().await;
    assert!(text.starts_with("[Background job 1 ended after 0 s: sleep 0.5"));
    assert!(text.contains("exit: 3") && text.contains("built"));
    assert_eq!(qwea_agent::headline(&text).lines().count(), 1);
    a.run_turn(text).await.expect("turn");
    a.run_turn("serve".into()).await.expect("turn");
    assert_eq!((wake.jobs.stop(Some(9)), wake.jobs.stop(None)), (0, 1));
    // The user knows: it waits for the next prompt instead of starting a turn.
    let quiet = tokio::time::timeout(Duration::from_millis(300), wake.next()).await;
    assert!(quiet.is_err() && wake.jobs.running().is_empty());
    a.run_turn("go on".into()).await.expect("turn");
    let sent = bodies
        .lock()
        .expect("lock")
        .last()
        .expect("last")
        .to_string();
    assert!(sent.contains("[Background job 2 was stopped by the user"));
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn results_of_many_commands_fit_a_small_window() {
    let dir = temp_dir("jobs-fit");
    let input = r#"{"command":"sleep 0.4; seq 1 9000 | tr -d 5","background":true}"#;
    let calls = (0..6).map(|_| ("bash", input.to_owned())).collect();
    let script = vec![Reply::Tools(calls), Reply::Text("on"), Reply::Text("seen")];
    let (base, bodies) = serve(script).await;
    let mut a = Agent::new(AgentConfig {
        context_window: 32_768,
        ..config(&base, &dir, Mode::Code, "claude".into())
    });
    let wake = a.enable_wake();
    a.run_turn("start".into()).await.expect("turn");
    for _ in 0..100 {
        if wake.jobs.running().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // One starts the turn, the others come with it.
    let first = wake.next().await;
    assert_eq!(first.matches("[Background job ").count(), 1);
    a.run_turn(first).await.expect("turn");
    let bodies = bodies.lock().expect("lock");
    let sent = bodies.last().expect("last")["messages"].to_string();
    assert_eq!(sent.matches("not a message from the user").count(), 6);
    assert!(sent.len() < 32_768 * 2, "{} bytes", sent.len());
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn a_result_outlives_a_rejected_turn() {
    let dir = temp_dir("jobs-reject");
    let script = vec![
        in_background("echo built"),
        Reply::Text("on"),
        Reply::Status(400),
        Reply::Text("ok"),
    ];
    let (base, bodies) = serve(script).await;
    let mut a = agent(&base, &dir, Approval::Yes, None);
    let wake = a.enable_wake();
    a.run_turn("build".into()).await.expect("turn");
    a.run_turn(wake.next().await).await.expect_err("rejected");
    a.run_turn("and?".into()).await.expect("turn");
    let bodies = bodies.lock().expect("lock");
    let sent = bodies.last().expect("last")["messages"].to_string();
    assert_eq!(sent.matches("--- stdout ---\\nbuilt").count(), 1, "{sent}");
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn background_commands_end_with_the_agent_and_need_something_to_wake_it() {
    let dir = temp_dir("jobs-end");
    let start = || in_background("echo $$ > pid; sleep 60");
    let script = vec![start(), Reply::Text("a"), start(), Reply::Text("b")];
    let (base, bodies) = serve(script).await;
    let mut a = agent(&base, &dir, Approval::Yes, None);
    a.run_turn("one".into()).await.expect("turn");
    let refused = results(&bodies.lock().expect("lock")[1]);
    assert_eq!(refused[0]["content"], "background is not available here");
    a.enable_wake();
    a.run_turn("two".into()).await.expect("turn");
    let mut pid = String::new();
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        pid = std::fs::read_to_string(dir.join("pid")).unwrap_or_default();
        if pid.ends_with('\n') {
            break;
        }
    }
    let stat = format!("/proc/{}/stat", pid.trim());
    assert!(std::fs::exists(&stat).expect("proc"), "runs: {pid:?}");
    drop(a);
    for _ in 0..50 {
        if std::fs::read_to_string(&stat).map_or(true, |s| s.contains(") Z")) {
            return std::fs::remove_dir_all(&dir).expect("cleanup");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{pid} still running");
}

#[tokio::test]
async fn reminders_reach_the_running_turn_and_only_where_enabled() {
    let dir = temp_dir("remind");
    let set = |s| {
        let input = format!(r#"{{"after_secs":{s},"note":"check CI"}}"#);
        Reply::Tools(vec![("remind", input)])
    };
    let script = vec![
        set(600),
        Reply::Text("ok"),
        set(600),
        set(1),
        Reply::Text("ok"),
    ];
    let (base, bodies) = serve(script).await;
    let mut a = agent(&base, &dir, Approval::ReadOnly, None);
    let named = |b: &Value| b["tools"].to_string().contains("\"remind\"");
    // Without a caller that waits for them, a reminder would never arrive.
    a.run_turn("go".into()).await.expect("turn");
    let reminders = a.enable_wake().reminders;
    assert!(reminders.add(Duration::ZERO, "look now".into()));
    a.run_turn("again".into()).await.expect("turn");
    let bodies = bodies.lock().expect("lock");
    assert!(!named(&bodies[0]) && named(bodies.last().expect("last")));
    let told = |b: &Value| b["system"].to_string().contains("never `sleep`");
    assert!(!told(&bodies[0]) && told(bodies.last().expect("last")));
    let sent = bodies.last().expect("last")["messages"].to_string();
    assert!(sent.contains("unknown tool remind"));
    assert!(sent.contains("[Reminder you set 0 s ago] look now"));
    assert!(sent.contains("between 10 and 86400"));
    assert_eq!(reminders.waiting().len(), 1);
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn undo_goes_back_turn_by_turn_and_tells_the_model() {
    let dir = temp_dir("undo");
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).expect("mkdir");
    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .status();
    assert!(init.is_ok_and(|s| s.success()));
    std::fs::write(repo.join("f"), "0").expect("write");
    let (base, bodies) = serve(vec![
        bash("echo 1 > f"),
        Reply::Text("a"),
        bash("echo 2 > f"),
        bash("echo 3 > f; echo x > g"),
        Reply::Text("b"),
        Reply::Text("no tools"),
        Reply::Text("c"),
    ])
    .await;
    let log = SessionLog::create(&dir.join("sessions")).expect("log");
    let mut a = agent(&base, &repo, Approval::Yes, Some(log));
    a.undo().await.expect_err("nothing yet");
    for prompt in ["one", "two", "three"] {
        a.run_turn(prompt.into()).await.expect("turn");
    }
    let read = || std::fs::read_to_string(repo.join("f")).expect("read");
    assert_eq!(a.undo().await.expect("undo").restored, ["f", "g"]);
    assert_eq!(read(), "1\n");
    assert_eq!(a.undo().await.expect("undo").restored, ["f"]);
    assert_eq!(read(), "0");
    a.undo().await.expect_err("nothing left");
    a.run_turn("four".into()).await.expect("turn");
    let bodies = bodies.lock().expect("lock");
    let last = shape(&bodies[6]).pop().expect("prompt");
    assert_eq!(last.1.len(), 3);
    assert!(last.1[0].starts_with("[The user undid file changes."));
    assert_eq!(last.1[2], "four");
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn rewind_takes_back_conversation_and_files() {
    let dir = temp_dir("rewind");
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).expect("mkdir");
    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .status();
    assert!(init.is_ok_and(|s| s.success()));
    std::fs::write(repo.join("f"), "0").expect("write");
    let (base, bodies) = serve(vec![
        bash("echo 1 > f"),
        Reply::Text("a"),
        Reply::Text("no tools"),
        bash("echo 3 > f"),
        bash("sleep 60"),
        Reply::Text("again"),
        bash("echo 5 > f"),
        Reply::Text("e"),
        Reply::Text("resumed"),
    ])
    .await;
    let sessions = dir.join("sessions");
    let log = SessionLog::create(&sessions).expect("log");
    let id = log.id().to_owned();
    let mut a = agent(&base, &repo, Approval::Yes, Some(log));
    let read = || std::fs::read_to_string(repo.join("f")).expect("read");
    let texts = |a: &Agent| {
        let all = a.prompts().into_iter();
        all.map(|p| p.text.to_string()).collect::<Vec<_>>()
    };
    a.rewind(0).await.expect_err("nothing to go back to");
    a.run_turn("one".into()).await.expect("turn");
    a.run_turn("two".into()).await.expect("turn");
    let stopped = tokio::time::timeout(Duration::from_secs(2), a.run_turn("three".into()));
    stopped.await.expect_err("stopped");
    a.run_turn("four".into()).await.expect("turn");
    assert_eq!(texts(&a), ["one", "two", "three", "four"]);
    assert_eq!(read(), "3\n");

    // The turn that was stopped is still open, and "four" changed no files.
    let back = a.rewind(3).await.expect("rewind");
    assert_eq!(
        (&*back.text, back.files.expect("files").restored),
        ("four", vec![])
    );
    // Two changed none itself, but three did after it.
    let back = a.rewind(1).await.expect("rewind");
    assert_eq!(
        (&*back.text, back.files.expect("files").restored),
        ("two", vec!["f".to_owned()])
    );
    assert_eq!(
        (texts(&a), read()),
        (vec!["one".to_owned()], "1\n".to_owned())
    );
    a.run_turn("five".into()).await.expect("turn");
    assert_eq!(read(), "5\n");
    drop(a);

    let (log, history) = SessionLog::open(&sessions, &id).expect("open");
    let mut a = Agent::new(AgentConfig {
        log: Some(log),
        history,
        ..config(&base, &repo, Mode::Code, "claude".into())
    });
    let found = a.prompts();
    assert!(found.iter().all(|p| p.resumed));
    assert_eq!(texts(&a), ["one", "five"]);
    let back = a.rewind(1).await.expect("rewind");
    assert_eq!(
        (&*back.text, back.files.expect("files").restored),
        ("five", vec![])
    );
    a.run_turn("six".into()).await.expect("turn");
    let first = a.rewind(0).await.expect("rewind");
    assert_eq!((&*first.text, texts(&a).len()), ("one", 0));
    let bodies = bodies.lock().expect("lock");
    // The request for "five": nothing of two, three and four, and no word that they were stopped.
    let sent = shape(&bodies[6]);
    let last = sent.last().expect("prompt");
    assert_eq!((sent.len(), &last.1[..]), (5, &["five".to_owned()][..]));
    assert_eq!(shape(&bodies[8]).last().expect("prompt").1, ["six"]);
    drop(bodies);
    drop(a);
    let (_, history) = SessionLog::open(&sessions, &id).expect("open");
    assert!(history.is_empty());
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn rewind_says_when_a_snapshot_is_missing() {
    let dir = temp_dir("rewind-lost");
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).expect("mkdir");
    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .status();
    assert!(init.is_ok_and(|s| s.success()));
    let (base, _) = serve(vec![Reply::Text("a"), bash("echo 1 > f"), Reply::Text("b")]).await;
    let sessions = dir.join("sessions");
    let log = SessionLog::create(&sessions).expect("log");
    // In the place of the private git directory.
    let outputs = sessions.join(log.id());
    std::fs::create_dir_all(&outputs).expect("mkdir");
    std::fs::write(outputs.join("undo.git"), "").expect("write");
    let mut a = agent(&base, &repo, Approval::Yes, Some(log));
    a.run_turn("one".into()).await.expect("turn");
    a.run_turn("two".into()).await.expect("turn");
    for text in ["two", "one"] {
        let back = a.rewind(a.prompts().len() - 1).await.expect("rewind");
        assert_eq!(&*back.text, text);
        assert!(back.files.is_err(), "{text}: {:?}", back.files);
    }
    assert!(repo.join("f").exists());
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn a_profile_can_shorten_the_output_of_failed_commands() {
    let dir = temp_dir("tuned");
    let print = "seq 1 2000 | tr '\\n' ' '";
    let (base, bodies) = serve(vec![
        bash(print),
        bash(&format!("{print}; exit 1")),
        Reply::Text("ok"),
    ])
    .await;
    let log = SessionLog::create(&dir.join("sessions")).expect("log");
    let mut a = Agent::new(AgentConfig {
        log: Some(log),
        profile: qwea_agent::Profile::parse("[bash]\nfailed_stdout = 1000").expect("profile"),
        meter: Arc::default(),
        ..config(&base, &dir, Mode::Code, "claude".into())
    });
    a.run_turn("go".into()).await.expect("turn");
    let bodies = bodies.lock().expect("lock");
    let text = |i: usize| {
        results(&bodies[i])[0]["content"]
            .as_str()
            .expect("text")
            .to_owned()
    };
    assert!(text(1).contains(" 1000 ") && !text(1).contains("full output"));
    assert!(text(2).len() < 1400 && text(2).contains("[full output: "));
    assert!(text(2).contains("1 2 3 ") && text(2).contains(" 2000"));
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn resume_skips_events_even_unknown_ones() {
    let dir = temp_dir("resume-events");
    let sessions = dir.join("sessions");
    let (base, _) = serve(vec![bash("echo hi"), Reply::Text("done")]).await;
    let log = SessionLog::create(&sessions).expect("log");
    let id = log.id().to_owned();
    let mut a = agent(&base, &dir, Approval::Yes, Some(log));
    a.run_turn("go".into()).await.expect("turn");
    drop(a);
    let path = sessions.join(format!("{id}.jsonl"));
    let mut text = std::fs::read_to_string(&path).expect("read");
    text.push_str(
        "{\"ts\":1,\"event\":\"from_the_future\",\"x\":[1]}\n{\"ts\":2,\"event\":\"tool_\u{e9}",
    );
    // Cut inside a character, as a full disk can.
    let cut = &text.as_bytes()[..text.len() - 1];
    std::fs::write(&path, cut).expect("write");
    let (log, history) = SessionLog::open(&sessions, &id).expect("open");
    assert_eq!(history.len(), 4);
    assert!(log.torn());
    drop(log);
    let (log, history) = SessionLog::open(&sessions, &id).expect("reopen");
    assert_eq!(history.len(), 4);
    assert!(!log.torn());
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn failure_after_a_tool_call_keeps_a_consistent_history() {
    let dir = temp_dir("midfail");
    // Call 2 is rejected (400, not transient); the next turn must still be a valid request.
    let (base, bodies) = serve(vec![
        bash("echo hi"),
        Reply::Status(400),
        Reply::Text("recovered"),
    ])
    .await;
    let log = SessionLog::create(&dir.join("sessions")).expect("log");
    let id = log.id().to_owned();
    let mut a = agent(&base, &dir, Approval::Yes, Some(log));
    let err = a.run_turn("first".into()).await.expect_err("rejected");
    assert!(!err.is_transient());
    a.run_turn("second".into()).await.expect("turn");

    // Both messages can be gone back to, also the one that follows the results.
    assert_eq!(a.prompts().len(), 2);
    let bodies = bodies.lock().expect("lock");
    let msgs = bodies[2]["messages"].as_array().expect("messages");
    let kinds: Vec<_> = msgs
        .iter()
        .map(|m| {
            m["content"]
                .as_array()
                .expect("content")
                .iter()
                .map(|b| b["type"].as_str().expect("type"))
                .collect::<Vec<_>>()
                .join("+")
        })
        .collect();
    assert_eq!(kinds, ["text", "tool_use", "tool_result+text+text"]);

    drop(a);
    let (_, history) = SessionLog::open(&dir.join("sessions"), &id).expect("open");
    assert_eq!(
        roles_and_kinds(&history),
        [
            "user:text",
            "assistant:tool_use",
            "user:tool_result",
            "user:text",
            "assistant:text"
        ]
    );
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn unknown_tool_is_an_error_result() {
    let dir = temp_dir("unknown");
    let call = Reply::Tools(vec![("spawn_agent", "{}".to_owned())]);
    let (base, bodies) = serve(vec![call, Reply::Text("ok")]).await;
    let mut a = agent(&base, &dir, Approval::Yes, None);
    a.run_turn("x".into()).await.expect("turn");
    let r = results(&bodies.lock().expect("lock")[1]);
    assert_eq!(r[0]["content"], "unknown tool spawn_agent");
    assert_eq!(r[0]["is_error"], true);
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

fn tool(name: &'static str, input: serde_json::Value) -> (&'static str, String) {
    (name, input.to_string())
}

#[tokio::test]
async fn results_follow_the_order_of_the_calls() {
    let dir = temp_dir("order");
    let calls = Reply::Tools(vec![
        tool(
            "bash",
            serde_json::json!({ "command": "sleep 0.3; echo slow" }),
        ),
        tool("bash", serde_json::json!({ "command": "echo fast" })),
        tool("nope", serde_json::json!({})),
    ]);
    let (base, bodies) = serve(vec![calls, Reply::Text("ok")]).await;
    let mut a = agent(&base, &dir, Approval::Yes, None);
    a.run_turn("x".into()).await.expect("turn");
    let r = results(&bodies.lock().expect("lock")[1]);
    let ids: Vec<_> = r
        .iter()
        .map(|b| b["tool_use_id"].as_str().expect("id"))
        .collect();
    assert_eq!(ids, ["tu_0", "tu_1", "tu_2"]);
    assert!(r[0]["content"].as_str().expect("c").contains("slow"));
    assert!(r[1]["content"].as_str().expect("c").contains("fast"));
    assert_eq!(r[2]["content"], "unknown tool nope");
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

/// Run one tool call through the loop and return the content of its result.
async fn run_tool(dir: &Path, name: &'static str, input: serde_json::Value) -> (String, bool) {
    let (base, bodies) = serve(vec![
        Reply::Tools(vec![tool(name, input)]),
        Reply::Text("ok"),
    ])
    .await;
    let mut a = agent(&base, dir, Approval::Yes, None);
    a.run_turn("x".into()).await.expect("turn");
    let r = results(&bodies.lock().expect("lock")[1]);
    (
        r[0]["content"].as_str().expect("content").to_owned(),
        r[0]["is_error"] == true,
    )
}

#[tokio::test]
async fn read_numbers_lines_and_explains_empty_results() {
    let dir = temp_dir("read");
    std::fs::write(dir.join("a.txt"), "one\ntwo\nthree\n").expect("write");
    std::fs::write(dir.join("empty.txt"), "").expect("write");
    std::fs::write(dir.join("nul.bin"), b"ab\0cd").expect("write");
    let read = |v| run_tool(&dir, "read", v);
    assert_eq!(
        read(serde_json::json!({"path":"a.txt","offset":2,"limit":1}))
            .await
            .0,
        "2\ttwo\n"
    );
    assert_eq!(
        read(serde_json::json!({"path":"empty.txt"})).await.0,
        "(empty file)"
    );
    assert!(
        read(serde_json::json!({"path":"a.txt","offset":9}))
            .await
            .0
            .contains("past the end")
    );
    assert_eq!(
        read(serde_json::json!({"path":"nul.bin"})).await,
        ("binary file".into(), true)
    );
    assert!(read(serde_json::json!({"path":"missing"})).await.1);
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

fn git_dir(name: &str) -> PathBuf {
    let dir = temp_dir(name);
    std::fs::create_dir_all(dir.join(".git")).expect("mkdir");
    std::fs::create_dir_all(dir.join("src")).expect("mkdir");
    std::fs::write(dir.join(".gitignore"), "*.gen.rs\ntarget/\n").expect("write");
    std::fs::write(dir.join("src/a.rs"), "fn needle() {}\n").expect("write");
    std::fs::write(dir.join("src/b.txt"), "needle\n").expect("write");
    std::fs::write(dir.join("src/x.gen.rs"), "needle\n").expect("write");
    std::fs::create_dir_all(dir.join("target")).expect("mkdir");
    std::fs::write(dir.join("target/t.rs"), "needle\n").expect("write");
    dir
}

#[tokio::test]
async fn grep_and_glob_respect_ignore_rules_also_with_a_glob() {
    let dir = git_dir("search");
    let (all, err) = run_tool(&dir, "grep", serde_json::json!({"pattern":"needle"})).await;
    assert!(!err);
    assert_eq!(all, "src/a.rs:1:fn needle() {}\nsrc/b.txt:1:needle\n");
    for glob in ["*.rs", "**/*.rs", "*"] {
        let (out, _) = run_tool(
            &dir,
            "grep",
            serde_json::json!({"pattern":"needle","glob":glob}),
        )
        .await;
        assert!(
            !out.contains("x.gen.rs") && !out.contains("target"),
            "{glob}: {out}"
        );
        assert!(out.contains("src/a.rs"), "{glob}: {out}");
    }
    let (out, _) = run_tool(
        &dir,
        "grep",
        serde_json::json!({"pattern":"needle","glob":"**/*.rs"}),
    )
    .await;
    assert!(!out.contains("b.txt"));
    let (out, _) = run_tool(&dir, "glob", serde_json::json!({"pattern":"**/*.rs"})).await;
    assert_eq!(out, "src/a.rs");
    let (out, _) = run_tool(
        &dir,
        "glob",
        serde_json::json!({"pattern":"*.rs","path":"src"}),
    )
    .await;
    assert_eq!(out, "src/a.rs");
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn search_in_a_missing_directory_is_an_error() {
    let dir = temp_dir("nodir");
    for (tool, input) in [
        ("grep", serde_json::json!({"pattern":"x","path":"nope"})),
        ("glob", serde_json::json!({"pattern":"*","path":"nope"})),
    ] {
        let (out, err) = run_tool(&dir, tool, input).await;
        assert!(err && out.starts_with("nope:"), "{tool}: {out}");
    }
    let (out, err) = run_tool(&dir, "grep", serde_json::json!({"pattern":"("})).await;
    assert!(err && out.starts_with("invalid regex"), "{out}");
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn tool_input_cut_by_max_tokens_ends_the_turn_cleanly() {
    let dir = temp_dir("cut");
    let (base, bodies) = serve(vec![Reply::CutTool, Reply::Text("next")]).await;
    let log = SessionLog::create(&dir.join("sessions")).expect("log");
    let id = log.id().to_owned();
    let mut a = agent(&base, &dir, Approval::Yes, Some(log));
    let s = a.run_turn("write".into()).await.expect("turn");
    assert_eq!(&*s.text, "writing");
    a.run_turn("again".into()).await.expect("turn");
    let kinds: Vec<_> = bodies.lock().expect("lock")[1]["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .map(|m| m["content"][0]["type"].as_str().expect("type").to_owned())
        .collect();
    assert_eq!(kinds, ["text", "text", "text"]);
    drop(a);
    let (_, history) = SessionLog::open(&dir.join("sessions"), &id).expect("open");
    assert_eq!(
        roles_and_kinds(&history),
        ["user:text", "assistant:text", "user:text", "assistant:text"]
    );
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn chat_mode_after_code_mode_sends_tool_blocks_as_text() {
    let dir = temp_dir("chat-after-code");
    let (base, bodies) = serve(vec![
        bash("echo hi"),
        Reply::Text("done"),
        Reply::Text("chat"),
    ])
    .await;
    let mut a = agent(&base, &dir, Approval::Yes, None);
    a.run_turn("go".into()).await.expect("turn");
    a.set_mode(Mode::Chat);
    a.run_turn("now just talk".into()).await.expect("chat turn");
    let bodies = bodies.lock().expect("lock");
    let last = &bodies[2];
    assert!(last.get("tools").is_none(), "chat offers no tools");
    let text = last["messages"].to_string();
    assert!(
        !text.contains("\"tool_use\"") && !text.contains("\"tool_result\""),
        "{text}"
    );
    assert!(
        text.contains("[tool call bash:") && text.contains("[tool result]"),
        "{text}"
    );
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn parent_gitignore_does_not_hide_the_repository() {
    let dir = temp_dir("parent-ignore");
    std::fs::write(dir.join(".gitignore"), "*\n").expect("write");
    let repo = dir.join("repo");
    std::fs::create_dir_all(repo.join(".git")).expect("mkdir");
    std::fs::write(repo.join("a.rs"), "needle\n").expect("write");
    let (out, err) = run_tool(&repo, "grep", serde_json::json!({"pattern":"needle"})).await;
    assert!(!err && out == "a.rs:1:needle\n", "{out}");
    let (out, _) = run_tool(&repo, "glob", serde_json::json!({"pattern":"*.rs"})).await;
    assert_eq!(out, "a.rs");
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn grep_of_one_file_applies_the_glob_to_its_name() {
    let dir = temp_dir("onefile");
    std::fs::write(dir.join("a.rs"), "needle\n").expect("write");
    let hit = serde_json::json!({"pattern":"needle","path":"a.rs","glob":"*.rs"});
    assert_eq!(run_tool(&dir, "grep", hit).await.0, "a.rs:1:needle\n");
    let miss = serde_json::json!({"pattern":"needle","path":"a.rs","glob":"*.txt"});
    assert_eq!(run_tool(&dir, "grep", miss).await.0, "no matches");
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn detached_holder_of_the_pipes_does_not_hide_the_exit_status() {
    let dir = temp_dir("detached");
    // `setsid` leaves the process group, so the pipes stay open after the shell exits.
    let (out, err) = run_tool(
        &dir,
        "bash",
        serde_json::json!({"command":"setsid sleep 4 & echo started; exit 3","timeout_secs":30}),
    )
    .await;
    assert!(err && out.starts_with("exit: 3\n"), "{out}");
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

fn spawn(task: &str) -> (&'static str, String) {
    tool("spawn_agent", serde_json::json!({ "task": task }))
}

#[tokio::test]
async fn workers_run_in_parallel_and_report_in_call_order() {
    let dir = temp_dir("workers");
    let barrier = Arc::new(Barrier::new(2));
    let calls = Reply::Tools(vec![spawn("one"), spawn("two")]);
    let (base, bodies) = serve_with(vec![calls, Reply::Text("all done")], Some(barrier)).await;
    let mut a = agent_with(
        &base,
        &dir,
        Approval::Yes,
        None,
        Mode::Orchestrate,
        "claude".into(),
    );
    let s = a.run_turn("go".into()).await.expect("turn");
    assert_eq!(&*s.text, "all done");
    // 3 output tokens per scripted reply: 2 orchestrator calls and 2 worker calls.
    assert_eq!(s.counts.output, 12, "worker tokens count in the turn");
    assert_eq!(a.total().output, 12, "and in the agent total");
    let bodies = bodies.lock().expect("lock");
    let orchestrator = bodies
        .iter()
        .filter(|b| {
            b["system"][0]["text"]
                .as_str()
                .is_some_and(|t| t.starts_with("You are qwea in orchestrator"))
        })
        .collect::<Vec<_>>();
    assert_eq!(orchestrator.len(), 2);
    let r = results(orchestrator[1]);
    let ids: Vec<_> = r
        .iter()
        .map(|b| b["tool_use_id"].as_str().expect("id"))
        .collect();
    assert_eq!(ids, ["tu_0", "tu_1"]);
    let mut texts: Vec<_> = r
        .iter()
        .map(|b| b["content"].as_str().expect("c"))
        .collect();
    texts.sort_unstable();
    assert_eq!(texts, ["w1", "w2"]);
    let worker = bodies
        .iter()
        .find(|b| {
            b["system"][0]["text"]
                .as_str()
                .is_some_and(|t| t.starts_with("You are qwea, a coding"))
        })
        .expect("worker request");
    assert!(
        !worker["tools"].to_string().contains("spawn_agent"),
        "no nesting"
    );
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn a_worker_that_fails_leaves_its_session_and_its_cost() {
    // The request after its command is refused, or its command never ends.
    for (name, command, timeout) in [("refused", "echo hi", 60_000), ("late", "sleep 20", 400)] {
        let dir = temp_dir(&format!("worker-{name}"));
        let script = [Reply::Tools(vec![spawn("one")]), bash(command)]
            .into_iter()
            .chain((name == "refused").then_some(Reply::Status(400)))
            .chain([Reply::Text("done")]);
        let (base, _) = serve(script.collect()).await;
        let sessions = dir.join("sessions");
        let log = SessionLog::create(&sessions).expect("log");
        let id = log.id().to_owned();
        let mut a = Agent::new(AgentConfig {
            log: Some(log),
            worker_timeout: Duration::from_millis(timeout),
            ..config(&base, &dir, Mode::Orchestrate, "claude".into())
        });
        let s = a.run_turn("go".into()).await.expect("turn");
        assert_eq!(
            s.counts.output, 9,
            "{name}: two calls and one of the worker"
        );

        let named = |dir: &Path, id: &str, name: &str| {
            let mut all = events(dir, id);
            all.retain(|e| e["event"] == name);
            all
        };
        let end = named(&sessions, &id, "tool_end").remove(0);
        assert_eq!(
            (&end["error"], &end["tokens"]["output"]),
            (&true.into(), &3.into())
        );
        let (dir_of, worker) = (sessions.join(&id).join("workers"), end["session"].as_str());
        let worker = |name| named(&dir_of, worker.expect("session"), name);
        assert_eq!(worker("call").len(), 1);
        assert_eq!(worker("tool_start")[0]["name"], "bash");
        // A start without its end was interrupted.
        assert_eq!(worker("turn_end").len(), usize::from(name == "refused"));
        drop(a);
        let (_, history) = SessionLog::open(&sessions, &id).expect("resume");
        assert_eq!(
            history.len(),
            4,
            "the worker's messages are not the parent's"
        );
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}

/// Records its argv, stdin and env; prints a `result` line, or hangs with a helper when `hang`
/// exists.
const FAKE_CLAUDE: &str = r#"#!/bin/sh
d=$(dirname "$0")
printf '%s\n' "$@" > "$d/args"
cat > "$d/stdin"
env > "$d/env"
# A helper in the same group: only a group kill ends it.
if [ -f "$d/hang" ]; then sleep 30 </dev/null >/dev/null 2>&1 & echo $! > "$d/pid"; wait; fi
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"I look."}]}}'
echo '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t0","name":"Read","input":{"file_path":"a.txt"}}]}}'
echo '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls nope"}}],"usage":{"input_tokens":40,"output_tokens":2}}}'
echo '{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t0","content":"one line"}]}}'
echo '{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","is_error":true,"content":"Exit code 2"}]}}'
echo '{"type":"result","is_error":false,"result":"ok"}'
"#;

/// One shared script, written atomically, so no test executes a file another thread still has
/// open for writing (ETXTBSY). Each test links to it from its own directory, where `$0` points.
static SCRIPT_PATH: LazyLock<PathBuf> = LazyLock::new(|| {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fake-claude");
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, FAKE_CLAUDE).expect("write");
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    std::fs::rename(&tmp, &path).expect("rename");
    path
});

fn fake_claude(dir: &Path) -> PathBuf {
    let link = dir.join("claude");
    std::os::unix::fs::symlink(&*SCRIPT_PATH, &link).expect("symlink");
    link
}

fn claude_call() -> Reply {
    Reply::Tools(vec![tool(
        "spawn_agent",
        serde_json::json!({"task":"x","backend":"claude-code"}),
    )])
}

#[tokio::test]
async fn native_workers_call_mcp_tools_and_the_orchestrator_knows() {
    const SERVER: &str = r#"
while read -r l; do
  id=$(printf %s "$l" | sed 's/.*"id":\([0-9]*\).*/\1/')
  case "$l" in
  *'"initialize"'*) r='{}' ;;
  *'"tools/list"'*) r='{"tools":[{"name":"page","inputSchema":{"type":"object"}}]}' ;;
  *'"tools/call"'*) r='{"content":[{"type":"text","text":"a page"}]}' ;;
  *) continue ;;
  esac
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$r"
done"#;
    let dir = temp_dir("worker-mcp");
    let config = dir.join("mcp.json");
    let server = serde_json::json!({ "command": "sh", "args": ["-c", SERVER] });
    let text = serde_json::json!({ "mcpServers": { "web": server } }).to_string();
    std::fs::write(&config, text).expect("write");
    let (mcp, notes) = qwea_agent::Mcp::start(&config, &dir, None).await;
    assert_eq!(notes, ["mcp: web (1 tool)"]);
    let (base, bodies) = serve(vec![
        Reply::Tools(vec![tool(
            "spawn_agent",
            serde_json::json!({"title":"t","task":"look"}),
        )]),
        Reply::Tools(vec![tool("web_page", serde_json::json!({}))]),
        Reply::Text("seen"),
        Reply::Text("done"),
    ])
    .await;
    let claude = "claude".into();
    let mut a = agent_with(&base, &dir, Approval::Yes, None, Mode::Orchestrate, claude);
    a.set_mcp(mcp);
    a.run_turn("go".into()).await.expect("turn");
    let bodies = bodies.lock().expect("lock");
    let has = |i: usize| {
        let tools = bodies[i]["tools"].as_array().expect("tools");
        let told = bodies[i]["system"].to_string().contains("web_page");
        (tools.iter().any(|t| t["name"] == "web_page"), told)
    };
    assert_eq!((has(0), has(1)), ((false, true), (true, false)));
    assert_eq!(results(&bodies[2])[0]["content"], "a page");
    assert_eq!(results(&bodies[3])[0]["content"], "seen");
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn claude_code_worker_runs_the_cli() {
    let dir = temp_dir("claude");
    let claude = fake_claude(&dir);
    let (base, bodies) = serve(vec![claude_call(), Reply::Text("done")]).await;
    let mut a = agent_with(&base, &dir, Approval::Yes, None, Mode::Orchestrate, claude);
    a.run_turn("go".into()).await.expect("turn");
    let r = results(&bodies.lock().expect("lock")[1]);
    assert_eq!(
        (r[0]["content"].as_str(), r[0]["is_error"] == true),
        (Some("ok"), false)
    );
    let args = std::fs::read_to_string(dir.join("args")).expect("args");
    let args: Vec<_> = args.lines().collect();
    assert!(
        args.windows(2)
            .any(|w| w == ["--permission-mode", "acceptEdits"]),
        "{args:?}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("stdin")).expect("stdin"),
        "x"
    );
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

/// What a UI was told about sub-agents, by number: without reasoning and the times of steps,
/// which a session does not keep.
fn of_workers(rx: &mut tokio::sync::mpsc::UnboundedReceiver<UiEvent>) -> BTreeMap<u32, String> {
    let mut all = BTreeMap::<u32, String>::new();
    while let Ok(e) = rx.try_recv() {
        let (n, text) = match e {
            UiEvent::WorkerStart {
                worker,
                title,
                task,
                model,
                window,
            } => (worker, format!("{title}|{task}|{model}|{window:?}\n")),
            UiEvent::WorkerRun { worker } => (worker, "run\n".into()),
            UiEvent::WorkerEnd { worker, ms, error } => {
                (worker, format!("end {} {error:?}\n", ms.is_some()))
            }
            UiEvent::Worker { worker, event } => match *event {
                UiEvent::Text(t) => (worker, t.into()),
                UiEvent::Step { name, what, .. } => (worker, format!("{name} {what}\n")),
                UiEvent::StepEnd { is_error, note, .. } => (worker, format!("{is_error} {note}\n")),
                UiEvent::Thinking => continue,
                e => panic!("{e:?}"),
            },
            UiEvent::Line {
                worker: Some(n),
                line,
            } => (n, format!("{line}\n")),
            _ => continue,
        };
        all.entry(n).or_default().push_str(&text);
    }
    all
}

#[tokio::test]
async fn a_resumed_session_shows_its_last_sub_agents_as_they_were() {
    let dir = temp_dir("past-agents");
    let claude = fake_claude(&dir);
    let both = Reply::Tools(vec![
        tool(
            "spawn_agent",
            serde_json::json!({"title":"Say hi","task":"one"}),
        ),
        tool(
            "spawn_agent",
            serde_json::json!({"task":"two\nmore","backend":"claude-code"}),
        ),
    ]);
    let script = vec![
        claude_call(),
        Reply::Text("an earlier turn"),
        both,
        bash("echo hi"),
        Reply::Text("said"),
        Reply::Text("all done"),
        Reply::Text("a turn without sub-agents"),
    ];
    let (base, _) = serve(script).await;
    let sessions = dir.join("sessions");
    let log = SessionLog::create(&sessions).expect("log");
    let id = log.id().to_owned();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let ui = |log, history| AgentConfig {
        log: Some(log),
        history,
        sink: Sink::Channel {
            tx: tx.clone(),
            worker: None,
        },
        ..config(&base, &dir, Mode::Orchestrate, claude.clone())
    };
    let mut a = Agent::new(ui(log, Vec::new()));
    a.run_turn("before".into()).await.expect("turn");
    assert_eq!(of_workers(&mut rx).len(), 1);
    a.run_turn("go".into()).await.expect("turn");
    let live = of_workers(&mut rx);
    a.run_turn("thanks".into()).await.expect("turn");
    drop(a);
    let (log, history) = SessionLog::open(&sessions, &id).expect("resume");
    Agent::new(ui(log, history)).replay();
    let mut used = BTreeMap::new();
    let (tx2, mut rx2) = tokio::sync::mpsc::unbounded_channel();
    while let Ok(e) = rx.try_recv() {
        if let UiEvent::Usage {
            worker: Some(n),
            counts,
        } = &e
        {
            used.insert(*n, counts.input);
        }
        tx2.send(e).expect("send");
    }
    assert_eq!(of_workers(&mut rx2), live);
    assert_eq!(
        live.values().collect::<Vec<_>>(),
        [
            "Say hi|one|m|Some(200000)\nrun\nbash echo hi\nfalse hi\nsaidend true None\n",
            "two|two\nmore|Claude Code|None\nrun\nI look.\nread a.txt\nbash ls nope\nfalse 1 line\ntrue exit 2\nend true None\n",
        ]
    );
    assert_eq!(used[&3], 42, "what claude counted");
    let e = events(&sessions, &id);
    let ends = e.iter().filter(|e| e["event"] == "tool_end");
    assert!(ends.clone().count() == 3 && ends.clone().all(|e| e["session"].is_string()));
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn interrupted_and_queued_sub_agents_are_shown_as_stopped() {
    let dir = temp_dir("stopped-agents");
    let claude = fake_claude(&dir);
    std::fs::write(dir.join("hang"), "").expect("write");
    let job = |t: &str| {
        tool(
            "spawn_agent",
            serde_json::json!({"task":t,"backend":"claude-code"}),
        )
    };
    let (base, _) = serve(vec![Reply::Tools(vec![job("one"), job("two")])]).await;
    let sessions = dir.join("sessions");
    let log = SessionLog::create(&sessions).expect("log");
    let id = log.id().to_owned();
    let mut a = Agent::new(AgentConfig {
        log: Some(log),
        max_workers: std::num::NonZeroUsize::MIN,
        ..config(&base, &dir, Mode::Orchestrate, claude.clone())
    });
    let cut = tokio::time::timeout(Duration::from_secs(1), a.run_turn("go".into())).await;
    assert!(cut.is_err(), "the first one hangs, the turn is cut");
    drop(a);
    let (log, history) = SessionLog::open(&sessions, &id).expect("resume");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    Agent::new(AgentConfig {
        log: Some(log),
        history,
        sink: Sink::Channel { tx, worker: None },
        ..config(&base, &dir, Mode::Orchestrate, claude)
    })
    .replay();
    let stopped = "end false Some(\"stopped before it finished\")\n";
    assert_eq!(
        of_workers(&mut rx).into_values().collect::<Vec<_>>(),
        [
            format!("one|one|Claude Code|None\nrun\n{stopped}"),
            format!("two|two|Claude Code|None\n{stopped}"),
        ]
    );
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn cancelled_turn_kills_the_worker_process_group() {
    let dir = temp_dir("cancel");
    let claude = fake_claude(&dir);
    std::fs::write(dir.join("hang"), "").expect("write");
    let (base, _) = serve(vec![claude_call()]).await;
    let mut a = agent_with(&base, &dir, Approval::Yes, None, Mode::Orchestrate, claude);
    let cancelled = tokio::time::timeout(Duration::from_secs(1), a.run_turn("go".into())).await;
    assert!(cancelled.is_err(), "the worker hangs, the turn is cut");
    let pid = std::fs::read_to_string(dir.join("pid")).expect("pid");
    let stat = format!("/proc/{}/stat", pid.trim());
    for _ in 0..50 {
        // Gone, or a zombie waiting for init to reap it.
        if std::fs::read_to_string(&stat).map_or(true, |s| s.contains(") Z")) {
            return std::fs::remove_dir_all(&dir).expect("cleanup");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("worker {pid} still running");
}

#[tokio::test]
async fn the_model_learns_that_the_user_stopped_it() {
    let dir = temp_dir("stopped");
    let script = vec![bash("sleep 30"), Reply::Text("a"), Reply::Text("b")];
    let (base, bodies) = serve(script).await;
    let mut a = agent(&base, &dir, Approval::Yes, None);
    let cut = tokio::time::timeout(Duration::from_secs(1), a.run_turn("build".into())).await;
    assert!(cut.is_err(), "the command hangs, the turn is cut");
    a.run_turn("hello".into()).await.expect("turn");
    a.run_turn("again".into()).await.expect("turn");
    let bodies = bodies.lock().expect("lock");
    let blocks = &bodies[1]["messages"][0]["content"];
    assert_eq!(blocks[0]["text"], "build");
    let note = blocks[1]["text"].as_str().expect("note");
    assert!(note.starts_with("[The user stopped you here."));
    assert_eq!(blocks[2]["text"], "hello");
    let told = bodies[2].to_string().matches("stopped you here").count();
    assert_eq!(told, 1, "only after the turn that was stopped");
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn worker_timeout_ends_a_hanging_claude_and_reports_it() {
    let dir = temp_dir("worker-timeout");
    let claude = fake_claude(&dir);
    std::fs::write(dir.join("hang"), "").expect("write");
    let (base, bodies) = serve(vec![claude_call(), Reply::Text("done")]).await;
    let mut a = Agent::new(AgentConfig {
        worker_timeout: Duration::from_secs(1),
        ..config(&base, &dir, Mode::Orchestrate, claude)
    });
    a.run_turn("go".into()).await.expect("turn");
    let r = results(&bodies.lock().expect("lock")[1]);
    assert_eq!(r[0]["is_error"], true);
    assert_eq!(r[0]["content"], "worker timed out after 1s");
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

fn system_text(body: &Value) -> &str {
    body["system"][0]["text"].as_str().expect("system text")
}

fn styled(base: &str, dir: &Path, mode: Mode, styles: &str) -> Agent {
    Agent::new(AgentConfig {
        styles: styles.parse().expect("styles"),
        ..config(base, dir, mode, "claude".into())
    })
}

#[tokio::test]
async fn styles_follow_the_mode_prompt_and_can_be_switched_off() {
    let dir = temp_dir("styles");
    let (base, bodies) = serve(vec![Reply::Text("a"), Reply::Text("b"), Reply::Text("c")]).await;
    let mut a = styled(&base, &dir, Mode::Code, "minimal,terse");
    a.run_turn("one".into()).await.expect("turn");
    a.set_styles(Styles::default());
    a.run_turn("two".into()).await.expect("turn");
    a.set_styles("terse".parse().expect("styles"));
    a.run_turn("three".into()).await.expect("turn");
    let bodies = bodies.lock().expect("lock");
    let s = system_text(&bodies[0]);
    let at = |needle: &str| s.find(needle).unwrap_or_else(|| panic!("{needle} in {s}"));
    assert!(
        at("You are qwea, a coding agent") < at("Style: terse")
            && at("Style: terse") < at("Style: minimal")
            && at("Style: minimal") < at("Working directory:"),
        "{s}"
    );
    assert!(!system_text(&bodies[1]).contains("Style:"));
    let third = system_text(&bodies[2]);
    assert!(third.contains("Style: terse") && !third.contains("Style: minimal"));
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn minimal_style_is_ignored_in_chat_mode() {
    let dir = temp_dir("styles-chat");
    let (base, bodies) = serve(vec![Reply::Text("a")]).await;
    let mut a = styled(&base, &dir, Mode::Chat, "terse,minimal");
    a.run_turn("hi".into()).await.expect("turn");
    let s = system_text(&bodies.lock().expect("lock")[0]).to_owned();
    assert!(
        s.contains("Style: terse") && !s.contains("Style: minimal"),
        "{s}"
    );
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn native_workers_inherit_the_styles() {
    let dir = temp_dir("styles-worker");
    let (base, bodies) = serve(vec![
        Reply::Tools(vec![spawn("task")]),
        Reply::Text("report"),
        Reply::Text("done"),
    ])
    .await;
    let mut a = styled(&base, &dir, Mode::Orchestrate, "terse,minimal");
    a.run_turn("go".into()).await.expect("turn");
    let bodies = bodies.lock().expect("lock");
    assert_eq!(bodies.len(), 3);
    let worker = system_text(&bodies[1]);
    assert!(
        worker.starts_with("You are qwea, a coding agent"),
        "{worker}"
    );
    assert!(worker.contains("Style: terse") && worker.contains("Style: minimal"));
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn another_model_goes_on_without_the_reasoning_of_the_first() {
    let dir = temp_dir("switch");
    let sessions = dir.join("sessions");
    let (first, seen_first) = serve(vec![Reply::Thought("one"), Reply::Thought("two")]).await;
    let (second, seen_second) = serve(vec![
        Reply::Thought("three"),
        Reply::Thought("four"),
        Reply::Text("five"),
    ])
    .await;
    let log = SessionLog::create(&sessions).expect("log");
    let id = log.id().to_owned();
    let client = |base: &str| Client::new(base, "k").expect("client");
    let mut a = agent(&first, &dir, Approval::Yes, Some(log));
    a.run_turn("a".into()).await.expect("turn");
    a.run_turn("b".into()).await.expect("turn");
    a.set_model(client(&second).into(), "other".into(), 100_000);
    a.run_turn("c".into()).await.expect("turn");
    a.run_turn("d".into()).await.expect("turn");
    drop(a);
    let models: Vec<_> = events(&sessions, &id)
        .iter()
        .filter(|e| e["event"] == "config")
        .map(|e| e["model"].as_str().expect("model").to_owned())
        .collect();
    assert_eq!(models, ["m", "other"]);

    let (log, history) = SessionLog::open(&sessions, &id).expect("open");
    let mut a = Agent::new(AgentConfig {
        log: Some(log),
        history,
        model: "other".into(),
        ..config(&second, &dir, Mode::Code, "claude".into())
    });
    a.run_turn("e".into()).await.expect("turn");
    drop(a);

    // The answers that still carry reasoning.
    let thoughts = |body: &Value| -> Vec<usize> {
        let messages = body["messages"].as_array().expect("messages").iter();
        let blocks = messages.enumerate().filter(|(_, m)| {
            let content = m["content"].as_array().expect("content");
            content.iter().any(|b| b["type"] == "thinking")
        });
        blocks.map(|(i, _)| i).collect()
    };
    assert_eq!(thoughts(&seen_first.lock().expect("lock")[1]), [1]);
    let seen = seen_second.lock().expect("lock").clone();
    assert_eq!(seen[0]["model"], "other");
    assert_eq!(seen[0]["messages"].as_array().expect("messages").len(), 5);
    assert_eq!(thoughts(&seen[0]), [0_usize; 0]);
    assert_eq!(thoughts(&seen[1]), [5], "its own stays");
    assert_eq!(thoughts(&seen[2]), [5, 7], "also in a resumed session");

    let (log, history) = SessionLog::open(&sessions, &id).expect("open");
    let (third, seen) = serve(vec![Reply::Text("six")]).await;
    let mut a = Agent::new(AgentConfig {
        log: Some(log),
        history,
        model: "third".into(),
        ..config(&third, &dir, Mode::Code, "claude".into())
    });
    a.run_turn("f".into()).await.expect("turn");
    let seen = seen.lock().expect("lock");
    assert_eq!(thoughts(&seen[0]), [0_usize; 0], "resumed with another");
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn compaction_follows_a_switch_and_keeps_the_reasoning_after_it() {
    let dir = temp_dir("switch-compact");
    let sessions = dir.join("sessions");
    let (base, bodies) = serve(vec![
        Reply::Thought("one"),
        Reply::Text("the summary"),
        Reply::Thought("two"),
        Reply::Text("three"),
    ])
    .await;
    let log = SessionLog::create(&sessions).expect("log");
    let id = log.id().to_owned();
    let mut a = agent(&base, &dir, Approval::Yes, Some(log));
    a.run_turn("a".into()).await.expect("turn");
    let other = Client::new(&base, "k").expect("client");
    a.set_model(other.into(), "other".into(), 100_000);
    a.compact().await.expect("compact");
    a.run_turn("b".into()).await.expect("turn");
    drop(a);
    let (log, history) = SessionLog::open(&sessions, &id).expect("open");
    let mut a = Agent::new(AgentConfig {
        log: Some(log),
        history,
        model: "other".into(),
        ..config(&base, &dir, Mode::Code, "claude".into())
    });
    a.run_turn("c".into()).await.expect("turn");
    let last = bodies.lock().expect("lock")[3]["messages"].to_string();
    assert!(last.contains("the summary"), "{last}");
    assert!(last.contains("\"signature\""), "its own stays: {last}");
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn web_pages_are_read_as_text() {
    use axum::http::header::{CONTENT_TYPE, LOCATION};
    use axum::response::Html;
    let dir = temp_dir("web");
    let html = |s: String| async move { Html(s) };
    let moved = |to: &'static str| async move { (StatusCode::FOUND, [(LOCATION, to)]) };
    let app = Router::new()
        .route(
            "/",
            get(move || html("<title>T</title><h1>Hi</h1><script>x</script>".into())),
        )
        .route(
            "/long",
            get(move || html(format!("<p>{}<p>END", "line<br>".repeat(9000)))),
        )
        .route("/near", get(move || moved("/")))
        .route("/far", get(move || moved("http://example.invalid/x")))
        .route(
            "/json",
            get(|| async { axum::Json(serde_json::json!({"a": "<b>"})) }),
        )
        .route(
            "/pdf",
            get(|| async { ([(CONTENT_TYPE, "application/pdf")], "%PDF").into_response() }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let site = format!("http://{}", listener.local_addr().expect("addr"));
    tokio::spawn(async move { axum::serve(listener, app).await });
    let fetch = |path: &str| {
        let url = format!("{site}{path}");
        let dir = &dir;
        async move { run_tool(dir, "web_fetch", serde_json::json!({ "url": url })).await }
    };
    let home = (format!("Address: {site}/\nTitle: T\n\n# Hi"), false);
    assert_eq!(fetch("/").await, home);
    assert_eq!(fetch("/near").await, home);
    let (far, _) = fetch("/far").await;
    assert!(
        far.contains("another site: http://example.invalid/x"),
        "{far}"
    );
    assert!(fetch("/json").await.0.ends_with("\n\n{\"a\":\"<b>\"}"));
    assert!(fetch("/pdf").await.1 && fetch("/none").await.0.starts_with("HTTP 404"));
    let (long, _) = fetch("/long").await;
    assert!(long.contains("[the first ") && !long.contains("END") && long.len() < 34_000);
    let (e, failed) = run_tool(
        &dir,
        "web_fetch",
        serde_json::json!({"url":"file:///etc/hosts"}),
    )
    .await;
    assert!(failed && e.contains("only http"), "{e}");
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[tokio::test]
async fn the_cost_covers_each_call_and_the_sub_agents() {
    let dir = temp_dir("cost");
    let (base, _) = serve(vec![
        Reply::Tools(vec![tool("spawn_agent", serde_json::json!({"task": "x"}))]),
        Reply::Text("report"),
        Reply::Text("done"),
    ])
    .await;
    let mut cfg = config(&base, &dir, Mode::Orchestrate, "claude".into());
    // By the call: a price can depend on its size.
    cfg.meter = Arc::new(Meter::new(Box::new(|model, _| (model == "m").then_some(5))));
    let mut a = Agent::new(cfg);
    let turn = a.run_turn("go".into()).await.expect("turn");
    let three = Cost {
        billed: 15,
        ..Cost::default()
    };
    assert_eq!((turn.cost, a.meter().total()), (three, three));
    std::fs::remove_dir_all(&dir).expect("cleanup");
}
