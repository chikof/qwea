# qwea router

An Anthropic-compatible HTTP router. It pools several Anthropic accounts (API keys or OAuth credentials) and OpenAI API-key accounts, spreads load so no single account hits its limit, fails over to another account when one is rate limited, and records tokens, USD cost, energy and cooling water for every request. Claude Code and Oh My Pi use it through `ANTHROPIC_BASE_URL`.

Unix only. The config is read at start; changes need a restart.

## Quickstart

```sh
qwea key create laptop --admin           # prints qwea-sk-... once
qwea account add work-1 < ~/keys/work-1  # repeat per account
qwea router serve
ANTHROPIC_BASE_URL=http://127.0.0.1:7878 ANTHROPIC_AUTH_TOKEN=qwea-sk-... claude
export QWEA_ADMIN_KEY=qwea-sk-...         # the --admin key, for usage and status
qwea usage --since 24h --group-by model
```

`qwea key create` prints the plaintext key once on stdout; only its SHA-256 is stored. `qwea account add` reads the account's API key from stdin and refuses a terminal, so the key never lands in shell history. `qwea account login` runs the Anthropic OAuth PKCE flow and stores the credential in `ledger.db`; `qwea account import` adds a static `sk-ant-oat...` token from stdin. `qwea router serve` refuses to start with zero accounts unless `[claude_cli]` is configured.

### Commands

| Command | Purpose |
| --- | --- |
| `qwea router serve [--config PATH] [--json-logs]` | Run the router. |
| `qwea account add <label> [--provider anthropic\|openai]` | Add an API-key account (key on stdin); provider defaults to `anthropic`. |
| `qwea account login <label> [--org] [--manual \| --local]` | Open the printed authorization URL. Paste `code#state`, a redirect URL with state, or a raw code on stdin (default). `--local` listens on `http://localhost:53692/callback` instead. `--org` also requests `org:create_api_key`. |
| `qwea account import <label>` | Add a static Anthropic OAuth token (`sk-ant-oat...`) read from stdin. |
| `qwea account list` | List accounts: label, provider and masked key or `oauth`, tab-separated. |
| `qwea account remove <label>` | Remove an account and any stored OAuth credential for it. |
| `qwea key create <label> [--admin]` | Create a client key. `--admin` allows `/admin/*`. |
| `qwea key list` | List client keys. |
| `qwea key remove <label>` | Remove a client key. |
| `qwea usage [--since 24h] [--group-by model\|account\|client\|day\|backend] [--url URL] [--key KEY]` | Usage report from `/admin/usage`; `cost USD` is API spend, `value USD` is subscription usage at list price. |
| `qwea status [--url URL] [--key KEY]` | Account provider and health from `/admin/status`. |

Environment: `QWEA_CONFIG` (config path), `QWEA_ADMIN_KEY` (admin key for `usage` and `status` when `--key` is absent), `RUST_LOG` (log filter, default `info`). Exit codes: 0 ok, 1 runtime error, 2 usage error.

CLI behaviour: `usage` and `status` never follow redirects (the admin key must not reach another host) and give up after 5 s to connect or 30 s in total. `router serve` writes its logs, text or `--json-logs`, to stderr. The first Ctrl-C or SIGTERM starts the graceful shutdown; a second one exits at once with code 130, without flushing the ledger.

## Files

| What | Where |
| --- | --- |
| Config | `$QWEA_CONFIG`, else `<config dir>/qwea/router.toml` (`~/.config/qwea/router.toml` on Linux) |
| Price override | `prices.toml` next to `router.toml` (optional) |
| Footprint override | `footprint.toml` next to `router.toml` (optional) |
| Ledger | `<data dir>/qwea/ledger.db` (`~/.local/share/qwea/ledger.db` on Linux) |

## Config reference

```toml
[server]
listen = "127.0.0.1:7878"   # host:port, must parse as a socket address
queue_wait_secs = 20        # longest total wait for a cooling account before answering 429
max_attempts = 3            # upstream sends per request, including the first; >= 1
upstream_timeout_secs = 600 # API: longest wait for response headers, and for each later body read; /claude-cli: deadline on the whole run; >= 1
shutdown_grace_secs = 30    # after a shutdown signal, time in-flight requests and streams get to finish

[upstream]
anthropic_base_url = "https://api.anthropic.com"
openai_base_url = "https://api.openai.com"   # used by `provider = "openai"` accounts
claude_code_version = "2.1.336"               # OAuth User-Agent and billing header version

[[account]]
label = "work-1"            # unique; shown in status and the ledger
provider = "anthropic"      # "anthropic" (default) or "openai"; picks the upstream and the auth header
api_key = "sk-ant-..."      # or omit and set oauth = true for a stored `account login` credential

[[client_key]]
label = "laptop"            # unique; shown in the ledger
sha256 = "<64 lowercase hex>"   # SHA-256 of the full plaintext key
admin = false               # true: may call /admin/* and /claude-cli/*

[claude_cli]                # optional; absent disables /claude-cli
binary = "claude"           # PATH lookup or absolute path
max_concurrency = 1         # claude processes at once; >= 1
```

All values shown for `[server]`, `[upstream]` and `[claude_cli]` are the defaults; each table and key may be omitted. `[[account]]` and `[[client_key]]` have no defaults, except `provider`, which defaults to `anthropic` so existing configs keep working. An unknown `provider` value is an error. Anthropic API-key accounts send the key as `x-api-key`, OpenAI accounts as `Authorization: Bearer`. An Anthropic account whose `api_key` starts with `sk-ant-oat` is treated as a static OAuth token, and `oauth = true` uses the credential stored in `ledger.db` by `qwea account login` (it is refreshed five minutes before expiry and the rotated pair is persisted). `oauth` and `api_key` exclude each other and `oauth` supports Anthropic and ChatGPT; existing configs remain valid. `openai` accounts serve `POST /v1/chat/completions` (see Providers below). `provider` is only written back to the file when it is not `anthropic`. Unknown keys are an error in every table, so a typo such as `queue_wait_sec` is rejected at load instead of silently using the default.

Validation at load: account labels unique and non-empty, each account has `api_key` or `oauth = true` (not both), OAuth accounts are Anthropic, client-key labels unique and non-empty, at least one `[[client_key]]`, every `sha256` exactly 64 lowercase hex characters, `listen` parses as `host:port`, `max_attempts >= 1`, `upstream_timeout_secs >= 1`, `upstream.claude_code_version` is non-empty single-line printable ASCII; with `[claude_cli]`, `listen` must be a loopback address and `max_concurrency >= 1`. Zero accounts is valid for the CLI commands that edit the file; `serve` refuses it unless `[claude_cli]` is configured.

Scheduling knobs are fixed defaults compiled into the router (not in `router.toml`). They were chosen without load data and should be retuned after real use:

| Knob | Default | Meaning |
| --- | --- | --- |
| `sticky_min_headroom` | `0.15` | A conversation stays on its account while that account's headroom is at least this. |
| `inflight_penalty` | `0.05` | Headroom subtracted per in-flight request when scoring accounts. |
| `default_cooldown` | 30 s | Cooldown after a 429 without `retry-after`. |
| `fault_threshold` | `3` | Consecutive server faults that take an account out. |
| `fault_cooldown` | 30 s | How long a faulty account stays out. |
| `session_ttl` | 1 h | Idle time after which a conversation mapping expires. |
| `session_capacity` | `4096` | Maximum conversation mappings kept (oldest evicted). |

## How pooling works

Requests go to `POST /v1/messages` (Anthropic accounts) or `POST /v1/chat/completions` (OpenAI accounts). For each one the router reads `model`, `stream`, and a **session key** (a hash of model, `tools`, `system` and the first message, so every turn of one conversation maps to the same key and different conversations differ). Dated model ids such as `claude-haiku-4-5-20251001` are normalized to `claude-haiku-4-5` for scheduling.

**Headroom.** The router remembers the `anthropic-ratelimit-{requests,input-tokens,output-tokens}-{limit,remaining,reset}` headers of each account's responses, per model. A response that carries only some buckets updates those; the others keep their last known value. Headroom is the smallest `remaining / limit` over the known buckets. A bucket whose reset time has passed counts as full (1.0); an account with no known limits counts as 1.0.

**Picking an account**, in this order:

1. Eligible accounts: of the provider that serves the model (see below), not already tried for this request, not rejected (`Invalid`), not spend capped, not in a fault cooldown, and with no active cooldown for this model.
2. **Stickiness first.** If the session key maps to an eligible account whose headroom is at least `sticky_min_headroom`, use it.
3. Otherwise pick the highest `headroom - inflight_penalty * inflight`. Ties go to fewer in-flight requests, then the lower label. The session key is then remapped to the chosen account.

Stickiness exists because Anthropic prompt caches are per organization. Moving a conversation between accounts forfeits its cache, so the cost of the cached prefix is paid again. Stickiness is checked before headroom scoring; reversing the order would destroy cache hits. A conversation only moves when its account drops below the headroom floor or becomes ineligible.

When every other account has already failed this request, the exclusion list is cleared and the pool is asked again, both before giving up and before queueing on a cooldown, so an account without a cooldown may be retried within `max_attempts`.

Each send holds a lease on its account, which counts as one in-flight request until the response body ends. A lease takes one outcome report: the first report counts and later ones are ignored.

**Provider per model.** A model id starting with `claude-` is served by `anthropic` accounts, any other id by `openai` accounts. The pool only considers accounts of that provider. The client endpoint only decides the API format of the request and the answer: when it differs from the provider's, the router translates (see "Cross-format routing").

- `/v1/messages` with a `claude-` model and only `openai` accounts: `400` `invalid_request_error` "no account serves model `<model>`" (an Anthropic-shaped error body), recorded with account `-`; `GET /v1/models` in that config answers `400` "no anthropic account configured". `count_tokens` and `/v1/models` always use `anthropic` accounts.
- `/v1/messages` with a non-`claude-` model: with no `openai` account configured it goes to the `anthropic` accounts as before, so an Anthropic-only config with an Anthropic-compatible gateway and its own model ids keeps working. With at least one `openai` account the model belongs to OpenAI and the request is translated to Chat Completions (see "Cross-format routing").
- `/v1/chat/completions` with a non-`claude-` model and no `openai` account: `400` `invalid_request_error` "no account serves model `<model>`" in the OpenAI error envelope. It never falls back to `anthropic` accounts, because the body is a Chat Completions request.
- `/v1/chat/completions` with a `claude-` model: served by the `anthropic` accounts through cross-format translation (see "Cross-format routing"). With only `openai` accounts it answers `400` "no account serves model `<model>`" in the OpenAI error envelope.

If no account is eligible, the pool answers with the earliest instant any non-rejected account recovers, or "empty" when every account is rejected (or there are none).

## OpenAI accounts and `/v1/chat/completions`

An account with `provider = "openai"` holds an OpenAI API key (sent as `Authorization: Bearer`) and serves `POST /v1/chat/completions` on `[upstream] openai_base_url`. Clients authenticate with a qwea client key in `Authorization: Bearer` (what OpenAI SDKs send) or `x-api-key`, as on `/v1/messages`. Pointing an OpenAI SDK at the router:

```sh
OPENAI_BASE_URL=http://127.0.0.1:7878/v1 OPENAI_API_KEY=qwea-sk-... your-client
```

The request body is sent to OpenAI unchanged and the response is relayed byte for byte, with the same pooling, stickiness, failover and queueing as `/v1/messages`. Router-made errors on this endpoint (`400`, `401`, `413`, `429`, `502`, `503`, `504`) use OpenAI's error envelope `{"error":{"message","type","param","code"}}`. Only `content-type`, `x-request-id`, `request-id`, `retry-after` and `cache-control` are copied from upstream; `x-ratelimit-*` describes one pooled account and is dropped. `GET /v1/models` stays Anthropic-only.

**Session key.** A hash of the model, `tools` and every message up to and including the first `user` message (the system prompt is a message in this format). OpenAI prompt caches are per organization too, so a conversation sticks to its account.

**Classification.**

| Upstream response | Outcome | Notes |
| --- | --- | --- |
| 2xx | Success | Stores `x-ratelimit-*` headers. |
| 429 with `error.code` or `error.type` `insufficient_quota` | SpendCapped | Whole account out for 1 hour, then probed again. OpenAI states no resume time and an operator can top up at any moment. |
| other 429 | RateLimited | Cooldown for `retry-after` (whole seconds), else for the reset of the empty `x-ratelimit-reset-requests` / `-tokens` bucket (the later when both are empty), else the sooner reset, else 30 s. |
| 401 | Invalid | As on Anthropic: the client sees `502` "upstream account rejected". |
| 503 | Overloaded | OpenAI answers 503 for "engine overloaded" and `Slow Down`: provider-wide, no penalty to the account. |
| other 5xx | ServerFault | As on Anthropic. |
| any other status (400, 403, 404, ...) | Neutral | Passed through; a 403 can be per request (model or region), so the account stays usable. |

`x-ratelimit-{limit,remaining,reset}-{requests,tokens}` feed headroom like the Anthropic headers. Their `reset` is a duration (`6m0s`, `1s`, `120ms`) counted from the response time. OpenAI has one combined tokens bucket, which fills the input-tokens slot; there is no output-tokens bucket.

**Usage.** The response `usage` is read from the JSON body, or from the last stream chunk. `prompt_tokens` minus `prompt_tokens_details.cached_tokens` (and minus `cache_write_tokens`, when present) is `input`; `cached_tokens` is `cache_read`; `cache_write_tokens` is booked as `cache_write_5m`; `completion_tokens` is `output` (reasoning tokens are inside it already). A stream carries `usage` only when the request has `stream_options.include_usage: true`, so for a streaming request that does not ask for it the router rewrites the body: `stream_options` is added, set to `{"include_usage":true}` when `null`, or gets `include_usage` forced to `true` (other keys inside it stay). Every other member keeps its order and its value text byte for byte; the `stream_options` object is re-serialized (its keys may be reordered) and whitespace between members is dropped. The extra final chunk (`choices: []` with `usage`) is then not relayed, so the client sees the stream it asked for; every other byte, including keep-alive comments and line endings, is identical. When the client asked for usage itself, nothing is rewritten and nothing is stripped. A body whose `stream_options` is neither an object nor `null` is sent unchanged (OpenAI rejects it) and its stream relayed whole. A stream that ends without `data: [DONE]`, or carries an `error` object, is recorded as `502` like a cut Anthropic stream; a stream without any `usage` (a compatible gateway that ignores `include_usage`) is recorded with zero tokens and `priced = 0`.

**Ledger.** Rows have `backend = openai`, the requested model, and are priced from `prices.toml` (OpenAI section). OpenAI cost is spend (`cost_usd`), like `api` rows.

## Cross-format routing

A client may use either API for any pooled model. When the endpoint's format is not the provider's, the router translates the request, sends it to the provider's own endpoint and translates the answer back. The translation is the pure `qwea-translate` crate; nothing about it is configured.

| Client | Model | Goes to | Translation |
| --- | --- | --- | --- |
| `POST /v1/messages` | non-`claude-`, with at least one `openai` account | `openai` account, `/v1/chat/completions` | Messages to Chat Completions and back |
| `POST /v1/chat/completions` | `claude-*` | `anthropic` account, `/v1/messages` | Chat Completions to Messages and back |
| `POST /v1/messages` | `claude-*`, or any model with no `openai` account | `anthropic` account | none, bytes passed through |
| `POST /v1/chat/completions` | non-`claude-` | `openai` account | none, bytes passed through |

So `qwea agent --model gpt-4o`, Claude Code with a GPT model id, or an OpenAI SDK asking for `claude-sonnet-5` all work against the same pool. The Anthropic-only fallback is unchanged: with no `openai` account a non-`claude-` id on `/v1/messages` still goes to the `anthropic` accounts untouched.

**What translates.** Text, system prompts, images (base64 and URLs), tool definitions, `tool_choice`, tool calls and tool results, `stop`/`stop_sequences`, `max_tokens`/`max_completion_tokens`, `temperature`, `top_p`, `user`, streaming (events are translated as they arrive, tool-call arguments are rebuilt into one `input_json_delta` or the other way round) and finish reasons. Chat requests without `max_tokens` get `max_tokens` 4096 toward Anthropic, which requires it. `cache_control` is dropped toward OpenAI (it caches automatically). Fields that change sampling or bookkeeping but not content (`seed`, penalties, `logit_bias`, `store`, `service_tier`, `metadata`, ...) are dropped.

**What is rejected.** Anything that cannot be expressed in the other API is refused with `400` `invalid_request_error` naming the field, never dropped silently, and the provider is not contacted (and no ledger row is written, like any request rejected before dispatch). Toward OpenAI: `thinking` (unless `disabled`), `top_k`, document and other unknown content blocks, images inside `tool_result`, server tools, `strict: true` tools, more than 4 `stop_sequences`, and any request field the translator does not know. Toward Anthropic: `n` above 1, `logprobs`, `top_logprobs`, a `response_format` other than `text`, audio, `reasoning_effort`, legacy `functions`, non-function tools, `strict: true` tools, audio and file parts, `temperature` above 1, `temperature` together with a `top_p` other than 1, and any unknown field. The `400` uses the client's error envelope, not the provider's.

**Reasoning.** Anthropic thinking toward a Chat client is emitted as `reasoning_content` (message) or `delta.reasoning_content` (stream), the DeepSeek convention that OpenAI-compatible clients read; redacted thinking is the text `[redacted]`. With `thinking.display: omitted` the text is empty, so Chat clients often see no reasoning. An assistant `reasoning_content` echoed back in a Chat history is dropped, because Anthropic needs signed thinking blocks the router cannot rebuild. `reasoning_content` from an OpenAI-compatible provider is ignored on the way to a Messages client.

**Usage and the ledger.** Usage is read from the provider's own bytes before they are translated, so cost is the provider's: rows have `backend = api` for Anthropic and `openai` for OpenAI, the requested model, and the same token classes as without translation. For a streaming request toward OpenAI the translated body always asks for `stream_options.include_usage`, whatever the client sent, and the usage chunk goes into the translator, which turns it into the final `message_delta` usage. For a Chat client served by Anthropic, the final usage chunk (empty `choices`, `usage`) is sent only when the client asked for `stream_options.include_usage: true`; the ledger records usage either way.

**Errors.** A non-2xx provider answer (after the usual failover) keeps its status and is rewritten into the client's envelope: the message is kept, `type` follows the status (`rate_limit_error`, `invalid_request_error`, ...). `retry-after` is passed on. A 2xx body the router cannot express in the client's API (an unknown content block, a tool call with invalid arguments) is `502` `api_error`; its usage is still recorded. A non-stream body over 8 MiB answers `502` "upstream answer too large" and a read error while reading it `502` "upstream read failed"; usage is taken from whatever was read (a cut JSON body rarely has any, so such a row is zero tokens and unpriced although the provider billed it). A client that leaves while that body is read gets a `499` row, like everywhere else.

Once the stream has started the headers are gone, so failures arrive as an error event in the client's format (`event: error` for Messages, `data: {"error":...}` then `[DONE]` for Chat) followed by a clean end. That holds for an error event or garbage from the provider, a provider stream that ends before its terminator (`message_stop` / `[DONE]`) and a transport error while reading it; the ledger row of the last two is `502`. Only the shutdown grace cut still aborts the connection. **The ledger follows the provider's stream, not what the client saw:** when the translator itself rejects a stream the provider finished cleanly (for example an OpenAI tool call whose `arguments` are not a JSON object and whose `finish_reason` is not `length`) the client gets an error event but the row keeps the provider's `200` and its usage, because the provider did bill the request. Read a `200` row as "the provider answered", not as "the client got a good answer".

**Pooling.** The same attempt loop as without translation: failover on 429, spend caps, 401, 5xx, queueing, cooldowns, per-provider pool. The session key is computed from the client's request (as on the same-format endpoints, so a conversation keeps its account whichever provider serves it), and stickiness applies unchanged. The `x-ratelimit-*` and `anthropic-ratelimit-*` headers are not passed on, as before. A non-stream answer is read whole (up to 8 MiB) before it is translated, so it is not delivered incrementally.


## Failover

The router classifies every upstream response into an outcome. Retryable outcomes move the request to another account, up to `max_attempts` sends in total.

| Upstream response | Outcome | Scope of the penalty | Retry on another account | Effect |
| --- | --- | --- | --- | --- |
| 2xx | Success | none | n/a | Stores rate-limit headers, clears the model cooldown, resets the fault counter. |
| 429 with `error_code` `enforced_spend_limit_reached` | SpendCapped | whole account, all models | yes | Account out until 00:00 UTC on the first day of next month. |
| other 429 | RateLimited | one (account, model) pair | yes | Cooldown for `retry-after` seconds, else 30 s; stores headers. |
| 400 with message starting `You have reached your specified` | SpendCapped | whole account | yes | Account out for 1 hour, then probed again (the message gives a resume time in prose; it is not parsed). |
| 401 | Invalid | whole account | yes | Account out until the operator fixes the key and restarts. |
| 529 | Overloaded | none (provider-wide) | yes | No penalty to the account. |
| other 5xx | ServerFault | whole account after repeats | yes | After 3 consecutive faults, account out for 30 s. |
| connect error (10 s connect timeout) | ServerFault | as above | yes | As above. |
| timeout after the request was sent | none | none | no | `504` `timeout_error` "upstream response timed out"; no penalty. |
| other error after the request was sent | ServerFault | as above | no | `502` `api_error` "upstream request failed". |
| any other status (e.g. 400, 403, 404, 413, 3xx) | Neutral | none | no | Passed through to the client; stores headers. |

Rules:

- Failover happens **only before the first byte reaches the client**. A 2xx answer is reported as success as soon as its headers arrive, and from then on the body is relayed as-is. After the first streamed byte there is no failover, and a mid-stream upstream error ends the body with an error.
- On the last allowed attempt, a retryable upstream error is returned to the client: status and body (capped at 1 MiB), plus the `content-type`, `request-id`, `x-request-id`, `retry-after` and `cache-control` headers. A final connect error gives `502` `api_error` "upstream unreachable".
- A final `401` is not passed through, since it would tell the client its own qwea key is bad. The client gets `502` `api_error` "upstream account rejected", and the upstream status is logged at error level.
- A request that already reached upstream is never sent to another account, since upstream may still be generating and billing it. So a timeout or a broken connection after the send does not fail over.
- A `403` can be per request (a model or beta the organization lacks), so it passes through and the account stays usable.
- Upstream redirects are not followed: a `3xx` reaches the client as-is, so the account key never goes to another host.
- The query string is forwarded unchanged on every proxied endpoint, for example `/v1/messages?beta=true` or `/v1/models?limit=2`.
- If every eligible account is cooling, the request **queues**: when the earliest recovery is within the remaining `queue_wait_secs` budget, the router sleeps and tries again (a wait is not an attempt). Otherwise it answers `429` `rate_limit_error` "all upstream accounts are rate limited" with a `retry-after` header (seconds until the earliest recovery, at least 1).
- No usable account at all (all `Invalid`, or none configured) gives `503` `api_error` "no usable upstream accounts".
- `POST /v1/messages/count_tokens` and `GET /v1/models` go through the same pick and failover path, with no session key and no ledger row. `count_tokens` bodies are OAuth-shaped for OAuth accounts like `/v1/messages`.
- `GET /healthz` returns `200 ok` without authentication.
- **Shutdown.** After SIGINT or SIGTERM the router stops accepting connections and gives in-flight requests and streams `shutdown_grace_secs`. When that ends, a request still waiting for upstream gets `503` `api_error` "router is shutting down", an open stream is cut with an error, and the ledger is flushed and closed.

## Accounts and OAuth
`qwea account login work --provider chatgpt` uses the public Codex registration, not an officially supported third-party OAuth contract. Allow the loopback callback on port 1455 (1457 if busy), or pass `--manual` and paste the complete redirect URL. Restart the router after login. The account uses `provider = "chatgpt"` and `oauth = true`, never an API key. Router and direct agent share rotated tokens in `ledger.db`.

Use `chatgpt/gpt-5` on Messages or Chat Completions. Only ChatGPT subscriptions serve `chatgpt/` aliases, never a paid API key. Bare `gpt-5` uses the existing routing rules. Codex always streams internally; JSON responses are capped at 8 MiB. `max_tokens` and `max_completion_tokens` are not enforced upstream, including the agent's 16384-token budget. Unsupported generation controls and `count_tokens` are rejected.

`qwea account login` stores the access token, refresh token and expiry by label in `<data dir>/qwea/ledger.db`. On a request within five minutes of expiry, the router refreshes under a per-account lock and saves the rotated pair atomically before use. `qwea account import` instead stores a static token in `router.toml`; replace it manually when it expires. Neither file is encrypted. Protect both files and their backups.

Only OAuth accounts send `Authorization: Bearer` instead of `x-api-key` to Anthropic. The router sends `anthropic-version: 2023-06-01`, an SSE or JSON `Accept` header, `User-Agent: claude-cli/<claude_code_version> (external, cli)`, `x-app: cli` and merged `anthropic-beta` flags. It prepends the per-session billing header and Claude Code identity to Messages and token-count requests. Tool names gain `mcp_` on the way out and lose it on the way back, including when the router translates Chat Completions. Native JSON responses over 8 MiB pass through without rewriting.

Inbound authentication is still restricted to the router's own client keys (`x-api-key`, else `Authorization: Bearer`). Anything else, including Anthropic API keys (`sk-ant-api...`) and OAuth tokens (`sk-ant-oat...`), gets `401` `authentication_error`. A Claude Code session logged in with OAuth therefore cannot leak its token into the router as a client key. Pool only API keys and OAuth credentials that are your own or your organization's; the router does not resell access. Subscription users can also use the separate `claude-cli` backend below, which spawns the unmodified `claude` binary with its own login.

## claude-cli backend

`POST /claude-cli/v1/messages` serves a text-only Messages API through the operator's locally logged-in, **unmodified** `claude` binary (Claude Code), so a Free, Pro or Max subscription can be used for the operator's own requests.

**Why this is compliant.** Anthropic's [legal and compliance](https://code.claude.com/docs/en/legal-and-compliance) terms allow "an end user signing in [an] unmodified Claude Code binary [with their] own Claude subscription", and forbid third parties collecting, storing or routing plan credentials. The `claude-cli` backend never reads `~/.claude`, never sees, stores or forwards the `claude` process's OAuth token, and never sends it anywhere: the `claude` process signs in by itself. Inbound OAuth tokens are still rejected with `401`.

**Setup.**

```sh
claude                                  # log in once, interactively, as yourself
qwea key create me --admin              # /claude-cli is admin-only
# router.toml
#   [claude_cli]
qwea router serve
ANTHROPIC_BASE_URL=http://127.0.0.1:7878/claude-cli ANTHROPIC_API_KEY=qwea-sk-... your-client
qwea usage --group-by backend
```

**Who may use it.** Only admin client keys (others get `403` `permission_error`), and only on loopback: with `[claude_cli]` configured, `qwea router serve` refuses a non-loopback `server.listen` with "invalid config: [claude_cli] requires a loopback server.listen, got `0.0.0.0:7878`".

**How a request runs.** The router takes a slot (`max_concurrency`; waiting longer than `queue_wait_secs` gives `429` `rate_limit_error`), creates an empty `0700` temp directory as the working directory, and runs:

```sh
claude --print --output-format stream-json --verbose --include-partial-messages \
  --tools "" --no-session-persistence --safe-mode --strict-mcp-config --disable-slash-commands \
  --model=<request model> --system-prompt=<request system>
```

Non-streaming requests use `--output-format json` instead. `--bare` is never used: it disables OAuth. The prompt is written to stdin as plain text, then stdin is closed. The CLI's stderr is captured; its last 2 KiB are logged and added to the error message when the run fails.

**Environment.** The child inherits the router's environment except these variables, removed so the CLI uses the operator's own subscription login and can be pointed neither back at this router nor at another provider:

- every `ANTHROPIC_*` variable;
- `CLAUDE_CODE_API_BASE_URL`, `CLAUDE_CODE_CUSTOM_OAUTH_URL` and every `CLAUDE_CODE_GATEWAY_*` variable;
- the provider switches `CLAUDE_CODE_USE_BEDROCK`, `CLAUDE_CODE_USE_VERTEX`, `CLAUDE_CODE_USE_FOUNDRY`, `CLAUDE_CODE_USE_ANTHROPIC_AWS`, `CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD`, `CLAUDE_CODE_USE_MANTLE` and `CLAUDE_CODE_USE_GATEWAY`.

Other variables pass through, including `CLAUDE_CODE_OAUTH_TOKEN` (the operator's own credential, read by the CLI, never by qwea) and unrelated `CLAUDE_CODE_USE_*` feature flags.

- **Stream.** Each stdout line `{"type":"stream_event","parent_tool_use_id":null,"event":{...}}` is sent as `event: <event.type>\ndata: <event json>\n\n`, which is the API's own event. Other lines (`system`, `assistant`, sub-agent events) are dropped, as are lines that are not valid UTF-8 JSON and lines over 8 MiB. A `result` line with `is_error: true`, a stream that ends without `message_stop` (crash, non-zero exit) and the deadline each end the stream with a final SSE `error` event, and the row gets status 502.
- **Non-stream.** The result becomes a Message: `id` (`msg_cli_<session id>`), `type`, `role`, `model` (the requested id), one `text` content block, `stop_reason` (`end_turn` unless the CLI reports one), and `usage` with the Anthropic fields only (`input_tokens`, `output_tokens`, and the cache counts when present; zeros when the CLI reports none).
- **Failures before the first event** answer JSON. An `is_error` result whose API error was a 429, or whose CLI error category is `rate_limit` (from an `assistant` or `system`/`api_retry` line), gives `429` `rate_limit_error`; a 529 or `overloaded` gives `529` `overloaded_error`; any other `is_error` result, an exit without output or an unstartable binary gives `502` `api_error`. Passing `upstream_timeout_secs` gives `504` `timeout_error`.
- **Deadline.** `upstream_timeout_secs` covers the whole run and is enforced by a task that owns the process, so it holds even when the client stops reading.
- **End of output.** The response ends at the CLI's final `result` line, not at stdout end-of-file, so a helper the CLI left running that still holds stdout cannot keep the response open until the deadline.
- **Ending the process.** `claude` runs in its own process group. Every run ends with the group gone: if `claude` is still running (client disconnect, deadline, error), the group gets SIGTERM and `claude` gets 2 s to exit; then the whole group gets SIGKILL, so tools or helpers it started end too, even after a normal exit. The slot is released and the temp directory removed only after `claude` has been reaped. A client disconnect records a `499` row with any usage seen so far.
- `/claude-cli/v1/messages/count_tokens` and `/claude-cli/v1/models` answer `404` `not_found_error` to admin keys; like `messages`, they answer `401` or `403` first to anyone else, so a non-admin cannot tell whether the backend is configured.

**Ledger.** Rows have `backend = claude-cli`, account `claude-cli`, the requested model, and tokens from the CLI's API events. They are priced at API list price and reported as `value_usd`, never as `cost_usd`.

**Limits.**

- **Text only.** `tools`, `tool_use` and `tool_result` blocks, images and documents get `400` `invalid_request_error`. The CLI runs no tools. Thinking blocks in history are dropped.
- **Lossy history.** One user message is sent as is. A longer conversation is flattened into one prompt of `Human: ...` / `Assistant: ...` blocks, so the model sees a single user turn; prompt caching across turns is the CLI's, not the client's.
- **System prompt.** `system` (string or text blocks) becomes `--system-prompt`. Without one, "You are a helpful assistant." is passed so the CLI's own coding-agent prompt is not used. A system prompt over 128 KiB (one command-line argument) gets `413`.
- **Size and content.** A flattened prompt over 10 MB (the CLI's stdin limit) or a model id over 1 KiB gets `413`. A NUL byte in `model` or `system`, or a prompt with no text, gets `400`.
- **Ignored fields.** `max_tokens`, `temperature`, `stop_sequences`, `metadata` and similar fields are not passed to the CLI.
- **No failover** between API keys and the subscription in either direction: `/claude-cli` never uses a pooled account, and `/v1/messages` never uses the CLI.
- One request is one `claude` process, so expect seconds of start-up latency.

## Usage ledger

Every `POST /v1/messages` and `POST /v1/chat/completions` request writes one row to the SQLite database `<data dir>/qwea/ledger.db` (WAL mode, `synchronous=NORMAL`). Rows are queued to a dedicated writer thread (queue of 4096, batches of up to 256 per transaction); when the queue is full the record is dropped with a warning rather than blocking the request path. On shutdown the queue is flushed.

The row is written when the response body ends **or the client disconnects**, so partial usage of an aborted stream is still recorded. A client that leaves before upstream answered still gets a row with zero tokens, since upstream may bill the request. Requests that end in a router-made error (`429` queue timeout, `502`, `503`, `504`) are recorded too, with zero tokens; the account is `-` unless one was sent the request. Requests rejected before dispatch (`401`, `400`, `413`) are not recorded.

Table `usage`:

| Column | Meaning |
| --- | --- |
| `ts_ms` | Request start, Unix milliseconds. |
| `client` | Label of the client key. |
| `account` | Account label the request was last sent to (`-` if none). |
| `model` | Model id as the client requested it. |
| `status` | HTTP status returned to the client. A response cut short after a 2xx is recorded as `499` when the client left first (also before upstream answered, or when shutdown cut it) and `502` when upstream broke off (read error, SSE `error` event, or a stream without `message_stop`). Partial usage is still recorded. |
| `stream` | 1 if the client asked for a stream. |
| `attempts` | Upstream sends used, including the first. |
| `input_tokens`, `cache_write_5m`, `cache_write_1h`, `cache_read`, `output_tokens` | Token counts from the response. Streams merge `message_start` and `message_delta` usage, so cumulative `output_tokens` wins. |
| `cost_nusd` | Cost in nano-USD (integer, no floats for money). |
| `priced` | 0 when a successful response's model has no price entry, or its usage could not be read (cost recorded as 0). Router-made error rows have `priced = 1` and cost 0. |
| `energy_uwh`, `water_ul` | Estimated energy in micro-watt-hours and water in micro-litres. |
| `latency_ms`, `ttfb_ms` | Total time and time to the upstream's response headers. |
| `request_id` | Upstream `request-id` header, if any. |
| `backend` | `api` (pooled Anthropic API-key account), `openai` (pooled OpenAI API-key account) or `claude-cli` (the local `claude` binary on the operator's subscription). Added by schema v2; older rows migrate as `api`; `openai` needs no migration (text column). |

A usage report groups by `model`, `account`, `client`, `day` (UTC date) or `backend`, summing requests, errors (`status >= 400`), tokens, cost, value, unpriced requests, energy and water. `cost` sums `cost_nusd` of `api` and `openai` rows (real spend). `value` sums `cost_nusd` of `claude-cli` rows: subscription tokens priced at API list price, reported apart and never added to spend. Index: `ts_ms`.

The schema version is `PRAGMA user_version` (currently 2). Opening an older database migrates it in one transaction; a newer one is refused.

## Prices

`crates/qwea-ledger/src/prices.toml` is embedded in the binary. The Anthropic section is seeded from Anthropic's prompt-caching pricing table, fetched 2026-12-28; the OpenAI section from <https://developers.openai.com/api/docs/pricing> (standard tier), fetched 2026-11-01. Prices are USD per million tokens:

```toml
[models.claude-opus-5-5]
input = 4.0
cache_write_5m = 5.0
cache_write_1h = 8.0
cache_read = 0.20
output = 20.0

# Optional: when total input (input + both cache writes + cache read)
# is strictly above the threshold, these rates apply to the whole request.
[models.claude-haiku-5-5.long]
over_input_tokens = 100000
input = 0.5
# ...the other four rates
```

- Lookup: a model id matches a table key exactly, or after dropping a `-YYYYMMDD` (Anthropic) or `-YYYY-MM-DD` (OpenAI, `gpt-4o-2024-08-06`) snapshot suffix, then a `-0` alias suffix. `claude-haiku-4-5-20251001` finds `claude-haiku-4-5`; `claude-opus-4-0` and `claude-opus-4-0-20250514` find `claude-opus-4`.
- Keys use the API id order, so the older Haiku is `claude-3-5-haiku` (`claude-3-5-haiku-20241022` matches it), not `claude-haiku-3-5`.
- OpenAI keys are quoted because their ids contain dots (`[models."gpt-4.1"]`). `cache_read` is the listed cached-input rate. Chat Completions has one cache write class: `cache_write_5m` holds the 30 minute write rate of GPT-5.6 and later (1.25 times input), `cache_write_1h` the 12 hour rate (not used by Chat Completions), and older models have 0 for both because OpenAI does not charge for writes. Batch, Flex, Fast and regional-processing surcharges are not modeled. Models whose cached rate the page lists as "-" (the `-pro` models, gpt-4-turbo, gpt-4, gpt-3.5-turbo) have no cache discount, so `cache_read` repeats the input rate. `gpt-5.6-sol` is promotional pricing, available at least through November 21, 2026. OpenAI models missing from the page are left out and price to 0 with `priced = 0`.
- Pricing uses the model the API reports having served, falling back to the requested id.
- **Unknown models are never guessed.** They are stored with cost 0 and `priced = 0`, and reports show how many requests were unpriced. Add the model to `prices.toml` next to `router.toml`: `[models.*]` entries there replace embedded entries of the same key. The override is read at start.
- Cost is the sum of tokens times rate, computed in integers (nano-USD) and truncated; reports show 6 decimals.

## Footprint estimates

Energy and cooling water are **estimates**, not measurements. Every report labels them as such (`"estimate": true` in the admin API, a footer line in `qwea usage`).

Source: Google's 2025 methodology paper ([arXiv 2508.15734](https://arxiv.org/abs/2508.15734)) reports a median Gemini text prompt at 0.24 Wh of energy and 0.26 mL of on-site cooling water. That gives 1.08 mL of water per Wh (`0.26 / 0.24`). The rest are our assumptions, not Anthropic data:

```toml
ml_per_wh = 1.08            # from the Google figures above

[wh_per_mtok]
input = 80.0                # = 80 uWh per input token
output = 400.0
cache_read_factor = 0.1     # cache reads cost this fraction of an input token

[family_multiplier]         # first key, in alphabetical order, contained in the model id wins
haiku = 0.3
sonnet = 1.0
opus = 2.0
fable = 3.0
mythos = 3.0
default = 1.0
```

Calculation: energy (uWh) = (input + cache writes) x `input` + cache reads x `input` x `cache_read_factor` + output x `output`, times the family multiplier. Water (uL) = energy in uWh x `ml_per_wh` / 1000. Sanity check: 1000 input and 400 output tokens on a Sonnet model is 240000 uWh = 0.24 Wh and 259 uL = 0.259 mL, close to Google's median prompt.

Override: put a `footprint.toml` next to `router.toml`. Each top-level key it defines (`ml_per_wh`, `[wh_per_mtok]`, `[family_multiplier]`) replaces the embedded one as a whole, so a replaced table must be complete. Coefficients must be non-negative numbers. Read at start.

## Admin API

Both endpoints need a client key with `admin = true` (`401` for a bad key, `403` `permission_error` for a non-admin key). Send it as `x-api-key` or `Authorization: Bearer`.

`GET /admin/status`

```json
{"accounts": [{
  "label": "work-1",
  "provider": "anthropic",     // "anthropic" | "openai"
  "health": "active",          // "active" | "spend_capped" | "invalid"
  "retry_in_secs": null,       // seconds until a spend-capped account is probed again
  "inflight": 0,
  "fault_cooldown_secs": null, // set while out after repeated server faults
  "models": [{"model": "claude-sonnet-4-5", "headroom": 0.97, "cooldown_secs": null}]
}]}
```

`GET /admin/usage?since=24h&group_by=model`

- `since`: `<n>h` or `<n>d` with `n >= 1`; anything else is `400`. Default `24h`.
- `group_by`: `model` (default), `account`, `client`, `day` or `backend`.

```json
{"estimate": true, "since": "24h", "group_by": "model", "rows": [{
  "key": "claude-sonnet-4-5",
  "requests": 12, "errors": 1,
  "input_tokens": 0, "cache_write_5m": 0, "cache_write_1h": 0, "cache_read": 0, "output_tokens": 0,
  "cost_usd": "0.000000",      // string, 6 decimals; api rows only
  "value_usd": "0.000000",     // string, 6 decimals; claude-cli rows at list price, not spend
  "unpriced_requests": 0,
  "energy_wh": 0.0,            // number, estimate
  "water_ml": 0.0              // number, estimate
}]}
```

## Security notes

- **Config file mode.** `router.toml` holds account API keys. It is written atomically: a per-process temp file `<path>.tmp.<pid>` created with mode `0600` (`create_new`), fsynced, renamed over the target, then the directory is fsynced, so no world-readable window exists. The temp file is removed on any failure.
- **Client keys are hashed.** Keys are `qwea-sk-` plus 64 hex characters of 32 random bytes. Only the SHA-256 is stored. Requests are authenticated by hashing the presented value and comparing hashes across all keys.
- **Account keys** are held as secrets and never printed by `Debug`. Stored OAuth credentials live in `ledger.db` and are refreshed under a per-account lock. Logs never contain bodies or keys.
- **Listen address.** The default is loopback. The router speaks plain HTTP; binding a non-loopback address logs a warning. Put a TLS terminator or tunnel in front.
- **No inbound credential is forwarded.** API-key requests copy only `anthropic-version` (default `2023-06-01`), `anthropic-beta`, `content-type` and `accept`, plus the account's `x-api-key`. OAuth requests use the Claude Code header set and the account's `Authorization: Bearer` token. Client auth, cookies, host and forwarded-for headers are dropped.
- **Responses.** Only `content-type`, `request-id`, `x-request-id`, `retry-after` and `cache-control` are returned to the client, plus `x-accel-buffering: no` on streams. `anthropic-ratelimit-*` headers are stripped, since they describe one pooled account and would mislead the client.
- **Limits.** Request bodies over 32 MiB get `413`. Upstream error bodies are read up to 1 MiB. Non-streaming bodies are buffered up to 8 MiB for usage parsing (beyond that the row is recorded with zero tokens and `priced = 0`); the body itself is always relayed unchanged.
