//! Tests for the --help / --version flags, and that __exec keeps -h as an
//! ordinary command word.

use std::process::{Command, Stdio};

fn tinyhand_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tinyhand")
}

/// A fresh empty folder. Used as HOME so there is no config and no model, and
/// as a working directory so a stray session would be easy to spot.
fn tmpdir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("th-help-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Run the binary with HOME at an empty folder and no config or model env, so
/// the model is unreachable and there is no config to load.
fn run_bare(args: &[&str], cwd: &std::path::Path, home: &std::path::Path) -> std::process::Output {
    Command::new(tinyhand_bin())
        .args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env_remove("TINYHAND_CONFIG")
        .env_remove("TINYHAND_MODEL")
        .env_remove("TINYHAND_SANDBOX")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn help_flags_print_usage_and_exit_zero_without_config_or_model() {
    let home = tmpdir("home");
    let cwd = tmpdir("cwd");
    for flag in ["--help", "-h"] {
        let out = run_bare(&[flag], &cwd, &home);
        assert!(
            out.status.success(),
            "{flag} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("Usage"), "{flag} stdout: {stdout}");
        // The modes and options the usage text must list.
        for opt in [
            "-m, --model",
            "--session",
            "--config",
            "--acp",
            "--trust",
            "--untrust",
            "-h, --help",
            "-V, --version",
        ] {
            assert!(stdout.contains(opt), "{flag} usage missing {opt}: {stdout}");
        }
        // The environment variables a user sets.
        for var in ["TINYHAND_CONFIG", "TINYHAND_SANDBOX", "TINYHAND_NET"] {
            assert!(stdout.contains(var), "{flag} usage missing {var}: {stdout}");
        }
        // __exec is internal and must not be listed.
        assert!(!stdout.contains("__exec"), "{flag} usage lists __exec: {stdout}");
        // No session was created in the working directory or the home folder.
        assert!(!cwd.join(".tinyhand").exists(), "{flag} created a session in cwd");
        assert!(!home.join(".tinyhand").exists(), "{flag} created a session in home");
    }
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn version_flags_print_the_version_and_exit_zero() {
    let home = tmpdir("vhome");
    let cwd = tmpdir("vcwd");
    let expected = format!("tinyhand {}", env!("CARGO_PKG_VERSION"));
    for flag in ["--version", "-V"] {
        let out = run_bare(&[flag], &cwd, &home);
        assert!(
            out.status.success(),
            "{flag} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(stdout.trim(), expected, "{flag} stdout");
        assert!(!cwd.join(".tinyhand").exists(), "{flag} created a session");
    }
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn exec_command_keeps_help_flags_as_ordinary_words() {
    // __exec is matched before the help flags, so a -h after the -- is an
    // ordinary word of the command: grep runs and the usage is never printed.
    let cwd = tmpdir("exec");
    let out = Command::new(tinyhand_bin())
        .args(["__exec", "--cwd", cwd.to_str().unwrap(), "--", "grep", "-h", "x"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains("Usage"), "the usage was printed: {stdout}");
    // The command path ran, not the help path (which exits 0). grep found no
    // match on the empty stdin, so it exited 1; 126 means the sandbox could
    // not be applied on this kernel, but the command path was still taken.
    let code = out.status.code();
    assert!(code != Some(0), "the help path ran (exit 0)");
    let _ = std::fs::remove_dir_all(&cwd);
}
