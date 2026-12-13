//! The layered config: the user config (`~/.config/tinyhand/config.json`) is
//! the base, and the chosen config — `--config`, `$TINYHAND_CONFIG`, or the
//! project config — is layered on top. Every test points `$HOME` at a
//! temporary directory and clears the config environment unless it sets it, so
//! the real ones are never read.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use common::text_response;
use serde_json::{json, Value};

fn tinyhand_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tinyhand")
}

fn tmpdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("th-cfglay-{tag}-{}", std::process::id()));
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

fn user_config_path(home: &Path) -> PathBuf {
    home.join(".config/tinyhand/config.json")
}

fn write_user_config(home: &Path, cfg: &Value) {
    std::fs::create_dir_all(home.join(".config/tinyhand")).unwrap();
    write_cfg(&user_config_path(home), cfg);
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) {}

/// A config with one provider and one model, both pointing at the mock.
fn one_model_cfg(mock: &common::MockProvider, provider: &str, model: &str, id: &str) -> Value {
    json!({
        "default_model": model,
        "providers": {
            provider: { "wire": "openai", "url": mock.url, "api_key_env": null }
        },
        "models": {
            model: { "provider": provider, "id": id }
        }
    })
}

#[test]
fn chosen_config_layers_on_the_user_config_via_config_flag() {
    let dir = tmpdir("flag");
    let home = tmpdir("flag-home");
    let mock = common::MockProvider::start(vec![text_response("ok"), text_response("ok")]);

    // The user config: provider uprov, model umodel.
    write_user_config(&home, &one_model_cfg(&mock, "uprov", "umodel", "user-model-id"));

    // The chosen config: provider cprov, model cmock, and its own default.
    let chosen = dir.join("chosen.json");
    write_cfg(&chosen, &one_model_cfg(&mock, "cprov", "cmock", "chosen-model-id"));

    // The chosen's default_model replaces the user's.
    let out = run_cli(&dir, &home, &["--config", chosen.to_str().unwrap(), "hi"], &[]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(mock.requests()[0]["model"], json!("chosen-model-id"));

    // The user's model survives the merge: nested objects merge key by key.
    let out = run_cli(
        &dir,
        &home,
        &["--config", chosen.to_str().unwrap(), "-m", "umodel", "hi"],
        &[],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(mock.requests()[1]["model"], json!("user-model-id"));

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn tinyhand_config_layers_on_the_user_config() {
    let dir = tmpdir("envlayer");
    let home = tmpdir("envlayer-home");
    let mock = common::MockProvider::start(vec![text_response("ok"), text_response("ok")]);

    write_user_config(&home, &one_model_cfg(&mock, "uprov", "umodel", "user-model-id"));
    let chosen = dir.join("chosen.json");
    write_cfg(&chosen, &one_model_cfg(&mock, "cprov", "cmock", "chosen-model-id"));

    // $TINYHAND_CONFIG is the chosen config, layered on the user config.
    let out = run_cli(
        &dir,
        &home,
        &["hi"],
        &[("TINYHAND_CONFIG", chosen.to_str().unwrap())],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(mock.requests()[0]["model"], json!("chosen-model-id"));

    let out = run_cli(
        &dir,
        &home,
        &["-m", "umodel", "hi"],
        &[("TINYHAND_CONFIG", chosen.to_str().unwrap())],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(mock.requests()[1]["model"], json!("user-model-id"));

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn project_config_layers_on_the_user_config() {
    let dir = tmpdir("projlayer");
    let home = tmpdir("projlayer-home");
    let mock = common::MockProvider::start(vec![text_response("ok"), text_response("ok")]);

    write_user_config(&home, &one_model_cfg(&mock, "uprov", "umodel", "user-model-id"));
    std::fs::create_dir_all(dir.join(".tinyhand")).unwrap();
    write_cfg(
        &dir.join(".tinyhand/config.json"),
        &one_model_cfg(&mock, "cprov", "cmock", "chosen-model-id"),
    );

    // No --config and no TINYHAND_CONFIG: the project config is the chosen.
    let out = run_cli(&dir, &home, &["hi"], &[]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(mock.requests()[0]["model"], json!("chosen-model-id"));

    let out = run_cli(&dir, &home, &["-m", "umodel", "hi"], &[]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(mock.requests()[1]["model"], json!("user-model-id"));

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn no_user_config_gives_the_chosen_config_alone() {
    let dir = tmpdir("nouser");
    let home = tmpdir("nouser-home"); // no user config in it
    let mock = common::MockProvider::start(vec![text_response("ok")]);

    // Only a project config: the result is exactly that file, as before.
    std::fs::create_dir_all(dir.join(".tinyhand")).unwrap();
    write_cfg(
        &dir.join(".tinyhand/config.json"),
        &one_model_cfg(&mock, "mock", "mock", "project-only-model"),
    );

    let out = run_cli(&dir, &home, &["hi"], &[]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(mock.requests()[0]["model"], json!("project-only-model"));

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn relative_system_prompt_file_resolves_against_the_user_config_folder() {
    let dir = tmpdir("relbase");
    let home = tmpdir("relbase-home");
    let mock = common::MockProvider::start(vec![text_response("ok")]);

    // The user config (in HOME/.config/tinyhand) names a system prompt
    // relative to its own folder.
    std::fs::create_dir_all(home.join(".config/tinyhand")).unwrap();
    std::fs::write(
        home.join(".config/tinyhand/user-sys.md"),
        "System prompt from the user config folder.\n",
    )
    .unwrap();
    let mut user = one_model_cfg(&mock, "mock", "mock", "mock-model");
    user["system_prompt_file"] = json!("user-sys.md");
    write_user_config(&home, &user);

    // The chosen (project) config has no system_prompt_file of its own.
    std::fs::create_dir_all(dir.join(".tinyhand")).unwrap();
    write_cfg(
        &dir.join(".tinyhand/config.json"),
        &one_model_cfg(&mock, "mock", "mock", "mock-model"),
    );

    let out = run_cli(&dir, &home, &["hi"], &[]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    // The user's relative path resolved against HOME (the file that set it),
    // not against the project folder.
    assert_eq!(
        mock.requests()[0]["messages"][0]["content"],
        "System prompt from the user config folder.\n"
    );

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn api_key_in_a_non_user_config_is_an_error() {
    let dir = tmpdir("apikey");
    let home = tmpdir("apikey-home");
    let mock = common::MockProvider::start(vec![text_response("ok")]);

    // A valid user config.
    write_user_config(&home, &mock.config_json());

    // The chosen config carries an api_key: an error naming the file.
    let chosen = dir.join("chosen.json");
    let mut cfg = mock.config_json();
    cfg["providers"]["mock"]["api_key"] = json!("leaked");
    write_cfg(&chosen, &cfg);

    let out = run_cli(&dir, &home, &["--config", chosen.to_str().unwrap(), "hi"], &[]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("api_key"), "{stderr}");
    assert!(stderr.contains("chosen.json"), "{stderr}");
    assert!(mock.requests().is_empty(), "no provider request");

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn api_key_in_the_user_config_is_allowed() {
    let dir = tmpdir("apikey-ok");
    let home = tmpdir("apikey-ok-home");
    let mock = common::MockProvider::start(vec![text_response("ok")]);

    let mut cfg = mock.config_json();
    cfg["providers"]["mock"]["api_key"] = json!("user-file-key");
    write_user_config(&home, &cfg);
    set_mode(&user_config_path(&home), 0o600);

    let out = run_cli(&dir, &home, &["hi"], &[]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(mock.requests()[0]["model"], json!("mock-model"));

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn a_provider_with_both_api_key_and_api_key_env_is_an_error() {
    let dir = tmpdir("bothkeys");
    let home = tmpdir("bothkeys-home");
    let mock = common::MockProvider::start(vec![text_response("ok")]);

    // The user config sets api_key on the provider (api_key_env stays null).
    let mut user = mock.config_json();
    user["providers"]["mock"]["api_key"] = json!("user-key");
    write_user_config(&home, &user);
    set_mode(&user_config_path(&home), 0o600);

    // The chosen config sets api_key_env on the same provider: after the
    // merge the provider holds both, which is an error.
    let chosen = dir.join("chosen.json");
    let mut ch = mock.config_json();
    ch["providers"]["mock"]["api_key_env"] = json!("TH_SOME_KEY");
    write_cfg(&chosen, &ch);

    let out = run_cli(&dir, &home, &["--config", chosen.to_str().unwrap(), "hi"], &[]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("api_key"), "{stderr}");
    assert!(stderr.contains("api_key_env"), "{stderr}");
    assert!(mock.requests().is_empty());

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn a_group_readable_user_config_with_a_key_is_refused() {
    let dir = tmpdir("perm");
    let home = tmpdir("perm-home");
    let mock = common::MockProvider::start(vec![text_response("ok")]);

    let mut cfg = mock.config_json();
    cfg["providers"]["mock"]["api_key"] = json!("user-key");
    write_user_config(&home, &cfg);
    set_mode(&user_config_path(&home), 0o644); // group- and other-readable

    let out = run_cli(&dir, &home, &["hi"], &[]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("chmod 600"), "{stderr}");
    assert!(stderr.contains("api_key"), "{stderr}");
    assert!(mock.requests().is_empty());

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn the_api_key_never_reaches_a_commands_environment() {
    let secret = "TH-FILE-KEY-DO-NOT-LEAK-9481";
    for (tag, sandbox) in [("unsbx", false), ("sbx", true)] {
        let dir = tmpdir(tag);
        let home = tmpdir(&format!("{tag}-home"));
        let mock = common::MockProvider::start(vec![
            common::bash_response("c1", "env | sort"),
            text_response("done"),
        ]);

        let mut cfg = mock.config_json();
        cfg["providers"]["mock"]["api_key"] = json!(secret);
        write_user_config(&home, &cfg);
        set_mode(&user_config_path(&home), 0o600);

        let session = dir.join("session.jsonl");
        let args = ["--session", session.to_str().unwrap(), "go"];
        let extra: Vec<(&str, &str)> = if sandbox {
            vec![("TINYHAND_SANDBOX", "1")]
        } else {
            vec![]
        };
        let out = run_cli(&dir, &home, &args, &extra);
        if sandbox && out.status.code() == Some(126) {
            // The sandbox is unsupported on this kernel: skip the sandboxed case.
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&home);
            continue;
        }
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let msgs = common::read_jsonl(&session);
        let tool = msgs.iter().find(|m| m["role"] == "tool").expect("a tool message");
        let content = tool["content"].as_str().unwrap();
        assert!(
            !content.contains(secret),
            "the api_key reached the command environment: {content}"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&home);
    }
}

#[test]
fn session_start_sources_stay_separate_with_both_files() {
    let dir = tmpdir("ssboth");
    let home = tmpdir("ssboth-home");
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    let marker = dir.join("marker");

    // The user config names the user's own script (relative to the user
    // config's folder).
    std::fs::create_dir_all(home.join(".config/tinyhand")).unwrap();
    std::fs::write(
        home.join(".config/tinyhand/user.sh"),
        format!("#!/bin/bash\necho USER_RAN >> {}\n", marker.display()),
    )
    .unwrap();
    let mut user = one_model_cfg(&mock, "mock", "mock", "mock-model");
    user["session_start"] = json!("user.sh");
    write_user_config(&home, &user);

    // The project config names the project script (relative to the project
    // config's folder).
    std::fs::create_dir_all(dir.join(".tinyhand")).unwrap();
    std::fs::write(
        dir.join(".tinyhand/project.sh"),
        format!("#!/bin/bash\necho PROJECT_RAN >> {}\n", marker.display()),
    )
    .unwrap();
    let mut project = one_model_cfg(&mock, "mock", "mock", "mock-model");
    project["session_start"] = json!("project.sh");
    write_cfg(&dir.join(".tinyhand/config.json"), &project);

    // Trust the project folder so the project script runs.
    let trust = run_cli(&dir, &home, &["--trust", dir.to_str().unwrap()], &[]);
    assert!(trust.status.success(), "{}", String::from_utf8_lossy(&trust.stderr));

    // Run in the project: the project config is the chosen one.
    let out = run_cli(&dir, &home, &["hi"], &[]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let ran = std::fs::read_to_string(&marker).unwrap_or_default();
    // The user's script runs: it comes from the user's own file (the user
    // config), tracked at load time, not from the merged session_start.
    assert!(ran.contains("USER_RAN"), "the user's script did not run: {ran}");
    // The project script runs too, because its folder is trusted. The two
    // sources stay separate: the user's script is the user config's, the
    // project script is the project config's.
    assert!(ran.contains("PROJECT_RAN"), "the project script did not run: {ran}");

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn user_script_runs_when_the_project_script_is_untrusted() {
    let dir = tmpdir("ssuntrusted");
    let home = tmpdir("ssuntrusted-home");
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    let marker = dir.join("marker");

    // The user config names the user's own script.
    std::fs::create_dir_all(home.join(".config/tinyhand")).unwrap();
    std::fs::write(
        home.join(".config/tinyhand/user.sh"),
        format!("#!/bin/bash\necho USER_RAN >> {}\n", marker.display()),
    )
    .unwrap();
    let mut user = one_model_cfg(&mock, "mock", "mock", "mock-model");
    user["session_start"] = json!("user.sh");
    write_user_config(&home, &user);

    // The project config names the project script, but the folder is not
    // trusted.
    std::fs::create_dir_all(dir.join(".tinyhand")).unwrap();
    std::fs::write(
        dir.join(".tinyhand/project.sh"),
        format!("#!/bin/bash\necho PROJECT_RAN >> {}\n", marker.display()),
    )
    .unwrap();
    let mut project = one_model_cfg(&mock, "mock", "mock", "mock-model");
    project["session_start"] = json!("project.sh");
    write_cfg(&dir.join(".tinyhand/config.json"), &project);

    // Run in the project without trusting it.
    let out = run_cli(&dir, &home, &["hi"], &[]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let ran = std::fs::read_to_string(&marker).unwrap_or_default();
    // The user's script still runs: it is the user's own, not gated by trust.
    assert!(ran.contains("USER_RAN"), "the user's script did not run: {ran}");
    // The project script is skipped: the folder is not trusted.
    assert!(!ran.contains("PROJECT_RAN"), "the untrusted project script ran: {ran}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("skipping the project session script"), "{stderr}");

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn project_session_start_alone_is_not_a_user_script() {
    let dir = tmpdir("ssprojalone");
    let home = tmpdir("ssprojalone-home");
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    let marker = dir.join("marker");

    // Only the project config names a script; there is no user config.
    std::fs::create_dir_all(dir.join(".tinyhand")).unwrap();
    std::fs::write(
        dir.join(".tinyhand/project.sh"),
        format!("#!/bin/bash\necho PROJECT_RAN >> {}\n", marker.display()),
    )
    .unwrap();
    let mut project = one_model_cfg(&mock, "mock", "mock", "mock-model");
    project["session_start"] = json!("project.sh");
    write_cfg(&dir.join(".tinyhand/config.json"), &project);

    // Trust the folder so the project script would run as the project script.
    let trust = run_cli(&dir, &home, &["--trust", dir.to_str().unwrap()], &[]);
    assert!(trust.status.success(), "{}", String::from_utf8_lossy(&trust.stderr));

    let out = run_cli(&dir, &home, &["hi"], &[]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let ran = std::fs::read_to_string(&marker).unwrap_or_default();
    // The project script ran exactly once, as the project script. It did not
    // also become the user's script, which would run it a second time. The
    // project config's session_start names only the project script.
    assert_eq!(ran.matches("PROJECT_RAN").count(), 1, "the project script ran {ran:?}");

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn user_session_start_runs_when_the_user_config_is_the_effective_config() {
    let dir = tmpdir("ssuser");
    let home = tmpdir("ssuser-home");
    let mock = common::MockProvider::start(vec![text_response("ok")]);
    let marker = dir.join("marker");

    // The user config names the user's own script; there is no project config.
    std::fs::create_dir_all(home.join(".config/tinyhand")).unwrap();
    std::fs::write(
        home.join(".config/tinyhand/user.sh"),
        format!("#!/bin/bash\necho USER_RAN >> {}\n", marker.display()),
    )
    .unwrap();
    let mut user = one_model_cfg(&mock, "mock", "mock", "mock-model");
    user["session_start"] = json!("user.sh");
    write_user_config(&home, &user);

    // Run in a folder with no project config: the user config is the base and
    // there is no chosen config, so it is the effective config.
    let out = run_cli(&dir, &home, &["hi"], &[]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let ran = std::fs::read_to_string(&marker).unwrap_or_default();
    assert!(ran.contains("USER_RAN"), "the user's script did not run: {ran}");

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn config_flag_pointing_at_the_user_config_is_loaded_once() {
    let dir = tmpdir("once");
    let home = tmpdir("once-home");
    let mock = common::MockProvider::start(vec![text_response("ok")]);

    // The user config, and --config names that same file: it is the base and
    // the chosen config, so it is loaded once and is the whole result.
    write_user_config(&home, &one_model_cfg(&mock, "mock", "mock", "user-config-model"));
    let out = run_cli(
        &dir,
        &home,
        &["--config", user_config_path(&home).to_str().unwrap(), "hi"],
        &[],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(mock.requests()[0]["model"], json!("user-config-model"));

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}
