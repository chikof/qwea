# qwea
Sign in with `qwea account login work --provider chatgpt`. Use `qwea agent --account work --model chatgpt/gpt-5` directly, or request `chatgpt/gpt-5` through the router. Subscription requests never fall back to metered OpenAI keys.

An Anthropic-compatible router that pools API accounts, and a terminal coding agent, in one `qwea` binary. Written in Rust.

```mermaid
flowchart LR
  C[Claude Code, Oh My Pi,<br>qwea agent] --> R[qwea router]
  R --> A[Anthropic API keys]
  R --> O[OpenAI API keys]
  R --> L[(usage ledger)]
```

**Status:** early. The router core (v0.3) is done and the agent (v0.4) is in progress. Unix only.

## What you get

**Router**

- Serves `POST /v1/messages` and `POST /v1/chat/completions`, and translates requests and streams when the client format differs from the provider's.
- Spreads load across accounts and fails over when one is rate limited.
- Keeps a conversation on one account, so prompt caches keep working.
- Records tokens, USD cost, and energy and cooling-water estimates for every request.

**Agent**

- Three modes: `chat`, `code` and `orchestrate` (parallel sub-agents).
- Line REPL or full-screen terminal UI (`--tui`).
- Asks before it writes, edits, runs commands or fetches web pages. Commands that only look can run without a question.
- Sandboxed file changes (Linux 6.2+ with Landlock), `/undo`, and resumable sessions.
- Runs through the router, the Anthropic API, a local model server, or your own Claude Code CLI.

## Install

You need Rust (the version is pinned in `rust-toolchain.toml`) and a C toolchain.

```sh
git clone https://github.com/chikof/qwea && cd qwea
cargo install --locked --path crates/qwea-cli
```

## Router

```sh
qwea key create laptop --admin           # prints qwea-sk-... once
qwea account add work-1 < ~/keys/work-1  # one API key per account, repeat as needed
qwea key create me                       # second key, for the agent; prints once
qwea router serve
```

Then, in another shell:

```sh
ANTHROPIC_BASE_URL=http://127.0.0.1:7878 ANTHROPIC_AUTH_TOKEN=qwea-sk-... claude
QWEA_ADMIN_KEY=qwea-sk-... qwea usage --since 24h --group-by model
```

Configuration, failover rules and estimate methodology: [docs/router.md](docs/router.md).

## Agent

With the router running (it reads keys at start, so create them first):

```sh
export QWEA_KEY=qwea-sk-...      # the `me` key
qwea agent --mode chat -p "hi"   # one prompt
qwea agent --tui                 # full-screen UI, code mode
```

Approvals only cover changes and web requests. The read tools never ask and can read any file your user can, so read [the guide](docs/agent.md) before you point the agent at a machine with secrets.

## Accounts and terms

The router pools API keys and [Anthropic and ChatGPT OAuth accounts](docs/router.md#accounts-and-oauth). `qwea account login <label>` stores a refreshable credential in `ledger.db`. `qwea account import <label>` reads a static `sk-ant-oat...` token from stdin and stores it in `router.toml`. Clients still need a qwea client key: the router rejects inbound OAuth tokens.

For direct Anthropic requests, `qwea agent --url https://api.anthropic.com` can use `ANTHROPIC_OAUTH_TOKEN` or `CLAUDE_CODE_OAUTH_TOKEN`. The separate [`claude-cli` backend](docs/router.md#claude-cli-backend) and `qwea agent --claude-code` run your unmodified `claude` binary with its own login. Use only credentials you are authorized to use under [Anthropic's terms](https://code.claude.com/docs/en/legal-and-compliance).

## Development

```sh
devenv shell   # or: direnv allow
check          # self-checks, fmt, clippy, tests, docs
```

| Crate | Purpose |
| --- | --- |
| `qwea-cli` | The `qwea` binary |
| `qwea-router` | axum proxy server |
| `qwea-agent` | Agent loop, tools, sessions, sub-agents |
| `qwea-pool` | Account scheduling state machine |
| `qwea-translate` | Messages and Chat Completions translation |
| `qwea-wire` | Wire types: usage, streams, rate-limit headers |
| `qwea-ledger` | Prices, footprint estimates, SQLite ledger |
| `qwea-proc` | Process-group handling and environment scrubbing |

See [CONTRIBUTING.md](CONTRIBUTING.md) for the workflow and [docs/rust-style.md](docs/rust-style.md) for code style.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option. Unless you state otherwise, any contribution you submit for inclusion is dual licensed as above, without additional terms.
