//! Bounded local-only git inspection helpers for commit ranges.
//!
//! All git invocations run through `dc_proc` with wall-clock deadlines,
//! output caps, `GIT_TERMINAL_PROMPT=0`, and `--no-optional-locks`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

use anyhow::{bail, Result};
use dc_proc::{git_with_program, run_bounded, Bounds};

const GIT_DEADLINE: Duration = Duration::from_secs(30);
const MAX_DIFF_STDOUT: usize = 32 * 1024 * 1024;
const MAX_BLOB_STDOUT: usize = 4 * 1024 * 1024;
const MAX_STDERR: usize = 64 * 1024;

/// A single changed file in `base..head`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: String,
    pub status: FileStatus,
    pub old_path: Option<String>,
    /// Whether both sides are files with different content, so that lines
    /// changed. Not so for a pure rename, a mode change or a submodule.
    pub content_changed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
}

impl FileStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Added => "added",
            Self::Modified => "modified",
            Self::Deleted => "deleted",
            Self::Renamed => "renamed",
        }
    }
}

/// Changed line ranges `(start_line, end_line)` (1-indexed, inclusive) per file
/// in the post-image of `base..head`.
pub type ChangedLineMap = BTreeMap<String, Vec<(u32, u32)>>;

fn run_git_bytes(root: &Path, args: &[&str], stdout_cap: usize) -> Result<Vec<u8>> {
    let mut cmd = git_with_program(OsStr::new("git"), root, args)
        .map_err(|e| anyhow::anyhow!("git setup failed: {e}"))?;
    // It outranks `-U0`, and a context line is not a changed one.
    cmd.env_remove("GIT_DIFF_OPTS");
    let captured = run_bounded(
        &mut cmd,
        Bounds {
            deadline: GIT_DEADLINE,
            stdout_cap,
            stderr_cap: MAX_STDERR,
        },
    )
    .map_err(|e| anyhow::anyhow!("git {:?} failed: {e}", args.first().unwrap_or(&"")))?;
    if !captured.status.success() {
        bail!(
            "git {} exited {}: {}",
            args.join(" "),
            captured.status,
            captured.stderr_trimmed()
        );
    }
    if captured.stdout_truncated {
        bail!(
            "git {} output exceeded cap ({} bytes)",
            args.join(" "),
            stdout_cap
        );
    }
    Ok(captured.stdout)
}

/// Canonicalize a revision to its 40-char (or SHA-256 64-char) commit OID.
pub fn resolve_commit_oid(root: &Path, rev: &str) -> Result<String> {
    let spec = format!("{rev}^{{commit}}");
    let raw = run_git_bytes(root, &["rev-parse", "--verify", &spec], 4096)?;
    let oid = String::from_utf8_lossy(&raw).trim().to_string();
    if !(7..=64).contains(&oid.len()) || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("invalid commit OID for {rev:?}: {oid:?}");
    }
    Ok(oid)
}

/// What every diff here is read with, so that no git configuration decides which
/// lines or files it names. `guarded_args` turns off external diff and textconv
/// programs. The rename limit is git's own default: with a lower one a moved
/// file reads as new, and every caller in it as updated.
const DIFF: [&str; 8] = [
    "-c",
    "core.quotePath=false",
    "-c",
    "diff.relative=false",
    "-c",
    "diff.renameLimit=1000",
    "diff",
    "-M",
];

/// Changed lines only, under the names `a/<old>` and `b/<new>`.
const HUNKS: [&str; 5] = [
    "-U0",
    "--inter-hunk-context=0",
    "--submodule=short",
    "--src-prefix=a/",
    "--dst-prefix=b/",
];

const SUBMODULE_MODE: &str = "160000";

/// List changed files between `base_sha` and `head_sha` using NUL-delimited
/// `--raw -z`.
pub fn diff_changed_files(root: &Path, base_sha: &str, head_sha: &str) -> Result<Vec<ChangedFile>> {
    let mut args = DIFF.to_vec();
    args.extend(["--raw", "-z", "--no-abbrev", base_sha, head_sha]);
    let raw = run_git_bytes(root, &args, MAX_DIFF_STDOUT)?;
    let mut tokens = raw.split(|&b| b == 0).filter(|t| !t.is_empty());
    let mut out = Vec::new();
    while let Some(entry) = tokens.next() {
        // `:<old mode> <new mode> <old id> <new id> <status>`
        let entry = String::from_utf8_lossy(entry);
        let fields: Vec<&str> = entry.trim_start_matches(':').split(' ').collect();
        let [old_mode, new_mode, old_id, new_id, status] = fields[..] else {
            bail!("unreadable git diff entry {entry:?}");
        };
        let Some(first) = tokens.next() else { break };
        let first = normalize_path(&String::from_utf8_lossy(first));
        let (status, path, old_path) = match status.as_bytes().first() {
            Some(code @ (b'R' | b'C')) => {
                let Some(new) = tokens.next() else { break };
                let status = if *code == b'R' {
                    FileStatus::Renamed
                } else {
                    FileStatus::Added
                };
                let new = normalize_path(&String::from_utf8_lossy(new));
                (status, new, Some(first))
            }
            Some(b'A') => (FileStatus::Added, first, None),
            Some(b'D') => (FileStatus::Deleted, first, None),
            Some(b'M' | b'T') => (FileStatus::Modified, first, None),
            _ => continue,
        };
        out.push(ChangedFile {
            path,
            status,
            old_path,
            content_changed: old_id != new_id
                && old_mode != SUBMODULE_MODE
                && new_mode != SUBMODULE_MODE,
        });
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

/// Read UTF-8 blob text at `rev:path`. Returns `Ok(None)` when the path does
/// not exist at `rev` or is non-UTF-8/binary.
pub fn show_file_at_rev(root: &Path, rev: &str, path: &str) -> Result<Option<String>> {
    let spec = format!("{rev}:{path}");
    let mut cmd = git_with_program(OsStr::new("git"), root, ["show", &spec])
        .map_err(|e| anyhow::anyhow!("git show setup failed: {e}"))?;
    let captured = run_bounded(
        &mut cmd,
        Bounds {
            deadline: GIT_DEADLINE,
            stdout_cap: MAX_BLOB_STDOUT,
            stderr_cap: MAX_STDERR,
        },
    )
    .map_err(|e| anyhow::anyhow!("git show {spec} failed: {e}"))?;
    if !captured.status.success() {
        return Ok(None);
    }
    if captured.stdout_truncated {
        bail!("blob {spec} exceeds size cap ({MAX_BLOB_STDOUT} bytes)");
    }
    if captured.stdout.contains(&0) {
        return Ok(None);
    }
    match String::from_utf8(captured.stdout) {
        Ok(text) => Ok(Some(text)),
        Err(_) => Ok(None),
    }
}

/// Parse post-image changed line ranges per file from `git diff -U0`. A file
/// git shows no hunks for, or whose name it quotes, is not in the map: ask
/// [`file_changed_lines`] for it.
pub fn diff_changed_lines(root: &Path, base_sha: &str, head_sha: &str) -> Result<ChangedLineMap> {
    let mut args = DIFF.to_vec();
    args.extend(HUNKS);
    args.extend([base_sha, head_sha]);
    let raw = run_git_bytes(root, &args, MAX_DIFF_STDOUT)?;
    let mut map: ChangedLineMap = BTreeMap::new();
    let mut current_file: Option<String> = None;
    // An added line that reads `++ b/x` looks like a header, but is after a hunk's.
    let mut in_hunks = false;

    for line in raw.split(|&b| b == b'\n') {
        if line.starts_with(b"diff --git ") {
            current_file = None;
            in_hunks = false;
        } else if line.starts_with(b"@@ ") {
            in_hunks = true;
            if let (Some(file), Some(range)) = (
                current_file.as_ref(),
                parse_hunk_new_range(&String::from_utf8_lossy(line)),
            ) {
                map.entry(file.clone()).or_default().push(range);
            }
        } else if let Some(name) = line.strip_prefix(b"+++ b/").filter(|_| !in_hunks) {
            // Git ends a name that holds a space with a tab.
            let name = name.strip_suffix(b"\t").unwrap_or(name);
            current_file = Some(normalize_path(&String::from_utf8_lossy(name)));
        }
    }
    Ok(map)
}

/// The changed lines of one file, read as text even where git calls it binary
/// (a `-diff` attribute, a NUL byte). `None` when they cannot be determined.
pub fn file_changed_lines(
    root: &Path,
    base_sha: &str,
    head_sha: &str,
    file: &ChangedFile,
) -> Option<Vec<(u32, u32)>> {
    let old = file.old_path.as_deref().unwrap_or(&file.path);
    let (old, new) = (
        format!("{base_sha}:{old}"),
        format!("{head_sha}:{}", file.path),
    );
    let mut args = DIFF.to_vec();
    args.extend(HUNKS);
    args.extend(["--text", &old, &new]);
    let raw = run_git_bytes(root, &args, MAX_DIFF_STDOUT).ok()?;
    let hunks: Option<Vec<_>> = raw
        .split(|&b| b == b'\n')
        .filter(|line| line.starts_with(b"@@ "))
        .map(|line| parse_hunk_new_range(&String::from_utf8_lossy(line)))
        .collect();
    hunks.filter(|hunks| !hunks.is_empty())
}

fn parse_hunk_new_range(header: &str) -> Option<(u32, u32)> {
    // Format: @@ -a,b +c,d @@ ...
    let plus_pos = header.find('+')?;
    let after_plus = &header[plus_pos + 1..];
    let end_pos = after_plus.find([' ', '@']).unwrap_or(after_plus.len());
    let spec = &after_plus[..end_pos];
    if let Some((s, c)) = spec.split_once(',') {
        let start: u32 = s.parse().ok()?;
        let count: u32 = c.parse().ok()?;
        if count == 0 {
            // Pure deletion at `start`: mark the anchor line.
            Some((start.max(1), start.max(1)))
        } else {
            Some((start.max(1), start.saturating_add(count).saturating_sub(1)))
        }
    } else {
        let start: u32 = spec.parse().ok()?;
        Some((start.max(1), start.max(1)))
    }
}

pub fn normalize_path(path: &str) -> String {
    let cleaned = path.replace('\\', "/");
    cleaned.trim_start_matches("./").to_string()
}

/// Set of all normalized changed file paths (including renamed targets).
pub fn changed_file_set(files: &[ChangedFile]) -> BTreeSet<String> {
    files.iter().map(|f| f.path.clone()).collect()
}
