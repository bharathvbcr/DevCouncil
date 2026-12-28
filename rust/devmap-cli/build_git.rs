//! Bounded, fsmonitor-free git reads for `build.rs`.
//!
//! This file is shared: `build.rs` declares it as a module and
//! `tests/the_build_script_bounds_its_git_reads.rs` includes it by path, so the
//! build script's behaviour under a git that never answers is tested on the code
//! the build script runs, not on a copy. The tests in
//! `tests/the_build_script_watches_files_that_exist.rs` reach it through there.
//!
//! Why it exists: this repository sets `core.fsmonitor=true`. When a worktree's
//! builtin fsmonitor daemon stops answering, `git status` blocks forever in
//! `fsmonitor_ipc__send_query`, and an unbounded read here froze every build of
//! `devmap-cli` (and the gate behind it) with no output. A build identifier is
//! never worth a hung build, so every read is told not to use fsmonitor, not to
//! take optional locks, and is killed and reaped when it overruns its bound.

use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How long one build-time git read may run before it is killed.
pub const GIT_BOUND: Duration = Duration::from_secs(10);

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

/// The `DEVMAP_GIT_DIRTY` value: `"1"`, `"0"`, or `"unknown"` when the state
/// could not be read. Consumers must treat anything but `"0"` as possibly dirty.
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

/// The git files whose change means the embedded build id must be read again.
///
/// Git is asked where they are. In a linked worktree `.git` is a file, so
/// `<repo>/.git/HEAD` does not exist there, and cargo re-runs a build script on
/// every build while a watched path is missing: each build of `devmap` in a
/// worktree relinked it, with different bytes every time.
///
/// `HEAD` alone names a branch and does not change when the branch moves. The
/// index changes on most commits and the `HEAD` log on every one, including
/// `commit --amend` and `reset --soft`. A repository may keep no log, so that
/// one is watched only where it exists.
///
/// When git cannot answer, the paths of an ordinary checkout are returned. They
/// are right in one, and anywhere else they are missing, so the next build
/// tries again rather than keeping an id nobody could read.
pub fn watched_git_files(program: &OsStr, repo: &Path, bound: Duration) -> Vec<PathBuf> {
    let args = [
        "rev-parse",
        "--path-format=absolute",
        "--git-path",
        "HEAD",
        "--git-path",
        "index",
        "--git-path",
        "logs/HEAD",
    ];
    let answer = bounded_git(program, repo, &args, bound).unwrap_or_default();
    let paths: Vec<PathBuf> = answer.lines().map(PathBuf::from).collect();
    // A git too old for `--path-format` prints the option back as a line.
    match paths.as_slice() {
        [head, index, log] if paths.iter().all(|path| path.is_absolute()) => {
            let mut watched = vec![head.clone(), index.clone()];
            if log.is_file() {
                watched.push(log.clone());
            }
            watched
        }
        _ => vec![repo.join(".git/HEAD"), repo.join(".git/index")],
    }
}

/// The sources whose edit can turn a clean build id into a dirty one.
///
/// Watching any path turns off cargo's default of re-running the script when
/// the package changes, and that default never covered the other crates linked
/// into `devmap`. Without these, a build after an uncommitted edit would still
/// carry the clean id of the commit before it.
///
/// Only paths that exist are returned, and never `target/`, which every build
/// writes to.
pub fn watched_sources(workspace: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut candidates = vec![
        workspace.join("Cargo.toml"),
        workspace.join("Cargo.lock"),
        workspace.join("vendor"),
    ];
    for entry in std::fs::read_dir(workspace)? {
        let member = entry?.path();
        if member.join("Cargo.toml").is_file() {
            for name in ["Cargo.toml", "build.rs", "src", "assets", "skills"] {
                candidates.push(member.join(name));
            }
        }
    }
    candidates.retain(|path| path.exists());
    candidates.sort();
    Ok(candidates)
}
