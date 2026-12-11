//! End-to-end tests against the local model server
//! (http://127.0.0.1:8094, model qwen4-35b-a3b-unsloth-ud-iq4_xs).
//! Skipped automatically when the server is unreachable.

mod common;

use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use common::{local_model_available, write_config};
use serde_json::json;

fn local_config(dir: &std::path::Path) -> std::path::PathBuf {
    write_config(
        dir,
        &json!({
            "default_model": "qwen",
            "providers": {
                "local": {
                    "wire": "openai",
                    "url": "http://127.0.0.1:8094/v1/chat/completions",
                    "api_key_env": null
                }
            },
            "models": {
                "qwen": { "provider": "local", "id": "qwen4-35b-a3b-unsloth-ud-iq4_xs" }
            }
        }),
    )
}

fn uniq(tag: &str) -> String {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    format!("{tag}-{}-{nanos}", std::process::id())
}

#[test]
fn e2e_single_shot_uses_bash_to_create_file() {
    let _guard = common::e2e_lock();
    if !local_model_available() {
        eprintln!("skipping: local model server not reachable on 127.0.0.1:8094");
        return;
    }
    let dir = std::env::temp_dir().join(uniq("th-e2e"));
    std::fs::create_dir_all(&dir).unwrap();
    let config = local_config(&dir);
    let marker = uniq("e2e-marker");

    let out = Command::new(env!("CARGO_BIN_EXE_tinyhand"))
        .args([
            "--session",
            dir.join("session.jsonl").to_str().unwrap(),
            &format!(
                "Use the bash tool exactly once to create a file named {marker}.txt \
                 in the current directory containing the text {marker}. Then reply with a \
                 one-line summary. Do not ask questions."
            ),
        ])
        .current_dir(&dir)
        .env("TINYHAND_CONFIG", &config)
        .env_remove("TINYHAND_MODEL")
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let content = std::fs::read_to_string(dir.join(format!("{marker}.txt")))
        .unwrap_or_else(|e| panic!("model did not create the file: {e}"));
    assert!(content.contains(&marker), "file content: {content}");

    // The session context must record the whole exchange.
    let msgs = common::read_jsonl(&dir.join("session.jsonl"));
    assert!(msgs.iter().any(|m| m["role"] == "tool"));
    assert!(msgs.iter().any(|m| m["role"] == "assistant" && m["tool_calls"].is_array()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn e2e_model_can_inspect_and_summarize_its_own_context() {
    let _guard = common::e2e_lock();
    if !local_model_available() {
        eprintln!("skipping: local model server not reachable on 127.0.0.1:8094");
        return;
    }
    let dir = std::env::temp_dir().join(uniq("th-e2e2"));
    std::fs::create_dir_all(&dir).unwrap();
    let config = local_config(&dir);

    // First turn: something to remember.
    let out = Command::new(env!("CARGO_BIN_EXE_tinyhand"))
        .args([
            "--session",
            dir.join("s.jsonl").to_str().unwrap(),
            "Use bash to write the secret word pineapple into a file called note.txt. \
             Then reply with exactly: remembered.",
        ])
        .current_dir(&dir)
        .env("TINYHAND_CONFIG", &config)
        .env_remove("TINYHAND_MODEL")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    // Second turn on the same session: the model should recall from context.
    let out2 = Command::new(env!("CARGO_BIN_EXE_tinyhand"))
        .args([
            "--session",
            dir.join("s.jsonl").to_str().unwrap(),
            "Without using any tools, answer: what secret word did I ask you to write? \
             Reply with just the word.",
        ])
        .current_dir(&dir)
        .env("TINYHAND_CONFIG", &config)
        .env_remove("TINYHAND_MODEL")
        .output()
        .unwrap();
    assert!(out2.status.success());
    let stdout = String::from_utf8_lossy(&out2.stdout).to_lowercase();
    assert!(stdout.contains("pineapple"), "model forgot the session: {stdout}");
    let _ = std::fs::remove_dir_all(&dir);
}
