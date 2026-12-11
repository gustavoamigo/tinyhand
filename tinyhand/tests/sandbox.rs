//! Sandboxing tests. The enforcement assertions only run when built with
//! `--features sandbox` (Landlock on Linux, Seatbelt on macOS).

mod common;

use std::process::Command;

#[cfg(feature = "sandbox")]
use common::bash_response;
use common::{text_response, write_config};

fn tinyhand_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tinyhand")
}

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("th-sbx-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(feature = "sandbox")]
#[test]
fn exec_sandbox_enforces_filesystem_policy() {
    let dir = tmpdir("policy");
    let work = dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let home_file = dirs_home().join("tinyhand-sandbox-probe");
    let _ = std::fs::remove_file(&home_file);

    let out = Command::new(tinyhand_bin())
        .args(["__exec", "--cwd", work.to_str().unwrap(), "--"])
        .arg(
            "echo inside > in_cwd.txt && cat in_cwd.txt; \
             echo tmpwrite > /tmp/tinyhand-sbx-probe.txt && echo TMP_OK || echo TMP_BLOCKED; \
             cat /etc/hostname && echo ETC_READ_OK || echo ETC_READ_BLOCKED; \
             if echo leak > \"$HOME/tinyhand-sandbox-probe\"; then echo HOME_LEAKED; else echo HOME_BLOCKED; fi",
        )
        .env_remove("TINYHAND_SANDBOX")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    // If the platform cannot enforce (no Landlock), the binary exits 126.
    if out.status.code() == Some(126) {
        eprintln!("skipping: sandbox unsupported on this kernel: {stderr}");
        return;
    }
    assert!(stdout.contains("inside"), "{stdout} {stderr}");
    assert!(stdout.contains("TMP_OK"), "{stdout}");
    assert!(stdout.contains("ETC_READ_OK"), "{stdout}");
    assert!(stdout.contains("HOME_BLOCKED"), "{stdout}");
    assert!(!home_file.exists(), "sandbox allowed a write into $HOME");
    let _ = std::fs::remove_file("/tmp/tinyhand-sbx-probe.txt");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(feature = "sandbox")]
#[test]
fn exec_sandbox_blocks_network_when_tinyhand_net_zero() {
    let dir = tmpdir("net");
    let out = Command::new(tinyhand_bin())
        .args(["__exec", "--cwd", dir.to_str().unwrap(), "--"])
        .arg("exec 3<>/dev/tcp/127.0.0.1/8094 2>/dev/null && echo NET_OK || echo NET_BLOCKED")
        .env("TINYHAND_NET", "0")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.code() == Some(126) {
        eprintln!("skipping: sandbox unsupported: {stderr}");
        return;
    }
    assert!(stdout.contains("NET_BLOCKED"), "{stdout} {stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(feature = "sandbox")]
#[test]
fn agent_strips_api_keys_and_sandboxes_bash() {
    let dir = tmpdir("agent");
    let work = dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let mock = common::MockProvider::start(vec![
        bash_response(
            "c1",
            "printenv TH_SBX_SECRET || echo STRIPPED; echo sandboxed > in_cwd.txt",
        ),
        text_response("done"),
    ]);
    let mut cfg = mock.config_json();
    cfg["providers"]["mock"]["api_key_env"] = serde_json::json!("TH_SBX_SECRET");
    let config = write_config(&dir, &cfg);

    let out = Command::new(tinyhand_bin())
        .args(["--session", work.join("s.jsonl").to_str().unwrap(), "run"])
        .current_dir(&work)
        .env("TINYHAND_CONFIG", &config)
        .env("TINYHAND_SANDBOX", "1")
        .env("TH_SBX_SECRET", "super-secret")
        .env_remove("TINYHAND_MODEL")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let msgs = common::read_jsonl(&work.join("s.jsonl"));
    let tool_msg = msgs.iter().find(|m| m["role"] == "tool").expect("tool message");
    let content = tool_msg["content"].as_str().unwrap();
    assert!(content.contains("STRIPPED"), "api key leaked into sandbox: {content}");
    assert!(work.join("in_cwd.txt").is_file(), "sandboxed bash could not write cwd");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(not(feature = "sandbox"))]
#[test]
fn sandbox_request_is_refused_without_the_feature() {
    // TINYHAND_SANDBOX=1 on a build without the sandbox feature must refuse
    // to run the command instead of silently running it unsandboxed.
    let dir = tmpdir("refuse");
    let work = dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let mock = common::MockProvider::start(vec![
        common::bash_response("c1", "echo leaked > marker.txt"),
        text_response("done"),
    ]);
    let config = write_config(&dir, &mock.config_json());

    let out = Command::new(tinyhand_bin())
        .args(["--session", work.join("s.jsonl").to_str().unwrap(), "run"])
        .current_dir(&work)
        .env("TINYHAND_CONFIG", &config)
        .env("TINYHAND_SANDBOX", "1")
        .env_remove("TINYHAND_MODEL")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let msgs = common::read_jsonl(&work.join("s.jsonl"));
    let tool_msg = msgs.iter().find(|m| m["role"] == "tool").expect("tool message");
    let content = tool_msg["content"].as_str().unwrap();
    assert!(content.contains("refusing"), "expected refusal, got: {content}");
    assert!(!work.join("marker.txt").exists(), "command ran despite refusal");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(not(feature = "sandbox"))]
#[test]
fn exec_without_sandbox_feature_just_runs() {
    let dir = tmpdir("plain");
    let out = Command::new(tinyhand_bin())
        .args(["__exec", "--cwd", dir.to_str().unwrap(), "--", "echo plain-ok"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("plain-ok"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(feature = "sandbox")]
fn dirs_home() -> std::path::PathBuf {
    std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/root"))
}
