//! Session commands in the interactive CLI: recognition, the replies, the
//! effort they set on later requests, and the compaction commands —
//! `/compact` and `/autocompact`. Single-shot mode takes no commands:
//! there every argument is the prompt.

mod common;

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use common::{bash_response, text_response, write_config};
use serde_json::json;

const COMPACT_SYSTEM: &str = include_str!("../prompts/compaction/system.md");
const COMPACT_PREFIX: &str = include_str!("../prompts/compaction/prefix.md");
const COMPACT_FORMAT: &str = include_str!("../prompts/compaction/format.md");
const COMPACT_SPLIT_FORMAT: &str = include_str!("../prompts/compaction/split_format.md");
const COMPACT_FOCUS: &str = include_str!("../prompts/compaction/focus.md");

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
    run_repl_args(cwd, config, &[], lines)
}

/// The interactive CLI with extra arguments (e.g. `--session <path>`).
fn run_repl_args(cwd: &Path, config: &Path, args: &[&str], lines: &[&str]) -> std::process::Output {
    let mut child = Command::new(tinyhand_bin())
        .args(args)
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

/// Seed a session file with the same four messages in `dir`: a system
/// message, a long task, a reply, and a second task. The reply is long
/// enough that the cut lands on it with `keep_recent_tokens: 10`.
fn seed_session(dir: &Path, task: &str, reply: &str) {
    let sessions = dir.join(".tinyhand/sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(
        sessions.join("seed.jsonl"),
        format!(
            "{{\"role\":\"system\",\"content\":\"seed system\"}}\n\
             {{\"role\":\"user\",\"content\":\"{task}\"}}\n\
             {{\"role\":\"assistant\",\"content\":\"{reply}\"}}\n\
             {{\"role\":\"user\",\"content\":\"task B\"}}\n"
        ),
    )
    .unwrap();
}

#[test]
fn repl_compact_without_text_matches_the_automatic_request() {
    // /compact with no text compacts with the same compaction automatic
    // compaction runs: over the same session state its summary request is
    // byte for byte what automatic compaction sends.
    let dir_a = tmpdir("compact-auto");
    let dir_b = tmpdir("compact-cmd");
    let mock = common::MockProvider::start(vec![
        text_response("SUMMARY-ONE"), // run A: the automatic summary
        text_response("ok A"),        // run A: the turn after compaction
        text_response("SUMMARY-ONE"), // run B: the /compact summary
    ]);
    let mut cfg = mock.config_json();
    // A one-token threshold: automatic compaction runs on any context.
    cfg["compaction"] = json!({ "threshold_tokens": 1, "keep_recent_tokens": 10 });
    let config = write_config(&dir_a, &cfg);
    let task = "task A. ".repeat(50);
    let reply = "done A done A done A";
    seed_session(&dir_a, &task, reply);
    seed_session(&dir_b, &task, reply);

    // Run A: automatic compaction — the threshold triggers before the
    // turn's first request.
    let out_a = run_cli(
        &dir_a,
        &config,
        &["--session", ".tinyhand/sessions/seed.jsonl", "task B"],
    );
    assert!(out_a.status.success(), "{}", String::from_utf8_lossy(&out_a.stderr));

    // Run B: the same session, compacted with /compact.
    let out_b = run_repl_args(
        &dir_b,
        &config,
        &["--session", ".tinyhand/sessions/seed.jsonl"],
        &["/compact"],
    );
    assert!(out_b.status.success(), "{}", String::from_utf8_lossy(&out_b.stderr));
    let stdout = String::from_utf8_lossy(&out_b.stdout);
    assert!(stdout.contains("compacted:"), "{stdout}");

    let reqs = mock.requests();
    assert_eq!(reqs.len(), 3, "{reqs:?}");
    // Run A: the automatic summary request, then the turn. Run B: the
    // /compact summary request. The two summary requests are identical.
    assert_eq!(reqs[0]["messages"][0]["content"], COMPACT_SYSTEM);
    assert_eq!(reqs[0], reqs[2], "the summary requests differ");
    // Run B compacted: the transcript was rewritten and the original
    // archived.
    let session = dir_b.join(".tinyhand/sessions/seed.jsonl");
    let msgs = common::read_jsonl(&session);
    assert!(msgs.iter().any(|m| m["role"] == "user"
        && m["content"].as_str().unwrap_or("").starts_with(COMPACT_PREFIX)));
    assert!(session.with_extension("").join("compaction-0001.json").is_file());
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

#[test]
fn repl_compact_with_text_carries_the_focus() {
    // /compact <text>: the main summary request carries the user's focus —
    // the focus file's text, appended after the format text — and the
    // split request for the early part of a turn does not.
    let dir = tmpdir("compact-focus");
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
    let focus = "keep the paths src/main.rs and src/lib.rs in full detail";

    let out = run_repl(
        &dir,
        &config,
        &["task A", "task B", &format!("/compact {focus}")],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("compacted:"), "{stdout}");

    let reqs = mock.requests();
    let summaries: Vec<&serde_json::Value> = reqs
        .iter()
        .filter(|r| r["messages"][0]["content"] == COMPACT_SYSTEM)
        .collect();
    assert_eq!(summaries.len(), 2, "{reqs:?}");
    // Exactly one summary request carries the focus: the main one, over
    // the first turn. Its content is the format text plus the focus file's
    // text with {focus} replaced.
    let focused: Vec<&&serde_json::Value> = summaries
        .iter()
        .filter(|r| r["messages"][1]["content"].as_str().unwrap().contains("<focus>"))
        .collect();
    assert_eq!(focused.len(), 1, "{summaries:?}");
    let focused_content = focused[0]["messages"][1]["content"].as_str().unwrap();
    assert!(focused_content.starts_with("<conversation>\n"), "{focused_content}");
    assert!(focused_content.contains("[User]: task A"), "{focused_content}");
    assert!(
        focused_content.ends_with(&format!("{COMPACT_FORMAT}\n\n{}", COMPACT_FOCUS.replace("{focus}", focus))),
        "{focused_content}"
    );
    // The split request — the early part of the second turn — carries no
    // focus and ends with the split format text.
    let split = summaries
        .iter()
        .find(|r| {
            r["messages"][1]["content"]
                .as_str()
                .unwrap()
                .ends_with(COMPACT_SPLIT_FORMAT)
        })
        .expect("the split summary request");
    let split_content = split["messages"][1]["content"].as_str().unwrap();
    assert!(!split_content.contains("<focus>"), "{split_content}");
    assert!(split_content.contains("task B"), "{split_content}");

    // The transcript was rewritten with both summaries; the command line
    // and its focus never reached it. The head keeps the context block:
    // the block, then the prefix, the summary and the suffix.
    let session = session_jsonl(&dir);
    let msgs = common::read_jsonl(&session);
    let head = msgs
        .iter()
        .find(|m| m["role"] == "user" && m["content"].as_str().unwrap_or("").contains(COMPACT_PREFIX))
        .expect("the summary head");
    let head_text = head["content"].as_str().unwrap();
    assert!(head_text.starts_with("<context>"), "{head_text}");
    assert!(head_text.contains(&format!("</context>\n\n{COMPACT_PREFIX}")), "{head_text}");
    assert!(head_text.contains("MAIN-SUM"), "{head_text}");
    assert!(head_text.contains("## Current Task (Early Messages)"), "{head_text}");
    assert!(head_text.contains("SPLIT-SUM"), "{head_text}");
    let transcript = serde_json::to_string(&msgs).unwrap();
    assert!(!transcript.contains("/compact"), "the command line reached the transcript");
    assert!(!transcript.contains("src/main.rs"), "the focus reached the transcript");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn repl_compact_works_when_compaction_is_disabled() {
    // /compact works with compaction.enabled false: automatic compaction
    // never runs, but the command compacts.
    let dir = tmpdir("compact-disabled");
    let done_a = "done A. ".repeat(6);
    let mock = common::MockProvider::start(vec![text_response(&done_a), text_response("SUMMARY-ONE")]);
    let mut cfg = mock.config_json();
    cfg["compaction"] = json!({ "enabled": false, "keep_recent_tokens": 10 });
    let config = write_config(&dir, &cfg);
    let task = "task A. ".repeat(40);

    let out = run_repl(&dir, &config, &[task.as_str(), "/compact"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("compacted:"), "{stdout}");

    let reqs = mock.requests();
    assert_eq!(reqs.len(), 2, "{reqs:?}");
    // The turn's request carried no summary; the second is the summary
    // request /compact made.
    assert!(!reqs[0].to_string().contains(COMPACT_PREFIX), "{:?}", reqs[0]);
    assert_eq!(reqs[1]["messages"][0]["content"], COMPACT_SYSTEM);
    let session = session_jsonl(&dir);
    let msgs = common::read_jsonl(&session);
    assert!(msgs.iter().any(|m| m["role"] == "user"
        && m["content"].as_str().unwrap_or("").contains(COMPACT_PREFIX)));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn repl_compact_without_a_cut_point_changes_nothing() {
    // A session too small to cut: /compact says so and changes nothing —
    // no summary request, no rewrite, no archive.
    let dir = tmpdir("compact-nocut");
    let mock = common::MockProvider::start(vec![text_response("done A")]);
    let mut cfg = mock.config_json();
    // The default keep_recent (20000) keeps the whole small session.
    cfg["compaction"] = json!({ "threshold_tokens": 50_000 });
    let config = write_config(&dir, &cfg);

    let out = run_repl(&dir, &config, &["task A", "/compact"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("nothing changed: no valid cut point"), "{stdout}");
    assert_eq!(mock.requests().len(), 1, "no summary request was made");
    let session = session_jsonl(&dir);
    let msgs = common::read_jsonl(&session);
    assert_eq!(msgs.len(), 3, "the transcript is unchanged");
    assert!(!session.with_extension("").join("compaction-0001.json").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn repl_compact_summary_not_smaller_changes_nothing() {
    // A summary that would not be smaller than what it replaces: /compact
    // says so and changes nothing.
    let dir = tmpdir("compact-notsmaller");
    let done_b = "done B. ".repeat(30);
    let big = "x".repeat(5_000);
    let mock = common::MockProvider::start(vec![
        text_response("done A"),
        bash_response("c1", "echo hi"),
        text_response(&done_b),
        text_response(&big), // the main summary: huge
        text_response(&big), // the split summary: huge
    ]);
    let mut cfg = mock.config_json();
    cfg["compaction"] = json!({ "threshold_tokens": 50_000, "keep_recent_tokens": 10 });
    let config = write_config(&dir, &cfg);

    let out = run_repl(&dir, &config, &["task A", "task B", "/compact"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("nothing changed: the summary would not be smaller"),
        "{stdout}"
    );
    // Both summary requests ran; the transcript is unchanged.
    assert_eq!(mock.requests().len(), 5, "{:?}", mock.requests());
    let session = session_jsonl(&dir);
    let msgs = common::read_jsonl(&session);
    assert!(!msgs.iter().any(|m| m["content"].as_str().unwrap_or("").starts_with(COMPACT_PREFIX)));
    assert!(!session.with_extension("").join("compaction-0001.json").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn repl_compact_failed_summary_request_changes_nothing() {
    // A failed summary request: /compact says the request failed and
    // changes nothing.
    let dir = tmpdir("compact-failed");
    let done_b = "done B. ".repeat(30);
    let mock = common::MockProvider::start_with(vec![
        text_response("done A").into(),
        bash_response("c1", "echo hi").into(),
        text_response(&done_b).into(),
        common::Canned::Status {
            code: 400,
            body: json!({ "error": { "message": "SUMMARY-BOOM" } }).to_string(),
            retry_after: None,
        },
    ]);
    let mut cfg = mock.config_json();
    cfg["compaction"] = json!({ "threshold_tokens": 50_000, "keep_recent_tokens": 10 });
    let config = write_config(&dir, &cfg);

    let out = run_repl(&dir, &config, &["task A", "task B", "/compact"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("nothing changed: the summary request failed"), "{stdout}");
    assert!(stdout.contains("SUMMARY-BOOM"), "{stdout}");
    // The turn's three requests plus the failed summary; no retry.
    assert_eq!(mock.requests().len(), 4, "{:?}", mock.requests());
    let session = session_jsonl(&dir);
    let msgs = common::read_jsonl(&session);
    assert!(!msgs.iter().any(|m| m["content"].as_str().unwrap_or("").starts_with(COMPACT_PREFIX)));
    assert!(!session.with_extension("").join("compaction-0001.json").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn repl_autocompact_forms_report_the_limit() {
    // Every /autocompact form: the status, the limit, and how it is worked
    // out. Invalid values are refused with the valid forms.
    let dir = tmpdir("autocompact");
    let mock = common::MockProvider::start(vec![]);
    let mut cfg = mock.config_json();
    cfg["models"]["mock"]["context_window"] = json!(262_144);
    let config = write_config(&dir, &cfg);

    let out = run_repl(
        &dir,
        &config,
        &[
            "/autocompact",
            "/autocompact off",
            "/autocompact on",
            "/autocompact 50%",
            "/autocompact 100%",
            "/autocompact 20000",
            "/autocompact bogus",
            "/autocompact 0%",
            "/autocompact 101%",
            "/autocompact -5",
            "/autocompact on off",
        ],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    // No argument: on, the limit, and the values it is worked out from.
    assert!(
        stdout.contains(
            "automatic compaction: on\nlimit: 222822 tokens\nwindow: 262144, reserve: 16384, ratio: 0.85, threshold_tokens: none"
        ),
        "{stdout}"
    );
    // off and on.
    assert!(stdout.contains("automatic compaction: off\nlimit: 222822 tokens"), "{stdout}");
    // The ratio sets the limit: 50% of 262,144 is 131,072.
    assert!(stdout.contains("ratio: 0.5"), "{stdout}");
    assert!(stdout.contains("limit: 131072 tokens"), "{stdout}");
    // 100% lifts the ratio cap; the reserve still holds the limit.
    assert!(stdout.contains("ratio: 1, threshold_tokens: none"), "{stdout}");
    assert!(stdout.contains("limit: 245760 tokens"), "{stdout}");
    // The threshold sets the limit.
    assert!(stdout.contains("threshold_tokens: 20000"), "{stdout}");
    assert!(stdout.contains("limit: 20000 tokens"), "{stdout}");
    // Invalid values are refused with the valid forms.
    let valid_forms = "invalid '{arg}'; valid forms: /autocompact, /autocompact on, /autocompact off, /autocompact <n>%, /autocompact <tokens>";
    for arg in ["bogus", "0%", "101%", "-5"] {
        assert!(
            stdout.contains(&valid_forms.replace("{arg}", arg)),
            "missing refusal for {arg}: {stdout}"
        );
    }
    // Unknown arguments get the usage line.
    assert!(stdout.contains("usage: /autocompact [on | off | <n>% | <tokens>]"), "{stdout}");
    // None of it reached the model or a transcript.
    assert!(mock.requests().is_empty(), "a command reached the model");
    assert!(!dir.join(".tinyhand/sessions").exists(), "a command created a session");
    let _ = std::fs::remove_dir_all(&dir);

    // Without a context window and without a threshold there is no limit.
    let dir = tmpdir("autocompact-nolimit");
    let mock = common::MockProvider::start(vec![]);
    let config = write_config(&dir, &mock.config_json());
    let out = run_repl(&dir, &config, &["/autocompact"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("limit: none (no context window, no threshold_tokens)"),
        "{stdout}"
    );
    assert!(stdout.contains("window: none"), "{stdout}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn repl_autocompact_off_stops_overflow_recovery() {
    // With the session's automatic compaction off, a context overflow is
    // not recovered from: the provider's error stands, with no summary
    // request and no retry.
    let dir = tmpdir("autocompact-overflow");
    let mock = common::MockProvider::start_with(vec![
        common::bash_response_with_usage("c1", "echo hi", 100_000).into(),
        common::context_overflow_status("OVERFLOW-MARKER: the maximum context length is 100000 tokens").into(),
    ]);
    let mut cfg = mock.config_json();
    // The threshold stays far above the reported usage: automatic
    // compaction never runs on its own.
    cfg["compaction"] = json!({ "threshold_tokens": 500_000 });
    let config = write_config(&dir, &cfg);

    let out = run_repl(&dir, &config, &["/autocompact off", "task A"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("OVERFLOW-MARKER"), "{stderr}");
    assert!(stderr.contains("provider returned HTTP 400"), "{stderr}");
    // Exactly two requests: no summary, no retry.
    assert_eq!(mock.requests().len(), 2, "{:?}", mock.requests());
    let session = session_jsonl(&dir);
    assert!(!session.with_extension("").join("compaction-0001.json").exists());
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

#[test]
fn usage_command_replies_with_the_context_totals_and_the_model() {
    // /usage replies with the context now — the measured size, the
    // window and the compaction limit — the session's token and request
    // counts, and the model. Requests with and without usage are both
    // counted, and the reply says how many carried no usage.
    let dir = tmpdir("usage-cmd");
    let mock = common::MockProvider::start(vec![
        common::text_response_with_usage("done one", 1000, 100),
        text_response("done two"),
    ]);
    let mut cfg = mock.config_json();
    cfg["models"]["mock"]["context_window"] = json!(262_144);
    let config = write_config(&dir, &cfg);

    let out = run_repl(&dir, &config, &["task one", "/usage", "task two", "/usage"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);

    // The first reply: one request, with usage. The second: two
    // requests, one of them without usage.
    assert!(
        stdout.contains("requests: 1 (1000 input tokens, 100 output tokens, 0 without usage)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("requests: 2 (1000 input tokens, 100 output tokens, 1 without usage)"),
        "{stdout}"
    );
    // The context now: the measured size against the window, and the
    // compaction limit — min(262144 - 16384, floor(0.85 * 262144)).
    let ctx_line = stdout.lines().find(|l| l.starts_with("context: ")).expect("context line");
    let used: u64 = ctx_line["context: ".len()..].split(' ').next().unwrap().parse().unwrap();
    assert!(used >= 1000, "{ctx_line}");
    assert!(ctx_line.ends_with("/ 262144 tokens"), "{ctx_line}");
    assert!(stdout.contains("compaction limit: 222822 tokens"), "{stdout}");
    // The model, the compaction count and the in-memory note.
    assert!(stdout.contains("model: mock (mock-model)"), "{stdout}");
    assert!(stdout.contains("compactions: 0"), "{stdout}");
    assert!(
        stdout.contains("counts are in memory: they cover this process only; a resume starts from zero"),
        "{stdout}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn usage_totals_count_the_anthropic_wire_fields() {
    // On the anthropic wire the input is input_tokens + cache creation +
    // cache read (1000 + 500 + 300 = 1800) and the output is
    // output_tokens; a reply without usage counts as a request with
    // unknown tokens.
    let dir = tmpdir("usage-anthropic");
    let mock = common::MockProvider::start(vec![
        common::anthropic_text_response_with_output("done one", 1000, 500, 300, 100),
        common::anthropic_text_response_without_usage("done two"),
    ]);
    let mut cfg = mock.config_json();
    cfg["providers"]["mock"]["wire"] = json!("anthropic");
    cfg["models"]["mock"]["context_window"] = json!(262_144);
    let config = write_config(&dir, &cfg);

    let out = run_repl(&dir, &config, &["task one", "/usage", "task two", "/usage"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("requests: 1 (1800 input tokens, 100 output tokens, 0 without usage)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("requests: 2 (1800 input tokens, 100 output tokens, 1 without usage)"),
        "{stdout}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn usage_totals_count_the_compaction_request() {
    // The summary request a compaction makes is a model request too: it
    // is counted in the totals, and so is the compaction itself.
    let dir = tmpdir("usage-compact");
    let mock = common::MockProvider::start(vec![
        common::bash_response_with_usage("c1", "echo aaaaabbbbbcccccdddddeeeeefffffggggg", 100_000),
        common::text_response_with_usage("The user asked for a task; early progress: none.", 500, 50),
        common::text_response_with_usage("all done", 300, 30),
    ]);
    let mut cfg = mock.config_json();
    cfg["compaction"] = json!({ "threshold_tokens": 50_000, "keep_recent_tokens": 10, "keep_context": false });
    let config = write_config(&dir, &cfg);

    let out = run_repl(&dir, &config, &["do the task", "/usage"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("all done"), "{stdout}");
    // Three requests: the main one, the summary, and the main one again.
    assert_eq!(mock.requests().len(), 3, "{:?}", mock.requests());
    assert!(
        stdout.contains("requests: 3 (100800 input tokens, 80 output tokens, 0 without usage)"),
        "{stdout}"
    );
    assert!(stdout.contains("compactions: 1"), "{stdout}");
    let _ = std::fs::remove_dir_all(&dir);
}
