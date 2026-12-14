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
fn call_accepts_slash_form_with_json_argument() {
    // `<server>/<tool> [json]` must not parse the JSON as the tool name.
    let env = Env::new("slashjson");
    let out = env.run(&["call", "demo/add", r#"{"a": 40, "b": 2}"#], None);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "42");

    // And the plain two-argument form still works.
    let out = env.run(&["call", "demo", "add", r#"{"a": 1, "b": 2}"#], None);
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "3");
}

#[test]
fn invalid_or_non_object_json_arguments_are_errors() {
    let env = Env::new("badjson");
    // Invalid JSON as argument: error, not a silent {"value": null}.
    let out = env.run(&["call", "demo", "add", "not-json"], None);
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("invalid JSON"), "{err}");
    assert!(out.stdout.is_empty());

    // Non-object JSON: also an error (no {"value": ...} wrapping).
    let out = env.run(&["call", "demo", "add", "[1,2]"], None);
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("JSON object"), "{err}");

    // Same rules for JSON on stdin.
    let out = env.run(&["call", "demo", "echo"], Some("[3]"));
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("JSON object"));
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
fn daemon_socket_is_owner_only() {
    // Item 16: the socket must be created with owner-only permissions.
    // Use a unique server name so a *fresh* daemon (and socket) is spawned
    // by this test rather than reusing a stale one.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("mcpcli-perm-{nanos}"));
    std::fs::create_dir_all(&dir).unwrap();
    let config = dir.join("mcp_servers.json");
    std::fs::write(
        &config,
        format!(
            r#"{{ "mcpServers": {{ "permcheck{nanos}": {{ "command": "python3", "args": ["{}"] }} }} }}"#,
            mock_server()
        ),
    )
    .unwrap();
    let out = Command::new(mcp_cli_bin())
        .args(["call", &format!("permcheck{nanos}"), "add", r#"{"a": 0, "b": 1}"#])
        .current_dir(&dir)
        .env("MCP_CONFIG_PATH", &config)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Find the socket created for this run: newest mcp-cli-*.sock.
        let mut candidates: Vec<_> = std::fs::read_dir("/tmp")
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                name.starts_with("mcp-cli-") && name.ends_with(".sock")
            })
            .filter_map(|e| {
                let m = e.metadata().ok()?;
                Some((m.modified().ok()?, e.path()))
            })
            .collect();
        candidates.sort();
        let (_, path) = candidates.last().expect("a daemon socket should exist");
        let mode = std::fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "socket {} has mode {:o}, expected 0600",
            path.display(),
            mode & 0o777
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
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

#[test]
fn help_and_version_flags_print_and_exit_zero() {
    // --help/-h print the usage and -V/--version print the version. Both exit
    // 0 before any config is loaded, so they need no server and no config.
    for flag in ["--help", "-h"] {
        let out = Command::new(mcp_cli_bin())
            .arg(flag)
            .env_remove("MCP_CONFIG_PATH")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("Usage"), "{flag}: {stdout}");
        // Its own commands are listed; the internal daemon is not.
        for cmd in ["mcp-cli info", "mcp-cli grep", "mcp-cli call"] {
            assert!(stdout.contains(cmd), "{flag} usage missing {cmd}: {stdout}");
        }
        assert!(!stdout.contains("__daemon"), "{flag} usage lists __daemon: {stdout}");
    }
    let expected = format!("mcp-cli {}", env!("CARGO_PKG_VERSION"));
    for flag in ["--version", "-V"] {
        let out = Command::new(mcp_cli_bin())
            .arg(flag)
            .env_remove("MCP_CONFIG_PATH")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), expected, "{flag}");
    }
}
