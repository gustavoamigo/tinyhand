//! Session commands in the interactive CLI: recognition, the replies, and
//! the effort they set on later requests. Single-shot mode takes no
//! commands: there every argument is the prompt.

mod common;

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use common::{text_response, write_config};
use serde_json::json;

fn tinyhand_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tinyhand")
}

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("th-cmd-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Run the interactive CLI: every input line goes to stdin, then stdin
/// closes and the process ends.
fn run_repl(cwd: &Path, config: &Path, lines: &[&str]) -> std::process::Output {
    let mut child = Command::new(tinyhand_bin())
        .current_dir(cwd)
        .env("TINYHAND_CONFIG", config)
        .env("HOME", cwd)
        .env_remove("TINYHAND_MODEL")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        for line in lines {
            writeln!(stdin, "{line}").unwrap();
        }
    }
    child.wait_with_output().unwrap()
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

/// The session transcript in `dir`.
fn session_jsonl(dir: &Path) -> std::path::PathBuf {
    std::fs::read_dir(dir.join(".tinyhand/sessions"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().map(|x| x == "jsonl").unwrap_or(false))
        .expect("no session transcript")
}

#[test]
fn repl_commands_never_reach_the_model_or_the_transcript() {
    let dir = tmpdir("recognition");
    let mock = common::MockProvider::start(vec![
        text_response("the hosts file is fine"),
        text_response("ok"),
    ]);
    let mut cfg = mock.config_json();
    cfg["models"]["other"] = json!({ "provider": "mock", "id": "other-model" });
    let config = write_config(&dir, &cfg);

    let out = run_repl(
        &dir,
        &config,
        &[
            "/model",                // a command: replied locally
            "/etc/hosts is wrong",   // starts with a slash, but not a command
            "hi",
        ],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    // The command's reply: the current model, effort and aliases.
    assert!(stdout.contains("model: mock (mock-model)"), "{stdout}");
    assert!(stdout.contains("effort: none"), "{stdout}");
    assert!(stdout.contains("aliases: mock, other"), "{stdout}");
    // The non-command line went to the model and got its reply.
    assert!(stdout.contains("the hosts file is fine"), "{stdout}");
    assert!(stdout.contains("ok"), "{stdout}");

    // Two provider requests: the two non-command lines. The command's line
    // and reply are in neither request nor transcript.
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 2, "{:?}", reqs);
    let first = reqs[0]["messages"][1]["content"].as_str().unwrap();
    assert!(first.ends_with("/etc/hosts is wrong\n"), "{first}");
    // The second request carries the conversation; its last user message
    // is the "hi" line.
    let msgs2 = reqs[1]["messages"].as_array().unwrap();
    let last_user = msgs2.iter().rev().find(|m| m["role"] == "user").unwrap();
    let second = last_user["content"].as_str().unwrap();
    assert_eq!(second, "hi");
    for req in &reqs {
        let all = req.to_string();
        assert!(!all.contains("/model"), "the command line reached a request: {all}");
        assert!(!all.contains("aliases:"), "the command reply reached a request: {all}");
    }
    let msgs = common::read_jsonl(&session_jsonl(&dir));
    let transcript = serde_json::to_string(&msgs).unwrap();
    assert!(!transcript.contains("/model"), "the command line reached the transcript");
    assert!(!transcript.contains("aliases:"), "the command reply reached the transcript");
    assert!(transcript.contains("/etc/hosts is wrong"), "{transcript}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn repl_model_command_sets_effort_and_resets_it_on_switch() {
    let dir = tmpdir("effort");
    let mock = common::MockProvider::start(vec![
        text_response("one"),
        text_response("two"),
        text_response("three"),
        text_response("four"),
        text_response("five"),
    ]);
    let mut cfg = mock.config_json();
    cfg["models"]["mock"]["reasoning_effort"] = json!("high");
    cfg["models"]["other"] =
        json!({ "provider": "mock", "id": "other-model", "reasoning_effort": "xhigh" });
    cfg["models"]["plain"] = json!({ "provider": "mock", "id": "plain-model" });
    let config = write_config(&dir, &cfg);

    let out = run_repl(
        &dir,
        &config,
        &[
            "first",          // the configured effort goes out unchanged
            "/model other",   // switch: the effort resets to xhigh
            "second",
            "/model low",     // an effort value alone sets the effort
            "third",
            "/model plain",   // switch to a model without an effort setting
            "fourth",
            "/model mock medium", // alias plus effort: switch and set it
            "fifth",
        ],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let reqs = mock.requests();
    assert_eq!(reqs.len(), 5, "{:?}", reqs);
    assert_eq!(reqs[0]["reasoning_effort"], json!("high"));
    // Switching model resets the effort to the new model's configured value.
    assert_eq!(reqs[1]["model"], json!("other-model"));
    assert_eq!(reqs[1]["reasoning_effort"], json!("xhigh"));
    // An effort value alone sets the effort.
    assert_eq!(reqs[2]["model"], json!("other-model"));
    assert_eq!(reqs[2]["reasoning_effort"], json!("low"));
    // A model without reasoning_effort sends no effort at all.
    assert_eq!(reqs[3]["model"], json!("plain-model"));
    assert!(reqs[3].get("reasoning_effort").is_none(), "{:?}", reqs[3]);
    // Alias plus effort switches the model and sets the effort.
    assert_eq!(reqs[4]["model"], json!("mock-model"));
    assert_eq!(reqs[4]["reasoning_effort"], json!("medium"));

    let stdout = String::from_utf8_lossy(&out.stdout);
    // The switch reset the effort to the new model's configured value.
    assert!(stdout.contains("model: other (other-model)\neffort: xhigh"), "{stdout}");
    // The model without an effort setting has none.
    assert!(stdout.contains("model: plain (plain-model)\neffort: none"), "{stdout}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn repl_model_command_refusals_and_usage() {
    let dir = tmpdir("refusals");
    let mock = common::MockProvider::start(vec![]);
    let mut cfg = mock.config_json();
    cfg["models"]["mock"]["reasoning_effort"] = json!("high");
    cfg["models"]["other"] = json!({ "provider": "mock", "id": "other-model" });
    let config = write_config(&dir, &cfg);

    let out = run_repl(
        &dir,
        &config,
        &[
            "/model bogus",           // an unknown alias
            "/model mock bogus",      // an effort the model does not take
            "/model other low",       // other has no effort setting
            "/model mock high extra", // unknown arguments
        ],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    // Refusals name the valid ones.
    assert!(
        stdout.contains("unknown model 'bogus'; valid models: mock, other; valid efforts: low, medium, high"),
        "{stdout}"
    );
    assert!(
        stdout.contains("unknown effort 'bogus'; valid efforts: low, medium, high"),
        "{stdout}"
    );
    assert!(stdout.contains("model 'other' sets no reasoning effort"), "{stdout}");
    // Unknown arguments get a one-line usage reply, not an error.
    assert!(stdout.contains("usage: /model [alias [effort]]"), "{stdout}");
    // None of it reached the model or a transcript.
    assert!(mock.requests().is_empty(), "a command reached the model");
    assert!(!dir.join(".tinyhand/sessions").join("x").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn single_shot_takes_no_commands() {
    let dir = tmpdir("single");
    let mock = common::MockProvider::start(vec![text_response("model command as text")]);
    let config = write_config(&dir, &mock.config_json());

    let out = run_cli(&dir, &config, &["/model"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("model command as text"), "{stdout}");
    // The line went to the model as the prompt, and into the transcript.
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 1);
    let first = reqs[0]["messages"][1]["content"].as_str().unwrap();
    assert!(first.ends_with("/model\n"), "{first}");
    let msgs = common::read_jsonl(&session_jsonl(&dir));
    assert!(msgs[1]["content"].as_str().unwrap().ends_with("/model\n"));
    let _ = std::fs::remove_dir_all(&dir);
}
