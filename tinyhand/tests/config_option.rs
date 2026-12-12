//! The `--config <path>` command-line option: it names the config file for a
//! single run, beats `$TINYHAND_CONFIG` and the project/user configs, and
//! never falls back to another config when the named file is missing. Every
//! test points `$HOME` at a temporary directory and clears the config
//! environment unless it sets it, so the real ones are never read.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use common::text_response;
use serde_json::{json, Value};

fn tinyhand_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tinyhand")
}

fn tmpdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("th-cfgopt-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Run tinyhand in `cwd` with a temporary `home`. The config environment is
/// cleared first, so `extra_env` is the only way a test sets
/// `TINYHAND_CONFIG` (or anything else).
fn run_cli(cwd: &Path, home: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> std::process::Output {
    let mut cmd = Command::new(tinyhand_bin());
    cmd.current_dir(cwd)
        .env("HOME", home)
        .env_remove("TINYHAND_CONFIG")
        .env_remove("TINYHAND_MODEL")
        .env_remove("MCP_CONFIG_PATH")
        .args(args);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

fn write_cfg(path: &Path, cfg: &Value) {
    std::fs::write(path, serde_json::to_string_pretty(cfg).unwrap()).unwrap();
}

#[test]
fn config_flag_beats_the_env_and_project_configs() {
    let dir = tmpdir("beats");
    let home = tmpdir("beats-home");
    let mock = common::MockProvider::start(vec![text_response("ok"), text_response("ok")]);

    // The config named by --config.
    let mut chosen = mock.config_json();
    chosen["models"]["mock"]["id"] = json!("chosen-model");
    let chosen_path = dir.join("chosen.json");
    write_cfg(&chosen_path, &chosen);

    // A decoy for TINYHAND_CONFIG.
    let mut decoy = mock.config_json();
    decoy["models"]["mock"]["id"] = json!("decoy-model");
    let decoy_path = dir.join("decoy.json");
    write_cfg(&decoy_path, &decoy);

    // --config wins over TINYHAND_CONFIG.
    let out = run_cli(
        &dir,
        &home,
        &["--config", chosen_path.to_str().unwrap(), "hi"],
        &[("TINYHAND_CONFIG", decoy_path.to_str().unwrap())],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(mock.requests()[0]["model"], json!("chosen-model"));

    // --config wins over the project config (.tinyhand/config.json).
    std::fs::create_dir_all(dir.join(".tinyhand")).unwrap();
    let mut project = mock.config_json();
    project["models"]["mock"]["id"] = json!("project-model");
    write_cfg(&dir.join(".tinyhand/config.json"), &project);
    let out = run_cli(&dir, &home, &["--config", chosen_path.to_str().unwrap(), "hi"], &[]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(mock.requests()[1]["model"], json!("chosen-model"));

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn relative_config_path_resolves_against_the_start_directory() {
    let dir = tmpdir("relpath");
    let home = tmpdir("relpath-home");
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    let sub = dir.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let mut cfg = mock.config_json();
    cfg["models"]["mock"]["id"] = json!("rel-model");
    write_cfg(&sub.join("config.json"), &cfg);

    // Start in dir and name the config relative to it.
    let out = run_cli(&dir, &home, &["--config", "sub/config.json", "hi"], &[]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(mock.requests()[0]["model"], json!("rel-model"));

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn relative_system_prompt_file_resolves_against_the_config_directory() {
    let dir = tmpdir("relsys");
    let home = tmpdir("relsys-home");
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    let sub = dir.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let custom = "System prompt from the config's own directory.\n";
    std::fs::write(sub.join("system.md"), custom).unwrap();
    let mut cfg = mock.config_json();
    cfg["system_prompt_file"] = json!("system.md");
    write_cfg(&sub.join("config.json"), &cfg);

    // Start in dir; the config and its system.md are both in sub/.
    let out = run_cli(&dir, &home, &["--config", "sub/config.json", "hi"], &[]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(mock.requests()[0]["messages"][0]["content"], custom);

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn missing_config_file_is_an_error_with_no_fallback() {
    let dir = tmpdir("missing");
    let home = tmpdir("missing-home");
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    // A valid config a fallback would use.
    let valid = dir.join("valid.json");
    write_cfg(&valid, &mock.config_json());
    let missing = dir.join("does-not-exist.json");

    // --config names a missing file: an error, even though TINYHAND_CONFIG is
    // valid. tinyhand never falls back to another config.
    let out = run_cli(
        &dir,
        &home,
        &["--config", missing.to_str().unwrap(), "hi"],
        &[("TINYHAND_CONFIG", valid.to_str().unwrap())],
    );
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--config"), "{stderr}");
    assert!(stderr.contains("does-not-exist.json"), "{stderr}");
    assert!(mock.requests().is_empty(), "no fallback: no provider request");

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn config_flag_without_a_path_is_an_error() {
    let dir = tmpdir("nopath");
    let home = tmpdir("nopath-home");
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    let out = run_cli(&dir, &home, &["--config"], &[]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--config"), "{stderr}");
    assert!(mock.requests().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn session_start_in_a_config_file_is_allowed() {
    let dir = tmpdir("sstart");
    let home = tmpdir("sstart-home");
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    // The session-start script named by the config (relative to the config).
    std::fs::write(dir.join("session.sh"), "#!/bin/bash\necho 'config file says hello'\n").unwrap();
    let mut cfg = mock.config_json();
    cfg["session_start"] = json!("session.sh");
    let config = dir.join("config.json");
    write_cfg(&config, &cfg);

    let out = run_cli(&dir, &home, &["--config", config.to_str().unwrap(), "hello"], &[]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    // The script's text reaches the first message: session_start is allowed in
    // a --config file (it is the user's choice, not a project config).
    let first = mock.requests()[0]["messages"][1]["content"].as_str().unwrap().to_string();
    assert!(first.contains("config file says hello"), "{first}");

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn trust_still_writes_the_user_config_regardless_of_config_flag() {
    let dir = tmpdir("trust");
    let home = tmpdir("trust-home");
    std::fs::create_dir_all(dir.join(".tinyhand")).unwrap();
    std::fs::write(dir.join(".tinyhand/session.sh"), "#!/bin/bash\necho hi\n").unwrap();

    // A decoy config that --trust must NOT write to.
    let decoy = dir.join("decoy.json");
    write_cfg(&decoy, &json!({ "default_model": "keepme" }));

    // The user config already has another key; --trust must keep it.
    std::fs::create_dir_all(home.join(".config/tinyhand")).unwrap();
    let user_cfg = home.join(".config/tinyhand/config.json");
    std::fs::write(&user_cfg, json!({ "default_model": "keepme" }).to_string()).unwrap();

    let out = run_cli(
        &dir,
        &home,
        &["--config", decoy.to_str().unwrap(), "--trust", dir.to_str().unwrap()],
        &[],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("trusted folder"), "{stdout}");

    // The trust went into the user config, not the --config file.
    let cfg: Value = serde_json::from_str(&std::fs::read_to_string(&user_cfg).unwrap()).unwrap();
    assert_eq!(cfg["default_model"], json!("keepme"), "other keys kept");
    assert!(cfg["trusted_folders"].is_object(), "trusted_folders written to the user config");

    // The decoy --config file was untouched.
    let decoy_cfg: Value = serde_json::from_str(&std::fs::read_to_string(&decoy).unwrap()).unwrap();
    assert!(decoy_cfg.get("trusted_folders").is_none(), "the --config file was not written");

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}
