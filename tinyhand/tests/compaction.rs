//! Compaction trigger and overflow-recovery tests against the recording
//! mock provider: the prompt sizes the provider reports drive the trigger,
//! the character estimate is the fallback, and a context overflow is
//! recovered from by compacting and retrying once.

mod common;

use std::path::Path;
use std::process::Command;

use common::{bash_response, text_response, write_config};
use serde_json::{json, Value};

const COMPACT_SYSTEM: &str = include_str!("../prompts/compaction/system.md");
const COMPACT_PREFIX: &str = include_str!("../prompts/compaction/prefix.md");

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
    let dir = std::env::temp_dir().join(format!("th-compact-{tag}-{}", std::process::id()));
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

#[test]
fn reported_usage_above_the_threshold_triggers_compaction() {
    // The provider reports 100,000 prompt tokens — far above the 50,000
    // threshold — while the character estimate of the whole context stays
    // far below it. The reported usage must trigger the compaction.
    let dir = tmpdir("usage-trigger");
    let mock = common::MockProvider::start(vec![
        common::bash_response_with_usage("c1", "echo aaaaabbbbbcccccdddddeeeeefffffggggg", 100_000),
        // The summary request.
        text_response("The user asked for a task; early progress: none."),
        // The real request after compaction.
        text_response("all done"),
    ]);
    let mut cfg = mock.config_json();
    cfg["compaction"] = json!({ "threshold_tokens": 50_000, "keep_recent_tokens": 10, "keep_context": false });
    let config = write_config(&dir, &cfg);
    let out = run_cli(&dir, &config, &["do the task"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("all done"));

    let reqs = mock.requests();
    assert_eq!(reqs.len(), 3, "the reported usage must trigger compaction: {reqs:?}");
    // Request 2 is the summary request; request 3 starts with the summary.
    assert_eq!(reqs[1]["messages"][0]["content"], COMPACT_SYSTEM);
    assert!(reqs[1].get("tools").is_none(), "the summary request carries no tools");
    let msgs = reqs[2]["messages"].as_array().unwrap();
    assert!(
        msgs[1]["content"].as_str().unwrap().starts_with(COMPACT_PREFIX),
        "{msgs:?}"
    );
    // The transcript was rewritten and the original archived.
    let session = session_file(&dir);
    assert!(common::read_jsonl(&session)
        .iter()
        .any(|m| m["role"] == "user" && m["content"].as_str().unwrap_or("").starts_with(COMPACT_PREFIX)));
    assert!(session.with_extension("").join("compaction-0001.json").is_file());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn chars_estimate_does_not_trigger_on_the_same_case() {
    // The same setup with compaction.estimate "chars": the character
    // estimate stays below the threshold, so nothing is compacted even
    // though the provider reported 100,000 prompt tokens.
    let dir = tmpdir("chars-no-trigger");
    let mock = common::MockProvider::start(vec![
        common::bash_response_with_usage("c1", "echo aaaaabbbbbcccccdddddeeeeefffffggggg", 100_000),
        text_response("all done"),
    ]);
    let mut cfg = mock.config_json();
    cfg["compaction"] = json!({ "threshold_tokens": 50_000, "keep_recent_tokens": 10, "estimate": "chars" });
    let config = write_config(&dir, &cfg);
    let out = run_cli(&dir, &config, &["do the task"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("all done"));

    let reqs = mock.requests();
    assert_eq!(reqs.len(), 2, "the character estimate alone must not trigger: {reqs:?}");
    for req in &reqs {
        let msgs = req["messages"].as_array().unwrap();
        assert!(
            !msgs.iter().any(|m| m["content"].as_str().unwrap_or("").starts_with(COMPACT_PREFIX)),
            "no summary may appear: {req:?}"
        );
    }
    let session = session_file(&dir);
    assert!(!session.with_extension("").join("compaction-0001.json").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn messages_added_after_the_last_usage_are_counted_by_estimate() {
    // The provider reports 5,000 prompt tokens — below the 12,000
    // threshold on its own. The 40,000-character tool result added since
    // must push the estimate (reported size + estimate of the messages
    // added) over the threshold.
    let dir = tmpdir("usage-added");
    let mock = common::MockProvider::start(vec![
        common::bash_response_with_usage("c1", "head -c 40000 /dev/zero | tr '\\0' 'x'", 5_000),
        text_response("The user asked for a task; early progress: none."),
        text_response("all done"),
    ]);
    let mut cfg = mock.config_json();
    cfg["compaction"] = json!({ "threshold_tokens": 12_000, "keep_recent_tokens": 10 });
    let config = write_config(&dir, &cfg);
    let out = run_cli(&dir, &config, &["do the task"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("all done"));

    let reqs = mock.requests();
    assert_eq!(
        reqs.len(),
        3,
        "the messages added since the report must be counted by estimate: {reqs:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn without_usage_the_estimate_alone_decides() {
    // The mock reports no usage at all: the trigger falls back to the
    // character estimate, which passes the 8,000 threshold once the big
    // tool result is in context (the first request stays below it).
    let dir = tmpdir("no-usage-fallback");
    let mock = common::MockProvider::start(vec![
        bash_response("c1", "head -c 40000 /dev/zero | tr '\\0' 'x'"),
        text_response("The user asked for a task; early progress: none."),
        text_response("all done"),
    ]);
    let mut cfg = mock.config_json();
    cfg["compaction"] = json!({ "threshold_tokens": 8_000, "keep_recent_tokens": 10 });
    let config = write_config(&dir, &cfg);
    let out = run_cli(&dir, &config, &["do the task"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("all done"));

    let reqs = mock.requests();
    assert_eq!(
        reqs.len(),
        3,
        "without usage the character estimate must decide: {reqs:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_context_overflow_compacts_and_retries_once() {
    // The second request fails with a context overflow. The threshold is
    // never reached, so the compaction happens because of the overflow:
    // one summary request, then the retry with the compacted context.
    let dir = tmpdir("overflow-retry");
    let mock = common::MockProvider::start_with(vec![
        bash_response("c1", "echo hi").into(),
        common::context_overflow_status(
            "This model's maximum context length is 100000 tokens. However, your messages resulted in 120000 tokens.",
        ),
        // The summary request for the recovery compaction.
        text_response("The user asked for a task; early progress: none.").into(),
        // The retry with the compacted context succeeds.
        text_response("all done").into(),
    ]);
    let mut cfg = mock.config_json();
    cfg["compaction"] = json!({ "threshold_tokens": 50_000, "keep_recent_tokens": 10, "keep_context": false });
    let config = write_config(&dir, &cfg);
    let out = run_cli(&dir, &config, &["do the task"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("all done"));

    let reqs = mock.requests();
    assert_eq!(
        reqs.len(),
        4,
        "the overflow must lead to exactly one compaction and one retry: {reqs:?}"
    );
    // Request 3 is the summary request; request 4 starts with the summary.
    assert_eq!(reqs[2]["messages"][0]["content"], COMPACT_SYSTEM);
    assert!(reqs[2].get("tools").is_none());
    let msgs = reqs[3]["messages"].as_array().unwrap();
    assert!(
        msgs[1]["content"].as_str().unwrap().starts_with(COMPACT_PREFIX),
        "{msgs:?}"
    );
    let session = session_file(&dir);
    assert!(session.with_extension("").join("compaction-0001.json").is_file());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_second_overflow_returns_the_original_error() {
    // The retry after the recovery compaction overflows again: the run
    // fails with the provider's original error, not the second one.
    let dir = tmpdir("overflow-twice");
    let mock = common::MockProvider::start_with(vec![
        bash_response("c1", "echo hi").into(),
        common::context_overflow_status("ORIGINAL-OVERFLOW-MARKER: the maximum context length is 100000 tokens"),
        text_response("The user asked for a task; early progress: none.").into(),
        common::Canned::Status {
            code: 400,
            body: r#"{"type": "error", "error": {"type": "invalid_request_error", "message": "SECOND-OVERFLOW-MARKER: prompt is too long: 999999 tokens > 262144 maximum"}}"#.into(),
            retry_after: None,
        },
    ]);
    let mut cfg = mock.config_json();
    cfg["compaction"] = json!({ "threshold_tokens": 50_000, "keep_recent_tokens": 10, "keep_context": false });
    let config = write_config(&dir, &cfg);
    let out = run_cli(&dir, &config, &["do the task"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("ORIGINAL-OVERFLOW-MARKER"), "{stderr}");
    assert!(stderr.contains("provider returned HTTP 400"), "{stderr}");
    assert!(!stderr.contains("SECOND-OVERFLOW-MARKER"), "{stderr}");
    // One compaction happened before the retry.
    assert_eq!(mock.requests().len(), 4);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn anthropic_usage_fields_are_summed() {
    // On the anthropic wire the reported prompt size is input_tokens +
    // cache_creation_input_tokens + cache_read_input_tokens: 3,000 +
    // 4,000 + 3,000 = 10,000, above the 5,000 threshold even though
    // input_tokens alone is not.
    let dir = tmpdir("anthropic-usage");
    let mock = common::MockProvider::start(vec![
        common::anthropic_bash_response("c1", "echo aaaaabbbbbcccccdddddeeeeefffffggggg", 3_000, 4_000, 3_000),
        common::anthropic_text_response("The user asked for a task; early progress: none.", 0, 0, 0),
        common::anthropic_text_response("all done", 0, 0, 0),
    ]);
    let mut cfg = mock.config_json();
    cfg["providers"]["mock"]["wire"] = json!("anthropic");
    cfg["compaction"] = json!({ "threshold_tokens": 5_000, "keep_recent_tokens": 10, "keep_context": false });
    let config = write_config(&dir, &cfg);
    let out = run_cli(&dir, &config, &["do the task"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("all done"));

    let reqs = mock.requests();
    assert_eq!(
        reqs.len(),
        3,
        "the summed usage (10,000) must trigger compaction: {reqs:?}"
    );
    // On the anthropic wire the system prompt is lifted out of the
    // messages: the summary request carries it as a top-level field.
    assert_eq!(reqs[1]["system"], COMPACT_SYSTEM);
    assert!(reqs[1].get("tools").is_none());
    // The request after compaction starts with the summary.
    let msgs = reqs[2]["messages"].as_array().unwrap();
    assert!(
        msgs[0]["content"].as_str().unwrap().starts_with(COMPACT_PREFIX),
        "{msgs:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn head_message_keeps_the_context_block() {
    // After a compaction the head message starts with the exact original
    // <context> block, then "\n\n", then the prefix.
    let dir = tmpdir("keep-head");
    let mock = common::MockProvider::start(vec![
        common::bash_response_with_usage("c1", "echo aaaaabbbbbcccccdddddeeeeefffffggggg", 100_000),
        text_response("The user asked for a task; early progress: none."),
        text_response("all done"),
    ]);
    let mut cfg = mock.config_json();
    cfg["compaction"] = json!({ "threshold_tokens": 50_000, "keep_recent_tokens": 10 });
    let config = write_config(&dir, &cfg);
    let task = "do the task. ".repeat(30);
    let out = run_cli(&dir, &config, &[task.as_str()]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let session = session_file(&dir);
    let msgs = common::read_jsonl(&session);
    // The head message is the first user message after the system message.
    let head = msgs.iter().find(|m| m["role"] == "user").expect("head user message");
    let head_text = head["content"].as_str().unwrap();
    // The archived original first user message holds the original block.
    let archive: Value = serde_json::from_str(
        &std::fs::read_to_string(session.with_extension("").join("compaction-0001.json")).unwrap(),
    )
    .unwrap();
    let orig_first = archive.as_array().unwrap().iter().find(|m| m["role"] == "user").expect("original user message");
    let orig_text = orig_first["content"].as_str().unwrap();
    let end = orig_text.find("</context>").expect("context block") + "</context>".len();
    let orig_block = &orig_text[..end];
    assert!(
        head_text.starts_with(&format!("{orig_block}\n\n{COMPACT_PREFIX}")),
        "head: {head_text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn summary_request_does_not_contain_the_context_block() {
    // The context block is not sent to the summary request; the task that
    // follows the block is kept.
    let dir = tmpdir("keep-summary-req");
    let mock = common::MockProvider::start(vec![
        common::bash_response_with_usage("c1", "echo aaaaabbbbbcccccdddddeeeeefffffggggg", 100_000),
        text_response("The user asked for a task; early progress: none."),
        text_response("all done"),
    ]);
    let mut cfg = mock.config_json();
    cfg["compaction"] = json!({ "threshold_tokens": 50_000, "keep_recent_tokens": 10 });
    let config = write_config(&dir, &cfg);
    let task = "do the task. ".repeat(30);
    let out = run_cli(&dir, &config, &[task.as_str()]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let reqs = mock.requests();
    let summary = reqs
        .iter()
        .find(|r| r["messages"][0]["content"] == COMPACT_SYSTEM)
        .expect("summary request");
    let content = summary["messages"][1]["content"].as_str().unwrap();
    assert!(!content.contains("<context>"), "summary request: {content}");
    assert!(content.contains("do the task"), "summary request: {content}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn second_compaction_keeps_the_block_and_passes_the_previous_summary() {
    // A later compaction finds the block at the start of the head message,
    // keeps it, and still recognises the previous summary after it.
    let dir = tmpdir("keep-second");
    let mock = common::MockProvider::start(vec![
        common::bash_response_with_usage("c1", "echo aaaaabbbbbcccccdddddeeeeefffffggggg", 100_000),
        text_response("SUMMARY_ONE"),
        common::bash_response_with_usage("c2", "echo aaaaabbbbbcccccdddddeeeeefffffggggg", 100_000),
        text_response("SUMMARY_TWO"),
        text_response("early progress"),
        text_response("all done"),
    ]);
    let mut cfg = mock.config_json();
    cfg["compaction"] = json!({ "threshold_tokens": 50_000, "keep_recent_tokens": 10 });
    let config = write_config(&dir, &cfg);
    let task = "do the task. ".repeat(30);
    let out = run_cli(&dir, &config, &[task.as_str()]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let reqs = mock.requests();
    let summaries: Vec<&Value> = reqs
        .iter()
        .filter(|r| r["messages"][0]["content"] == COMPACT_SYSTEM)
        .collect();
    assert_eq!(summaries.len(), 3, "a second compaction must run: {reqs:?}");
    // The second summary request passes the first summary on.
    assert!(
        summaries[1]["messages"][1]["content"].as_str().unwrap().contains("SUMMARY_ONE"),
        "second summary request: {}",
        summaries[1]["messages"][1]["content"]
    );

    // The final head message still starts with the context block and carries
    // the second summary.
    let session = session_file(&dir);
    let msgs = common::read_jsonl(&session);
    let head = msgs.iter().find(|m| m["role"] == "user").expect("head user message");
    let head_text = head["content"].as_str().unwrap();
    assert!(head_text.starts_with("<context>"), "head: {head_text}");
    assert!(
        head_text.contains(&format!("</context>\n\n{COMPACT_PREFIX}")),
        "head: {head_text}"
    );
    assert!(head_text.contains("SUMMARY_TWO"), "head: {head_text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn first_message_without_context_is_compacted_as_today() {
    // A first message without a <context> block (an environment_file template
    // without one, as the benchmark rig uses) is compacted exactly as today.
    let dir = tmpdir("no-context-block");
    let mock = common::MockProvider::start(vec![
        common::bash_response_with_usage("c1", "echo aaaaabbbbbcccccdddddeeeeefffffggggg", 100_000),
        text_response("The user asked for a task; early progress: none."),
        text_response("all done"),
    ]);
    let template = "<environment>\ncwd: /app\n</environment>\n\n{task}\n";
    std::fs::write(dir.join("env.md"), template).unwrap();
    let mut cfg = mock.config_json();
    cfg["environment_file"] = json!("env.md");
    cfg["compaction"] = json!({ "threshold_tokens": 50_000, "keep_recent_tokens": 10 });
    let config = write_config(&dir, &cfg);
    let task = "do the task. ".repeat(30);
    let out = run_cli(&dir, &config, &[task.as_str()]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let session = session_file(&dir);
    let msgs = common::read_jsonl(&session);
    let head = msgs.iter().find(|m| m["role"] == "user").expect("head user message");
    let head_text = head["content"].as_str().unwrap();
    // No block to keep: the head is exactly today's prefix + summary + suffix.
    assert!(head_text.starts_with(COMPACT_PREFIX), "head: {head_text}");
    assert!(!head_text.contains("<context>"), "head: {head_text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn keep_context_false_is_today_behaviour() {
    // keep_context false folds the block into the summary as before: the head
    // is today's format and the block is sent to the summary request.
    let dir = tmpdir("keep-false");
    let mock = common::MockProvider::start(vec![
        common::bash_response_with_usage("c1", "echo aaaaabbbbbcccccdddddeeeeefffffggggg", 100_000),
        text_response("The user asked for a task; early progress: none."),
        text_response("all done"),
    ]);
    let mut cfg = mock.config_json();
    cfg["compaction"] = json!({ "threshold_tokens": 50_000, "keep_recent_tokens": 10, "keep_context": false });
    let config = write_config(&dir, &cfg);
    let out = run_cli(&dir, &config, &["do the task"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let session = session_file(&dir);
    let msgs = common::read_jsonl(&session);
    let head = msgs.iter().find(|m| m["role"] == "user").expect("head user message");
    let head_text = head["content"].as_str().unwrap();
    assert!(head_text.starts_with(COMPACT_PREFIX), "head: {head_text}");
    // The block was sent to the summary request, as today.
    let reqs = mock.requests();
    let summary = reqs
        .iter()
        .find(|r| r["messages"][0]["content"] == COMPACT_SYSTEM)
        .expect("summary request");
    assert!(
        summary["messages"][1]["content"].as_str().unwrap().contains("<context>"),
        "summary request: {}",
        summary["messages"][1]["content"]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_ratio_outside_zero_to_one_is_a_config_error() {
    // The compaction ratio must be a number greater than 0 and at most 1.
    // 0, a value above 1 and a negative one are refused, each naming the key;
    // no provider request is made.
    for bad in [json!(0), json!(1.5), json!(-0.5)] {
        let dir = tmpdir("bad-ratio");
        let mock = common::MockProvider::start(vec![text_response("ok")]);
        let mut cfg = mock.config_json();
        cfg["compaction"] = json!({ "threshold_ratio": bad });
        let config = write_config(&dir, &cfg);
        let out = run_cli(&dir, &config, &["hi"]);
        assert!(!out.status.success(), "ratio {bad} must be refused");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("compaction.threshold_ratio"), "{stderr}");
        assert!(mock.requests().is_empty(), "no provider request for ratio {bad}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_valid_ratio_is_accepted() {
    // A ratio in (0, 1] is accepted: the boundary 1 and a share below it both
    // load and run.
    for good in [json!(1), json!(0.5)] {
        let dir = tmpdir("valid-ratio");
        let mock = common::MockProvider::start(vec![text_response("ok")]);
        let mut cfg = mock.config_json();
        cfg["compaction"] = json!({ "threshold_ratio": good });
        let config = write_config(&dir, &cfg);
        let out = run_cli(&dir, &config, &["hi"]);
        assert!(
            out.status.success(),
            "ratio {good} must be accepted: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!mock.requests().is_empty(), "the provider was called for ratio {good}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
