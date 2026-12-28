# Changelog

All notable changes to this project are documented here. Format: [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Versioning: [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added
- Commands that only read files run without a question. They start in a sandbox without changes, network or services, and qwea asks when they try more.
- Native sub-agents can use the MCP servers. Each one gets servers of its own when it first needs them.
- `qwea report` shows where time and tokens of your agent sessions went, which calls gave nothing new, and what you noted with `/feedback`.
- Full-screen UI: `/rewind` goes back to before an earlier message, with the conversation and the files.
- The model keeps a task list with `tasks`. The full-screen UI shows it, and it survives a compaction.
- The usage line, `/usage` and the status line show what a session cost, at API prices for Claude Code. Prices of Claude 5.6 and 5.2 models.
- The agent can read web pages with `web_fetch`. It asks per site. An MCP tool of that name (server `web`, tool `fetch`) is left out.
- Full-screen UI: `p` in an approval question allows all actions of that kind for the project, in later sessions too. `/approvals reset` forgets them.
- Full-screen UI: a desktop notification and a bell when a question waits or a long turn ends while you look elsewhere. `notify = false` in `agent.toml` turns them off.
- Full-screen UI: `@` searches the files of the project and puts a path in your message.
- `~/.config/qwea/agent.toml` holds defaults for `qwea agent` and named models. `--model <name>` begins with one, `/model` lists them and switches within a conversation.
- Full-screen UI: `/resume`, or `--resume` without an id, lists the earlier sessions to search and continue one.
- Full-screen UI: a resumed session has the map of its last sub-agents again. The steps of `claude-code` ones are kept in the session too.
- Full-screen UI: the input has a cursor, several lines, word keys, and Up for earlier messages.
- A session that is open in one qwea cannot be opened in a second one.
- Full-screen UI: a map of the sub-agents (Ctrl-O or `/agents`) with what each one does, its context use and its full log. `claude-code` workers show their steps too.
- Full-screen UI: a new look. Tool calls are a trail of steps with their result, time and changed lines, answers are formatted, and questions take the place of the input, which grows as you type.
- Full-screen UI: the model can run commands in the background and gets the result when they end. `/jobs` lists and stops them.
- Full-screen UI: the mouse wheel scrolls, `/` opens a list of commands, and `a` in an approval question allows all actions of that kind for the session (`/approvals`).
- After Ctrl-C the model is told that you stopped it, so it does not take up the old request again.
- In the full-screen UI the model can set itself a reminder with `remind`, instead of waiting with `sleep`. `/reminders` lists them.
- In orchestrate mode the agent has `bash`, to run the tests after its sub-agents. Native sub-agents have session files, and the tokens of one that failed count.
- The commands of the `bash` tool run with `AGENT=1`; `bun test` and others then print shorter reports.
- The agent uses the tools of the MCP servers in `~/.config/qwea/mcp.json`.
- `qwea agent --profile <path>` tunes prompts, tool descriptions and output limits for a model. `evals/run.mjs` compares two profiles.
- The agent follows `AGENTS.md` (or `CLAUDE.md`) files and knows the skills in `.agents/skills` and `.claude/skills`; `--no-instructions` ignores them.
- `/undo` puts the files of a git repository back as they were before the last turn that could change some.
- In the full-screen UI, a message sent while a turn runs reaches the model with the next tool result.
- Sandbox: on Linux 6.2 or later the agent's `bash`, `write` and `edit` can change files only in the repository, temporary directories and build caches. `--allow-write` adds a directory, `--no-sandbox` turns it off.
- Images: the agent's `read` tool opens them, `--image`, Ctrl-V and dropped files attach them, and `--tui` draws them (kitty graphics, also inside tmux, or half blocks).
- `qwea agent --claude-code` uses your own Claude Code CLI and its login as the model, with qwea's tools, approvals and sessions. Off by default; for personal use.
- Long agent conversations are compacted before they outgrow the model's context window, or with `/compact`. The session log keeps the original. `--context` sets the window; llama.cpp servers report theirs.
- `qwea agent --tui --resume` shows the earlier conversation, and long command output is kept whole next to the session.
- Agent session files also record events: setup, turns, model calls with tokens and duration, and tool calls with duration, exit code and approval outcome. Existing sessions still resume. See `docs/agent.md`, Sessions.
- `qwea agent --tui` (#23): opt-in full-screen terminal UI (ratatui) with a bottom status bar (mode, title, model, directory, git branch, context usage), scrollable transcript, one pane per sub-agent in orchestrate mode, approval popups and Ctrl-C to cancel a turn. The line REPL and `-p` are unchanged. See `docs/agent.md`.
- Cross-format routing (#5, step 4): `POST /v1/messages` with a non-`claude-` model and at least one `openai` account is translated to Chat Completions and served by OpenAI (non-stream and SSE, tool calls included); `POST /v1/chat/completions` with a `claude-*` model is translated to Messages and served by Anthropic (the final usage chunk only when the client sent `stream_options.include_usage: true`). Untranslatable requests (for example `thinking` toward OpenAI, `n` above 1 toward Anthropic, unknown fields) answer `400` in the client's error envelope without reaching the provider; provider errors are rewritten into the client's envelope, and a 2xx body that cannot be expressed in the client's API is `502`. Usage is read from the provider's untranslated bytes (`backend` `api` or `openai`), pooling, stickiness and failover are unchanged. A non-stream body over 8 MiB or unreadable is `502`, a cut or broken cross-format stream ends with an error event in the client's format, a client leaving mid-read is recorded as `499`. The `cross-format routing arrives later` `400`s are gone. See `docs/router.md`.
- Provider abstraction (#5, step 1): `qwea_wire::Provider` (`anthropic`, `openai`; `Provider::for_model`: `claude-` prefix is Anthropic, anything else OpenAI). `[[account]]` gains `provider` (default `anthropic`), `[upstream]` gains `openai_base_url` (default `https://api.openai.com`), and `qwea account add <label> --provider <anthropic|openai>` / `qwea account list` show it. The pool only picks accounts of the model's provider; a non-`claude-` model with no OpenAI account falls back to Anthropic (unchanged behavior for Anthropic-only configs), a `claude-` model with only OpenAI accounts answers `400` "no account serves model <m>". `/admin/status` and `qwea status` show each account's provider. Upstream sends choose the base URL and auth header (`Authorization: Bearer` for OpenAI) per provider; no OpenAI endpoint yet. `RateLimitSnapshot::from_headers` is now `from_anthropic_headers`.
- OpenAI upstream and `POST /v1/chat/completions` passthrough (#5, step 3): `openai` accounts now serve OpenAI Chat Completions on `[upstream] openai_base_url`. The request body is sent unchanged and the response relayed byte for byte with the same pooling, stickiness and failover as `/v1/messages`; router-made errors on this endpoint use the OpenAI error envelope. OpenAI classification: `429` with `insufficient_quota` caps the account for 1 hour, other `429` cools down for `retry-after` or the reset of the empty `x-ratelimit-*` bucket (`6m0s`, `1s`, `120ms`), `401` invalid, `503` overloaded (no penalty), other `5xx` fault. `RateLimitSnapshot::from_openai_headers` maps the tokens bucket to the input slot. Usage is read from the JSON body or the last stream chunk (`prompt_tokens` minus `cached_tokens` is input, `cached_tokens` is cache read, `cache_write_tokens` is booked as 5m cache write, `completion_tokens` is output). A streaming request that did not ask for usage gets `stream_options.include_usage` injected and the extra usage-only chunk is not relayed; everything else is byte-identical. New ledger `backend = openai` (no migration; counted as spend like `api`) and OpenAI prices in `prices.toml` from <https://developers.openai.com/api/docs/pricing> (standard tier, fetched 2026-11-01), including `-YYYY-MM-DD` snapshot ids. `/v1/models` stays Anthropic-only.
- `qwea-translate` crate (#5): pure, IO-free translation between Anthropic Messages and OpenAI Chat Completions in both directions: requests (`messages_to_chat`, `chat_to_messages`, `chat_wants_usage`), JSON responses (`chat_to_message`, `message_to_chat`), error bodies (`chat_error_to_messages`, `messages_error_to_chat`) and incremental SSE streams (`ChatToMessagesStream`, `MessagesToChatStream`). Anthropic thinking maps to `reasoning_content` (echoed `reasoning_content` in a Chat history is dropped). Requests are checked against an allowlist: any field neither mapped nor on the documented drop list (for example `output_config`, `web_search_options`, `strict: true`, thinking, `top_k`, document blocks, `n` above 1, `logprobs`, non-text `response_format`, audio) returns `TranslateError::Unsupported` naming it instead of being dropped. Response faults are `TranslateError::Upstream` (502).
- `qwea agent --style <list>` and REPL `/style <list>` / `/style off`: opt-in output styles `terse` and `minimal`, each one fixed block appended to the system prompt after the mode prompt; native workers inherit them. See `docs/agent.md`.
- Agent `bash` tool output compression (#6): ANSI/VT escape sequences are stripped, `\r` redraws are resolved like a terminal (column 0, later text overwrites, `ESC [K` erases) and runs of 3 or more identical consecutive lines collapse to `<line> [×N]`, before the head/tail cut.
- Rust memory-layout conventions: `.agents/skills/rust-layout/SKILL.md`, a `## Memory layout` section in `docs/rust-style.md`, workspace clippy lints `rc_buffer`, `trivially_copy_pass_by_ref`, `large_types_passed_by_value`, `inefficient_to_string` and `large_stack_arrays`, and compile-time size asserts on `TokenCounts`, `Outcome`, `UsageRecord` and `RecordTemplate`.
- Forgejo labels and milestones for the agent harness (`Scope/Agent`, v0.4, v0.5).
- qwea-wire: `SseEvents`, an incremental SSE parser that yields every event (name and data), for the agent harness.
- `qwea agent`, new crate `qwea-agent`: a terminal agent for the router or the Anthropic API, documented in `docs/agent.md`. `--mode chat` (no tools), `code` (default; tools `read`, `write`, `edit`, `bash`, `grep`, `glob`, at most 100 model calls per turn) and `orchestrate` (tools `read`, `grep`, `glob`, `spawn_agent`; calls made in one message run in parallel). Interactive REPL (`/mode`, `/usage`, `/exit`) or one-shot `-p <prompt>`; Ctrl-C cancels the running turn; streams the answer, retries connect errors, 429, 529 and 5xx, prints a token usage line per turn, marks the system prompt and last block for prompt caching, and records sessions (`0700` directory, `0600` files) under `<data dir>/qwea/sessions` for `--resume <id>`. `write`, `edit` and `bash` ask first; `--yes` allows them, `--read-only` denies them, without a terminal they are denied. Tool output is cut in the middle past a size limit. Workers are `native` (a qwea coding agent with its own context, no nesting) or `claude-code` (the user's own `claude --print` login, never an API key or the router, client keys scrubbed from its environment); worker tokens count in the turn usage line and approval questions name the asking worker (`[a1] allow ...`). Flags `--mode`, `--model`, `--max-workers` (1 to 1024, default 4), `--claude`, `--worker-timeout-mins` (1 to 10080, default 30), `--url`; key from `QWEA_KEY` or `--key`.
- `qwea-proc` crate: process-group kill and terminate and `claude` environment scrubbing, moved out of `qwea-router` and shared with the agent.
- Pooling Anthropic-compatible router (`qwea-router`): spreads load across API-key accounts by rate-limit headroom, sticks a conversation to one account to keep its prompt cache, and fails over on 429, spend caps, 401, 529 and 5xx before the first response byte.
- Router `[server]` keys `upstream_timeout_secs` (default 600) and `shutdown_grace_secs` (default 30).
- Usage ledger (`qwea-ledger`): SQLite record per request with tokens, USD cost from an embedded and overridable price table, and energy and cooling-water estimates.
- `qwea` CLI (`qwea-cli`): `router serve`, `account`, `key`, `usage` and `status` commands.
- Router documentation: `docs/router.md`.
- Ledger `backend` column (`api` or `claude-cli`, schema v2; existing rows migrate as `api`), a separate `value_usd` total for subscription usage at list price in `/admin/usage` and `qwea usage`, and `group_by=backend` / `--group-by backend`.
- Router `claude-cli` backend: optional `[claude_cli]` table (`binary`, `max_concurrency`) serves a text-only `POST /claude-cli/v1/messages` (stream and non-stream) through the operator's unmodified `claude` binary and its own login. Admin keys only; the router refuses to start with a non-loopback `listen`. Rows are recorded with `backend = claude-cli`.
- Cargo workspace (`crates/`), Rust toolchain in devenv, and cargo fmt/clippy/test/doc in `check` and CI.

- Workflow base: labels, milestones, starter issues, branch protection and repo settings in `.forgejo/project.json`, applied by `scripts/bootstrap.mjs`.
- Conventional Commits lint: `commit-msg` hook in `.githooks/` and a PR commit check in CI.
- CI workflow `.forgejo/workflows/ci.yml`.
- Issue templates (bug report, feature request, enhancement) and a pull request template.
- Nix dev environment (`devenv.nix`, `devenv.yaml`, `.envrc`, `.env.example`): workflow tooling, `check` script, devenv git-hooks for commit-lint and shellcheck.
- Agent instructions (`AGENTS.md`) and skills for Forgejo, git and new-repo setup (`.agents/skills/`).
- Rust style: `docs/rust-style.md` (Google Rust Style Guide as tool-enforced and review rules, clippy lint table) and `rustfmt.toml`.

### Fixed
- `qwea agent` `claude-code` workers book cache writes as 1-hour when the CLI reports `cache_creation.ephemeral_1h_input_tokens`; they were all counted as 5-minute writes. Refs #2.
- Security: `qwea agent` no longer lets the model read client keys from process files: `read`, `write`, `edit`, `grep` and `glob` refuse `environ`, `cmdline`, `mem`, `auxv`, `fd` and similar under `/proc/<pid>` (any process) and `/proc/self` (result `refused: agent process files`; checked on the path and again on the opened file; walks over `/` or `/proc` skip them), and on Linux the agent calls `prctl(PR_SET_DUMPABLE, 0)` at startup so `bash` children cannot read `/proc/$PPID/environ`. A `--key` value stays in `/proc/<pid>/cmdline`; use `QWEA_KEY`. New `qwea_proc::set_non_dumpable`.
### Changed
- Release profile uses `lto = "fat"`.
- `Ledger` stores its path as `Arc<Path>` instead of `Arc<PathBuf>`.
- `bootstrap.mjs` sets `core.hooksPath` only when `devenv.nix` is absent (devenv's git-hooks refuse to install otherwise); `--no-issues` skips starter issues.
- Router config rejects unknown keys in every table instead of ignoring them.
- Router answers `504` `timeout_error` when upstream times out after the send, and `502` for other post-send errors, without failing over.
- Router answers `502` "upstream account rejected" instead of passing an upstream `401` through; an upstream `403` passes through and no longer disables the account.
- Router no longer follows upstream redirects and forwards the query string on every proxied endpoint.
- Router ends in-flight work with `503` "router is shutting down" when the shutdown grace period ends.
- Ledger `status` is `499` when the client left (including before upstream answered) and `502` when upstream broke off a stream; `priced = 0` also marks usage that could not be read.
- Prices match `-0` alias ids such as `claude-opus-4-0`.
- `qwea usage` and `qwea status` no longer follow redirects and time out after 5 s to connect or 30 s in total.
- `qwea router serve` logs to stderr, and a second Ctrl-C or SIGTERM exits at once with code 130.
