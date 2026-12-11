//! mcp-cli against a mock Streamable HTTP MCP server.

use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn mcp_cli_bin() -> &'static str {
    env!("CARGO_BIN_EXE_mcp-cli")
}

struct HttpMock {
    child: Child,
    dir: std::path::PathBuf,
    #[allow(dead_code)] // kept for readability; the port is baked into the config URL
    port: u16,
}

impl HttpMock {
    fn start() -> HttpMock {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let port = (10_000 + (nanos % 20_000) as u16) as u16;
        let dir = std::env::temp_dir().join(format!("mcpcli-http-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("mcp_servers.json");
        std::fs::write(
            &config,
            format!(
                r#"{{ "mcpServers": {{ "remote": {{ "url": "http://127.0.0.1:{port}/mcp" }} }} }}"#
            ),
        )
        .unwrap();
        let child = Command::new("python3")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/mock_mcp_http.py"))
            .arg(port.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        // Wait for the port to come up.
        for _ in 0..100 {
            if std::net::TcpStream::connect_timeout(
                &format!("127.0.0.1:{port}").parse().unwrap(),
                Duration::from_millis(100),
            )
            .is_ok()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        HttpMock { child, dir, port }
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        Command::new(mcp_cli_bin())
            .args(args)
            .current_dir(&self.dir)
            .env("MCP_CONFIG_PATH", self.dir.join("mcp_servers.json"))
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
}

impl Drop for HttpMock {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn http_server_tools_are_listed_called_and_grepped() {
    let mock = HttpMock::start();
    let out = mock.run(&[]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("remote:") && stdout.contains("http_ping"), "{stdout}");

    let out = mock.run(&["info", "remote/http_ping"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("Return pong over HTTP"));

    let out = mock.run(&["grep", "pong"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("remote http_ping"));

    let out = mock.run(&["call", "remote", "http_ping", "{}"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "pong");
}
