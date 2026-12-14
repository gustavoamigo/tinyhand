//! ACP v1 integration tests: drive the binary's --acp stdio interface.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use common::{ask_user_response, bash_response, text_response, write_config};
use serde_json::{json, Value};

const COMPACT_SYSTEM: &str = include_str!("../prompts/compaction/system.md");
const COMPACT_PREFIX: &str = include_str!("../prompts/compaction/prefix.md");
const COMPACT_FORMAT: &str = include_str!("../prompts/compaction/format.md");
const COMPACT_SPLIT_FORMAT: &str = include_str!("../prompts/compaction/split_format.md");
const COMPACT_FOCUS: &str = include_str!("../prompts/compaction/focus.md");

struct AcpClient {
    child: Child,
    rx: mpsc::Receiver<Value>,
}

impl AcpClient {
    /// Spawn `tinyhand --acp` with `extra_args` (e.g. `--config <path>`) and
    /// an optional `TINYHAND_CONFIG`.
    fn spawn(cwd: &std::path::Path, extra_args: &[&str], config: Option<&std::path::Path>) -> AcpClient {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tinyhand"));
        cmd.arg("--acp")
            .args(extra_args)
            .current_dir(cwd)
            .env("HOME", cwd)
            .env_remove("TINYHAND_MODEL");
        if let Some(config) = config {
            cmd.env("TINYHAND_CONFIG", config);
        }
        let mut child = cmd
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

    fn start(cwd: &std::path::Path, config: &std::path::Path) -> AcpClient {
        Self::spawn(cwd, &[], Some(config))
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

    /// Wait for a `session/update` notification of the given kind.
    fn await_update(&self, kind: &str) -> Value {
        loop {
            let m = self.rx.recv_timeout(Duration::from_secs(60)).expect("timed out waiting for update");
            if m.get("method").and_then(Value::as_str) == Some("session/update")
                && m["params"]["update"]["sessionUpdate"] == kind
            {
                return m;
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
    // session/list must be advertised (item D).
    assert_eq!(res["result"]["agentCapabilities"]["sessionCapabilities"]["list"], json!({}));
    // configOptions belongs in session/new / session/load, not initialize.
    assert!(res["result"].get("configOptions").is_none(), "{res}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn session_new_config_options_follow_acp_schema() {
    // Item A: the model selector is a select SessionConfigOption with the
    // exact required fields.
    let dir = tmpdir("cfgopts");
    let mock = common::MockProvider::start(vec![]);
    let mut cfg = mock.config_json();
    cfg["models"]["second"] = serde_json::json!({ "provider": "mock", "id": "mock-model" });
    let config = write_config(&dir, &cfg);
    let mut client = AcpClient::start(&dir, &config);
    let mut updates = Vec::new();
    client.request(1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }));
    client.await_response(1, &mut updates);
    client.request(2, "session/new", json!({ "cwd": dir.to_string_lossy() }));
    let new = client.await_response(2, &mut updates);
    let opts = new["result"]["configOptions"].as_array().expect("configOptions");
    assert_eq!(opts.len(), 1);
    let opt = &opts[0];
    assert_eq!(opt["id"], "model");
    assert_eq!(opt["name"], "Model");
    assert_eq!(opt["category"], "model");
    assert_eq!(opt["type"], "select");
    assert_eq!(opt["currentValue"], "mock");
    let options = opt["options"].as_array().expect("options");
    assert_eq!(options.len(), 2);
    for o in options {
        assert!(o["value"].is_string() && o["name"].is_string(), "{o}");
    }
    assert!(options.iter().any(|o| o["value"] == "mock"));
    assert!(options.iter().any(|o| o["value"] == "second"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn set_config_option_switches_model_and_returns_full_list() {
    // Item B: session/set_config_option { sessionId, configId, value } ->
    // { configOptions: [... with the new currentValue] }.
    let dir = tmpdir("setcfgopt");
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    let mut cfg = mock.config_json();
    cfg["models"]["second"] = serde_json::json!({ "provider": "mock", "id": "mock-model" });
    let config = write_config(&dir, &cfg);
    let mut client = AcpClient::start(&dir, &config);
    let mut updates = Vec::new();
    client.request(1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }));
    client.await_response(1, &mut updates);
    client.request(2, "session/new", json!({ "cwd": dir.to_string_lossy() }));
    let new = client.await_response(2, &mut updates);
    let session_id = new["result"]["sessionId"].as_str().unwrap().to_string();

    client.request(
        3,
        "session/set_config_option",
        json!({ "sessionId": session_id, "configId": "model", "value": "second" }),
    );
    let res = client.await_response(3, &mut updates);
    assert!(res.get("error").is_none(), "{res}");
    let opts = res["result"]["configOptions"].as_array().expect("configOptions");
    assert_eq!(opts[0]["currentValue"], "second");
    assert_eq!(opts[0]["options"].as_array().unwrap().len(), 2);

    // Unknown config option id is an error.
    client.request(
        4,
        "session/set_config_option",
        json!({ "sessionId": session_id, "configId": "theme", "value": "dark" }),
    );
    let res = client.await_response(4, &mut updates);
    assert!(res.get("error").is_some());

    // The session still works after the switch.
    client.request(
        5,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "hi" } ] }),
    );
    let res = client.await_response(5, &mut updates);
    assert_eq!(res["result"]["stopReason"], "end_turn");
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
    let models = new["result"]["models"]["availableModels"]
        .as_array()
        .unwrap()
        .clone();
    assert!(models.iter().any(|m| m["name"].as_str().unwrap().starts_with("mock")));
    // Each entry carries the alias as modelId so clients can set_model with it.
    let model_id = models
        .iter()
        .find(|m| m["name"].as_str().unwrap().starts_with("mock"))
        .and_then(|m| m["modelId"].as_str())
        .expect("availableModels entries need modelId");
    assert_eq!(model_id, "mock");
    let opts = new["result"]["configOptions"].as_array().expect("configOptions");
    assert_eq!(opts[0]["type"], "select");
    assert_eq!(opts[0]["currentValue"], "mock");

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

    // Use the modelId exactly as session/new advertised it.
    let advertised = new["result"]["models"]["availableModels"][0]["modelId"]
        .as_str()
        .unwrap()
        .to_string();
    client.request(3, "session/set_model", json!({ "sessionId": session_id, "modelId": advertised }));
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
    // Item C: sessionId and mode are required by the ACP schema.
    assert_eq!(elicitation["params"]["sessionId"], session_id.as_str());
    assert_eq!(elicitation["params"]["mode"], "form");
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

#[test]
fn cancel_kills_running_command_and_next_prompt_works() {
    // Items 7+8: a cancelled prompt answers stopReason "cancelled", the
    // running `sleep` is killed, and the cancel flag is cleared so the next
    // prompt on the same session actually runs.
    let dir = tmpdir("cancel");
    let mock = common::MockProvider::start(vec![
        bash_response("c1", "sleep 30"),
        text_response("recovered"),
    ]);
    let config = write_config(&dir, &mock.config_json());
    let mut client = AcpClient::start(&dir, &config);
    let mut updates = Vec::new();
    client.request(1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }));
    client.await_response(1, &mut updates);
    client.request(2, "session/new", json!({ "cwd": dir.to_string_lossy() }));
    let new = client.await_response(2, &mut updates);
    let session_id = new["result"]["sessionId"].as_str().unwrap().to_string();

    let start = std::time::Instant::now();
    client.request(
        3,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "sleep" } ] }),
    );
    // Wait until the bash tool call is in flight, then cancel.
    loop {
        let m = client.rx.recv_timeout(std::time::Duration::from_secs(30)).unwrap();
        if m.get("method").and_then(Value::as_str) == Some("session/update")
            && m["params"]["update"]["sessionUpdate"] == "tool_call"
        {
            break;
        }
        updates.push(m);
    }
    client.request(4, "session/cancel", json!({ "sessionId": session_id }));
    let res = client.await_response(3, &mut updates);
    assert_eq!(res["result"]["stopReason"], "cancelled", "{res}");
    assert!(start.elapsed() < std::time::Duration::from_secs(10), "sleep was not killed");

    // The cancelled tool call still got a result in the context.
    let session_file = dir.join(".tinyhand/sessions").join(format!("{session_id}.jsonl"));
    let msgs = common::read_jsonl(&session_file);
    let tool_msg = msgs.iter().find(|m| m["role"] == "tool").expect("tool result");
    assert!(
        tool_msg["content"].as_str().unwrap().contains("[cancelled]"),
        "{}",
        tool_msg["content"]
    );

    // A later prompt on the same session must run (cancel flag cleared).
    client.request(
        5,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "again" } ] }),
    );
    let res = client.await_response(5, &mut updates);
    assert_eq!(res["result"]["stopReason"], "end_turn", "{res}");
    let msgs = common::read_jsonl(&session_file);
    assert!(msgs.iter().any(|m| m["role"] == "assistant"
        && m["content"].as_str().unwrap_or("").contains("recovered")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn elicitation_cancelled_unblocks_the_prompt() {
    // Item 11: cancelling while an elicitation is open must not hang; the
    // model is told the elicitation was cancelled.
    let dir = tmpdir("elicit-cancel");
    let mock = common::MockProvider::start(vec![
        ask_user_response("q1", "Proceed?"),
        text_response("moving on"),
    ]);
    let config = write_config(&dir, &mock.config_json());
    let mut client = AcpClient::start(&dir, &config);
    let mut updates = Vec::new();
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
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "ask me" } ] }),
    );
    let elicitation = client.await_request("elicitation/create");
    // Cancel instead of answering.
    client.request(4, "session/cancel", json!({ "sessionId": session_id }));
    let res = client.await_response(3, &mut updates);
    assert_eq!(res["result"]["stopReason"], "cancelled", "{res}");
    let _ = elicitation;
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn concurrent_prompt_on_same_session_is_rejected() {
    // Item 12: two prompts on one session must not interleave writes.
    let dir = tmpdir("busy");
    let mock = common::MockProvider::start(vec![
        bash_response("c1", "sleep 2"),
        text_response("first done"),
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
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "slow" } ] }),
    );
    // Immediately fire a second prompt on the same session.
    client.request(
        4,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "racing" } ] }),
    );
    let res4 = client.await_response(4, &mut updates);
    assert!(res4.get("error").is_some(), "second prompt should be rejected: {res4}");
    let res3 = client.await_response(3, &mut updates);
    assert_eq!(res3["result"]["stopReason"], "end_turn");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn session_load_registers_session_and_prompt_works() {
    // Item 9: session/load must register the session (with the client's cwd)
    // so a subsequent session/prompt works.
    let dir = tmpdir("load");
    let mock = common::MockProvider::start(vec![text_response("continued")]);
    let config = write_config(&dir, &mock.config_json());
    let mut client = AcpClient::start(&dir, &config);
    let mut updates = Vec::new();
    client.request(1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }));
    client.await_response(1, &mut updates);

    // Pre-create a session file on disk.
    let sessions = dir.join(".tinyhand/sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let session_file = sessions.join("preloaded.jsonl");
    std::fs::write(
        &session_file,
        "{\"role\":\"system\",\"content\":\"sys\"}\n{\"role\":\"user\",\"content\":\"earlier\"}\n",
    )
    .unwrap();

    let mut updates2 = Vec::new();
    client.request(
        2,
        "session/load",
        json!({ "sessionId": "preloaded", "cwd": dir.to_string_lossy() }),
    );
    let res = client.await_response(2, &mut updates2);
    assert!(res.get("error").is_none(), "{res}");
    // Item A: session/load returns the configOptions too.
    let opts = res["result"]["configOptions"].as_array().expect("configOptions");
    assert_eq!(opts[0]["id"], "model");
    let kinds: Vec<String> = updates2
        .iter()
        .map(|u| u["params"]["update"]["sessionUpdate"].as_str().unwrap_or("").to_string())
        .collect();
    assert!(kinds.contains(&"user_message_chunk".to_string()), "{kinds:?}");

    // Prompting the loaded session must work.
    client.request(
        3,
        "session/prompt",
        json!({ "sessionId": "preloaded", "prompt": [ { "type": "text", "text": "continue" } ] }),
    );
    let res = client.await_response(3, &mut updates2);
    assert_eq!(res["result"]["stopReason"], "end_turn", "{res}");
    let msgs = common::read_jsonl(&session_file);
    assert!(msgs.iter().any(|m| m["role"] == "user"
        && m["content"].as_str().unwrap_or("").contains("continue")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn session_list_uses_cwd_param() {
    // Item 9: session/list must enumerate the client-provided cwd.
    let dir = tmpdir("listcwd");
    let mock = common::MockProvider::start(vec![]);
    let config = write_config(&dir, &mock.config_json());
    let mut client = AcpClient::start(&dir, &config);
    let mut updates = Vec::new();
    client.request(1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }));
    client.await_response(1, &mut updates);

    let other = tmpdir("listcwd-target");
    let sessions = other.join(".tinyhand/sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(sessions.join("elsewhere.jsonl"), "").unwrap();

    let mut updates2 = Vec::new();
    client.request(2, "session/list", json!({ "cwd": other.to_string_lossy() }));
    let res = client.await_response(2, &mut updates2);
    let sessions = res["result"]["sessions"].as_array().unwrap();
    let entry = sessions
        .iter()
        .find(|s| s["sessionId"] == "elsewhere")
        .unwrap_or_else(|| panic!("elsewhere not listed: {res}"));
    // Item D: SessionInfo = sessionId + cwd required, title/updatedAt
    // optional; no extra "name" field.
    assert!(entry["cwd"].is_string(), "{entry}");
    assert!(entry.get("name").is_none(), "SessionInfo must not carry 'name': {entry}");
    assert!(entry["title"].is_string(), "{entry}");
    let ts = entry["updatedAt"].as_str().expect("updatedAt from mtime");
    assert!(ts.ends_with('Z') && ts.contains('T'), "{ts}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&other);
}

#[test]
fn elicitation_decline_reaches_model_as_declined() {
    // Item C: the decline action is "decline"; the model must be told.
    let dir = tmpdir("elicit-decline");
    let mock = common::MockProvider::start(vec![
        ask_user_response("q1", "Proceed?"),
        text_response("understood"),
    ]);
    let config = write_config(&dir, &mock.config_json());
    let mut client = AcpClient::start(&dir, &config);
    let mut updates = Vec::new();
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
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "ask me" } ] }),
    );
    let elicitation = client.await_request("elicitation/create");
    client.send(json!({
        "jsonrpc": "2.0",
        "id": elicitation["id"],
        "result": { "action": "decline" }
    }));
    let res = client.await_response(3, &mut updates);
    assert_eq!(res["result"]["stopReason"], "end_turn", "{res}");
    let session_file = dir.join(".tinyhand/sessions").join(format!("{session_id}.jsonl"));
    let msgs = common::read_jsonl(&session_file);
    let tool_msg = msgs.iter().find(|m| m["role"] == "tool").expect("tool message");
    assert!(
        tool_msg["content"].as_str().unwrap().contains("declined"),
        "{}",
        tool_msg["content"]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn config_flag_selects_the_config_file() {
    let dir = tmpdir("cfgflag");
    let mock = common::MockProvider::start(vec![text_response("done")]);
    // A config whose model id proves it is the one the run uses.
    let mut cfg = mock.config_json();
    cfg["models"]["mock"]["id"] = json!("config-flag-model");
    let config = write_config(&dir, &cfg);

    // --acp --config <config>, with no TINYHAND_CONFIG.
    let mut client = AcpClient::spawn(&dir, &["--config", config.to_str().unwrap()], None);
    let mut updates = Vec::new();
    client.request(1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }));
    client.await_response(1, &mut updates);
    client.request(2, "session/new", json!({ "cwd": dir.to_string_lossy() }));
    let new = client.await_response(2, &mut updates);
    let session_id = new["result"]["sessionId"].as_str().unwrap().to_string();
    client.request(
        3,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "hi" } ] }),
    );
    let res = client.await_response(3, &mut updates);
    assert_eq!(res["result"]["stopReason"], "end_turn");

    // The model id from the --config file reached the provider.
    assert_eq!(mock.requests()[0]["model"], json!("config-flag-model"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn available_commands_update_after_new_and_load() {
    // After session/new and session/load the agent announces the session
    // commands, each with a description and an input hint. The names carry
    // no slash — ACP lists the command name, the client adds the `/`.
    let dir = tmpdir("availcmds");
    let mock = common::MockProvider::start(vec![text_response("continued")]);
    let config = write_config(&dir, &mock.config_json());
    let mut client = AcpClient::start(&dir, &config);
    let mut updates = Vec::new();
    client.request(1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }));
    client.await_response(1, &mut updates);

    // A session file to load.
    let sessions = dir.join(".tinyhand/sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(
        sessions.join("loaded.jsonl"),
        "{\"role\":\"system\",\"content\":\"sys\"}\n",
    )
    .unwrap();

    client.request(2, "session/new", json!({ "cwd": dir.to_string_lossy() }));
    client.await_response(2, &mut updates);
    let cmds = client.await_update("available_commands_update");
    let list = cmds["params"]["update"]["availableCommands"]
        .as_array()
        .expect("availableCommands");
    let model = list.iter().find(|c| c["name"] == "model").expect("model listed");
    assert!(model["description"].as_str().unwrap().contains("model"), "{model}");
    assert!(model["input"]["hint"].as_str().is_some(), "{model}");
    // /compact and /autocompact are listed the same way, with input hints.
    let compact = list.iter().find(|c| c["name"] == "compact").expect("compact listed");
    assert!(
        compact["description"].as_str().unwrap().to_lowercase().contains("compact"),
        "{compact}"
    );
    assert!(compact["input"]["hint"].as_str().is_some(), "{compact}");
    let auto = list.iter().find(|c| c["name"] == "autocompact").expect("autocompact listed");
    assert!(auto["description"].as_str().unwrap().contains("compaction"), "{auto}");
    assert!(auto["input"]["hint"].as_str().is_some(), "{auto}");
    // /usage is listed too; it takes no argument, so it carries no hint.
    let usage = list.iter().find(|c| c["name"] == "usage").expect("usage listed");
    assert!(usage["description"].as_str().unwrap().contains("token"), "{usage}");
    assert!(usage.get("input").is_none(), "{usage}");
    for c in list {
        assert!(!c["name"].as_str().unwrap().starts_with('/'), "{c}");
    }

    client.request(3, "session/load", json!({ "sessionId": "loaded", "cwd": dir.to_string_lossy() }));
    client.await_response(3, &mut updates);
    let cmds2 = client.await_update("available_commands_update");
    let list2 = cmds2["params"]["update"]["availableCommands"]
        .as_array()
        .expect("availableCommands");
    assert!(list2.iter().any(|c| c["name"] == "model"), "{list2:?}");
    assert!(list2.iter().any(|c| c["name"] == "compact"), "{list2:?}");
    assert!(list2.iter().any(|c| c["name"] == "autocompact"), "{list2:?}");
    assert!(list2.iter().any(|c| c["name"] == "usage"), "{list2:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn effort_option_follows_the_models_configured_effort() {
    // The effort option is a select after the model option, present only
    // while the current model's config sets reasoning_effort.
    let dir = tmpdir("effortopt");
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    let mut cfg = mock.config_json();
    cfg["models"]["mock"]["reasoning_effort"] = json!("xhigh");
    cfg["models"]["second"] = json!({ "provider": "mock", "id": "second-model" });
    let config = write_config(&dir, &cfg);
    let mut client = AcpClient::start(&dir, &config);
    let mut updates = Vec::new();
    client.request(1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }));
    client.await_response(1, &mut updates);
    client.request(2, "session/new", json!({ "cwd": dir.to_string_lossy() }));
    let new = client.await_response(2, &mut updates);
    let session_id = new["result"]["sessionId"].as_str().unwrap().to_string();

    let opts = new["result"]["configOptions"].as_array().expect("configOptions");
    assert_eq!(opts.len(), 2, "{opts:?}");
    assert_eq!(opts[0]["id"], "model");
    let effort = &opts[1];
    assert_eq!(effort["id"], "effort");
    assert_eq!(effort["name"], "Effort");
    assert_eq!(effort["category"], "thought_level");
    assert_eq!(effort["type"], "select");
    assert_eq!(effort["currentValue"], "xhigh");
    // low, medium, high, plus the configured value when it is another one.
    let values: Vec<&str> = effort["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["value"].as_str().unwrap())
        .collect();
    assert_eq!(values, vec!["low", "medium", "high", "xhigh"]);

    // Switching to a model without reasoning_effort drops the option.
    client.request(
        3,
        "session/set_config_option",
        json!({ "sessionId": session_id, "configId": "model", "value": "second" }),
    );
    let res = client.await_response(3, &mut updates);
    let opts = res["result"]["configOptions"].as_array().expect("configOptions");
    assert_eq!(opts.len(), 1, "{opts:?}");
    assert_eq!(opts[0]["id"], "model");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn set_config_option_sets_the_effort() {
    // session/set_config_option accepts configId "effort"; the new value
    // goes out as reasoning_effort on the session's later requests.
    let dir = tmpdir("seteffort");
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    let mut cfg = mock.config_json();
    cfg["models"]["mock"]["reasoning_effort"] = json!("high");
    let config = write_config(&dir, &cfg);
    let mut client = AcpClient::start(&dir, &config);
    let mut updates = Vec::new();
    client.request(1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }));
    client.await_response(1, &mut updates);
    client.request(2, "session/new", json!({ "cwd": dir.to_string_lossy() }));
    let new = client.await_response(2, &mut updates);
    let session_id = new["result"]["sessionId"].as_str().unwrap().to_string();

    client.request(
        3,
        "session/set_config_option",
        json!({ "sessionId": session_id, "configId": "effort", "value": "low" }),
    );
    let res = client.await_response(3, &mut updates);
    assert!(res.get("error").is_none(), "{res}");
    let opts = res["result"]["configOptions"].as_array().expect("configOptions");
    assert_eq!(opts[1]["id"], "effort");
    assert_eq!(opts[1]["currentValue"], "low");

    // A value the model does not take is an error.
    client.request(
        4,
        "session/set_config_option",
        json!({ "sessionId": session_id, "configId": "effort", "value": "bogus" }),
    );
    let res = client.await_response(4, &mut updates);
    assert!(res.get("error").is_some(), "{res}");

    // The session's request carries the chosen effort.
    client.request(
        5,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "hi" } ] }),
    );
    let res = client.await_response(5, &mut updates);
    assert_eq!(res["result"]["stopReason"], "end_turn");
    assert_eq!(mock.requests()[0]["reasoning_effort"], json!("low"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The text of the `agent_message_chunk` updates seen so far, in order.
fn agent_texts(updates: &[Value]) -> Vec<String> {
    updates
        .iter()
        .filter(|u| u["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
        .map(|u| u["params"]["update"]["content"]["text"].as_str().unwrap_or("").to_string())
        .collect()
}

#[test]
fn compact_command_compacts_and_carries_the_focus() {
    // /compact through ACP: the reply goes out as agent text, the main
    // summary request carries the user's focus, the split request does
    // not, and the transcript is rewritten.
    let dir = tmpdir("acpcompact");
    let done_b = "done B. ".repeat(30);
    let mock = common::MockProvider::start(vec![
        text_response("done A"), // turn 1
        bash_response("c1", "head -c 2000 /dev/zero | tr '\\0' 'x'"), // turn 2, tool call
        text_response(&done_b),  // turn 2, final
        text_response("MAIN-SUM"),  // the focused summary
        text_response("SPLIT-SUM"), // the split summary
    ]);
    let mut cfg = mock.config_json();
    // The threshold stays far away: only /compact compacts.
    cfg["compaction"] = json!({ "threshold_tokens": 50_000, "keep_recent_tokens": 10 });
    let config = write_config(&dir, &cfg);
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
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "task A" } ] }),
    );
    assert_eq!(client.await_response(3, &mut updates)["result"]["stopReason"], "end_turn");
    client.request(
        4,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "task B" } ] }),
    );
    assert_eq!(client.await_response(4, &mut updates)["result"]["stopReason"], "end_turn");

    let focus = "keep the paths src/main.rs and src/lib.rs in full detail";
    client.request(
        5,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": format!("/compact {focus}") } ] }),
    );
    let res = client.await_response(5, &mut updates);
    assert_eq!(res["result"]["stopReason"], "end_turn", "{res}");
    // The reply: the size before and after.
    let texts = agent_texts(&updates);
    assert!(
        texts.iter().any(|t| t.contains("compacted:")),
        "{texts:?}"
    );

    // The summary requests: the main one carries the focus — the format
    // text plus the focus file's text with {focus} replaced — and the
    // split one does not.
    let reqs = mock.requests();
    let summaries: Vec<&Value> = reqs
        .iter()
        .filter(|r| r["messages"][0]["content"] == COMPACT_SYSTEM)
        .collect();
    assert_eq!(summaries.len(), 2, "{reqs:?}");
    let focused: Vec<&&Value> = summaries
        .iter()
        .filter(|r| r["messages"][1]["content"].as_str().unwrap().contains("<focus>"))
        .collect();
    assert_eq!(focused.len(), 1, "{summaries:?}");
    let focused_content = focused[0]["messages"][1]["content"].as_str().unwrap();
    assert!(
        focused_content.ends_with(&format!("{COMPACT_FORMAT}\n\n{}", COMPACT_FOCUS.replace("{focus}", focus))),
        "{focused_content}"
    );
    let split = summaries
        .iter()
        .find(|r| r["messages"][1]["content"].as_str().unwrap().ends_with(COMPACT_SPLIT_FORMAT))
        .expect("the split summary request");
    assert!(
        !split["messages"][1]["content"].as_str().unwrap().contains("<focus>"),
        "{split:?}"
    );

    // The transcript was rewritten with the summary; the command line and
    // its focus never reached it.
    let session_file = dir.join(".tinyhand/sessions").join(format!("{session_id}.jsonl"));
    let msgs = common::read_jsonl(&session_file);
    let head = msgs
        .iter()
        .find(|m| m["role"] == "user" && m["content"].as_str().unwrap_or("").contains(COMPACT_PREFIX))
        .expect("the summary head");
    let head_text = head["content"].as_str().unwrap();
    assert!(head_text.contains("MAIN-SUM"), "{head_text}");
    assert!(head_text.contains("SPLIT-SUM"), "{head_text}");
    let transcript = serde_json::to_string(&msgs).unwrap();
    assert!(!transcript.contains("/compact"), "the command line reached the transcript");
    assert!(!transcript.contains("src/main.rs"), "the focus reached the transcript");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn autocompact_command_forms_and_resume() {
    // /autocompact through ACP: the status, the limit, and the override.
    // A resume in a new process follows the config again.
    let dir = tmpdir("acpautocompact");
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    let mut cfg = mock.config_json();
    cfg["models"]["mock"]["context_window"] = json!(262_144);
    let config = write_config(&dir, &cfg);

    // The first process: a prompt creates the transcript, then the
    // session's override.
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
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "hi" } ] }),
    );
    assert_eq!(client.await_response(3, &mut updates)["result"]["stopReason"], "end_turn");

    // No argument: on, the limit, and how it is worked out.
    client.request(
        4,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "/autocompact" } ] }),
    );
    assert_eq!(client.await_response(4, &mut updates)["result"]["stopReason"], "end_turn");
    let texts = agent_texts(&updates);
    assert!(
        texts.iter().any(|t| t.contains(
            "automatic compaction: on\nlimit: 222822 tokens\nwindow: 262144, reserve: 16384, ratio: 0.85, threshold_tokens: none"
        )),
        "{texts:?}"
    );

    // off, then the ratio: the override turns it off and sets the limit.
    client.request(
        5,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "/autocompact off" } ] }),
    );
    assert_eq!(client.await_response(5, &mut updates)["result"]["stopReason"], "end_turn");
    client.request(
        6,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "/autocompact 50%" } ] }),
    );
    assert_eq!(client.await_response(6, &mut updates)["result"]["stopReason"], "end_turn");
    let texts = agent_texts(&updates);
    assert!(texts.iter().any(|t| t.contains("automatic compaction: off\nlimit: 222822 tokens")), "{texts:?}");
    assert!(
        texts.iter().any(|t| t.contains("automatic compaction: on") && t.contains("ratio: 0.5") && t.contains("limit: 131072 tokens")),
        "{texts:?}"
    );
    drop(client);

    // A new process resumes the session: the override is gone, the config
    // is back.
    let mut client = AcpClient::start(&dir, &config);
    let mut updates = Vec::new();
    client.request(1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }));
    client.await_response(1, &mut updates);
    client.request(
        2,
        "session/load",
        json!({ "sessionId": session_id, "cwd": dir.to_string_lossy() }),
    );
    assert!(client.await_response(2, &mut updates).get("result").is_some());
    client.request(
        3,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "/autocompact" } ] }),
    );
    assert_eq!(client.await_response(3, &mut updates)["result"]["stopReason"], "end_turn");
    let texts = agent_texts(&updates);
    assert!(
        texts.iter().any(|t| t.contains(
            "automatic compaction: on\nlimit: 222822 tokens\nwindow: 262144, reserve: 16384, ratio: 0.85, threshold_tokens: none"
        )),
        "{texts:?}"
    );
    // No command reached the model.
    assert_eq!(mock.requests().len(), 1, "{:?}", mock.requests());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn autocompact_off_stops_acp_overflow_recovery() {
    // With the session's automatic compaction off, a context overflow is
    // not recovered from: the prompt fails with the provider's error, with
    // no summary request and no retry.
    let dir = tmpdir("acpoverflow");
    let mock = common::MockProvider::start_with(vec![
        common::bash_response_with_usage("c1", "echo hi", 100_000).into(),
        common::context_overflow_status("OVERFLOW-MARKER: the maximum context length is 100000 tokens").into(),
    ]);
    let mut cfg = mock.config_json();
    // The threshold stays far above the reported usage: automatic
    // compaction never runs on its own.
    cfg["compaction"] = json!({ "threshold_tokens": 500_000 });
    let config = write_config(&dir, &cfg);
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
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "/autocompact off" } ] }),
    );
    assert_eq!(client.await_response(3, &mut updates)["result"]["stopReason"], "end_turn");
    client.request(
        4,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "task A" } ] }),
    );
    let res = client.await_response(4, &mut updates);
    let message = res["error"]["message"].as_str().unwrap_or("");
    assert!(message.contains("OVERFLOW-MARKER"), "{res}");
    // Exactly two requests: no summary, no retry.
    assert_eq!(mock.requests().len(), 2, "{:?}", mock.requests());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn model_command_replies_without_a_request_and_updates_options() {
    // A command prompt never reaches the model: the reply goes out as
    // agent text, the turn ends, and a change pushes config_option_update.
    let dir = tmpdir("modelcmd");
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    let mut cfg = mock.config_json();
    cfg["models"]["mock"]["reasoning_effort"] = json!("high");
    cfg["models"]["other"] =
        json!({ "provider": "mock", "id": "other-model", "reasoning_effort": "xhigh" });
    let config = write_config(&dir, &cfg);
    let mut client = AcpClient::start(&dir, &config);
    let mut updates = Vec::new();
    client.request(1, "initialize", json!({ "protocolVersion": 1, "clientCapabilities": {} }));
    client.await_response(1, &mut updates);
    client.request(2, "session/new", json!({ "cwd": dir.to_string_lossy() }));
    let new = client.await_response(2, &mut updates);
    let session_id = new["result"]["sessionId"].as_str().unwrap().to_string();

    // /model with no argument: the status as agent text, end_turn, and no
    // provider request and no transcript.
    client.request(
        3,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "/model" } ] }),
    );
    let res = client.await_response(3, &mut updates);
    assert_eq!(res["result"]["stopReason"], "end_turn", "{res}");
    let chunk = updates
        .iter()
        .find(|u| u["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
        .expect("agent_message_chunk");
    let text = chunk["params"]["update"]["content"]["text"].as_str().unwrap();
    assert!(text.contains("model: mock (mock-model)"), "{text}");
    assert!(text.contains("effort: high"), "{text}");
    assert!(text.contains("aliases: mock, other"), "{text}");
    assert!(mock.requests().is_empty(), "the command reached the model");
    let session_file = dir.join(".tinyhand/sessions").join(format!("{session_id}.jsonl"));
    assert!(!session_file.is_file(), "a command created a transcript");

    // /model other: the switch, the effort reset, and config_option_update
    // with the full list.
    client.request(
        4,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "/model other" } ] }),
    );
    let res = client.await_response(4, &mut updates);
    assert_eq!(res["result"]["stopReason"], "end_turn", "{res}");
    // The update went out with the prompt, before its response.
    let upd = updates
        .iter()
        .rev()
        .find(|u| u["params"]["update"]["sessionUpdate"] == "config_option_update")
        .expect("config_option_update");
    let opts = upd["params"]["update"]["configOptions"].as_array().expect("configOptions");
    assert_eq!(opts[0]["id"], "model");
    assert_eq!(opts[0]["currentValue"], "other");
    assert_eq!(opts[1]["id"], "effort");
    // The effort reset to the new model's configured value.
    assert_eq!(opts[1]["currentValue"], "xhigh");

    // The next request carries the new model and its effort.
    client.request(
        5,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "hi" } ] }),
    );
    let res = client.await_response(5, &mut updates);
    assert_eq!(res["result"]["stopReason"], "end_turn", "{res}");
    assert_eq!(mock.requests()[0]["model"], json!("other-model"));
    assert_eq!(mock.requests()[0]["reasoning_effort"], json!("xhigh"));

    // The transcript holds the prompt only — no command lines, no replies.
    let msgs = common::read_jsonl(&session_file);
    let transcript = serde_json::to_string(&msgs).unwrap();
    assert!(transcript.contains("hi"), "{transcript}");
    assert!(!transcript.contains("/model"), "a command line reached the transcript");
    assert!(!transcript.contains("other-model"), "a command reply reached the transcript");
    let _ = std::fs::remove_dir_all(&dir);
}

fn usage_updates(updates: &[Value]) -> Vec<&Value> {
    updates
        .iter()
        .filter(|u| u["params"]["update"]["sessionUpdate"] == "usage_update")
        .collect()
}

#[test]
fn usage_update_reports_the_measured_context_after_each_request() {
    // After every model request that reports usage, the agent sends a
    // usage_update: used is the measured context size — the prompt size
    // the provider reported — and size the model's context window. It
    // never carries a cost: tinyhand has no prices.
    let dir = tmpdir("usage-update");
    let mock = common::MockProvider::start(vec![
        common::bash_response_with_usage("c1", "echo hi", 1000),
        common::text_response_with_usage("done", 1500, 60),
    ]);
    let mut cfg = mock.config_json();
    cfg["models"]["mock"]["context_window"] = json!(200_000);
    let config = write_config(&dir, &cfg);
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
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "task" } ] }),
    );
    assert_eq!(client.await_response(3, &mut updates)["result"]["stopReason"], "end_turn");

    // Two requests, two updates: one per request that reported usage.
    let usage = usage_updates(&updates);
    assert_eq!(usage.len(), 2, "{updates:?}");
    assert_eq!(usage[0]["params"]["update"]["used"], 1000);
    assert_eq!(usage[0]["params"]["update"]["size"], 200_000);
    assert_eq!(usage[1]["params"]["update"]["used"], 1500);
    assert_eq!(usage[1]["params"]["update"]["size"], 200_000);
    for u in &usage {
        assert!(u["params"]["update"].get("cost").is_none(), "no cost: {u}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn usage_update_is_absent_without_a_context_window() {
    // The model has no context window: there is nothing to report the
    // measured size against, so no usage_update is sent even though the
    // response reports usage.
    let dir = tmpdir("usage-nowindow");
    let mock = common::MockProvider::start(vec![common::text_response_with_usage("done", 1000, 60)]);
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
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "task" } ] }),
    );
    assert_eq!(client.await_response(3, &mut updates)["result"]["stopReason"], "end_turn");
    assert!(usage_updates(&updates).is_empty(), "{updates:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn usage_update_follows_a_compaction() {
    // /compact sends a usage_update with the new context estimate after
    // the compaction, next to the reply naming the sizes before and after.
    let dir = tmpdir("usage-compact-acp");
    let done_b = "done B. ".repeat(30);
    let mock = common::MockProvider::start(vec![
        common::text_response_with_usage("done A", 1000, 10), // turn 1
        bash_response("c1", "head -c 2000 /dev/zero | tr '\\0' 'x'"), // turn 2, tool call
        common::text_response_with_usage(&done_b, 1200, 20), // turn 2, final
        text_response("MAIN-SUM"),  // the summary
        text_response("SPLIT-SUM"), // the split summary
    ]);
    let mut cfg = mock.config_json();
    cfg["models"]["mock"]["context_window"] = json!(200_000);
    // The threshold stays far away: only /compact compacts.
    cfg["compaction"] = json!({ "threshold_tokens": 50_000, "keep_recent_tokens": 10 });
    let config = write_config(&dir, &cfg);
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
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "task A" } ] }),
    );
    assert_eq!(client.await_response(3, &mut updates)["result"]["stopReason"], "end_turn");
    client.request(
        4,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "task B" } ] }),
    );
    assert_eq!(client.await_response(4, &mut updates)["result"]["stopReason"], "end_turn");

    // The /compact prompt: the reply names the sizes, and a usage_update
    // follows with the new estimate.
    let before = updates.len();
    client.request(
        5,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "/compact" } ] }),
    );
    assert_eq!(client.await_response(5, &mut updates)["result"]["stopReason"], "end_turn");
    let fresh = &updates[before..];

    let reply = agent_texts(fresh)
        .into_iter()
        .find(|t| t.contains("compacted:"))
        .unwrap_or_else(|| panic!("no compacted reply in {fresh:?}"));
    let after: u64 = reply
        .split("-> ")
        .nth(1)
        .and_then(|part| part.trim_end_matches(" tokens").parse().ok())
        .unwrap_or_else(|| panic!("no size after the arrow in {reply}"));
    let usage = usage_updates(fresh);
    assert_eq!(usage.len(), 1, "{fresh:?}");
    assert_eq!(usage[0]["params"]["update"]["used"], after);
    assert_eq!(usage[0]["params"]["update"]["size"], 200_000);
    assert!(usage[0]["params"]["update"].get("cost").is_none(), "{:?}", usage[0]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn usage_command_reports_the_session_counts_under_acp() {
    // /usage through ACP: the session's counts travel with the session,
    // so the reply carries every prompt's requests — with and without
    // usage — not zeros.
    let dir = tmpdir("usage-cmd-acp");
    let mock = common::MockProvider::start(vec![
        common::text_response_with_usage("done one", 1000, 100),
        text_response("done two"),
    ]);
    let mut cfg = mock.config_json();
    cfg["models"]["mock"]["context_window"] = json!(200_000);
    let config = write_config(&dir, &cfg);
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
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "task one" } ] }),
    );
    assert_eq!(client.await_response(3, &mut updates)["result"]["stopReason"], "end_turn");
    client.request(
        4,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "task two" } ] }),
    );
    assert_eq!(client.await_response(4, &mut updates)["result"]["stopReason"], "end_turn");

    client.request(
        5,
        "session/prompt",
        json!({ "sessionId": session_id, "prompt": [ { "type": "text", "text": "/usage" } ] }),
    );
    assert_eq!(client.await_response(5, &mut updates)["result"]["stopReason"], "end_turn");
    let reply = agent_texts(&updates)
        .into_iter()
        .find(|t| t.contains("requests:"))
        .expect("the /usage reply");
    assert!(
        reply.contains("requests: 2 (1000 input tokens, 100 output tokens, 1 without usage)"),
        "{reply}"
    );
    // The limit is the smaller of 200000 - 16384 and floor(0.85 * 200000).
    assert!(reply.contains("compaction limit: 170000 tokens"), "{reply}");
    assert!(reply.contains("model: mock (mock-model)"), "{reply}");
    assert!(reply.contains("counts are in memory: they cover this process only; a resume starts from zero"), "{reply}");
    let _ = std::fs::remove_dir_all(&dir);
}
