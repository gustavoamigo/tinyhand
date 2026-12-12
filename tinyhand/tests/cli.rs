//! CLI-mode integration tests against an in-process mock provider.

mod common;

use std::path::Path;
use std::process::Command;

use common::{bash_response, text_response, write_config};
use serde_json::Value;

fn tinyhand_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tinyhand")
}

/// The session transcript in `dir` (the sessions dir also holds the
/// session's `out/` directory with the full bash outputs).
fn session_jsonl(dir: &Path) -> std::path::PathBuf {
    std::fs::read_dir(dir.join(".tinyhand/sessions"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().map(|x| x == "jsonl").unwrap_or(false))
        .expect("no session transcript")
}

fn run_cli(cwd: &Path, config: &Path, args: &[&str]) -> std::process::Output {
    Command::new(tinyhand_bin())
        .args(args)
        .current_dir(cwd)
        .env("TINYHAND_CONFIG", config)
        .env("HOME", cwd)
        .env_remove("TINYHAND_MODEL")
        .output()
        .unwrap()
}

#[test]
fn single_shot_runs_bash_tool_and_persists_context() {
    let dir = std::env::temp_dir().join(format!("th-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mock = common::MockProvider::start(vec![
        bash_response("c1", "echo from-bash > marker.txt && cat marker.txt"),
        text_response("All done."),
    ]);
    let config = write_config(&dir, &mock.config_json());

    let out = run_cli(&dir, &config, &["create marker.txt"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    // Item G: the session path is announced on stderr so users can resume.
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("tinyhand: session:"), "{stderr}");
    assert!(stderr.contains(".tinyhand/sessions"), "{stderr}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("All done."), "stdout: {stdout}");
    assert!(dir.join("marker.txt").is_file(), "bash tool did not run");
    assert_eq!(std::fs::read_to_string(dir.join("marker.txt")).unwrap().trim(), "from-bash");

    // context.jsonl: system, user, assistant(tool_calls), tool, assistant(text)
    let session = session_jsonl(&dir);
    let msgs = common::read_jsonl(&session);
    let roles: Vec<&str> = msgs.iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, vec!["system", "user", "assistant", "tool", "assistant"]);
    assert!(msgs[2]["tool_calls"][0]["function"]["name"] == "bash");
    assert!(msgs[3]["content"].as_str().unwrap().contains("from-bash"));
    // The system prompt is the measured bare-accurate text, byte for byte.
    assert_eq!(
        msgs[0]["content"].as_str().unwrap(),
        "You are a coding agent. You run inside a minimal framework: one loop that sends this conversation to you, \
         executes the tools you call, and appends their results. Nothing else is decided for you. How you approach \
         the task is yours to manage. We do not restrict how you complete the task; your goal is to complete it as \
         accurately as possible, giving it your best effort.\n\nTools: bash, view_image.\n\nWhen the task is done, \
         reply without calling a tool: that reply ends the task, so say what was produced and where.\n"
    );
    // The environment block is the first user message, followed by the task.
    let first_user = msgs[1]["content"].as_str().unwrap();
    assert!(first_user.starts_with("<context>\n<environment>\ncwd: "), "{first_user}");
    assert!(first_user.contains("transcript: "), "{first_user}");
    assert!(first_user.ends_with("create marker.txt\n"), "{first_user}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn session_flag_targets_and_resumes_context() {
    let dir = std::env::temp_dir().join(format!("th-cli2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let session_path = dir.join("custom.jsonl");
    let mock = common::MockProvider::start(vec![text_response("first"), text_response("second")]);
    let config = write_config(&dir, &mock.config_json());

    let out = run_cli(&dir, &config, &["--session", session_path.to_str().unwrap(), "hello"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(session_path.is_file());
    assert_eq!(common::read_jsonl(&session_path).len(), 3); // system + user + assistant

    // Resume: the second run must see the first conversation in context.
    let out2 = run_cli(&dir, &config, &["--session", session_path.to_str().unwrap(), "again"]);
    assert!(out2.status.success());
    let msgs = common::read_jsonl(&session_path);
    assert_eq!(msgs.len(), 5);
    assert!(msgs[1]["content"].as_str().unwrap().contains("hello"));
    assert!(msgs[3]["content"].as_str().unwrap().contains("again"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn model_flag_selects_alias() {
    let dir = std::env::temp_dir().join(format!("th-cli3-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    let mut cfg = mock.config_json();
    // Add a second alias pointing at the same provider.
    cfg["models"]["other"] = serde_json::json!({ "provider": "mock", "id": "mock-model" });
    let config = write_config(&dir, &cfg);

    let out = run_cli(&dir, &config, &["-m", "other", "hi"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let bad = run_cli(&dir, &config, &["-m", "nope", "hi"]);
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("unknown model alias"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn turn_survives_more_than_one_hundred_tool_rounds() {
    // The spec ends a turn only when the model stops emitting tool calls;
    // there must be no 100-round cap. 103 tool rounds + a final text reply.
    let dir = std::env::temp_dir().join(format!("th-cli5-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut responses: Vec<Value> = (0..103)
        .map(|i| bash_response(&format!("c{i}"), "echo round"))
        .collect();
    responses.push(text_response("finished long task"));
    let mock = common::MockProvider::start(responses);
    let config = write_config(&dir, &mock.config_json());

    let out = run_cli(&dir, &config, &["long task"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("finished long task"), "{stdout}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tool_error_exit_code_is_reported_to_model() {
    let dir = std::env::temp_dir().join(format!("th-cli4-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mock = common::MockProvider::start(vec![bash_response("c1", "exit 7"), text_response("noted")]);
    let config = write_config(&dir, &mock.config_json());

    let out = run_cli(&dir, &config, &["fail"]);
    assert!(out.status.success());
    let msgs = common::read_jsonl(&session_jsonl(&dir));
    let tool_msg: Value = msgs.iter().find(|m| m["role"] == "tool").unwrap().clone();
    // Freehand's result format: every result ends with [exit {rc}, {secs}s].
    let content = tool_msg["content"].as_str().unwrap();
    assert!(content.contains("[exit 7, "), "{content}");
    let _ = std::fs::remove_dir_all(&dir);
}
