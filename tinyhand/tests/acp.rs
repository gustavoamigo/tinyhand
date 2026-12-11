//! ACP v1 integration tests: drive the binary's --acp stdio interface.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use common::{ask_user_response, bash_response, text_response, write_config};
use serde_json::{json, Value};

struct AcpClient {
    child: Child,
    rx: mpsc::Receiver<Value>,
}

impl AcpClient {
    fn start(cwd: &std::path::Path, config: &std::path::Path) -> AcpClient {
        let mut child = Command::new(env!("CARGO_BIN_EXE_tinyhand"))
            .arg("--acp")
            .current_dir(cwd)
            .env("TINYHAND_CONFIG", config)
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

    fn send(&mut self, v: Value) {
        serde_json::to_writer(self.child.stdin.as_mut().unwrap(), &v)
            .unwrap();
        self.child.stdin.as_mut().unwrap().write_all(b"\n").unwrap();
        self.child.stdin.as_mut().unwrap().flush().unwrap();
    }

    fn request(&mut self, id: i64, method: &str, params: Value) {
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
    }

    /// Wait for the response to `id`, collecting session/update notifications
    /// seen along the way.
    fn await_response(&self, id: i64, updates: &mut Vec<Value>) -> Value {
        loop {
            let m = self.rx.recv_timeout(Duration::from_secs(60)).expect("timed out waiting for response");
            if m.get("id").and_then(Value::as_i64) == Some(id) && m.get("method").is_none() {
                return m;
            }
            if m.get("method").and_then(Value::as_str) == Some("session/update") {
                updates.push(m.clone());
            }
        }
    }

    /// Wait for an agent-initiated request (e.g. elicitation/create).
    fn await_request(&self, method: &str) -> Value {
        loop {
            let m = self.rx.recv_timeout(Duration::from_secs(60)).expect("timed out waiting for request");
            if m.get("method").and_then(Value::as_str) == Some(method) {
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

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("th-acp-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn update_kinds(updates: &[Value]) -> Vec<String> {
    updates
        .iter()
        .map(|u| u["params"]["update"]["sessionUpdate"].as_str().unwrap_or("").to_string())
        .collect()
}

#[test]
fn initialize_negotiates_and_advertises_capabilities() {
    let dir = tmpdir("init");
    let mock = common::MockProvider::start(vec![]);
    let config = write_config(&dir, &mock.config_json());
    let mut client = AcpClient::start(&dir, &config);
    let mut updates = Vec::new();
    client.request(1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }));
    let res = client.await_response(1, &mut updates);
    assert_eq!(res["result"]["protocolVersion"], 1);
    assert_eq!(res["result"]["agentCapabilities"]["loadSession"], true);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn prompt_streams_updates_and_returns_end_turn() {
    let dir = tmpdir("prompt");
    let mock = common::MockProvider::start(vec![
        bash_response("c1", "echo acp-hello > out.txt"),
        text_response("Done with the file."),
    ]);
    let config = write_config(&dir, &mock.config_json());
    let mut client = AcpClient::start(&dir, &config);
    let mut updates = Vec::new();
    client.request(1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }));
    client.await_response(1, &mut updates);
    client.request(2, "session/new", json!({ "cwd": dir.to_string_lossy() }));
    let new = client.await_response(2, &mut updates);
    let session_id = new["result"]["sessionId"].as_str().unwrap().to_string();
    assert!(new["result"]["models"]["availableModels"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["name"].as_str().unwrap().starts_with("mock")));

    client.request(
        3,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "make out.txt" } ] }),
    );
    let res = client.await_response(3, &mut updates);
    assert_eq!(res["result"]["stopReason"], "end_turn");

    let kinds = update_kinds(&updates);
    assert!(kinds.contains(&"tool_call".to_string()), "{kinds:?}");
    assert!(kinds.contains(&"tool_call_update".to_string()), "{kinds:?}");
    assert!(kinds.contains(&"agent_message_chunk".to_string()), "{kinds:?}");
    assert!(dir.join("out.txt").is_file());

    // session/load replays the conversation.
    let mut updates2 = Vec::new();
    client.request(4, "session/load", json!({ "sessionId": session_id }));
    client.await_response(4, &mut updates2);
    let kinds2 = update_kinds(&updates2);
    assert!(kinds2.contains(&"user_message_chunk".to_string()), "{kinds2:?}");
    assert!(kinds2.contains(&"agent_message_chunk".to_string()), "{kinds2:?}");

    // session/list enumerates the session.
    let mut updates3 = Vec::new();
    client.request(5, "session/list", json!({}));
    let list = client.await_response(5, &mut updates3);
    assert!(list["result"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["sessionId"] == session_id.as_str()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn set_model_switches_alias_mid_session() {
    let dir = tmpdir("setmodel");
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    let mut cfg = mock.config_json();
    cfg["models"]["second"] = json!({ "provider": "mock", "id": "mock-model" });
    let config = write_config(&dir, &cfg);
    let mut client = AcpClient::start(&dir, &config);
    let mut updates = Vec::new();
    client.request(1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }));
    client.await_response(1, &mut updates);
    client.request(2, "session/new", json!({ "cwd": dir.to_string_lossy() }));
    let new = client.await_response(2, &mut updates);
    let session_id = new["result"]["sessionId"].as_str().unwrap().to_string();

    client.request(3, "session/set_model", json!({ "sessionId": session_id, "modelId": "second" }));
    let res = client.await_response(3, &mut updates);
    assert!(res.get("error").is_none(), "{res}");

    client.request(4, "session/set_model", json!({ "sessionId": session_id, "modelId": "bogus" }));
    let res = client.await_response(4, &mut updates);
    assert!(res.get("error").is_some());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn elicitation_create_round_trip_for_ask_user() {
    let dir = tmpdir("elicit");
    let mock = common::MockProvider::start(vec![
        ask_user_response("q1", "Which color?"),
        text_response("Got it: blue."),
    ]);
    let config = write_config(&dir, &mock.config_json());
    let mut client = AcpClient::start(&dir, &config);
    let mut updates = Vec::new();
    // Client advertises elicitation.form support.
    client.request(
        1,
        "initialize",
        json!({ "protocolVersion": 1, "clientCapabilities": { "elicitation": { "form": {} } } }),
    );
    client.await_response(1, &mut updates);
    client.request(2, "session/new", json!({ "cwd": dir.to_string_lossy() }));
    let new = client.await_response(2, &mut updates);
    let session_id = new["result"]["sessionId"].as_str().unwrap().to_string();

    client.request(
        3,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "pick a color" } ] }),
    );
    let elicitation = client.await_request("elicitation/create");
    assert!(elicitation["params"]["message"]
        .as_str()
        .unwrap()
        .contains("Which color?"));
    // Answer the elicitation.
    client.send(json!({
        "jsonrpc": "2.0",
        "id": elicitation["id"],
        "result": { "action": "accept", "content": { "answer": "blue" } }
    }));
    let res = client.await_response(3, &mut updates);
    assert_eq!(res["result"]["stopReason"], "end_turn");

    // The answer must be in the persisted context as a tool result.
    let session_file = dir.join(".tinyhand/sessions").join(format!("{session_id}.jsonl"));
    let msgs = common::read_jsonl(&session_file);
    let tool_msg = msgs.iter().find(|m| m["role"] == "tool").expect("tool message");
    assert!(tool_msg["content"].as_str().unwrap().contains("blue"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn no_elicitation_without_client_capability() {
    let dir = tmpdir("noelicit");
    let mock = common::MockProvider::start(vec![
        // Model calls ask_user even though the client can't answer.
        ask_user_response("q1", "Should I?"),
        text_response("Proceeding without an answer."),
    ]);
    let config = write_config(&dir, &mock.config_json());
    let mut client = AcpClient::start(&dir, &config);
    let mut updates = Vec::new();
    client.request(1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }));
    client.await_response(1, &mut updates);
    client.request(2, "session/new", json!({ "cwd": dir.to_string_lossy() }));
    let new = client.await_response(2, &mut updates);
    let session_id = new["result"]["sessionId"].as_str().unwrap().to_string();
    client.request(
        3,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "go" } ] }),
    );
    let res = client.await_response(3, &mut updates);
    assert_eq!(res["result"]["stopReason"], "end_turn");
    let session_file = dir.join(".tinyhand/sessions").join(format!("{session_id}.jsonl"));
    let msgs = common::read_jsonl(&session_file);
    let tool_msg = msgs.iter().find(|m| m["role"] == "tool").unwrap();
    assert!(tool_msg["content"].as_str().unwrap().contains("unavailable"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unknown_method_returns_method_not_found() {
    let dir = tmpdir("unknown");
    let mock = common::MockProvider::start(vec![]);
    let config = write_config(&dir, &mock.config_json());
    let mut client = AcpClient::start(&dir, &config);
    let mut updates = Vec::new();
    client.request(1, "bogus/method", json!({}));
    let res = client.await_response(1, &mut updates);
    assert_eq!(res["error"]["code"], -32601);
    let _ = std::fs::remove_dir_all(&dir);
}
