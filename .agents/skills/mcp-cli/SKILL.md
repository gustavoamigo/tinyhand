---
name: mcp-cli
description: Discover and invoke MCP (Model Context Protocol) server tools on demand from bash. Use when a task needs external tools exposed by an MCP server.
---

# mcp-cli

`mcp-cli` is a standalone CLI (on `$PATH` when installed alongside
`tinyhand`) for talking to MCP servers configured in `mcp_servers.json`
(`$MCP_CONFIG_PATH`, `./mcp_servers.json`, or
`~/.config/mcp/mcp_servers.json`). Both local `stdio` subprocess servers
and remote Streamable HTTP servers are supported. stdio servers are kept
warm by a lazy per-server daemon (Unix socket in `/tmp`, 60s idle
timeout), so chained calls are fast.

## Commands

```bash
mcp-cli                              # list configured servers and their tool names
mcp-cli info <server> <tool>         # tool description + JSON Schema
mcp-cli info <server>/<tool>         # same, slash form
mcp-cli grep <pattern>               # search tool names/descriptions across servers
mcp-cli call <server> <tool> '{"k":"v"}'   # invoke a tool; prints raw text output
echo '{"k":"v"}' | mcp-cli call <server> <tool>   # JSON args from stdin
```

## Typical workflow

1. `mcp-cli` — see what servers exist.
2. `mcp-cli grep <keyword>` — find the right tool without dumping every schema.
3. `mcp-cli info <server> <tool>` — read the input schema.
4. `mcp-cli call <server> <tool> '<json>'` — invoke it; output goes to stdout
   for clean piping into other commands.

Tool results with `isError` exit non-zero and print to stderr.
