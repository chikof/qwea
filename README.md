# qwea

Anthropic-compatible router. It pools several Anthropic accounts (API keys or OAuth credentials) and OpenAI API-key accounts, serves `POST /v1/messages` and `POST /v1/chat/completions` for any pooled model (requests and streams are translated when the client format is not the provider's), spreads load so no single account hits its limit, fails over on rate limits without the client noticing, and records tokens, USD cost, energy and cooling-water estimates for every request. Point Claude Code or Oh My Pi at it with `ANTHROPIC_BASE_URL`.

Inbound requests must use one of the router's own client keys; Anthropic API keys and OAuth tokens presented by clients are rejected with `401`. Pool only API keys and OAuth credentials that are your own or your organization's: `qwea account login` stores and refreshes an OAuth credential in the ledger, and `qwea account import` accepts a static OAuth token.

Subscribers can also route their own traffic through their locally logged-in, unmodified `claude` binary: the optional `[claude_cli]` backend at `http://127.0.0.1:7878/claude-cli` (text only, loopback and admin keys only, recorded as `value_usd`, not spend). See `docs/router.md`.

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

The router pools **API keys only**, your own or your organization's. It never stores Claude subscription (OAuth) credentials, and it rejects any inbound credential that is not one of its own client keys. Anthropic's [terms](https://code.claude.com/docs/en/legal-and-compliance) forbid third parties from routing Free, Pro or Max credentials.

To use your own subscription, the optional [`claude-cli` backend](docs/router.md#claude-cli-backend) and `qwea agent --claude-code` run your unmodified `claude` binary with its own login. You are responsible for using them within your terms.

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
