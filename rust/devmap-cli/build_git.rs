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

/// Ask git where it keeps `names` for `repo`. `None` when it did not say.
fn git_paths(
    program: &OsStr,
    repo: &Path,
    names: &[&str],
    bound: Duration,
) -> Option<Vec<PathBuf>> {
    let mut args = vec!["rev-parse", "--path-format=absolute"];
    for name in names {
        args.extend(["--git-path", name]);
    }
    let answer = bounded_git(program, repo, &args, bound)?;
    // A git older than 2.31 does not know `--path-format` and prints it back as
    // a line. The paths after it are absolute in a linked worktree.
    let paths: Vec<PathBuf> = answer
        .lines()
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .collect();
    (paths.len() == names.len()).then_some(paths)
}

/// The files that change when the current commit moves, for a repository that
/// keeps no `HEAD` log. `None` when they cannot be named: git did not answer, or
/// the refs are not files (reftable).
fn watched_tip(program: &OsStr, repo: &Path, head: &Path, bound: Duration) -> Option<Vec<PathBuf>> {
    let Some(branch) = bounded_git(program, repo, &["symbolic-ref", "-q", "HEAD"], bound) else {
        // A detached `HEAD` holds the commit itself, and is watched already.
        let held = std::fs::read_to_string(head).ok()?;
        let held = held.trim();
        let detached = !held.is_empty() && held.bytes().all(|b| b.is_ascii_hexdigit());
        return detached.then(Vec::new);
    };
    let paths = git_paths(program, repo, &[&branch, "packed-refs"], bound)?;
    let [loose, packed] = paths.as_slice() else {
        return None;
    };
    if loose.is_file() {
        return Some(vec![loose.clone()]);
    }
    // The tip is packed. The next commit leaves that file alone and creates the
    // loose one, which changes the closest directory that is there.
    let parent = loose.ancestors().skip(1).find(|path| path.exists())?;
    (packed.is_file() && parent.is_dir()).then(|| vec![packed.clone(), parent.to_path_buf()])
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
/// `commit --amend` and `reset --soft`. A repository may keep no log. There the
/// branch tip is watched, and if that cannot be found, the missing log is: a
/// script that runs on every build is better than a stale id.
///
/// When git cannot answer, the paths of an ordinary checkout are returned. They
/// are right in one, and anywhere else they are missing, so the next build
/// tries again rather than keeping an id nobody could read.
pub fn watched_git_files(program: &OsStr, repo: &Path, bound: Duration) -> Vec<PathBuf> {
    let paths = git_paths(program, repo, &["HEAD", "index", "logs/HEAD"], bound);
    let Some([head, index, log]) = paths.as_deref() else {
        return vec![repo.join(".git/HEAD"), repo.join(".git/index")];
    };
    let mut watched = vec![head.clone(), index.clone()];
    if log.is_file() {
        watched.push(log.clone());
    } else {
        let tip = watched_tip(program, repo, head, bound);
        watched.extend(tip.unwrap_or_else(|| vec![log.clone()]));
    }
    watched
}

/// Files outside the Rust workspace, relative to the repository, that the crates
/// linked into `devmap` embed with `include_str!`. A test finds any that is
/// missing here.
const EMBEDDED_FROM_OUTSIDE: [&str; 2] = [
    "antigravity/sidecars/devmap/sidecar.json",
    "protocols/devmap/tools.v1.json",
];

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
    candidates.extend(EMBEDDED_FROM_OUTSIDE.map(|path| workspace.join("..").join(path)));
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
