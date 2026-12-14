//! Request-level integration tests against the recording mock provider:
//! the measured request settings, cut-off handling, retries, bash timeout
//! and middle truncation, view_image, and compaction.

mod common;

use std::path::Path;
use std::process::Command;

use common::{bash_response, text_response, write_config};
use serde_json::{json, Value};

const TOOLS_JSON: &str = include_str!("../prompts/tools.json");
const SYSTEM_PROMPT: &str = include_str!("../prompts/system.md");
const COMPACT_SYSTEM: &str = include_str!("../prompts/compaction/system.md");
const COMPACT_PREFIX: &str = include_str!("../prompts/compaction/prefix.md");
const COMPACT_SUFFIX: &str = include_str!("../prompts/compaction/suffix.md");
const COMPACT_SPLIT_FORMAT: &str = include_str!("../prompts/compaction/split_format.md");

fn tinyhand_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tinyhand")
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

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("th-req-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn session_file(dir: &Path) -> std::path::PathBuf {
    std::fs::read_dir(dir.join(".tinyhand/sessions"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().map(|x| x == "jsonl").unwrap_or(false))
        .expect("no session file")
}

/// A config whose model carries the measured request settings.
fn measured_config(mock: &common::MockProvider, dir: &Path) -> std::path::PathBuf {
    let mut cfg = mock.config_json();
    cfg["models"]["mock"]["reasoning_effort"] = json!("high");
    cfg["models"]["mock"]["max_output_tokens"] = json!(32768);
    cfg["models"]["mock"]["context_window"] = json!(262144);
    write_config(dir, &cfg)
}

#[test]
fn request_body_matches_the_measured_settings() {
    let dir = tmpdir("measured");
    let mock = common::MockProvider::start(vec![text_response("hi there")]);
    let config = measured_config(&mock, &dir);
    let out = run_cli(&dir, &config, &["hello"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let reqs = mock.requests();
    assert_eq!(reqs.len(), 1);
    let req = &reqs[0];
    assert_eq!(req["reasoning_effort"], "high");
    assert_eq!(req["max_tokens"], 32768);
    assert_eq!(req["stream"], false);
    // The tool schemas are exactly prompts/tools.json (CLI mode: bash and
    // view_image; ask_user is only registered under ACP form elicitation).
    let expected_tools: Value = serde_json::from_str(TOOLS_JSON).unwrap();
    let expected: Vec<Value> = expected_tools
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["function"]["name"] != "ask_user")
        .cloned()
        .collect();
    assert_eq!(req["tools"], Value::Array(expected));
    // The system prompt is the measured text and nothing else.
    assert_eq!(req["messages"][0]["role"], "system");
    assert_eq!(req["messages"][0]["content"], SYSTEM_PROMPT);
    // The environment block is the first user message, followed by the task.
    assert_eq!(req["messages"][1]["role"], "user");
    let first = req["messages"][1]["content"].as_str().unwrap();
    assert!(first.starts_with("<context>\n<environment>\ncwd: "), "{first}");
    assert!(first.contains("transcript: "), "{first}");
    assert!(first.ends_with("hello\n"), "{first}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reasoning_content_is_sent_back_on_later_requests() {
    let dir = tmpdir("reasoning");
    let mock = common::MockProvider::start(vec![
        common::reasoning_bash_response("c1", "echo hi", "let me think about this"),
        text_response("done"),
    ]);
    let mut cfg = mock.config_json();
    // A qwen-style model id: reasoning_content goes back on later requests.
    cfg["models"]["mock"]["id"] = json!("qwen4-35b-a3b-unsloth-ud-iq4_xs");
    let config = write_config(&dir, &cfg);
    let out = run_cli(&dir, &config, &["go"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 2);
    // The assistant message of the first turn carries reasoning_content back.
    let msgs = reqs[1]["messages"].as_array().unwrap();
    let assistant = msgs.iter().find(|m| m["role"] == "assistant" && m["tool_calls"].is_array());
    let assistant = assistant.expect("assistant tool-call message");
    assert_eq!(assistant["reasoning_content"], "let me think about this");
    // And it is stored in context.jsonl.
    let msgs = common::read_jsonl(&session_file(&dir));
    assert!(msgs.iter().any(|m| m["reasoning_content"] == "let me think about this"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cut_off_reply_with_a_truncated_tool_call_gets_the_note_and_continues() {
    let dir = tmpdir("cut-off");
    // A reply cut at the cap whose tool call arguments are truncated JSON.
    let truncated = json!({
        "choices": [ { "message": {
            "role": "assistant", "content": null,
            "tool_calls": [ { "id": "c1", "type": "function",
                "function": { "name": "bash", "arguments": "{\"command\": \"ec" } } ]
        }, "finish_reason": "length" } ]
    });
    let mock = common::MockProvider::start(vec![truncated, text_response("recovered")]);
    let config = write_config(&dir, &mock.config_json());
    let out = run_cli(&dir, &config, &["go"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("recovered"));
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 2, "the cut-off reply must not end the turn");
    // The second request carries the harness note as user text.
    let msgs = reqs[1]["messages"].as_array().unwrap();
    assert!(
        msgs.iter().any(|m| m["role"] == "user"
            && m["content"] == "[harness] the model response was cut off: {\"reason\": \"length\"}"),
        "{msgs:?}"
    );
    // The incomplete tool call was dropped: no tool message, no bash run.
    let ctx = common::read_jsonl(&session_file(&dir));
    assert!(!ctx.iter().any(|m| m["role"] == "tool"), "{ctx:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cut_off_reply_with_a_complete_tool_call_runs_it_and_adds_the_note() {
    let dir = tmpdir("cut-off-valid");
    let cut_with_call = json!({
        "choices": [ { "message": {
            "role": "assistant", "content": null,
            "tool_calls": [ { "id": "c1", "type": "function",
                "function": { "name": "bash",
                    "arguments": json!({ "command": "echo cut-ok > cutmarker.txt" }).to_string() } } ]
        }, "finish_reason": "length" } ]
    });
    let mock = common::MockProvider::start(vec![cut_with_call, text_response("done")]);
    let config = write_config(&dir, &mock.config_json());
    let out = run_cli(&dir, &config, &["go"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(dir.join("cutmarker.txt").is_file(), "the complete tool call must run");
    let ctx = common::read_jsonl(&session_file(&dir));
    // Tool result first, then the note.
    let tool_idx = ctx.iter().position(|m| m["role"] == "tool").unwrap();
    let note_idx = ctx
        .iter()
        .position(|m| m["role"] == "user" && m["content"] == "[harness] the model response was cut off: {\"reason\": \"length\"}")
        .expect("note missing");
    assert!(note_idx > tool_idx, "{ctx:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn empty_reply_is_retried_twice_then_fails() {
    let dir = tmpdir("empty");
    let mock = common::MockProvider::start(vec![
        common::empty_response(),
        common::empty_response(),
        text_response("third time"),
    ]);
    let config = write_config(&dir, &mock.config_json());
    let out = run_cli(&dir, &config, &["go"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("third time"));
    assert_eq!(mock.requests().len(), 3);
    let _ = std::fs::remove_dir_all(&dir);

    let dir2 = tmpdir("empty-fail");
    let mock2 = common::MockProvider::start(vec![
        common::empty_response(),
        common::empty_response(),
        common::empty_response(),
    ]);
    let config2 = write_config(&dir2, &mock2.config_json());
    let out2 = run_cli(&dir2, &config2, &["go"]);
    assert!(!out2.status.success());
    assert!(String::from_utf8_lossy(&out2.stderr).contains("3 consecutive responses"));
    let _ = std::fs::remove_dir_all(&dir2);
}

#[test]
fn empty_reply_reasons_go_to_stderr_and_to_the_error() {
    // Cut off at the output limit while reasoning.
    let dir = tmpdir("empty-cut");
    let mock = common::MockProvider::start(vec![
        common::cut_off_empty_response("thinking"),
        common::cut_off_empty_response("thinking"),
        common::cut_off_empty_response("thinking"),
    ]);
    let mut cfg = mock.config_json();
    cfg["models"]["mock"]["max_output_tokens"] = json!(32768);
    let config = write_config(&dir, &cfg);
    let out = run_cli(&dir, &config, &["go"]);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success());
    assert!(
        stderr.contains("tinyhand: empty reply 1 of 3: cut off at the output limit (32768 tokens) after 8 characters of reasoning"),
        "{stderr}"
    );
    assert!(
        stderr.contains("tinyhand: empty reply 2 of 3: cut off at the output limit (32768 tokens) after 8 characters of reasoning"),
        "{stderr}"
    );
    assert!(
        stderr.contains("the model returned no assistant text or tool calls in 3 consecutive responses (3 cut off at the output limit of 32768 tokens while reasoning); no final answer was received"),
        "{stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);

    // Reasoning, and no cut.
    let dir2 = tmpdir("empty-reasoning");
    let mock2 = common::MockProvider::start(vec![
        common::reasoning_empty_response("thinking"),
        common::reasoning_empty_response("thinking"),
        common::reasoning_empty_response("thinking"),
    ]);
    let config2 = write_config(&dir2, &mock2.config_json());
    let out2 = run_cli(&dir2, &config2, &["go"]);
    let stderr2 = String::from_utf8_lossy(&out2.stderr).into_owned();
    assert!(!out2.status.success());
    assert!(
        stderr2.contains("tinyhand: empty reply 1 of 3: 8 characters of reasoning and no answer"),
        "{stderr2}"
    );
    assert!(
        stderr2.contains("(3 8 characters of reasoning and no answer)"),
        "{stderr2}"
    );
    let _ = std::fs::remove_dir_all(&dir2);

    // Nothing at all.
    let dir3 = tmpdir("empty-nothing");
    let mock3 = common::MockProvider::start(vec![
        common::empty_response(),
        common::empty_response(),
        common::empty_response(),
    ]);
    let config3 = write_config(&dir3, &mock3.config_json());
    let out3 = run_cli(&dir3, &config3, &["go"]);
    let stderr3 = String::from_utf8_lossy(&out3.stderr).into_owned();
    assert!(!out3.status.success());
    assert!(stderr3.contains("tinyhand: empty reply 1 of 3: nothing returned"), "{stderr3}");
    assert!(stderr3.contains("(3 nothing returned)"), "{stderr3}");
    let _ = std::fs::remove_dir_all(&dir3);
}

#[test]
fn mixed_empty_reply_reasons_are_named_in_the_error() {
    let dir = tmpdir("empty-mixed");
    let mock = common::MockProvider::start(vec![
        common::cut_off_empty_response("abc"),
        common::reasoning_empty_response("hello there"),
        common::empty_response(),
    ]);
    let mut cfg = mock.config_json();
    cfg["models"]["mock"]["max_output_tokens"] = json!(4096);
    let config = write_config(&dir, &cfg);
    let out = run_cli(&dir, &config, &["go"]);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success());
    assert!(
        stderr.contains("tinyhand: empty reply 1 of 3: cut off at the output limit (4096 tokens) after 3 characters of reasoning"),
        "{stderr}"
    );
    assert!(
        stderr.contains("tinyhand: empty reply 2 of 3: 11 characters of reasoning and no answer"),
        "{stderr}"
    );
    assert!(
        stderr.contains("the model returned no assistant text or tool calls in 3 consecutive responses (1 cut off at the output limit of 4096 tokens while reasoning, 1 11 characters of reasoning and no answer, 1 nothing returned); no final answer was received"),
        "{stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn server_errors_are_retried_with_backoff() {
    let dir = tmpdir("retry");
    let mock = common::MockProvider::start_with(vec![
        common::Canned::Status { code: 500, body: "{}".into(), retry_after: None },
        common::Canned::Status { code: 429, body: "{}".into(), retry_after: None },
        common::Canned::Json(text_response("after retries")),
    ]);
    let config = write_config(&dir, &mock.config_json());
    let out = run_cli(&dir, &config, &["go"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("after retries"));
    assert_eq!(mock.requests().len(), 3);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bash_timeout_s_kills_the_command_and_reports_it() {
    let dir = tmpdir("bash-timeout");
    let slow = json!({
        "choices": [ { "message": {
            "role": "assistant", "content": null,
            "tool_calls": [ { "id": "c1", "type": "function",
                "function": { "name": "bash",
                    "arguments": json!({ "command": "sleep 30", "timeout_s": 1, "description": "Sleep" }).to_string() } } ]
        }, "finish_reason": "tool_calls" } ]
    });
    let mock = common::MockProvider::start(vec![slow, text_response("noted")]);
    let config = write_config(&dir, &mock.config_json());
    let out = run_cli(&dir, &config, &["go"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let ctx = common::read_jsonl(&session_file(&dir));
    let tool = ctx.iter().find(|m| m["role"] == "tool").expect("tool message");
    assert_eq!(tool["content"], "[killed after 1s timeout]");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bash_output_is_cut_in_the_middle_and_names_the_full_file() {
    let dir = tmpdir("bash-cut");
    let mock = common::MockProvider::start(vec![
        bash_response("c1", "head -c 100000 /dev/zero | tr '\\0' 'x'"),
        text_response("noted"),
    ]);
    let config = write_config(&dir, &mock.config_json());
    let out = run_cli(&dir, &config, &["go"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let ctx = common::read_jsonl(&session_file(&dir));
    let tool = ctx.iter().find(|m| m["role"] == "tool").expect("tool message");
    let content = tool["content"].as_str().unwrap();
    assert!(content.contains("chars truncated; full output: "), "{content}");
    assert!(content.contains("[exit 0, "), "{content}");
    // The full output is on disk next to the session file.
    let session = session_file(&dir);
    let out_file = session.with_extension("").join("out/1.txt");
    assert!(out_file.is_file(), "full output file missing: {}", out_file.display());
    let full = std::fs::metadata(&out_file).unwrap().len();
    assert!(full >= 100_000, "full output too small: {full}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A minimal 1x1 PNG (base64), decoded by the test's own helper.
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

#[test]
fn view_image_rides_in_a_user_message_after_the_results() {
    let dir = tmpdir("view-image");
    std::fs::write(dir.join("shot.png"), decode_base64(PNG_B64)).unwrap();
    let mock = common::MockProvider::start(vec![
        common::view_image_response("v1", "shot.png"),
        text_response("it is a pixel"),
    ]);
    let config = write_config(&dir, &mock.config_json());
    let out = run_cli(&dir, &config, &["look"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 2);
    let msgs = reqs[1]["messages"].as_array().unwrap();
    // The tool result says the image follows...
    let tool = msgs.iter().find(|m| m["role"] == "tool").expect("tool message");
    assert!(tool["content"].as_str().unwrap().starts_with("Attached: shot.png"), "{tool}");
    // ...and a user message right after carries the image as a data URL.
    let image_msg = msgs
        .iter()
        .find(|m| m["role"] == "user" && m["content"].is_array())
        .expect("image user message");
    let parts = image_msg["content"].as_array().unwrap();
    assert_eq!(parts[0], json!({ "type": "text", "text": "[harness] view_image: shot.png" }));
    let url = parts[1]["image_url"]["url"].as_str().unwrap();
    assert!(url.starts_with("data:image/png;base64,"), "{url}");
    // The context stores it too.
    let ctx = common::read_jsonl(&session_file(&dir));
    assert!(ctx.iter().any(|m| m["role"] == "user" && m["content"].is_array()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn compaction_triggers_and_the_next_request_starts_with_the_summary() {
    let dir = tmpdir("compact");
    let mock = common::MockProvider::start(vec![
        // Turn 1: a bash call whose result is big enough to matter.
        bash_response("c1", "echo aaaaabbbbbcccccdddddeeeeefffffggggg > /dev/null; echo aaaaabbbbbcccccdddddeeeeefffffggggg"),
        // The summary request.
        text_response("The user asked for a task; early progress: none."),
        // The real request after compaction.
        text_response("all done"),
    ]);
    let mut cfg = mock.config_json();
    cfg["compaction"] = json!({ "threshold_tokens": 50, "keep_recent_tokens": 10, "keep_context": false });
    let config = write_config(&dir, &cfg);
    let out = run_cli(&dir, &config, &["do the task"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("all done"));

    let reqs = mock.requests();
    assert_eq!(reqs.len(), 3, "expected: real, summary, real: {reqs:?}");
    // Request 2 is the summary request: the compaction system prompt, no
    // tools, and the conversation wrapped for summarization.
    let summary_req = &reqs[1];
    assert_eq!(summary_req["messages"][0]["role"], "system");
    assert_eq!(summary_req["messages"][0]["content"], COMPACT_SYSTEM);
    assert!(summary_req.get("tools").is_none(), "the summary request carries no tools");
    let content = summary_req["messages"][1]["content"].as_str().unwrap();
    assert!(content.starts_with("<conversation>\n"), "{content}");
    assert!(content.ends_with(COMPACT_SPLIT_FORMAT), "{content}");
    // Request 3 starts with the summary prefix as its first user message.
    let msgs = reqs[2]["messages"].as_array().unwrap();
    let first_user = msgs[1]["content"].as_str().unwrap();
    assert!(first_user.starts_with(COMPACT_PREFIX), "{first_user}");
    assert!(first_user.contains("The user asked for a task"), "{first_user}");
    assert!(first_user.ends_with(COMPACT_SUFFIX), "{first_user}");
    // The transcript was rewritten and the original archived next to it.
    let session = session_file(&dir);
    let ctx = common::read_jsonl(&session);
    assert!(ctx.iter().any(|m| m["role"] == "user" && m["content"].as_str().unwrap_or("").starts_with(COMPACT_PREFIX)));
    let archive = session.with_extension("").join("compaction-0001.json");
    assert!(archive.is_file(), "original transcript not archived: {}", archive.display());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn system_prompt_file_replaces_the_builtin_prompt() {
    let dir = tmpdir("sysfile");
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    let custom = "Custom system prompt for this run.\n";
    std::fs::write(dir.join("custom-prompt.md"), custom).unwrap();
    let mut cfg = mock.config_json();
    cfg["system_prompt_file"] = json!("custom-prompt.md");
    let config = write_config(&dir, &cfg);
    let out = run_cli(&dir, &config, &["go"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let reqs = mock.requests();
    assert_eq!(reqs[0]["messages"][0]["content"], custom);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn environment_file_replaces_the_builtin_template() {
    // The benchmark rig sends the first user message Freehand sent in the
    // measured runs, byte for byte: "<environment>\n...\n</environment>\n\n"
    // + task + "\n". The rig's file is exactly that text with {task} in
    // place of the task.
    let dir = tmpdir("envfile");
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    let template = "<environment>\ncwd: /app (the task's container; you are root)\n</environment>\n\n{task}\n";
    std::fs::write(dir.join("env.md"), template).unwrap();
    let mut cfg = mock.config_json();
    cfg["environment_file"] = json!("env.md");
    let config = write_config(&dir, &cfg);
    let out = run_cli(&dir, &config, &["do the task"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let reqs = mock.requests();
    let first = reqs[0]["messages"][1]["content"].as_str().unwrap();
    // Byte equality, including the trailing newline.
    assert_eq!(
        first,
        "<environment>\ncwd: /app (the task's container; you are root)\n</environment>\n\ndo the task\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn missing_environment_file_is_a_clear_error() {
    let dir = tmpdir("envfile-missing");
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    let mut cfg = mock.config_json();
    cfg["environment_file"] = json!("nope.md");
    let config = write_config(&dir, &cfg);
    let out = run_cli(&dir, &config, &["go"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("environment_file"), "{stderr}");
    assert!(stderr.contains("nope.md"), "{stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}
