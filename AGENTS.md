# tinyhand

A Rust workspace: `tinyhand/` is the agent (synchronous, ureq) and `mcp-cli/` the MCP client (tokio, rmcp). Keep async out of `tinyhand`.

## Documents

- `SPEC.md` describes what tinyhand does: the command line, ACP, every config key, the prompts, how the first message is built, the tools, compaction, session files, the sandbox and mcp-cli. Every change in behaviour updates SPEC.md in the same commit. When the code and SPEC.md disagree, say so; don't silently follow either.
- `README.md` is for people using tinyhand: what it is, how to install and start it, the common settings, and links to SPEC.md. It does not repeat SPEC.md.
- `tinyhand/prompts/` holds every text the model sees. Never change a word there, or anything that goes into a request, unless the task asks for that exact change.
- Write SPEC.md and README.md for a reader: short sentences, one fact per sentence; put sets of paths, keys or options in tables or lists; say what a feature does before how it works.

## Working

- Run `cargo test`, `cargo test --no-default-features` and `cargo test -p mcp-cli`; test builds stay free of warnings. Tests never use the network or the real home folder (use a temporary HOME).
- Commit with the repository's configured git identity: never set one, never pass `-c user.*` or `--author`. Never push.

## Benchmarks

A benchmark checks tinyhand; it is not a target. Its purpose is to find faults in the harness, not to raise a score.

- Trace every failure to its cause before changing anything. A fault in the model's own solution is not patched in tinyhand: no prompt text, special case or check to band-aid it. Only a harness fault (a tool, a request, compaction, the sandbox, a crash) is fixed, and the fix must make sense outside the benchmark. The one exception is the bar the system prompt sets for every task, such as the accuracy expected and what "done" means: it may change, in general terms that fit any task, never naming a task, a domain or a specific mistake.
- Never change the core to win one benchmark or task. Benchmark-specific plumbing, such as where a task expects its output, goes in a recipe.
- A gain counts only when it holds on tasks the change was never tuned on, on a second benchmark, and beyond noise: one task in a few dozen trials is noise.
