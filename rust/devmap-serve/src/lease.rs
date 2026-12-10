//! Shared live-server lease files written by `devmap mcp`, `devmap serve`, and
//! `devcouncil mcp` on startup and removed on clean exit.
//!
//! Diagnostics (`devmap doctor`, `devmap paths`) read these files strictly
//! read-only to detect stale long-lived servers across Linux, macOS, and
//! Windows without spawning `ps` or guessing from file mtimes.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::binary_identity::{executable_identity, ExecutableIdentity};

/// Current lease file schema version.
pub const LEASE_SCHEMA_VERSION: u32 = 1;

/// Environment override for the user-scoped lease directory.
///
/// Must be an absolute path when set; a relative path is rejected so a lease
/// never lands inside a repository checkout.
pub const LEASE_DIR_ENV: &str = "DEVCOUNCIL_LEASE_DIR";

/// Server roles recorded in lease files.
pub const ROLE_DEVMAP_MCP: &str = "devmap-mcp";
pub const ROLE_DEVMAP_SERVE: &str = "devmap-serve";
pub const ROLE_DEVCOUNCIL_MCP: &str = "devcouncil-mcp";

/// Target OS family for testable directory resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeasePlatform {
    Windows,
    Mac,
    Unix,
}

impl LeasePlatform {
    pub fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::Mac
        } else {
            Self::Unix
        }
    }
}

/// Shared JSON lease record written by `devcouncil mcp`, `devmap mcp`, and
/// `devmap serve`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServerLeaseRecord {
    pub schema_version: u32,
    pub role: String,
    pub pid: u32,
    pub version: String,
    pub build_id: String,
    pub launch_path: String,
    pub resolved_executable_path: String,
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable_mtime_ns: Option<i128>,
}

/// RAII guard that removes its lease file on clean exit.
pub struct ServerLeaseGuard {
    path: PathBuf,
}

impl ServerLeaseGuard {
    /// Path to the lease file on disk.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ServerLeaseGuard {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_file(&self.path) {
            if err.kind() != std::io::ErrorKind::NotFound {
                warn!(
                    "failed to remove server lease {}: {err}",
                    self.path.display()
                );
            }
        }
    }
}

/// Resolve the user-scoped runtime directory where live server leases live.
pub fn resolve_lease_dir() -> Result<PathBuf, String> {
    resolve_lease_dir_with(&|key| std::env::var_os(key), LeasePlatform::current())
}

/// Pure, testable lease-directory resolution matching the Go implementation in
/// `backend/go_orchestrator/devcouncil/mcp/lease.go`.
pub fn resolve_lease_dir_with(
    env: &dyn Fn(&str) -> Option<OsString>,
    platform: LeasePlatform,
) -> Result<PathBuf, String> {
    let nonempty = |key: &str| env(key).filter(|v| !v.is_empty());
    if let Some(explicit) = nonempty(LEASE_DIR_ENV) {
        let path = PathBuf::from(explicit);
        return if is_platform_absolute(&path, platform) {
            Ok(path)
        } else {
            Err(format!(
                "{LEASE_DIR_ENV}={} is not an absolute path",
                path.display()
            ))
        };
    }
    match platform {
        LeasePlatform::Windows => {
            if let Some(base) = nonempty("LOCALAPPDATA")
                .map(PathBuf::from)
                .filter(|p| is_platform_absolute(p, platform))
            {
                return Ok(base.join("DevCouncil").join("runtime").join("leases"));
            }
            if let Some(home) = nonempty("USERPROFILE")
                .map(PathBuf::from)
                .filter(|p| is_platform_absolute(p, platform))
            {
                return Ok(home
                    .join("AppData")
                    .join("Local")
                    .join("DevCouncil")
                    .join("runtime")
                    .join("leases"));
            }
            Err("no absolute LOCALAPPDATA or USERPROFILE for the lease directory".into())
        }
        LeasePlatform::Mac => {
            let home = nonempty("HOME")
                .map(PathBuf::from)
                .filter(|p| is_platform_absolute(p, platform))
                .ok_or_else(|| "no absolute HOME for the lease directory".to_string())?;
            Ok(home
                .join("Library")
                .join("Caches")
                .join("DevCouncil")
                .join("runtime")
                .join("leases"))
        }
        LeasePlatform::Unix => {
            if let Some(runtime) = nonempty("XDG_RUNTIME_DIR")
                .map(PathBuf::from)
                .filter(|p| is_platform_absolute(p, platform))
            {
                return Ok(runtime.join("devcouncil").join("leases"));
            }
            if let Some(state) = nonempty("XDG_STATE_HOME")
                .map(PathBuf::from)
                .filter(|p| is_platform_absolute(p, platform))
            {
                return Ok(state.join("devcouncil").join("leases"));
            }
            let home = nonempty("HOME")
                .map(PathBuf::from)
                .filter(|p| is_platform_absolute(p, platform))
                .ok_or_else(|| {
                    "no absolute XDG_RUNTIME_DIR, XDG_STATE_HOME, or HOME for the lease directory"
                        .to_string()
                })?;
            Ok(home
                .join(".local")
                .join("state")
                .join("devcouncil")
                .join("leases"))
        }
    }
}

fn is_platform_absolute(path: &Path, platform: LeasePlatform) -> bool {
    if path.is_absolute() {
        return true;
    }
    if platform == LeasePlatform::Windows {
        let s = path.to_string_lossy();
        let bytes = s.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/')
        {
            return true;
        }
        if s.starts_with(r"\\") {
            return true;
        }
    }
    false
}

/// Write a live-server lease for this process and return a guard that removes
/// it on clean exit. Best-effort: logs a warning and returns `None` if the
/// lease directory cannot be created or written.
pub fn acquire_server_lease(role: &str, version: &str, build_id: &str) -> Option<ServerLeaseGuard> {
    let dir = match resolve_lease_dir() {
        Ok(dir) => dir,
        Err(err) => {
            warn!("could not resolve server lease directory for {role}: {err}");
            return None;
        }
    };
    let identity = executable_identity();
    match write_lease_in(&dir, role, version, build_id, &identity) {
        Ok(guard) => Some(guard),
        Err(err) => {
            warn!(
                "could not write server lease for {role} in {}: {err}",
                dir.display()
            );
            None
        }
    }
}

/// Write a lease file atomically into `dir` and return its cleanup guard.
pub fn write_lease_in(
    dir: &Path,
    role: &str,
    version: &str,
    build_id: &str,
    identity: &ExecutableIdentity,
) -> std::io::Result<ServerLeaseGuard> {
    ensure_lease_dir(dir)?;
    let pid = std::process::id();
    let resolved_executable_path = identity
        .resolved_path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let launch_path = identity
        .launch_path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| resolved_executable_path.clone());
    let (executable_size, executable_mtime_ns) = match identity.resolved_fingerprint {
        Some(fp) => (Some(fp.size), system_time_to_unix_nanos(fp.modified)),
        None => (None, None),
    };
    let record = ServerLeaseRecord {
        schema_version: LEASE_SCHEMA_VERSION,
        role: role.to_string(),
        pid,
        version: version.to_string(),
        build_id: build_id.to_string(),
        launch_path,
        resolved_executable_path,
        started_at: format_rfc3339_utc(SystemTime::now()),
        executable_size,
        executable_mtime_ns,
    };
    let payload = serde_json::to_vec_pretty(&record)
        .map_err(|err| std::io::Error::other(format!("serialize lease: {err}")))?;
    let final_path = dir.join(format!("{role}-{pid}.json"));
    let tmp_path = dir.join(format!(".{role}-{pid}.tmp"));
    std::fs::write(&tmp_path, payload)?;
    std::fs::rename(&tmp_path, &final_path)?;
    Ok(ServerLeaseGuard { path: final_path })
}

fn ensure_lease_dir(dir: &Path) -> std::io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

pub fn system_time_to_unix_nanos(time: SystemTime) -> Option<i128> {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => Some(d.as_nanos() as i128),
        Err(err) => Some(-(err.duration().as_nanos() as i128)),
    }
}

/// Format a `SystemTime` as an RFC 3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SSZ`)
/// without external date crates.
pub fn format_rfc3339_utc(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let hour = sod / 3_600;
    let minute = (sod % 3_600) / 60;
    let second = sod % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| OsString::from(v))
        }
    }

    #[test]
    fn resolve_lease_dir_honours_env_override_and_rejects_relative() {
        let ok = resolve_lease_dir_with(
            &env_of(&[(LEASE_DIR_ENV, "/tmp/custom-leases")]),
            LeasePlatform::Unix,
        );
        assert_eq!(ok.unwrap(), PathBuf::from("/tmp/custom-leases"));

        let rel = resolve_lease_dir_with(
            &env_of(&[(LEASE_DIR_ENV, "relative/leases")]),
            LeasePlatform::Unix,
        );
        assert!(rel.is_err());
    }

    #[test]
    fn resolve_lease_dir_matches_platform_conventions() {
        assert_eq!(
            resolve_lease_dir_with(
                &env_of(&[("XDG_RUNTIME_DIR", "/run/user/1000"), ("HOME", "/home/u")]),
                LeasePlatform::Unix
            )
            .unwrap(),
            PathBuf::from("/run/user/1000/devcouncil/leases")
        );
        assert_eq!(
            resolve_lease_dir_with(&env_of(&[("HOME", "/home/u")]), LeasePlatform::Unix).unwrap(),
            PathBuf::from("/home/u/.local/state/devcouncil/leases")
        );
        assert_eq!(
            resolve_lease_dir_with(&env_of(&[("HOME", "/Users/u")]), LeasePlatform::Mac).unwrap(),
            PathBuf::from("/Users/u/Library/Caches/DevCouncil/runtime/leases")
        );
        assert_eq!(
            resolve_lease_dir_with(
                &env_of(&[("LOCALAPPDATA", r"C:\Users\u\AppData\Local")]),
                LeasePlatform::Windows
            )
            .unwrap(),
            PathBuf::from(r"C:\Users\u\AppData\Local")
                .join("DevCouncil")
                .join("runtime")
                .join("leases")
        );
        assert_eq!(
            resolve_lease_dir_with(
                &env_of(&[("USERPROFILE", r"C:\Users\u")]),
                LeasePlatform::Windows
            )
            .unwrap(),
            PathBuf::from(r"C:\Users\u")
                .join("AppData")
                .join("Local")
                .join("DevCouncil")
                .join("runtime")
                .join("leases")
        );
    }

    #[test]
    fn write_lease_creates_json_and_drop_removes_it() {
        let dir = std::env::temp_dir().join(format!("devmap-lease-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let id = executable_identity();
        let path = {
            let guard = write_lease_in(&dir, ROLE_DEVMAP_MCP, "0.2.5", "abc123def456", &id)
                .expect("write lease");
            let p = guard.path().to_path_buf();
            assert!(p.is_file());
            let raw = std::fs::read_to_string(&p).unwrap();
            let rec: ServerLeaseRecord = serde_json::from_str(&raw).unwrap();
            assert_eq!(rec.schema_version, LEASE_SCHEMA_VERSION);
            assert_eq!(rec.role, ROLE_DEVMAP_MCP);
            assert_eq!(rec.pid, std::process::id());
            assert_eq!(rec.version, "0.2.5");
            assert_eq!(rec.build_id, "abc123def456");
            assert!(!rec.started_at.is_empty());
            p
        };
        assert!(!path.exists(), "lease file must be removed on drop");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_rfc3339_utc_formats_epoch_and_known_date() {
        assert_eq!(format_rfc3339_utc(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        let known = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        assert_eq!(format_rfc3339_utc(known), "2023-11-14T22:13:20Z");
    }
}
