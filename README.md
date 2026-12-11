# tinyhand

A minimalist, headless coding agent harness in Rust. One tool (`bash`),
file-backed state (`context.jsonl`), blocking I/O, zero framework bloat.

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
    "qwen": { "provider": "local", "id": "qwen4-35b-a3b-unsloth-ud-iq4_xs" }
  }
}
```

Providers and models are separate so several models can share one
endpoint. Secrets live in environment variables named by `api_key_env`
(e.g. `"api_key_env": "ANTHROPIC_API_KEY"`); the `anthropic` and `openai`
wire protocols are both supported.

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
(`.tinyhand/sessions/<id>.jsonl` by default). There is no automatic
compaction: the context path is given to the model in the system prompt,
and the model can inspect or truncate its own history via `bash`.
Sub-agents are just `tinyhand "<subtask>"` (optionally `-m qwen`) invoked
from `bash`.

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
HTTP `url` entries). stdio servers are amortized behind a lazy per-server
daemon on `/tmp/mcp-cli-<hash>.sock` with a 60-second idle timeout.
A self-discovery skill lives at `.agents/skills/mcp-cli/SKILL.md`.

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
