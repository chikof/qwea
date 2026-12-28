//! End-to-end tests of `/claude-cli`: real router over loopback, spawning a fake `claude` shell
//! script that records its argv, env, cwd and stdin and prints canned output.
#![allow(clippy::unwrap_used, missing_docs)]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use qwea_ledger::{FootprintTable, Ledger, PriceTable};
use qwea_router::{App, RouterConfig, auth, router};

/// One shared script, so no test ever executes a file another thread still has open for
/// writing (ETXTBSY). Each test links to it from its own directory, where `$0` points.
const SCRIPT: &str = r#"#!/bin/sh
d=$(dirname "$0")
printf '%s\n' "$@" > "$d/args"
env > "$d/env"
pwd > "$d/cwd"
ls -A > "$d/cwd_listing"
cat > "$d/stdin"
if env | grep -q -e '^ANTHROPIC_' -e '^CLAUDE_CODE_API_BASE_URL=' -e '^CLAUDE_CODE_USE_BEDROCK='; then
  echo 'leaked env' >&2; exit 3
fi
# Helpers start before the output, as the real CLI's tools and MCP servers do.
if [ -f "$d/grandchild" ]; then sleep 30 </dev/null >/dev/null 2>&1 & echo $! > "$d/gpid"; fi
# A leftover that keeps stdout open, as a background tool or helper could.
if [ -f "$d/holds_stdout" ]; then sleep 30 </dev/null 2>/dev/null & echo $! > "$d/gpid"; fi
case " $* " in *stream-json*) out="$d/stream.out" ;; *) out="$d/json.out" ;; esac
if [ -f "$out" ]; then cat "$out"; fi
if [ -f "$d/stderr" ]; then cat "$d/stderr" >&2; fi
echo $$ > "$d/pid"
if [ -f "$d/hang" ]; then exec sleep 30; fi
exit "$(cat "$d/exit" 2>/dev/null || echo 0)"
"#;

/// The script, at a fixed path in cargo's own scratch dir (removed by `cargo clean`), written
/// atomically so concurrent runs never see it half written.
static SCRIPT_PATH: LazyLock<PathBuf> = LazyLock::new(|| {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fake-claude");
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, SCRIPT).unwrap();
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(&tmp, &path).unwrap();
    path
});
static COUNTER: AtomicU32 = AtomicU32::new(0);

/// `parent_tool_use_id` set: a sub-agent event, which must not reach the client.
const STREAM_OUT: &str = r#"{"type":"system","subtype":"init","session_id":"s1"}
{"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_x","type":"message","role":"assistant","model":"claude-sonnet-5","content":[],"usage":{"input_tokens":25,"output_tokens":1}}},"parent_tool_use_id":null,"session_id":"s1"}
{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}},"parent_tool_use_id":null}
{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"sub"}},"parent_tool_use_id":"toolu_1"}
{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}},"parent_tool_use_id":null}
{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]},"parent_tool_use_id":null}
{"type":"stream_event","event":{"type":"content_block_stop","index":0},"parent_tool_use_id":null}
{"type":"stream_event","event":{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":42}},"parent_tool_use_id":null}
{"type":"stream_event","event":{"type":"message_stop"},"parent_tool_use_id":null}
{"type":"result","subtype":"success","is_error":false,"result":"hi","usage":{"input_tokens":25,"output_tokens":42},"total_cost_usd":0.1}
"#;

const SSE: &str = "event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_x\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-5\",\"content\":[],\"usage\":{\"input_tokens\":25,\"output_tokens\":1}}}\n\n\
event: content_block_start\n\
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n\
event: content_block_stop\n\
data: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":42}}\n\n\
event: message_stop\n\
data: {\"type\":\"message_stop\"}\n\n";

/// One line with its newline, as the CLI prints it.
const JSON_OUT: &str = "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"hello\",\"session_id\":\"s1\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5},\"total_cost_usd\":0.1}\n";

struct Harness {
    base: String,
    dir: PathBuf,
    db: PathBuf,
    http: reqwest::Client,
    user_key: String,
    admin_key: String,
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[derive(Debug)]
struct Row {
    client: String,
    account: String,
    model: String,
    status: i64,
    stream: bool,
    backend: String,
    input: i64,
    output: i64,
    cost_nusd: i64,
}

/// `extra` is spliced into `[server]`, `cli` into `[claude_cli]`.
async fn start(server: &str, cli: &str) -> Harness {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "claude-cli-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::os::unix::fs::symlink(&*SCRIPT_PATH, dir.join("claude")).unwrap();
    std::fs::write(dir.join("stream.out"), STREAM_OUT).unwrap();
    std::fs::write(dir.join("json.out"), JSON_OUT).unwrap();
    let (user_key, user_hash) = auth::generate();
    let (admin_key, admin_hash) = auth::generate();
    let cfg: RouterConfig = toml::from_str(&format!(
        "[server]\n{server}\n\
         [claude_cli]\nbinary = \"{}\"\n{cli}\n\
         [[client_key]]\nlabel = \"user\"\nsha256 = \"{user_hash}\"\n\
         [[client_key]]\nlabel = \"root\"\nsha256 = \"{admin_hash}\"\nadmin = true\n",
        dir.join("claude").display()
    ))
    .unwrap();
    cfg.validate().unwrap();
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
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, router(app)).await.unwrap() });
    Harness {
        base: format!("http://{addr}"),
        dir,
        db,
        http: reqwest::Client::builder().no_proxy().build().unwrap(),
        user_key,
        admin_key,
    }
}

fn body(stream: bool) -> String {
    format!(
        r#"{{"model":"claude-sonnet-5","max_tokens":10,"stream":{stream},"system":"be brief","messages":[{{"role":"user","content":"q1"}},{{"role":"assistant","content":"a1"}},{{"role":"user","content":[{{"type":"text","text":"q2"}}]}}]}}"#
    )
}

impl Harness {
    async fn post_as(&self, key: &str, body: String) -> reqwest::Response {
        self.http
            .post(format!("{}/claude-cli/v1/messages", self.base))
            .header("x-api-key", key)
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .unwrap()
    }

    async fn post(&self, body: String) -> reqwest::Response {
        self.post_as(&self.admin_key, body).await
    }

    fn touch(&self, name: &str, content: &str) {
        std::fs::write(self.dir.join(name), content).unwrap();
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.join(name)).unwrap_or_default()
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
                        "SELECT client, account, model, status, stream, backend, input_tokens, \
                         output_tokens, cost_nusd FROM usage ORDER BY rowid",
                    )
                    .unwrap();
                let rows: Vec<Row> = st
                    .query_map([], |r| {
                        Ok(Row {
                            client: r.get(0)?,
                            account: r.get(1)?,
                            model: r.get(2)?,
                            status: r.get(3)?,
                            stream: r.get(4)?,
                            backend: r.get(5)?,
                            input: r.get(6)?,
                            output: r.get(7)?,
                            cost_nusd: r.get(8)?,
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

    async fn usage_by_backend(&self) -> serde_json::Value {
        self.http
            .get(format!("{}/admin/usage?group_by=backend", self.base))
            .header("x-api-key", &self.admin_key)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    /// The fake's pid, once it has written it.
    async fn pid(&self) -> String {
        for _ in 0..100 {
            let p = self.read("pid");
            if !p.trim().is_empty() {
                return p.trim().to_owned();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("fake claude never started");
    }
}

/// Gone, or a zombie waiting to be reaped.
fn dead(pid: &str) -> bool {
    std::fs::read_to_string(format!("/proc/{}/stat", pid.trim())).map_or(true, |s| {
        s.rsplit(')')
            .next()
            .unwrap_or("")
            .trim_start()
            .starts_with('Z')
    })
}

/// Poll `f` for up to 5 s: process and directory cleanup runs after the response ends.
async fn eventually(what: &str, f: impl Fn() -> bool) {
    for _ in 0..250 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{what}");
}

async fn error_type(r: reqwest::Response) -> String {
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!(v["type"], "error");
    v["error"]["type"].as_str().unwrap().to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn a2_normal_exit_still_ends_what_claude_left_running() {
    let h = start("", "").await;
    h.touch("grandchild", "");
    let r = h.post(body(true)).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.text().await.unwrap(), SSE);
    let gpid = h.read("gpid");
    assert!(!gpid.trim().is_empty(), "fake started a grandchild");
    eventually("grandchild killed after a clean exit", || dead(&gpid)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a3_leftover_holding_stdout_does_not_hold_the_response() {
    for stream in [true, false] {
        let h = start("upstream_timeout_secs = 20", "").await;
        h.touch("holds_stdout", "");
        let t = std::time::Instant::now();
        let r = h.post(body(stream)).await;
        assert_eq!(r.status(), 200);
        let text = r.text().await.unwrap();
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "stream={stream}: response waited {:?} for stdout EOF",
            t.elapsed()
        );
        if stream {
            assert_eq!(text, SSE);
        }
        let gpid = h.read("gpid");
        eventually("leftover killed with the group", || dead(&gpid)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_is_valid_sse_and_recorded_as_claude_cli_value() {
    let h = start("", "").await;
    let r = h.post(body(true)).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "text/event-stream");
    assert_eq!(r.headers()["x-accel-buffering"], "no");
    assert_eq!(
        r.text().await.unwrap(),
        SSE,
        "sub-agent and non-event lines dropped"
    );

    let row = &h.rows(1).await[0];
    assert_eq!(
        (
            row.client.as_str(),
            row.account.as_str(),
            row.model.as_str(),
            row.backend.as_str()
        ),
        ("root", "claude-cli", "claude-sonnet-5", "claude-cli")
    );
    assert_eq!((row.status, row.stream), (200, true));
    assert_eq!((row.input, row.output), (25, 42));
    assert_eq!(
        row.cost_nusd, 470_000,
        "25 in at $2 + 42 out at $10 per MTok"
    );
    let v = h.usage_by_backend().await;
    let r0 = &v["rows"][0];
    assert_eq!(r0["key"], "claude-cli");
    assert_eq!(r0["value_usd"], "0.000470");
    assert_eq!(
        r0["cost_usd"], "0.000000",
        "subscription value is never spend"
    );

    let args: Vec<String> = h.read("args").lines().map(str::to_owned).collect();
    for want in [
        "--print",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        "--no-session-persistence",
        "--safe-mode",
        "--strict-mcp-config",
        "--disable-slash-commands",
        "--model=claude-sonnet-5",
        "--system-prompt=be brief",
    ] {
        assert!(args.iter().any(|a| a == want), "missing {want} in {args:?}");
    }
    let tools = args.iter().position(|a| a == "--tools").unwrap();
    assert_eq!(args[tools + 1], "", "all tools disabled");
    assert!(!args.iter().any(|a| a == "--bare"), "--bare disables OAuth");
    assert_eq!(h.read("stdin"), "Human: q1\n\nAssistant: a1\n\nHuman: q2");
    let cwd = h.read("cwd");
    assert!(cwd.contains("qwea-claude-"), "{cwd}");
    assert_eq!(h.read("cwd_listing"), "", "cwd starts empty");
    eventually("scratch dir removed", || !Path::new(cwd.trim()).exists()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn b_non_stream_is_a_message_and_recorded() {
    let h = start("", "").await;
    let r = h.post(body(false)).await;
    assert_eq!(r.status(), 200);
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!(v["type"], "message");
    assert_eq!(v["role"], "assistant");
    assert_eq!(v["model"], "claude-sonnet-5");
    assert_eq!(v["content"][0]["type"], "text");
    assert_eq!(v["content"][0]["text"], "hello");
    assert_eq!(v["stop_reason"], "end_turn");
    assert_eq!(v["usage"]["output_tokens"], 5);
    assert!(h.read("args").lines().any(|a| a == "json"));
    let row = &h.rows(1).await[0];
    assert_eq!((row.backend.as_str(), row.stream), ("claude-cli", false));
    assert_eq!((row.input, row.output), (10, 5));
}

#[tokio::test(flavor = "multi_thread")]
async fn c_non_admin_gets_403_and_bad_keys_401() {
    let h = start("", "").await;
    let r = h.post_as(&h.user_key, body(true)).await;
    assert_eq!(r.status(), 403);
    assert_eq!(error_type(r).await, "permission_error");
    assert_eq!(h.post_as("sk-ant-oat01-x", body(true)).await.status(), 401);
    assert!(h.read("args").is_empty(), "claude never spawned");
}

#[tokio::test(flavor = "multi_thread")]
async fn d_tools_and_tool_blocks_get_400_and_huge_prompts_413() {
    let h = start("", "").await;
    let tools = r#"{"model":"m","max_tokens":1,"tools":[{"name":"t","input_schema":{}}],"messages":[{"role":"user","content":"x"}]}"#;
    let r = h.post(tools.to_owned()).await;
    assert_eq!(r.status(), 400);
    assert_eq!(error_type(r).await, "invalid_request_error");
    let empty_tools = r#"{"model":"m","max_tokens":1,"tools":[],"stream":false,"messages":[{"role":"user","content":"x"}]}"#;
    assert_eq!(h.post(empty_tools.to_owned()).await.status(), 200);
    for block in [
        r#"{"type":"tool_use","id":"t","name":"n","input":{}}"#,
        r#"{"type":"tool_result","tool_use_id":"t","content":"x"}"#,
    ] {
        let b = format!(
            r#"{{"model":"m","max_tokens":1,"messages":[{{"role":"user","content":[{block}]}}]}}"#
        );
        let r = h.post(b).await;
        assert_eq!(r.status(), 400);
        assert_eq!(error_type(r).await, "invalid_request_error");
    }
    let huge = format!(
        r#"{{"model":"m","max_tokens":1,"messages":[{{"role":"user","content":"{}"}}]}}"#,
        "x".repeat(10 * 1024 * 1024 + 1)
    );
    assert_eq!(h.post(huge).await.status(), 413);
    let req = |model: &str, system: &str, text: &str| {
        serde_json::json!({
            "model": model, "max_tokens": 1, "system": system,
            "messages": [{ "role": "user", "content": text }],
        })
        .to_string()
    };
    let big_system = "s".repeat(128 * 1024);
    let r = h.post(req("m", &big_system, "x")).await;
    assert_eq!(r.status(), 413, "system prompt over one argv string");
    assert_eq!(error_type(r).await, "request_too_large");
    assert_eq!(h.post(req(&"m".repeat(1025), "", "x")).await.status(), 413);
    assert_eq!(h.post(req("m\0x", "", "x")).await.status(), 400);
    assert_eq!(h.post(req("m", "a\0b", "x")).await.status(), 400);
    assert_eq!(h.post(req("m", "", "  \n")).await.status(), 400);
    // The ledger writes in order: once the last 200's row is in, every earlier row is too.
    assert_eq!(h.post(req("last", "", "x")).await.status(), 200);
    let rows = loop_until_model(&h, "last").await;
    let models: Vec<_> = rows.iter().map(|r| r.model.as_str()).collect();
    assert_eq!(models, ["m", "last"], "rejected requests are not recorded");
}

/// Rows once one with `model` exists (the ledger writes asynchronously, in order).
async fn loop_until_model(h: &Harness, model: &str) -> Vec<Row> {
    for _ in 0..250 {
        let rows = h.rows(1).await;
        if rows.iter().any(|r| r.model == model) {
            return rows;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("no row for {model}");
}

#[tokio::test(flavor = "multi_thread")]
async fn d2_option_like_model_stays_one_argument() {
    let h = start("", "").await;
    let b = r#"{"model":"--dangerously-skip-permissions","max_tokens":1,"system":"--tools default","messages":[{"role":"user","content":"x"}]}"#;
    assert_eq!(h.post(b.to_owned()).await.status(), 200);
    let args: Vec<String> = h.read("args").lines().map(str::to_owned).collect();
    assert!(args.contains(&"--model=--dangerously-skip-permissions".to_owned()));
    assert!(args.contains(&"--system-prompt=--tools default".to_owned()));
    assert!(
        !args
            .iter()
            .any(|a| a == "--dangerously-skip-permissions" || a == "default")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn e_count_tokens_and_models_are_404_after_auth() {
    let h = start("", "").await;
    let models = |key: Option<&str>| {
        let r = h.http.get(format!("{}/claude-cli/v1/models", h.base));
        match key {
            Some(k) => r.header("x-api-key", k),
            None => r,
        }
        .send()
    };
    let count = |key: &str| {
        h.http
            .post(format!("{}/claude-cli/v1/messages/count_tokens", h.base))
            .header("x-api-key", key)
            .body("{}")
            .send()
    };
    assert_eq!(models(None).await.unwrap().status(), 401);
    assert_eq!(models(Some(&h.user_key)).await.unwrap().status(), 403);
    assert_eq!(count(&h.user_key).await.unwrap().status(), 403);
    let r = models(Some(&h.admin_key)).await.unwrap();
    assert_eq!(r.status(), 404);
    assert_eq!(error_type(r).await, "not_found_error");
    assert_eq!(count(&h.admin_key).await.unwrap().status(), 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn f_client_disconnect_kills_the_process_group_and_writes_499() {
    let h = start("", "").await;
    h.touch(
        "stream.out",
        &STREAM_OUT[..STREAM_OUT
            .find("{\"type\":\"stream_event\",\"event\":{\"type\":\"content_block_start\"")
            .unwrap()],
    );
    h.touch("hang", "");
    h.touch("grandchild", "");
    let mut r = h.post(body(true)).await;
    assert_eq!(r.status(), 200);
    let first = r.chunk().await.unwrap().unwrap();
    assert!(first.starts_with(b"event: message_start"));
    let pid = h.pid().await;
    let gpid = h.read("gpid");
    assert!(!dead(&pid) && !dead(&gpid));
    let cwd = h.read("cwd");
    drop(r);
    let row = &h.rows(1).await[0];
    assert_eq!((row.status, row.backend.as_str()), (499, "claude-cli"));
    assert_eq!(row.input, 25, "partial usage kept");
    eventually("grandchild killed with the group", || dead(&gpid)).await;
    eventually("scratch dir removed", || !Path::new(cwd.trim()).exists()).await;
    eventually("claude killed after the client left", || dead(&pid)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn g_error_result_becomes_sse_error_event() {
    let h = start("", "").await;
    let cut = &STREAM_OUT[..STREAM_OUT
        .find("{\"type\":\"stream_event\",\"event\":{\"type\":\"content_block_start\"")
        .unwrap()];
    h.touch(
        "stream.out",
        &format!("{cut}{{\"type\":\"result\",\"subtype\":\"error_during_execution\",\"is_error\":true,\"result\":\"overloaded\"}}\n"),
    );
    h.touch("exit", "1");
    let r = h.post(body(true)).await;
    assert_eq!(r.status(), 200);
    let text = r.text().await.unwrap();
    assert!(text.starts_with("event: message_start\n"), "{text}");
    assert!(
        text.ends_with("event: error\ndata: {\"error\":{\"message\":\"claude failed: overloaded\",\"type\":\"api_error\"},\"type\":\"error\"}\n\n"),
        "{text}"
    );
    let row = &h.rows(1).await[0];
    assert_eq!(row.status, 502, "error event marks the stream broken");
}

#[tokio::test(flavor = "multi_thread")]
async fn h_exit_without_output_is_502_json_with_stderr() {
    let h = start("", "").await;
    h.touch("stream.out", "");
    h.touch("json.out", "");
    h.touch("exit", "1");
    h.touch("stderr", "Error: not logged in\n");
    for stream in [true, false] {
        let r = h.post(body(stream)).await;
        assert_eq!(r.status(), 502);
        assert_eq!(r.headers()["content-type"], "application/json");
        let v: serde_json::Value = r.json().await.unwrap();
        assert_eq!(v["error"]["type"], "api_error");
        let m = v["error"]["message"].as_str().unwrap();
        assert!(
            m.contains("exit status: 1") && m.contains("not logged in"),
            "{m}"
        );
    }
    let rows = h.rows(2).await;
    assert!(
        rows.iter()
            .all(|r| r.status == 502 && r.backend == "claude-cli")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn h2_non_stream_error_results_map_to_api_statuses() {
    let h = start("", "").await;
    let result = |extra: &str| {
        format!(
            r#"{{"type":"result","subtype":"success","is_error":true,"result":"Claude usage limit reached"{extra}}}"#
        )
    };
    for (extra, status, kind) in [
        ("", 502, "api_error"),
        (r#","api_error_status":429"#, 429, "rate_limit_error"),
        (r#","api_error_status":529"#, 529, "overloaded_error"),
    ] {
        h.touch("json.out", &result(extra));
        let r = h.post(body(false)).await;
        assert_eq!(r.status(), status);
        let v: serde_json::Value = r.json().await.unwrap();
        assert_eq!(v["error"]["type"], kind);
        assert_eq!(
            v["error"]["message"],
            "claude failed: Claude usage limit reached"
        );
    }
    // In a stream, the category comes from the `api_retry` line before the result.
    h.touch(
        "stream.out",
        r#"{"type":"system","subtype":"api_retry","attempt":1,"error_status":429,"error":"rate_limit"}
{"type":"result","subtype":"error_during_execution","is_error":true,"result":"limit"}
"#,
    );
    let r = h.post(body(true)).await;
    assert_eq!(r.status(), 429);
    assert_eq!(error_type(r).await, "rate_limit_error");
}

#[tokio::test(flavor = "multi_thread")]
async fn h3_oversized_and_invalid_stdout_lines_are_skipped() {
    let h = start("", "").await;
    let mut out = b"{\"type\":\"system\",\"pad\":\"".to_vec();
    out.resize(out.len() + 9 * 1024 * 1024, b'x');
    out.extend_from_slice(b"\"}\n\xff\xfe not utf-8\n");
    out.extend_from_slice(STREAM_OUT.as_bytes());
    std::fs::write(h.dir.join("stream.out"), out).unwrap();
    let r = h.post(body(true)).await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.text().await.unwrap(), SSE);
}

#[tokio::test(flavor = "multi_thread")]
async fn h4_stream_cut_without_message_stop_ends_with_error_event() {
    let h = start("", "").await;
    let cut = &STREAM_OUT[..STREAM_OUT
        .find("{\"type\":\"stream_event\",\"event\":{\"type\":\"message_stop\"")
        .unwrap()];
    h.touch("stream.out", cut);
    h.touch("exit", "137");
    let text = h.post(body(true)).await.text().await.unwrap();
    assert!(text.contains("event: message_delta"), "{text}");
    let last = text.rsplit("\n\n").nth(1).unwrap();
    assert!(last.starts_with("event: error\n"), "{text}");
    assert!(
        last.contains("claude exited with exit status: 137"),
        "{last}"
    );
    assert_eq!(h.rows(1).await[0].status, 502);
}

#[tokio::test(flavor = "multi_thread")]
async fn i_busy_slot_is_429() {
    let h = start("queue_wait_secs = 0", "").await;
    // Holds the only slot until it is killed.
    h.touch("stream.out", "");
    h.touch("hang", "");
    let holder = tokio::spawn({
        let (http, url, key) = (
            h.http.clone(),
            format!("{}/claude-cli/v1/messages", h.base),
            h.admin_key.clone(),
        );
        async move {
            http.post(url)
                .header("x-api-key", key)
                .body(body(true))
                .send()
                .await
        }
    });
    let pid = h.pid().await;
    let busy = h.post(body(true)).await;
    assert_eq!(busy.status(), 429);
    assert_eq!(error_type(busy).await, "rate_limit_error");
    assert!(!dead(&pid), "the holder was still running");
    holder.abort();
    eventually("holder killed after its client left", || dead(&pid)).await;
    let mut statuses: Vec<i64> = h.rows(2).await.iter().map(|r| r.status).collect();
    statuses.sort_unstable();
    assert_eq!(statuses, [429, 499]);
}

#[tokio::test(flavor = "multi_thread")]
async fn i2_deadline_before_output_is_504() {
    let h = start("upstream_timeout_secs = 1", "").await;
    h.touch("stream.out", "");
    h.touch("hang", "");
    let r = h.post(body(true)).await;
    assert_eq!(r.status(), 504);
    assert_eq!(error_type(r).await, "timeout_error");
    let pid = h.read("pid");
    eventually("timed-out claude killed", || dead(&pid)).await;
    assert_eq!(h.rows(1).await[0].status, 504);
}

/// The deadline holds even while the client reads nothing: the process is ended on time and the
/// stream then finishes with an SSE `timeout_error` event.
#[tokio::test(flavor = "multi_thread")]
async fn i3_deadline_mid_stream_ends_with_sse_error_even_when_unread() {
    // 3 s, not 1: the fake must print `message_start` before the deadline on a loaded box.
    let h = start("upstream_timeout_secs = 3", "").await;
    h.touch(
        "stream.out",
        &STREAM_OUT[..STREAM_OUT
            .find("{\"type\":\"stream_event\",\"event\":{\"type\":\"content_block_start\"")
            .unwrap()],
    );
    h.touch("hang", "");
    let mut r = h.post(body(true)).await;
    assert_eq!(r.status(), 200);
    let pid = h.pid().await;
    eventually("claude ended at the deadline without reads", || dead(&pid)).await;
    let mut text = Vec::new();
    while let Some(c) = r.chunk().await.unwrap() {
        text.extend_from_slice(&c);
    }
    let text = String::from_utf8(text).unwrap();
    assert!(text.starts_with("event: message_start\n"), "{text}");
    assert!(
        text.ends_with("event: error\ndata: {\"error\":{\"message\":\"claude did not finish within upstream_timeout_secs\",\"type\":\"timeout_error\"},\"type\":\"error\"}\n\n"),
        "{text}"
    );
    assert_eq!(h.rows(1).await[0].status, 502);
}

/// Run one test of this binary in a child process with `env` set, since a test must not mutate
/// its own environment.
fn reexec(test: &str, env: &[(&str, &str)]) {
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", test, "--test-threads=1"])
        .env("QWEA_REEXEC", "1");
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(stdout.contains("1 passed"), "probe ran: {stdout}");
}

fn reexeced() -> bool {
    std::env::var_os("QWEA_REEXEC").is_some()
}

/// The fake exits 3 if it sees any scrubbed variable.
#[test]
fn j_child_env_has_no_redirecting_variables() {
    reexec(
        "j_child_env_probe",
        &[
            ("ANTHROPIC_API_KEY", "sk-ant-leak"),
            ("ANTHROPIC_BASE_URL", "http://127.0.0.1:7878/claude-cli"),
            (
                "CLAUDE_CODE_API_BASE_URL",
                "http://127.0.0.1:7878/claude-cli",
            ),
            ("CLAUDE_CODE_CUSTOM_OAUTH_URL", "http://example.invalid"),
            ("CLAUDE_CODE_GATEWAY_TOKEN", "t"),
            ("CLAUDE_CODE_USE_BEDROCK", "1"),
            ("CLAUDE_CODE_USE_VERTEX", "1"),
            ("CLAUDE_CODE_USE_POWERSHELL_TOOL", "1"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "own"),
            ("QWEA_KEEP_ME", "1"),
        ],
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn j_child_env_probe() {
    if !reexeced() {
        return;
    }
    let h = start("", "").await;
    assert_eq!(h.post(body(false)).await.status(), 200);
    let env = h.read("env");
    for keep in [
        "QWEA_KEEP_ME=1",
        "CLAUDE_CODE_OAUTH_TOKEN=own",
        "CLAUDE_CODE_USE_POWERSHELL_TOOL=1",
    ] {
        assert!(env.lines().any(|l| l == keep), "{keep} inherited");
    }
    for gone in [
        "ANTHROPIC_",
        "CLAUDE_CODE_API_BASE_URL",
        "CLAUDE_CODE_CUSTOM_OAUTH_URL",
        "CLAUDE_CODE_GATEWAY_",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
    ] {
        assert!(!env.lines().any(|l| l.starts_with(gone)), "{gone} in {env}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn k_non_loopback_listen_refuses_to_start() {
    let (_, hash) = auth::generate();
    let cfg: RouterConfig = toml::from_str(&format!(
        "[server]\nlisten = \"0.0.0.0:7878\"\n[claude_cli]\n\
         [[client_key]]\nlabel = \"root\"\nsha256 = \"{hash}\"\nadmin = true\n"
    ))
    .unwrap();
    let err = qwea_router::serve(cfg, std::future::pending())
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("[claude_cli] requires a loopback server.listen, got `0.0.0.0:7878`"),
        "{err}"
    );
}

/// `serve` opens the ledger under the data dir, so it runs in a child with its own
/// `XDG_DATA_HOME`.
#[test]
fn l_serve_starts_with_claude_cli_and_zero_accounts() {
    let data = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("claude-cli-xdg-{}", std::process::id()));
    reexec(
        "l_serve_probe",
        &[("XDG_DATA_HOME", data.to_str().unwrap())],
    );
    std::fs::remove_dir_all(&data).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn l_serve_probe() {
    if !reexeced() {
        return;
    }
    let (_, hash) = auth::generate();
    let cfg: RouterConfig = toml::from_str(&format!(
        "[server]\nlisten = \"127.0.0.1:0\"\n[claude_cli]\n\
         [[client_key]]\nlabel = \"root\"\nsha256 = \"{hash}\"\nadmin = true\n"
    ))
    .unwrap();
    assert!(cfg.accounts.is_empty());
    // Shut down at once: getting past the account check, bind and ledger open is the point.
    qwea_router::serve(cfg, std::future::ready(()))
        .await
        .unwrap();
}
