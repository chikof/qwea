# qwea agent
For direct subscription access, run `qwea account login work --provider chatgpt`, then `qwea agent --account work --model chatgpt/gpt-5`. No router required. Alternatively set `account = "work"` and `model = "chatgpt/gpt-5"` under `[models.work]`. A stored Claude login works with `claude-*`. Account selection ignores `QWEA_KEY` and excludes URL, explicit key and Claude Code overrides. Without an account, `chatgpt/` requires the router. Codex does not enforce the agent's 16384-token budget.

`qwea agent` is a terminal agent that talks to an Anthropic-compatible `/v1/messages` endpoint: the qwea router (default) or the Anthropic API. Three modes: plain chat, a coding agent with file and shell tools, and an orchestrator that delegates to sub-agents. Unix only.

## Quickstart

```sh
qwea key create me                       # prints qwea-sk-...; shown once
export QWEA_KEY=qwea-sk-...
qwea account add a < ~/keys/a            # one Anthropic API key per account
qwea router serve &
qwea agent --mode chat -p "hi"           # one prompt, answer on stdout
qwea agent                               # REPL, code mode
qwea agent --mode orchestrate --yes      # REPL, sub-agents; qwea tools run without asking
```

Router setup, accounts and config: `docs/router.md`. With the default router URL every request the agent makes is a normal router request, so `qwea usage` shows its tokens and cost (`qwea usage` needs an admin key: create one with `qwea key create --admin`, and keep it out of the agent's environment). With `--url` pointing at the Anthropic API there is no router and no ledger.

## Flags

| Flag | Default | Meaning |
| --- | --- | --- |
| `--mode <chat\|code\|orchestrate>` | `code` | What the agent does (table below). |
| `--style <list>` | none (`off`) | Output styles, comma-separated: `terse`, `minimal` (see Styles). |
| `--model <name>` | `claude-sonnet-5-5` | Model for the agent and its native workers: a name from `agent.toml` (see Settings and models), else a model name. |
| `-p`, `--prompt <text>` | none | Run this one prompt, print the answer, exit. A blank prompt is an error (`empty prompt`). Without it, start the REPL. |
| `--tui` | off | Full-screen terminal UI instead of the line REPL (see Full-screen UI). Conflicts with `-p`. |
| `--yes` | off | Run `write`, `edit`, `bash` and `web_fetch` without asking. Conflicts with `--read-only`. |
| `--read-only` | off | Deny `write`, `edit`, `bash` and `web_fetch`. |
| `--max-workers <n>` | `4` (1 to 1024) | Sub-agents that run at once; more wait for a free slot. |
| `--claude <path>` | `claude` | Claude Code binary for `--claude-code` and `claude-code` workers. |
| `--worker-timeout-mins <n>` | `30` (1 to 10080) | Minutes one sub-agent may run. |
| `--resume [<id>]` | none | Continue a recorded session. With `--tui` and no id, begin with the list of sessions. |
| `--profile <path>` | none | Harness profile: prompts, tool descriptions and limits (see Profiles). |
| `--no-instructions` | off | Ignore instruction files and skills (see Instructions and skills). |
| `--allow-write <dir>` | none | Let tools change files in this directory too (see Sandbox). Can be repeated. |
| `--no-sandbox` | off | Let tools change files anywhere. |
| `--image <path>` | none | Send this image with the first prompt (PNG, JPEG, GIF, WebP). Can be repeated. |
| `--claude-code` | off | Get answers from your own Claude Code CLI and its login (see Claude Code as the model). Conflicts with `--url`. |
| `--context <tokens>` | from the server or the model name | Context window of the model. By default a non-Claude model's window is read from the server's `/v1/models` (llama.cpp reports it); otherwise it is 200k (with a warning), or 1M for names with `[1m]` or `-1m`. |
| `--url <url>` | `http://<server.listen from the config>` | Router or API base URL. |
| `--key <key>`, `QWEA_KEY` | none; required for the router | Client key, or an `sk-ant-oat...` token for direct Anthropic API access. Prefer the variable: a key on the command line is visible in `ps` and shell history. Only `--url https://api.anthropic.com` without a key uses `ANTHROPIC_OAUTH_TOKEN`, then `CLAUDE_CODE_OAUTH_TOKEN`, skipping empty values. The router rejects inbound OAuth tokens. |
| `--config <path>`, `QWEA_CONFIG` | `<config dir>/qwea/router.toml` | Only read to find the default `--url`. |

The agent refuses redirects (the key header would follow them) and warns when the key goes over plain `http` to a non-loopback host. It does not use an HTTP proxy for loopback URLs.

## Settings and models

`~/.config/qwea/agent.toml` (next to `router.toml`) holds your defaults. Flags win over it. All of it is optional:

```toml
model = "claude"      # what to begin with: a name below, or a model name
mode = "code"         # as --mode
style = "terse"       # as --style
tui = true            # full-screen UI when there is a terminal and no -p
notify = true         # notifications of the full-screen UI (the default)

[models.claude]
model = "claude-opus-5-6"
claude_code = true    # as --claude-code

[models.qwen]
model = "qwen4"
url = "http://127.0.0.1:11434"
context = 65536       # as --context

[models.work]
model = "claude-sonnet-5-5"
url = "https://api.anthropic.com"
key_file = "~/keys/work"
```

A model with none of `account`, `claude_code` or `url` goes through the router. Without `model`, its name is the model name. A `url` on another machine needs a `key_file`, so that `QWEA_KEY` is not sent to the wrong service. A server on this machine gets `QWEA_KEY` if it is set. For direct Anthropic API access, pass `--url https://api.anthropic.com` with no key: `ANTHROPIC_OAUTH_TOKEN` (else `CLAUDE_CODE_OAUTH_TOKEN`) is used as an Anthropic OAuth token with Claude Code request shaping. A `--key` value or `key_file` starting with `sk-ant-oat` is also treated as an OAuth token. An unknown setting is an error.

`qwea agent --model qwen` begins with that model and `/model qwen` switches to it in the middle of a conversation. `/model <name>` with a name that is not in the file asks for that model where the current one runs. The conversation goes on, but without the reasoning in earlier answers, which only the model that wrote it can read. If the new model holds less, the conversation is compacted before the next answer. The next request misses the prompt cache. Sub-agents started later use the new model. The switch lasts until you leave qwea.

qwea never reads this file from a project, because it says where your conversations are sent.

## Modes

| Mode | Tools | Use |
| --- | --- | --- |
| `chat` | none | One to one conversation. Tool calls from an earlier code session are sent as text, so the model still sees what happened. |
| `code` | `read`, `write`, `edit`, `bash`, `grep`, `glob`, `web_fetch`, `tasks`, `remind` (full-screen UI) | Reads and changes the repository in the working directory, loops until done. |
| `orchestrate` | `read`, `bash`, `grep`, `glob`, `web_fetch`, `tasks`, `spawn_agent`, `remind` (full-screen UI) | Reads the code, splits work and delegates, then runs the tests itself. It has no edit tools and is told not to change files with `bash`. |

Code and orchestrate prompts tell the model the working directory and today's date.

Tools can change files only inside the sandbox (see Sandbox), but read anywhere. Relative paths resolve against the working directory, but absolute paths and `..` are honoured. Approval covers only `write`, `edit`, `bash` and `web_fetch`: `read`, `grep` and `glob` never ask and can read any file your user can (`~/.ssh/*`, `.env`, `/proc/...`), also under `--read-only`. What they read goes to the API (or router) and into the session log. `--read-only` limits changes, not reads.

One turn makes at most 100 model calls; past that it stops with `stopped after 100 model calls`. Each response is capped at 16384 tokens (`response hit max_tokens` is printed as a warning).

## REPL

| Input | Effect |
| --- | --- |
| text not starting with `/` | Send as a turn. Empty lines are ignored. |
| `/mode <chat\|code\|orchestrate>` | Switch mode, history stays. Anything else prints `expected chat, code or orchestrate`. The system prompt and tool list change, so the next request misses the prompt cache and, through the router, gets a new session key (hash of model, tools, system and first message) and may move to another account. |
| `/model [<name>]` | Switch the model, history stays (see Settings and models). `/model` alone lists the named ones. |
| `/compact` | Replace the conversation by a summary now (see Compaction). |
| `/style <list>` | Set the styles (`terse`, `minimal`, `terse,minimal`); `/style off` clears them; `/style` alone prints the current ones. Anything else prints `expected terse, minimal or off`. The system prompt changes, so the next request misses the prompt cache and, through the router, gets a new session key and may move to another account. |
| `/resume [<words>]` | Full-screen UI only: a list of the earlier sessions, to continue one (see Sessions). |
| `/undo` | Put the files back as they were before the last turn that could change some (see Undo). |
| `/approvals` | Full-screen UI only: list, extend or reset what needs no question (see Approvals). |
| `/jobs` | Full-screen UI only: list or stop the commands in the background (see Background commands). |
| `/reminders` | Full-screen UI only: list the notes the model left for itself (see Reminders); `/reminders clear` drops them. |
| `/rewind` | Full-screen UI only: go back to before an earlier message (see Going back). |
| `/feedback <text>` | Note what bothers you about qwea, also while a turn runs in the full-screen UI (see Report). |
| `/usage` | Tokens used since this process started and what they cost (printed to stderr). |
| `/exit`, end of input (Ctrl-D) | Leave. |
| any other line starting with `/` | `unknown command`. A prompt that starts with a path (`/etc/hosts explain`) is not sent; start it with a word. |

The answer streams to stdout; progress goes to stderr: `● <tool> <summary>` per tool call, `✗ <tool>` when it failed, `retrying in <n>s: <reason>`, warnings, and after each turn a usage line:

```
[in 1234 cache-read 5678 cache-write 90 out 321, $0.03]
```

The cost follows from the tokens and the price list of the router (`docs/router.md`, Prices), sub-agents included. For a `claude-code` worker it is what `claude` says at its end. It is an estimate: your provider's bill counts.

- Through Claude Code it says `$0.03 at API prices` (`~$0.03` in the status line). That is what an API would charge; your plan covers it, but it shows how much you use. qwea cannot tell when a router passes calls on to a plan (`docs/router.md`, claude-cli): that shows as `$0.03`.
- A model without a known price, such as a local one, shows no cost. `+` means that calls without a price come on top.
- A turn you stop or that fails shows no usage line. `/usage` and the status line have the cost of the calls that ended, but a call cut off in the middle is missing, although it can cost something. The tokens in `/usage` also lack those of sub-agents you stopped.

stderr also prints `session: <id>` at start (with `--tui`: on exit). A failed turn prints `error: ...` and keeps the prompt.

### Ctrl-C

| Where | Effect |
| --- | --- |
| Turn running in the REPL | Cancels the turn (a running `bash` command loses its whole process group), prints `cancelled`, keeps the prompt and the session. With your next message the model learns that you stopped it. |
| Waiting at `> ` in the REPL | Exit with code 130. |
| Approval question pending | Exit with code 130 (the blocked stdin read cannot be cancelled and would swallow your next line). |
| `-p` one-shot | Exit with code 130. SIGTERM exits with 143. |

The log holds the messages already added, written as they are added (see Sessions). Exiting keeps everything except the step in flight: a prompt whose first model call has not finished, and a model message whose tool calls have not all returned, are lost. A `-p` run killed before the first response leaves an empty session file.

### Failed turns

A request the API rejects on the first model call of a turn with an error that would repeat (4xx other than 408 and 429, malformed input) is rolled back: your message is removed from the history, so one bad prompt does not poison the session, and it is not logged. Transient failures (network, 408, 429, 5xx, `overloaded_error` and the like in a stream) keep the history, so you can send the same text again. A failure after the first model call keeps everything: the tools already ran and the model must learn what they did.

Connect errors, 429, 529 and 5xx are retried up to 3 times before any response byte: wait is `retry-after` (capped at 60 s) or 2, 4, 8 s. Connect timeout is 10 s, read timeout 300 s.

## Full-screen UI

`qwea agent --tui` replaces the line REPL with a full-screen terminal UI. It needs stdin and stdout to be terminals (`--tui needs a terminal` otherwise) and conflicts with `-p`. Slash commands (`/mode`, `/model`, `/style`, `/compact`, `/undo`, `/usage`, `/exit`) work as in the REPL; their output goes into the transcript.

- Status line: the last row, on a dark full-width background (Tokyo Night colours). Segments on the left are joined by a dim powerline separator `\u{e0b1}` (a Nerd Font, or any powerline-patched font, is needed to draw it): `qwea` (with a yellow `●` while a turn runs), the model (`Sonnet 5.5`), `[D] <dir>`, `@ <branch> ?N +N` and `⚙ N` while N sub-agents run. `?N` counts untracked and `+N` changed files; the branch is yellow when the tree is dirty, green when clean, and the segment is left out outside a git repository. Git is read at startup and after each turn (2 s limit). The context bar fills the gap between the left segments and the right block, with the percentage centred, green below 50%, yellow below 80%, red above, followed by the context window (see `--context`). The percentage is the last main-agent call's prompt plus output tokens over that window; sub-agent calls do not move it, `/usage` has the session total. The right block is `<MODE>: <title>` with `💬 CHAT`, `✎ CODE` or `🎼 ORCH`, and the title is the first prompt, else `session <id>`. On a narrow terminal the title is cut first, then the branch, directory and model, each down to 6 columns with `…` before any is dropped; the bar keeps 10 columns while the width allows. No title line, rule or key hint line is drawn.
- Transcript: your prompts on a shaded block, then the turn as a trail of steps, then the answer. A step shows what a tool does (`Running cargo test`), then a `✓` or `✗`, its result in a few words and its time without the wait for your answer. An edit shows the changed lines (12 at most, `×40` when it replaced 40 places). A failed command shows the last 3 lines of its output, another failed tool the first 3 of its error. Reasoning is a step without its text. In answers, headings, lists, tables, quotes, links, bold, italics and code are formatted; a link shows where it leads. The view follows the newest line until you scroll with PageUp, PageDown or Home; End or scrolling to the bottom follows again.
- Activity: while a turn runs, a spinner and its time above the input.
- Sub-agents: in orchestrate mode a list above the input has one line per sub-agent: its state, title, what it does and its time. Ctrl-O, `/agents` or a click on a line opens the map in place of the transcript. It shows the main agent, a card for each sub-agent with its model, last step and context use, and the log of the selected one: its task, steps, changed lines and answer. A light runs along the line to each one that works. The arrow keys (while the input is empty), Tab or a click select, the page keys and the wheel scroll the log, Esc or Ctrl-O closes. You can still type and answer questions; while one is open, Left, Right and Tab select and only Ctrl-O closes. Your next message, a command, and a turn that fails or is stopped go back to the transcript. Below 32 columns or 18 rows for the map, it has the list instead of cards. More sub-agents than `--max-workers` wait for a free slot (`queued`). Both clear when the next turn starts.
- Commands: `/` opens a list of commands. The arrow keys choose, Tab fills in, Esc closes it. Enter runs a command that is complete, chosen or the only match, and otherwise fills in the selected one. `/agents`, `/approvals`, `/jobs` and `/reminders` also work while a turn runs.
- Files: `@` and a part of a name lists the files and directories of the project that match, best first, without those `.gitignore` names and hidden ones. The arrow keys choose, Tab or Enter puts the path in your message, Esc closes the list. The model gets the path and opens the file itself when it needs to.
- Notifications: when a question waits, or a turn of 10 seconds or more ends, and you are looking elsewhere, qwea sends a desktop notification (kitty, Ghostty, WezTerm, iTerm2 and others show it) and a bell, with which tmux marks the window. A terminal that reports the focus tells whether you are looking; without that, 10 seconds without a key count as away. tmux reports the focus only with `set -g focus-events on`, and shows a notification only with `allow-passthrough`: `on` for the pane you see, `all` for every one. `notify = false` in `agent.toml` turns them off.
- Mouse: the wheel scrolls the transcript or the log on the map, or a question that does not fit, also in tmux with `mouse on`. Hold Shift to select text.
- Input: a shaded block above the status line that shows up to 6 lines, or one line when the screen has fewer than 16 rows. Enter sends, Ctrl-U clears. A new line: Shift-Enter in terminals with the kitty keyboard protocol (not through tmux), Alt-Enter, Ctrl-J, or `\` and then Enter. The arrow keys move the cursor, with Ctrl or Alt by a word; Home and End, or Ctrl-A and Ctrl-E, go to the ends of the line. Ctrl-W deletes the word before the cursor, Ctrl-K the rest of the line. Up on the first line brings back the messages sent before in this session, Down returns to what you were writing. Pasted text keeps its lines. With an empty input, Home and End scroll the transcript, as Ctrl-Home and Ctrl-End always do. While a turn runs, Enter leaves the message for the model, which reads it with the next tool result (`[1 waiting]` until then); if the turn ends first, it is sent as the next prompt. When the turn is cancelled or fails, it goes back to the input line. Images and other commands than those above wait in the input line.
- Approvals: the question takes the place of the input (`[aN]` for a worker). Questions queue and are answered in order; `y` then Enter allows, `a` then Enter also allows its kind for the session, `p` then Enter for the project, and the page keys scroll what is behind it. Any other key (Esc, or Enter alone) denies. A held `y` approves nothing. Keys typed before the popup is drawn, and for 300 ms after, are ignored. A question too long for the screen is shown a page at a time (PageDown, PageUp and the arrow keys); `y` works once all of it has been on screen at the current width.
- Ctrl-C cancels the running turn like the REPL (`cancelled`, pending questions are denied); when idle it exits. Ctrl-D on an empty input exits. SIGTERM and SIGINT restore the terminal and exit with 143 and 130.

## Approvals

`read`, `grep` and `glob` never ask. `write`, `edit`, `bash` and `web_fetch` do, depending on the flags:

| Flags | Behaviour |
| --- | --- |
| none | Ask on the terminal: `allow write <path>? [y/N]`, `allow edit <path>? [y/N]`, `allow run: <command>? [y/N]` (not for commands that only look, see below), `allow open <address>? [y/N]`. Only `y` or `yes` (any case) allows. Anything else returns `denied by user`. |
| none, stdin is not a terminal | Denied, except for commands that only look: `denied: no terminal; rerun with --yes`. |
| `--yes` | Allowed without asking. |
| `--read-only` | Denied: `denied: read-only mode`. |

The model reads the denial as the tool result and adapts. Control, invisible and text-reordering characters in the question are shown escaped (`\u{200b}`), so tool input cannot rewrite it or hide a part of it. In the full-screen UI, `a` then Enter allows the action and everything of its kind for the rest of the session: `commands` (which includes file changes and web pages), `file changes`, the web pages of one site, or one MCP tool. `p` then Enter does the same for the project, in later sessions too (see Project approvals). `/approvals` lists what is allowed, `/approvals all` allows everything in this session, `/approvals reset` asks again and forgets what was allowed for the project. It changes nothing under `--yes` and `--read-only`, and `claude-code` workers do not follow it. The sandbox, unless you turned it off, still limits file changes, but not reading or the network, and a reminder or a finished background command can start a turn that then runs without a question. Questions are asked one at a time; a worker's question starts with its name: `[a1] allow run: cargo test? [y/N]`.

### Commands that only look

A command that only reads files, such as `git status` or `grep`, runs without a question. qwea does not guess that from its text. It starts every command in a stricter sandbox, where it cannot change files, use the network, talk to services (`docker`, `nix`, a session bus) or send signals to other programs. When the command tries one of these, qwea stops it at once, asks you, and runs it from the start if you allow it.

- This is for commands in the foreground when qwea would ask: not with `--yes` or `--read-only`, and not after you allowed `commands`.
- What it prints goes to the model without a question. It can read the files `read` can, and also what `ps` shows: the command lines of your other programs, with any password in them. Terminals and most other devices are closed.
- Variables that seem to hold a password or key, by their name or form, show `[hidden]`; a command you allow gets the real ones.
- Something still running when the shell has ended counts as trying more.
- Reading that takes long before the first change is done twice, and reading from a named pipe takes what is in it.
- Some answers can be incomplete: it does not see which files other programs have open (`lsof`), and it knows only the users in `/etc/passwd`.
- It needs the sandbox, Linux 6.12 or later with Landlock, and x86-64 or ARM64. Elsewhere, and where another program supervises qwea with seccomp (some containers and agents do), qwea asks for every command.

### Project approvals

What `p` allows is kept in `<data dir>/qwea/approvals` (`~/.local/share/qwea` on Linux), a file per project, never in the repository. It counts for the git repository you are in, or outside of one for the working directory. A repository that is your home directory or `/tmp` itself does not count as one. Another worktree or clone has its own. A session that begins with saved approvals lists them.

- Allowing `commands` lets the model run any command without asking in sessions of this project, also after the repository's contents or instructions changed. The command can do all the sandbox allows, which is more than this project: read everything, use the network, and change caches and `/tmp`.
- `p` needs the sandbox, which keeps the model from changing the file. Saved approvals do not count and `p` is not offered with `--no-sandbox`, without Landlock, or when the sandbox leaves the file open to changes, for example in a session started in your home directory. `/approvals reset` works there too.
- MCP servers and `claude-code` workers run outside the sandbox. A tool of theirs that can write any file could also write this one, so think twice before you allow such a tool with `p`.
- Only the full-screen UI follows them. A session that is already open keeps what it had at its start.

## Instructions and skills

In `code` and `orchestrate` mode the system prompt includes, from general to specific:

- `AGENTS.md` in the config directory (`~/.config/qwea` on Linux)
- `AGENTS.md` in every directory from the top of the git repository down to the working directory. Where there is none, `CLAUDE.md` counts.
- the name, description and path of every skill: `<name>/SKILL.md` in `.agents/skills` and `.claude/skills`, in the home directory and the repository. The model reads the file when a skill fits. A project's skill replaces one of the same name from the home directory.

A file longer than 32 KiB, and everything together over 80 KiB, is cut in the middle. The files are read once at the start, which prints what was found. Outside a repository only the working directory counts. A project's file that is a symlink to something outside the project is ignored. Native sub-agents get the same; `claude-code` workers read their own `CLAUDE.md` and settings, also with `--no-instructions`. They are part of the model's instructions, so look at them before you run the agent in a repository you do not trust, or use `--no-instructions`.

## Undo

Inside a git repository the agent takes a snapshot of the files before the first call of a turn that can change some (`write`, `edit`, `bash`, `spawn_agent`). `/undo` puts back every file that differs from it, byte for byte and with its permissions, prints their names and tells the model with your next prompt. Repeat it to go back further, up to the start of this run.

- It also takes back what you or another program changed in the repository since then.
- It never removes a file that was ignored or in another repository when the snapshot was taken, or something that now stands in the place of a file. Those are listed as `left alone`, and so is a file whose old version git has deleted since (`git gc --prune=now` after the agent changed the staged version).
- It does not cover ignored files, submodules and other repositories inside this one, files outside the repository, commits, changes of permissions alone, or what a command did elsewhere. Your git directory and staging area are not touched.
- Snapshots lie in `undo.git` in the session's directory and hold copies of your uncommitted files. They go when you delete the session.
- With more than 200 MB of files that git neither tracks nor ignores, the turn gets no snapshot, and a warning says so.

### Going back

`/rewind` in the full-screen UI lists your messages. Enter takes the conversation back to just before the chosen one, puts the files back as `/undo` does, and puts your message into the input, to change and send it again.

- The model does not know what is gone. The session log still has it, but `--resume` goes on from where you went back to, and there is no way forward again.
- The list begins after the last compaction. What you said while a turn was running is not in it.
- Snapshots do not outlive the run: of a resumed session only what changed since the resume is taken back. Outside a git repository only the conversation goes back.
- The limits of `/undo` apply: it also takes back what you or other programs changed in the repository since then, and it does not cover commits or what a command did elsewhere. Background commands and reminders go on.
- Images of the message are not kept.

## Sandbox

On Linux 6.2 or later with Landlock, `bash`, `write` and `edit` can change files only in:

- the working directory
- the git repository it is in, with its git directory, unless your home directory lies in that repository
- `/tmp`, `/var/tmp`, `$TMPDIR` and `/dev`
- build caches: `~/.cache`, `~/.npm`, `~/.bun/install/cache`, `~/.yarn/berry/cache`, `~/.local/share/pnpm/store`, `~/go/pkg`, and the registry, git and lock files in `~/.cargo`; also where `XDG_CACHE_HOME`, `npm_config_cache`, `GOPATH`, `GOMODCACHE` and `CARGO_HOME` point
- directories given with `--allow-write <dir>`

The kernel enforces it for the three tools and everything `bash` starts, approved commands included. A refused change fails with `Permission denied`. `--no-sandbox` turns it off. On other systems the agent warns at the start and runs without. Programs qwea starts by itself (`claude`, `tmux`, `wl-paste`, `xclip`) are never taken from these places, and `git status` for the status line cannot change files.

What it does not do:

- It does not limit reading, the network, or what a command can ask a service to do (`docker`, `nix`, `tmux`, a session bus).
- It covers the contents, names and existence of files, not their mode, owner, times or attributes: `chmod` works everywhere.
- What the agent leaves behind can run later outside it: build scripts, `.git/hooks`, `.git/config` and `.claude/settings.json` in the repository, and packages and build results in the caches, which other projects use too.
- On systems with `dev.tty.legacy_tiocsti=1` a command can type into your terminal.

What does not work inside it:

- `sudo` and other set-user-ID programs, and mount namespaces: `unshare`, `bwrap`, rootless containers, NixOS FHS environments.
- Installing toolchains and programs (`rustup`, `cargo install`, `uv python`) and sockets in `$XDG_RUNTIME_DIR`. Use `--allow-write` for the directory, or `--no-sandbox`.

`claude-code` workers follow Claude Code's own permission rules, not this sandbox.

## Sessions

Every session is an append-only JSONL file, one message or event per line, in `<data dir>/qwea/sessions/<id>.jsonl` (`~/.local/share/qwea/sessions` on Linux). The id is 16 lowercase hex digits, printed as `session: <id>` on stderr. The directory is created `0700`, files `0600`: they hold your prompts, file contents and command output (including everything the model read, whatever the path).

```sh
qwea agent --resume 0123456789abcdef
```

- In the full-screen UI, `/resume` lists the sessions that began in this directory, the newest first, by their first message. Type to search, Tab adds those of other directories, Enter continues one. It goes on in the directory it began in, with the sandbox and instructions of that directory and the model, mode, styles and flags of now. What you allowed for the session, background commands, reminders and attached images do not carry over; the list says so when there are any.
- One session can be open in one qwea at a time.
- The mode and the styles are not stored; set `--mode` and `--style` again. `/usage` starts from zero on resume.
- With `--tui`, resuming shows the last 1000 messages of the conversation again: prompts, answers and tool lines.
- With `--tui`, the sub-agents of the last turn that had any are back too, in the list and on the map, each with its log but without the times of its steps. One that was cut off is marked `stopped before it finished`. Your next message clears them. Turns further back than 64 MB in the log are not looked at.
- Long `bash` output is kept whole in `<data dir>/qwea/sessions/<id>/<n>-stdout.txt` and `<n>-stderr.txt` (up to 256 MiB each), and the shortened result ends with that path so the model can read the rest. Output that fits is not saved. Sub-agents save theirs in the parent's directory. Delete a session by deleting both the `.jsonl` file and the directory.
- What is logged when: the user message of a turn after the first model call succeeded; then a model message that asks for tools together with all its tool results, once every call returned; the final model message at the end of the turn. A rejected message and a tool call without its result are never logged, except the title and task of a sub-agent, which `worker_start` holds from the beginning. Exiting (Ctrl-C, SIGTERM, a crash) loses the step in flight.
- A last line cut short by a crash or full disk is dropped with a warning; a malformed line elsewhere is an error (`session: line N: ...`).
- A log write failure prints a warning and stops logging; the reply is not lost.
- Events are lines with an `event` field and `ts` (Unix milliseconds), written as things happen. `--resume` skips them. Only `compact` holds the conversation; the `error` of `turn_end` is the message you saw, and a server can quote your request in it.

| `event` | Fields |
| --- | --- |
| `config` | `version`, `profile`, `model`, `mode`, `styles`, `approval`, `cwd`, `instructions` (a hash of the instruction text and the list of skills, if any). Written before the first turn and again when `profile` changes. `profile` is a hash of the prompt, the tool definitions and the request limits, so it does not depend on the directory or the date. |
| `turn_start`, `turn_end` | `error` when the turn failed. |
| `call` | One answered model call: `ms` (retries included), `stop`, `tokens`. |
| `compact` | `ms`, `before` (tokens in the context, partly estimated), `tokens` the summary cost, `rewound` when it is no summary but the user went back, and `history`, the whole conversation from there on. `--resume` starts at the last one. |
| `tool_start` | `id` of the tool call, `name`. |
| `tool_end` | `id`, `ms` (`ask_ms` included), `ask_ms` (how long the approval question was open), `denied`, `error`, `exit` (of `bash`), `bytes` of the result, `tokens` a sub-agent used, its `session`. |
| `feedback` | A note of the user: `text`. |
| `worker_start` | A sub-agent got its task: `worker` (its number), `title`, `task`, `model`, `window` (context window, if known). |
| `worker_run` | It got a free slot and works: `worker`, `session`. |
| `worker_end` | `worker`, `ms` it worked, `context` (tokens in its context at the end), `usd` (what `claude` says it cost), `error` (first line) when it failed. |

  A start without its end was interrupted (Ctrl-C, a signal, a crash). Cost is not stored; it follows from `model` and `tokens`. A sub-agent has a session file of its own, `<id>/workers/<session>.jsonl`. That of a `claude-code` one holds its task, answers, tool calls and the text of their results, which can be the content of files, but no reasoning and no events.
- `bash` and MCP servers do not inherit `ANTHROPIC_OAUTH_TOKEN` or `CLAUDE_CODE_OAUTH_TOKEN`. This does not protect files readable by your user, including `router.toml` and `ledger.db`. The separate `claude-code` backend retains `CLAUDE_CODE_OAUTH_TOKEN` for the `claude` binary.
- Secrets: `bash` and `claude-code` workers start without `QWEA_KEY` and `QWEA_ADMIN_KEY` in their environment, so `env` does not print them. `read`, `write`, `edit`, `grep` and `glob` refuse process secret files in `/proc` for every process, not only the agent: `environ`, `cmdline`, `mem`, `auxv`, `fd`, `fdinfo`, `map_files`, `maps`, `smaps`, `stack` and `syscall` under `/proc/<pid>` and `/proc/<pid>/task/<tid>`, and everything under `/proc/self` and `/proc/thread-self` (result `refused: agent process files`). The rule is checked on the path as written, normalized and canonical, and again on the opened file, so a symlink does not get round it; a `grep` or `glob` rooted at `/` or `/proc` skips those files. On Linux the agent also marks itself non-dumpable at startup, so `bash` children cannot read `/proc/$PPID/environ` (a warning is printed if that fails). Costs: no core dump of the agent and no same-user debugger attach. Other Unix systems get only the tool refusal. This is not a sandbox: `bash` runs as your user and can read other same-user processes (any process started from a shell where you exported `QWEA_ADMIN_KEY`), and a `--key` value stays in `/proc/<pid>/cmdline`, readable by any process on the host, so set `QWEA_KEY` instead. Do not export `QWEA_ADMIN_KEY` in shells where you run the agent; it needs only `QWEA_KEY`, and a client key without `--admin` cannot call `/admin/*`.
- What this guarantees (Linux): the tools that never ask (`read`, `grep`, `glob`) cannot read the key from any process's `/proc` files, and neither can any tool under `--read-only` or under prompts you answer yourself. It does not stop them reading ordinary files, so a plain-text key file (`~/.config/qwea/key`, `.env`) is readable by `read`; keep the key in a secret store (`pass`, `secret-tool`). `--yes` gives the model a full user shell through `bash`, so there key hiding is best-effort only: a process that was started with the key in its environment (`devenv shell` loading `.env`, `QWEA_KEY=... bash`) shows it in its `/proc/<pid>/environ`, and every child of a shell where you ran `export QWEA_KEY=...` inherits it. Prefer setting the key on the agent's own command line from a secret store, for example `QWEA_KEY=$(pass show qwea/key) qwea agent ...`; the variable then exists only in the agent's environment, which `bash` children cannot read because the agent is non-dumpable.

## Report

```sh
qwea report               # the last 7 days
qwea report --since 24h
```

It reads the session files of all projects on this machine, sends nothing anywhere, and shows:

- How the time divides between the model, tools, and questions that waited for you. Things that ran at the same time count each, so the sum can be more than the clock showed. Time a tool waited for a sub-agent is not in the sum.
- Calls, tokens and cost by model, sub-agents and summaries included. Cost is always at API prices, also for what a Claude plan paid. `-` or `+` means calls without a known price, which includes short names such as `haiku`. `unknown` is a sub-agent without a log of its own.
- Calls, failures and denials by tool, how long it ran and how much text it gave the model.
- Calls that gave the model a result it already had for the same input, by tool, and how many of them came after a summary. Running the same check again after a change counts too when it says the same.
- Your notes from `/feedback <text>`, with the session each is about.

`/feedback` writes the note at the current point of the session file. What the model did in finished steps stands above it; the step that runs while you write comes below, and is missing if you stop it. The model does not see it. A running session counts as `stopped or running`. A `claude-code` sub-agent counts as one model call, and its tool calls are only looked at for repeats, because its log has no more. One you stopped is missing, and one that hit its time limit counts without tokens.

## Compaction

When the conversation fills 75% of the context window, the model writes a summary that replaces it, before the next model call and also in the middle of a turn. `/compact` does it at once. The tool calls in flight and their results stay as they are, and in the middle of a turn your request is repeated word for word (its first and last 4 KiB). The session log keeps the original. A summary that was cut off, or replaced by a tool call twice, does not count. If the summary fails, the conversation stays unchanged and the turn ends with the error; your prompt is kept as after any other failed model call (see Failed turns).

A session resumed with a smaller window than it was recorded with is summarized from the newest messages that fit. Sub-agents with a model of their own are assumed to hold at most 200k tokens.

## Images

The model sees an image when it opens one with `read`, or when you attach one: `--image <path>`, or with `--tui` Ctrl-V (the clipboard, through `wl-paste` or `xclip`) or dropping a file on the terminal. The input line counts attached images; Backspace on an empty line removes the last one, Ctrl-U all.

- Formats: PNG, JPEG, GIF, WebP. Images over 1568 pixels on the longest side are scaled down. A copy is kept in the session's directory; the session file holds only its path.
- A model whose server reports text input only (llama.cpp does) refuses images, and an image already in the session is sent to it as `[image <path>]`.
- `--tui` draws images in the transcript, up to 60 by 20 cells. kitty and Ghostty show them in full resolution, inside tmux only with `allow-passthrough` on. Other terminals get coloured half blocks. `QWEA_IMAGES=kitty` or `blocks` overrides the choice. With `NO_COLOR` set, only the path is shown.
- One request carries the newest images only, up to 24 MB and 100 of them; older ones become `[image <path>]`. When a server refuses a request with images and takes it without, the session goes on without them.
- Pasting nothing but the path of an image attaches the image. To mention a path instead, type a word before you paste.
- qwea goes by the environment, so after attaching a tmux session to another terminal the images can turn into odd characters or stay blank. Start qwea again there, or with `QWEA_IMAGES=blocks`.
- Images that sub-agents open are not drawn. A sub-agent on another non-Claude model gets no images.

## Reminders

In the full-screen UI, code and orchestrate mode have a `remind` tool. The model leaves itself a note for 10 seconds to 24 hours later, instead of blocking the session with `sleep`. The note arrives with the next tool result when a turn runs, and otherwise starts a turn.

- A turn that a reminder starts uses tokens while you may be away. Approvals work as always, so it waits at the first question unless `--yes` is set.
- After 25 such turns in a row, or when you stop a turn with Ctrl-C, reminders wait until your next message. They also wait in chat mode.
- When such a turn fails, for example at a usage limit, the note comes back after a minute.
- At most 20 can wait. `/reminders` lists them, `/reminders clear` drops them.
- They are kept in memory: closing qwea drops them, and `--resume` does not bring them back.
- `-p`, the line REPL and sub-agents do not have the tool, because nothing could wake them.

## Background commands

In the full-screen UI the model can run a `bash` command with `background`: a build, a long test run or a server. The call returns at once, and the end of the command starts a turn with its exit code and output, or joins the running turn.

- The status line shows how many run (`& 2`). `/jobs` lists them, `/jobs stop` ends all of them, `/jobs stop <number>` one.
- They run for an hour unless the model sets another limit, 24 hours at most, and 8 at a time.
- Approvals and the sandbox apply as for other commands.
- Ctrl-C stops the turn, not these commands. Leaving qwea ends them, except for a program that detached itself (`redis-server --daemonize yes`).
- The limits of Reminders also hold here: 25 turns in a row without you, and none after Ctrl-C or in chat mode. The result then comes with your next message. After a failed turn the model is reminded of it a minute later.
- Results that arrive together take at most a quarter of the context window.
- `/undo` also takes back what they changed since the snapshot of that turn, but does not stop them.

## Tool limits

One tool result takes at most a quarter of the context window, and all results of one step together at most half, counted as 3 bytes per token.

Output past a limit is cut in the middle: the first and last half are kept around `… [N bytes omitted] …`.

| Tool | Limit |
| --- | --- |
| `read` | UTF-8 text, lines numbered, or an image (see Images). Default 2000 lines (`offset`, `limit`); files over 32 MiB refused; result cut to 256 KiB. |
| `write`, `edit` | `edit` needs `old_string` to match exactly once unless `replace_all` is set. |
| `bash` | `sh -c` in the working directory, stdin closed, own process group. `AGENT=1` is set, so that programs that know it, such as `bun test`, print less. Timeout 120 s default, 600 s at most (`timeout_secs`); on timeout the group gets SIGTERM, then SIGKILL after 2 s. Each pipe keeps its first 64 KiB and last 2 MiB, the middle is read and dropped so the command never blocks. Before the cut, each pipe's text is compressed without losing a distinct line: ANSI/VT escape sequences are stripped, `\r` moves back to column 0 as in a terminal (`abc\rX` shows `Xbc`; `ESC [K` erases the line; text with no newline is left alone; other cursor movement sequences are not simulated), and 3 or more identical consecutive non-empty lines become one line plus ` [×N]`. The `bytes dropped` note counts raw bytes. The model sees `exit: <code>` (or `signal`/`timed out after Ns`), stdout cut to 16 KiB and stderr to 8 KiB. Background children are killed when the shell exits. |
| `grep` | Rust regex, `path:line:text`. Respects `.gitignore` only inside a git repository; skips hidden files and files over 4 MiB. 200 matches at most, lines cut to 300 characters. |
| `glob` | Respects `.gitignore` only inside a git repository; skips hidden files. 500 paths, then `… N more`. |
| `web_fetch` | See Web pages. 32 KiB of text, 8 MiB of a page, 30 s. |
| `spawn_agent` report | 32 KiB. |

## Task list

For work with several steps the model keeps a list with `tasks`. The full-screen UI shows it above the input: how many are completed, the step in work (`▸`) and what comes next. A finished list goes, and so does one that the model has not touched for two turns.

The list is part of the conversation, so `--resume` has it again, also one that had gone from the screen. When the conversation is compacted, a list with open steps is put next to the summary word for word. Sub-agents can keep one of their own, which shows only as a step in their log.

## Web pages

`web_fetch` opens one `http` or `https` address and gives the model the page as Markdown: its main part when it marks one, without menus and scripts. Plain text and JSON come as they are, images as with `read`. Of a long page the model gets the beginning and the path of a file with all of it, which lies in the session's directory.

- The question shows the address as it is sent. An address can carry data out, so look at long ones. `a` and `p` allow one site, not all of them, and `http://` apart from `https://`.
- A redirect is followed within the site (with or without `www.`, and to `https`). Otherwise the model gets the new address and has to ask again.
- Scripts do not run, so a page that is built by them can be empty. No cookies or logins are sent. Text that is not UTF-8 comes with `�` for some letters.
- What a page says reaches the model and can try to give it orders. It is told to treat pages as information, but that is no guarantee: be careful with `--yes`.
- It can reach servers on your machine and network, like a command. `--read-only` denies it.

## Profiles

A profile is a TOML file that tunes the harness for a model. What it leaves out keeps the built-in value:

```toml
compact_at = 75          # compact when this much of the context window is full, 20 to 90 percent

[prompts]                # replaces the prompt of a mode: chat, code, orchestrate
code = "..."

[tools]                  # replaces the description of a tool
bash = "..."

[bash]                   # bytes of output the model gets; the rest is saved to a file
stdout = 16384
stderr = 8192
failed_stdout = 16384    # when the command failed
failed_stderr = 8192
```

An unknown key is an error, so a profile cannot change approvals, the sandbox or keys. Native sub-agents follow the profile, `claude-code` workers do not. The prompt of a mode and the description of a tool that a run does not use have no effect, but change the hash. The session log records the hash of the profile in use.

`bun evals/run.mjs` compares two profiles on the small coding tasks in `evals/tasks.mjs`; the top of the file shows how. It runs the agent with `--yes`. `bun evals/when-idle.mjs -- bun evals/run.mjs ...` runs it only while nobody uses the computer (15 minutes without input, or `--minutes <n>`): it ends the current run when you are back, drops it, and repeats it the next time.

`bun evals/mine.mjs --out <tasks.json> <repository>...` makes harder tasks from small Rust and Go fixes in your own repositories: the agent gets the code before the fix with the tests that came with it. `run.mjs --tasks <tasks.json>` uses them. Builds are kept in `~/.cache/qwea-evals`, which can grow to many gigabytes.

## MCP servers

In code mode the model, and native sub-agents, also get the tools of the servers in `mcp.json` in the config directory (`~/.config/qwea` on Linux). The format is the usual one:

```json
{
  "mcpServers": {
    "files": { "command": "npx", "args": ["-y", "some-server"], "env": { "TOKEN": "..." } }
  }
}
```

- The start prints each server with the number of its tools, or why it failed. `"enabled": false` leaves one out.
- A tool is called `<server>_<tool>`. Every call needs approval, like a command; `--read-only` denies it. Under `--yes` it runs at once.
- The servers are your own programs and run outside the sandbox until the agent ends. That is why a repository cannot name any. They run in the config directory, because `npx` and others run code they find where they start. `npx` and `uvx` also run what is in their caches, which the agent can change, also before a sub-agent starts one: install a server you rely on instead. A server learns the working directory through the `roots` of the protocol; one that does not ask for them needs the path in its `args`.
- A tool that the API would refuse is left out, with a warning.
- Text over 64 KiB is cut in the middle and saved whole; images reach the model as images. A call may take 10 minutes.
- Only servers with a `command` work, not those with a `url`. `claude-code` sub-agents do not get the tools, and resources and prompts of a server are not used.
- Each native sub-agent has servers of its own, so that two of them do not share the page of a browser, for example. They start with its first call and end with the sub-agent. A server that uses a fixed port, a lock or one profile on disk cannot run twice: give it the option that isolates it, if it has one.
- With the sandbox on, a server is not started for a sub-agent when one of its `args` is a file the agent can change, such as a script in the project. Nothing checks what a server loads by itself, for example the packages of a project it is pointed at: `"enabled": false` keeps such a server away from an agent that works on it. In orchestrate mode the model itself does not get the tools, but it knows which ones its sub-agents have.
- Every tool takes room in the context window, which matters for a small one.

## Styles

Opt-in output styles. Each enabled style appends one fixed block to the system prompt, after the mode prompt and before the working directory and date lines, so the block is part of the cached prefix. Blocks appear in the order `terse`, `minimal` whatever order the list names them.

| Style | Effect |
| --- | --- |
| `terse` | No filler, hedging, pleasantries or recap; answer first; code, commands, paths and error strings verbatim; security warnings stay in full. |
| `minimal` | Smallest complete change: reuse existing code, no unrequested features, abstractions or config, deletion over addition, never drop validation, error handling or security. Code and orchestrate modes only; ignored in chat mode. |

Native workers use the parent's styles. `claude-code` workers do not.

## Workers

In orchestrate mode `spawn_agent` takes a `title` for the user, a self-contained `task`, a `backend` (`native` default, or `claude-code`) and an optional `model`. Sub-agents see nothing of the conversation. When every tool call of one model message is `spawn_agent` they run in parallel, up to `--max-workers` at a time; otherwise calls run one after another. Results come back in call order. Sub-agents cannot spawn sub-agents. A worker that runs past `--worker-timeout-mins` fails with `worker timed out after <n>s`. Worker progress lines start with `[a1]`, `[a2]`, ...; only the full-screen UI shows what a worker writes. The final report (cut at 32 KiB) goes back to the orchestrator.

### native

A qwea coding agent (code mode tools) in the same process, with its own context and a session file of its own (see Sessions), using the same client key, URL, model (unless `model` is given) and approval policy as the parent. With the default router URL its requests go through the router and are recorded in the ledger.

### claude-code

Runs your own Claude Code CLI as `claude --print --output-format stream-json --verbose --no-session-persistence --permission-mode <mode>` in the working directory, task on stdin, in its own process group (killed on timeout). It bills your Claude subscription or whatever login `claude` already has: qwea never gives it an API key and its traffic never touches the router or the ledger.

| Parent approval | `--permission-mode` | Extra |
| --- | --- | --- |
| `--yes` | `acceptEdits` | |
| ask (default) | `dontAsk` | `claude` cannot ask through qwea, so it does not prompt |
| `--read-only` | `dontAsk` | `--tools ""`, no tools at all |

`--yes` does not let these workers run arbitrary commands. `acceptEdits` auto-approves file edits and simple filesystem commands (`mkdir`, `touch`, `rm`, `rmdir`, `mv`, `cp`, `sed`) only; Claude Code denies any other command, such as `cargo test`, in a non-interactive `claude --print` run. Without `--yes`, `dontAsk` denies everything not pre-approved, so by default such a worker can read and not much more (plus whatever allow rules your own Claude Code settings hold). A denied call comes back inside the worker's report. Use `native` workers when a task needs `bash` (see [permission modes](https://code.claude.com/docs/en/permission-modes)).

A `model` input is passed as `--model=<model>`. The child environment drops `QWEA_KEY` and `QWEA_ADMIN_KEY` (this hides them from the child's `env` only, see Sessions) and the variables that would redirect the CLI away from your own login: `ANTHROPIC_*`, `CLAUDE_CODE_API_BASE_URL`, `CLAUDE_CODE_CUSTOM_OAUTH_URL`, `CLAUDE_CODE_GATEWAY_*` and `CLAUDE_CODE_USE_{BEDROCK,VERTEX,FOUNDRY,ANTHROPIC_AWS,ANTHROPIC_GOOGLE_CLOUD,MANTLE,GATEWAY}`. `CLAUDE_CODE_OAUTH_TOKEN`, your own credential, is not removed: if it is set in your environment, `claude` inherits it unchanged.

Worker tokens count in the turn usage line and in `/usage`: native workers, also those that failed or timed out (a request cut off by the timeout is only in the router ledger), `claude-code` workers when the CLI reports usage (cache writes keep the 5-minute or 1-hour split the CLI reports; without a split they count as 5-minute writes). `claude-code` usage is not in the router ledger.

### Terms of service

`qwea agent` does not implement an interactive Claude.ai login. The `claude-code` backend only starts your own, unmodified `claude` binary, which signs in with its own login and whose credential qwea never reads or stores; if `CLAUDE_CODE_OAUTH_TOKEN` is set in your environment it passes through to `claude` untouched. Separately, a direct API URL can authenticate with an Anthropic OAuth token from `ANTHROPIC_OAUTH_TOKEN`, `CLAUDE_CODE_OAUTH_TOKEN`, `--key` or a key file, and the router can store an account's OAuth credential with `qwea account login` (`docs/router.md`).

Anthropic's [legal and compliance](https://code.claude.com/docs/en/legal-and-compliance) page for Claude Code lists the [Consumer Terms of Service](https://www.anthropic.com/legal/consumer-terms) for Free, Pro, Max and Ultra users and the [Commercial Terms of Service](https://www.anthropic.com/legal/commercial-terms) for Team, Enterprise and Claude API users; Claude Code usage is also subject to the [Usage Policy](https://www.anthropic.com/legal/aup). The same page allows an end user to sign in to the unmodified Claude Code binary with their own subscription, forbids third parties from collecting, storing or intermediating Claude.ai credentials, says running Claude Code in your own products or services needs the Commercial Terms, and says plan limits for Pro, Max and Ultra assume ordinary, individual usage. Anthropic may enforce its terms without notice.

The `claude-code` backend is designed to stay within this (unmodified binary, your own login, no credential handling), but that is not legal advice or a guarantee. Up to `--max-workers` parallel headless `claude --print` runs on one login may not count as ordinary, individual usage, and the `--max-workers` default of 4 does not make them so. You are responsible for your use under your own terms and for pooling only accounts and credentials you are entitled to use (`docs/router.md`).

## Claude Code as the model

`qwea agent --claude-code` gets its answers from your own, unmodified `claude` binary (`--claude <path>`) and whatever it is logged in with, a Claude subscription included. It is off by default and needs no router, URL or key. qwea never reads or stores the login.

- `claude` runs with its built-in tools, your settings, hooks, `CLAUDE.md`, memory and slash commands off, and gets qwea's system prompt and tools instead. Settings and hooks an organization manages still apply. Tool calls run in qwea: the same approvals, limits and session log as with the API.
- One `claude` process serves the conversation and takes about 160 MB. Resuming, compaction, a cancelled turn and `/mode` or `/style` start a new one, which gets the conversation replayed.
- Native sub-agents use it too, one process each.
- A failed call shows as `error: claude: <its message>`; your prompt is kept, unless it was too long or rejected as invalid.
- One tool result takes at most 500 KB, also with a larger context window.
- `claude` does its own prompt caching.
- This relies on the protocol of `claude --print --input-format stream-json`, parts of which are not documented. It was tested with version 2.1.355; an update can break it.
- Anthropic's terms prohibit products that route third-party traffic against subscription limits, and a strict reading may cover this. Use it for yourself only, at your own risk; use an API key for anything else, and for bulk runs.

## Prompt caching

Every request to the router or an API marks the system prompt and the last content block of the last message with `cache_control: ephemeral`, so each step of a turn re-reads the whole earlier conversation from Anthropic's prompt cache instead of paying full input price. The usage line shows it as `cache-read` and `cache-write`. Through the router a conversation sticks to one account, because Anthropic caches per organization (`docs/router.md`, "How pooling works"). Switching `--model`, changing `/mode` or `/style`, or starting with a different `--style` (system prompt and tools are part of the cached prefix and of the router's session key, so the router may also move the conversation to another account), or editing earlier history misses the cache.
