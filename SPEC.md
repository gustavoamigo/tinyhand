# `tinyhand` Technical Specification

This is the reference for what `tinyhand` does now, written from the code.

## 1. Overview & Design Principles

`tinyhand` is a minimalist, headless coding agent harness written in Rust.
You hand it a task; it works through tools on disk and reports back. It
follows the Unix philosophy: file-backed state (`context.jsonl`), blocking
I/O, and zero framework bloat.

Six design principles shape the whole tool.

* **Few tools, all on disk.** The model acts through `bash` and `view_image`.
  It also gets `ask_user`, but only when an ACP client advertises form
  elicitation. Their schemas live in `tinyhand/prompts/tools.json`.
* **Zero upfront token tax.** MCP servers and Agent Skills (`SKILL.md`) are
  never pre-loaded into the tool schema. The first message carries the
  mcp-cli line only when mcp-cli would find a config (§6). The model
  discovers and invokes MCP servers and skills on demand via `bash`.
* **Blocking core.** The core harness uses synchronous I/O (`ureq` v3 +
  `serde_json`) and `std::thread`. There is no `tokio` or async runtime in
  the core harness.
* **Isolated workspace.** The async companion (`mcp-cli`, via `rmcp` +
  `tokio`) lives in a separate Cargo workspace member. This keeps `tinyhand`
  fast to compile and small to distribute.
* **Prompts are files.** Every model-visible text lives under
  `tinyhand/prompts/` and is loaded with `include_str!`. Nothing the model
  sees is written in the Rust code (§5).
* **Small binary.** The release profile is size-optimized: `opt-level = "z"`,
  fat LTO, `strip`, `panic = "abort"`. The binary is ~2.9 MB on x86_64
  Linux, and fully static with the Alpine container build (§2).

## 2. Repository & Workspace Layout

The workspace holds two crates: `tinyhand`, the agent, and `mcp-cli`, the
companion. Here is the layout.

```
tinyhand/
├── Cargo.toml                  # virtual workspace (resolver = "3")
├── tinyhand/
│   ├── Cargo.toml              # core harness: serde_json, ureq; nono (sandbox feature)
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
│       └── sandbox.rs          # nono capability setup; built in on Linux and macOS
└── mcp-cli/
    ├── Cargo.toml              # rmcp (client-only), tokio, serde_json
    └── src/main.rs             # list/info/grep/call + lazy daemon
```

The repo also ships `.agents/skills/mcp-cli/SKILL.md`, which documents the
mcp-cli surface (§16). It ships no config: `.tinyhand/config.json` is
ignored, so a local one stays private. The e2e tests write their own.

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
cargo build --release                       # tinyhand only (default member)
cargo build --release --no-default-features # tinyhand without the embedded sandbox
cargo build --release -p mcp-cli            # the companion MCP CLI
```

Binaries land in `target/release/`. The default gnu build is ~2.9 MB on
x86_64 Linux and dynamically linked. The verified route to a fully static
binary is an Alpine container build. The benchmark rig builds its static
binary this way; `docker` works the same.

```bash
podman run --rm -v "$PWD":/src:Z -v "$HOME/.cargo/registry":/usr/local/cargo/registry:Z -w /src \
  -e CARGO_TARGET_DIR=/src/target/alpine docker.io/library/rust:alpine \
  sh -c "apk add -q musl-dev gcc make cmake perl && cargo build --release"
# -> target/alpine/release/tinyhand, static-pie, about 3.0 MB
```

A host musl build is an untested alternative. It needs
`rustup target add x86_64-unknown-linux-musl` plus a musl C compiler for the
TLS stack's C code. It failed on this host on glibc's `__isoc23_sscanf` and
`__isoc23_strtol` symbols.

## 3. Command Line & REPL (`main.rs`)

`tinyhand` runs from the command line. It can run a single turn, read prompts
from a terminal, or serve the ACP protocol. These are the entry points.

```
tinyhand "<prompt>"                       # single-shot turn
tinyhand -m <model> "<prompt>"            # pick a configured model alias
tinyhand --config <path> "<prompt>"       # use this config file for the run (§4)
tinyhand --session <path> "<prompt>"      # resume or target a context.jsonl
tinyhand                                 # interactive REPL (stdin loop)
tinyhand --acp                            # ACP v1 agent over stdin/stdout
tinyhand --trust [path]                   # trust the folder's project session script (§13)
tinyhand --untrust [path]                 # remove that trust
tinyhand -h, --help                       # print the usage and exit
tinyhand -V, --version                    # print the version and exit
tinyhand __exec --cwd <dir> -- <cmd>      # internal self-re-exec target (§14)
```

* **Help and version:** `-h`/`--help` prints a short usage text and exits
  0. `-V`/`--version` prints `tinyhand <version>` and exits 0. Both are
  recognised anywhere in the arguments. They load no config, create no
  session and send no request. The usage text is the `USAGE` constant in
  `main.rs`, kept beside the module doc comment so the two do not drift.
* **Config and model:** tinyhand loads a config (§4). A load error, or a
  model alias it cannot resolve, fails the process. It prints
  `tinyhand: <error>` on stderr and exits 1. `-m`/`--model` beats
  `$TINYHAND_MODEL`. `$TINYHAND_MODEL` beats `default_model`.
* **Config file (`--config`):** `--config <path>` names the config file for
  this run. It beats `$TINYHAND_CONFIG`, `./.tinyhand/config.json` and
  `~/.config/tinyhand/config.json` (§4). When it is given, tinyhand never
  falls back to another config. A relative path resolves against the
  directory tinyhand was started in. Paths inside the file still resolve
  against the config file's own directory: `system_prompt_file`,
  `environment_file` and `session_start`. It works with every mode —
  single-shot, REPL, `--acp` and resume (`--session`). A missing or
  unreadable file is an error, and so is `--config` without a path. The
  error names the option and the path. The file is the user's choice, like
  `$TINYHAND_CONFIG`. `session_start` is allowed in it. `trusted_folders` is
  still honoured only in `~/.config/tinyhand/config.json`. `--trust` and
  `--untrust` keep writing only the user config, whatever `--config` says.
* **Session path:** `--session <path>` targets a specific `context.jsonl`.
  Otherwise a fresh one is created under `<cwd>/.tinyhand/sessions/` (§11).
  The path is announced on stderr (`tinyhand: session: <path>`) so the
  session can be resumed.
* **Single-shot:** with a prompt argument, one turn runs. A turn error is
  printed to stderr and the process exits 1.
* **REPL:** with no prompt argument, lines are read from stdin. Empty lines
  are skipped. `exit`/`quit` end the session. A turn error is printed
  (`tinyhand: <error>`) without ending the REPL. The same `Agent` is reused
  across turns, along with its usage baseline (§10).
* **Session commands:** a line is a command only when its first word is
  exactly one of the known command names; every other line — including one
  that starts with `/` (`/etc/hosts is wrong`) — goes to the model
  unchanged. The REPL and ACP prompts take commands (§12); single-shot mode
  takes none: there every argument is the prompt. A command's line and its
  reply are never added to the transcript and never sent to the model. In
  the REPL the reply is printed. An unknown argument gets a one-line usage
  reply, not an error.

  | Command | What it does |
  | :-- | :-- |
  | `/model` | Replies with the session's model and effort and the configured aliases |
  | `/model <alias>` | Switches the model; the effort resets to the new model's configured value |
  | `/model <alias> <effort>` | Switches the model and sets the effort |
  | `/model <effort>` | Sets the effort alone, when the value is one the model takes |
  | `/compact` | Compacts the session now, whatever the threshold (§10) |
  | `/compact <text>` | The same, with the summary focused on the text (§10) |
  | `/autocompact` | Replies with the session's automatic-compaction state (§10) |
  | `/autocompact on` / `off` | Turns the session's automatic compaction on or off, in memory (§10) |
  | `/autocompact <n>%` / `<tokens>` | Sets the ratio or threshold_tokens, and turns it on (§10) |
  | `/usage` | Replies with the context now, the session's token and request counts, and the model (§10) |

  The effort setting exists only for a model whose config sets
  `reasoning_effort`. Its values are `low`, `medium`, `high`, plus the
  configured value when it is another one (for example `xhigh`), in that
  order. It starts at the configured value; a change applies to the
  session's later requests as `reasoning_effort`. Switching model resets it
  to the new model's configured value. A model without `reasoning_effort`
  has no effort setting and its requests are unchanged. An unknown alias or
  a value the model does not take is refused with the valid ones.
* **Frontend:** the CLI prints assistant text to stdout. Tool calls and
  results go to stderr: `[tool] <name> <arguments>` and a 200-character
  `[result]` preview. The cancel flag is reset before every turn.
* **Folder trust:** `--trust [path]` records the folder's project session
  script in the user config's `trusted_folders` (§13). It prints the folder,
  script and hash. `--untrust [path]` removes the entry. Both need no config
  or model and exit after printing. Before a CLI session starts — single-shot
  or REPL — tinyhand looks for a project script. If stdin is a terminal and
  the script is untrusted or changed, tinyhand asks once on stderr:
  `Run this folder's session script? [y/N]`. `y`/`yes` saves the trust and
  runs the script. Anything else skips it. With no terminal it never asks.
  Under ACP it never asks.
* **`__exec`:** the internal sandboxed self-re-exec target (§14). It is
  matched before the help and version flags. It never loads a config or runs
  an agent. A `-h` or `--help` after its `--` is an ordinary word of the
  command.

## 4. Configuration (`config.rs`)

tinyhand reads its settings from JSON config files. A file names the model
providers and their endpoints, the default model, and the timeouts. Each run
uses two files: the user config is the base, and a chosen config is layered
on top of it.

### The user config and the chosen config

The user config is `~/.config/tinyhand/config.json`. When it exists it is
always loaded first, as the base. It is the private file: a provider may hold
an `api_key` in it, and it is the only file that may hold `trusted_folders`.

The chosen config is layered on the base. It is, in order:

1. `--config <path>` (§3), when given. A missing or unreadable file is an
   error; tinyhand does not fall back to `$TINYHAND_CONFIG` or the project
   config.
2. `$TINYHAND_CONFIG`, when set, non-empty, and naming an existing file.
3. `./.tinyhand/config.json` (project-local), when it exists.

When the chosen file is the user config itself, it is loaded once. Without a
user config the result is exactly the chosen file alone, as before.

### The merge

The merge works on the JSON. Objects merge key by key and recursively. Every
other value — a string, number, boolean or array — replaces the base's. The
relative keys `system_prompt_file`, `environment_file` and `session_start`
resolve against the folder of the file that set them; they are resolved per
file before the merge, so each keeps the meaning of the file it came from.

### What each file may hold

`trusted_folders` is honoured only in the user config; in the project config
it is an error naming the key and the file. An `api_key` is allowed only in
the user config; in any other config it is an error naming the file. A
provider sets `api_key` or `api_key_env`, never both. The user config must
not be readable by group or others while it holds an `api_key`; tinyhand
refuses it and says to `chmod 600` the file. A key from the file reaches only
the provider request — never output, logs, the transcript, or a command's
environment.

The user's session-start script comes from the user's files: the user config,
or a `--config` / `$TINYHAND_CONFIG` layered on it (the chosen one wins). It
is tracked while the files load. A project config's `session_start` names only
the project script and never becomes the user's script (§13).

A file named by `--config` is the user's choice, like `$TINYHAND_CONFIG`. It
is not a project config, so `session_start` is allowed in it. A relative
`--config` path resolves against the directory tinyhand was started in. A
missing or unreadable file is an error, and so is `--config` without a path.
The error names the option and the path. It works with every mode —
single-shot, REPL, `--acp` and resume (`--session`). `--trust` and `--untrust`
keep writing only the user config, whatever `--config` says.

When neither file exists, loading yields an empty config. The CLI then fails
at model resolution with guidance. The ACP frontend runs with an empty
config; its sessions fail until a model is set. Plain JSON adds no
dependencies (`serde_json` is already required). Providers and models are
separate, so several models can share one endpoint. Secrets stay in
environment variables named by `api_key_env`, or in the user config as
`api_key`.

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
| `providers.<name>.api_key` | — | The API key itself; only in the user config, which must not be group- or other-readable. A provider sets this or `api_key_env`, not both |
| `models.<alias>.provider` | — | Provider name (required) |
| `models.<alias>.id` | — | Model id sent on the wire (required) |
| `models.<alias>.reasoning_effort` | — | Sent as `reasoning_effort` on every openai request when set; the session's effort setting (§3, §12) starts at it and can change it |
| `models.<alias>.max_output_tokens` | — | `max_tokens` on the openai wire; replaces the 16384 default on the anthropic wire; also the compaction summary cap base (§10) |
| `models.<alias>.context_window` | — | The model's window in tokens: the compaction threshold base (§10) and the summary cap |
| `models.<alias>.send_reasoning` | auto | `"true"`/`"on"`/`"false"`/`"off"` override; auto sends earlier `reasoning_content` back for qwen[3-9]/qwq, deepseek-reasoner/v3.2+/flash/r\d+/v4+, kimi-k2+, glm-4.5+/glm-5+, minimax-m2+ (§9) |
| `system_prompt_file` | — | Path (relative to the config file) replacing `prompts/system.md` at run time |
| `environment_file` | — | Path (relative to the config file) replacing the `prompts/environment.md` template (§6) |
| `session_start` | — | User config or `--config` / `$TINYHAND_CONFIG` (the chosen one wins): path (relative to the config file) naming the user's session-start script (§13). Project config: path naming the **project** session script, which runs only when its folder is trusted and never becomes the user's script (§13) |
| `session_start_timeout_s` | `10` | Seconds before each session-start script's process group is killed (§13) |
| `trusted_folders` | — | User config only: `{"<folder>": "<sha256 of the project script>"}` (§13); in the project config an error naming the key and the file |
| `bash_timeout_s` | `120` | Default seconds before a bash command's process group is killed |
| `request_timeout_s` | `1800` | Global timeout on a whole provider request |
| `compaction.enabled` | `true` | Automatic compaction on/off (§10) |
| `compaction.threshold_ratio` | `0.85` | The share of the context window the limit may reach; greater than 0, at most 1 (§10) |
| `compaction.threshold_tokens` | — | A cap on the limit (§10) |
| `compaction.reserve_tokens` | `16384` | Window head-room kept for the reply |
| `compaction.keep_recent_tokens` | `20000` | Newest tokens kept verbatim through a compaction |
| `compaction.estimate` | `"usage"` | `"usage"` measures with the provider-reported prompt sizes; `"chars"` is the pure character estimate (§10) |
| `compaction.keep_context` | `true` | Keep the first message's leading `<context>` block across a compaction (§10) |

Relative config paths resolve against the folder of the file that set them;
absolute paths pass through. The relative keys are `system_prompt_file`,
`environment_file` and `session_start`. They are resolved per file before the
merge. Every provider's `api_key_env` name is collected for the sandbox's env
stripping (§14); an `api_key` from the file is not an environment variable and
is never stripped, because it never enters one.

### Environment overrides

| Variable | Default | Description |
| :------- | :------ | :---------- |
| `TINYHAND_CONFIG` | — | Explicit path to `config.json` |
| `TINYHAND_MODEL` | `default_model` | Model alias override (beaten by `-m`) |
| `TINYHAND_SHELL` | `bash` | Shell binary for `bash` tool calls and `__exec` (bash runs with `--noprofile --norc -c`; other shells with `-c`) |
| `TINYHAND_SANDBOX` | `0` | `1` enforces the embedded `nono` sandbox on bash calls (§14) |
| `TINYHAND_NET` | `1` | `0` blocks network inside the sandbox (§14) |

`MCP_CONFIG_PATH` is not a tinyhand key. It drives the first message's
mcp-cli line (§6) and mcp-cli's own config search (§15). These variables
belong to the session-start script only (§13): `TINYHAND_CWD`,
`TINYHAND_SESSION_DIR`, `TINYHAND_MODE`, `TINYHAND_CLIENT`, `TINYHAND_MODEL`
(script), `TINYHAND_MCP_SERVERS` and `TINYHAND_ENV_FILE`. None of them
reaches the commands the model runs.

## 5. Prompts (`tinyhand/prompts/`)

Every text the model sees lives in this folder. Each file is loaded with
`include_str!`. The Rust code contains no prompt text.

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
`{placeholder}` values substituted in. The substitution is a **single pass**.
Substituted text — the task, file contents — is never scanned for
placeholders again. So an `AGENTS.md` containing `{task}` stays literal, and
a `{...}` that names no placeholder is kept verbatim. The built-in template
is `prompts/environment.md`:

```
<context>
<environment>
cwd: {cwd}
os: {os}
shell: bash (commands run in bash --noprofile --norc -c)
date: {date}
{git}transcript: {transcript}
skills: .agents/skills/*/SKILL.md and ~/.agents/skills/*/SKILL.md
{mcp}</environment>
{instructions}{session_start}</context>

{task}
```

Each placeholder resolves as follows.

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

`environment_file` replaces the whole template. The same placeholders are
substituted. So a template without other placeholders gives its text verbatim
with the task in place of `{task}`.

The system prompt carries nothing else. It has no cwd and no transcript path,
and no skills or mcp-cli facts. Those live here, in the first user message.

## 7. The Agent Loop (`agent.rs`)

`Agent::run(prompt, frontend)` runs one turn. It returns whether the turn
completed, or was cancelled mid-way.

**Session start.** The context is loaded from the session's `context.jsonl`.
When it is empty, the session starts. The session-start scripts run (§13).
The CLI runs them here. The ACP frontend ran them at `session/new` and hands
their stdout in. The session's env file is read (§13). The system message is
appended. The first user message (§6) is appended. When the context is not
empty, this is a resume. No script runs. The session's env file is read
again. The prompt is appended as a user message.

**The loop** runs until the model stops emitting tool calls.

1. Cancellation is checked. This is the frontend's flag and the agent's own,
   shared with ACP `session/cancel` and the bash child.
2. Automatic compaction runs before every model call (§10). When it replaces
   the context, the usage baseline is dropped until the next response.
3. The request goes out (§9). A context overflow is recovered from by
   compacting and retrying once (§10). The prompt size the provider reported
   becomes the baseline for the next estimate (§10).
4. An empty reply — no text, no tool calls — is retried after 0.2 s. The
   request is the same one. Nothing goes into the context. Each retried reply
   prints one line on stderr: `tinyhand: empty reply <n> of 3: <reason>`.
   The reason says what the reply carried:

   | The reply | Reason |
   | --- | --- |
   | Cut at the output limit | `cut off at the output limit (<max> tokens) after <c> characters of reasoning` |
   | Reasoning, no answer, no cut | `<c> characters of reasoning and no answer` |
   | Neither | `nothing returned` |

   `<max>` is the cap the request carries (§9): `max_output_tokens`, or 16384
   on the anthropic wire. `<c>` counts the characters of `reasoning_content`.
   The openai wire sends no cap until `max_output_tokens` is set, and the
   reason then leaves `<max>` out.
5. Three empty replies in a row fail the turn. The error names the reason of
   each of the three, grouped by reason:
   `the model returned no assistant text or tool calls in 3 consecutive responses (3 cut off at the output limit of 32768 tokens while reasoning); no final answer was received`.
   A reply that is not empty resets the count. Under ACP the error reaches the
   client as any other turn error; the client is sent nothing new.
6. A reply cut off at the output limit keeps only its tool calls whose
   arguments parse and validate. The cut is marked `finish_reason: "length"`
   or `stop_reason: "max_tokens"`. After the turn's tool results, the
   cut-off note is appended as a user message and the loop continues:
   `[harness] the model response was cut off: {"reason": "length"}`. A
   cut-off reply with no calls left is only the note, and the loop continues.
7. The assistant message is appended to the transcript and the context. It
   carries text, tool calls and `reasoning_content`.
8. With no tool calls, the turn ends (`end_turn`).
9. Every tool call is executed (§8) and its result appended. This holds even
   when the turn is cancelled mid-way: the remaining calls get a `[cancelled]`
   result, because the APIs reject assistant messages whose tool calls lack
   results. Images asked for with `view_image` ride in a user message right
   after the tool results. The user message carries the `[harness]
   view_image: <path>` note plus the image part (§8).

Every appended message goes to `context.jsonl` as it is made (§11).

## 8. Tools

The model acts through tools. Two are always registered: `bash` and
`view_image`. A third, `ask_user`, is registered only when the ACP client
adverts `elicitation.form`. The CLI never registers it.

Argument validation uses Freehand's texts. Arguments must be a JSON object.
Missing or empty required arguments fail the call. The required arguments
are `command` for `bash` and `path` for `view_image`. The failure is
`<tool>: missing or invalid argument(s) <names>; nothing was run. Received: <first 500 chars>`.
An unknown tool name returns `unknown tool <name>`.

### `bash`

`bash` runs a shell command for the model.

* It runs as `<TINYHAND_SHELL|bash> --noprofile --norc -c <command>` in the session's cwd (other shells: `-c <command>`).
  stdin comes from `/dev/null`. It runs in its own process group.
* Combined stdout+stderr are written to `<session dir>/out/<n>.txt`. The
  command is echoed into the file as `$ <command>` and stripped from the
  result. It is a file, never a pipe, so a background process the command
  leaves behind cannot block the read.
* The process group is killed (`kill -9`) after `timeout_s`. This is the
  call's `timeout_s` argument or the `bash_timeout_s` default (120). The
  argument is a number or numeric string, 1..=86400. Invalid or out-of-range
  values fail the call with Freehand's texts and run nothing. A killed
  command's result is `[killed after <N>s timeout]`.
* The result is the output cut in the middle at 40,000 characters
  (`…[<n> chars truncated; full output: <path>]…`) followed by
  `[exit <rc>, <secs>s]`. Empty output leaves just the tail. Outputs over
  4 MB are already cut by the reader: first 4 MB, a
  `…[<n> bytes omitted here; full output: <path>]…` note, and the last 2 MB.
* With `TINYHAND_SANDBOX=1` the command self-re-execs through
  `tinyhand __exec` (§14). Every provider API-key env var is stripped. The
  session's env-file variables (§13) are added to the child. Without the
  `sandbox` feature, `TINYHAND_SANDBOX=1` is refused with a result naming
  the feature, and nothing runs.

### `view_image`

`view_image` attaches an image to the conversation. It reads an image file
and returns `Attached: <path> (<w>x<h>). The image follows.` — dimensions
when the header gives them (PNG, GIF, JPEG). The image part rides in the
follow-up user message (§7). `~` and cwd-relative paths resolve; absolute
paths pass through. The MIME is sniffed from the leading bytes (PNG, JPEG,
GIF, WebP); the extension is not evidence. Files over 4,000,000 bytes and
non-images fail with Freehand's texts and show nothing. On the openai wire
the part becomes an `image_url` data URL. On the anthropic wire it becomes
an `image` block with a base64 source.

### `ask_user`

`ask_user` forwards a question to the frontend. Under ACP with form
elicitation this is an `elicitation/create` request (§12). Without it the
result is `[user did not respond; ask_user is unavailable]`.

## 9. Provider Requests

tinyhand talks to the model with plain HTTP. Requests are non-streamed
POSTs. A global timeout applies (`request_timeout_s`, default 1800). Auth
depends on the wire. openai sends `authorization: Bearer <key>`. anthropic
sends `x-api-key` plus `anthropic-version: 2023-06-01`. A key is sent only
when the provider names an `api_key_env` and it resolves.

### Openai wire (`/v1/chat/completions` shape)

The body carries `model`, `messages` and `stream: false`. It also carries
`tools` when any are registered, `reasoning_effort` when configured, and
`max_tokens` when configured. Messages map one-to-one:

* system → `{role, content}`
* user → `{role, content}`; parts become `text` / `image_url` data-URL blocks
* assistant → `{role, content, tool_calls?}`; null content is replaced by `""`; `reasoning_content` is sent back when enabled
* tool → `{role, tool_call_id, content}`

Responses are read from `choices[0].message`: `content`, `reasoning_content`
and `tool_calls`. `finish_reason: "length"` marks a cut-off reply.
`usage.prompt_tokens` is the reported prompt size (§10).

### Anthropic wire (`/v1/messages` shape)

The body carries `model`, `max_tokens` and `messages`. `max_tokens` is the
configured value, else 16384. It also carries `system` — all system messages
lifted out and joined with `\n` — and `tools`, rewritten as
`{name, description, input_schema}`. Tool results become `tool_result`
blocks, merged into the preceding user message when there is one. Assistant
messages become content blocks: `text`, `image`, `tool_use` with its parsed
input. Responses are read from `content` blocks; text blocks accumulate and
`tool_use` becomes a call. `stop_reason: "max_tokens"` marks a cut-off
reply. The reported prompt size is `usage.input_tokens` +
`cache_creation_input_tokens` + `cache_read_input_tokens` (§10).

### `reasoning_content`

Assistant messages keep the model's `reasoning_content` in the transcript.
It is sent back on later requests when `send_reasoning` says so. It is also
sent back automatically for the model ids listed in §4: qwen[3-9]/qwq,
deepseek-reasoner/v3.2+/flash/r\d+/v4+, kimi-k2+, glm-4.5+/glm-5+,
minimax-m2+.

### Retries and failures

* Connection errors, HTTP 429 and 5xx are retried up to 4 times
  (`REQUEST_MAX_RETRIES`). tinyhand waits the server's `Retry-After` when it
  is given. Otherwise it backs off. Connection problems start from 5 s and
  double to a 60 s cap. Everything else starts from 0.2 s and doubles with a
  0.9–1.1 jitter.
* Every other non-2xx status fails immediately with
  `provider returned HTTP <status>: <body>`. This includes a context overflow
  (HTTP 400 whose error has code `context_length_exceeded`, or whose message
  says the request exceeds the context window or is too long for it). The
  agent loop recovers from it by compacting and retrying once (§10).
* A summary request that fails — including one that overflows — is not
  retried. The compaction gives up (§10).

## 10. Compaction

Context windows fill up. Compaction keeps a conversation running by
replacing older messages with a summary. It is Freehand's, ported; its texts
live in `prompts/compaction/`, and attribution is in
`THIRD_PARTY_NOTICES.md`. It runs before every model call when
`compaction.enabled` (default true).

### Measuring the context

The trigger needs the token size of the next request. With the default
`compaction.estimate: "usage"`, the size the provider reports for a request
is kept with the number of context messages it covered. For openai that is
`usage.prompt_tokens`. For anthropic it is `usage.input_tokens` +
`cache_creation_input_tokens` + `cache_read_input_tokens`. The next request
is estimated as that size plus the character estimate of only the messages
added since. The full character estimate decides when no usage is known:
the first request, a provider that reports none, and right after a
compaction, until the next response. `compaction.estimate: "chars"` keeps
Freehand's pure character estimate for the trigger, so a benchmark can match
Freehand exactly. Overflow recovery applies with both.

The character estimate is `(chars + 3) / 4` over the request's JSON. String
lengths are summed. Ids and signatures are excluded. Images are counted as
4800. The full estimate of a request is system prompt + tool schemas + every
message.

Every request is counted in the session's usage totals, compaction summary
requests included. The totals hold the input and output tokens the
providers report — openai `usage.prompt_tokens` and
`usage.completion_tokens`, anthropic the input sum above and
`usage.output_tokens` — the number of requests, and the number of
compactions. A response without usage counts as a request with unknown
tokens. The counts live in memory only: a resumed session starts again from
zero. `/usage` (§3) replies with them and with the context now — the
measured size, the window and the compaction limit — and the model. There
is no cost: tinyhand has no prices.

### The threshold

Compaction runs when the measured size passes the limit. The limit is the
smallest of three values: `context_window - reserve_tokens` (default reserve
16384), `floor(threshold_ratio × context_window)` (default ratio 0.85), and
`compaction.threshold_tokens` when that is set. The ratio keeps a large window
at a sensible share. The reserve keeps room for the reply on a small one.
`threshold_tokens` is a cap, as before. The ratio must be a number greater than
0 and at most 1; any other value is a config error naming the key. With a
262,144-token window the limit is 222,822; with 32,768 it stays 16,384; with
1,000,000 it becomes 850,000. Without a context window, only
`threshold_tokens` applies. With neither a window nor a threshold, nothing is
ever compacted.

### The compaction

1. A cut point is chosen (Freehand's `prepare`). A leading stored summary is
   skipped; its text becomes the previous summary. The newest
   `keep_recent_tokens` (default 20000) stay verbatim. The cut lands on a
   user/assistant boundary that never splits a tool call from its result.
   When the cut falls mid-turn, the early part of the turn is summarized
   separately under a `## Current Task (Early Messages)` heading. No valid
   cut point means no compaction.
2. Each summarized part is sent as a request. It carries the compaction
   system prompt, the conversation serialized (reasoning dropped, tool
   results cut to 2,000 characters), the previous summary when there is one,
   and the format prompt. No tools are sent. The output cap is
   `min(max_output_tokens or 16384, window - used - 1024)`, at least 256.
   With no room at all, no compaction. A failed summary request — including
   an overflow, which is not retried — means no compaction.
3. The replacement is the system message, the summary wrapped in the
   prefix/suffix markers, and the kept messages. It is used only when it is
   smaller than what it replaces.
4. The original messages are archived to `<session dir>/compaction-NNNN.json`
   and the transcript is rewritten (§11).

**The context block.** The first user message opens with a `<context>` block
when there is one. The block holds the environment, the instructions and the
session-start text. `compaction.keep_context` (default true) carries that
block through a compaction instead of letting the summary absorb it. The
block is the message's text from its start through the first `</context>`.
It is lifted out before the conversation is serialized, so the summary
request never sees it; the task after the block is still summarized. The
replacement's first message is the block, a blank line, and the summary
wrapped in the prefix/suffix markers — no other text added. A later
compaction finds the block at the start of that message, keeps it the same
way, and still recognises the summary after it. A first message that does not
open with `<context>` — a benchmark rig's `environment_file`, for instance —
has no block and is compacted exactly as before. `compaction.keep_context:
false` folds the block into the summary like any other text, the behaviour
from before the setting.

### Overflow recovery

A model request can fail with a context overflow (§9). The harness recovers
from it. It compacts regardless of the threshold and retries the request
once. If compaction cannot produce a smaller context, or the retry overflows
again, the run fails with the provider's original error. Recovery respects
`compaction.enabled: false` and the session's `/autocompact` off; the error
stands, as it always did.

### The compaction commands

Two session commands (§3) run this compaction.

**`/compact`** compacts the session now, whatever the threshold. It is the
compaction above: the same cut point, the same kept recent messages, the
same context block handling, the same "used only when smaller" rule. It
works when `compaction.enabled` is false. The reply names the size before
and after, or why nothing changed: no valid cut point, a summary that would
not be smaller, or a failed summary request.

The text after the command is the summary's focus. The file
`prompts/compaction/focus.md` carries it:

```
<focus>
{focus}
</focus>
The user asked for this checkpoint to focus on the above. Keep everything it names in full detail, with exact paths, names and values; summarize the rest more briefly.
```

`{focus}` is replaced by the user's text. The block is appended after the
format text of the main summary request; the split request for an early part
of a turn does not carry it. Without the text, the summary request is byte
for byte what automatic compaction sends.

**`/autocompact`** changes the session's automatic compaction, in memory
only: a resume follows the config again. Its forms:

| Form | What it does |
| :-- | :-- |
| `/autocompact` | Replies with whether automatic compaction is on, the limit, and how it is worked out: window, reserve, ratio, threshold_tokens |
| `/autocompact on` | Turns it on |
| `/autocompact off` | Turns it off |
| `/autocompact <n>%` | Sets the ratio — greater than 0, at most 100 — and turns it on |
| `/autocompact <tokens>` | Sets threshold_tokens and turns it on |

The override sits on top of the config: the ratio and threshold_tokens it
sets replace the config's, and the config's fill the rest. Invalid values
are refused with the valid forms.

## 11. Session Files & Folders

Each session is a transcript file plus a folder of supporting files.

* **Transcript:** one append-only JSONL file per session. Default path:
  `<cwd>/.tinyhand/sessions/session-<nanos hex>-<rand 8 hex>.jsonl`.
  `--session` (CLI) or `session/new` (ACP) target or create one. Each line is
  a message. A message has `role` (`system`/`user`/`assistant`/`tool`),
  `content` (a string, or a parts array of text and base64 image parts),
  `tool_calls` (`{id, type, function: {name, arguments}}`), `tool_call_id`,
  and `reasoning_content`. Absent fields are omitted. Malformed and empty
  lines are skipped on load.
* **Session folder:** `<session stem>/` sits next to the transcript. It holds
  `out/<n>.txt` (the full bash outputs, numbered per bash call),
  `compaction-NNNN.json` archives, `session.env` (§13), the private home
  `home/` (§14), and copies of the session-start scripts that ran
  (`session-start-user.sh` / `session-start-project.sh`, mode 0700, §13).
* **Rewrites:** compaction rewrites the whole transcript in place (§10).
  Everything else only appends.
* **Resume:** the CLI resumes with `--session <path>`. ACP uses
  `session/list` + `session/load` (§12). A CLI resume re-reads `session.env`
  but does not re-run the scripts. ACP `session/load` re-runs them (§12).

## 12. ACP Frontend (`acp.rs`)

`tinyhand --acp` lets an editor or client drive tinyhand over a protocol.
It implements **Agent Client Protocol v1** over line-delimited JSON-RPC 2.0
on stdin/stdout. The config is loaded with `unwrap_or_default`; a missing
config does not stop the frontend.

**Threading:** the reader thread parses stdin and dispatches. Each
`session/prompt` runs the agent loop on its own thread, with a third thread
waiting for its outcome. This lets the reader keep routing elicitation
responses and cancels while a prompt runs. stdout is mutex-guarded.

### Methods

| Method | Behavior |
| :----- | :------- |
| `initialize` | Records `clientCapabilities.elicitation.form` (presence enables the `ask_user` tool and `elicitation/create`) and `clientInfo.name`; responds with `protocolVersion: 1`, `agentCapabilities` (`loadSession: true`, `sessionCapabilities.list`, `promptCapabilities: {image: false, audio: false, embeddedContext: true}`) and `agentInfo` (name/title `tinyhand`, the crate version) |
| `session/new` | Canonicalizes `cwd` (default `.`), creates a fresh transcript (§11), runs the session-start scripts (§13 — the user's, then a trusted project script; their failure fails the call with `-32603`), records `mcpServers` verbatim for the scripts and the session, and responds with `sessionId` (the transcript's file stem), `models` (`availableModels` from the configured aliases, `currentModelId` = `default_model`) and the `configOptions` list (the model selector, plus the effort selector when the model has one). The session's model alias starts at `default_model`; when that is unset the alias is empty and prompts fail with an unknown-alias error until the client selects a model |
| `session/prompt` | Joins the prompt's text blocks with `\n`; a prompt that is a session command (§3) never reaches the model: the command runs, its reply goes out as `agent_message_chunk` text, and the turn ends with `end_turn`; otherwise it rejects a second concurrent prompt on the same session (`-32603`) and an unknown session (`-32602`), resets the cancel flag, runs the agent loop (§7) and responds `stopReason: "end_turn"` or `"cancelled"`, or the error (`-32603`) |
| `session/cancel` | Sets the session's cancel flag, kills the running bash process group, and unblocks any pending elicitation with `action: "cancel"` (the model receives `[elicitation cancelled; no answer provided]`); responds `{}` |
| `session/list` | Enumerates `<cwd>/.tinyhand/sessions/*.jsonl` (the client's `cwd`, else the process cwd) as `{sessionId, cwd, title, updatedAt}` (`updatedAt` = the file's mtime, ISO 8601 UTC), plus in-memory sessions not yet on disk |
| `session/load` | Finds the transcript (in-memory session, else `<cwd>/.tinyhand/sessions/<id>.jsonl`; unknown → `-32602`), re-runs the session-start scripts (§13) with the request's `cwd` and `mcpServers`, rewriting `session.env` from scratch so a reopened session gets fresh MCP settings (their text is discarded — the first message is already in the history; a failure fails the call with `-32603`), registers it so prompts work on it, replays the transcript as `session/update` notifications (user text, assistant text, completed tool calls), and responds with the `configOptions` |
| `session/set_model` | Switches the session's model alias (`{sessionId, modelId}`); unknown session or model → `-32602`; responds `{}` |
| `session/set_config_option` | The ACP v1 option change (`{sessionId, configId, value}`); `configId: "model"` switches the model, `"effort"` sets the session's effort — an error when the model has no effort setting or the value is not one it takes; anything else → `-32602`; responds with the full `configOptions` list |

Any other method → `-32601` (`method not found`). Malformed JSON lines are
skipped. A message without a method but with an id is routed to a pending
agent-initiated request.

### Notifications

* `session/update` with `agent_message_chunk` (assistant text),
  `user_message_chunk` (replay), `tool_call` (`toolCallId`, `kind:
  "execute"`, `title` — the bash `description` argument when present, else
  the tool name — `status: "in_progress"`, `rawInput`), and
  `tool_call_update` (`status: "completed"`, the output as text content).
* `available_commands_update`, after the `session/new` and `session/load`
  responses: the session commands (§3), each with a description and an
  input hint. The name carries no slash — ACP lists the command name, and
  the client adds the `/`.
* `session/update` with `usage_update` — "Session usage updates": `used`,
  the measured context size, and `size`, the model's context window. One
  goes out after every model request that reports usage, with the prompt
  size the provider reported, and after every compaction, with the new
  estimate; a compaction summary request sends none. Only a model with a
  context window gets them, and `cost` is never sent: tinyhand has no
  prices.
* `config_option_update` with the full option list when a `/model` command
  changes the session's model or effort, so the client's pickers follow.
* `elicitation/create` (agent → client) when the model calls `ask_user`
  and the client advertised `elicitation.form`: `mode: "form"`, the
  question as `message`, a schema requiring an `answer` string. `accept`
  takes `content.answer` (or a top-level `answer`, else `(empty answer)`);
  `decline` becomes `[user declined to answer]`; `cancel` (or a dropped
  response) becomes `[elicitation cancelled; no answer provided]`.

The `model` config option is a `select` over the configured aliases
(`value` = alias, `name` = `alias (id)`). It is returned by `session/new`,
by `session/load` and by `session/set_config_option`. When the current
model's config sets `reasoning_effort`, a second option follows it:
`effort`, a `select` with category `thought_level`, whose values are `low`,
`medium`, `high`, plus the configured value when it is another one, in that
order, and whose `currentValue` is the effort in effect. It is present only
while the model has an effort setting.

Verified end-to-end with T3 Code 0.1.13. Zed is untested.

## 13. The Session-Start Script

A session start can run two scripts and hand their output and variables to
the session. They run in order: the **user's** own script, then the folder's
**project** script when that folder is trusted. They run when a session
starts — a new CLI session, every ACP `session/new`, and every ACP
`session/load`. They do not run on a CLI resume. Without a script, a session
start does exactly what it always did.

**The user's script.** The user's script comes from the user's own files: the
user config's `session_start` key, a path relative to that config file, or a
`--config` / `$TINYHAND_CONFIG` layered on top of it. The chosen one wins. It
is tracked while the files load and is never read back from the merged
`session_start`. Failing all of them, it is `~/.config/tinyhand/session.sh`
when that exists as a file. The project config's `session_start` is not the
user's script. It names the project script below and never becomes the user's.

**The project script.** The project script belongs to the session's
**project folder**. The project folder is the git root of the cwd, or the cwd
itself outside a repository (canonical path). The script is
`.tinyhand/session.sh` in that folder. Failing that, it is the file named by
`session_start` in the folder's `.tinyhand/config.json`, resolved against
that config's directory. A repository must never run code by being opened, so
a project script runs **only when its folder is trusted**.

**Folder trust.** Trust is stored only in the user config's `trusted_folders`.
It is a map of the canonical folder path to the SHA-256 (hex) of the project
script that was trusted. The key is honoured nowhere else; in the project
config it is an error naming the key and the file (§4). The project script
runs only when its folder is listed **and** the script's current hash matches.
Otherwise it is skipped and the session starts normally. One line goes to
stderr. It names the script, why — the folder is not trusted, or the script
changed since it was trusted — and how to allow it (`tinyhand --trust
<folder>`).

You trust a folder with `tinyhand --trust [path]`, the cwd's folder when no
path is given. It writes the entry to the user config, creating the file when
missing and keeping every other key. It prints the folder, script and hash.
`tinyhand --untrust [path]` removes the entry. When stdin is a terminal
(single-shot or REPL) and an untrusted or changed project script is found,
tinyhand asks once on stderr before the session starts. It shows the script
path and hash, then `Run this folder's session script? [y/N]`. `y`/`yes`
saves the trust and runs it. Anything else skips it. With no terminal it never
asks. Under ACP it never asks.

**How they run.** Each script is read once into memory. The project script's
bytes are hashed for the trust check. Both scripts are written as copies into
the session folder (`session-start-user.sh` / `session-start-project.sh`,
mode 0700). It is those copies that run — `bash <copy>` by argv — and no
value ever enters a command string. So the bytes that run are exactly the
bytes that were checked, and a later swap of the script file cannot change
them. The copies run in the session's cwd, stdin from `/dev/null`, outside the
sandbox, in their own process group. The `session_start_timeout_s` timeout
(default 10 seconds) kills the whole tree. Their stdout and stderr go to
files, never pipes. They get tinyhand's environment plus:

| Variable | Value |
| :--------------------- | :---------------------------------------------------------------------------------- |
| `TINYHAND_CWD` | the session's cwd |
| `TINYHAND_SESSION_DIR` | the session's own folder, created before the first script runs |
| `TINYHAND_MODE` | `cli` or `acp` |
| `TINYHAND_CLIENT` | the ACP client's `clientInfo.name`, empty in the CLI or when absent |
| `TINYHAND_MODEL` | the model id in use |
| `TINYHAND_MCP_SERVERS` | `session/new`'s (or `session/load`'s) `mcpServers` array, as compact JSON exactly as received (`[]` in the CLI or when absent) |
| `TINYHAND_ENV_FILE` | `<session dir>/session.env`, created empty before the first script runs |

`TINYHAND_SESSION_DIR` lets a script prepare the session's private home,
`<session dir>/home` (§14). A script that writes
`$TINYHAND_SESSION_DIR/home/.gitconfig` there gives sandboxed commands a git
identity.

**Two outputs.**

* **Text:** each script's stdout is cut at 40,000 characters (on a char
  boundary). When longer, `\n…[truncated at 40,000 characters]` is appended.
  Then `\n` is added when the output does not end in one. Empty or
  whitespace-only output gives nothing. The user script's text followed by
  the project script's text becomes the `{session_start}` text (§6). Each
  script's stderr goes to tinyhand's stderr.
* **Variables:** the project script appends to the same `session.env` the
  user script wrote. After both exit, `<session dir>/session.env` is read.
  Each non-empty line must be `NAME=value`, NAME matching
  `[A-Za-z_][A-Za-z0-9_]*`. The value is the rest of the line taken literally
  (no quotes, no expansion). Any other line fails the session start, naming
  the line number. The variables are added to the environment of every
  command the model runs in that session (bash tool, sandboxed children). The
  first message's `{mcp}` check sees them too — a script that sets
  `MCP_CONFIG_PATH` turns the line on. On a CLI resume the env file is read
  again, so a resumed session keeps them; the scripts are not re-run. ACP
  `session/load` re-runs the scripts — re-reading them, re-checking the trust
  and re-copying them — with the request's `cwd` and `mcpServers`, rewriting
  `session.env` from scratch. It discards their text, because the first
  message is already in the history. No names are refused.

A non-zero exit, the timeout, or a script that cannot be started fails the
session start. The error names the script and includes the end (last 2,000
characters) of its stderr. In ACP, `session/new` and `session/load` return
that error.

**Risk.** The scripts run unsandboxed with the user's rights. The project
script is code from the repository, so trusting a folder trusts that script
file — not the other files it reads from the repository. Variables they set
apply to every command the model runs, and some change what runs (`BASH_ENV`,
`LD_PRELOAD`, `PATH` and the like). What they print is read by the model, so
text from the client can carry instructions. `TINYHAND_MCP_SERVERS` may hold
tokens. Run tinyhand privately, in an environment you control.

## 14. Sandbox

The sandbox is built in by default on Linux and macOS, and stays off until
you set `TINYHAND_SANDBOX=1`. It uses the nono crate (0.83.0): Landlock on
Linux, Seatbelt on macOS.

Only the model's commands are sandboxed. tinyhand itself is not: it needs
the API keys and the network to reach the model.

| A sandboxed command | Linux | macOS |
|---|---|---|
| reads and writes | the session's working folder, `/tmp` | same |
| reads and writes | the device files `/dev/null` `/dev/zero` `/dev/full` `/dev/tty`, each only when it exists | same |
| reads and writes | the git work tree root, when the working folder is inside a repository | same |
| reads and writes | the session's private home, `<session dir>/home` | same |
| only reads | `/usr` `/bin` `/sbin` `/lib` `/lib64` `/etc` `/dev` | `/usr` `/bin` `/sbin` `/lib` `/etc` `/dev` `/System` `/Library` |
| can't touch | everything else, including your home folder | same |
| network | allowed; blocked with `TINYHAND_NET=0` | same |

The rest of `/dev` stays read-only. Granting the git work tree lets git work
from a subfolder. When a work tree's `.git` is a file — a linked worktree or
a submodule — the git directory it names is granted too, and that directory's
`commondir`.

Every provider's API key variable is removed from the command's environment.

**The private home.** A sandboxed command needs a home folder it can read and
write. Your real home folder is denied. So tinyhand gives the command a
private home instead: `<session dir>/home`. It creates the folder when needed
and grants it read-write. `HOME`, `XDG_CONFIG_HOME`, `XDG_CACHE_HOME` and
`XDG_DATA_HOME` point into it. Git, npm, pip, cargo and the rest then find a
home they can use. The folder belongs to the session, so a resume keeps it.
The session's `session.env` variables are applied after these, so a
session-start script can override any of them. Unsandboxed commands are
unchanged and keep the real home folder. The real home folder stays denied.

A session-start script runs unsandboxed and gets `TINYHAND_SESSION_DIR`
(§13), so it can prepare the private home. To give git an identity, it writes
`$TINYHAND_SESSION_DIR/home/.gitconfig` with a `[user]` name and email.

**How it works:** for each command, tinyhand starts a copy of itself
(`tinyhand __exec --cwd <dir> --session-dir <dir> -- <command>`). The copy
creates the private home, applies the rules, which can't be undone, then
replaces itself with `bash --noprofile --norc -c <command>` (or `$TINYHAND_SHELL -c <command>` for other shells).

**Failures:** exit 126 if the rules can't be built or applied; 127 if the
shell can't start. If `TINYHAND_SANDBOX=1` is set but tinyhand was built
without the feature, the command is refused with a message naming the
feature. It never runs unsandboxed by accident.

## 15. Companion Binary (`mcp-cli`)

`mcp-cli` is a standalone Rust CLI for MCP. It finds MCP servers and calls
their tools from the shell. It is the zero-upfront-token-tax counterpart to
the tool schema: the model discovers servers on demand instead of paying for
them up front. It is built on `rmcp` (pinned 3.12.1, client-only features)
and `tokio`.

```
mcp-cli                              # list configured servers and tool names
mcp-cli info <server> <tool>         # tool description + JSON Schema
mcp-cli grep <pattern>               # search tool names/descriptions across servers
mcp-cli call <server> <tool> [json]  # execute tool (JSON from stdin if omitted)
mcp-cli -h, --help                   # print the usage and exit
mcp-cli -V, --version                # print the version and exit
mcp-cli __daemon <server>            # internal: lazy stdio daemon
```

* **Help and version:** `-h`/`--help` prints the usage, listing the
  commands, and `-V`/`--version` prints `mcp-cli <version>`. Both exit 0
  before any config is loaded.
* **Config search:** `$MCP_CONFIG_PATH` (set and non-empty), then
  `./mcp_servers.json`, then `~/.config/mcp/mcp_servers.json`. This is the
  same search the first message's mcp-cli line follows (§6). The file maps
  server names to definitions. The key is `mcpServers`, aliased `mcp_servers`
  / `servers`. stdio servers use `command`/`args`/`env`. Streamable HTTP
  servers use `url`/`headers`.
* **Targets:** `<server> <tool>` and `<server>/<tool>` both work.
* **`call`** unwraps `content[].text` and prints raw output to stdout, for
  clean shell piping. A tool error exits 1. Usage errors exit 2.
* **Unknown subcommands self-correct:** `run`/`exec`/`invoke` → `call`,
  `list`/`ls` → no subcommand, `search`/`find` → `grep`.
* **Lazy daemon:** stdio servers — and Streamable HTTP servers — are served
  through a detached per-server background process. It listens on
  `/tmp/mcp-cli-<hash>.sock` (mode 0600), amortizing server startup across
  chained bash calls. The hash covers the user id, the server name and the
  server's full definition. So same-named servers in different projects — or
  an edited config — get separate daemons. The daemon exits after 60 s
  without requests. Startup waits up to 20 s. Requests time out after 120 s.

## 16. Agent Skills (`SKILL.md`)

Skills are instructions and helpers the model can discover and run. tinyhand
needs zero code for them. Skills follow the standard filesystem layout shared
with Zed and T3 Code:

```
.agents/skills/<skill-name>/
├── SKILL.md          # YAML frontmatter (name, description) + instructions
├── scripts/          # executable helpers
└── references/       # supporting docs
```

The environment block names the two search paths:
`.agents/skills/*/SKILL.md` and `~/.agents/skills/*/SKILL.md`. The model
discovers and reads skills natively via `bash`. It executes bundled scripts
directly. The repo ships one skill of its own:
`.agents/skills/mcp-cli/SKILL.md`, documenting the mcp-cli surface.
