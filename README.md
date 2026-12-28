# qwea

Anthropic-compatible router. It pools several Anthropic API-key accounts and OpenAI ones, serves `POST /v1/messages` and `POST /v1/chat/completions` for any pooled model (requests and streams are translated when the client format is not the provider's), spreads load so no single account hits its limit, fails over on rate limits without the client noticing, and records tokens, USD cost, energy and cooling-water estimates for every request. Point Claude Code or Oh My Pi at it with `ANTHROPIC_BASE_URL`.

API keys only. Anthropic's terms forbid third parties from routing Free/Pro/Max OAuth credentials, so the router never stores them and rejects any inbound credential that is not one of its own client keys.

Subscribers can route their own traffic through their locally logged-in, unmodified `claude` binary: the optional `[claude_cli]` backend at `http://127.0.0.1:7878/claude-cli` (text only, loopback and admin keys only, recorded as `value_usd`, not spend). See `docs/router.md`.

Status: v0.3 "Router core" is done; v0.4 "Agent harness" is in progress. Unix only.

## Quickstart

```sh
qwea key create laptop --admin           # prints qwea-sk-...
qwea account add work-1 < ~/keys/work-1  # repeat per account
qwea router serve
ANTHROPIC_BASE_URL=http://127.0.0.1:7878 ANTHROPIC_AUTH_TOKEN=qwea-sk-... claude
export QWEA_ADMIN_KEY=qwea-sk-...        # admin key from `qwea key create`
qwea usage --since 24h --group-by model
```

Details, config reference and methodology: `docs/router.md`.

## Agent
`qwea agent` is a terminal agent for the router or the Anthropic API: `chat`, `code` (read, write, edit, bash, grep, glob; default) and `orchestrate` (parallel `native` or `claude-code` sub-agents). `write`, `edit` and `bash` ask first unless `--yes`; sessions are recorded for `--resume`.

```sh
export QWEA_KEY=qwea-sk-...                # from `qwea key create me`
qwea agent --mode chat -p "hi"             # one prompt
qwea agent                                 # REPL, code mode
qwea agent --mode orchestrate --yes        # sub-agents; qwea tools run without asking
```

Flags, approvals, sessions, workers and the Claude terms note: `docs/agent.md`.

## Layout

| Path | Purpose |
| --- | --- |
| `crates/qwea-wire` | Provider enum and wire subset: usage, SSE usage tap, request probe, rate-limit headers |
| `crates/qwea-translate` | Pure Messages and Chat Completions translation: requests, responses, SSE streams, errors |
| `crates/qwea-ledger` | Price table, footprint estimate, SQLite usage ledger |
| `crates/qwea-pool` | Account scheduling state machine |
| `crates/qwea-proc` | Process-group kill/terminate and `claude` env scrubbing, shared by router and agent |
| `crates/qwea-router` | axum proxy server |
| `crates/qwea-agent` | Agent loop, tools, sessions and sub-agent workers behind `qwea agent` |
| `crates/qwea-cli` | `qwea` binary |
| `docs/agent.md` | `qwea agent` guide |
| `docs/rust-style.md` | Code style, enforced by `rustfmt.toml` and the clippy lint table |

## Development

```sh
devenv shell   # or direnv allow
check          # template self-checks + fmt, clippy, test, doc
```

Workflow: `CONTRIBUTING.md`.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option. Unless you state otherwise, any contribution you submit for inclusion is dual licensed as above, without additional terms.
