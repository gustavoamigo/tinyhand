# Recipes

A recipe is a tinyhand setup kept outside the core: a config, the files it
names (prompts, a session-start script), any launcher, and how it performed.
Run one with `tinyhand --config recipes/<name>/config.json`; paths inside a
config resolve against its own folder. A recipe that only uses your default
config has no config of its own. A recipe's config layers on your
private config (`~/.config/tinyhand/config.json`), which is loaded first as
the base. Each recipe's README says whether it relies on the private config
for a model or a key, or carries everything itself.

## Before you start

Every recipe needs tinyhand built and a model configured.

1. Install tinyhand with a Rust toolchain. It goes to `~/.cargo/bin`, which
   a Rust install puts on your `PATH`:

   ```bash
   cargo install --git https://github.com/gustavoamigo/tinyhand tinyhand
   ```

   Add `--features sandbox` for the sandbox recipe.

2. Configure a model in `~/.config/tinyhand/config.json`. This is your
   private config: it holds your providers, models and keys, and every recipe
   layers on it. For example, one hosted and one local model:

   ```json
   {
     "default_model": "sonnet",
     "providers": {
       "anthropic": {"wire": "anthropic", "url": "https://api.anthropic.com/v1/messages", "api_key_env": "ANTHROPIC_API_KEY"},
       "local": {"wire": "openai", "url": "http://127.0.0.1:8080/v1/chat/completions"}
     },
     "models": {
       "sonnet": {"provider": "anthropic", "id": "claude-sonnet-4-6"},
       "local": {"provider": "local", "id": "<the id your server reports>", "context_window": 131072}
     }
   }
   ```

   A key can also sit in the file as `"api_key"`; tinyhand then requires
   `chmod 600` on it. [SPEC.md §4](../SPEC.md#4-configuration-configrs) lists
   every setting.

3. Check it: `tinyhand "say hello"`.

4. tinyhand keeps its sessions in the project's `.tinyhand/sessions/`. Add
   `.tinyhand/` to the project's `.gitignore` so they stay out of commits.

Recipes use only what [SPEC.md](../SPEC.md) documents. The core never reads
this folder. When a recipe needs something the core lacks, that is a core
change of its own.

| Recipe | What it is | Benchmark |
|---|---|---|
| [freehand-parity](freehand-parity/) | Freehand's measured first message, for comparing with Freehand | 20/24 (30008ea), 21/24 (a5ce58c) |
| [sandbox](sandbox/) | the command sandbox with git under your identity, and the overlay: a copy-on-write view of the repository whose commits come out as a branch | none |
| [t3-acp](t3-acp/) | tinyhand as an ACP agent in T3 Code | none |
| [toad](toad/) | tinyhand in Toad, a terminal UI for ACP agents | none |

Each recipe's README says what it is for, how to run it, and its results.
Benchmark results go in `<recipe>/bench/results.jsonl`, one run per line,
with the tinyhand commit they ran against.
