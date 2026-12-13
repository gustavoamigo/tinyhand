# `tinyhand` Technical Specification

This is the reference for what `tinyhand` does now, written from the code.
It replaces the original design brief; where that brief promised something
the code does not do, §17 lists it.

## 1. Overview & Design Principles

`tinyhand` is a minimalist, headless coding agent harness written in Rust.
It follows the Unix philosophy: file-backed state (`context.jsonl`),
blocking I/O, and zero framework bloat.

### Core Tenets

* **Few tools, all on disk:** the model acts through `bash`, `view_image`,
  and — only when an ACP client advertises form elicitation — `ask_user`.
  Their schemas live in `tinyhand/prompts/tools.json`.
* **Zero upfront token tax:** MCP servers and Agent Skills (`SKILL.md`) are
  never pre-loaded into the tool schema. The first message carries the
  mcp-cli line only when mcp-cli would find a config (§6); the model
  discovers and invokes MCP servers and skills on demand via `bash`.
* **Blocking core:** synchronous I/O (`ureq` v3 + `serde_json`) and
  `std::thread` — no `tokio` or async runtime in the core harness.
* **Isolated workspace:** the async companion (`mcp-cli`, via `rmcp` +
  `tokio`) lives in a separate Cargo workspace member, so `tinyhand` stays
  fast to compile and small to distribute.
* **Prompts are files:** every model-visible text lives under
  `tinyhand/prompts/` and is loaded with `include_str!`; nothing the model
  sees is written in the Rust code (§5).
* **Small binary:** the release profile is size-optimized (`opt-level = "z"`,
  fat LTO, `strip`, `panic = "abort"`); ~2.7 MB on x86_64 Linux, and fully
  static with the Alpine container build (§2).

## 2. Repository & Workspace Layout

```
tinyhand/
├── Cargo.toml                  # virtual workspace (resolver = "3")
├── tinyhand/
│   ├── Cargo.toml              # core harness: serde_json, ureq (optional: nono)
│   ├── prompts/                # every model-visible text (§5)
│   │   ├── system.md           # the system prompt
│   │   ├── environment.md      # first-user-message template
│   │   ├── notes.md            # harness notes ([cut_off], [view_image])
│   │   ├── tools.json          # bash, view_image, ask_user schemas
│   │   └── compaction/         # system.md format.md split_format.md
│   │                           # prefix.md suffix.md
│   └── src/
│       ├── main.rs             # CLI/REPL, __exec dispatch, config loading
│       ├── config.rs           # config.json: providers, models, globals
│       ├── agent.rs            # agent loop, wire adapters, compaction,
│       │                       # bash, sessions, session-start script
│       ├── acp.rs              # ACP v1 JSON-RPC 2.0 stdio frontend
│       └── sandbox.rs          # --features sandbox: nono capability setup
└── mcp-cli/
    ├── Cargo.toml              # rmcp (client-only), tokio, serde_json
    └── src/main.rs             # list/info/grep/call + lazy daemon
```

The repo also ships `.tinyhand/config.json` (a local model server used by
the e2e tests) and `.agents/skills/mcp-cli/SKILL.md` (§16).

### Root `Cargo.toml`

```toml
[workspace]
resolver = "3"
members = ["tinyhand", "mcp-cli"]
default-members = ["tinyhand"]

[profile.release]
strip = true
lto = "fat"
codegen-units = 1
opt-level = "z"
panic = "abort"
```

### Builds

```bash
cargo build --release                      # tinyhand only (default member)
cargo build --release --features sandbox   # with the embedded nono sandbox
cargo build --release -p mcp-cli           # the companion MCP CLI
```

Binaries land in `target/release/`. The default gnu build is ~2.7 MB on
x86_64 Linux and dynamically linked. The verified route to a fully static
binary is an Alpine container build (the benchmark rig builds its static
binary this way; `docker` works the same):

```bash
podman run --rm -v "$PWD":/src:Z -v "$HOME/.cargo/registry":/usr/local/cargo/registry:Z -w /src \
  -e CARGO_TARGET_DIR=/src/target/alpine docker.io/library/rust:alpine \
  sh -c "apk add -q musl-dev gcc make cmake perl && cargo build --release"
# -> target/alpine/release/tinyhand, static-pie, about 2.8 MB
```

A host musl build (`rustup target add x86_64-unknown-linux-musl` plus a
musl C compiler for the TLS stack's C code) is an untested alternative;
it failed on this host on glibc's `__isoc23_sscanf`/`__isoc23_strtol`
symbols.

## 3. Command Line & REPL (`main.rs`)

```
tinyhand "<prompt>"                       # single-shot turn
tinyhand -m <model> "<prompt>"            # pick a configured model alias
tinyhand --config <path> "<prompt>"       # use this config file for the run (§4)
tinyhand --session <path> "<prompt>"      # resume or target a context.jsonl
tinyhand                                 # interactive REPL (stdin loop)
tinyhand --acp                            # ACP v1 agent over stdin/stdout
tinyhand --trust [path]                   # trust the folder's project session script (§13)
tinyhand --untrust [path]                 # remove that trust
tinyhand __exec --cwd <dir> -- <cmd>      # internal self-re-exec target (§14)
```

* **Config and model:** the config is loaded (§4); a load error or an
  unresolvable model alias fails the process with `tinyhand: <error>` on
  stderr and exit 1. `-m`/`--model` beats `$TINYHAND_MODEL`, which beats
  `default_model`.
* **Config file (`--config`):** `--config <path>` names the config file for
  this run and beats `$TINYHAND_CONFIG`, `./.tinyhand/config.json` and
  `~/.config/tinyhand/config.json` (§4); tinyhand never falls back to
  another config when it is given. A relative path resolves against the
  directory tinyhand was started in; paths inside the file
  (`system_prompt_file`, `environment_file`, `session_start`) still resolve
  against the config file's own directory. It works with every mode —
  single-shot, REPL, `--acp` and resume (`--session`). A missing or
  unreadable file, or `--config` without a path, fails the process with an
  error naming the option and the path. The file is the user's choice, like
  `$TINYHAND_CONFIG`: `session_start` is allowed in it, and
  `trusted_folders` is still honoured only in
  `~/.config/tinyhand/config.json`; `--trust`/`--untrust` keep writing only
  the user config whatever `--config` says.
* **Session path:** `--session <path>` targets a specific `context.jsonl`;
  otherwise a fresh one is created under `<cwd>/.tinyhand/sessions/` (§11).
  The path is announced on stderr (`tinyhand: session: <path>`) so the
  session can be resumed.
* **Single-shot:** with a prompt argument, one turn runs; a turn error is
  printed to stderr and the process exits 1.
* **REPL:** with no prompt argument, lines are read from stdin; empty lines
  are skipped, `exit`/`quit` end the session, and a turn error is printed
  (`tinyhand: <error>`) without ending the REPL. The same `Agent` (and its
  usage baseline, §10) is reused across turns.
* **Frontend:** the CLI prints assistant text to stdout; tool calls and
  results go to stderr (`[tool] <name> <arguments>` and a 200-character
  `[result]` preview). The cancel flag is reset before every turn.
* **Folder trust:** `--trust [path]` records the folder's project session
  script in the user config's `trusted_folders` (§13) and prints the folder,
  script and hash; `--untrust [path]` removes the entry. Both need no config
  or model and exit after printing. Before a CLI session starts — single-shot
  or REPL — when stdin is a terminal and an untrusted or changed project
  script is found, tinyhand asks once on stderr (`Run this folder's session
  script? [y/N]`); `y`/`yes` saves the trust and runs the script, anything
  else skips it. With no terminal it never asks, and under ACP it never asks.
* **`__exec`:** the internal sandboxed self-re-exec target (§14); it never
  loads a config or runs an agent.

## 4. Configuration (`config.rs`)

`--config <path>` (§3) names the config file for this run and beats every
candidate below; when it is given, tinyhand never falls back to another
config. Otherwise the first existing candidate wins, in precedence order:

1. `$TINYHAND_CONFIG` (when set and non-empty)
2. `./.tinyhand/config.json` (project-local)
3. `~/.config/tinyhand/config.json` (user-global)

A file named by `--config` is the user's choice, like `$TINYHAND_CONFIG`: it
is not a project config, so `session_start` is allowed in it, and
`trusted_folders` is still honoured only in
`~/.config/tinyhand/config.json`. A relative `--config` path resolves
against the directory tinyhand was started in; the paths inside the file
(`system_prompt_file`, `environment_file`, `session_start`) still resolve
against the config file's own directory. A missing or unreadable file, or
`--config` without a path, is an error naming the option and the path. It
works with every mode — single-shot, REPL, `--acp` and resume
(`--session`); `--trust`/`--untrust` keep writing only the user config
whatever `--config` says.

When no candidate exists, loading yields an empty config: the CLI then
fails at model resolution with guidance, and the ACP frontend runs with an
empty config (sessions fail until a model is set). Plain JSON adds no
dependencies (`serde_json` is already required). Providers and models are
separate so several models can share one endpoint, and secrets stay in
environment variables named by `api_key_env`.

```json
{
  "default_model": "sonnet",
  "providers": {
    "anthropic": {
      "wire": "anthropic",
      "url": "https://api.anthropic.com/v1/messages",
      "api_key_env": "ANTHROPIC_API_KEY"
    },
    "local": { "wire": "openai", "url": "http://127.0.0.1:8080/v1/chat/completions", "api_key_env": null }
  },
  "models": {
    "sonnet": { "provider": "anthropic", "id": "claude-sonnet-4-6" },
    "qwen":   { "provider": "local", "id": "qwen-35b",
                "reasoning_effort": "high", "max_output_tokens": 32768,
                "context_window": 262144 }
  }
}
```

### Keys and defaults

| Key | Default | Meaning |
| :-- | :------ | :------ |
| `default_model` | — | Model alias used when neither `-m` nor `$TINYHAND_MODEL` names one |
| `providers.<name>.wire` | — | `"openai"` or `"anthropic"` (required) |
| `providers.<name>.url` | — | Endpoint the wire POSTs to (required) |
| `providers.<name>.api_key_env` | `null` | Env var holding the API key; when named, the var must exist or resolution fails. `null` = no auth header (local servers) |
| `models.<alias>.provider` | — | Provider name (required) |
| `models.<alias>.id` | — | Model id sent on the wire (required) |
| `models.<alias>.reasoning_effort` | — | Sent as `reasoning_effort` on every openai request when set |
| `models.<alias>.max_output_tokens` | — | `max_tokens` on the openai wire; replaces the 16384 default on the anthropic wire; also the compaction summary cap base (§10) |
| `models.<alias>.context_window` | — | The model's window in tokens: the compaction threshold base (§10) and the summary cap |
| `models.<alias>.send_reasoning` | auto | `"true"`/`"on"`/`"false"`/`"off"` override; auto sends earlier `reasoning_content` back for qwen[3-9]/qwq, deepseek-reasoner/v3.2+/flash/r\d+/v4+, kimi-k2+, glm-4.5+/glm-5+, minimax-m2+ (§9) |
| `system_prompt_file` | — | Path (relative to the config file) replacing `prompts/system.md` at run time |
| `environment_file` | — | Path (relative to the config file) replacing the `prompts/environment.md` template (§6) |
| `session_start` | — | User config: path (relative to the config file) naming the user's session-start script (§13). Project config: path naming the **project** session script, which runs only when its folder is trusted (§13) |
| `session_start_timeout_s` | `10` | Seconds before each session-start script's process group is killed (§13) |
| `trusted_folders` | — | User config only: `{"<folder>": "<sha256 of the project script>"}` (§13); in the project config an error naming the key and the file |
| `bash_timeout_s` | `120` | Default seconds before a bash command's process group is killed |
| `request_timeout_s` | `1800` | Global timeout on a whole provider request |
| `compaction.enabled` | `true` | Automatic compaction on/off (§10) |
| `compaction.threshold_tokens` | — | Fixed threshold; default: `context_window - reserve_tokens` |
| `compaction.reserve_tokens` | `16384` | Window head-room kept for the reply |
| `compaction.keep_recent_tokens` | `20000` | Newest tokens kept verbatim through a compaction |
| `compaction.estimate` | `"usage"` | `"usage"` measures with the provider-reported prompt sizes; `"chars"` is the pure character estimate (§10) |
| `compaction.keep_context` | `true` | Keep the first message's leading `<context>` block across a compaction (§10) |

Relative config paths (`system_prompt_file`, `environment_file`,
`session_start`) resolve against the config file's directory; absolute
paths pass through. Every provider's `api_key_env` name is collected for
the sandbox's env stripping (§14).

### Environment overrides

| Variable | Default | Description |
| :------- | :------ | :---------- |
| `TINYHAND_CONFIG` | — | Explicit path to `config.json` |
| `TINYHAND_MODEL` | `default_model` | Model alias override (beaten by `-m`) |
| `TINYHAND_SHELL` | `bash` | Shell binary for `bash` tool calls and `__exec` (`<shell> -c <command>`) |
| `TINYHAND_SANDBOX` | `0` | `1` enforces the embedded `nono` sandbox on bash calls (§14) |
| `TINYHAND_NET` | `1` | `0` blocks network inside the sandbox (§14) |

`MCP_CONFIG_PATH` is not a tinyhand key, but it drives the first message's
mcp-cli line (§6) and mcp-cli's own config search (§15). The
`TINYHAND_CWD`, `TINYHAND_SESSION_DIR`, `TINYHAND_MODE`, `TINYHAND_CLIENT`,
`TINYHAND_MODEL` (script), `TINYHAND_MCP_SERVERS` and `TINYHAND_ENV_FILE`
variables belong to the session-start script only (§13); none of them
reaches the commands the model runs.

## 5. Prompts (`tinyhand/prompts/`)

Every text the model sees lives here and is loaded with `include_str!`;
the Rust code contains no prompt text.

| File | Used for |
| :--- | :------- |
| `system.md` | The system message: the measured Freehand prompt (~130 tokens by the harness's own estimate), byte for byte. It carries only the agent's role, the tools line, and how the task ends. `system_prompt_file` replaces it at run time; under ACP form elicitation the `Tools:` line is extended with `ask_user`, rebuilt from the registered tool schemas. |
| `environment.md` | The first-user-message template (§6); `environment_file` replaces it. |
| `notes.md` | Harness notes in `[key]` sections: `[cut_off]` (the note appended when a reply is cut at the output limit) and `[view_image]` (the note that rides with an image). `{placeholder}` substitutions are applied at use. |
| `tools.json` | The tool schemas: `bash`, `view_image`, `ask_user`. `bash` and `view_image` are sent on every model request except summary requests; `ask_user` only when registered (ACP form elicitation). |
| `compaction/system.md` | The summary request's system prompt (§10). |
| `compaction/format.md` | The summary request's output format (§10). |
| `compaction/split_format.md` | The format for the early part of a split turn (§10). |
| `compaction/prefix.md`, `compaction/suffix.md` | The markers wrapping a stored summary message in the transcript (§10). |

## 6. The First User Message (`environment_block`)

A fresh session's first user message is the environment template with
`{placeholder}` values substituted in a **single pass**: substituted text
(the task, file contents) is never scanned for placeholders again, so an
`AGENTS.md` containing `{task}` stays literal, and a `{...}` that names no
placeholder is kept verbatim. The built-in template (`prompts/environment.md`):

```
<context>
<environment>
cwd: {cwd}
os: {os}
shell: bash (commands run in bash -c)
date: {date}
{git}transcript: {transcript}
skills: .agents/skills/*/SKILL.md and ~/.agents/skills/*/SKILL.md
{mcp}</environment>
{instructions}{session_start}</context>

{task}
```

| Placeholder | Value |
| :---------- | :---- |
| `{cwd}` | The session's working directory, as displayed |
| `{os}` | `Linux <kernel release> (<arch>)`, `macOS (<arch>)`, or `<os> (<arch>)` when the kernel release cannot be read |
| `{date}` | Today's UTC date, `YYYY-MM-DD` |
| `{git}` | `git repository: <root>\n` when a `.git` ancestor exists, else nothing |
| `{transcript}` | The session's `context.jsonl` path, as displayed |
| `{mcp}` | The mcp-cli line — `mcp: run \`mcp-cli\` to list MCP servers and tools; \`mcp-cli info|grep|call\`` — or nothing. The line is only considered when the template contains `{mcp}`, and only when mcp-cli would find a config by its own search order (§15): `$MCP_CONFIG_PATH` set and non-empty (the session's env-file variables count ahead of the process environment, §13), else `mcp_servers.json` in the session's cwd, else `~/.config/mcp/mcp_servers.json` |
| `{instructions}` | The instructions blocks, or nothing. Only considered when the template contains `{instructions}`: first the person's own `~/.config/tinyhand/AGENTS.md` (when `$HOME` is set and non-empty and the file exists), then — in every directory from the git repository root (or the cwd when there is no git repository) down to the cwd, outermost first — the first of `AGENTS.md` or `CLAUDE.md` that exists. Each file becomes a `<user_instructions path="...">` / `<project_instructions path="...">` block: its text trimmed, cut at 40,000 characters on a char boundary with `…[truncated; full file: <path>]` appended when longer; a file that cannot be read is skipped. Blocks sit between `</environment>` and `</context>`, each ending in a newline |
| `{session_start}` | The session-start scripts' output (§13): the user script's text then a trusted project script's text, each cut at 40,000 characters on a char boundary and given a trailing `\n`; nothing when empty or whitespace-only, and nothing when no script ran. Only considered when the template contains `{session_start}` |
| `{task}` | The user's task (the CLI prompt argument or REPL line; the ACP prompt's text blocks joined with `\n`) |

`environment_file` replaces the whole template; the same placeholders are
substituted, so a template without other placeholders gives its text
verbatim with the task in place of `{task}`.

The system prompt carries nothing else: no cwd, no transcript path, no
skills or mcp-cli facts — those live here, in the first user message.

## 7. The Agent Loop (`agent.rs`)

`Agent::run(prompt, frontend)` runs one turn and returns whether it
completed (or was cancelled mid-way).

**Session start.** The context is loaded from the session's
`context.jsonl`. When it is empty, the session starts: the session-start
scripts run (§13 — the CLI runs them here; the ACP frontend ran them at
`session/new` and hands their stdout in), the session's env file is read
(§13), the system message is appended, and the first user message (§6) is
appended. When the context is not empty (a resume), no script runs, but
the session's env file is read again, and the prompt is appended as a user
message.

**The loop**, until the model stops emitting tool calls:

1. Cancellation is checked (the frontend's flag and the agent's own, shared
   with ACP `session/cancel` and the bash child).
2. Automatic compaction runs before every model call (§10); when it
   replaces the context, the usage baseline is dropped until the next
   response.
3. The request goes out (§9). A context overflow is recovered from by
   compacting and retrying once (§10). The prompt size the provider
   reported becomes the baseline for the next estimate (§10).
4. An empty reply (no text, no tool calls) is retried after 0.2 s; three
   consecutive empty replies fail the turn with
   `the model returned no assistant text or tool calls in 3 consecutive responses; no final answer was received`.
5. A reply cut off at the output limit (`finish_reason: "length"` /
   `stop_reason: "max_tokens"`) keeps only its tool calls whose arguments
   parse and validate; after the turn's tool results, the cut-off note
   (`[harness] the model response was cut off: {"reason": "length"}`) is
   appended as a user message and the loop continues. A cut-off reply with
   no calls left is only the note, and the loop continues.
6. The assistant message (text, tool calls, `reasoning_content`) is
   appended to the transcript and the context.
7. With no tool calls, the turn ends (`end_turn`).
8. Every tool call is executed (§8) and its result appended — even when
   the turn is cancelled mid-way, the remaining calls get a `[cancelled]`
   result, because the APIs reject assistant messages whose tool calls lack
   results. Images asked for with `view_image` ride in a user message right
   after the tool results: the `[harness] view_image: <path>` note plus the
   image part (§8).

Every appended message goes to `context.jsonl` as it is made (§11).

## 8. Tools

The registered tools are `bash` and `view_image`, plus `ask_user` only when
the ACP client advertises `elicitation.form` (the CLI never registers it).
Argument validation uses Freehand's texts: arguments must be a JSON object;
missing or empty required arguments (`command` for `bash`, `path` for
`view_image`) fail with
`<tool>: missing or invalid argument(s) <names>; nothing was run. Received: <first 500 chars>`.
An unknown tool name returns `unknown tool <name>`.

### `bash`

* Run as `<TINYHAND_SHELL|bash> -c <command>` in the session's cwd, stdin
  from `/dev/null`, in its own process group.
* Combined stdout+stderr are written to `<session dir>/out/<n>.txt` (the
  command is echoed into the file as `$ <command>` and stripped from the
  result); a file, never a pipe, so a background process the command leaves
  behind cannot block the read.
* The process group is killed (`kill -9`) after `timeout_s` — the call's
  `timeout_s` argument (a number or numeric string, 1..=86400; invalid or
  out-of-range values fail the call with Freehand's texts and run nothing)
  or the `bash_timeout_s` default (120). A killed command's result is
  `[killed after <N>s timeout]`.
* The result is the output cut in the middle at 40,000 characters
  (`…[<n> chars truncated; full output: <path>]…`) followed by
  `[exit <rc>, <secs>s]`; empty output leaves just the tail. Outputs over
  4 MB are already cut by the reader: first 4 MB, a
  `…[<n> bytes omitted here; full output: <path>]…` note, and the last 2 MB.
* With `TINYHAND_SANDBOX=1` the command self-re-execs through
  `tinyhand __exec` (§14); every provider API-key env var is stripped and
  the session's env-file variables (§13) are added to the child. Without
  the `sandbox` feature, `TINYHAND_SANDBOX=1` is refused with a result
  naming the feature, and nothing runs.

### `view_image`

Reads an image file (`~` and cwd-relative paths resolve; absolute pass
through) and returns `Attached: <path> (<w>x<h>). The image follows.` —
dimensions when the header gives them (PNG, GIF, JPEG) — plus the image
part that rides in the follow-up user message (§7). The MIME is sniffed
from the leading bytes (PNG, JPEG, GIF, WebP; the extension is not
evidence); files over 4,000,000 bytes and non-images fail with Freehand's
texts and show nothing. On the openai wire the part becomes an `image_url`
data URL; on the anthropic wire an `image` block with a base64 source.

### `ask_user`

Forwards the question to the frontend. Under ACP with form elicitation
this is an `elicitation/create` request (§12); without it the result is
`[user did not respond; ask_user is unavailable]`.

## 9. Provider Requests

Requests are non-streamed POSTs with a global timeout
(`request_timeout_s`, default 1800). Auth: openai sends
`authorization: Bearer <key>`, anthropic `x-api-key` plus
`anthropic-version: 2023-06-01`; only when the provider names an
`api_key_env` and it resolves.

### Openai wire (`/v1/chat/completions` shape)

Body: `model`, `messages`, `stream: false`, plus `tools` when any are
registered, `reasoning_effort` when configured, `max_tokens` when
configured. Messages map one-to-one: system → `{role, content}`; user →
`{role, content}` (parts become `text` / `image_url` data-URL blocks);
assistant → `{role, content, tool_calls?}` with null content replaced by
`""` and `reasoning_content` sent back when enabled; tool →
`{role, tool_call_id, content}`. Responses are read from
`choices[0].message` (`content`, `reasoning_content`, `tool_calls`);
`finish_reason: "length"` marks a cut-off reply; `usage.prompt_tokens` is
the reported prompt size (§10).

### Anthropic wire (`/v1/messages` shape)

Body: `model`, `max_tokens` (configured, else 16384), `messages`, plus
`system` (all system messages lifted out and joined with `\n`) and `tools`
(rewritten as `{name, description, input_schema}`). Tool results become
`tool_result` blocks, merged into the preceding user message when there is
one; assistant messages become content blocks (`text`, `image`, `tool_use`
with its parsed input). Responses are read from `content` blocks (text
blocks accumulate; `tool_use` becomes a call); `stop_reason: "max_tokens"`
marks a cut-off reply; the reported prompt size is `usage.input_tokens` +
`cache_creation_input_tokens` + `cache_read_input_tokens` (§10).

### `reasoning_content`

Assistant messages keep the model's `reasoning_content` in the transcript.
It is sent back on later requests when `send_reasoning` says so, or
automatically for the model ids listed in §4 (qwen[3-9]/qwq,
deepseek-reasoner/v3.2+/flash/r\d+/v4+, kimi-k2+, glm-4.5+/glm-5+,
minimax-m2+).

### Retries and failures

* Connection errors, HTTP 429 and 5xx are retried up to 4 times
  (`REQUEST_MAX_RETRIES`), waiting the server's `Retry-After` when given,
  else backing off: connection problems from 5 s doubling to a 60 s cap,
  everything else from 0.2 s doubling with a 0.9–1.1 jitter.
* Every other non-2xx status fails immediately with
  `provider returned HTTP <status>: <body>` — including a context overflow
  (HTTP 400 whose error has code `context_length_exceeded`, or whose
  message says the request exceeds the context window or is too long for
  it), which the agent loop recovers from by compacting and retrying once
  (§10).
* A summary request that fails — including one that overflows — is not
  retried; the compaction gives up (§10).

## 10. Compaction

Automatic compaction (Freehand's, ported; texts in `prompts/compaction/`,
attribution in `THIRD_PARTY_NOTICES.md`) runs before every model call when
`compaction.enabled` (default true).

### Measuring the context

The trigger needs the token size of the next request. With the default
`compaction.estimate: "usage"`, the size the provider reports for a request
is kept with the number of context messages it covered (openai:
`usage.prompt_tokens`; anthropic: `usage.input_tokens` +
`cache_creation_input_tokens` + `cache_read_input_tokens`), and the next
request is estimated as that size plus the character estimate of only the
messages added since. The full character estimate decides when no usage is
known: the first request, a provider that reports none, and right after a
compaction, until the next response. `compaction.estimate: "chars"` keeps
Freehand's pure character estimate for the trigger (so a benchmark can
match Freehand exactly); overflow recovery applies with both.

The character estimate is `(chars + 3) / 4` over the request's JSON:
string lengths summed, ids and signatures excluded, images counted as
4800. The full estimate of a request is system prompt + tool schemas +
every message.

### The threshold

The limit is `context_window - reserve_tokens` (default reserve 16384),
capped by `compaction.threshold_tokens` when set; with neither a window nor
a threshold, nothing is ever compacted. Compaction runs when the measured
size passes the limit.

### The compaction

1. A cut point is chosen (Freehand's `prepare`): a leading stored summary
   is skipped (its text becomes the previous summary), the newest
   `keep_recent_tokens` (default 20000) stay verbatim, and the cut lands on
   a user/assistant boundary that never splits a tool call from its result.
   When the cut falls mid-turn, the early part of the turn is summarized
   separately under a `## Current Task (Early Messages)` heading. No valid
   cut point means no compaction.
2. Each summarized part is sent as a request with the compaction system
   prompt, the conversation serialized (reasoning dropped, tool results cut
   to 2,000 characters), the previous summary when there is one, and the
   format prompt — no tools, and an output cap of
   `min(max_output_tokens or 16384, window - used - 1024)`, at least 256;
   with no room at all, no compaction. A failed summary request (including
   an overflow — not retried) means no compaction.
3. The replacement is the system message, the summary wrapped in the
   prefix/suffix markers, and the kept messages. It is used only when it is
   smaller than what it replaces.
4. The original messages are archived to `<session dir>/compaction-NNNN.json`
   and the transcript is rewritten (§11).

**The context block.** The first user message opens with a `<context>` block when there is one: the environment, the instructions, and the session-start text. `compaction.keep_context` (default true) carries that block through a compaction instead of letting the summary absorb it. The block is the message's text from its start through the first `</context>`; it is lifted out before the conversation is serialized, so the summary request never sees it (the task after the block is still summarized), and the replacement's first message is the block, a blank line, and the summary wrapped in the prefix/suffix markers — no other text added. A later compaction finds the block at the start of that message, keeps it the same way, and still recognises the summary after it. A first message that does not open with `<context>` — a benchmark rig's `environment_file`, for instance — has no block and is compacted exactly as before. `compaction.keep_context: false` folds the block into the summary like any other text, the behaviour from before the setting.

### Overflow recovery

A model request that fails with a context overflow (§9) is recovered from:
the harness compacts regardless of the threshold and retries the request
once. If compaction cannot produce a smaller context, or the retry overflows
again, the run fails with the provider's original error. Recovery respects
`compaction.enabled: false` (the error stands, as it always did).

## 11. Session Files & Folders

* **Transcript:** one append-only JSONL file per session. Default path:
  `<cwd>/.tinyhand/sessions/session-<nanos hex>-<rand 8 hex>.jsonl`;
  `--session` (CLI) or `session/new` (ACP) target or create one. Each line
  is a message: `role` (`system`/`user`/`assistant`/`tool`), `content` (a
  string, or a parts array of text and base64 image parts), `tool_calls`
  (`{id, type, function: {name, arguments}}`), `tool_call_id`, and
  `reasoning_content`; absent fields are omitted. Malformed and empty lines
  are skipped on load.
* **Session folder:** `<session stem>/` next to the transcript holds
  `out/<n>.txt` (the full bash outputs, numbered per bash call),
  `compaction-NNNN.json` archives, `session.env` (§13), and copies of the
  session-start scripts that ran (`session-start-user.sh` /
  `session-start-project.sh`, mode 0700, §13).
* **Rewrites:** compaction rewrites the whole transcript in place (§10);
  everything else only appends.
* **Resume:** the CLI resumes with `--session <path>`; ACP with
  `session/list` + `session/load` (§12). A CLI resume re-reads `session.env`
  but does not re-run the scripts; ACP `session/load` re-runs them (§12).

## 12. ACP Frontend (`acp.rs`)

`tinyhand --acp` implements **Agent Client Protocol v1** over
line-delimited JSON-RPC 2.0 on stdin/stdout. The config is loaded with
`unwrap_or_default` (a missing config does not stop the frontend).

**Threading:** the reader thread parses stdin and dispatches; each
`session/prompt` runs the agent loop on its own thread, with a third thread
waiting for its outcome, so the reader keeps routing elicitation responses
and cancels while a prompt runs. stdout is mutex-guarded.

### Methods

| Method | Behavior |
| :----- | :------- |
| `initialize` | Records `clientCapabilities.elicitation.form` (presence enables the `ask_user` tool and `elicitation/create`) and `clientInfo.name`; responds with `protocolVersion: 1`, `agentCapabilities` (`loadSession: true`, `sessionCapabilities.list`, `promptCapabilities: {image: false, audio: false, embeddedContext: true}`) and `agentInfo` (name/title `tinyhand`, the crate version) |
| `session/new` | Canonicalizes `cwd` (default `.`), creates a fresh transcript (§11), runs the session-start scripts (§13 — the user's, then a trusted project script; their failure fails the call with `-32603`), records `mcpServers` verbatim for the scripts and the session, and responds with `sessionId` (the transcript's file stem), `models` (`availableModels` from the configured aliases, `currentModelId` = `default_model`) and the `model` `configOptions` selector. The session's model alias starts at `default_model`; when that is unset the alias is empty and prompts fail with an unknown-alias error until the client selects a model |
| `session/prompt` | Joins the prompt's text blocks with `\n`; rejects a second concurrent prompt on the same session (`-32603`) and an unknown session (`-32602`); resets the cancel flag; runs the agent loop (§7) and responds `stopReason: "end_turn"` or `"cancelled"`, or the error (`-32603`) |
| `session/cancel` | Sets the session's cancel flag, kills the running bash process group, and unblocks any pending elicitation with `action: "cancel"` (the model receives `[elicitation cancelled; no answer provided]`); responds `{}` |
| `session/list` | Enumerates `<cwd>/.tinyhand/sessions/*.jsonl` (the client's `cwd`, else the process cwd) as `{sessionId, cwd, title, updatedAt}` (`updatedAt` = the file's mtime, ISO 8601 UTC), plus in-memory sessions not yet on disk |
| `session/load` | Finds the transcript (in-memory session, else `<cwd>/.tinyhand/sessions/<id>.jsonl`; unknown → `-32602`), re-runs the session-start scripts (§13) with the request's `cwd` and `mcpServers`, rewriting `session.env` from scratch so a reopened session gets fresh MCP settings (their text is discarded — the first message is already in the history; a failure fails the call with `-32603`), registers it so prompts work on it, replays the transcript as `session/update` notifications (user text, assistant text, completed tool calls), and responds with the `configOptions` |
| `session/set_model` | Switches the session's model alias (`{sessionId, modelId}`); unknown session or model → `-32602`; responds `{}` |
| `session/set_config_option` | The ACP v1 option change (`{sessionId, configId, value}`); only `configId: "model"` is known (anything else → `-32602`); shares the model-switch code path and responds with the full `configOptions` list |

Any other method → `-32601` (`method not found`); malformed JSON lines are
skipped; a message without a method but with an id is routed to a pending
agent-initiated request.

### Notifications

* `session/update` with `agent_message_chunk` (assistant text),
  `user_message_chunk` (replay), `tool_call` (`toolCallId`, `kind:
  "execute"`, `title` — the bash `description` argument when present, else
  the tool name — `status: "in_progress"`, `rawInput`), and
  `tool_call_update` (`status: "completed"`, the output as text content).
* `elicitation/create` (agent → client) when the model calls `ask_user`
  and the client advertised `elicitation.form`: `mode: "form"`, the
  question as `message`, a schema requiring an `answer` string. `accept`
  takes `content.answer` (or a top-level `answer`, else `(empty answer)`);
  `decline` becomes `[user declined to answer]`; `cancel` (or a dropped
  response) becomes `[elicitation cancelled; no answer provided]`.

The `model` config option is a `select` over the configured aliases
(`value` = alias, `name` = `alias (id)`), returned by `session/new` and
`session/load` and by `session/set_config_option`.

Verified end-to-end with T3 Code 0.1.13; Zed is untested.

## 13. The Session-Start Script

A session start can run two scripts, in order: the **user's** own script,
then the folder's **project** script when that folder is trusted. They run
when a session starts — a new CLI session, every ACP `session/new`, and every
ACP `session/load` — not on a CLI resume. Without a script, a session start
does exactly what it always did.

**The user's script** is the `session_start` config key (a path relative to
the config file), else `~/.config/tinyhand/session.sh` when it exists as a
file. The project config's `session_start` is not the user's script — it
names the project script below.

**The project script** belongs to the session's **project folder**: the git
root of the cwd, or the cwd itself outside a repository (canonical path). It
is `.tinyhand/session.sh` in that folder, else the file named by
`session_start` in the folder's `.tinyhand/config.json` (resolved against
that config's directory). A repository must never run code by being opened,
so a project script runs **only when its folder is trusted**.

**Folder trust** is stored only in the user config's `trusted_folders`: a map
of the canonical folder path to the SHA-256 (hex) of the project script that
was trusted. The key is honoured nowhere else — in the project config it is
an error naming the key and the file (§4). The project script runs only when
its folder is listed **and** the script's current hash matches; otherwise it
is skipped with one line on stderr naming the script, why (the folder is not
trusted, or the script changed since it was trusted), and how to allow it
(`tinyhand --trust <folder>`), and the session starts normally. A folder is
trusted by `tinyhand --trust [path]` (the cwd's folder when no path), which
writes the entry to the user config — creating the file when missing, keeping
every other key — and prints the folder, script and hash; `tinyhand --untrust
[path]` removes the entry. When stdin is a terminal (single-shot or REPL) and
an untrusted or changed project script is found, tinyhand asks once on stderr
before the session starts — the script path and hash, then `Run this folder's
session script? [y/N]`; `y`/`yes` saves the trust and runs it, anything else
skips it. With no terminal it never asks, and under ACP it never asks.

**How they run:** each script is read once into memory. The project script's
bytes are hashed for the trust check. Both scripts are written as copies into
the session folder (`session-start-user.sh` / `session-start-project.sh`, mode
0700), and it is those copies that run — `bash <copy>` by argv — no value ever
enters a command string — so the bytes that run are exactly the bytes that were
checked, and a later swap of the script file cannot change them. The copies run
in the session's cwd, stdin from `/dev/null`, outside the sandbox, in their own
process group, with the `session_start_timeout_s` timeout (default 10 seconds)
that kills the whole tree. Their stdout and stderr go to files, never pipes.
tinyhand's environment plus:

| Variable | Value |
| :--------------------- | :---------------------------------------------------------------------------------- |
| `TINYHAND_CWD` | the session's cwd |
| `TINYHAND_SESSION_DIR` | the session's own folder, created before the first script runs |
| `TINYHAND_MODE` | `cli` or `acp` |
| `TINYHAND_CLIENT` | the ACP client's `clientInfo.name`, empty in the CLI or when absent |
| `TINYHAND_MODEL` | the model id in use |
| `TINYHAND_MCP_SERVERS` | `session/new`'s (or `session/load`'s) `mcpServers` array, as compact JSON exactly as received (`[]` in the CLI or when absent) |
| `TINYHAND_ENV_FILE` | `<session dir>/session.env`, created empty before the first script runs |

**Two outputs:**

* **Text:** each script's stdout is cut at 40,000 characters (on a char
  boundary) with `\n…[truncated at 40,000 characters]` appended when longer,
  then `\n` is added when it does not end in one; empty or whitespace-only
  output gives nothing. The user script's text followed by the project
  script's text becomes the `{session_start}` text (§6). Each script's
  stderr goes to tinyhand's stderr.
* **Variables:** the project script appends to the same `session.env` the
  user script wrote. After both exit, `<session dir>/session.env` is read:
  each non-empty line must be `NAME=value`, NAME matching
  `[A-Za-z_][A-Za-z0-9_]*`, the value the rest of the line taken literally
  (no quotes, no expansion); any other line fails the session start, naming
  the line number. The variables are added to the environment of every
  command the model runs in that session (bash tool, sandboxed children),
  and the first message's `{mcp}` check sees them — a script that sets
  `MCP_CONFIG_PATH` turns the line on. On a CLI resume the env file is read
  again, so a resumed session keeps them; the scripts are not re-run. ACP
  `session/load` re-runs the scripts — re-reading them, re-checking the trust
  and re-copying them — with the request's `cwd` and `mcpServers`, rewriting
  `session.env` from scratch, and discards their text (the first message is
  already in the history). No names are refused.

A non-zero exit, the timeout, or a script that cannot be started fails the
session start with an error naming the script and including the end (last
2,000 characters) of its stderr; in ACP, `session/new` and `session/load`
return that error.

**Risk:** the scripts run unsandboxed with the user's rights; the project
script is code from the repository, so trusting a folder trusts that script
file — not the other files it reads from the repository. Variables they set
apply to every command the model runs, and some change what runs (`BASH_ENV`,
`LD_PRELOAD`, `PATH` and the like); what they print is read by the model, so
text from the client can carry instructions; `TINYHAND_MCP_SERVERS` may hold
tokens. Run tinyhand privately, in an environment you control.

## 14. Sandbox (`sandbox.rs`, `--features sandbox`)

Built on the `nono` crate (0.83.0): kernel-enforced Landlock LSM on Linux,
Seatbelt on macOS. The parent `tinyhand` process stays unsandboxed (it
needs API credentials and LLM network access).

With `TINYHAND_SANDBOX=1`, a bash call self-re-execs
`current_exe __exec --cwd <dir> -- <command>`, stripping every provider
`api_key_env` name from the child environment and adding the session's
env-file variables after the stripping (no name is refused). `__exec`
builds the capability set — read/write on the session cwd and `/tmp` (when
they exist), read/write on the device files `/dev/null`, `/dev/zero`,
`/dev/full` and `/dev/tty` (each only when it exists; the rest of `/dev`
stays read-only), read/write on the git work-tree root when the cwd is
inside a repository (plus its git directory and common directory when
`.git` there is a file), read-only on the OS runtime paths (`/usr`,
`/bin`, `/sbin`, `/lib`, `/lib64`, `/etc`, `/dev` on Linux; `/usr`,
`/bin`, `/sbin`, `/lib`, `/etc`, `/dev`, `/System`, `/Library` on macOS),
everything else denied (including `$HOME` dotfiles) — blocks network when
`TINYHAND_NET=0`, applies it irreversibly, and replaces itself with
`<TINYHAND_SHELL|bash> -c <command>`. A policy that cannot be built or
applied exits 126; a failed exec exits 127.

The git grant lets git work from a subfolder of the work tree: the whole
work-tree root is read/write, and a linked worktree or submodule (`.git` a
file) additionally gets its git directory and common directory. Because
`~/.gitconfig` is not readable inside the sandbox, a git identity can be
given to sandboxed commands through the session-start script's `session.env`
— `GIT_AUTHOR_NAME`, `GIT_AUTHOR_EMAIL`, `GIT_COMMITTER_NAME`,
`GIT_COMMITTER_EMAIL` — which git reads in place of the config file; the
home folder stays denied, so credentials and keys remain out of reach.

Without the `sandbox` feature, `__exec` just execs the shell, and a bash
call with `TINYHAND_SANDBOX=1` is refused with a result naming the feature
(nothing runs unsandboxed by accident).

## 15. Companion Binary (`mcp-cli`)

A standalone Rust CLI on `rmcp` (pinned 3.12.1, client-only features) and
`tokio`: LLM-ergonomic MCP discovery and invocation, the zero-upfront-token-tax
counterpart to the tool schema.

```
mcp-cli                              # list configured servers and tool names
mcp-cli info <server> <tool>         # tool description + JSON Schema
mcp-cli grep <pattern>               # search tool names/descriptions across servers
mcp-cli call <server> <tool> [json]  # execute tool (JSON from stdin if omitted)
mcp-cli __daemon <server>            # internal: lazy stdio daemon
```

* **Config search:** `$MCP_CONFIG_PATH` (set and non-empty), then
  `./mcp_servers.json`, then `~/.config/mcp/mcp_servers.json` — the same
  search the first message's mcp-cli line follows (§6). The file maps
  server names to definitions (`mcpServers`, aliased `mcp_servers` /
  `servers`): stdio servers with `command`/`args`/`env`, Streamable HTTP
  servers with `url`/`headers`.
* **Targets:** `<server> <tool>` and `<server>/<tool>` both work.
* **`call`** unwraps `content[].text` and prints raw output to stdout for
  clean shell piping; a tool error exits 1, usage errors exit 2.
* **Unknown subcommands self-correct:** `run`/`exec`/`invoke` → `call`,
  `list`/`ls` → no subcommand, `search`/`find` → `grep`.
* **Lazy daemon:** stdio servers (and Streamable HTTP servers) are served
  through a detached per-server background process listening on
  `/tmp/mcp-cli-<hash>.sock` (mode 0600), amortizing server startup across
  chained bash calls. The hash covers the user id, the server name and the
  server's full definition, so same-named servers in different projects —
  or an edited config — get separate daemons. The daemon exits after 60 s
  without requests; startup waits up to 20 s; requests time out after 120 s.

## 16. Agent Skills (`SKILL.md`)

Zero code required in `tinyhand`. Skills follow the standard filesystem
layout shared with Zed and T3 Code:

```
.agents/skills/<skill-name>/
├── SKILL.md          # YAML frontmatter (name, description) + instructions
├── scripts/          # executable helpers
└── references/       # supporting docs
```

The environment block names the two search paths
(`.agents/skills/*/SKILL.md` and `~/.agents/skills/*/SKILL.md`); the model
discovers and reads skills natively via `bash` and executes bundled scripts
directly. The repo ships one skill of its own:
`.agents/skills/mcp-cli/SKILL.md`, documenting the mcp-cli surface.

## 17. Gaps in the Original Specification

The original design brief (the SPEC.md this file replaces) promised
several things the code does not do. The code is described above; each gap:

1. **Single-tool architecture (§1 of the brief).** The brief allowed `bash`
   only, plus `ask_user` under ACP elicitation. The code registers
   `view_image` too, always (the measured Freehand setup had it).
2. **Self-managed compaction (§3.3).** The brief said tinyhand implements
   no automatic summarization and the model manages its own transcript via
   `bash`. The code runs automatic compaction instead (Freehand's, ported),
   on by default (§10).
3. **The transcript path in the system prompt (§3.3).** The brief put the
   active `context.jsonl` path in the system prompt. The code puts it in
   the first user message's environment block (`{transcript}`); the system
   prompt carries no paths.
4. **A `TurnOutput` enum (§3.4).** The brief described normalizing responses
   into `TextChunk`/`ToolCall`/`Done`. No such enum exists; responses parse
   into a `ParsedTurn` struct (text, reasoning, calls, cut-off flag,
   reported prompt size).
5. **Streaming text chunks (§3.4).** The brief streamed text chunks to the
   frontend. Requests are non-streamed; the whole reply arrives at once and
   is emitted as one text event.
6. **The system prompt contract (§3.5).** The brief's prompt (<300 tokens)
   told the model its cwd and transcript path, that `bash` is its sole tool,
   where skills live, and that mcp-cli is available. The code's system
   prompt is the measured Freehand text (~130 tokens): role, tools line
   (`bash`, `view_image`, plus `ask_user` under ACP form elicitation), and
   how the task ends. The cwd/transcript/skills/mcp facts live in the first
   user message (§6).
7. **`initialize` advertising configOptions (§4.2).** The brief had
   `initialize` advertise the model selector. The code returns
   `agentCapabilities`/`agentInfo` from `initialize`; the `model`
   configOption comes back from `session/new` and `session/load`.
8. **`session/new` ignoring `mcpServers` (§4.2).** The code does not
   register them as MCP servers, but passes them verbatim to the
   session-start script as `TINYHAND_MCP_SERVERS` (§13).
9. **A missing method (§4.2).** The brief's table has no
   `session/set_config_option` — the ACP v1 way clients switch models. The
   code implements it (§12).
10. **Two threads (§4.1).** The brief described a reader thread and an
    agent thread. A prompt actually runs on its own thread plus a third
    waiter thread, so the reader keeps routing elicitation responses and
    cancels while a prompt runs (§12).
11. **The read-only path list (§5).** The brief's list omits `/sbin`,
    which the code grants read-only on both platforms (§14).
12. **The daemon is stdio-only (§6.1).** The code serves Streamable HTTP
    servers through the daemon too, and the socket name hashes the user id,
    server name and full server definition (§15). The brief also lists the
    config search in a different order; the code checks `$MCP_CONFIG_PATH`
    first.
13. **A static binary (§2).** The brief called the ~2–3 MB release binary
    static. The default gnu build is ~2.7 MB and dynamically linked; a
    fully static binary is built in an Alpine container (§2).
14. **`TINYHAND_SHELL` as a wrapper command (§3.2).** The brief described
    it as an override for the shell *command* (e.g. an external `nono` or
    `bwrap` wrapper). The code uses it as the shell *binary*:
    `<TINYHAND_SHELL> -c <command>` (§3, §14).
15. **The milestones (§8).** The brief's M1–M5 build plan is history, not
    behavior; it is dropped from this rewrite.
