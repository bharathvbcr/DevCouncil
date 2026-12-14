//! Cross-platform OS process inspection for stale server detection.
//!
//! Matches running `devmap mcp`, `devmap serve`, and `devcouncil mcp`
//! processes across Linux, macOS, and Windows without creating any runtime
//! state files on disk and without executing binaries from the user's `PATH`
//! or repository.
//!
//! Each matched process's executable path is queried through OS APIs:
//! - Linux: `/proc/<pid>/cmdline`, `/proc/<pid>/exe`, `/proc/<pid>/stat`
//! - macOS: system `/bin/ps` (via `resolve_outside`) + `proc_pidpath`
//! - Windows: `CreateToolhelp32Snapshot`, `OpenProcess`,
//!   `QueryFullProcessImageNameW`, `GetProcessTimes`, and
//!   `NtQueryInformationProcess(ProcessCommandLineInformation)`
//!
//! A process is flagged as stale when its executable path marks a deleted
//! inode, differs from the current canonical binary, or started before the
//! current binary's modification time. When OS permissions or sandboxing block
//! reading a matched process's executable path, an explicit unavailability
//! notice is reported rather than silently claiming clean.

use std::path::{Path, PathBuf};
#[cfg(any(target_os = "linux", windows))]
use std::time::Instant;
use std::time::{Duration, SystemTime};

/// Total wall-clock budget for process table inspection.
const PROCESS_INSPECT_BUDGET: Duration = Duration::from_secs(4);

/// Which long-lived server a process is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ServerKind {
    DevmapMcp,
    DevmapServe,
    DevcouncilMcp,
}

impl ServerKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::DevmapMcp => "devmap mcp",
            Self::DevmapServe => "devmap serve",
            Self::DevcouncilMcp => "devcouncil mcp",
        }
    }

    pub(crate) fn is_devmap(self) -> bool {
        matches!(self, Self::DevmapMcp | Self::DevmapServe)
    }
}

/// Reference binary metadata for one binary family (`devmap` or `devcouncil`).
#[derive(Debug, Clone)]
pub(crate) struct BinaryRef {
    pub(crate) canonical_path: Option<PathBuf>,
    pub(crate) mtime: Option<SystemTime>,
}

/// Executable-path reading for one inspected process.
#[derive(Debug, Clone)]
pub(crate) enum ExePathReading {
    /// Executable path as reported by the OS.
    Path(PathBuf),
    /// Linux `/proc/<pid>/exe` ended with `" (deleted)"`. Only the Linux
    /// reader (and the unit tests) can observe a deleted inode by path.
    #[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
    DeletedInode(PathBuf),
    /// OS permissions or sandboxing blocked reading the executable path.
    Unavailable(String),
}

/// One matched server process inspected from the OS process table.
#[derive(Debug, Clone)]
pub(crate) struct InspectedProcess {
    pub(crate) pid: u32,
    pub(crate) kind: ServerKind,
    pub(crate) exe: ExePathReading,
    pub(crate) started_at: Option<SystemTime>,
}

/// Outcome of enumerating and inspecting matched server processes.
#[derive(Debug)]
pub(crate) struct InspectionScan {
    pub(crate) processes: Vec<InspectedProcess>,
    /// Fatal or partial unavailability errors (e.g. `/proc` unreadable, `ps`
    /// failed, or budget exceeded before completing the scan).
    pub(crate) errors: Vec<String>,
}

/// Normalize an executable name from argv[0] to its lowercase stem without
/// `.exe` (or Windows script extensions).
fn executable_stem(argv0: &str) -> Option<String> {
    // Handle both `/` and `\` regardless of host OS so cross-platform tests
    // can exercise Windows command lines on Unix.
    let file_name = argv0.rsplit(['/', '\\']).next()?;
    if file_name.is_empty() {
        return None;
    }
    let lower = file_name.to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    if stem.is_empty() {
        None
    } else {
        Some(stem.to_string())
    }
}

/// Classify a process's argv vector into `devmap mcp`, `devmap serve`, or
/// `devcouncil mcp`. Skips global flags before the subcommand so invocations
/// like `devmap --root /repo mcp` or `devcouncil --project-root /repo mcp`
/// match accurately without false positives on `grep devmap mcp`.
pub(crate) fn classify_argv(argv: &[String]) -> Option<ServerKind> {
    let first = argv.first()?;
    let stem = executable_stem(first)?;
    if stem != "devmap" && stem != "devcouncil" {
        return None;
    }
    let mut i = 1usize;
    while i < argv.len() {
        let arg = argv[i].as_str();
        if arg == "--" {
            break;
        }
        if arg.starts_with('-') {
            // Known value-taking global flags before the subcommand.
            if matches!(arg, "--root" | "--db" | "--project-root" | "-C") {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        return match (stem.as_str(), arg) {
            ("devmap", "mcp") => Some(ServerKind::DevmapMcp),
            ("devmap", "serve") => Some(ServerKind::DevmapServe),
            ("devcouncil", "mcp") => Some(ServerKind::DevcouncilMcp),
            _ => None,
        };
    }
    None
}

/// Split a Windows/POSIX command-line string into argv tokens, respecting
/// double-quoted segments (such as `"C:\Program Files\devmap\devmap.exe" mcp`).
#[cfg(any(windows, test))]
pub(crate) fn split_command_line(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    for c in cmd.chars() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
            }
            c if c.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(c),
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// Why a matched process is stale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StaleReason {
    DeletedInode(PathBuf),
    DifferentBinary { running: PathBuf, current: PathBuf },
    OlderThanBinary,
}

/// Evaluate a completed scan against the current `devmap` and `devcouncil`
/// reference binaries and format the `stale_server_warning` string.
pub(crate) fn evaluate_scan(
    scan: &InspectionScan,
    devmap_ref: &BinaryRef,
    devcouncil_ref: &BinaryRef,
) -> Option<String> {
    let mut stale_entries: Vec<String> = Vec::new();
    let mut unavailable_entries: Vec<String> = scan.errors.clone();

    for proc_info in &scan.processes {
        let bin_ref = if proc_info.kind.is_devmap() {
            devmap_ref
        } else {
            devcouncil_ref
        };

        let mut reasons: Vec<StaleReason> = Vec::new();
        match &proc_info.exe {
            ExePathReading::DeletedInode(deleted_path) => {
                reasons.push(StaleReason::DeletedInode(deleted_path.clone()));
            }
            ExePathReading::Path(running_path) => {
                if !running_path.exists() {
                    reasons.push(StaleReason::DeletedInode(running_path.clone()));
                } else if let Some(ref current_canon) = bin_ref.canonical_path {
                    let running_canon = running_path
                        .canonicalize()
                        .unwrap_or_else(|_| running_path.clone());
                    if &running_canon != current_canon {
                        reasons.push(StaleReason::DifferentBinary {
                            running: running_canon,
                            current: current_canon.clone(),
                        });
                    }
                }
            }
            ExePathReading::Unavailable(reason) => {
                unavailable_entries.push(format!(
                    "{} pid {}: executable path unavailable ({reason})",
                    proc_info.kind.label(),
                    proc_info.pid
                ));
            }
        }

        if let (Some(started), Some(bin_mtime)) = (proc_info.started_at, bin_ref.mtime) {
            if started < bin_mtime {
                reasons.push(StaleReason::OlderThanBinary);
            }
        }

        if !reasons.is_empty() {
            let detail: Vec<String> = reasons
                .iter()
                .map(|r| match r {
                    StaleReason::DeletedInode(p) => {
                        format!("deleted executable inode ({})", p.display())
                    }
                    StaleReason::DifferentBinary { running, current } => format!(
                        "running {} instead of {}",
                        running.display(),
                        current.display()
                    ),
                    StaleReason::OlderThanBinary => {
                        "started before the installed binary's mtime".to_string()
                    }
                })
                .collect();
            stale_entries.push(format!(
                "{} pid {} ({})",
                proc_info.kind.label(),
                proc_info.pid,
                detail.join(", ")
            ));
        }
    }

    if stale_entries.is_empty() && unavailable_entries.is_empty() {
        return None;
    }

    let mut parts = Vec::new();
    if !stale_entries.is_empty() {
        parts.push(format!(
            "stale server process(es) detected: {}; restart hosts/daemons so they pick up the current binary",
            stale_entries.join("; ")
        ));
    }
    if !unavailable_entries.is_empty() {
        parts.push(format!(
            "stale-server check unavailable: {}",
            unavailable_entries.join("; ")
        ));
    }
    Some(parts.join(" | "))
}

/// Resolve the current `devmap` reference binary from `std::env::current_exe()`.
fn current_devmap_ref() -> BinaryRef {
    let Ok(exe) = std::env::current_exe() else {
        return BinaryRef {
            canonical_path: None,
            mtime: None,
        };
    };
    let canonical = exe.canonicalize().ok();
    let mtime = std::fs::metadata(canonical.as_deref().unwrap_or(&exe))
        .ok()
        .and_then(|m| m.modified().ok());
    BinaryRef {
        canonical_path: canonical,
        mtime,
    }
}

/// Locate the installed `devcouncil` binary without ever executing it or
/// accepting a copy inside `root`. Checks sibling of `current_exe()` first,
/// then `PATH` entries outside `root`.
fn current_devcouncil_ref(root: &Path) -> BinaryRef {
    let names: &[&str] = if cfg!(windows) {
        &["devcouncil.exe", "devcouncil"]
    } else {
        &["devcouncil"]
    };
    let canon_root = root.canonicalize().ok();
    let is_inside_root = |path: &Path| -> bool {
        let Some(ref r) = canon_root else {
            return false;
        };
        let p = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        p.starts_with(r)
    };

    // 1. Sibling of current devmap executable.
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for name in names {
                let candidate = dir.join(name);
                if candidate.is_file() && !is_inside_root(&candidate) {
                    if let Ok(canon) = candidate.canonicalize() {
                        let mtime = std::fs::metadata(&canon)
                            .ok()
                            .and_then(|m| m.modified().ok());
                        return BinaryRef {
                            canonical_path: Some(canon),
                            mtime,
                        };
                    }
                }
            }
        }
    }

    // 2. PATH entries outside root (read-only stat, never executed).
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if dir.as_os_str().is_empty() || !dir.is_absolute() {
                continue;
            }
            for name in names {
                let candidate = dir.join(name);
                if candidate.is_file() && !is_inside_root(&candidate) {
                    if let Ok(canon) = candidate.canonicalize() {
                        let mtime = std::fs::metadata(&canon)
                            .ok()
                            .and_then(|m| m.modified().ok());
                        return BinaryRef {
                            canonical_path: Some(canon),
                            mtime,
                        };
                    }
                }
            }
        }
    }

    BinaryRef {
        canonical_path: None,
        mtime: None,
    }
}

/// Entry point called by `installation::stale_server_warning`.
pub(crate) fn stale_server_warning(root: &Path) -> Option<String> {
    let devmap_ref = current_devmap_ref();
    let devcouncil_ref = current_devcouncil_ref(root);
    let scan = scan_running_servers(root, PROCESS_INSPECT_BUDGET);
    evaluate_scan(&scan, &devmap_ref, &devcouncil_ref)
}

// ---------------------------------------------------------------------------
// Linux implementation: direct /proc inspection (no subprocesses)
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
fn scan_running_servers(_root: &Path, budget: Duration) -> InspectionScan {
    let deadline = Instant::now() + budget;
    let self_pid = std::process::id();
    let mut scan = InspectionScan {
        processes: Vec::new(),
        errors: Vec::new(),
    };

    let entries = match std::fs::read_dir("/proc") {
        Ok(entries) => entries,
        Err(err) => {
            scan.errors
                .push(format!("process inventory could not read /proc: {err}"));
            return scan;
        }
    };

    let boot_time_secs = linux_boot_time_secs();
    let clk_tck = linux_clk_tck();

    for entry in entries {
        if Instant::now() >= deadline {
            scan.errors.push(
                "process inventory did not complete within its 4-second diagnostic budget"
                    .to_string(),
            );
            break;
        }
        let Ok(entry) = entry else {
            continue;
        };
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        if pid == self_pid {
            continue;
        }

        let proc_dir = entry.path();
        let Ok(cmdline_bytes) = std::fs::read(proc_dir.join("cmdline")) else {
            continue;
        };
        if cmdline_bytes.is_empty() {
            continue;
        }
        let argv: Vec<String> = cmdline_bytes
            .split(|&b| b == 0)
            .filter(|slice| !slice.is_empty())
            .map(|slice| String::from_utf8_lossy(slice).into_owned())
            .collect();
        let Some(kind) = classify_argv(&argv) else {
            continue;
        };

        let exe = match std::fs::read_link(proc_dir.join("exe")) {
            Ok(target) => {
                let target_str = target.to_string_lossy();
                if let Some(stripped) = target_str.strip_suffix(" (deleted)") {
                    ExePathReading::DeletedInode(PathBuf::from(stripped))
                } else {
                    ExePathReading::Path(target)
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                // Process exited between reading cmdline and exe.
                continue;
            }
            Err(err) => ExePathReading::Unavailable(err.to_string()),
        };

        let started_at = match (boot_time_secs, clk_tck) {
            (Some(btime), Some(tck)) => linux_process_start_time(&proc_dir, btime, tck),
            _ => None,
        };

        scan.processes.push(InspectedProcess {
            pid,
            kind,
            exe,
            started_at,
        });
    }

    scan
}

#[cfg(target_os = "linux")]
fn linux_boot_time_secs() -> Option<u64> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    for line in stat.lines() {
        if let Some(rest) = line.strip_prefix("btime ") {
            return rest.trim().parse::<u64>().ok();
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn linux_clk_tck() -> Option<u64> {
    // SAFETY: `sysconf(_SC_CLK_TCK)` is a thread-safe POSIX query.
    let val = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    (val > 0).then_some(val as u64)
}

#[cfg(target_os = "linux")]
fn linux_process_start_time(
    proc_dir: &Path,
    boot_time_secs: u64,
    clk_tck: u64,
) -> Option<SystemTime> {
    let stat = std::fs::read_to_string(proc_dir.join("stat")).ok()?;
    // Field 2 (comm) is enclosed in parentheses and may contain spaces or `)`.
    // Find the *last* `)` so fields after it are whitespace-separated starting
    // at field 3 (state). Field 22 (starttime) is index 19 after `)`.
    let after_comm = stat.rsplit_once(')')?.1;
    let start_ticks: u64 = after_comm.split_whitespace().nth(19)?.parse().ok()?;
    let offset_secs = start_ticks / clk_tck;
    let offset_nanos = ((start_ticks % clk_tck) * 1_000_000_000) / clk_tck;
    std::time::UNIX_EPOCH.checked_add(Duration::new(
        boot_time_secs + offset_secs,
        offset_nanos as u32,
    ))
}

// ---------------------------------------------------------------------------
// macOS & other Unix implementation: system `ps` + `proc_pidpath` (on macOS)
// ---------------------------------------------------------------------------

#[cfg(all(unix, not(target_os = "linux")))]
const PROCESS_INVENTORY_PATH: &str = "/bin:/usr/bin";

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn proc_pidpath(pid: libc::c_int, buffer: *mut libc::c_void, buffersize: u32) -> libc::c_int;
}

#[cfg(target_os = "macos")]
fn macos_pid_exe_path(pid: u32) -> Option<ExePathReading> {
    // PROC_PIDPATHINFO_MAXSIZE is 4 * MAXPATHLEN = 4096 on macOS.
    let mut buf = vec![0u8; 4096];
    // SAFETY: `proc_pidpath` writes at most `buffersize` bytes into `buf` and
    // returns the byte length (> 0) on success or <= 0 with errno set.
    let ret = unsafe {
        proc_pidpath(
            pid as libc::c_int,
            buf.as_mut_ptr().cast::<libc::c_void>(),
            buf.len() as u32,
        )
    };
    if ret > 0 {
        let len = (ret as usize).min(buf.len());
        let s = String::from_utf8_lossy(&buf[..len]);
        return Some(ExePathReading::Path(PathBuf::from(s.as_ref())));
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH) {
        return None;
    }
    Some(ExePathReading::Unavailable(err.to_string()))
}

#[cfg(all(unix, not(target_os = "linux")))]
fn scan_running_servers(root: &Path, budget: Duration) -> InspectionScan {
    let mut scan = InspectionScan {
        processes: Vec::new(),
        errors: Vec::new(),
    };
    let ps = match devmap_extract::subprocess::resolve_outside(
        std::ffi::OsStr::new("ps"),
        Some(std::ffi::OsStr::new(PROCESS_INVENTORY_PATH)),
        root,
    ) {
        Ok(ps) => ps,
        Err(failure) => {
            scan.errors
                .push(format!("process inventory could not be read: {failure}"));
            return scan;
        }
    };
    let mut command = ps.command();
    command.args(["-axo", "pid=,etime=,command="]);
    let output = match devmap_extract::subprocess::run_bounded(
        &mut command,
        devmap_extract::subprocess::Bounds {
            deadline: budget,
            stdout_cap: 4 * 1024 * 1024,
            stderr_cap: 4096,
        },
    ) {
        Ok(output) if !output.stdout_truncated && !output.stderr_truncated => output,
        Ok(_) => {
            scan.errors.push(
                "process inventory did not complete within its time/output bounds".to_string(),
            );
            return scan;
        }
        Err(failure) => {
            scan.errors
                .push(format!("process inventory could not be read: {failure}"));
            return scan;
        }
    };
    if !output.status.success() {
        scan.errors.push(format!(
            "process inventory exited with {}",
            output
                .status
                .code()
                .map(|code| code.to_string())
                .unwrap_or_else(|| "a signal".to_string())
        ));
        return scan;
    }

    let self_pid = std::process::id();
    let now = SystemTime::now();
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        let line = line.trim();
        let mut parts = line.split_whitespace();
        let Some(pid_str) = parts.next() else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        let Some(etime_str) = parts.next() else {
            continue;
        };
        let cmd_tokens: Vec<String> = parts.map(str::to_string).collect();
        let Some(kind) = classify_argv(&cmd_tokens) else {
            continue;
        };
        let started_at = parse_etime(etime_str).and_then(|elapsed| now.checked_sub(elapsed));

        #[cfg(target_os = "macos")]
        let exe = match macos_pid_exe_path(pid) {
            Some(reading) => reading,
            None => continue, // Process exited mid-scan.
        };

        #[cfg(not(target_os = "macos"))]
        let exe = ExePathReading::Unavailable(
            "OS executable-path API unavailable on this Unix target".to_string(),
        );

        scan.processes.push(InspectedProcess {
            pid,
            kind,
            exe,
            started_at,
        });
    }

    scan
}

// ---------------------------------------------------------------------------
// Windows implementation: Win32 Toolhelp + QueryFullProcessImageNameW
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod win32 {
    use super::*;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    type Handle = *mut std::ffi::c_void;
    type Bool = i32;
    type Dword = u32;
    type NtStatus = i32;

    const INVALID_HANDLE_VALUE: Handle = (-1isize) as Handle;
    const TH32CS_SNAPPROCESS: Dword = 0x0000_0002;
    const PROCESS_QUERY_LIMITED_INFORMATION: Dword = 0x1000;
    const ERROR_INVALID_PARAMETER: Dword = 87;
    const PROCESS_COMMAND_LINE_INFORMATION: u32 = 60;
    const MAX_PATH: usize = 260;

    #[repr(C)]
    struct ProcessEntry32W {
        dw_size: Dword,
        cnt_usage: Dword,
        th32_process_id: Dword,
        th32_default_heap_id: usize,
        th32_module_id: Dword,
        cnt_threads: Dword,
        th32_parent_process_id: Dword,
        pc_pri_class_base: i32,
        dw_flags: Dword,
        sz_exe_file: [u16; MAX_PATH],
    }

    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        dw_low_date_time: Dword,
        dw_high_date_time: Dword,
    }

    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *mut u16,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateToolhelp32Snapshot(dw_flags: Dword, th32_process_id: Dword) -> Handle;
        fn Process32FirstW(h_snapshot: Handle, lppe: *mut ProcessEntry32W) -> Bool;
        fn Process32NextW(h_snapshot: Handle, lppe: *mut ProcessEntry32W) -> Bool;
        fn OpenProcess(
            dw_desired_access: Dword,
            b_inherit_handle: Bool,
            dw_process_id: Dword,
        ) -> Handle;
        fn QueryFullProcessImageNameW(
            h_process: Handle,
            dw_flags: Dword,
            lp_exe_name: *mut u16,
            lpdw_size: *mut Dword,
        ) -> Bool;
        fn GetProcessTimes(
            h_process: Handle,
            lp_creation_time: *mut FileTime,
            lp_exit_time: *mut FileTime,
            lp_kernel_time: *mut FileTime,
            lp_user_time: *mut FileTime,
        ) -> Bool;
        fn CloseHandle(h_object: Handle) -> Bool;
        fn GetLastError() -> Dword;
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQueryInformationProcess(
            process_handle: Handle,
            process_information_class: u32,
            process_information: *mut std::ffi::c_void,
            process_information_length: u32,
            return_length: *mut u32,
        ) -> NtStatus;
    }

    struct OwnedHandle(Handle);
    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                // SAFETY: `self.0` is a valid Win32 handle owned by this wrapper.
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    fn utf16_nul_to_string(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        OsString::from_wide(&buf[..len])
            .to_string_lossy()
            .into_owned()
    }

    fn filetime_to_system_time(ft: &FileTime) -> Option<SystemTime> {
        // FILETIME is 100-nanosecond intervals since 1601-01-01.
        // Unix epoch (1970-01-01) is 11,644,473,600 seconds later.
        const WINDOWS_TO_UNIX_EPOCH_100NS: u64 = 116_444_736_000_000_000;
        let ticks = ((ft.dw_high_date_time as u64) << 32) | (ft.dw_low_date_time as u64);
        let unix_100ns = ticks.checked_sub(WINDOWS_TO_UNIX_EPOCH_100NS)?;
        let secs = unix_100ns / 10_000_000;
        let nanos = ((unix_100ns % 10_000_000) * 100) as u32;
        std::time::UNIX_EPOCH.checked_add(Duration::new(secs, nanos))
    }

    fn query_image_name(handle: Handle) -> Result<PathBuf, String> {
        let mut buf = vec![0u16; 32_768];
        let mut len = buf.len() as Dword;
        // SAFETY: `handle` is an open process handle and `buf` has `len` u16 elements.
        let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) };
        if ok == 0 {
            let code = unsafe { GetLastError() };
            return Err(format!("QueryFullProcessImageNameW failed (error {code})"));
        }
        let os = OsString::from_wide(&buf[..len as usize]);
        Ok(PathBuf::from(os))
    }

    fn query_command_line(handle: Handle) -> Option<String> {
        let mut buf = vec![0u8; 8192];
        let mut returned: u32 = 0;
        // SAFETY: `buf` is properly sized and aligned for `UnicodeString` header
        // followed by UTF-16 payload written by `NtQueryInformationProcess`.
        let status = unsafe {
            NtQueryInformationProcess(
                handle,
                PROCESS_COMMAND_LINE_INFORMATION,
                buf.as_mut_ptr().cast::<std::ffi::c_void>(),
                buf.len() as u32,
                &mut returned,
            )
        };
        if status < 0 {
            return None;
        }
        if (returned as usize) < std::mem::size_of::<UnicodeString>() {
            return None;
        }
        // SAFETY: `status >= 0` guarantees `UnicodeString` at the start of `buf`
        // points to valid UTF-16 bytes inside `buf`.
        let us = unsafe { &*(buf.as_ptr().cast::<UnicodeString>()) };
        if us.buffer.is_null() || us.length == 0 {
            return None;
        }
        let u16_len = (us.length as usize) / 2;
        let slice = unsafe { std::slice::from_raw_parts(us.buffer, u16_len) };
        Some(OsString::from_wide(slice).to_string_lossy().into_owned())
    }

    fn query_start_time(handle: Handle) -> Option<SystemTime> {
        let mut creation = FileTime::default();
        let mut exit = FileTime::default();
        let mut kernel = FileTime::default();
        let mut user = FileTime::default();
        // SAFETY: `handle` is a valid process handle with query permission.
        let ok =
            unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) };
        if ok == 0 {
            return None;
        }
        filetime_to_system_time(&creation)
    }

    pub(super) fn scan_running_servers(_root: &Path, budget: Duration) -> InspectionScan {
        let deadline = Instant::now() + budget;
        let self_pid = std::process::id();
        let mut scan = InspectionScan {
            processes: Vec::new(),
            errors: Vec::new(),
        };

        // SAFETY: `CreateToolhelp32Snapshot` returns a snapshot handle or `INVALID_HANDLE_VALUE`.
        let raw_snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if raw_snap.is_null() || raw_snap == INVALID_HANDLE_VALUE {
            let code = unsafe { GetLastError() };
            scan.errors.push(format!(
                "process inventory could not create Win32 snapshot (error {code})"
            ));
            return scan;
        }
        let _snap = OwnedHandle(raw_snap);

        let mut entry = ProcessEntry32W {
            dw_size: std::mem::size_of::<ProcessEntry32W>() as Dword,
            cnt_usage: 0,
            th32_process_id: 0,
            th32_default_heap_id: 0,
            th32_module_id: 0,
            cnt_threads: 0,
            th32_parent_process_id: 0,
            pc_pri_class_base: 0,
            dw_flags: 0,
            sz_exe_file: [0u16; MAX_PATH],
        };

        // SAFETY: `raw_snap` is valid and `entry.dw_size` is initialized.
        let mut has_entry = unsafe { Process32FirstW(raw_snap, &mut entry) } != 0;
        while has_entry {
            if Instant::now() >= deadline {
                scan.errors.push(
                    "process inventory did not complete within its 4-second diagnostic budget"
                        .to_string(),
                );
                break;
            }
            let pid = entry.th32_process_id;
            if pid != 0 && pid != self_pid {
                let exe_name = utf16_nul_to_string(&entry.sz_exe_file);
                let lower = exe_name.to_ascii_lowercase();
                if lower == "devmap.exe" || lower == "devcouncil.exe" {
                    // SAFETY: Opening with `PROCESS_QUERY_LIMITED_INFORMATION` only.
                    let raw_proc =
                        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
                    if raw_proc.is_null() {
                        let code = unsafe { GetLastError() };
                        if code != ERROR_INVALID_PARAMETER {
                            let fallback_kind = if lower == "devmap.exe" {
                                ServerKind::DevmapMcp
                            } else {
                                ServerKind::DevcouncilMcp
                            };
                            scan.processes.push(InspectedProcess {
                                pid,
                                kind: fallback_kind,
                                exe: ExePathReading::Unavailable(format!(
                                    "OpenProcess failed (error {code})"
                                )),
                                started_at: None,
                            });
                        }
                    } else {
                        let _proc = OwnedHandle(raw_proc);
                        let kind = query_command_line(raw_proc)
                            .and_then(|cmd| classify_argv(&split_command_line(&cmd)));
                        if let Some(kind) = kind {
                            let exe = match query_image_name(raw_proc) {
                                Ok(path) => ExePathReading::Path(path),
                                Err(err) => ExePathReading::Unavailable(err),
                            };
                            let started_at = query_start_time(raw_proc);
                            scan.processes.push(InspectedProcess {
                                pid,
                                kind,
                                exe,
                                started_at,
                            });
                        }
                    }
                }
            }
            // SAFETY: `raw_snap` is valid and `entry.dw_size` remains set.
            has_entry = unsafe { Process32NextW(raw_snap, &mut entry) } != 0;
        }

        scan
    }
}

#[cfg(windows)]
fn scan_running_servers(root: &Path, budget: Duration) -> InspectionScan {
    win32::scan_running_servers(root, budget)
}

/// Parse `ps` `etime=` output (`MM:SS`, `HH:MM:SS`, `D-HH:MM:SS`).
#[cfg(any(all(unix, not(target_os = "linux")), test))]
pub(crate) fn parse_etime(text: &str) -> Option<Duration> {
    let (days, rest) = match text.split_once('-') {
        Some((days, rest)) => (days.parse::<u64>().ok()?, rest),
        None => (0, text),
    };
    let mut fields = [0u64; 3];
    let mut count = 0usize;
    for piece in rest.split(':') {
        if count == 3 || piece.is_empty() {
            return None;
        }
        fields[count] = piece.parse::<u64>().ok()?;
        count += 1;
    }
    let (hours, minutes, seconds) = match count {
        3 => (fields[0], fields[1], fields[2]),
        2 => (0, fields[0], fields[1]),
        _ => return None,
    };
    if minutes > 59 || seconds > 59 {
        return None;
    }
    Some(Duration::from_secs(
        days * 86_400 + hours * 3_600 + minutes * 60 + seconds,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_devmap_mcp_serve_and_devcouncil_mcp() {
        let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(
            classify_argv(&v(&["/usr/local/bin/devmap", "mcp"])),
            Some(ServerKind::DevmapMcp)
        );
        assert_eq!(
            classify_argv(&v(&["/usr/local/bin/devmap", "--root", "/repo", "serve"])),
            Some(ServerKind::DevmapServe)
        );
        assert_eq!(
            classify_argv(&v(&[
                "C:\\Users\\dev\\bin\\devmap.exe",
                "--db",
                "C:\\repo\\.devmap\\index.sqlite",
                "mcp"
            ])),
            Some(ServerKind::DevmapMcp)
        );
        assert_eq!(
            classify_argv(&v(&["/usr/local/bin/devcouncil", "mcp"])),
            Some(ServerKind::DevcouncilMcp)
        );
        assert_eq!(
            classify_argv(&v(&[
                "C:\\bin\\devcouncil.exe",
                "--project-root",
                "C:\\r",
                "mcp"
            ])),
            Some(ServerKind::DevcouncilMcp)
        );
        // Non-server subcommands and unrelated processes must not match.
        assert_eq!(classify_argv(&v(&["devmap", "doctor"])), None);
        assert_eq!(classify_argv(&v(&["devcouncil", "doctor", "--mcp"])), None);
        assert_eq!(classify_argv(&v(&["grep", "devmap", "mcp"])), None);
        assert_eq!(classify_argv(&v(&["/bin/sh", "-c", "devmap mcp"])), None);
    }

    #[test]
    fn splits_quoted_windows_command_lines() {
        assert_eq!(
            split_command_line(
                r#""C:\Program Files\DevCouncil\devmap.exe" --root "C:\my repo" serve"#
            ),
            vec![
                r"C:\Program Files\DevCouncil\devmap.exe",
                "--root",
                r"C:\my repo",
                "serve"
            ]
        );
    }

    #[test]
    fn evaluate_scan_flags_different_path_deleted_inode_older_mtime_and_unavailable() {
        let now = SystemTime::now();
        let cur_exe = std::env::current_exe().unwrap().canonicalize().unwrap();
        // Create a temporary real file so `.exists()` is true for the "different path" case.
        let other = std::env::temp_dir().join(format!("devmap-other-bin-{}", std::process::id()));
        std::fs::write(&other, b"old").unwrap();

        let devmap_ref = BinaryRef {
            canonical_path: Some(cur_exe.clone()),
            mtime: Some(now),
        };
        let devcouncil_ref = BinaryRef {
            canonical_path: Some(cur_exe.clone()),
            mtime: Some(now),
        };

        // 1. Newly started process launched from a different older binary path.
        let scan_diff = InspectionScan {
            processes: vec![InspectedProcess {
                pid: 4242,
                kind: ServerKind::DevmapServe,
                exe: ExePathReading::Path(other.clone()),
                started_at: Some(now + Duration::from_secs(60)),
            }],
            errors: Vec::new(),
        };
        let msg = evaluate_scan(&scan_diff, &devmap_ref, &devcouncil_ref)
            .expect("different binary path must be flagged even when newly started");
        assert!(msg.contains("devmap serve pid 4242"), "{msg}");
        assert!(msg.contains("instead of"), "{msg}");

        // 2. Deleted inode marker.
        let scan_del = InspectionScan {
            processes: vec![InspectedProcess {
                pid: 5151,
                kind: ServerKind::DevcouncilMcp,
                exe: ExePathReading::DeletedInode(PathBuf::from("/usr/local/bin/devcouncil")),
                started_at: Some(now + Duration::from_secs(60)),
            }],
            errors: Vec::new(),
        };
        let msg = evaluate_scan(&scan_del, &devmap_ref, &devcouncil_ref)
            .expect("deleted inode must be flagged");
        assert!(msg.contains("devcouncil mcp pid 5151"), "{msg}");
        assert!(msg.contains("deleted executable inode"), "{msg}");

        // 3. Same path, older mtime.
        let scan_old = InspectionScan {
            processes: vec![InspectedProcess {
                pid: 6161,
                kind: ServerKind::DevmapMcp,
                exe: ExePathReading::Path(cur_exe.clone()),
                started_at: Some(now - Duration::from_secs(60)),
            }],
            errors: Vec::new(),
        };
        let msg = evaluate_scan(&scan_old, &devmap_ref, &devcouncil_ref)
            .expect("older start time must be flagged");
        assert!(msg.contains("devmap mcp pid 6161"), "{msg}");
        assert!(
            msg.contains("started before the installed binary's mtime"),
            "{msg}"
        );

        // 4. OS permission denial must emit explicit unavailability notice, never None.
        let scan_unavail = InspectionScan {
            processes: vec![InspectedProcess {
                pid: 7171,
                kind: ServerKind::DevmapMcp,
                exe: ExePathReading::Unavailable("Permission denied".to_string()),
                started_at: Some(now + Duration::from_secs(60)),
            }],
            errors: Vec::new(),
        };
        let msg = evaluate_scan(&scan_unavail, &devmap_ref, &devcouncil_ref)
            .expect("uninspectable process must report unavailability, not clean");
        assert!(msg.contains("unavailable"), "{msg}");
        assert!(msg.contains("7171"), "{msg}");

        // 5. Matching path and newer start time is clean.
        let scan_clean = InspectionScan {
            processes: vec![InspectedProcess {
                pid: 8181,
                kind: ServerKind::DevmapMcp,
                exe: ExePathReading::Path(cur_exe),
                started_at: Some(now + Duration::from_secs(60)),
            }],
            errors: Vec::new(),
        };
        assert_eq!(
            evaluate_scan(&scan_clean, &devmap_ref, &devcouncil_ref),
            None
        );

        let _ = std::fs::remove_file(&other);
    }

    #[test]
    fn etime_parses_every_shape_ps_prints() {
        assert_eq!(parse_etime("03:04"), Some(Duration::from_secs(184)));
        assert_eq!(parse_etime("02:03:04"), Some(Duration::from_secs(7384)));
        assert_eq!(parse_etime("1-02:03:04"), Some(Duration::from_secs(93_784)));
        assert_eq!(
            parse_etime("10-00:00:00"),
            Some(Duration::from_secs(864_000))
        );
        assert_eq!(parse_etime("00:00"), Some(Duration::ZERO));
    }

    #[test]
    fn etime_refuses_what_it_does_not_understand() {
        for bad in [
            "",
            ":",
            "::",
            "1:2:3:4",
            "abc",
            "-",
            "1-",
            "-01:02",
            "01:60",
            "60:00",
            "1--02:03:04",
            "0x10:00",
            "01:02:",
            ":01:02",
            " 01:02",
            "99999999999999999999:00",
        ] {
            assert_eq!(parse_etime(bad), None, "parse_etime({bad:?}) must refuse");
        }
    }
}
