//! mcp-cli — LLM-ergonomic CLI for MCP servers (companion to tinyhand).
//!
//! `USAGE` below is the text `--help` prints. This comment summarises the
//! same interface for `cargo doc`; they live together so they do not drift.
//!
//! ```text
//! mcp-cli                              List configured servers and tool names
//! mcp-cli info <server> <tool>         Print tool description and JSON Schema
//! mcp-cli grep <pattern>               Search tool names/descriptions across servers
//! mcp-cli call <server> <tool> [json]  Execute tool (JSON from stdin if omitted)
//! mcp-cli -h, --help                   Print USAGE and exit
//! mcp-cli -V, --version                Print the version and exit
//! mcp-cli __daemon <server>            Internal: lazy stdio daemon (Unix socket)
//! ```
//!
//! stdio servers are amortized behind a per-server background daemon
//! listening on `/tmp/mcp-cli-<hash>.sock` with a 60-second idle timeout.
//! Streamable HTTP servers are also served through the daemon.

const USAGE: &str = r#"mcp-cli — LLM-ergonomic CLI for MCP servers

Usage:
  mcp-cli                              List configured servers and tool names
  mcp-cli info <server> <tool>         Print tool description and JSON Schema
  mcp-cli grep <pattern>               Search tool names/descriptions across servers
  mcp-cli call <server> <tool> [json]  Execute tool (JSON from stdin if omitted)

Options:
  -h, --help                           Print this help and exit
  -V, --version                        Print the version and exit

Environment:
  MCP_CONFIG_PATH                      Config file to read servers from
"#;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::child_process::TokioChildProcess;
use rmcp::transport::streamable_http_client::StreamableHttpClientWorker;
use rmcp::serve_client;
use serde::Deserialize;
use serde_json::{json, Value};

const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const DAEMON_STARTUP_TIMEOUT: Duration = Duration::from_secs(20);

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, serde::Serialize)]
pub struct ServerDef {
    /// stdio transport: command to spawn.
    pub command: Option<String>,
    #[serde(default)]
    pub args: Option<Vec<String>>,
    #[serde(default)]
    pub env: Option<BTreeMap<String, String>>,
    /// Streamable HTTP transport: server URL.
    pub url: Option<String>,
    #[serde(default)]
    pub headers: Option<BTreeMap<String, String>>,
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ServersFile {
    #[serde(default, alias = "mcpServers", alias = "mcp_servers", alias = "servers")]
    pub mcp_servers: BTreeMap<String, ServerDef>,
}

/// Config search order: `$MCP_CONFIG_PATH`, `./mcp_servers.json`,
/// `~/.config/mcp/mcp_servers.json`.
pub fn config_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("MCP_CONFIG_PATH") {
        if !p.is_empty() {
            return Some(PathBuf::from(p));
        }
    }
    let local = PathBuf::from("./mcp_servers.json");
    if local.is_file() {
        return Some(local);
    }
    if let Ok(home) = std::env::var("HOME") {
        let global = Path::new(&home).join(".config/mcp/mcp_servers.json");
        if global.is_file() {
            return Some(global);
        }
    }
    None
}

pub fn load_servers() -> Result<BTreeMap<String, ServerDef>, String> {
    match config_path() {
        None => Ok(BTreeMap::new()),
        Some(path) => {
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            let file: ServersFile = serde_json::from_str(&text)
                .map_err(|e| format!("invalid {}: {e}", path.display()))?;
            Ok(file.mcp_servers)
        }
    }
}

// ---------------------------------------------------------------------------
// Lazy daemon plumbing
// ---------------------------------------------------------------------------

/// FNV-1a 64-bit hash (no dependency needed).
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in bytes {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

#[cfg(unix)]
fn user_id() -> u32 {
    extern "C" {
        fn getuid() -> u32;
    }
    unsafe { getuid() }
}

#[cfg(not(unix))]
fn user_id() -> u32 {
    0
}

/// Socket path for a server. The name hashes the server's *full definition*
/// plus the user id, so two projects defining a server with the same name
/// (but different commands) get separate daemons, an edited config gets a
/// fresh daemon, and one user's socket never collides with another's.
fn socket_path(server: &str, def: &ServerDef) -> PathBuf {
    let canonical = serde_json::to_string(def).unwrap_or_default();
    let mut material = format!("{}\0{}", user_id(), server);
    material.push('\0');
    material.push_str(&canonical);
    let hash = fnv1a(material.as_bytes());
    PathBuf::from(format!("/tmp/mcp-cli-{hash:016x}.sock"))
}

fn daemon_alive(path: &std::path::Path) -> bool {
    UnixStream::connect(path).is_ok()
}

/// Spawn the detached daemon for `server` and wait for its socket.
fn spawn_daemon(server: &str, def: &ServerDef) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = Command::new(exe);
    cmd.args(["__daemon", server])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                // Detach into its own session so it survives the caller.
                libc_setsid();
                Ok(())
            });
        }
    }
    cmd.spawn().map_err(|e| format!("cannot spawn daemon: {e}"))?;
    let path = socket_path(server, def);
    let deadline = std::time::Instant::now() + DAEMON_STARTUP_TIMEOUT;
    while std::time::Instant::now() < deadline {
        if daemon_alive(&path) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(format!("daemon for '{server}' did not come up (socket {})", path.display()))
}

#[cfg(unix)]
unsafe fn libc_setsid() {
    extern "C" {
        fn setsid() -> i32;
    }
    unsafe {
        setsid();
    }
}

/// Send one JSON-line request to the server's daemon, starting it lazily.
fn daemon_request(server: &str, def: &ServerDef, request: Value) -> Result<Value, String> {
    let path = socket_path(server, def);
    if !daemon_alive(&path) {
        spawn_daemon(server, def)?;
    }
    let mut stream = UnixStream::connect(&path)
        .map_err(|e| format!("cannot connect to daemon socket: {e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(120)))
        .map_err(|e| e.to_string())?;
    let mut line = serde_json::to_string(&request).unwrap();
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .map_err(|e| format!("daemon write failed: {e}"))?;
    stream.flush().ok();
    let mut response = String::new();
    BufReader::new(stream)
        .read_line(&mut response)
        .map_err(|e| format!("daemon read failed: {e}"))?;
    let v: Value = serde_json::from_str(&response)
        .map_err(|e| format!("daemon returned garbage: {e}: {response}"))?;
    if let Some(err) = v.get("error") {
        return Err(err.as_str().unwrap_or("daemon error").to_string());
    }
    Ok(v.get("result").cloned().unwrap_or(Value::Null))
}

// ---------------------------------------------------------------------------
// Daemon side: hold the MCP connection, serve JSON-line requests
// ---------------------------------------------------------------------------

async fn connect_server(name: &str, def: &ServerDef) -> Result<RunningService<RoleClient, ()>, String> {
    if let Some(command) = &def.command {
        let mut cmd = tokio::process::Command::new(command);
        if let Some(args) = &def.args {
            cmd.args(args);
        }
        if let Some(env) = &def.env {
            cmd.envs(env);
        }
        let transport = TokioChildProcess::new(cmd)
            .map_err(|e| format!("cannot spawn '{}': {e}", command))?;
        serve_client((), transport)
            .await
            .map_err(|e| format!("MCP handshake with '{name}' failed: {e}"))
    } else if let Some(url) = &def.url {
        let mut config =
            <StreamableHttpClientWorker<reqwest::Client> as Default>::default().config;
        config.uri = url.as_str().into();
        if let Some(headers) = &def.headers {
            for (k, v) in headers {
                if let (Ok(name), Ok(val)) = (
                    k.parse::<http_common::HeaderName>(),
                    v.parse::<http_common::HeaderValue>(),
                ) {
                    config.custom_headers.insert(name, val);
                }
            }
        }
        let worker = StreamableHttpClientWorker::new(reqwest::Client::new(), config);
        serve_client((), worker)
            .await
            .map_err(|e| format!("MCP handshake with '{name}' ({url}) failed: {e}"))
    } else {
        Err(format!("server '{name}' has neither command nor url"))
    }
}

// Minimal header types to avoid a direct http dep: rmcp's config uses
// http::HeaderName/HeaderValue re-exported through reqwest.
#[allow(non_camel_case_types)]
mod http_common {
    pub use reqwest::header::{HeaderName, HeaderValue};
}

async fn daemon_handle(
    service: &RunningService<RoleClient, ()>,
    request: Value,
) -> Value {
    let method = request["method"].as_str().unwrap_or("");
    match method {
        "list" => match service.list_all_tools().await {
            Ok(tools) => json!({
                "tools": tools.iter().map(|t| json!({
                    "name": t.name,
                    "description": t.description.clone().unwrap_or_default(),
                })).collect::<Vec<_>>()
            }),
            Err(e) => json!({ "error": format!("tools/list failed: {e}") }),
        },
        "info" => {
            let want = request["tool"].as_str().unwrap_or("");
            match service.list_all_tools().await {
                Ok(tools) => match tools.iter().find(|t| t.name == want) {
                    Some(t) => json!({
                        "name": t.name,
                        "description": t.description.clone().unwrap_or_default(),
                        "inputSchema": t.input_schema,
                    }),
                    None => json!({ "error": format!("unknown tool '{want}'") }),
                },
                Err(e) => json!({ "error": format!("tools/list failed: {e}") }),
            }
        }
        "call" => {
            let want = request["tool"].as_str().unwrap_or("");
            let arguments: Option<serde_json::Map<String, Value>> =
                serde_json::from_value(request["arguments"].clone()).ok();
            let mut params = rmcp::model::CallToolRequestParams::new(want.to_string());
            if let Some(args) = arguments {
                params = params.with_arguments(args);
            }
            match service.call_tool(params).await {
                Ok(result) => {
                    let text = extract_text(&result);
                    json!({ "text": text, "isError": result.is_error.unwrap_or(false) })
                }
                Err(e) => json!({ "error": format!("tools/call failed: {e}") }),
            }
        }
        other => json!({ "error": format!("unknown daemon method '{other}'") }),
    }
}

/// Unwrap `content[].text` blocks into a single string.
fn extract_text(result: &CallToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn daemon_main(server: &str) -> ! {
    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("mcp-cli daemon: {e}");
            std::process::exit(1);
        }
    };
    let code = rt.block_on(async move {
        let servers = match load_servers() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("mcp-cli daemon: {e}");
                std::process::exit(1);
            }
        };
        let def = match servers.get(server) {
            Some(d) => d,
            None => {
                eprintln!("mcp-cli daemon: unknown server '{server}'");
                std::process::exit(1);
            }
        };
        let service = match connect_server(server, def).await {
            Ok(s) => s,
            Err(e) => {
                eprintln!("mcp-cli daemon: {e}");
                std::process::exit(1);
            }
        };
        let path = socket_path(server, def);
        let _ = std::fs::remove_file(&path);
        let listener = match UnixListener::bind(&path) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("mcp-cli daemon: cannot bind {}: {e}", path.display());
                std::process::exit(1);
            }
        };
        // Owner-only: no other user on the machine may connect.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        let (tx, rx) = mpsc::channel::<(UnixStream, Value)>();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let stream = match stream {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                let mut line = String::new();
                if BufReader::new(&stream).read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let request: Value = match serde_json::from_str(&line) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if tx.send((stream, request)).is_err() {
                    break;
                }
            }
        });
        // Idle-timeout loop: exits after IDLE_TIMEOUT without requests.
        loop {
            let (mut stream, request) = match rx.recv_timeout(IDLE_TIMEOUT) {
                Ok(pair) => pair,
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            if request["method"].as_str() == Some("shutdown") {
                let _ = stream.write_all(b"{\"result\":null}\n");
                break;
            }
            let response = daemon_handle(&service, request).await;
            // Wrap in the JSON-line envelope the client expects.
            let envelope = if let Some(err) = response.get("error") {
                json!({ "error": err })
            } else {
                json!({ "result": response })
            };
            let mut line = serde_json::to_string(&envelope).unwrap_or_else(|_| "{}".into());
            line.push('\n');
            let _ = stream.write_all(line.as_bytes());
            let _ = stream.flush();
        }
        let _ = std::fs::remove_file(&path);
        Ok::<(), String>(())
    });
    match code {
        Ok(()) => std::process::exit(0),
        Err(e) => {
            eprintln!("mcp-cli daemon: {e}");
            std::process::exit(1);
        }
    }
}

// ---------------------------------------------------------------------------
// CLI surface
// ---------------------------------------------------------------------------

/// Split `<server>/<tool>` or `<server> <tool>` into its parts.
pub fn parse_target(args: &[String]) -> Result<(String, String), String> {
    match args.len() {
        2 => Ok((args[0].clone(), args[1].clone())),
        1 => match args[0].split_once('/') {
            Some((s, t)) if !s.is_empty() && !t.is_empty() => {
                Ok((s.to_string(), t.to_string()))
            }
            _ => Err("expected <server> <tool> or <server>/<tool>".into()),
        },
        _ => Err("expected <server> <tool> or <server>/<tool>".into()),
    }
}

/// Self-correcting error for unknown subcommands.
pub fn unknown_subcommand_hint(word: &str) -> String {
    match word {
        "run" | "exec" | "invoke" => format!(
            "unknown subcommand '{word}'; did you mean 'call'? usage: mcp-cli call <server> <tool> [json]"
        ),
        "list" | "ls" => format!(
            "unknown subcommand '{word}'; list servers and tools by running `mcp-cli` with no subcommand"
        ),
        "search" | "find" => format!(
            "unknown subcommand '{word}'; did you mean 'grep'? usage: mcp-cli grep <pattern>"
        ),
        other => format!(
            "unknown subcommand '{other}'; valid subcommands: (none) to list, info, grep, call"
        ),
    }
}

fn list_tools(server: &str, def: &ServerDef) -> Result<Vec<Value>, String> {
    let result = daemon_request(server, def, json!({ "method": "list" }))?;
    Ok(result["tools"].as_array().cloned().unwrap_or_default())
}

fn cmd_list(servers: &BTreeMap<String, ServerDef>) -> i32 {
    if servers.is_empty() {
        println!("no MCP servers configured");
        println!("create ./mcp_servers.json, e.g.:");
        println!("  {{ \"mcpServers\": {{ \"demo\": {{ \"command\": \"demo-mcp-server\" }} }} }}");
        return 0;
    }
    let mut failed = 0;
    for (name, def) in servers {
        match list_tools(name, def) {
            Ok(tools) => {
                let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
                println!("{name}: {}", names.join(", "));
            }
            Err(e) => {
                println!("{name}: ERROR {e}");
                failed += 1;
            }
        }
    }
    if failed > 0 {
        1
    } else {
        0
    }
}

fn cmd_info(servers: &BTreeMap<String, ServerDef>, args: &[String]) -> i32 {
    let (server, tool) = match parse_target(args) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("mcp-cli: {e}");
            return 2;
        }
    };
    if !servers.contains_key(&server) {
        eprintln!("mcp-cli: unknown server '{server}'");
        return 2;
    }
    match daemon_request(&server, &servers[&server], json!({ "method": "info", "tool": tool })) {
        Ok(info) => {
            println!("# {server}/{tool}");
            if let Some(d) = info["description"].as_str() {
                if !d.is_empty() {
                    println!("{d}");
                }
            }
            println!("\n{}", serde_json::to_string_pretty(&info["inputSchema"]).unwrap());
            0
        }
        Err(e) => {
            eprintln!("mcp-cli: {e}");
            1
        }
    }
}

fn cmd_grep(servers: &BTreeMap<String, ServerDef>, pattern: &str) -> i32 {
    let needle = pattern.to_lowercase();
    let mut hits = 0;
    for (name, def) in servers {
        if let Ok(tools) = list_tools(name, def) {
            for t in &tools {
                let tname = t["name"].as_str().unwrap_or("");
                let desc = t["description"].as_str().unwrap_or("");
                if tname.to_lowercase().contains(&needle) || desc.to_lowercase().contains(&needle) {
                    println!("{name} {tname} - {desc}");
                    hits += 1;
                }
            }
        }
    }
    if hits == 0 {
        println!("no tools matching '{pattern}'");
    }
    0
}

fn cmd_call(servers: &BTreeMap<String, ServerDef>, args: &[String]) -> i32 {
    if args.is_empty() {
        eprintln!("mcp-cli: expected <server> <tool> [json]");
        return 2;
    }
    // Accept `<server> <tool> [json]`, `<server>/<tool> [json]`, and
    // `<server>/<tool>` (JSON then comes from stdin).
    let (server, tool, json_arg): (String, String, Option<String>) = match args.len() {
        1 => match args[0].split_once('/') {
            Some((s, t)) if !s.is_empty() && !t.is_empty() => {
                (s.to_string(), t.to_string(), None)
            }
            _ => {
                eprintln!("mcp-cli: expected <server> <tool> [json] or <server>/<tool> [json]");
                return 2;
            }
        },
        2 if args[0].contains('/') => match args[0].split_once('/') {
            Some((s, t)) if !s.is_empty() && !t.is_empty() => {
                (s.to_string(), t.to_string(), Some(args[1].clone()))
            }
            _ => {
                eprintln!("mcp-cli: invalid <server>/<tool> target");
                return 2;
            }
        },
        n if n >= 2 => (args[0].clone(), args[1].clone(), args.get(2).cloned()),
        _ => unreachable!(),
    };
    if !servers.contains_key(&server) {
        eprintln!("mcp-cli: unknown server '{server}'");
        return 2;
    }
    let arguments: Value = if let Some(raw) = json_arg {
        match serde_json::from_str::<Value>(&raw) {
            Ok(v) if v.is_object() => v,
            Ok(_) => {
                eprintln!("mcp-cli: tool arguments must be a JSON object");
                return 2;
            }
            Err(e) => {
                eprintln!("mcp-cli: invalid JSON argument: {e}");
                return 2;
            }
        }
    } else {
        // Read JSON from stdin when omitted.
        let mut text = String::new();
        let _ = std::io::stdin().read_to_string(&mut text);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            json!({})
        } else {
            match serde_json::from_str::<Value>(trimmed) {
                Ok(v) if v.is_object() => v,
                Ok(_) => {
                    eprintln!("mcp-cli: tool arguments must be a JSON object");
                    return 2;
                }
                Err(e) => {
                    eprintln!("mcp-cli: invalid JSON on stdin: {e}");
                    return 2;
                }
            }
        }
    };
    match daemon_request(
        &server,
        &servers[&server],
        json!({ "method": "call", "tool": tool, "arguments": arguments }),
    ) {
        Ok(result) => {
            // Unwrap content[].text and print raw for clean shell piping.
            print!("{}", result["text"].as_str().unwrap_or(""));
            if result["isError"].as_bool().unwrap_or(false) {
                return 1;
            }
            0
        }
        Err(e) => {
            eprintln!("mcp-cli: {e}");
            1
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("__daemon") {
        let server = args.get(1).cloned().unwrap_or_default();
        daemon_main(&server);
    }

    // -h/--help and -V/--version print and exit before any config is
    // loaded. __daemon is matched above, so it is never affected.
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{USAGE}");
        return;
    }
    if args.iter().any(|a| a == "-V" || a == "--version") {
        println!("mcp-cli {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    let servers = match load_servers() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("mcp-cli: {e}");
            std::process::exit(1);
        }
    };

    let code = match args.first().map(String::as_str) {
        None => cmd_list(&servers),
        Some("info") => cmd_info(&servers, &args[1..]),
        Some("grep") => {
            if args.len() < 2 {
                eprintln!("mcp-cli: expected a pattern: mcp-cli grep <pattern>");
                2
            } else {
                cmd_grep(&servers, &args[1])
            }
        }
        Some("call") => cmd_call(&servers, &args[1..]),
        Some(other) => {
            eprintln!("mcp-cli: {}", unknown_subcommand_hint(other));
            2
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_server_defs() {
        let v: ServersFile = serde_json::from_str(
            r#"{ "mcpServers": {
                 "local": { "command": "npx", "args": ["-y","demo"], "env": { "K": "V" } },
                 "remote": { "url": "https://example.com/mcp", "headers": { "Authorization": "Bearer x" } }
            } }"#,
        )
        .unwrap();
        assert_eq!(v.mcp_servers.len(), 2);
        assert_eq!(v.mcp_servers["local"].command.as_deref(), Some("npx"));
        assert_eq!(v.mcp_servers["remote"].url.as_deref(), Some("https://example.com/mcp"));
    }

    fn def(command: &str) -> ServerDef {
        serde_json::from_value(serde_json::json!({ "command": command })).unwrap()
    }

    #[test]
    fn socket_paths_are_stable_and_distinct() {
        let d = def("server-a");
        let a = socket_path("alpha", &d);
        let b = socket_path("beta", &d);
        assert_ne!(a, b);
        assert_eq!(a, socket_path("alpha", &d));
        assert!(a.to_string_lossy().starts_with("/tmp/mcp-cli-"));
    }

    #[test]
    fn socket_path_depends_on_full_server_definition() {
        // Same server name, different commands => different daemons, so two
        // projects can each define their own "github" server.
        let g1 = def("github-mcp-v1");
        let g2 = def("github-mcp-v2");
        assert_ne!(socket_path("github", &g1), socket_path("github", &g2));
        // Same name and command => same socket.
        assert_eq!(socket_path("github", &g1), socket_path("github", &def("github-mcp-v1")));
        // Different args also change the socket.
        let g3: ServerDef =
            serde_json::from_value(serde_json::json!({ "command": "github-mcp-v1", "args": ["--x"] })).unwrap();
        assert_ne!(socket_path("github", &g1), socket_path("github", &g3));
    }

    #[test]
    fn target_parsing_accepts_both_forms() {
        let two = vec!["srv".to_string(), "tool".to_string()];
        assert_eq!(parse_target(&two).unwrap(), ("srv".into(), "tool".into()));
        let one = vec!["srv/tool".to_string()];
        assert_eq!(parse_target(&one).unwrap(), ("srv".into(), "tool".into()));
        assert!(parse_target(&vec!["srv".to_string()]).is_err());
        assert!(parse_target(&vec!["/tool".to_string()]).is_err());
    }

    #[test]
    fn unknown_subcommands_self_correct() {
        assert!(unknown_subcommand_hint("run").contains("'call'"));
        assert!(unknown_subcommand_hint("list").contains("no subcommand"));
        assert!(unknown_subcommand_hint("search").contains("'grep'"));
        assert!(unknown_subcommand_hint("frobnicate").contains("info, grep, call"));
    }

    #[test]
    fn extracts_text_from_content_blocks() {
        let result: CallToolResult = serde_json::from_value(json!({
            "content": [
                { "type": "text", "text": "hello " },
                { "type": "image", "data": "x", "mimeType": "image/png" },
                { "type": "text", "text": "world" }
            ],
            "isError": false
        }))
        .unwrap();
        assert_eq!(extract_text(&result), "hello world");
    }
}
