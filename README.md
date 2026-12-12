# tinyhand

A minimalist, headless coding agent harness in Rust. Tools `bash` and
`view_image` (plus `ask_user` under ACP form elicitation), file-backed
state (`context.jsonl`), blocking I/O, zero framework bloat. Every
model-visible text lives in `tinyhand/prompts/` and is loaded with
`include_str!` — no prompt text in the Rust code.

- **Core harness** (`tinyhand/`): synchronous agent loop over
  `ureq` + `serde_json` + `std::thread`. No async runtime.
- **ACP frontend** (`tinyhand --acp`): Agent Client Protocol v1 over
  line-delimited JSON-RPC 2.0 on stdin/stdout. Verified end-to-end with
  T3 Code (0.1.13); Zed is untested.
- **Embedded sandbox** (`--features sandbox`): Landlock/Seatbelt
  capability enforcement via `nono`, applied in a `__exec` self-re-exec
  child with API-key environment stripping.
- **Companion CLI** (`mcp-cli/`): on-demand MCP discovery and invocation
  built on `rmcp`, with a lazy Unix-socket daemon for stdio servers.

## Build

```bash
cargo build --release                      # tinyhand only (default member)
cargo build --release --features sandbox   # with embedded nono sandboxing
cargo build --release -p mcp-cli           # companion MCP CLI
```

Binaries land in `target/release/`.

## Configure

`tinyhand` loads the first existing config, in precedence order:

1. `$TINYHAND_CONFIG`
2. `./.tinyhand/config.json` (project-local)
3. `~/.config/tinyhand/config.json` (user-global)

This repo ships `.tinyhand/config.json` pointing at a local model server:

```json
{
  "default_model": "qwen",
  "providers": {
    "local": {
      "wire": "openai",
      "url": "http://127.0.0.1:8094/v1/chat/completions",
      "api_key_env": null
    }
  },
  "models": {
    "qwen": {
      "provider": "local",
      "id": "qwen4-35b-a3b-unsloth-ud-iq4_xs",
      "reasoning_effort": "high",
      "max_output_tokens": 32768,
      "context_window": 262144
    }
  }
}
```

Providers and models are separate so several models can share one
endpoint. Secrets live in environment variables named by `api_key_env`
(e.g. `"api_key_env": "ANTHROPIC_API_KEY"`); the `anthropic` and `openai`
wire protocols are both supported.

Per-model request settings (the measured ones above): `reasoning_effort`
is sent on every request; `max_output_tokens` becomes `max_tokens` on the
openai wire and replaces the 16384 default on the anthropic wire;
`context_window` is the base for the compaction threshold. Requests are
non-streamed. For qwen[3-9]-style models the model's `reasoning_content`
is kept on assistant messages and sent back on later requests (set
`send_reasoning` to `"true"`/`"false"` to override the automatic
decision). Global keys: `bash_timeout_s` (default 120),
`request_timeout_s` (default 1800 — a 32,768-token reply at 57 tok/s
takes ~575 s), `compaction` (see below), `system_prompt_file` (a path
relative to the config file that replaces `prompts/system.md` at run
time), `session_start` (names a session-start script; see below), and
`environment_file` (a path relative to the config file that
replaces the built-in `prompts/environment.md` template at run time;
the same placeholders — `{cwd}` `{os}` `{date}` `{git}` `{transcript}`
`{mcp}` `{instructions}` `{session_start}` `{task}` — are substituted in
a single pass, so a template without other placeholders gives its text
verbatim with the task in place of `{task}`, and text that came from a
file or from the task is never scanned for placeholders again.
`{instructions}` expands to the instructions files below — each block
ending in a newline — or to nothing when there are none, so a template
without `{instructions}` gets no instructions even when the files exist.
`{mcp}` expands to the mcp-cli line or to nothing, depending on whether
mcp-cli would find a config (see below), so a template without `{mcp}`
never gets the line. `{session_start}` expands to the session-start
script's text (see below) or to nothing, so a template without
`{session_start}` never gets it).

### Environment overrides

| Variable           | Default         | Description                                  |
| :----------------- | :-------------- | :------------------------------------------- |
| `TINYHAND_CONFIG`  | —               | Explicit path to `config.json`              |
| `TINYHAND_MODEL`   | `default_model` | Override active model alias (beaten by `-m`) |
| `TINYHAND_SHELL`   | `bash`          | Shell used for `bash` tool calls            |
| `TINYHAND_SANDBOX` | `0`             | `1` enforces the embedded `nono` sandbox    |
| `TINYHAND_NET`     | `1`             | `0` blocks network inside the sandbox       |

## Use

```bash
tinyhand "fix the failing tests"            # single-shot turn
tinyhand -m qwen "summarize this repo"     # pick a model alias
tinyhand --session s.jsonl "continue"      # resume a specific context.jsonl
tinyhand                                   # interactive REPL (stdin loop)
tinyhand --acp                             # ACP v1 agent over stdio
```

Each session is an append-only JSONL file
(`.tinyhand/sessions/<id>.jsonl` by default). The system prompt is the
measured bare-accurate text and carries nothing else; the environment
(cwd, os, shell, date, git repository, transcript path, skills, and —
only when mcp-cli would find a config — the mcp-cli line) goes in the
first user message, followed by the task.

The first user message also carries the instructions files, the way
Freehand does it: `~/.config/tinyhand/AGENTS.md` (the person's own, in
the default config's folder), then — in every directory from the git
repository root (or the cwd when there is no git repository) down to
the cwd, outermost first — the first of `AGENTS.md` or `CLAUDE.md` that
exists. Each file becomes a block between `</environment>` and
`</context>`, its text trimmed and cut at 40,000 characters (the full
path is named when truncated); a file that cannot be read is skipped,
and placeholders inside a file (`{task}`, `{cwd}`) stay literal. When
there are no files nothing is added, and the message is byte-for-byte
what it was before.

Bash output is written to a file next to the transcript
(`.tinyhand/sessions/<id>/out/<n>.txt`), the process group is killed
after `timeout_s` (default 120 s), and results are cut in the middle at
40,000 characters with the full-output file named so the model can read
the rest.

Context is compacted automatically (Freehand's compaction, ported): when
the context passes `context_window - 16,384` (or
`compaction.threshold_tokens` when set), the older part is summarised
(the newest 20,000 tokens stay verbatim, reasoning is dropped and tool
results cut to 2,000 chars in the summary input), the original transcript
is archived next to the session file, and the summary replaces the older
messages. Set `compaction.enabled: false` to turn it off.

The context size is measured with the prompt sizes the provider reports:
`usage.prompt_tokens` on the openai wire, and `usage.input_tokens` +
`cache_creation_input_tokens` + `cache_read_input_tokens` on the
anthropic wire. The next request is estimated as the last reported size
plus the character estimate of the messages added since; the character
estimate alone decides when no usage is known (the first request, a
provider that reports none, or right after a compaction). Set
`compaction.estimate: "chars"` to decide on the character estimate alone
(Freehand's measure). A request that still fails with a context overflow
(HTTP 400 with code `context_length_exceeded`, or a message saying the
request exceeds the context window) is recovered from: the harness
compacts regardless of the threshold and retries the request once; a
second overflow fails with the provider's original error.

Sub-agents are just `tinyhand "<subtask>"` (optionally `-m qwen`) invoked
from `bash`.

### Session-start script

`~/.config/tinyhand/session.sh` (when it exists as a file), or the file
named by the `session_start` config key (a path relative to the config
file, like `system_prompt_file`), runs once when a session starts: a new
CLI session and every ACP `session/new`, not on resume. A `session_start`
key in a project config (`./.tinyhand/config.json`) is refused — a
repository must never run code by being opened. Without a script,
everything is exactly as before.

The script runs as `bash <path>` by argv — no value ever enters a command
string — in the session's cwd, stdin from /dev/null, outside the sandbox,
with a 30-second timeout, with tinyhand's environment plus:

| Variable | Value |
| :--------------------- | :------------------------------------------------------------------------------------------------- |
| `TINYHAND_CWD` | the session's cwd |
| `TINYHAND_SESSION_DIR` | the session's own folder, created before the script runs |
| `TINYHAND_MODE` | `cli` or `acp` |
| `TINYHAND_CLIENT` | the ACP client's `clientInfo.name`, empty in the CLI or when absent |
| `TINYHAND_MODEL` | the model id in use |
| `TINYHAND_MCP_SERVERS` | `session/new`'s `mcpServers` array, as compact JSON exactly as received (`[]` in the CLI or when absent) |
| `TINYHAND_ENV_FILE` | `<session dir>/session.env`, created empty before the script runs |

These variables are set for the script only; none of them reaches the
commands the model runs.

Two outputs:

- **Text**: its stdout goes into the first user message through the
  `{session_start}` placeholder, verbatim, with "\n" added when it does
  not end in one; output that is empty or only whitespace gives "". A
  template from `environment_file` without `{session_start}` gets no
  text.
- **Variables**: after the script exits, tinyhand reads `session.env`.
  Each non-empty line must be `NAME=value`, NAME matching
  `[A-Za-z_][A-Za-z0-9_]*`, the value the rest of the line taken
  literally (no quotes, no expansion); any other line fails the session
  start, naming the line number. The variables are added to the
  environment of every command the model runs in that session (bash
  tool, background commands, mcp-cli calls), and the built-in mcp-cli
  line check sees them — a script that sets `MCP_CONFIG_PATH` turns the
  line on. On resume tinyhand reads `session.env` from the session
  folder again, so a resumed session keeps them; the script is not
  re-run. No names are refused.

The script's stderr goes to tinyhand's stderr. A non-zero exit, the
timeout, or a script that cannot be started fails the session start with
an error naming the script and including the end of its stderr (in ACP,
`session/new` returns that error).

Example — turning T3's `mcpServers` into an mcp-cli config:

```bash
if [ "${TINYHAND_MCP_SERVERS:-[]}" != "[]" ]; then
  cfg="$TINYHAND_SESSION_DIR/mcp_servers.json"
  jq '{mcpServers: (map({(.name): (if .command then {command, args, env: ((.env // []) | map({(.name): .value}) | add // {})} else {url} end)}) | add)}' \
     <<<"$TINYHAND_MCP_SERVERS" > "$cfg"
  echo "MCP_CONFIG_PATH=$cfg" >> "$TINYHAND_ENV_FILE"
  echo "mcp servers from ${TINYHAND_CLIENT:-the client}: $(jq -r 'map(.name) | join(", ")' <<<"$TINYHAND_MCP_SERVERS")"
fi
```

**Risk**: the script runs unsandboxed with your rights; variables it sets
apply to every command the model runs, and some change what runs
(`BASH_ENV`, `LD_PRELOAD`, `PATH` and the like), so never write a value
you did not produce into `session.env`, and quote every variable in the
script; what it prints is read by the model, so text from the client
(server names) can carry instructions; `TINYHAND_MCP_SERVERS` may hold
tokens, and a config file written from it puts them on disk in the
session folder. Run tinyhand privately, in an environment you control.

### Sandboxing

Build with `--features sandbox`, then run with `TINYHAND_SANDBOX=1`.
Sandboxed commands self-re-exec through `tinyhand __exec`, which applies
a Landlock (Linux) / Seatbelt (macOS) capability set — read/write on the
session directory and `/tmp`, read-only OS paths, everything else denied
(including `$HOME` dotfiles) — and strips every provider API-key
environment variable before exec'ing `bash -c`. The parent process keeps
its credentials and network access. `TINYHAND_NET=0` blocks network
inside the sandbox.

### ACP

`tinyhand --acp` implements ACP v1: `initialize`, `session/new`,
`session/prompt`, `session/cancel`, `session/list`, `session/load`,
`session/set_config_option`, `session/set_model`, streaming
`session/update` notifications, and conditional `elicitation/create`
(the `ask_user` tool is only registered when the client advertises
`elicitation.form`).

Model selection follows ACP v1: the model selector is the `model` config
option returned by `session/new` / `session/load`, and clients switch
models with `session/set_config_option` (`{sessionId, configId: "model",
value: <alias>}`). `session/set_model` is also accepted, since the spec
names it; both share the same code path.

Verified end-to-end with T3 Code 0.1.13 (a two-turn thread: write and
run a script, then answer a follow-up from session history). Zed is
untested. To register tinyhand in T3 Code, add a `providerInstances`
entry to `<base-dir>/userdata/settings.json`:

```json
{
  "providerInstances": {
    "tinyhand": {
      "driver": "acpRegistry",
      "displayName": "tinyhand",
      "enabled": true,
      "config": {
        "source": "local",
        "commandPath": "/absolute/path/to/target/release/tinyhand",
        "commandArgs": ["--acp"]
      }
    }
  }
}
```

Then run `t3 serve --base-dir <dir> --port <port> --host 127.0.0.1
--no-browser` from a project directory containing `.tinyhand/config.json`
and start a thread with `--provider tinyhand --model <alias>`.

## mcp-cli

Zero upfront token tax: MCP servers are never pre-loaded into the tool
schema. The model discovers and invokes them on demand:

```bash
mcp-cli                              # list servers and tool names
mcp-cli info <server> <tool>         # description + JSON Schema
mcp-cli grep <pattern>               # search tools across servers
mcp-cli call <server> <tool> [json]  # invoke; raw text on stdout
```

Servers come from `$MCP_CONFIG_PATH`, `./mcp_servers.json`, or
`~/.config/mcp/mcp_servers.json` (stdio `command` entries and Streamable
HTTP `url` entries) — the same search the first message's mcp-cli line
follows, so the line is left out when no config is found. stdio servers are amortized behind a lazy per-server
daemon on `/tmp/mcp-cli-<hash>.sock` with a 60-second idle timeout.
A self-discovery skill lives at `.agents/skills/mcp-cli/SKILL.md`.

## Differences from SPEC.md

The spec (SPEC.md, unchanged) describes the original design. What the
implementation does differently, and why:

- **Automatic compaction instead of self-managed context.** SPEC.md 3.3
  says the model inspects, summarizes or truncates its own transcript via
  `bash`, with no automatic summarization. Measured on a local model, the
  model pruned rarely and badly, even with status-line notes, so
  self-management was dropped. tinyhand runs Freehand's automatic
  compaction instead (on by default). The pi-mono MIT attribution is kept
  in THIRD_PARTY_NOTICES.md.
- **`view_image` added.** The spec allows `bash` only (plus `ask_user`
  under ACP elicitation). The measured Freehand setup
  had `view_image`, so tinyhand has it too; the image reaches the model
  the way Freehand sends it on the chat API (a user message with an
  `image_url` data URL right after the tool results).
- **System prompt and environment layout taken from the measured
  Freehand setup.** The system prompt is Freehand's measured prompt byte
  for byte; cwd/paths/skills/mcp-cli facts go in an environment block in
  the first user message, not in the system prompt. The spec's prompt
  invited self-management (see above).
- **Request settings as measured:** `reasoning_effort: high`,
  `max_tokens: 32768`, non-streamed, qwen-style `reasoning_content` sent
  back, cut-off (`finish_reason: "length"`) replies noted and retried
  instead of ending the turn, request retries (4) on connection errors,
  429 and 5xx, empty-reply retries (2), and a 1800 s request timeout.
- **The ACP model selector** (`session/set_config_option` with the
  `model` config option) is documented in the ACP section above; the
  spec predates ACP v1's config options.

## Tests

```bash
cargo test                            # unit + integration (mock provider)
cargo test --features sandbox         # adds Landlock enforcement tests
cargo test -p mcp-cli                 # companion CLI (mock MCP servers)
```

The e2e tests in `tinyhand/tests/e2e_local.rs` need the local model
server at `127.0.0.1:8094` (see `.tinyhand/config.json`); they skip
themselves automatically when it is unreachable, so the rest of the suite
runs anywhere.
