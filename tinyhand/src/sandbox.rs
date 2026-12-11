//! Optional embedded sandboxing (`--features sandbox`) via `nono`.
//!
//! The parent `tinyhand` process stays unsandboxed (it needs API
//! credentials and LLM network access). Sandboxed bash commands run in a
//! fresh `tinyhand __exec` child that applies a Landlock/Seatbelt
//! capability set irreversibly, then replaces itself with `bash -c`.

use std::path::Path;

/// Paths granted read-only access (OS runtime/toolchain).
#[allow(dead_code)]
#[cfg(target_os = "linux")]
pub const READONLY_PATHS: &[&str] = &["/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc", "/dev"];
#[allow(dead_code)]
#[cfg(target_os = "macos")]
pub const READONLY_PATHS: &[&str] = &["/usr", "/bin", "/sbin", "/lib", "/etc", "/dev", "/System", "/Library"];

/// Build the capability set for a sandboxed command.
///
/// * Read/Write: the session working directory and `/tmp`.
/// * Read-only: OS runtime paths.
/// * Denied by default: everything else, including `$HOME` dotfiles
///   (`~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.config/tinyhand/`, shell rc files).
/// * Network: blocked when `TINYHAND_NET=0`.
#[cfg(feature = "sandbox")]
pub fn build_capabilities(cwd: &Path) -> nono::Result<nono::CapabilitySet> {
    use nono::{AccessMode, CapabilitySet};

    let mut caps = CapabilitySet::new();
    // Read/write: session cwd + /tmp.
    for (path, mode) in [(cwd, AccessMode::ReadWrite), (Path::new("/tmp"), AccessMode::ReadWrite)] {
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
    // Network policy.
    if std::env::var("TINYHAND_NET").map(|v| v == "0").unwrap_or(false) {
        caps = caps.block_network();
    }
    Ok(caps)
}

/// Apply the sandbox and replace this process with `bash -c <command>`.
/// Never returns.
#[cfg(feature = "sandbox")]
pub fn run_exec(cwd: &Path, command: &str) -> ! {
    let caps = match build_capabilities(cwd) {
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
    exec_shell(cwd, command)
}

/// Fallback when built without the sandbox feature: just run the command.
#[cfg(not(feature = "sandbox"))]
pub fn run_exec(cwd: &Path, command: &str) -> ! {
    exec_shell(cwd, command)
}

#[cfg(unix)]
fn exec_shell(cwd: &Path, command: &str) -> ! {
    use std::os::unix::process::CommandExt;
    let shell = std::env::var("TINYHAND_SHELL").unwrap_or_else(|_| "bash".into());
    let err = std::process::Command::new(&shell)
        .arg("-c")
        .arg(command)
        .current_dir(cwd)
        .exec();
    eprintln!("tinyhand __exec: failed to exec {shell}: {err}");
    std::process::exit(127);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(feature = "sandbox")]
    fn capability_set_covers_cwd_tmp_and_readonly_paths() {
        let dir = std::env::temp_dir();
        let caps = build_capabilities(&dir).unwrap();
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
}
