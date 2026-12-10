//! Whether the executable backing this process has been replaced on disk.
//!
//! One owner for both long-lived servers. The `serve` daemon retires when the
//! answer changes; the MCP server refuses tool calls. Neither may grow its own
//! notion of "the binary changed", because two would disagree about a rebuild
//! that kept the size, a Linux symlink-flip upgrade, or a probe that could not
//! run.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// File metadata fingerprint of an executable: `(size, mtime)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileFingerprint {
    pub size: u64,
    pub modified: SystemTime,
}

/// Snapshot of the executable backing this process: both the resolved target
/// from `current_exe()` and the symlink-preserving launch path from `argv[0]`.
///
/// On Linux, `std::env::current_exe()` reads `/proc/self/exe`, which the kernel
/// already resolved past any symlink. Repointing `~/.local/bin/devmap` from
/// release A to release B leaves release A untouched on disk, so watching only
/// `current_exe()` misses symlink-flip upgrades completely. Capturing the
/// startup `argv[0]` path without canonicalizing it lets subsequent checks
/// detect when the symlink target or backing file changes.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ExecutableIdentity {
    /// Resolved executable path from `current_exe()`.
    pub resolved_path: Option<PathBuf>,
    /// `(size, mtime)` of `resolved_path`.
    pub resolved_fingerprint: Option<FileFingerprint>,
    /// Startup launch path from `argv[0]`, made absolute without following
    /// symlinks. `None` when `argv[0]` could not be resolved to `resolved_path`.
    pub launch_path: Option<PathBuf>,
    /// Canonical target of `launch_path` at probe time.
    pub launch_target: Option<PathBuf>,
    /// `(size, mtime)` of the file currently behind `launch_path`.
    pub launch_fingerprint: Option<FileFingerprint>,
}

impl ExecutableIdentity {
    /// Whether this snapshot could determine anything at all.
    pub fn is_known(&self) -> bool {
        self.resolved_fingerprint.is_some() || self.launch_path.is_some()
    }

    /// Re-probe the same paths captured in this startup snapshot.
    ///
    /// Uses the startup `launch_path` rather than re-reading `argv[0]` against
    /// a potentially mutated `cwd` or `PATH`.
    pub fn reprobe(&self) -> Self {
        if !self.is_known() {
            return Self::default();
        }
        capture_for_paths(self.resolved_path.clone(), self.launch_path.clone())
    }

    /// Displayable path for diagnostics, preferring the user-facing launch path.
    pub fn display_path(&self) -> String {
        self.launch_path
            .as_ref()
            .or(self.resolved_path.as_ref())
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "the devmap executable".to_string())
    }
}

pub(crate) fn file_fingerprint(path: &Path) -> Option<FileFingerprint> {
    let meta = std::fs::metadata(path).ok()?;
    Some(FileFingerprint {
        size: meta.len(),
        modified: meta.modified().ok()?,
    })
}

/// Build an identity snapshot for an explicit resolved path and optional
/// symlink-preserving launch path.
pub fn capture_for_paths(
    resolved_path: Option<PathBuf>,
    launch_path: Option<PathBuf>,
) -> ExecutableIdentity {
    let resolved_fingerprint = resolved_path.as_deref().and_then(file_fingerprint);
    let launch_target = launch_path
        .as_deref()
        .and_then(|p| std::fs::canonicalize(p).ok());
    let launch_fingerprint = launch_path.as_deref().and_then(file_fingerprint);
    ExecutableIdentity {
        resolved_path,
        resolved_fingerprint,
        launch_path,
        launch_target,
        launch_fingerprint,
    }
}

/// Resolve `argv[0]` to an absolute path while preserving symlinks.
pub(crate) fn resolve_launch_path(
    argv0: Option<&OsStr>,
    cwd: Option<&Path>,
    path_var: Option<&OsStr>,
    resolved_exe: Option<&Path>,
) -> Option<PathBuf> {
    let raw = argv0.filter(|s| !s.is_empty())?;
    let raw_path = Path::new(raw);
    let has_separator = raw_path.components().count() > 1 || raw_path.is_absolute();
    let candidate = if has_separator {
        if raw_path.is_absolute() {
            raw_path.to_path_buf()
        } else {
            let base = cwd?;
            std::path::absolute(base.join(raw_path)).ok()?
        }
    } else {
        find_on_path_preserving_symlinks(raw, path_var?)?
    };

    // Only track `argv[0]` if it actually resolves to the same executable as
    // `current_exe()`. A spoofed `argv[0]` must not cause spurious retirement.
    if let Some(resolved) = resolved_exe {
        let cand_canon = std::fs::canonicalize(&candidate).ok()?;
        let exe_canon = std::fs::canonicalize(resolved).unwrap_or_else(|_| resolved.to_path_buf());
        if cand_canon != exe_canon {
            return None;
        }
    }
    Some(candidate)
}

fn find_on_path_preserving_symlinks(command: &OsStr, path_var: &OsStr) -> Option<PathBuf> {
    let cmd_str = command.to_string_lossy();
    for dir in std::env::split_paths(path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(command);
        if candidate.is_file() {
            return Some(std::path::absolute(&candidate).unwrap_or(candidate));
        }
        #[cfg(windows)]
        if !cmd_str.to_ascii_lowercase().ends_with(".exe") {
            let with_exe = dir.join(format!("{cmd_str}.exe"));
            if with_exe.is_file() {
                return Some(std::path::absolute(&with_exe).unwrap_or(with_exe));
            }
        }
        #[cfg(not(windows))]
        let _ = &cmd_str;
    }
    None
}

/// Identity of the executable backing this process: both `current_exe()` and
/// the symlink-preserving launch path from `argv[0]`.
///
/// An empty identity (`!is_known()`) compares equal to itself, so an
/// undeterminable identity never *causes* a retirement; the server then behaves
/// exactly as it did before this check existed.
pub fn executable_identity() -> ExecutableIdentity {
    let resolved_path = std::env::current_exe()
        .ok()
        .map(|p| std::fs::canonicalize(&p).unwrap_or(p));
    let argv0 = std::env::args_os().next();
    let cwd = std::env::current_dir().ok();
    let path_var = std::env::var_os("PATH");
    let launch_path = resolve_launch_path(
        argv0.as_deref(),
        cwd.as_deref(),
        path_var.as_deref(),
        resolved_path.as_deref(),
    );
    capture_for_paths(resolved_path, launch_path)
}

/// Whether a changed executable identity means this process is now stale.
///
/// Split from its callers so the policy can be asserted directly.
pub fn should_retire_for_new_binary(
    started_as: &ExecutableIdentity,
    current: &ExecutableIdentity,
) -> bool {
    started_as != current
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn identity_with_fp(size: u64, modified: SystemTime) -> ExecutableIdentity {
        ExecutableIdentity {
            resolved_path: Some(PathBuf::from("/opt/devmap/bin/devmap")),
            resolved_fingerprint: Some(FileFingerprint { size, modified }),
            launch_path: None,
            launch_target: None,
            launch_fingerprint: None,
        }
    }

    #[test]
    fn a_changed_executable_identity_retires_the_daemon() {
        let epoch = std::time::UNIX_EPOCH;
        let started = identity_with_fp(1_000, epoch);

        assert!(
            !should_retire_for_new_binary(&started, &started),
            "an unchanged binary must not restart the daemon on every tick"
        );
        assert!(
            should_retire_for_new_binary(&started, &identity_with_fp(2_000, epoch)),
            "a binary whose size changed is a rebuild"
        );
        assert!(
            should_retire_for_new_binary(
                &started,
                &identity_with_fp(1_000, epoch + Duration::from_secs(1)),
            ),
            "a rebuild that happens to produce the same size still moves mtime"
        );
    }

    #[test]
    fn an_undeterminable_executable_identity_never_retires() {
        let unknown = ExecutableIdentity::default();
        assert!(!should_retire_for_new_binary(&unknown, &unknown));
        assert!(!should_retire_for_new_binary(&unknown, &unknown.reprobe()));
    }

    #[test]
    fn executable_identity_resolves_and_is_stable() {
        let first = executable_identity();
        assert!(
            first.is_known(),
            "current_exe/metadata should resolve for the test binary"
        );
        assert_eq!(
            first,
            first.reprobe(),
            "identity must be stable for an unchanged binary"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_flip_upgrade_is_detected_even_when_old_target_is_unchanged() {
        let dir =
            std::env::temp_dir().join(format!("devmap-bin-id-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let v1 = dir.join("devmap-v1");
        let v2 = dir.join("devmap-v2");
        let link = dir.join("devmap");
        std::fs::write(&v1, b"binary-v1").unwrap();
        std::fs::write(&v2, b"binary-v2").unwrap();
        std::os::unix::fs::symlink(&v1, &link).unwrap();

        let v1_canon = std::fs::canonicalize(&v1).unwrap();
        let started = capture_for_paths(Some(v1_canon.clone()), Some(link.clone()));
        assert!(!should_retire_for_new_binary(&started, &started.reprobe()));

        // Flip symlink to v2 while leaving v1 untouched on disk.
        let tmp_link = dir.join("devmap.tmp");
        std::os::unix::fs::symlink(&v2, &tmp_link).unwrap();
        std::fs::rename(&tmp_link, &link).unwrap();

        let after = started.reprobe();
        assert!(
            should_retire_for_new_binary(&started, &after),
            "symlink flip must trigger retirement even though v1 is unchanged"
        );
        assert_eq!(
            after.launch_target,
            Some(std::fs::canonicalize(&v2).unwrap())
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
