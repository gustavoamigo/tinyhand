# tinyhand

tinyhand is a minimalist, headless coding agent harness in Rust. It keeps
its state in files (`context.jsonl`) and uses blocking I/O. The model gets a
handful of tools: `bash`, `view_image`, and `ask_user` under ACP form
elicitation. Every model-visible text lives in `tinyhand/prompts/`. The full
reference is [SPEC.md](SPEC.md); this README is the user's start.

* **Core harness** (`tinyhand/`): the agent loop over `ureq` + `serde_json`
  + `std::thread` — no async runtime.
* **ACP frontend** (`tinyhand --acp`): Agent Client Protocol v1 over
  stdin/stdout; verified end-to-end with T3 Code 0.1.13, Zed untested.
* **Embedded sandbox** (built in on Linux and macOS): kernel-enforced
  Landlock / Seatbelt via `nono`.
* **Companion CLI** (`mcp-cli/`): on-demand MCP discovery and invocation,
  the zero-upfront-token-tax counterpart to the tool schema.

## Install & build

Install from GitHub with a Rust toolchain; the binaries go to `~/.cargo/bin`:

```bash
cargo install --git https://github.com/gustavoamigo/tinyhand tinyhand  # tinyhand
cargo install --git https://github.com/gustavoamigo/tinyhand mcp-cli   # the companion MCP CLI
```

Or build from a clone:

```bash
cargo build --release                       # tinyhand only (default member)
cargo build --release --no-default-features # tinyhand without the embedded sandbox
cargo build --release -p mcp-cli            # the companion MCP CLI
```

Binaries land in `target/release/`. The binary is ~2.9 MB on x86_64 Linux.
The release profile is size-optimized: `opt-level = "z"`, fat LTO, stripped.

A fully static binary is built in an Alpine container — the verified route
(`docker` works the same way):

```bash
podman run --rm -v "$PWD":/src:Z -v "$HOME/.cargo/registry":/usr/local/cargo/registry:Z -w /src \
  -e CARGO_TARGET_DIR=/src/target/alpine docker.io/library/rust:alpine \
  sh -c "apk add -q musl-dev gcc make cmake perl && cargo build --release"
# -> target/alpine/release/tinyhand, static-pie, about 3.0 MB
```

The host musl route (`rustup target add x86_64-unknown-linux-musl` plus a
musl C compiler) is an untested alternative.

Tests: `cargo test`, `cargo test --no-default-features`, `cargo test -p mcp-cli`.
The e2e tests in `tinyhand/tests/e2e_local.rs` need the local model server
at `127.0.0.1:8094` and skip themselves when it is unreachable.

## Quick start

```bash
tinyhand "fix the failing tests"            # single-shot turn
tinyhand -m qwen "summarize this repo"      # pick a configured model alias
tinyhand --session s.jsonl "continue"       # resume a specific context.jsonl
tinyhand                                    # interactive REPL (stdin loop)
tinyhand --acp                              # ACP v1 agent over stdio
```

A session is an append-only JSONL file, `.tinyhand/sessions/<id>.jsonl` by
default. Its path is announced on stderr. Sub-agents are just
`tinyhand "<subtask>"` (optionally `-m qwen`) invoked from `bash`.

## Configure

The user config `~/.config/tinyhand/config.json` is the base: it is always
loaded first and holds your providers and keys. The config you choose —
`--config <path>`, `$TINYHAND_CONFIG`, or `./.tinyhand/config.json` — layers
on top of it. Recipes are configs of this kind; `recipes/` has examples.
Secrets stay in environment variables named by `api_key_env`, or in the user
config as `api_key`.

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

Common keys:

* Per model: `reasoning_effort`, `max_output_tokens`, `context_window` and
  `send_reasoning`.
* Global: `bash_timeout_s` (120), `request_timeout_s` (1800), `compaction`
  (on by default), `system_prompt_file`, `environment_file` and
  `session_start`.
* `compaction.estimate` is `"usage"` or `"chars"`. `"usage"` measures with
  the provider-reported sizes; `"chars"` is the pure character estimate.

Environment overrides: `TINYHAND_MODEL`, `TINYHAND_SHELL` (bash runs with `--noprofile --norc`; other shells with `-c`), `TINYHAND_SANDBOX`,
`TINYHAND_NET`.

A project session script is `.tinyhand/session.sh` in a folder, or the file
`session_start` names. It runs only when you trust that folder with
`tinyhand --trust`. Trust covers the script file only — not the other files
it reads from the repository.

Every key with its default, and every environment variable: [SPEC.md §4](SPEC.md#4-configuration-configrs).

## Where to read next

* Prompts and the first user message (every placeholder): [SPEC.md §5–§6](SPEC.md#5-prompts-tinyhandprompts)
* The agent loop, tools, provider requests: [SPEC.md §7–§9](SPEC.md#7-the-agent-loop-agentrs)
* Compaction and overflow recovery: [SPEC.md §10](SPEC.md#10-compaction)
* Session files and folders: [SPEC.md §11](SPEC.md#11-session-files--folders)
* ACP, every method: [SPEC.md §12](SPEC.md#12-acp-frontend-acrs)
* The session-start script: [SPEC.md §13](SPEC.md#13-the-session-start-script)
* The sandbox: [SPEC.md §14](SPEC.md#14-sandbox)
* mcp-cli: [SPEC.md §15](SPEC.md#15-companion-binary-mcp-cli)
* Agent skills: [SPEC.md §16](SPEC.md#16-agent-skills-skillmd)
* Ready-made setups and their benchmarks: [recipes/](recipes/)

## Credits

tinyhand is the harness from Philipp Schmid's talk [I deleted 90% of my harness (And It Got Better)](https://www.youtube.com/watch?v=AnUH-wLTizU) (Google DeepMind, AI Engineer Code Summit 2026): a bash tool, one tool for viewing images, a short prompt and a computer. Its system prompt and the bash tool's texts are adapted from [Freehand](https://github.com/microsoft/FreeHand)'s ([paper](https://arxiv.org/abs/2612.02442)), without Freehand's model-edited context, and its compaction is ported from Freehand's to Rust, with adaptations.
