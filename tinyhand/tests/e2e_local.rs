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
        .env("HOME", &dir)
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
        .env("HOME", &dir)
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
        .env("HOME", &dir)
        .env_remove("TINYHAND_MODEL")
        .output()
        .unwrap();
    assert!(out2.status.success());
    let stdout = String::from_utf8_lossy(&out2.stdout).to_lowercase();
    assert!(stdout.contains("pineapple"), "model forgot the session: {stdout}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn e2e_view_image_sends_the_image_to_the_model() {
    // The measured setup had view_image: the model asks for it, the harness
    // reads the file, and the image rides in a user message after the tool
    // results. The assertions are structural (the run must succeed and the
    // image must reach the wire), not about what the model says.
    let _guard = common::e2e_lock();
    if !local_model_available() {
        eprintln!("skipping: local model server not reachable on 127.0.0.1:8094");
        return;
    }
    let dir = std::env::temp_dir().join(uniq("th-e2e3"));
    std::fs::create_dir_all(&dir).unwrap();
    let config = local_config(&dir);
    // A minimal 1x1 PNG.
    std::fs::write(dir.join("shot.png"), decode_base64(PNG_B64)).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_tinyhand"))
        .args([
            "--session",
            dir.join("session.jsonl").to_str().unwrap(),
            "Use the view_image tool exactly once on the file shot.png in the \
             current directory, then reply with one line saying what you saw. \
             Do not ask questions.",
        ])
        .current_dir(&dir)
        .env("TINYHAND_CONFIG", &config)
        .env("HOME", &dir)
        .env_remove("TINYHAND_MODEL")
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let msgs = common::read_jsonl(&dir.join("session.jsonl"));
    // The model may run other tools (ls) before view_image, and may name
    // shot.png by a relative or absolute path, so the view_image result is
    // found among all tool messages: an "Attached:" result naming the file.
    let view_idx = msgs
        .iter()
        .position(|m| {
            let content = m["content"].as_str().unwrap_or("");
            m["role"] == "tool" && content.starts_with("Attached:") && content.contains("shot.png")
        })
        .unwrap_or_else(|| panic!("view_image did not run: {msgs:?}"));
    // The image itself reached the model in the user message that follows the
    // tool results, as a data URL.
    assert!(
        msgs[view_idx + 1..].iter().any(|m| m["role"] == "user"
            && m["content"].as_array().map(|parts| parts.iter().any(|p| {
                p["type"] == "image" && p["data"].is_string()
            })).unwrap_or(false)),
        "the image part is missing from the context: {msgs:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

fn decode_base64(input: &str) -> Vec<u8> {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    let mut acc = 0u32;
    let mut bits = 0;
    for c in input.bytes() {
        if c == b'=' {
            break;
        }
        let v = T.iter().position(|&x| x == c).expect("base64 char");
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}
