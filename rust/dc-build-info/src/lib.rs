//! Bounded, fsmonitor-free git reads for `build.rs` scripts across the
//! DevCouncil workspace.
//!
//! Why this crate exists: this repository sets `core.fsmonitor=true`. When a
//! worktree's builtin fsmonitor daemon stops answering, `git status` blocks
//! forever in `fsmonitor_ipc__send_query`, and an unbounded read in a build
//! script freezes every build with no output. A build identifier is never worth
//! a hung build, so every read is told not to use fsmonitor, not to take
//! optional locks, and is killed and reaped when it overruns its bound.

use std::ffi::OsStr;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How long one build-time git read may run before it is killed.
pub const GIT_BOUND: Duration = Duration::from_secs(10);

/// Collected build-time git and timestamp metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildInfo {
    pub git_hash: String,
    pub git_dirty: &'static str,
    pub build_time: String,
    pub build_id: String,
}

/// Run `git <args>` in `repo` and return its trimmed stdout.
///
/// `None` means the answer is unknown: git could not be started, exited
/// non-zero, printed non-UTF-8, or did not finish within `bound` (the child is
/// then killed and reaped).
pub fn bounded_git(program: &OsStr, repo: &Path, args: &[&str], bound: Duration) -> Option<String> {
    let mut child = Command::new(program)
        .args(["-c", "core.fsmonitor=false", "--no-optional-locks", "-C"])
        .arg(repo)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    // Drain on a thread: a full pipe must not stall the child into looking hung.
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let read = stdout.read_to_end(&mut bytes);
        let _ = sender.send(read.map(|_| bytes));
    });

    let deadline = Instant::now() + bound;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
        let now = Instant::now();
        if now >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(5)));
    };
    if !status.success() {
        return None;
    }
    // The child has exited, so the pipe is closed unless a grandchild kept it;
    // the reader is still bounded by what is left of the deadline.
    let remaining = deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(250));
    let bytes = receiver.recv_timeout(remaining).ok()?.ok()?;
    String::from_utf8(bytes)
        .ok()
        .map(|text| text.trim().to_string())
}

/// Whether the working tree has uncommitted changes: `Some(dirty)`, or `None`
/// when `git status` could not be read in time.
pub fn dirty_state(program: &OsStr, repo: &Path, bound: Duration) -> Option<bool> {
    bounded_git(program, repo, &["status", "--porcelain"], bound).map(|text| !text.is_empty())
}

/// The `*_GIT_DIRTY` value: `"1"`, `"0"`, or `"unknown"` when the state could
/// not be read. Consumers must treat anything but `"0"` as possibly dirty.
pub fn dirty_env(dirty: Option<bool>) -> &'static str {
    match dirty {
        Some(true) => "1",
        Some(false) => "0",
        None => "unknown",
    }
}

/// The embedded build id. Outside a git checkout there is no hash and the id is
/// plain `unknown` (a suffix would be noise); otherwise an unreadable dirty
/// state is named `-dirty-unknown` rather than guessed clean.
pub fn build_id(hash: Option<&str>, dirty: Option<bool>) -> String {
    match (hash, dirty) {
        (None, _) => "unknown".to_string(),
        (Some(hash), Some(true)) => format!("{hash}-dirty"),
        (Some(hash), Some(false)) => hash.to_string(),
        (Some(hash), None) => format!("{hash}-dirty-unknown"),
    }
}

/// Collects git hash, dirty state, UTC build time, and unified build ID from `repo`.
pub fn collect(repo: &Path) -> BuildInfo {
    let git = OsStr::new("git");
    let hash = bounded_git(git, repo, &["rev-parse", "--short=12", "HEAD"], GIT_BOUND);
    // `None` is "could not be read in time" (a hung fsmonitor daemon, say), which
    // is not the same claim as clean. With no hash there is no checkout to be
    // dirty or clean, so the state is unknown too.
    let dirty = match hash {
        Some(_) => dirty_state(git, repo, GIT_BOUND),
        None => None,
    };
    let id = build_id(hash.as_deref(), dirty);
    let git_hash = hash.unwrap_or_else(|| "unknown".to_string());
    let build_time = unix_utc();
    BuildInfo {
        git_hash,
        git_dirty: dirty_env(dirty),
        build_time,
        build_id: id,
    }
}

/// Emits `cargo:rerun-if-changed` and `cargo:rustc-env={prefix}_*` directives
/// for a crate's `build.rs`.
///
/// Emits:
/// - `{prefix}_GIT_HASH`
/// - `{prefix}_GIT_DIRTY`
/// - `{prefix}_BUILD_TIME`
/// - `{prefix}_BUILD_ID`
pub fn emit_cargo_env(repo: &Path, prefix: &str) {
    println!(
        "cargo:rerun-if-changed={}",
        repo.join(".git/HEAD").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        repo.join(".git/index").display()
    );
    let info = collect(repo);
    println!("cargo:rustc-env={prefix}_GIT_HASH={}", info.git_hash);
    println!("cargo:rustc-env={prefix}_GIT_DIRTY={}", info.git_dirty);
    println!("cargo:rustc-env={prefix}_BUILD_TIME={}", info.build_time);
    println!("cargo:rustc-env={prefix}_BUILD_ID={}", info.build_id);
}

fn unix_utc() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{secs}")
}
