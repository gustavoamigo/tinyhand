//! The session-start script: which script runs, when, and what it can do —
//! for the CLI and for ACP sessions. Every test points `$HOME` at a
//! temporary directory and clears `$MCP_CONFIG_PATH` unless it sets it, so
//! the real ones are never read.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use common::{bash_response, text_response, write_config};
use serde_json::{json, Value};

fn tinyhand_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tinyhand")
}

fn tmpdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("th-sstart-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_cli(cwd: &Path, config: &Path, home: &Path, args: &[&str]) -> std::process::Output {
    Command::new(tinyhand_bin())
        .args(args)
        .current_dir(cwd)
        .env("TINYHAND_CONFIG", config)
        .env("HOME", home)
        .env_remove("TINYHAND_MODEL")
        .env_remove("MCP_CONFIG_PATH")
        .output()
        .unwrap()
}

fn session_file(dir: &Path) -> PathBuf {
    std::fs::read_dir(dir.join(".tinyhand/sessions"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().map(|x| x == "jsonl").unwrap_or(false))
        .expect("no session file")
}

fn first_user_message(mock: &common::MockProvider) -> String {
    let reqs = mock.requests();
    assert!(!reqs.is_empty(), "no provider request was made");
    reqs[0]["messages"][1]["content"].as_str().unwrap().to_string()
}

#[test]
fn cli_no_script_leaves_the_first_message_and_session_untouched() {
    let dir = tmpdir("none");
    let home = tmpdir("none-home");
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    let config = write_config(&dir, &mock.config_json());
    let out = run_cli(&dir, &config, &home, &["hello"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let first = first_user_message(&mock);
    assert!(first.starts_with("<context>\n<environment>\ncwd: "), "{first}");
    assert!(first.ends_with("</context>\n\nhello\n"), "{first}");
    assert!(!first.contains("mcp:"), "{first}");
    // No session start happened: no session.env was created.
    assert!(!session_file(&dir).with_extension("").join("session.env").exists());
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn cli_script_stdout_reaches_the_first_message() {
    let dir = tmpdir("text");
    let home = tmpdir("text-home");
    std::fs::write(dir.join("session.sh"), "#!/bin/bash\necho 'script says hello'\n").unwrap();
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    let mut cfg = mock.config_json();
    cfg["session_start"] = json!("session.sh");
    let config = write_config(&dir, &cfg);
    let out = run_cli(&dir, &config, &home, &["hello"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let first = first_user_message(&mock);
    // The text is verbatim, between the instructions and </context>.
    assert!(first.contains("</environment>\nscript says hello\n</context>"), "{first}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn cli_session_env_reaches_commands_and_turns_on_the_mcp_line() {
    let dir = tmpdir("env");
    let home = tmpdir("env-home");
    std::fs::write(
        dir.join("session.sh"),
        "#!/bin/bash\necho \"SESSION_VAR=hello-from-session\" >> \"$TINYHAND_ENV_FILE\"\necho \"MCP_CONFIG_PATH=/nonexistent/mcp.json\" >> \"$TINYHAND_ENV_FILE\"\n",
    )
    .unwrap();
    let mock = common::MockProvider::start(vec![
        bash_response("c1", "env | sort"),
        text_response("done"),
    ]);
    let mut cfg = mock.config_json();
    cfg["session_start"] = json!("session.sh");
    let config = write_config(&dir, &cfg);
    let out = run_cli(&dir, &config, &home, &["go"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    // MCP_CONFIG_PATH from session.env turns the mcp line on.
    let first = first_user_message(&mock);
    assert!(first.contains("mcp: run `mcp-cli` to list MCP servers and tools; `mcp-cli info|grep|call`"), "{first}");
    // The variable reaches the bash tool; the script's own variables do not.
    let msgs = common::read_jsonl(&session_file(&dir));
    let tool = msgs.iter().find(|m| m["role"] == "tool").expect("tool message");
    let content = tool["content"].as_str().unwrap();
    assert!(content.contains("SESSION_VAR=hello-from-session"), "{content}");
    for var in [
        "TINYHAND_CWD",
        "TINYHAND_SESSION_DIR",
        "TINYHAND_MODE",
        "TINYHAND_CLIENT",
        "TINYHAND_MCP_SERVERS",
        "TINYHAND_ENV_FILE",
        "TINYHAND_MODEL",
    ] {
        assert!(!content.contains(var), "{var} reached the command environment: {content}");
    }
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn cli_resume_reapplies_session_env_without_running_the_script_again() {
    let dir = tmpdir("resume");
    let home = tmpdir("resume-home");
    std::fs::write(
        dir.join("session.sh"),
        "#!/bin/bash\necho run >> \"$TINYHAND_SESSION_DIR/script-runs\"\necho \"RESUME_VAR=kept\" >> \"$TINYHAND_ENV_FILE\"\n",
    )
    .unwrap();
    let mock = common::MockProvider::start(vec![
        bash_response("c1", "echo $RESUME_VAR"),
        text_response("first"),
        bash_response("c1", "echo $RESUME_VAR"),
        text_response("second"),
    ]);
    let mut cfg = mock.config_json();
    cfg["session_start"] = json!("session.sh");
    let config = write_config(&dir, &cfg);
    let out = run_cli(&dir, &config, &home, &["first task"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let session = session_file(&dir);
    let out2 = run_cli(&dir, &config, &home, &["--session", session.to_str().unwrap(), "again"]);
    assert!(out2.status.success(), "{}", String::from_utf8_lossy(&out2.stderr));
    // The script ran exactly once, at the first session start.
    let runs = std::fs::read_to_string(session.with_extension("").join("script-runs")).unwrap();
    assert_eq!(runs.lines().count(), 1, "{runs}");
    // The resumed session keeps the variable: both runs' tool results carry it.
    let msgs = common::read_jsonl(&session);
    let tool_contents: Vec<String> = msgs
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(tool_contents.len(), 2);
    assert!(tool_contents[0].contains("kept"), "{}", tool_contents[0]);
    assert!(tool_contents[1].contains("kept"), "{}", tool_contents[1]);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn cli_script_failure_fails_the_session_start() {
    let dir = tmpdir("fail");
    let home = tmpdir("fail-home");
    std::fs::write(dir.join("session.sh"), "#!/bin/bash\necho 'script boom' >&2\nexit 4\n").unwrap();
    let mock = common::MockProvider::start(vec![]);
    let mut cfg = mock.config_json();
    cfg["session_start"] = json!("session.sh");
    let config = write_config(&dir, &cfg);
    let out = run_cli(&dir, &config, &home, &["hello"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(&dir.join("session.sh").display().to_string()), "{stderr}");
    assert!(stderr.contains("script boom"), "{stderr}");
    // The session did not start: no transcript was written (the session
    // dir exists — it is created before the script runs).
    let any_jsonl = std::fs::read_dir(dir.join(".tinyhand/sessions"))
        .map(|rd| rd.flatten().any(|e| e.path().extension().map(|x| x == "jsonl").unwrap_or(false)))
        .unwrap_or(false);
    assert!(!any_jsonl, "the session did not start");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn cli_project_config_session_start_names_an_untrusted_project_script_which_is_skipped() {
    let dir = tmpdir("projcfg");
    let home = tmpdir("projcfg-home");
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    std::fs::create_dir_all(dir.join(".tinyhand")).unwrap();
    let mut cfg = mock.config_json();
    cfg["session_start"] = json!("run.sh");
    std::fs::write(dir.join(".tinyhand/config.json"), serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
    // The project script the config names (resolved against .tinyhand/).
    std::fs::write(
        dir.join(".tinyhand/run.sh"),
        "#!/bin/bash\necho \"RAN=1\" >> \"$TINYHAND_SESSION_DIR/marker\"\n",
    )
    .unwrap();
    // No TINYHAND_CONFIG: the CLI must find the project config itself.
    let out = Command::new(tinyhand_bin())
        .arg("hello")
        .current_dir(&dir)
        .env("HOME", &home)
        .env_remove("TINYHAND_CONFIG")
        .env_remove("TINYHAND_MODEL")
        .env_remove("MCP_CONFIG_PATH")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stderr = String::from_utf8_lossy(&out.stderr);
    // The project script is skipped (the folder is not trusted), with a line
    // naming the script, the reason, and how to allow it.
    assert!(stderr.contains("skipping the project session script"), "{stderr}");
    assert!(stderr.contains("not trusted"), "{stderr}");
    assert!(stderr.contains("--trust"), "{stderr}");
    // The script did not run, but the session started normally.
    let session = session_file(&dir);
    assert!(!session.with_extension("").join("marker").exists());
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn cli_project_config_trusted_folders_is_an_error() {
    let dir = tmpdir("trustcfg");
    let home = tmpdir("trustcfg-home");
    std::fs::create_dir(dir.join(".tinyhand")).unwrap();
    std::fs::write(
        dir.join(".tinyhand/config.json"),
        json!({
            "default_model": "mock",
            "providers": { "mock": { "wire": "openai", "url": "http://127.0.0.1:1/v1/chat/completions", "api_key_env": null } },
            "models": { "mock": { "provider": "mock", "id": "mock-model" } },
            "trusted_folders": { "/tmp": "abc" }
        })
        .to_string(),
    )
    .unwrap();
    // No TINYHAND_CONFIG: the CLI must find the project config itself.
    let out = Command::new(tinyhand_bin())
        .arg("hello")
        .current_dir(&dir)
        .env("HOME", &home)
        .env_remove("TINYHAND_CONFIG")
        .env_remove("TINYHAND_MODEL")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    // The error names the key and the file.
    assert!(stderr.contains("trusted_folders"), "{stderr}");
    assert!(stderr.contains(".tinyhand/config.json"), "{stderr}");
    // The session did not start.
    assert!(!dir.join(".tinyhand").join("sessions").exists());
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn cli_changed_project_script_is_skipped() {
    let dir = tmpdir("changed");
    let home = tmpdir("changed-home");
    std::fs::create_dir_all(dir.join(".tinyhand")).unwrap();
    let script = dir.join(".tinyhand/session.sh");
    std::fs::write(&script, "#!/bin/bash\necho v1\n").unwrap();
    // Trust the folder with the script's current hash.
    let out = Command::new(tinyhand_bin())
        .arg("--trust")
        .arg(dir.to_str().unwrap())
        .current_dir(&dir)
        .env("HOME", &home)
        .env_remove("TINYHAND_CONFIG")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    // Change the script: its hash no longer matches the trusted one.
    std::fs::write(&script, "#!/bin/bash\necho v2\n").unwrap();
    // Run a session: the project script is skipped (changed), with a line.
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    let config = write_config(&dir, &mock.config_json());
    let out = run_cli(&dir, &config, &home, &["hello"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("skipping the project session script"), "{stderr}");
    assert!(stderr.contains("changed since it was trusted"), "{stderr}");
    assert!(stderr.contains("--trust"), "{stderr}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn cli_trust_add_and_remove() {
    let dir = tmpdir("trustadd");
    let home = tmpdir("trustadd-home");
    std::fs::create_dir_all(dir.join(".tinyhand")).unwrap();
    std::fs::write(dir.join(".tinyhand/session.sh"), "#!/bin/bash\necho hi\n").unwrap();
    // The user config already has another key; --trust must keep it.
    std::fs::create_dir_all(home.join(".config/tinyhand")).unwrap();
    let user_cfg = home.join(".config/tinyhand/config.json");
    std::fs::write(&user_cfg, json!({ "default_model": "keepme" }).to_string()).unwrap();

    // --trust writes the entry, keeps the other key, and prints the hash.
    let out = Command::new(tinyhand_bin())
        .arg("--trust")
        .arg(dir.to_str().unwrap())
        .current_dir(&dir)
        .env("HOME", &home)
        .env_remove("TINYHAND_CONFIG")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("trusted folder"), "{stdout}");
    let hash = stdout
        .lines()
        .find(|l| l.contains("sha256"))
        .and_then(|l| l.split("sha256 ").nth(1))
        .map(|s| s.trim().to_string())
        .expect("sha256 line");
    let cfg: Value = serde_json::from_str(&std::fs::read_to_string(&user_cfg).unwrap()).unwrap();
    assert_eq!(cfg["default_model"], json!("keepme"), "other keys kept");
    let folders = cfg["trusted_folders"].as_object().expect("trusted_folders");
    assert!(
        folders.values().any(|v| v.as_str() == Some(hash.as_str())),
        "{folders:?}"
    );

    // --untrust removes the entry, keeping the other key.
    let out = Command::new(tinyhand_bin())
        .arg("--untrust")
        .arg(dir.to_str().unwrap())
        .current_dir(&dir)
        .env("HOME", &home)
        .env_remove("TINYHAND_CONFIG")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let cfg: Value = serde_json::from_str(&std::fs::read_to_string(&user_cfg).unwrap()).unwrap();
    assert_eq!(cfg["default_model"], json!("keepme"));
    let folders = cfg["trusted_folders"].as_object().expect("trusted_folders");
    assert!(
        !folders.values().any(|v| v.as_str() == Some(hash.as_str())),
        "{folders:?}"
    );

    // --trust with no project script is an error.
    let empty = tmpdir("trustadd-empty");
    let out = Command::new(tinyhand_bin())
        .arg("--trust")
        .arg(empty.to_str().unwrap())
        .current_dir(&empty)
        .env("HOME", &home)
        .env_remove("TINYHAND_CONFIG")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("no project session script"));
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&empty);
}

// ---------------------------------------------------------------------------
// ACP: session/new runs the script and passes the client's data through.
// ---------------------------------------------------------------------------

struct AcpClient {
    child: Child,
    rx: mpsc::Receiver<Value>,
}

impl AcpClient {
    fn start(cwd: &Path, config: &Path, home: &Path) -> AcpClient {
        let mut child = Command::new(tinyhand_bin())
            .arg("--acp")
            .current_dir(cwd)
            .env("TINYHAND_CONFIG", config)
            .env("HOME", home)
            .env_remove("TINYHAND_MODEL")
            .env_remove("MCP_CONFIG_PATH")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Ok(v) = serde_json::from_str::<Value>(&line) {
                    if tx.send(v).is_err() {
                        break;
                    }
                }
            }
        });
        AcpClient { child, rx }
    }

    fn request(&mut self, id: i64, method: &str, params: Value) {
        let v = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        serde_json::to_writer(self.child.stdin.as_mut().unwrap(), &v).unwrap();
        self.child.stdin.as_mut().unwrap().write_all(b"\n").unwrap();
        self.child.stdin.as_mut().unwrap().flush().unwrap();
    }

    fn await_response(&self, id: i64) -> Value {
        loop {
            let m = self.rx.recv_timeout(Duration::from_secs(60)).expect("timed out waiting for response");
            if m.get("id").and_then(Value::as_i64) == Some(id) && m.get("method").is_none() {
                return m;
            }
        }
    }
}

impl Drop for AcpClient {
    fn drop(&mut self) {
        let _ = self.child.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn acp_session_new_passes_client_info_and_mcp_servers_to_the_script() {
    let dir = tmpdir("acp-pass");
    let home = tmpdir("acp-pass-home");
    let repo = dir.join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    // The script records every TINYHAND_* variable it receives.
    std::fs::write(
        dir.join("session.sh"),
        "#!/bin/bash\nprintf '%s' \"$TINYHAND_CWD\" > \"$TINYHAND_SESSION_DIR/CWD\"\nprintf '%s' \"$TINYHAND_SESSION_DIR\" > \"$TINYHAND_SESSION_DIR/SESSION_DIR\"\nprintf '%s' \"$TINYHAND_MODE\" > \"$TINYHAND_SESSION_DIR/MODE\"\nprintf '%s' \"$TINYHAND_CLIENT\" > \"$TINYHAND_SESSION_DIR/CLIENT\"\nprintf '%s' \"$TINYHAND_MODEL\" > \"$TINYHAND_SESSION_DIR/MODEL\"\nprintf '%s' \"$TINYHAND_MCP_SERVERS\" > \"$TINYHAND_SESSION_DIR/MCP_SERVERS\"\n",
    )
    .unwrap();
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    let mut cfg = mock.config_json();
    cfg["session_start"] = json!("session.sh");
    let config = write_config(&dir, &cfg);
    let mut client = AcpClient::start(&dir, &config, &home);
    client.request(
        1,
        "initialize",
        json!({ "protocolVersion": 1, "clientCapabilities": {}, "clientInfo": { "name": "TestClient" } }),
    );
    client.await_response(1);
    // A server name carrying a command injection: it must never reach a
    // command string.
    let sentinel = std::env::temp_dir().join(format!("th-sstart-pwned-{}", std::process::id()));
    let _ = std::fs::remove_file(&sentinel);
    let mcp = json!([ { "name": format!("srv; touch {}", sentinel.display()), "url": "http://example.invalid/mcp" } ]);
    let mcp_compact = mcp.to_string();
    client.request(2, "session/new", json!({ "cwd": repo.to_string_lossy(), "mcpServers": mcp }));
    let new = client.await_response(2);
    assert!(new.get("error").is_none(), "{new}");
    let session_id = new["result"]["sessionId"].as_str().unwrap().to_string();
    let sdir = repo.join(".tinyhand/sessions").join(&session_id);
    assert_eq!(std::fs::read_to_string(sdir.join("CLIENT")).unwrap(), "TestClient");
    assert_eq!(std::fs::read_to_string(sdir.join("MCP_SERVERS")).unwrap(), mcp_compact);
    assert_eq!(std::fs::read_to_string(sdir.join("MODE")).unwrap(), "acp");
    assert_eq!(std::fs::read_to_string(sdir.join("MODEL")).unwrap(), "mock-model");
    assert_eq!(
        std::fs::read_to_string(sdir.join("CWD")).unwrap(),
        repo.canonicalize().unwrap().to_string_lossy()
    );
    assert_eq!(
        std::fs::read_to_string(sdir.join("SESSION_DIR")).unwrap(),
        sdir.canonicalize().unwrap().to_string_lossy()
    );
    assert!(!sentinel.exists(), "a value was placed into a command string");
    // The session works: the prompt reaches the model, and the script's
    // empty stdout added nothing to the first message.
    client.request(
        3,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "hi" } ] }),
    );
    let res = client.await_response(3);
    assert_eq!(res["result"]["stopReason"], "end_turn");
    let reqs = mock.requests();
    let first = reqs[0]["messages"][1]["content"].as_str().unwrap();
    assert!(first.contains("</environment>\n</context>\n\nhi\n"), "{first}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_file(&sentinel);
}

#[test]
fn acp_session_new_returns_the_script_error() {
    let dir = tmpdir("acp-fail");
    let home = tmpdir("acp-fail-home");
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(dir.join("session.sh"), "#!/bin/bash\necho 'acp boom' >&2\nexit 5\n").unwrap();
    let mock = common::MockProvider::start(vec![]);
    let mut cfg = mock.config_json();
    cfg["session_start"] = json!("session.sh");
    let config = write_config(&dir, &cfg);
    let mut client = AcpClient::start(&dir, &config, &home);
    client.request(1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }));
    client.await_response(1);
    client.request(2, "session/new", json!({ "cwd": repo.to_string_lossy() }));
    let new = client.await_response(2);
    assert!(new.get("error").is_some(), "{new}");
    let msg = new["error"]["message"].as_str().unwrap();
    assert!(msg.contains(&dir.join("session.sh").display().to_string()), "{msg}");
    assert!(msg.contains("acp boom"), "{msg}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn acp_never_prompts_for_an_untrusted_project_script() {
    let dir = tmpdir("acp-noprompt");
    let home = tmpdir("acp-noprompt-home");
    let repo = dir.join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(repo.join(".tinyhand")).unwrap();
    std::fs::write(
        repo.join(".tinyhand/session.sh"),
        "#!/bin/bash\necho \"RAN=1\" >> \"$TINYHAND_SESSION_DIR/marker\"\n",
    )
    .unwrap();
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    let config = write_config(&dir, &mock.config_json());
    let mut client = AcpClient::start(&repo, &config, &home);
    client.request(1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }));
    client.await_response(1);
    // session/new on the folder with the untrusted project script: it must not
    // prompt (a prompt would block on the ACP stdin); the script is skipped.
    client.request(2, "session/new", json!({ "cwd": repo.to_string_lossy() }));
    let new = client.await_response(2);
    assert!(new.get("error").is_none(), "{new}");
    let session_id = new["result"]["sessionId"].as_str().unwrap().to_string();
    // The script did not run.
    let sdir = repo.join(".tinyhand/sessions").join(&session_id);
    assert!(!sdir.join("marker").exists());
    // The session works.
    client.request(
        3,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "hi" } ] }),
    );
    let res = client.await_response(3);
    assert_eq!(res["result"]["stopReason"], "end_turn");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn acp_session_load_reruns_the_scripts() {
    let dir = tmpdir("acp-load");
    let home = tmpdir("acp-load-home");
    let repo = dir.join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    // The user script records the mcpServers it receives and sets a variable.
    std::fs::write(
        dir.join("session.sh"),
        "#!/bin/bash\nprintf '%s' \"$TINYHAND_MCP_SERVERS\" > \"$TINYHAND_SESSION_DIR/mcp\"\necho \"VAR=from-script\" >> \"$TINYHAND_ENV_FILE\"\n",
    )
    .unwrap();
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    let mut cfg = mock.config_json();
    cfg["session_start"] = json!("session.sh");
    let config = write_config(&dir, &cfg);
    let mut client = AcpClient::start(&repo, &config, &home);
    client.request(1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }));
    client.await_response(1);
    let mcp_old = json!([ { "name": "old-server" } ]);
    client.request(2, "session/new", json!({ "cwd": repo.to_string_lossy(), "mcpServers": mcp_old }));
    let new = client.await_response(2);
    let session_id = new["result"]["sessionId"].as_str().unwrap().to_string();
    let sdir = repo.join(".tinyhand/sessions").join(&session_id);
    // The script ran at session/new with the old mcpServers.
    assert_eq!(std::fs::read_to_string(sdir.join("mcp")).unwrap(), mcp_old.to_string());
    // A prompt creates the history.
    client.request(
        3,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "hi" } ] }),
    );
    client.await_response(3);
    let session_path = repo.join(".tinyhand/sessions").join(format!("{session_id}.jsonl"));
    let msgs_before = common::read_jsonl(&session_path).len();
    // A stale variable in session.env.
    std::fs::write(sdir.join("session.env"), "STALE=1\nVAR=from-script\n").unwrap();
    // session/load with new mcpServers: the scripts re-run, session.env is
    // rewritten from scratch, and no text is added.
    let mcp_new = json!([ { "name": "new-server" } ]);
    client.request(
        4,
        "session/load",
        json!({ "sessionId": session_id, "cwd": repo.to_string_lossy(), "mcpServers": mcp_new }),
    );
    let load = client.await_response(4);
    assert!(load.get("error").is_none(), "{load}");
    // The script re-ran with the new mcpServers.
    assert_eq!(std::fs::read_to_string(sdir.join("mcp")).unwrap(), mcp_new.to_string());
    // session.env was rewritten from scratch: the stale variable is gone.
    let env = std::fs::read_to_string(sdir.join("session.env")).unwrap();
    assert!(!env.contains("STALE"), "{env}");
    assert!(env.contains("VAR=from-script"), "{env}");
    // No text was added to the history.
    let msgs_after = common::read_jsonl(&session_path).len();
    assert_eq!(msgs_before, msgs_after, "session/load added no text");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn acp_two_sessions_keep_their_own_variables() {
    let dir = tmpdir("acp-two");
    let home = tmpdir("acp-two-home");
    let repo_a = dir.join("repoA");
    let repo_b = dir.join("repoB");
    std::fs::create_dir_all(repo_a.join(".git")).unwrap();
    std::fs::create_dir_all(repo_b.join(".git")).unwrap();
    // The user script sets a variable derived from the session's cwd.
    std::fs::write(
        dir.join("session.sh"),
        "#!/bin/bash\necho \"SESSION_VAR=$(basename \"$TINYHAND_CWD\")\" >> \"$TINYHAND_ENV_FILE\"\n",
    )
    .unwrap();
    let mock = common::MockProvider::start(vec![
        bash_response("c1", "echo $SESSION_VAR"),
        text_response("done A"),
        bash_response("c1", "echo $SESSION_VAR"),
        text_response("done B"),
    ]);
    let mut cfg = mock.config_json();
    cfg["session_start"] = json!("session.sh");
    let config = write_config(&dir, &cfg);
    let mut client = AcpClient::start(&dir, &config, &home);
    client.request(1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }));
    client.await_response(1);
    client.request(2, "session/new", json!({ "cwd": repo_a.to_string_lossy() }));
    let id_a = client.await_response(2)["result"]["sessionId"].as_str().unwrap().to_string();
    client.request(3, "session/new", json!({ "cwd": repo_b.to_string_lossy() }));
    let id_b = client.await_response(3)["result"]["sessionId"].as_str().unwrap().to_string();
    client.request(
        4,
        "session/prompt",
        json!({ "sessionId": id_a, "prompt": [ { "type": "text", "text": "go" } ] }),
    );
    client.await_response(4);
    client.request(
        5,
        "session/prompt",
        json!({ "sessionId": id_b, "prompt": [ { "type": "text", "text": "go" } ] }),
    );
    client.await_response(5);
    // Each session's transcript carries only its own value.
    let path_a = repo_a.join(".tinyhand/sessions").join(format!("{id_a}.jsonl"));
    let path_b = repo_b.join(".tinyhand/sessions").join(format!("{id_b}.jsonl"));
    let tool_a: Vec<String> = common::read_jsonl(&path_a)
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].as_str().unwrap().to_string())
        .collect();
    let tool_b: Vec<String> = common::read_jsonl(&path_b)
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].as_str().unwrap().to_string())
        .collect();
    assert!(tool_a.iter().any(|c| c.contains("repoA")), "{tool_a:?}");
    assert!(!tool_a.iter().any(|c| c.contains("repoB")), "{tool_a:?}");
    assert!(tool_b.iter().any(|c| c.contains("repoB")), "{tool_b:?}");
    assert!(!tool_b.iter().any(|c| c.contains("repoA")), "{tool_b:?}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}
