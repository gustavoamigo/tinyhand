//! AGENTS.md / CLAUDE.md reading in the first user message, for the CLI
//! and for ACP sessions (session/new with its cwd). Every test points
//! `$HOME` at a temporary directory, so the real one is never read.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use common::{text_response, write_config};
use serde_json::{json, Value};

fn tinyhand_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tinyhand")
}

fn tmpdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("th-instr-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A `$HOME` with no instructions file in it.
fn empty_home(tag: &str) -> PathBuf {
    let home = tmpdir(tag);
    home
}

fn run_cli(cwd: &Path, config: &Path, home: &Path, args: &[&str]) -> std::process::Output {
    Command::new(tinyhand_bin())
        .args(args)
        .current_dir(cwd)
        .env("TINYHAND_CONFIG", config)
        .env("HOME", home)
        .env_remove("TINYHAND_MODEL")
        .output()
        .unwrap()
}

/// The first user message of the single recorded request.
fn first_user_message(mock: &common::MockProvider) -> String {
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 1, "expected exactly one provider request");
    reqs[0]["messages"][1]["content"].as_str().unwrap().to_string()
}

#[test]
fn cli_first_message_carries_the_user_file_when_there_are_no_project_files() {
    let dir = tmpdir("cli-user");
    let home = empty_home("cli-user-home");
    let user = home.join(".config/tinyhand/AGENTS.md");
    std::fs::create_dir_all(user.parent().unwrap()).unwrap();
    std::fs::write(&user, "  my own rules  \n").unwrap();
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    let config = write_config(&dir, &mock.config_json());
    // cwd is not a git repository and holds no instructions file.
    let out = run_cli(&dir, &config, &home, &["hello"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let first = first_user_message(&mock);
    assert!(
        first.contains(&format!(
            "</environment>\n<user_instructions path=\"{}\">\nmy own rules\n</user_instructions>\n</context>",
            user.display()
        )),
        "{first}"
    );
    assert!(!first.contains("<project_instructions"), "{first}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn cli_nested_repo_instructions_run_outermost_first() {
    let dir = tmpdir("cli-repo");
    let home = empty_home("cli-repo-home");
    let repo = dir.join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(repo.join("AGENTS.md"), "root rules").unwrap();
    let sub = repo.join("sub");
    std::fs::create_dir(&sub).unwrap();
    std::fs::write(sub.join("CLAUDE.md"), "sub rules").unwrap();
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    let config = write_config(&dir, &mock.config_json());
    let out = run_cli(&sub, &config, &home, &["hello"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let first = first_user_message(&mock);
    let repo = repo.canonicalize().unwrap();
    let root_block = format!(
        "<project_instructions path=\"{}\">\nroot rules\n</project_instructions>\n",
        repo.join("AGENTS.md").display()
    );
    let sub_block = format!(
        "<project_instructions path=\"{}\">\nsub rules\n</project_instructions>\n",
        repo.join("sub/CLAUDE.md").display()
    );
    let root_at = first.find(&root_block).expect("root block missing") ;
    let sub_at = first.find(&sub_block).expect("sub block missing");
    assert!(root_at < sub_at, "outermost file must come first: {first}");
    // The blocks sit between </environment> and </context>.
    assert!(first.contains(&format!("</environment>\n{root_block}{sub_block}</context>")), "{first}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn cli_first_message_without_instruction_files_is_unchanged() {
    let dir = tmpdir("cli-plain");
    let home = empty_home("cli-plain-home");
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    let config = write_config(&dir, &mock.config_json());
    let out = run_cli(&dir, &config, &home, &["hello"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let first = first_user_message(&mock);
    // Nothing between </environment> and </context>: the message is what
    // it was before instructions were read.
    assert!(first.starts_with("<context>\n<environment>\ncwd: "), "{first}");
    assert!(first.contains("</environment>\n</context>\n\n"), "{first}");
    assert!(first.ends_with("</context>\n\nhello\n"), "{first}");
    assert!(!first.contains("instructions"), "{first}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

// ---------------------------------------------------------------------------
// ACP: session/new with its cwd gets the same first message.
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
fn acp_session_new_prompt_gets_instructions_for_its_cwd() {
    let dir = tmpdir("acp-repo");
    let home = empty_home("acp-repo-home");
    let repo = dir.join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(repo.join("AGENTS.md"), "acp rules").unwrap();
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    let config = write_config(&dir, &mock.config_json());
    let mut client = AcpClient::start(&dir, &config, &home);
    client.request(1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }));
    client.await_response(1);
    client.request(2, "session/new", json!({ "cwd": repo.to_string_lossy() }));
    let new = client.await_response(2);
    let session_id = new["result"]["sessionId"].as_str().unwrap().to_string();
    client.request(
        3,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "hi" } ] }),
    );
    let res = client.await_response(3);
    assert!(res.get("error").is_none(), "{res}");
    let first = first_user_message(&mock);
    let repo = repo.canonicalize().unwrap();
    assert!(
        first.contains(&format!(
            "</environment>\n<project_instructions path=\"{}\">\nacp rules\n</project_instructions>\n</context>",
            repo.join("AGENTS.md").display()
        )),
        "{first}"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}
