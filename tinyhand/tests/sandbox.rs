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

// -- device files and git repositories (the two sandbox fixes) --------------

/// A HOME the sandbox denies: outside the granted `/tmp`, so no `~/.gitconfig`,
/// credentials or keys are reachable. `/var/tmp` is world-writable and is not
/// a granted path, so the sandbox blocks it.
#[cfg(feature = "sandbox")]
fn denied_home(tag: &str) -> std::path::PathBuf {
    let home = std::path::Path::new("/var/tmp")
        .join(format!("th-sbx-home-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    home
}

/// Run a git setup command outside the sandbox, with a temporary HOME and an
/// identity from the environment (the sandbox denies `~/.gitconfig`).
#[cfg(feature = "sandbox")]
fn run_git(dir: &std::path::Path, home: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("HOME", home)
        .env("GIT_AUTHOR_NAME", "Tinyhand Test")
        .env("GIT_AUTHOR_EMAIL", "test@tinyhand.invalid")
        .env("GIT_COMMITTER_NAME", "Tinyhand Test")
        .env("GIT_COMMITTER_EMAIL", "test@tinyhand.invalid")
        .output()
        .unwrap()
}

#[cfg(feature = "sandbox")]
#[test]
fn exec_sandbox_grants_device_files() {
    let dir = tmpdir("dev");
    let home = denied_home("dev");
    // `echo x > /dev/null` must succeed, and a `/dev/null` redirect must not
    // fail with "Permission denied" (the rest of /dev stays read-only).
    let out = Command::new(tinyhand_bin())
        .args(["__exec", "--cwd", dir.to_str().unwrap(), "--"])
        .arg("echo x > /dev/null && echo NULL_WRITE_OK; ls missing 2>/dev/null; echo LS_EXIT=$?")
        .env("HOME", home.to_str().unwrap())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.code() == Some(126) {
        eprintln!("skipping: sandbox unsupported on this kernel: {stderr}");
        return;
    }
    assert!(stdout.contains("NULL_WRITE_OK"), "stdout: {stdout} stderr: {stderr}");
    assert!(
        !stderr.contains("Permission denied"),
        "the /dev/null redirect failed: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[cfg(feature = "sandbox")]
#[test]
fn exec_sandbox_grants_the_git_repo_from_a_subfolder() {
    let dir = tmpdir("gitrepo");
    let home = denied_home("gitrepo");
    let repo = dir.join("repo");
    let sub = repo.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let init = run_git(&repo, &home, &["init", "-q"]);
    assert!(init.status.success(), "git init failed: {}", String::from_utf8_lossy(&init.stderr));
    std::fs::write(repo.join("hello.txt"), "hello\n").unwrap();

    // cwd in a subfolder: the work tree is granted, so git status/add/commit
    // all succeed (identity from the environment, ~/.gitconfig unreadable).
    let out = Command::new(tinyhand_bin())
        .args(["__exec", "--cwd", sub.to_str().unwrap(), "--"])
        .arg("git status --porcelain && echo STATUS_OK; git add ../hello.txt && echo ADD_OK; git commit -q -m init && echo COMMIT_OK")
        .env("HOME", home.to_str().unwrap())
        .env("GIT_AUTHOR_NAME", "Tinyhand Test")
        .env("GIT_AUTHOR_EMAIL", "test@tinyhand.invalid")
        .env("GIT_COMMITTER_NAME", "Tinyhand Test")
        .env("GIT_COMMITTER_EMAIL", "test@tinyhand.invalid")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.code() == Some(126) {
        eprintln!("skipping: sandbox unsupported on this kernel: {stderr}");
        return;
    }
    assert!(stdout.contains("STATUS_OK"), "git status failed: {stdout} {stderr}");
    assert!(stdout.contains("ADD_OK"), "git add failed: {stdout} {stderr}");
    assert!(stdout.contains("COMMIT_OK"), "git commit failed: {stdout} {stderr}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[cfg(feature = "sandbox")]
#[test]
fn exec_sandbox_grants_a_git_worktree() {
    let dir = tmpdir("gitwt");
    let home = denied_home("gitwt");
    let main = dir.join("main");
    let wt = dir.join("wt");
    std::fs::create_dir_all(&main).unwrap();
    assert!(run_git(&main, &home, &["init", "-q", "-b", "master"]).status.success());
    std::fs::write(main.join("f.txt"), "init\n").unwrap();
    assert!(run_git(&main, &home, &["add", "f.txt"]).status.success());
    assert!(run_git(&main, &home, &["commit", "-q", "-m", "init"]).status.success());
    // A linked worktree: its .git is a file naming the git directory, which has
    // a commondir pointing back at the main .git.
    assert!(run_git(&main, &home, &["worktree", "add", wt.to_str().unwrap()]).status.success());

    let out = Command::new(tinyhand_bin())
        .args(["__exec", "--cwd", wt.to_str().unwrap(), "--"])
        .arg("echo change >> f.txt && git status --porcelain && git add f.txt && git commit -q -m second && echo WT_COMMIT_OK")
        .env("HOME", home.to_str().unwrap())
        .env("GIT_AUTHOR_NAME", "Tinyhand Test")
        .env("GIT_AUTHOR_EMAIL", "test@tinyhand.invalid")
        .env("GIT_COMMITTER_NAME", "Tinyhand Test")
        .env("GIT_COMMITTER_EMAIL", "test@tinyhand.invalid")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.code() == Some(126) {
        eprintln!("skipping: sandbox unsupported on this kernel: {stderr}");
        return;
    }
    assert!(stdout.contains("WT_COMMIT_OK"), "worktree git failed: {stdout} {stderr}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[cfg(feature = "sandbox")]
#[test]
fn exec_sandbox_home_stays_unreadable() {
    let dir = tmpdir("homeread");
    let home = denied_home("homeread");
    std::fs::write(home.join("secret.txt"), "top-secret-content").unwrap();
    let out = Command::new(tinyhand_bin())
        .args(["__exec", "--cwd", dir.to_str().unwrap(), "--"])
        .arg("cat \"$HOME/secret.txt\" 2>/dev/null && echo HOME_READ_OK || echo HOME_READ_BLOCKED")
        .env("HOME", home.to_str().unwrap())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.code() == Some(126) {
        eprintln!("skipping: sandbox unsupported on this kernel: {stderr}");
        return;
    }
    assert!(stdout.contains("HOME_READ_BLOCKED"), "stdout: {stdout}");
    assert!(!stdout.contains("top-secret-content"), "home content leaked: {stdout}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

#[cfg(feature = "sandbox")]
#[test]
fn exec_sandbox_write_outside_the_granted_folders_fails() {
    let dir = tmpdir("outside");
    let home = denied_home("outside");
    let repo = dir.join("repo");
    let sub = repo.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    assert!(run_git(&repo, &home, &["init", "-q"]).status.success());

    // cwd, /tmp and the granted repository are writable; the denied HOME and
    // the read-only /etc are not.
    let out = Command::new(tinyhand_bin())
        .args(["__exec", "--cwd", sub.to_str().unwrap(), "--"])
        .arg(
            "if echo x > in_sub.txt; then echo SUB_OK; else echo SUB_FAIL; fi; \
             if echo x > ../repo_file.txt; then echo REPO_OK; else echo REPO_FAIL; fi; \
             if echo x > /tmp/tinyhand-sbx-outside-probe.txt; then echo TMP_OK; else echo TMP_FAIL; fi; \
             if echo x > \"$HOME/leak.txt\"; then echo HOME_WRITE_OK; else echo HOME_WRITE_BLOCKED; fi; \
             if echo x > /etc/tinyhand-sbx-outside; then echo ETC_WRITE_OK; else echo ETC_WRITE_BLOCKED; fi",
        )
        .env("HOME", home.to_str().unwrap())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.code() == Some(126) {
        eprintln!("skipping: sandbox unsupported on this kernel: {stderr}");
        return;
    }
    assert!(stdout.contains("SUB_OK"), "cwd write failed: {stdout}");
    assert!(stdout.contains("REPO_OK"), "granted repo write failed: {stdout}");
    assert!(stdout.contains("TMP_OK"), "/tmp write failed: {stdout}");
    assert!(stdout.contains("HOME_WRITE_BLOCKED"), "denied HOME write not blocked: {stdout}");
    assert!(stdout.contains("ETC_WRITE_BLOCKED"), "/etc write not blocked: {stdout}");
    let _ = std::fs::remove_file("/tmp/tinyhand-sbx-outside-probe.txt");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}

// -- the session's private home ---------------------------------------------

/// A denied HOME that holds the git files a real machine has: `~/.gitconfig`,
/// `~/.config/git/config`, `~/.config/git/ignore` and
/// `~/.config/git/attributes`. The sandbox denies the home, so all four are
/// present but unreadable — the case that made git fail before the private
/// home existed.
#[cfg(feature = "sandbox")]
fn denied_home_with_git_files(tag: &str) -> std::path::PathBuf {
    let home = denied_home(tag);
    std::fs::write(
        home.join(".gitconfig"),
        "[user]\n\tname = Real Home User\n\temail = real@home.invalid\n",
    )
    .unwrap();
    let git = home.join(".config").join("git");
    std::fs::create_dir_all(&git).unwrap();
    std::fs::write(
        git.join("config"),
        "[user]\n\tname = Real XDG User\n\temail = realxdg@home.invalid\n",
    )
    .unwrap();
    std::fs::write(git.join("ignore"), "ignored-by-real-home\n").unwrap();
    std::fs::write(git.join("attributes"), "* -crlf\n").unwrap();
    home
}

/// A session folder under `/var/tmp` (a denied path), so its private home
/// `<session dir>/home` is reachable only through the sandbox's explicit
/// read-write grant. The private home is created here; the test writes into
/// it before the sandboxed command runs.
#[cfg(feature = "sandbox")]
fn private_session(tag: &str) -> std::path::PathBuf {
    let sdir = std::path::Path::new("/var/tmp")
        .join(format!("th-sbx-sess-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&sdir);
    std::fs::create_dir_all(sdir.join("home")).unwrap();
    sdir
}

#[cfg(feature = "sandbox")]
#[test]
fn exec_sandbox_private_home_git_from_a_subfolder() {
    let dir = tmpdir("phgit");
    let real_home = denied_home_with_git_files("phgit");
    let sdir = private_session("phgit");
    let repo = dir.join("repo");
    let sub = repo.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    assert!(run_git(&repo, &real_home, &["init", "-q", "-b", "master"]).status.success());
    std::fs::write(repo.join("hello.txt"), "hello\n").unwrap();
    // The identity lives in the private home, not the denied real home.
    std::fs::write(
        sdir.join("home").join(".gitconfig"),
        "[user]\n\tname = Private Home User\n\temail = private@home.invalid\n",
    )
    .unwrap();

    // HOME points at the real home (as on a real machine), but the sandboxed
    // command gets the private home, so git reads its `.gitconfig` and the
    // denied real-home files are never touched.
    let out = Command::new(tinyhand_bin())
        .args(["__exec", "--cwd", sub.to_str().unwrap(), "--session-dir", sdir.to_str().unwrap(), "--"])
        .arg("git status --porcelain && echo STATUS_OK; git add -A && echo ADD_OK; git commit -qm init && echo COMMIT_OK; git log -1 --format=%an")
        .env("HOME", real_home.to_str().unwrap())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.code() == Some(126) {
        eprintln!("skipping: sandbox unsupported on this kernel: {stderr}");
        return;
    }
    assert!(stdout.contains("STATUS_OK"), "git status failed: {stdout} {stderr}");
    assert!(stdout.contains("ADD_OK"), "git add failed: {stdout} {stderr}");
    assert!(stdout.contains("COMMIT_OK"), "git commit failed: {stdout} {stderr}");
    assert!(
        stdout.contains("Private Home User"),
        "identity did not come from the private home: {stdout} {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&real_home);
    let _ = std::fs::remove_dir_all(&sdir);
}

#[cfg(feature = "sandbox")]
#[test]
fn exec_sandbox_private_home_git_in_a_worktree() {
    let dir = tmpdir("phgitwt");
    let real_home = denied_home_with_git_files("phgitwt");
    let sdir = private_session("phgitwt");
    let main = dir.join("main");
    let wt = dir.join("wt");
    std::fs::create_dir_all(&main).unwrap();
    assert!(run_git(&main, &real_home, &["init", "-q", "-b", "master"]).status.success());
    std::fs::write(main.join("f.txt"), "init\n").unwrap();
    assert!(run_git(&main, &real_home, &["add", "f.txt"]).status.success());
    assert!(run_git(&main, &real_home, &["commit", "-q", "-m", "init"]).status.success());
    assert!(run_git(&main, &real_home, &["worktree", "add", wt.to_str().unwrap()]).status.success());
    std::fs::write(
        sdir.join("home").join(".gitconfig"),
        "[user]\n\tname = Private Home User\n\temail = private@home.invalid\n",
    )
    .unwrap();

    let out = Command::new(tinyhand_bin())
        .args(["__exec", "--cwd", wt.to_str().unwrap(), "--session-dir", sdir.to_str().unwrap(), "--"])
        .arg("git status --porcelain && echo STATUS_OK; echo change >> f.txt && git add f.txt && echo ADD_OK; git commit -qm second && echo COMMIT_OK; git log -1 --format=%an")
        .env("HOME", real_home.to_str().unwrap())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.code() == Some(126) {
        eprintln!("skipping: sandbox unsupported on this kernel: {stderr}");
        return;
    }
    assert!(stdout.contains("STATUS_OK"), "git status failed: {stdout} {stderr}");
    assert!(stdout.contains("ADD_OK"), "git add failed: {stdout} {stderr}");
    assert!(stdout.contains("COMMIT_OK"), "git commit failed: {stdout} {stderr}");
    assert!(
        stdout.contains("Private Home User"),
        "identity did not come from the private home: {stdout} {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&real_home);
    let _ = std::fs::remove_dir_all(&sdir);
}

#[cfg(feature = "sandbox")]
#[test]
fn exec_sandbox_echoes_the_private_home() {
    let dir = tmpdir("phhome");
    let sdir = private_session("phhome");
    let out = Command::new(tinyhand_bin())
        .args(["__exec", "--cwd", dir.to_str().unwrap(), "--session-dir", sdir.to_str().unwrap(), "--"])
        .arg("echo $HOME")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.code() == Some(126) {
        eprintln!("skipping: sandbox unsupported on this kernel: {stderr}");
        return;
    }
    assert_eq!(stdout.trim(), sdir.join("home").to_str().unwrap(), "stdout: {stdout} {stderr}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&sdir);
}

#[cfg(feature = "sandbox")]
#[test]
fn exec_sandbox_write_to_home_lands_in_the_private_home() {
    let dir = tmpdir("phwrite");
    let sdir = private_session("phwrite");
    let out = Command::new(tinyhand_bin())
        .args(["__exec", "--cwd", dir.to_str().unwrap(), "--session-dir", sdir.to_str().unwrap(), "--"])
        .arg("echo hi > ~/marker.txt && echo WRITE_OK")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.code() == Some(126) {
        eprintln!("skipping: sandbox unsupported on this kernel: {stderr}");
        return;
    }
    assert!(stdout.contains("WRITE_OK"), "write to ~ failed: {stdout} {stderr}");
    let marker = sdir.join("home").join("marker.txt");
    assert!(marker.is_file(), "the file did not land in the private home");
    assert_eq!(std::fs::read_to_string(marker).unwrap().trim(), "hi");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&sdir);
}

#[cfg(feature = "sandbox")]
#[test]
fn exec_sandbox_real_home_stays_unreadable() {
    let dir = tmpdir("phread");
    let real_home = denied_home_with_git_files("phread");
    std::fs::write(real_home.join("secret.txt"), "top-secret-content").unwrap();
    let sdir = private_session("phread");
    // The private home is set up, but the real home's files stay denied.
    let out = Command::new(tinyhand_bin())
        .args(["__exec", "--cwd", dir.to_str().unwrap(), "--session-dir", sdir.to_str().unwrap(), "--"])
        .arg(format!(
            "cat {} 2>/dev/null && echo REAL_READ_OK || echo REAL_READ_BLOCKED",
            real_home.join("secret.txt").display()
        ))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.code() == Some(126) {
        eprintln!("skipping: sandbox unsupported on this kernel: {stderr}");
        return;
    }
    assert!(stdout.contains("REAL_READ_BLOCKED"), "stdout: {stdout}");
    assert!(!stdout.contains("top-secret-content"), "real home content leaked: {stdout}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&real_home);
    let _ = std::fs::remove_dir_all(&sdir);
}

#[cfg(feature = "sandbox")]
#[test]
fn exec_sandbox_session_env_home_wins() {
    let dir = tmpdir("phenv");
    let sdir = private_session("phenv");
    // A session-start script can set HOME in session.env; it is applied after
    // the private-home variables, so it wins.
    std::fs::write(sdir.join("session.env"), "HOME=/custom/home\n").unwrap();
    let out = Command::new(tinyhand_bin())
        .args(["__exec", "--cwd", dir.to_str().unwrap(), "--session-dir", sdir.to_str().unwrap(), "--"])
        .arg("echo $HOME")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.code() == Some(126) {
        eprintln!("skipping: sandbox unsupported on this kernel: {stderr}");
        return;
    }
    assert_eq!(stdout.trim(), "/custom/home", "stdout: {stdout} {stderr}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&sdir);
}

#[cfg(feature = "sandbox")]
#[test]
fn unsandboxed_commands_keep_the_real_home() {
    let dir = tmpdir("unsbx");
    let work = dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let real_home = dir.join("realhome");
    std::fs::create_dir_all(&real_home).unwrap();
    let mock = common::MockProvider::start(vec![
        bash_response("c1", "echo $HOME"),
        text_response("done"),
    ]);
    let config = write_config(&dir, &mock.config_json());
    // TINYHAND_SANDBOX unset: the command runs unsandboxed and keeps the real
    // home; the private home is a sandbox-only feature.
    let out = Command::new(tinyhand_bin())
        .args(["--session", work.join("s.jsonl").to_str().unwrap(), "run"])
        .current_dir(&work)
        .env("TINYHAND_CONFIG", &config)
        .env("HOME", &real_home)
        .env_remove("TINYHAND_SANDBOX")
        .env_remove("TINYHAND_MODEL")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let msgs = common::read_jsonl(&work.join("s.jsonl"));
    let tool_msg = msgs.iter().find(|m| m["role"] == "tool").expect("tool message");
    let content = tool_msg["content"].as_str().unwrap();
    assert!(
        content.contains(real_home.to_str().unwrap()),
        "unsandboxed command did not see the real home: {content}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
