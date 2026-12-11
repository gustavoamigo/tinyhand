# `tinyhand` Technical Specification

## 1\. Overview & Design Principles

`tinyhand` is a minimalist, headless coding agent harness written in Rust. It follows the Unix philosophy: one tool (`bash`), file-backed state (`context.jsonl`), blocking I/O, and zero framework bloat.

### Core Tenets

* **Single-tool architecture:** The LLM interacts with the world exclusively through `bash` (plus an optional `ask_user` tool only when an ACP client advertises form elicitation).
* **Zero upfront token tax:** MCP servers and Agent Skills (`SKILL.md`) are never pre-loaded into the LLM's tool schema. The model discovers and invokes them on demand via `bash`.
* **Blocking core:** `tinyhand` uses synchronous I/O (`ureq` v3 \+ `serde_json`) and `std::thread`—no `tokio` or async runtime in the core harness.
* **Isolated workspace:** Companion tooling that requires async (`mcp-cli` via `rmcp`) lives in a separate Cargo workspace member so `tinyhand` stays fast to compile and small to distribute.

---

## 2\. Repository & Workspace Layout

```
tinyhand/
├── Cargo.toml                  # Virtual workspace (resolver = "3")
├── tinyhand/
│   ├── Cargo.toml              # Core harness: serde_json, ureq (optional: nono)
│   └── src/
│       ├── main.rs             # CLI arg parsing, config loading, mode dispatch
│       ├── config.rs           # Provider/model registry (config.json + env overrides)
│       ├── agent.rs            # Provider-agnostic LLM loop, context.jsonl, bash exec
│       ├── acp.rs              # ACP v1 JSON-RPC 2.0 stdio transport & event bridge
│       └── sandbox.rs          # Optional (--features sandbox) nono capability setup
└── mcp-cli/
    ├── Cargo.toml              # Companion CLI: rmcp (client-only), tokio, serde_json
    └── src/
        └── main.rs             # On-demand MCP discovery & invocation (list/info/grep/call)
```

### Root `Cargo.toml`

```
[workspace]
resolver = "3"
members = ["tinyhand", "mcp-cli"]
default-members = ["tinyhand"]
```

* `cargo build --release` builds **only** `tinyhand` (\~2–3 MB static binary, \~3–5s clean build).
* `cargo build --release --features sandbox` enables embedded OS-level sandboxing via `nono`.
* `cargo build --release -p mcp-cli` builds the standalone `mcp-cli` binary.

---

## 3\. Core Harness (`tinyhand`)

### 3.1 CLI Interface

```
tinyhand "<prompt>"                       # Single-shot / interactive CLI mode
tinyhand -m <model> "<prompt>"            # Select a configured model alias
tinyhand --session <path> "<prompt>"      # Resume or target a specific context.jsonl
tinyhand --acp                            # Run as an ACP v1 agent over stdin/stdout
tinyhand __exec --cwd <dir> -- <cmd>      # Internal self-re-exec target for sandboxed bash
```

### 3.2 Configuration (`config.json` & Env Overrides)

Configuration is loaded in precedence order:

1. `$TINYHAND_CONFIG` (if set)
2. `./.tinyhand/config.json` (project-local)
3. `~/.config/tinyhand/config.json` (user-global)

Using plain JSON adds zero new dependencies (`serde_json` is already required). Providers and models are separated so multiple models can share a single endpoint/auth definition while keeping secrets in environment variables.

```json
{
  "default_model": "sonnet",
  "providers": {
    "anthropic": {
      "wire": "anthropic",
      "url": "https://api.anthropic.com/v1/messages",
      "api_key_env": "ANTHROPIC_API_KEY"
    },
    "local": {
      "wire": "openai",
      "url": "http://127.0.0.1:8080/v1/chat/completions",
      "api_key_env": null
    }
  },
  "models": {
    "sonnet": { "provider": "anthropic", "id": "claude-sonnet-4-6" },
    "opus":   { "provider": "anthropic", "id": "claude-opus-4-6" },
    "qwen":   { "provider": "local",     "id": "qwen-35b" }
  }
}
```

#### Environment Overrides

| Variable | Default | Description |
| :---- | :---- | :---- |
| `TINYHAND_CONFIG` | — | Explicit path to `config.json` |
| `TINYHAND_MODEL` | `default_model` | Override active model alias (overridden by `-m`) |
| `TINYHAND_SHELL` | `bash` | Override shell command (e.g., external `nono` or `bwrap` wrapper) |
| `TINYHAND_SANDBOX` | `0` | Set to `1` to enforce embedded `nono` sandbox on `bash` calls |
| `TINYHAND_NET` | `1` | Set to `0` to disable network inside the sandbox |

### 3.3 State Management (`context.jsonl`)

* Every session maps to a single append-only JSONL file on disk (default: `.tinyhand/sessions/<id>.jsonl`).
* Each line is a normalized message object (`role`, `content`, `tool_calls`, `tool_call_id`).
* **Self-managed compaction:** `tinyhand` does not implement automatic summarization or sliding-window pruning. The path to the active `context.jsonl` is passed in the system prompt; the model can inspect, summarize, or truncate its own history via `bash` if needed.
* **Sub-agents & model routing:** Spawning a sub-agent is simply invoking `tinyhand "<subtask>"` from `bash`—optionally targeting a cheaper or local model via `tinyhand -m qwen "<subtask>"`.

### 3.4 Agent Loop (`agent.rs`)

1. Load messages from `context.jsonl` (or initialize with system prompt).
2. Resolve active model alias to its `(provider, model_id, api_key)` tuple.
3. Send blocking HTTP request via `ureq` (with `rustls` and `json` features) using the provider's `wire` adapter (`openai` or `anthropic`), normalizing responses into an internal `TurnOutput` enum (`TextChunk`, `ToolCall`, `Done`).
4. Stream text chunks to the active frontend (`stdout` in CLI mode, `session/update` in ACP mode).
5. If the model emits a `bash` tool call:
   * Execute the command in the session's working directory (sandboxed if enabled).
   * Capture combined `stdout` \+ `stderr` and exit code.
   * Append tool result to `context.jsonl` and loop back to Step 3\.
6. If the model emits an `ask_user` tool call (only registered when ACP client supports `elicitation.form`):
   * Forward to `acp.rs` via channel, block until user response arrives, append result, and loop back to Step 3\.
7. Terminate turn when the model returns no tool calls.

### 3.5 System Prompt Contract

Kept minimal (\<300 tokens). Informs the model of:

* Its working directory and active `context.jsonl` path.
* That `bash` is its sole execution tool.
* That Agent Skills live in `.agents/skills/*/SKILL.md` and `~/.agents/skills/*/SKILL.md` (read on demand).
* That `mcp-cli` is available on `$PATH` for discovering and calling MCP tools when needed.

---

## 4\. ACP Frontend (`acp.rs`)

Implements **Agent Client Protocol (ACP) v1** over line-delimited JSON-RPC 2.0 on `stdin`/`stdout`.

### 4.1 Threading Model

* **Thread 1 (Reader):** Reads line-delimited JSON-RPC messages from `stdin`.
  * Dispatches client requests (`initialize`, `session/new`, `session/prompt`, `session/cancel`, `session/list`, `session/load`, `session/set_model`) to the agent loop.
  * Routes responses to agent-initiated requests (e.g., `elicitation/create`) by matching JSON-RPC `id` to a pending `mpsc::Sender`.
* **Thread 2 (Agent Loop):** Runs `agent.rs` synchronously, emitting `session/update` notifications to `stdout` (protected by a `Mutex<Stdout>`).

### 4.2 Supported ACP Methods

| Method | Direction | Behavior |
| :---- | :---- | :---- |
| `initialize` | Client \-\> Agent | Negotiate `protocolVersion: 1`; inspect `clientCapabilities.elicitation.form`; advertise `loadSession` and model selector `configOptions` |
| `session/new` | Client \-\> Agent | Create a new `context.jsonl`; expose configured `models` keys for the editor's model dropdown; ignore `mcpServers` |
| `session/set_model` | Client \-\> Agent | Switch the active session's model alias mid-session |
| `session/list` | Client \-\> Agent | Enumerate `.tinyhand/sessions/*.jsonl` |
| `session/load` | Client \-\> Agent | Replay `context.jsonl` entries as `session/update` chunks |
| `session/prompt` | Client \-\> Agent | Append user prompt, run `agent.rs`, return `{ "stopReason": "end_turn" }` |
| `session/cancel` | Client \-\> Agent | Set atomic cancel flag; terminate active `bash` child process group |
| `session/update` | Agent \-\> Client | Stream `agent_message_chunk`, tool call status, and tool output |
| `elicitation/create` | Agent \-\> Client | *(Optional)* Sent when model calls `ask_user` and client supports `elicitation.form` |

---

## 5\. Sandboxing & Isolation (`sandbox.rs`)

Implemented via the `nono` crate (`nono = "0.83.0"`) behind `--features sandbox`, providing kernel-enforced Landlock LSM on Linux and Seatbelt on macOS.

### 5.1 Self-Re-Exec Pattern

Because `acp.rs` is multithreaded, `nono` must **never** be invoked inside `Command::pre_exec` (not async-signal-safe). Instead:

1. `agent.rs` spawns `std::env::current_exe()` with `tinyhand __exec --cwd <dir> -- <command>`, stripping every `api_key_env` variable referenced across `config.json` from the child environment.
2. The fresh, single-threaded `__exec` process constructs a `CapabilitySet` (since `nono` is a pure sandboxing primitive without built-in policy):
   * **Read/Write:** Session working directory (`--cwd`) and `/tmp`.
   * **Read-Only:** OS runtime/toolchain paths (`/usr`, `/bin`, `/lib`, `/lib64`, `/etc`, `/dev` on Linux; plus `/System`, `/Library` on macOS).
   * **Denied by default:** `$HOME` dotfiles (`~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.config/tinyhand/`, shell configs) and everything outside the allowlist.
   * **Network:** Blocked if `TINYHAND_NET=0`.
3. `__exec` applies the sandbox irreversibly and replaces itself with `exec("bash", ["-c", command])`.
4. The parent `tinyhand` process remains unsandboxed to retain API credentials and LLM network access.

---

## 6\. Companion Binary (`mcp-cli`)

A standalone Rust CLI built on the official `rmcp` crate (`v3.12.1`) with client-only features (`client`, `transport-child-process`, `transport-streamable-http-client-reqwest`, optional `auth`) and `tokio`.

### 6.1 Configuration

Reads standard `mcp_servers.json` from `./mcp_servers.json`, `~/.config/mcp/mcp_servers.json`, or `$MCP_CONFIG_PATH`. Supports both local `stdio` subprocesses and remote Streamable HTTP servers (MCP `2026-07-28` spec).

### 6.2 LLM-Ergonomic CLI Surface

```
mcp-cli                              # List configured servers and tool names
mcp-cli info <server> <tool>         # Print tool description and JSON Schema
mcp-cli grep <pattern>               # Search tool names/descriptions across servers
mcp-cli call <server> <tool> [json]  # Execute tool (reads JSON from stdin if omitted)
```

* Accepts both `<server> <tool>` and `<server>/<tool>`.
* `call` unwraps `content[].text` and prints raw output directly to `stdout` for clean shell piping.
* Unknown subcommands (`run`, `list`, `search`) emit self-correcting error messages mapping to the valid subcommand.
* **Lazy daemon (stdio):** Spawns a per-server background process listening on a Unix domain socket (`/tmp/mcp-cli-<hash>.sock`) with a 60-second idle timeout to amortize `stdio` server startup across chained `bash` calls.

---

## 7\. Agent Skills (`SKILL.md`)

Zero code required in `tinyhand`. Skills follow the standard filesystem layout shared with Zed and T3 Code:

```
.agents/skills/<skill-name>/
├── SKILL.md          # YAML frontmatter (name, description) + instructions
├── scripts/          # Executable helpers
└── references/       # Supporting docs
```

The model discovers and reads skills natively via `bash` (`ls`, `cat`, `rg`), and executes bundled scripts directly inside the sandbox.

---

## 8\. Implementation Milestones

1. **M1 — Minimal CLI Core (`tinyhand`):** `main.rs`, `config.rs`, and `agent.rs` with `ureq`, `config.json`, `context.jsonl`, and unsandboxed `bash` loop (\~300 LOC).
2. **M2 — ACP v1 Integration (`acp.rs`):** Two-thread JSON-RPC `stdio` bridge (`initialize`, `session/new`, `session/set_model`, `session/prompt`, `session/cancel`, `session/update`), verified in Zed and T3 Code (\~220 LOC).
3. **M3 — Embedded Sandbox (`sandbox.rs`):** `--features sandbox` with `nono` self-re-exec (`__exec`), credential env stripping, and minimal Linux/macOS capability policy (\~120 LOC).
4. **M4 — Companion `mcp-cli`:** Workspace member using `rmcp` client-only features, Unix-socket idle daemon for `stdio` servers, and `SKILL.md` for self-discovery.
5. **M5 — ACP Polish:** `session/list`, `session/load`, and conditional `elicitation/create` (`ask_user`) support.
