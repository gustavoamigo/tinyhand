# tinyhand

A Rust workspace: `tinyhand/` is the agent (synchronous, ureq) and `mcp-cli/` the MCP client (tokio, rmcp). Keep async out of `tinyhand`.

## Documents

- `SPEC.md` describes what tinyhand does: the command line, ACP, every config key, the prompts, how the first message is built, the tools, compaction, session files, the sandbox and mcp-cli. Every change in behaviour updates SPEC.md in the same commit. When the code and SPEC.md disagree, say so; don't silently follow either.
- `README.md` is for people using tinyhand: what it is, how to install and start it, the common settings, and links to SPEC.md. It does not repeat SPEC.md.
- `tinyhand/prompts/` holds every text the model sees. Never change a word there, or anything that goes into a request, unless the task asks for that exact change.
- Write SPEC.md and README.md for a reader: short sentences, one fact per sentence; put sets of paths, keys or options in tables or lists; say what a feature does before how it works.

## Working

- Run `cargo test`, `cargo test --features sandbox` and `cargo test -p mcp-cli`; test builds stay free of warnings. Tests never use the network or the real home folder (use a temporary HOME).
- Commit with the repository's configured git identity: never set one, never pass `-c user.*` or `--author`. Never push.
