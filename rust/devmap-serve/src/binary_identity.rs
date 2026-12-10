//! Whether the executable backing this process has been replaced on disk.
//!
//! One owner for both long-lived servers. The `serve` daemon retires when the
//! answer changes; the MCP server refuses tool calls. Neither may grow its own
//! notion of "the binary changed", because two would disagree about a rebuild
//! that kept the size, or about a probe that could not run.
//!
//! Both the symlink-preserving launch path (`argv[0]`) and the resolved
//! `current_exe()` target are snapshotted. On Linux `current_exe()` reads
//! `/proc/self/exe`, which already dereferences symlinks; watching only
//! `current_exe()` therefore misses symlink-flip upgrades where
//! `/usr/local/bin/devmap` is atomically repointed from `v1/devmap` to
//! `v2/devmap` while `v1/devmap` stays untouched on disk.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

/// Metadata snapshot for one executable path (either the launch path or
/// `current_exe()`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PathIdentity {
    pub(crate) canonical_target: PathBuf,
    pub(crate) size: u64,
    pub(crate) mtime: SystemTime,
}

/// Identity of the executable backing this process: snapshots of both the
/// symlink-preserving launch path (`argv[0]`) and the resolved `current_exe()`.
///
/// The default is the unknown identity (`!is_known()`), which never causes a
/// retirement.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ExecutableIdentity {
    pub(crate) launch_path: Option<PathBuf>,
    pub(crate) launch: Option<PathIdentity>,
    pub(crate) exe: Option<PathIdentity>,
}

impl ExecutableIdentity {
    pub(crate) fn is_known(&self) -> bool {
        self.launch.is_some() || self.exe.is_some()
    }

    pub(crate) fn display_executable(&self) -> String {
        if let Some(ref p) = self.launch_path {
            return p.display().to_string();
        }
        if let Ok(p) = std::env::current_exe() {
            return p.display().to_string();
        }
        "the devmap executable".to_string()
    }
}

/// Cached absolute, symlink-preserving launch path derived once from `argv[0]`
/// so later working-directory changes cannot drift a relative `argv[0]`.
static INITIAL_LAUNCH_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();

fn initial_launch_path() -> Option<&'static Path> {
    INITIAL_LAUNCH_PATH
        .get_or_init(|| {
            let arg0 = std::env::args_os().next()?;
            let exe = std::env::current_exe().ok();
            resolve_launch_path(&arg0, exe.as_deref())
        })
        .as_deref()
}

/// Resolve `arg0` to an absolute path *without* dereferencing its symlinks.
/// Returns `None` if `arg0` cannot be located or does not canonicalize to the
/// same target as `current_exe` at startup (preventing a synthetic `argv[0]`
/// from causing false retirements).
fn resolve_launch_path(arg0: &std::ffi::OsStr, current_exe: Option<&Path>) -> Option<PathBuf> {
    if arg0.is_empty() {
        return None;
    }
    let raw = Path::new(arg0);
    let raw_str = arg0.to_string_lossy();
    let candidate = if raw_str.contains('/') || raw_str.contains('\\') {
        std::path::absolute(raw).ok()?
    } else {
        resolve_on_path_preserving_symlinks(arg0)?
    };
    let cand_canon = std::fs::canonicalize(&candidate).ok()?;
    if let Some(exe) = current_exe {
        if let Ok(exe_canon) = std::fs::canonicalize(exe) {
            if cand_canon != exe_canon {
                return None;
            }
        }
    }
    Some(candidate)
}

fn resolve_on_path_preserving_symlinks(command: &std::ffi::OsStr) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(command);
        if candidate.is_file() {
            return std::path::absolute(candidate).ok();
        }
        #[cfg(windows)]
        {
            let mut with_exe = command.to_os_string();
            with_exe.push(".exe");
            let candidate_exe = dir.join(with_exe);
            if candidate_exe.is_file() {
                return std::path::absolute(candidate_exe).ok();
            }
        }
    }
    None
}

fn stat_path_identity(path: &Path) -> Option<PathIdentity> {
    let canonical_target = std::fs::canonicalize(path).ok()?;
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?;
    Some(PathIdentity {
        canonical_target,
        size: meta.len(),
        mtime,
    })
}

pub(crate) fn identity_for_paths(
    launch_path: Option<&Path>,
    exe_path: Option<&Path>,
) -> ExecutableIdentity {
    ExecutableIdentity {
        launch_path: launch_path.map(Path::to_path_buf),
        launch: launch_path.and_then(stat_path_identity),
        exe: exe_path.and_then(stat_path_identity),
    }
}

/// Identity of the executable backing this process.
///
/// An unknown identity (`!is_known()`) compares equal to another unknown
/// identity in [`should_retire_for_new_binary`], so an undeterminable identity
/// never *causes* a retirement; the server then behaves as it did before this
/// check existed.
pub(crate) fn executable_identity() -> ExecutableIdentity {
    let launch_path = initial_launch_path();
    let exe_path = std::env::current_exe().ok();
    identity_for_paths(launch_path, exe_path.as_deref())
}

/// Whether a changed executable identity means this process is now stale.
///
/// Split from its callers so the policy can be asserted directly.
pub(crate) fn should_retire_for_new_binary(
    started_as: &ExecutableIdentity,
    current: &ExecutableIdentity,
) -> bool {
    if !started_as.is_known() && !current.is_known() {
        return false;
    }
    started_as.launch != current.launch || started_as.exe != current.exe
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(target: &str, size: u64, mtime: SystemTime) -> PathIdentity {
        PathIdentity {
            canonical_target: PathBuf::from(target),
            size,
            mtime,
        }
    }

    #[test]
    fn a_changed_executable_identity_retires_the_daemon() {
        let epoch = std::time::UNIX_EPOCH;
        let started = ExecutableIdentity {
            launch_path: Some(PathBuf::from("/usr/local/bin/devmap")),
            launch: Some(id("/opt/v1/devmap", 1_000, epoch)),
            exe: Some(id("/opt/v1/devmap", 1_000, epoch)),
        };

        assert!(
            !should_retire_for_new_binary(&started, &started),
            "an unchanged binary must not restart the daemon on every tick"
        );

        let size_changed = ExecutableIdentity {
            exe: Some(id("/opt/v1/devmap", 2_000, epoch)),
            ..started.clone()
        };
        assert!(
            should_retire_for_new_binary(&started, &size_changed),
            "a binary whose size changed is a rebuild"
        );

        let mtime_changed = ExecutableIdentity {
            exe: Some(id(
                "/opt/v1/devmap",
                1_000,
                epoch + std::time::Duration::from_secs(1),
            )),
            ..started.clone()
        };
        assert!(
            should_retire_for_new_binary(&started, &mtime_changed),
            "a rebuild that happens to produce the same size still moves mtime"
        );

        let symlink_flipped = ExecutableIdentity {
            launch: Some(id("/opt/v2/devmap", 1_000, epoch)),
            ..started.clone()
        };
        assert!(
            should_retire_for_new_binary(&started, &symlink_flipped),
            "repointing the launch symlink must retire even when v1/devmap is untouched"
        );
    }

    #[test]
    fn an_undeterminable_executable_identity_never_retires() {
        let unknown = ExecutableIdentity {
            launch_path: None,
            launch: None,
            exe: None,
        };
        assert!(!should_retire_for_new_binary(&unknown, &unknown));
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
            executable_identity(),
            "identity must be stable for an unchanged binary"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_flip_on_disk_changes_identity() {
        let base = std::env::temp_dir().join(format!("devmap-symlink-id-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let v1 = base.join("v1");
        let v2 = base.join("v2");
        let link = base.join("devmap");
        std::fs::write(&v1, b"binary-v1").unwrap();
        std::fs::write(&v2, b"binary-v2").unwrap();
        std::os::unix::fs::symlink(&v1, &link).unwrap();

        let before = identity_for_paths(Some(&link), Some(&v1));
        assert!(before.is_known());
        assert!(!should_retire_for_new_binary(&before, &before));

        // Atomically repoint symlink from v1 -> v2 while v1 remains untouched.
        let tmp = base.join("devmap.new");
        std::os::unix::fs::symlink(&v2, &tmp).unwrap();
        std::fs::rename(&tmp, &link).unwrap();

        let after = identity_for_paths(Some(&link), Some(&v1));
        assert!(
            should_retire_for_new_binary(&before, &after),
            "repointing launch symlink must retire even though current_exe still points at v1"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
