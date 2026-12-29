//! Command line definition.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use qwea_ledger::GroupBy;
use qwea_wire::Provider;

/// Run and administer the qwea pooling router.
#[derive(Parser, Debug)]
#[command(name = "qwea", version)]
pub(crate) struct Cli {
    /// Router config file (default: `$QWEA_CONFIG`, else `<config dir>/qwea/router.toml`).
    #[arg(long, global = true, env = "QWEA_CONFIG", value_name = "PATH")]
    pub(crate) config: Option<PathBuf>,
    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(Subcommand, Debug)]
pub(crate) enum Command {
    /// Run the router server.
    Router {
        #[command(subcommand)]
        action: RouterAction,
    },
    /// Manage pooled API-key accounts (Anthropic or OpenAI).
    Account {
        #[command(subcommand)]
        action: AccountAction,
    },
    /// Manage client keys that may call the router.
    Key {
        #[command(subcommand)]
        action: KeyAction,
    },
    /// Show usage, cost, energy and water per group.
    Usage(UsageArgs),
    /// Show where time and tokens of your agent sessions went, and your `/feedback`.
    Report(ReportArgs),
    /// Run the qwea agent: chat, code or orchestrate.
    Agent(AgentArgs),
    /// Show per-account health, in-flight requests and headroom.
    Status(RemoteArgs),
    /// Run a shell command that can change files only below the given directories. The agent's
    /// `bash` tool uses it.
    #[command(hide = true)]
    Sandboxed {
        /// Directory or file that may be changed; can be repeated.
        #[arg(long)]
        write: Vec<PathBuf>,
        /// Change nothing and reach nothing. A command that tries ends by SIGUSR2.
        #[arg(long, conflicts_with = "write")]
        look: bool,
        /// The command, for `sh -c`.
        command: String,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum RouterAction {
    /// Serve until SIGINT or SIGTERM.
    Serve {
        /// Log as JSON lines.
        #[arg(long)]
        json_logs: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum AccountAction {
    /// Add an account; the API key is read from one line of stdin, never from argv.
    Add {
        /// Unique account label.
        label: String,
        /// Upstream the key belongs to.
        #[arg(long, default_value = "anthropic", value_name = "anthropic|openai")]
        provider: Provider,
    },
    /// Log in with subscription OAuth and store the credential for an account.
    Login {
        /// Unique account label.
        label: String,
        /// Subscription provider.
        #[arg(long, default_value = "anthropic", value_name = "anthropic|chatgpt")]
        provider: Provider,
        /// Also request the `org:create_api_key` scope.
        #[arg(long)]
        org: bool,
        /// Listen for a loopback callback (default for ChatGPT).
        #[arg(long, conflicts_with = "manual")]
        local: bool,
        /// Paste the full redirect URL (Claude also accepts `code#state`).
        #[arg(long, conflicts_with = "local")]
        manual: bool,
    },
    /// Add an Anthropic OAuth token read from stdin as a static account credential.
    Import {
        /// Unique account label.
        label: String,
    },
    /// List labels with provider and the last 4 characters of each key.
    List,
    /// Remove an account.
    Remove {
        /// Account label.
        label: String,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum KeyAction {
    /// Create a client key and print it once.
    Create {
        /// Unique client label.
        label: String,
        /// Allow `/admin/*` (usage and status).
        #[arg(long)]
        admin: bool,
    },
    /// List client labels.
    List,
    /// Remove a client key.
    Remove {
        /// Client label.
        label: String,
    },
}

/// Where and how to reach a running router's admin API.
#[derive(Args, Debug)]
pub(crate) struct RemoteArgs {
    /// Router base URL (default: `http://<server.listen from the config>`).
    #[arg(long)]
    pub(crate) url: Option<String>,
    /// Admin client key. Prefer setting `QWEA_ADMIN_KEY`: a key on the command line is visible
    /// in `ps` and shell history.
    #[arg(long, env = "QWEA_ADMIN_KEY", hide_env_values = true)]
    pub(crate) key: Option<String>,
}

#[derive(Args, Debug)]
pub(crate) struct UsageArgs {
    /// Window: `<n>h` or `<n>d`.
    #[arg(long, default_value = "24h", value_parser = parse_since)]
    pub(crate) since: String,
    /// Group rows by this dimension.
    #[arg(long, default_value = "model", value_parser = parse_group_by)]
    pub(crate) group_by: String,
    #[command(flatten)]
    pub(crate) remote: RemoteArgs,
}

#[derive(Args, Debug)]
pub(crate) struct ReportArgs {
    /// Window: `<n>h` or `<n>d`.
    #[arg(long, default_value = "7d", value_parser = parse_since)]
    pub(crate) since: String,
}

fn parse_group_by(s: &str) -> Result<String, String> {
    s.parse::<GroupBy>()
        .map(|_| s.to_owned())
        .map_err(|e| e.to_string())
}

fn parse_since(s: &str) -> Result<String, String> {
    qwea_router::parse_since(s)
        .map(|_| s.to_owned())
        .ok_or_else(|| "expected <n>h or <n>d with n >= 1".to_owned())
}

#[derive(Args, Clone, Debug)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent command line flags"
)]
pub(crate) struct AgentArgs {
    /// What the agent does: `chat`, `code` (default) or `orchestrate`.
    #[arg(long)]
    pub(crate) mode: Option<qwea_agent::Mode>,
    /// Output styles, comma-separated: `terse`, `minimal`. `minimal` has no effect in chat mode.
    #[arg(long)]
    pub(crate) style: Option<qwea_agent::Styles>,
    /// Model name, or a name from `agent.toml` (default: `claude-sonnet-5-5`).
    #[arg(long)]
    pub(crate) model: Option<String>,
    /// Use this stored OAuth account directly, without the router.
    #[arg(long,conflicts_with_all=["url","claude_code"])]
    pub(crate) account: Option<String>,
    /// Context window of the model in tokens (default: what the server reports, else from the
    /// model name).
    #[arg(long, value_parser = clap::value_parser!(u64).range(4096..=100_000_000))]
    pub(crate) context: Option<u64>,
    /// Run this one prompt, print the answer and exit.
    #[arg(short = 'p', long)]
    pub(crate) prompt: Option<String>,
    /// Send this image with the first prompt (PNG, JPEG, GIF or WebP); can be repeated.
    #[arg(long, value_name = "PATH")]
    pub(crate) image: Vec<PathBuf>,
    /// Full-screen terminal UI.
    #[arg(long, conflicts_with = "prompt")]
    pub(crate) tui: bool,
    /// Run tools without asking.
    #[arg(long, conflicts_with = "read_only")]
    pub(crate) yes: bool,
    /// Deny write, edit, bash and web_fetch.
    #[arg(long)]
    pub(crate) read_only: bool,
    /// Harness profile (TOML): prompts, tool descriptions and limits tuned for a model.
    #[arg(long, value_name = "PATH")]
    pub(crate) profile: Option<PathBuf>,
    /// Ignore AGENTS.md and CLAUDE.md files and skills.
    #[arg(long)]
    pub(crate) no_instructions: bool,
    /// Let tools change files anywhere, not only in the repository (or working directory), /tmp
    /// and build caches.
    #[arg(long)]
    pub(crate) no_sandbox: bool,
    /// Let tools change files in this directory too; can be repeated.
    #[arg(long, value_name = "DIR", conflicts_with = "no_sandbox")]
    pub(crate) allow_write: Vec<PathBuf>,
    /// Sub-agents `spawn_agent` runs at once.
    #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u32).range(1..=1024))]
    pub(crate) max_workers: u32,
    /// Get answers from your own Claude Code CLI and its login instead of the router or an API.
    /// Tools, approvals and the session stay qwea's. For personal use; see docs/agent.md.
    #[arg(long, conflicts_with = "url")]
    pub(crate) claude_code: bool,
    /// The Claude Code binary for `--claude-code` and `claude-code` sub-agents.
    #[arg(long, default_value = "claude")]
    pub(crate) claude: PathBuf,
    /// Minutes one sub-agent may run.
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..=10_080))]
    pub(crate) worker_timeout_mins: u64,
    /// Continue the session with this id; with `--tui` and no id, choose one from a list.
    #[arg(long, value_name = "ID", num_args = 0..=1, default_missing_value = "")]
    pub(crate) resume: Option<String>,
    /// Router or API base URL (default: `http://<server.listen from the config>`).
    #[arg(long)]
    pub(crate) url: Option<String>,
    /// Client key. Prefer setting `QWEA_KEY`: a key on the command line is visible in `ps` and
    /// shell history.
    #[arg(long, env = "QWEA_KEY", hide_env_values = true)]
    pub(crate) key: Option<String>,
}
