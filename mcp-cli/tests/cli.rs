//! mcp-cli integration tests against a mock MCP stdio server.

use std::io::Write;
use std::process::{Command, Stdio};

fn mcp_cli_bin() -> &'static str {
    env!("CARGO_BIN_EXE_mcp-cli")
}

fn mock_server() -> &'static str {
    concat!(env!("CARGO_MANIFEST_DIR"), "/tests/mock_mcp_server.py")
}

struct Env {
    dir: std::path::PathBuf,
}

impl Env {
    fn new(tag: &str) -> Env {
        let dir = std::env::temp_dir().join(format!("mcpcli-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("mcp_servers.json");
        std::fs::write(
            &config,
            format!(
                r#"{{ "mcpServers": {{ "demo": {{ "command": "python3", "args": ["{}"] }} }} }}"#,
                mock_server()
            ),
        )
        .unwrap();
        Env { dir }
    }

    fn run(&self, args: &[&str], stdin_data: Option<&str>) -> std::process::Output {
        let mut cmd = Command::new(mcp_cli_bin());
        cmd.args(args)
            .current_dir(&self.dir)
            .env("MCP_CONFIG_PATH", self.dir.join("mcp_servers.json"));
        if let Some(data) = stdin_data {
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = cmd.spawn().unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(data.as_bytes())
                .unwrap();
            // stdin dropped above => child sees EOF; now wait safely.
            child.wait_with_output().unwrap()
        } else {
            cmd.stdin(Stdio::null()).output().unwrap()
        }
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn bare_invocation_lists_servers_and_tools() {
    let env = Env::new("list");
    let out = env.run(&[], None);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("demo:"), "{stdout}");
    assert!(stdout.contains("add") && stdout.contains("echo"), "{stdout}");
}

#[test]
fn info_prints_description_and_schema() {
    let env = Env::new("info");
    let out = env.run(&["info", "demo", "add"], None);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Add two numbers"), "{stdout}");
    assert!(stdout.contains("\"inputSchema\"") || stdout.contains("\"properties\""), "{stdout}");
    assert!(stdout.contains("\"a\"") && stdout.contains("\"b\""), "{stdout}");

    // <server>/<tool> form works too.
    let out2 = env.run(&["info", "demo/echo"], None);
    assert!(out2.status.success());
    assert!(String::from_utf8_lossy(&out2.stdout).contains("Echo the message back"));
}

#[test]
fn grep_searches_names_and_descriptions() {
    let env = Env::new("grep");
    let out = env.run(&["grep", "ADD"], None);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("demo add - Add two numbers"), "{stdout}");

    let out2 = env.run(&["grep", "message back"], None);
    assert!(String::from_utf8_lossy(&out2.stdout).contains("demo echo"));

    let out3 = env.run(&["grep", "zzz-nothing"], None);
    assert!(String::from_utf8_lossy(&out3.stdout).contains("no tools matching"));
}

#[test]
fn call_prints_raw_text_and_reads_stdin_json() {
    let env = Env::new("call");
    let out = env.run(&["call", "demo", "add", r#"{"a": 20, "b": 22}"#], None);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "42");

    // JSON from stdin when the argument is omitted.
    let out2 = env.run(&["call", "demo/echo"], Some(r#"{"message": "piped"}"#));
    assert!(
        out2.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out2.stdout).trim(), "piped");
}

#[test]
fn stdio_daemon_socket_is_reused_across_calls() {
    let env = Env::new("daemon");
    // First call spawns the lazy daemon.
    let out = env.run(&["call", "demo", "add", r#"{"a": 1, "b": 1}"#], None);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "2");

    // The per-server Unix domain socket must exist under /tmp.
    let sockets: Vec<_> = std::fs::read_dir("/tmp")
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name().to_string_lossy().starts_with("mcp-cli-")
                && e.file_name().to_string_lossy().ends_with(".sock")
        })
        .collect();
    assert!(!sockets.is_empty(), "no daemon socket found in /tmp");

    // Second call reuses the warm daemon (same result, no respawn).
    let out2 = env.run(&["call", "demo", "add", r#"{"a": 5, "b": 6}"#], None);
    assert_eq!(String::from_utf8_lossy(&out2.stdout).trim(), "11");
}

#[test]
fn unknown_subcommands_emit_self_correcting_errors() {
    let env = Env::new("unknown");
    let out = env.run(&["run", "demo", "add"], None);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("'call'"));

    let out = env.run(&["list"], None);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("no subcommand"));

    let out = env.run(&["search", "add"], None);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("'grep'"));
}

#[test]
fn unknown_server_is_reported() {
    let env = Env::new("nosuch");
    let out = env.run(&["call", "ghost", "tool"], None);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown server 'ghost'"));
}
