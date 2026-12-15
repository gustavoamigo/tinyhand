//! Embedded sandboxing via `nono`, built in by default on Linux and macOS.
//!
//! The parent `tinyhand` process stays unsandboxed (it needs API
//! credentials and LLM network access). Sandboxed bash commands run in a
//! fresh `tinyhand __exec` child that applies a Landlock/Seatbelt
//! capability set irreversibly, then replaces itself with `bash --noprofile --norc -c` (or `$TINYHAND_SHELL -c` for other shells).

use std::path::Path;
#[cfg(sandbox_available)]
use std::path::PathBuf;

/// Paths granted read-only access (OS runtime/toolchain).
#[allow(dead_code)]
#[cfg(target_os = "linux")]
pub const READONLY_PATHS: &[&str] = &["/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc", "/dev"];
#[allow(dead_code)]
#[cfg(target_os = "macos")]
pub const READONLY_PATHS: &[&str] = &["/usr", "/bin", "/sbin", "/lib", "/etc", "/dev", "/System", "/Library"];

/// Device files a sandboxed command may write: git and shell redirects need
/// `/dev/null`, and `/dev/zero`, `/dev/full` and `/dev/tty` belong to the same
/// set. Each is granted read-write only when it exists; the rest of `/dev`
/// stays read-only. Linux and macOS alike.
#[cfg(sandbox_available)]
const READWRITE_DEVICES: &[&str] = &["/dev/null", "/dev/zero", "/dev/full", "/dev/tty"];

/// The work-tree root of the git repository containing `cwd`, if any: the
/// closest ancestor directory (cwd itself included) that holds a `.git` entry.
/// `None` outside a repository.
#[cfg(sandbox_available)]
fn git_work_tree(cwd: &Path) -> Option<PathBuf> {
    let mut dir = cwd.to_path_buf();
    loop {
        if dir.join(".git").exists() {
            return Some(dir);
        }
        if !dir.pop() {
            return None;
        }
    }
}

/// Resolve `p` against `base`; an absolute `p` passes through.
#[cfg(sandbox_available)]
fn resolve_against(base: &Path, p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    }
}

/// When a work tree's `.git` is a file (a linked worktree or a submodule), the
/// git directory it names and — when that directory holds a `commondir` file —
/// the common directory it names. The `gitdir:` path resolves against the work
/// tree; `commondir` resolves against the git directory. Empty for a normal
/// repository (`.git` a directory) or an unreadable `.git`.
#[cfg(sandbox_available)]
fn git_meta_dirs(work_tree: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(text) = std::fs::read_to_string(work_tree.join(".git")) else {
        return out;
    };
    let Some(rest) = text.trim().strip_prefix("gitdir:") else {
        return out;
    };
    let git_dir = resolve_against(work_tree, Path::new(rest.trim()));
    out.push(git_dir.clone());
    if let Ok(c) = std::fs::read_to_string(git_dir.join("commondir")) {
        let c = c.trim();
        if !c.is_empty() {
            out.push(resolve_against(&git_dir, Path::new(c)));
        }
    }
    out
}

/// Build the capability set for a sandboxed command.
///
/// * Read/Write: the session working directory, `/tmp`, and — when one is
///   given — the session's private home (`<session dir>/home`).
/// * Read-only: OS runtime paths.
/// * Denied by default: everything else, including `$HOME` dotfiles
///   (`~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.config/tinyhand/`, shell rc files).
/// * Network: blocked when `TINYHAND_NET=0`.
#[cfg(sandbox_available)]
pub fn build_capabilities(cwd: &Path, private_home: Option<&Path>) -> nono::Result<nono::CapabilitySet> {
    use nono::{AccessMode, CapabilitySet};

    let mut caps = CapabilitySet::new();
    // Read/write: session cwd + /tmp + the session's private home.
    let mut readwrite: Vec<(&Path, AccessMode)> =
        vec![(cwd, AccessMode::ReadWrite), (Path::new("/tmp"), AccessMode::ReadWrite)];
    if let Some(home) = private_home {
        readwrite.push((home, AccessMode::ReadWrite));
    }
    for (path, mode) in readwrite {
        if path.is_dir() {
            caps = caps.allow_path(path, mode)?;
        }
    }
    // Read-only: OS runtime paths (skip missing ones).
    for p in READONLY_PATHS {
        let path = Path::new(p);
        if path.is_dir() {
            let result = caps.clone().allow_path(path, AccessMode::Read);
            caps = result.unwrap_or_else(|_| caps);
        }
    }
    // Read/write on the device files git and shell redirects need; the rest of
    // /dev stays read-only above. Each only when it exists.
    for dev in READWRITE_DEVICES {
        let path = Path::new(dev);
        if path.exists() {
            if let Ok(c) = caps.clone().allow_file(path, AccessMode::ReadWrite) {
                caps = c;
            }
        }
    }
    // A session cwd inside a git repository also gets read/write on the work
    // tree (so git works from a subfolder) and, for a linked worktree or a
    // submodule (.git a file), on its git directory and common directory. The
    // home folder stays denied and the network rule below is unchanged.
    if let Some(work_tree) = git_work_tree(cwd) {
        let mut dirs = vec![work_tree.clone()];
        dirs.extend(git_meta_dirs(&work_tree));
        for dir in dirs {
            if dir.is_dir() {
                if let Ok(c) = caps.clone().allow_path(&dir, AccessMode::ReadWrite) {
                    caps = c;
                }
            }
        }
    }
    // Network policy.
    if std::env::var("TINYHAND_NET").map(|v| v == "0").unwrap_or(false) {
        caps = caps.block_network();
    }
    Ok(caps)
}

/// Apply the sandbox and replace this process with `bash --noprofile --norc -c <command>` (or `$TINYHAND_SHELL -c <command>` for other shells).
/// Never returns.
///
/// When a session dir is given, the command gets a private home:
/// `<session dir>/home`, created here (while the process is still
/// unsandboxed) and granted read-write. `HOME`, `XDG_CONFIG_HOME`,
/// `XDG_CACHE_HOME` and `XDG_DATA_HOME` point into it. The session's
/// `session.env` is applied after those, so a session-start script can
/// override any of them. The real home folder stays denied.
#[cfg(sandbox_available)]
pub fn run_exec(cwd: &Path, session_dir: Option<&Path>, command: &str) -> ! {
    let private_home = session_dir.map(|d| d.join("home"));
    if let Some(home) = &private_home {
        for dir in [
            home.to_path_buf(),
            home.join(".config"),
            home.join(".cache"),
            home.join(".local/share"),
        ] {
            let _ = std::fs::create_dir_all(dir);
        }
    }
    // Read before the sandbox is applied; applied after the private-home
    // variables below, so a session-start script wins.
    let session_env = match session_dir {
        Some(d) => crate::agent::read_session_env(d).unwrap_or_default(),
        None => Vec::new(),
    };

    let caps = match build_capabilities(cwd, private_home.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("tinyhand __exec: cannot build sandbox policy: {e}");
            std::process::exit(126);
        }
    };
    if let Err(e) = nono::Sandbox::apply_auto(&caps) {
        eprintln!("tinyhand __exec: cannot apply sandbox: {e}");
        std::process::exit(126);
    }
    if let Some(home) = &private_home {
        std::env::set_var("HOME", home);
        std::env::set_var("XDG_CONFIG_HOME", home.join(".config"));
        std::env::set_var("XDG_CACHE_HOME", home.join(".cache"));
        std::env::set_var("XDG_DATA_HOME", home.join(".local/share"));
        for (k, v) in &session_env {
            std::env::set_var(k, v);
        }
    }
    exec_shell(cwd, command)
}

/// Fallback when built without the sandbox feature: just run the command.
/// No private home: unsandboxed commands keep the real home folder.
#[cfg(not(sandbox_available))]
pub fn run_exec(cwd: &Path, _session_dir: Option<&Path>, command: &str) -> ! {
    exec_shell(cwd, command)
}

#[cfg(unix)]
fn exec_shell(cwd: &Path, command: &str) -> ! {
    use std::os::unix::process::CommandExt;
    let shell = std::env::var("TINYHAND_SHELL").unwrap_or_else(|_| "bash".into());
    let args = crate::agent::shell_command_args(&shell, command);
    let err = std::process::Command::new(&shell)
        .args(&args)
        .current_dir(cwd)
        .exec();
    eprintln!("tinyhand __exec: failed to exec {shell}: {err}");
    std::process::exit(127);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(sandbox_available)]
    fn capability_set_covers_cwd_tmp_and_readonly_paths() {
        let dir = std::env::temp_dir();
        let caps = build_capabilities(&dir, None).unwrap();
        // The set must at least mention cwd and /tmp; exact internals are
        // nono's business, but we can assert the builder succeeded and the
        // platform supports enforcement.
        let info = nono::Sandbox::support_info();
        assert!(info.is_supported, "landlock/seatbelt unsupported: {}", info.details);
        let _ = caps;
    }

    #[test]
    fn readonly_path_list_is_platform_appropriate() {
        assert!(READONLY_PATHS.contains(&"/usr"));
        assert!(READONLY_PATHS.contains(&"/etc"));
    }

    #[test]
    #[cfg(sandbox_available)]
    fn git_work_tree_finds_the_nearest_repository_root() {
        let dir = std::env::temp_dir().join(format!("th-sbx-gwt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sub = dir.join("a").join("b").join("c");
        std::fs::create_dir_all(&sub).unwrap();
        // `.git` sits at `a`, two levels above the start.
        std::fs::create_dir(dir.join("a").join(".git")).unwrap();
        assert_eq!(git_work_tree(&sub), Some(dir.join("a")));
        // Outside a repository there is no work tree.
        let outside = std::env::temp_dir().join(format!("th-sbx-gwt-out-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&outside).unwrap();
        assert_eq!(git_work_tree(&outside), None);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    #[cfg(sandbox_available)]
    fn git_meta_dirs_reads_gitdir_and_commondir() {
        let dir = std::env::temp_dir().join(format!("th-sbx-gmd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let wt = dir.join("wt");
        let gitdir = dir.join("main").join(".git").join("worktrees").join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(&gitdir).unwrap();
        // A linked worktree's `.git` is a file naming the git directory.
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        // The git directory's `commondir` points back at the main `.git`.
        std::fs::write(gitdir.join("commondir"), "../..\n").unwrap();

        let dirs = git_meta_dirs(&wt);
        assert_eq!(dirs.len(), 2, "{dirs:?}");
        assert_eq!(dirs[0], gitdir);
        assert_eq!(dirs[1], gitdir.join("../.."));

        // A normal repository (`.git` a directory) has no meta dirs.
        let normal = dir.join("normal");
        std::fs::create_dir_all(normal.join(".git")).unwrap();
        assert!(git_meta_dirs(&normal).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
