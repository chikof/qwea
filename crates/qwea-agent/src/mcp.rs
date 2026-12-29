use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::future::join_all;
use qwea_proc::{SIGKILL, SIGTERM, kill_group};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use serde_json::{Value, json};
use tokio::io::Interest;
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWriteExt as _, BufReader,
};
use tokio::net::unix::pipe;
use tokio::process::Command;
use tokio::runtime::Handle;
use tokio::sync::mpsc::{Sender, channel};
use tokio::sync::{OnceCell, oneshot};

use crate::request::ToolDef;
use crate::sandbox::Sandbox;
use crate::tool::{Tool, ToolCtx, ToolOutput, approve, parse};
use crate::tools::read;
use crate::truncate::head_tail;
use crate::worker::tail;

/// The first start may download the server (`npx`).
const START: Duration = Duration::from_secs(60);
const CALL: Duration = Duration::from_secs(600);
/// How long the servers may take to end by themselves.
const END: Duration = Duration::from_millis(500);
/// How long the last answers of a server that has ended may take to arrive.
const LAST: Duration = Duration::from_millis(200);
/// Messages a server may leave unread.
const QUEUE: usize = 64;
/// Longest message of a server. Images arrive as base64 in one.
const MAX_LINE: u64 = 32 * 1024 * 1024;
const MAX_DESCRIPTION: usize = 2048;
/// Longest result the model gets; the whole text is saved to a file.
const MAX_OUTPUT: usize = 64 * 1024;
/// Some APIs take no longer tool names.
const MAX_NAME: usize = 64;

/// The user's MCP servers and their tools. The servers run until this is dropped.
#[derive(Debug, Default)]
pub struct Mcp {
    tools: Vec<McpTool>,
    /// Made by [`Mcp::fork`].
    is_fork: bool,
    /// Servers of forks that are gone, which have a moment to end. All forks share it.
    ending: Arc<Mutex<Vec<Arc<[McpTool]>>>>,
}

#[derive(Debug)]
pub(crate) struct McpTool {
    about: Arc<About>,
    server: Arc<Slot>,
}

#[derive(Debug)]
struct About {
    /// `<server>_<tool>`.
    name: String,
    description: String,
    schema: Box<RawValue>,
    /// The server's own name for it.
    remote: String,
}

/// A server that starts when it is first needed.
#[derive(Debug)]
struct Slot {
    launch: Arc<Launch>,
    /// Not tried again when it fails: it can take long, and the reason stays.
    server: OnceCell<Result<Server, String>>,
}

impl Launch {
    /// Start it once the agent has worked. The agent can have changed what lies in places the
    /// sandbox leaves open, and the server runs outside of it.
    async fn late(&self) -> Result<Server, String> {
        if let Some(s) = &self.sandbox {
            for arg in &self.config.args {
                let value = arg.split_once('=').map_or(&**arg, |(_, v)| v);
                let open = |p: &&Path| p.is_file() && !s.protects(p);
                let files = [self.dir.join(arg), self.dir.join(value)];
                if let Some(f) = files.iter().map(PathBuf::as_path).find(open) {
                    let f = f.display();
                    return Err(format!(
                        "not started for a sub-agent, because the sandbox lets agents change {f}"
                    ));
                }
            }
        }
        Ok(Server::start(self).await?.0)
    }
}

/// How to start a server.
#[derive(Debug)]
struct Launch {
    /// The user's name for it.
    name: String,
    config: ServerConfig,
    /// Where it runs.
    dir: PathBuf,
    project: PathBuf,
    sandbox: Option<Sandbox>,
}

type Answer = Result<Box<RawValue>, String>;
/// Who waits for which answer; `None` once the server has ended.
type Waiting = Arc<Mutex<Option<HashMap<u64, oneshot::Sender<Answer>>>>>;

/// A running server, spoken to over its stdin and stdout.
#[derive(Debug)]
struct Server {
    to: Sender<String>,
    waiting: Waiting,
    next: AtomicU64,
    group: Arc<Group>,
}

/// The process group of a server. Its id can belong to somebody else once the server was
/// waited for, so it gets no signal after that.
#[derive(Debug)]
struct Group {
    id: u32,
    ended: AtomicBool,
}

impl Group {
    fn signal(&self, signal: i32) {
        if !self.ended.load(Ordering::Acquire) {
            let _ = kill_group(self.id, signal);
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.group.signal(SIGKILL);
    }
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
struct Config {
    #[serde(rename = "mcpServers", default)]
    servers: BTreeMap<String, ServerConfig>,
}

#[derive(Debug, Deserialize)]
struct ServerConfig {
    command: Option<PathBuf>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default = "yes")]
    enabled: bool,
}

#[derive(Deserialize)]
struct Incoming<'a> {
    #[serde(borrow, default)]
    id: Option<&'a RawValue>,
    method: Option<String>,
    #[serde(borrow, default)]
    result: Option<&'a RawValue>,
    error: Option<RpcError>,
}

#[derive(Deserialize)]
struct RpcError {
    message: String,
}

#[derive(Deserialize)]
struct ToolList {
    tools: Vec<Listed>,
    #[serde(rename = "nextCursor")]
    next: Option<String>,
}

#[derive(Deserialize)]
struct Listed {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(rename = "inputSchema")]
    schema: Box<RawValue>,
}

#[derive(Deserialize)]
struct CallResult {
    #[serde(default)]
    content: Vec<Part>,
    #[serde(rename = "structuredContent")]
    structured: Option<Value>,
    #[serde(rename = "isError", default)]
    is_error: bool,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Part {
    Text {
        text: String,
    },
    Image {
        data: String,
    },
    Resource {
        resource: Resource,
    },
    ResourceLink {
        uri: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Resource {
    uri: String,
    text: Option<String>,
}

fn lock(w: &Waiting) -> MutexGuard<'_, Option<HashMap<u64, oneshot::Sender<Answer>>>> {
    w.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Hand every answer to who waits for it, until the server ends. `root` is the project's
/// directory, for servers that ask.
async fn listen(
    from: impl AsyncRead + Unpin,
    waiting: Waiting,
    to: Sender<String>,
    root: Option<String>,
) {
    let mut from = BufReader::new(from);
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = (&mut from)
            .take(MAX_LINE)
            .read_until(b'\n', &mut line)
            .await;
        if !read.is_ok_and(|_| line.ends_with(b"\n")) {
            break;
        }
        // Not JSON: a server that logs to stdout.
        let Ok(m) = serde_json::from_slice::<Incoming<'_>>(&line) else {
            continue;
        };
        match (m.id, m.method) {
            (Some(id), Some(method)) => {
                let Ok(id) = serde_json::from_str::<Value>(id.get()) else {
                    continue;
                };
                let answer = match (&*method, &root) {
                    ("ping", _) => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                    ("roots/list", Some(uri)) => {
                        let roots = json!({ "roots": [{ "uri": uri }] });
                        json!({ "jsonrpc": "2.0", "id": id, "result": roots })
                    }
                    _ => {
                        let error = json!({ "code": -32601, "message": "not supported" });
                        json!({ "jsonrpc": "2.0", "id": id, "error": error })
                    }
                };
                // Lost when the server reads nothing: then it does not wait for it either.
                let _ = to.try_send(answer.to_string());
            }
            (Some(id), None) => {
                let id = id.get().parse().ok();
                let who = id.and_then(|id: u64| lock(&waiting).as_mut()?.remove(&id));
                if let Some(who) = who {
                    let _ = who.send(match (m.result, m.error) {
                        (Some(r), _) => Ok(r.to_owned()),
                        // An empty result would end the conversation.
                        (None, Some(e)) if e.message.trim().is_empty() => {
                            Err("the server reported an error".to_owned())
                        }
                        (None, Some(e)) => Err(e.message),
                        (None, None) => Err("an answer without a result".to_owned()),
                    });
                }
            }
            (None, _) => {}
        }
    }
    *lock(&waiting) = None;
}

/// Tells the server to stop when nobody waits for the answer any more.
struct Pending<'a> {
    server: &'a Server,
    id: u64,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        let left = lock(&self.server.waiting)
            .as_mut()
            .and_then(|w| w.remove(&self.id));
        if left.is_some() {
            let params = json!({ "requestId": self.id });
            self.server.notify("notifications/cancelled", &params);
        }
    }
}

impl Server {
    /// Start the server and ask for its tools.
    async fn start(launch: &Launch) -> Result<(Self, Vec<Listed>), String> {
        let c = &launch.config;
        let sandbox = launch.sandbox.as_ref();
        let command = c
            .command
            .as_ref()
            .ok_or("only servers with a `command` are supported")?;
        // Not one that a sandboxed command could have put into a directory of `PATH`.
        let program = match sandbox {
            Some(s) => s.program(command).ok_or_else(|| {
                let c = command.display();
                format!("{c} not found, or in a place the sandbox can change")
            })?,
            None => command.clone(),
        };
        let mut cmd = Command::new(&program);
        if let Some(s) = sandbox {
            cmd.env("PATH", s.path());
        }
        let mut child = cmd
            .args(&c.args)
            .current_dir(&launch.dir)
            .env_remove("QWEA_KEY")
            .env_remove("QWEA_ADMIN_KEY")
            .env_remove("ANTHROPIC_OAUTH_TOKEN")
            .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
            .envs(&c.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("cannot start {}: {e}", program.display()))?;
        let (Some(pid), Some(stdin), Some(stdout), Some(stderr)) = (
            child.id(),
            child.stdin.take(),
            child.stdout.take(),
            child.stderr.take(),
        ) else {
            return Err("it ended at once".to_owned());
        };
        let errors = tokio::spawn(async move {
            let mut end = Vec::new();
            tail(stderr, &mut end).await;
            end
        });
        let waiting: Waiting = Arc::new(Mutex::new(Some(HashMap::new())));
        let (to, mut lines) = channel::<String>(QUEUE);
        let deaf = waiting.clone();
        let mut stdin = stdin
            .into_owned_fd()
            .and_then(pipe::Sender::from_owned_fd)
            .map_err(|e| e.to_string())?;
        tokio::spawn(async move {
            loop {
                let line = tokio::select! {
                    line = lines.recv() => line,
                    // Nothing reads any more. A line it took before may still get its answer.
                    _ = stdin.ready(Interest::ERROR) => {
                        tokio::time::sleep(LAST).await;
                        *lock(&deaf) = None;
                        break;
                    }
                };
                let Some(mut line) = line else { break };
                line.push('\n');
                let write = stdin.write_all(line.as_bytes());
                if !matches!(tokio::time::timeout(START, write).await, Ok(Ok(()))) {
                    *lock(&deaf) = None;
                    break;
                }
            }
        });
        let root = reqwest::Url::from_directory_path(&launch.project).ok();
        let root = root.map(|u| u.to_string());
        tokio::spawn(listen(stdout, waiting.clone(), to.clone(), root));
        let group = Arc::new(Group {
            id: pid,
            ended: AtomicBool::new(false),
        });
        let (dead, ending) = (waiting.clone(), group.clone());
        tokio::spawn(async move {
            let _ = child.wait().await;
            // What it left behind.
            ending.signal(SIGKILL);
            ending.ended.store(true, Ordering::Release);
            // What it wrote last may still be on its way. A process that left the group can keep
            // the pipe open for good.
            tokio::time::sleep(LAST).await;
            *lock(&dead) = None;
        });
        let server = Self {
            to,
            waiting,
            next: AtomicU64::new(1),
            group,
        };
        match tokio::time::timeout(START, server.tools()).await {
            Ok(Ok(tools)) => Ok((server, tools)),
            failed => {
                let why = match failed {
                    Ok(Err(e)) => e,
                    _ => format!("not ready after {} s", START.as_secs()),
                };
                // Ends the server, and with it its stderr.
                drop(server);
                let end = tokio::time::timeout(Duration::from_secs(1), errors).await;
                let end = end.ok().and_then(Result::ok).unwrap_or_default();
                let end = String::from_utf8_lossy(&end);
                let last = end.trim().lines().last().unwrap_or_default();
                Err(if last.is_empty() {
                    why
                } else {
                    format!("{why}: {last}")
                })
            }
        }
    }

    async fn tools(&self) -> Result<Vec<Listed>, String> {
        let hello = json!({
            "protocolVersion": "2025-06-18",
            "capabilities": { "roots": {} },
            "clientInfo": { "name": "qwea", "version": env!("CARGO_PKG_VERSION") },
        });
        self.request::<Value>("initialize", &hello, START).await?;
        self.notify("notifications/initialized", &json!({}));
        let mut tools = Vec::new();
        let mut page = json!({});
        loop {
            let list: ToolList = self.request("tools/list", &page, START).await?;
            tools.extend(list.tools);
            match list.next {
                Some(cursor) => page = json!({ "cursor": cursor }),
                None => return Ok(tools),
            }
        }
    }

    fn notify(&self, method: &str, params: &Value) {
        let m = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        let _ = self.to.try_send(m.to_string());
    }

    async fn request<T: DeserializeOwned>(
        &self,
        method: &str,
        params: &Value,
        limit: Duration,
    ) -> Result<T, String> {
        let ended = || "the server has ended".to_owned();
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        lock(&self.waiting)
            .as_mut()
            .ok_or_else(ended)?
            .insert(id, tx);
        let _pending = Pending { server: self, id };
        let m = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.to
            .try_send(m.to_string())
            .map_err(|_| "the server does not read its input".to_owned())?;
        let answer = tokio::time::timeout(limit, rx)
            .await
            .map_err(|_| format!("no answer after {} s", limit.as_secs()))?
            .map_err(|_| ended())??;
        serde_json::from_str(answer.get()).map_err(|e| format!("unexpected answer: {e}"))
    }
}

/// `<server>_<tool>` with the characters an API takes.
fn tool_name(server: &str, tool: &str) -> String {
    format!("{server}_{tool}")
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '-' => c,
            _ => '_',
        })
        .collect()
}

/// Why the API would refuse a request that offers a tool with this input `schema`: every
/// request of the session, so the tool is better left out.
fn unusable(schema: &RawValue) -> Option<&'static str> {
    // Also refuses what is nested too deep to be sent on.
    let Ok(Value::Object(s)) = serde_json::from_str(schema.get()) else {
        return Some("its input is no JSON object");
    };
    if s.get("type").and_then(Value::as_str) != Some("object") {
        return Some("its input is no object");
    }
    if ["anyOf", "oneOf", "allOf"]
        .iter()
        .any(|k| s.contains_key(*k))
    {
        return Some("its input has alternatives");
    }
    let plain = |k: &String| {
        let ok = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-');
        (1..=64).contains(&k.len()) && k.chars().all(ok)
    };
    match s.get("properties") {
        None => None,
        Some(Value::Object(p)) if p.keys().all(plain) => None,
        Some(_) => Some("a parameter has a name the API does not take"),
    }
}

/// The servers of `tools` that were started.
fn started(tools: &[McpTool]) -> impl Iterator<Item = &Server> {
    let slots = tools.iter().map(|t| &t.server.server);
    slots.filter_map(|s| s.get()?.as_ref().ok())
}

fn runs(tools: &[McpTool]) -> bool {
    started(tools).any(|s| !s.group.ended.load(Ordering::Acquire))
}

impl Drop for Mcp {
    /// Lets the servers end what they started before their groups are killed.
    fn drop(&mut self) {
        let mut last = None;
        for s in started(&self.tools) {
            // The tools of a server follow each other.
            if last.replace(s.group.id) != Some(s.group.id) {
                s.group.signal(SIGTERM);
            }
        }
        if self.is_fork
            && runs(&self.tools)
            && let Ok(runtime) = Handle::try_current()
        {
            // The screen must not wait. If the program ends first, the original waits for them.
            let tools: Arc<[McpTool]> = std::mem::take(&mut self.tools).into();
            let ending = self.ending.clone();
            ending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(tools.clone());
            runtime.spawn(async move {
                tokio::time::sleep(END).await;
                let mut all = ending.lock().unwrap_or_else(PoisonError::into_inner);
                all.retain(|t| !Arc::ptr_eq(t, &tools));
            });
            return;
        }
        let all = if self.is_fork {
            Vec::new()
        } else {
            std::mem::take(&mut *self.ending.lock().unwrap_or_else(PoisonError::into_inner))
        };
        let start = Instant::now();
        while start.elapsed() < END && (runs(&self.tools) || all.iter().any(|t| runs(t))) {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Mcp {
    /// The same tools, from servers of its own that start with the first call. Many servers
    /// have a state, such as the page a browser shows, which two agents cannot share.
    pub(crate) fn fork(&self) -> Self {
        let mut tools: Vec<McpTool> = Vec::with_capacity(self.tools.len());
        for t in &self.tools {
            // The tools of a server follow each other.
            let last = tools.last().map(|l| &l.server);
            let server = match last.filter(|s| Arc::ptr_eq(&s.launch, &t.server.launch)) {
                Some(s) => s.clone(),
                None => Arc::new(Slot {
                    launch: t.server.launch.clone(),
                    server: OnceCell::new(),
                }),
            };
            tools.push(McpTool {
                about: t.about.clone(),
                server,
            });
        }
        Self {
            tools,
            is_fork: true,
            ending: self.ending.clone(),
        }
    }

    /// Start the servers of the `mcpServers` in the JSON file `config`, and say what happened,
    /// one line each. The file must be the user's own: it names programs to run, and they are
    /// not in the sandbox. They run in its directory, because programs like `npx` run code they
    /// find where they start, and learn of the directory `project` when they ask. A server that
    /// fails is left out.
    pub async fn start(
        config: &Path,
        project: &Path,
        sandbox: Option<&Sandbox>,
    ) -> (Self, Vec<String>) {
        let mut out = Self::default();
        let text = match std::fs::read_to_string(config) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (out, Vec::new()),
            Err(e) => {
                let note = format!("warning: cannot read {}: {e}", config.display());
                return (out, vec![note]);
            }
        };
        let servers = match serde_json::from_str::<Config>(&text) {
            Ok(c) => c.servers.into_iter().filter(|(_, s)| s.enabled),
            Err(e) => {
                let note = format!("warning: no MCP servers: {}: {e}", config.display());
                return (out, vec![note]);
            }
        };
        let dir = config.parent().unwrap_or(Path::new("/"));
        let started = join_all(servers.map(|(name, config)| async move {
            let launch = Launch {
                name,
                config,
                dir: dir.to_owned(),
                project: project.to_owned(),
                sandbox: sandbox.cloned(),
            };
            (Server::start(&launch).await, launch)
        }));
        let mut notes = Vec::new();
        for (started, launch) in started.await {
            let name = launch.name.clone();
            match started {
                Ok((server, tools)) => {
                    let before = out.tools.len();
                    let left_out = out.add(&name, launch, server, tools);
                    let n = out.tools.len() - before;
                    let s = if n == 1 { "" } else { "s" };
                    notes.push(format!("mcp: {name} ({n} tool{s})"));
                    notes.extend(
                        left_out
                            .into_iter()
                            .map(|(t, why)| format!("warning: mcp: {name}: {t} left out: {why}")),
                    );
                }
                Err(e) => notes.push(format!("warning: mcp: {name}: {e}")),
            }
        }
        (out, notes)
    }

    /// Add the tools of one server; returns those that cannot be used, and why.
    fn add(
        &mut self,
        name: &str,
        launch: Launch,
        server: Server,
        tools: Vec<Listed>,
    ) -> Vec<(String, &'static str)> {
        let server = Arc::new(Slot {
            launch: Arc::new(launch),
            server: OnceCell::from(Ok(server)),
        });
        let mut left_out = Vec::new();
        for t in tools {
            let full = tool_name(name, &t.name);
            let why = if full.len() > MAX_NAME {
                Some("its name is too long")
            } else if Tool::by_name(&full).is_some() || self.find(&full).is_some() {
                Some("its name is taken")
            } else {
                unusable(&t.schema)
            };
            if let Some(why) = why {
                left_out.push((t.name, why));
                continue;
            }
            self.tools.push(McpTool {
                about: Arc::new(About {
                    name: full,
                    description: head_tail(&t.description, MAX_DESCRIPTION).into_owned(),
                    schema: t.schema,
                    remote: t.name,
                }),
                server: server.clone(),
            });
        }
        left_out
    }

    pub(crate) fn find(&self, name: &str) -> Option<&McpTool> {
        self.tools.iter().find(|t| t.about.name == name)
    }

    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.tools.iter().map(|t| &*t.about.name)
    }

    pub(crate) fn defs(&self) -> impl Iterator<Item = ToolDef> {
        self.tools.iter().map(|t| ToolDef {
            name: Cow::Owned(t.about.name.clone()),
            description: Cow::Owned(t.about.description.clone()),
            input_schema: t.about.schema.clone(),
        })
    }
}

impl McpTool {
    /// Ask the user, then call the tool. What it does is only known to its server, so every
    /// call needs approval, whatever the server says about it.
    pub(crate) async fn run(&self, input: &RawValue, ctx: &ToolCtx<'_>) -> ToolOutput {
        // Asks about what is sent, which is not always what the model wrote: of two equal keys
        // one counts.
        let input: Value = match parse(input) {
            Ok(i) => i,
            Err(e) => return e,
        };
        let name = &self.about.name;
        if let Err(denied) = approve(ctx, name, &format!("call {name}: {input}")).await {
            return denied;
        }
        let params = json!({ "name": self.about.remote, "arguments": input });
        let launch = &self.server.launch;
        let started = self.server.server.get_or_init(|| launch.late());
        let server = match started.await {
            Ok(s) => s,
            Err(e) => return ToolOutput::err(format!("MCP server {}: {e}", launch.name)),
        };
        let result: CallResult = match server.request("tools/call", &params, CALL).await {
            Ok(r) => r,
            Err(e) => return ToolOutput::err(e),
        };
        let mut texts = Vec::new();
        let mut images = Vec::new();
        for part in result.content {
            match part {
                Part::Text { text } => texts.push(text),
                // The API takes only text in a failed result.
                Part::Image { .. } if result.is_error => {
                    texts.push("[an image, not shown]".to_owned());
                }
                Part::Image { data } => {
                    let bytes = STANDARD.decode(data).map_err(|e| e.to_string());
                    let image = match bytes {
                        Ok(b) => read::image(b, ctx).await,
                        Err(e) => Err(e),
                    };
                    match image {
                        Ok(i) => images.push(i),
                        Err(e) => texts.push(format!("[an image: {e}]")),
                    }
                }
                Part::Resource { resource } => texts.push(match resource.text {
                    Some(t) => t,
                    None => format!("[binary data: {}]", resource.uri),
                }),
                Part::ResourceLink { uri } => texts.push(format!("[link: {uri}]")),
                Part::Other => texts.push("[content qwea cannot show]".to_owned()),
            }
        }
        let mut text = texts.join("\n");
        // The API refuses empty text, and with it the whole conversation from then on.
        if text.trim().is_empty() {
            text = match result.structured {
                Some(v) => v.to_string(),
                None if images.is_empty() => "(no output)".to_owned(),
                None => "The image:".to_owned(),
            };
        }
        // Leaves room for the path of the saved text, which must not be cut out.
        let max = MAX_OUTPUT.min(ctx.budget / 4 * 3);
        let mut content = head_tail(&text, max).into_owned();
        if text.len() > max
            && let Some(mut file) = ctx.outputs.and_then(|o| o.create("mcp"))
        {
            file.write(text.as_bytes());
            if let Some(note) = file.keep() {
                content.push('\n');
                content.push_str(&note);
            }
        }
        ToolOutput {
            images,
            is_error: result.is_error,
            ..ToolOutput::ok(content)
        }
    }
}

#[cfg(test)]
mod test {
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;
    use std::time::Duration;

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use serde_json::json;
    use serde_json::value::RawValue;

    use super::Mcp;
    use crate::approval::Approval;
    use crate::outputs::Outputs;
    use crate::profile::BashLimits;
    use crate::sandbox::Sandbox;
    use crate::sink::Sink;
    use crate::tool::{ToolCtx, ToolOutput};

    /// Checks that it gets an answer to its ping, and logs what it is told.
    const SERVER: &str = r#"
answer() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$1" "$2"; }
echo 'a log line on stdout'
while read -r l; do
  printf '%s\n' "$l" >> log
  id=$(printf %s "$l" | sed 's/.*"id":\([0-9]*\).*/\1/')
  case "$l" in
  *'"initialize"'*) answer "$id" '{"protocolVersion":"2025-06-18","capabilities":{}}' ;;
  *'"cursor":"p2"'*)
    echo '{"jsonrpc":"2.0","id":"x","method":"ping"}'; read -r pong
    case "$pong" in *'"id":"x"'*'"result":{}'*) ;; *) exit 1 ;; esac
    answer "$id" '{"tools":[{"name":"die","inputSchema":{"type":"object"}},{"name":"slow","inputSchema":{"type":"object"}},{"name":"odd","inputSchema":{"type":"object","properties":{"$filter":{}}}},{"name":"either","inputSchema":{"type":"object","anyOf":[]}}]}' ;;
  *'notifications/initialized'*)
    echo '{"jsonrpc":"2.0","id":"r","method":"roots/list"}' ;;
  *'"empty":true'*) answer "$id" '{"content":[{"type":"text","text":""}],"isError":true}' ;;
  *'"shot":true'*) answer "$id" '{"content":[{"type":"text","text":"failed"},{"type":"image","data":"!"}],"isError":true}' ;;
  *'"only":true'*) answer "$id" "{\"content\":[{\"type\":\"image\",\"data\":\"$PIXEL\"}]}" ;;
  *'"tools/list"'*) answer "$id" '{"tools":[{"name":"say.it","description":"Says it","inputSchema":{"type":"object"}}],"nextCursor":"p2"}' ;;
  *'"name":"die"'*) exit 0 ;;
  *'"fail":true'*) answer "$id" '{"content":[{"type":"text","text":"no"}],"isError":true}' ;;
  *'"long":true'*) answer "$id" "{\"content\":[{\"type\":\"text\",\"text\":\"$(printf '%09000d' 7)\"}]}" ;;
  *'"name":"say.it"'*) answer "$id" '{"content":[{"type":"text","text":"hi"},{"type":"image","data":"!","mimeType":"image/png"},{"type":"new"}]}' ;;
  esac
done
"#;

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir().join(format!("qwea-mcp-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).expect("mkdir");
            Self(d)
        }

        async fn start(&self, servers: serde_json::Value) -> (Mcp, Vec<String>) {
            let config = self.0.join("mcp.json");
            let text = json!({ "mcpServers": servers }).to_string();
            std::fs::write(&config, text).expect("write");
            Mcp::start(&config, &self.0.join("project"), None).await
        }

        fn log(&self) -> String {
            std::fs::read_to_string(self.0.join("log")).unwrap_or_default()
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    async fn call(
        mcp: &Mcp,
        cwd: &Path,
        approval: Approval,
        name: &str,
        input: &str,
    ) -> ToolOutput {
        let outputs = std::sync::Arc::new(Outputs::new(cwd.join("out")));
        let ctx = ToolCtx {
            wake: None,
            cwd,
            approval,
            sink: &Sink::Null,
            workers: None,
            asked: OnceLock::new(),
            outputs: Some(&outputs),
            sandbox: None,
            budget: 4000,
            vision: true,
            bash: BashLimits::default(),
        };
        let input = RawValue::from_string(input.to_owned()).expect("json");
        mcp.find(name).expect("tool").run(&input, &ctx).await
    }

    #[tokio::test]
    async fn tools_are_listed_called_and_cancelled() {
        let d = Dir::new("call");
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(1, 1)
            .write_to(&mut png, image::ImageFormat::Png)
            .expect("png");
        let pixel = STANDARD.encode(png.into_inner());
        let env = json!({ "PIXEL": pixel });
        let server = json!({ "command": "sh", "args": ["-c", SERVER], "env": env });
        let (mcp, notes) = d.start(json!({ "my server": server })).await;
        assert_eq!(
            notes,
            [
                "mcp: my server (3 tools)",
                "warning: mcp: my server: odd left out: a parameter has a name the API does not take",
                "warning: mcp: my server: either left out: its input has alternatives",
            ]
        );
        let root = format!(r#""uri":"file://{}/project/"#, d.0.display());
        assert!(d.log().contains(&root), "{}", d.log());
        let names: Vec<_> = mcp.defs().map(|t| t.name.into_owned()).collect();
        assert_eq!(
            names,
            ["my_server_say_it", "my_server_die", "my_server_slow"]
        );

        let say = "my_server_say_it";
        let out = call(&mcp, &d.0, Approval::ReadOnly, say, r#"{"a":1}"#).await;
        assert!(out.is_error && !d.log().contains("tools/call"));

        let out = call(&mcp, &d.0, Approval::Yes, say, r#"{"a":1}"#).await;
        assert!(!out.is_error);
        let lines: Vec<_> = out.content.lines().collect();
        assert_eq!((lines.len(), lines[0]), (3, "hi"), "{lines:?}");
        assert!(d.log().contains(r#""arguments":{"a":1}"#));

        let out = call(&mcp, &d.0, Approval::Yes, say, r#"{"fail":true}"#).await;
        assert!(out.is_error && &*out.content == "no");

        for (input, text, images) in [
            (r#"{"empty":true}"#, "(no output)", 0),
            (r#"{"shot":true}"#, "failed\n[an image, not shown]", 0),
            (r#"{"only":true}"#, "The image:", 1),
        ] {
            let out = call(&mcp, &d.0, Approval::Yes, say, input).await;
            assert_eq!((&*out.content, out.images.len()), (text, images), "{input}");
        }
        let deep = format!(r#"{{"a":{}{}}}"#, "[".repeat(200), "]".repeat(200));
        assert!(call(&mcp, &d.0, Approval::Yes, say, &deep).await.is_error);

        let out = call(&mcp, &d.0, Approval::Yes, say, r#"{"long":true}"#).await;
        assert!(out.content.len() < 4000);
        let path = out.content.split("full output: ").nth(1).expect("path");
        let saved = std::fs::read_to_string(path.trim().trim_end_matches(']')).expect("saved");
        assert_eq!(saved.len(), 9000);

        let slow = call(&mcp, &d.0, Approval::Yes, "my_server_slow", "{}");
        let slow = tokio::time::timeout(Duration::from_millis(200), slow).await;
        assert!(slow.is_err());
        for _ in 0..100 {
            if d.log().contains("notifications/cancelled") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(d.log().contains("notifications/cancelled"));

        for _ in 0..2 {
            let out = call(&mcp, &d.0, Approval::Yes, "my_server_die", "{}").await;
            assert_eq!(&*out.content, "the server has ended");
        }
    }

    #[tokio::test]
    async fn a_server_that_ends_or_reads_nothing_is_noticed() {
        let d = Dir::new("deaf");
        // Leaves a process behind that keeps its stdout open.
        let left = SERVER.replace("exit 0", "sleep 30 & exit 0");
        // Reads nothing after it has listed its tools.
        let deaf = SERVER.replace(
            r#"*'"cursor":"p2"'*)"#,
            r#"*'"cursor":"p2"'*) exec 0<&-; answer "$id" '{"tools":[]}'; sleep 30;;
  never)"#,
        );
        // Stops reading when the call is already in the pipe, so that no write fails.
        let late = deaf
            .replace("exec 0<&-; answer", "answer")
            .replace("sleep 30;;", "sleep 1; exec 0<&-; sleep 30;;");
        assert_ne!(late, deaf);
        let server = |s: String| json!({ "command": "sh", "args": ["-c", s] });
        let (mcp, _) = d
            .start(json!({ "left": server(left), "deaf": server(deaf), "late": server(late) }))
            .await;
        for tool in ["late_say_it", "left_die", "deaf_say_it"] {
            let out = call(&mcp, &d.0, Approval::Yes, tool, "{}");
            let out = tokio::time::timeout(Duration::from_secs(20), out).await;
            let out = out.unwrap_or_else(|_| panic!("{tool}: no answer in 20 s"));
            assert_eq!(&*out.content, "the server has ended", "{tool}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn servers_may_clean_up_before_they_are_killed() {
        let d = Dir::new("end");
        let server = format!("trap 'echo bye > bye; exit' TERM\n{SERVER}");
        let server = json!({ "command": "sh", "args": ["-c", server] });
        let (mcp, _) = d.start(json!({ "s": server })).await;
        drop(mcp);
        assert!(d.0.join("bye").exists());
    }

    #[tokio::test]
    async fn a_fork_starts_servers_of_its_own_when_it_needs_them() {
        let d = Dir::new("fork");
        let server = format!("trap 'echo $$ >> ended; exit' TERM; echo $$ >> started\n{SERVER}");
        let server = json!({ "command": "sh", "args": ["-c", server] });
        let (mcp, _) = d.start(json!({ "s": server })).await;
        let lines = |f: &str| {
            let text = std::fs::read_to_string(d.0.join(f)).unwrap_or_default();
            text.lines().map(str::to_owned).collect::<Vec<_>>()
        };
        let fork = mcp.fork().fork();
        assert_eq!(fork.defs().count(), mcp.defs().count());
        assert_eq!(lines("started").len(), 1);
        // Two first calls at once, of different tools, share one start.
        let (a, b) = tokio::join!(
            call(&fork, &d.0, Approval::Yes, "s_say_it", "{}"),
            call(&fork, &d.0, Approval::Yes, "s_say_it", r#"{"fail":true}"#),
        );
        assert_eq!((a.is_error, &*b.content), (false, "no"));
        let started = lines("started");
        assert_eq!(started.len(), 2);
        // Ends in the background, and only its own.
        let start = std::time::Instant::now();
        drop(fork);
        assert!(start.elapsed() < Duration::from_millis(100));
        for _ in 0..100 {
            if !lines("ended").is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(lines("ended"), started[1..]);
        let out = call(&mcp, &d.0, Approval::Yes, "s_say_it", "{}").await;
        assert!(!out.is_error, "{}", out.content);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_original_waits_for_servers_of_forks() {
        let d = Dir::new("fork-end");
        let server = format!("trap 'sleep .2; echo bye >> bye; exit' TERM\n{SERVER}");
        let server = json!({ "command": "sh", "args": ["-c", server] });
        let (mcp, _) = d.start(json!({ "s": server })).await;
        let fork = mcp.fork();
        call(&fork, &d.0, Approval::Yes, "s_say_it", "{}").await;
        drop(fork);
        drop(mcp);
        let byes = std::fs::read_to_string(d.0.join("bye")).expect("bye");
        assert_eq!(byes.lines().count(), 2);
    }

    #[tokio::test]
    async fn a_fork_does_not_run_a_script_the_agent_can_change() {
        let d = Dir::new("script");
        let script = d.0.join("server.sh");
        std::fs::write(&script, SERVER).expect("write");
        let config = d.0.join("mcp.json");
        let servers = json!({ "mcpServers": { "s": { "command": "sh", "args": [script] } } });
        std::fs::write(&config, servers.to_string()).expect("write");
        // It can always change the temporary directory.
        let sandbox = Sandbox::new("qwea".into(), &d.0, &[]).expect("sandbox");
        let (mcp, notes) = Mcp::start(&config, &d.0, Some(&sandbox)).await;
        assert_eq!(
            notes,
            [
                "mcp: s (3 tools)",
                "warning: mcp: s: odd left out: a parameter has a name the API does not take",
                "warning: mcp: s: either left out: its input has alternatives"
            ]
        );
        assert!(
            !call(&mcp, &d.0, Approval::Yes, "s_say_it", "{}")
                .await
                .is_error
        );
        let out = call(&mcp.fork(), &d.0, Approval::Yes, "s_say_it", "{}").await;
        assert!(
            out.content.starts_with("MCP server s: not started"),
            "{}",
            out.content
        );
    }

    #[tokio::test]
    async fn servers_that_fail_are_named() {
        let d = Dir::new("fail");
        let (mcp, notes) = d
            .start(json!({
                "a": { "command": "sh", "args": ["-c", "echo no token >&2; exit 1"] },
                "b": { "url": "https://example.org/mcp" },
                "c": { "command": "/nonexistent", "enabled": false },
            }))
            .await;
        assert_eq!(mcp.defs().count(), 0);
        assert_eq!(
            notes,
            [
                "warning: mcp: a: the server has ended: no token",
                "warning: mcp: b: only servers with a `command` are supported",
            ]
        );
        let (_, notes) = Mcp::start(&d.0.join("none"), &d.0, None).await;
        assert!(notes.is_empty());
    }
}
