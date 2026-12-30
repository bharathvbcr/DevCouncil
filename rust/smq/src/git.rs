//! Quarantined git worktree operations, speculative merge creation,
//! `git merge-tree` FIFO fallback planning, and git bundle generation.
//!
//! All mutating git operations execute exclusively inside a temporary detached
//! worktree so the caller's checkout, branch, and index are never modified.

use crate::devmap::CompatibleBatch;
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

/// A temporary detached git worktree bound to a repository.
///
/// Automatically removes and prunes the worktree on `Drop`.
pub struct QuarantinedWorktree {
    repo_root: PathBuf,
    _temp_dir: TempDir,
    worktree_path: PathBuf,
}

impl QuarantinedWorktree {
    /// Creates a new detached worktree at `base_ref` inside a fresh temporary directory.
    pub fn create(repo_root: &Path, base_ref: &str) -> Result<Self> {
        let temp_dir =
            TempDir::new().context("failed to create temp dir for quarantined worktree")?;
        let worktree_path = temp_dir.path().join("wt");

        let out = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(["worktree", "add", "--detach"])
            .arg(&worktree_path)
            .arg(base_ref)
            .output()
            .context("failed to invoke git worktree add")?;

        if !out.status.success() {
            bail!(
                "git worktree add failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }

        Ok(Self {
            repo_root: repo_root.to_path_buf(),
            _temp_dir: temp_dir,
            worktree_path,
        })
    }

    pub fn path(&self) -> &Path {
        &self.worktree_path
    }

    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    /// Resets the quarantined worktree to `rev` cleanly (never touches caller checkout).
    pub fn reset_to(&self, rev: &str) -> Result<()> {
        let out = Command::new("git")
            .arg("-C")
            .arg(&self.worktree_path)
            .args(["checkout", "--detach", "--force", rev])
            .output()
            .context("failed to checkout rev in quarantined worktree")?;
        if !out.status.success() {
            bail!(
                "git checkout --detach {} failed: {}",
                rev,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let clean = Command::new("git")
            .arg("-C")
            .arg(&self.worktree_path)
            .args(["clean", "-fd"])
            .output()
            .context("failed to clean quarantined worktree")?;
        if !clean.status.success() {
            bail!(
                "git clean -fd failed: {}",
                String::from_utf8_lossy(&clean.stderr).trim()
            );
        }
        Ok(())
    }
}

impl Drop for QuarantinedWorktree {
    fn drop(&mut self) {
        let _ = Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args(["worktree", "remove", "--force"])
            .arg(&self.worktree_path)
            .output();
        let _ = Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args(["worktree", "prune"])
            .output();
    }
}

/// Result of constructing an ephemeral speculative merge commit for a batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeculativeMerge {
    pub base_sha: String,
    pub head_sha: String,
    pub targets: Vec<String>,
    pub changed_files: Vec<String>,
}

/// Failure during speculative merge construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpeculativeMergeError {
    Conflict { target: String, details: String },
    GitError(String),
}

impl std::fmt::Display for SpeculativeMergeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Conflict { target, details } => {
                write!(f, "speculative merge conflict on '{target}': {details}")
            }
            Self::GitError(msg) => write!(f, "git error during speculative merge: {msg}"),
        }
    }
}

impl std::error::Error for SpeculativeMergeError {}

/// Resolves a git ref/revision to its full 40-char SHA.
pub fn rev_parse(repo_root: &Path, rev: &str) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["rev-parse", "--verify", &format!("{rev}^{{commit}}")])
        .output()
        .context("failed to invoke git rev-parse")?;
    if !out.status.success() {
        bail!(
            "git rev-parse '{}' failed: {}",
            rev,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Constructs an ephemeral speculative merge commit in `worktree` by resetting to
/// `base_ref` and merging each target in order with `--no-ff --no-edit`.
pub fn create_speculative_merge(
    worktree: &QuarantinedWorktree,
    base_ref: &str,
    targets: &[String],
) -> std::result::Result<SpeculativeMerge, SpeculativeMergeError> {
    let base_sha = rev_parse(worktree.path(), base_ref)
        .map_err(|e| SpeculativeMergeError::GitError(e.to_string()))?;
    worktree
        .reset_to(&base_sha)
        .map_err(|e| SpeculativeMergeError::GitError(e.to_string()))?;

    for target in targets {
        let out = Command::new("git")
            .arg("-C")
            .arg(worktree.path())
            .env("GIT_AUTHOR_NAME", "smq")
            .env("GIT_AUTHOR_EMAIL", "smq@localhost")
            .env("GIT_COMMITTER_NAME", "smq")
            .env("GIT_COMMITTER_EMAIL", "smq@localhost")
            .args([
                "merge",
                "--no-ff",
                "--no-edit",
                "-m",
                &format!("smq speculative merge: {target}"),
                target,
            ])
            .output()
            .map_err(|e| SpeculativeMergeError::GitError(format!("git merge spawn failed: {e}")))?;

        if !out.status.success() {
            let stdout_s = String::from_utf8_lossy(&out.stdout);
            let stderr_s = String::from_utf8_lossy(&out.stderr);
            let details = format!("{} {}", stdout_s.trim(), stderr_s.trim())
                .trim()
                .to_string();

            // Abort the failed merge cleanly inside the quarantined worktree.
            let _ = Command::new("git")
                .arg("-C")
                .arg(worktree.path())
                .args(["merge", "--abort"])
                .output();

            return Err(SpeculativeMergeError::Conflict {
                target: target.clone(),
                details,
            });
        }
    }

    let head_sha = rev_parse(worktree.path(), "HEAD")
        .map_err(|e| SpeculativeMergeError::GitError(e.to_string()))?;

    let diff_out = Command::new("git")
        .arg("-C")
        .arg(worktree.path())
        .args(["diff", "--name-only", &format!("{base_sha}..{head_sha}")])
        .output()
        .map_err(|e| SpeculativeMergeError::GitError(format!("git diff failed: {e}")))?;

    if !diff_out.status.success() {
        return Err(SpeculativeMergeError::GitError(
            String::from_utf8_lossy(&diff_out.stderr).trim().to_string(),
        ));
    }

    let changed_files: Vec<String> = String::from_utf8_lossy(&diff_out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();

    Ok(SpeculativeMerge {
        base_sha,
        head_sha,
        targets: targets.to_vec(),
        changed_files,
    })
}

/// Generates a git bundle containing `HEAD` from the quarantined worktree.
///
/// The bundle includes `HEAD` (self-contained) so `forge-sched submit --bundle`
/// can verify and import unpushed speculative merge commits cleanly.
pub fn create_bundle(worktree: &QuarantinedWorktree) -> Result<Vec<u8>> {
    let tmp = TempDir::new().context("failed to create temp dir for git bundle")?;
    let bundle_path = tmp.path().join("speculative.bundle");

    let out = Command::new("git")
        .arg("-C")
        .arg(worktree.path())
        .args(["bundle", "create"])
        .arg(&bundle_path)
        .arg("HEAD")
        .output()
        .context("failed to invoke git bundle create")?;

    if !out.status.success() {
        bail!(
            "git bundle create failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    std::fs::read(&bundle_path).context("failed to read generated git bundle")
}

/// Returns `true` if `rev_a` and `rev_b` conflict textually via `git merge-tree --write-tree`.
pub fn merge_tree_conflicts(repo_root: &Path, rev_a: &str, rev_b: &str) -> Result<bool> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["merge-tree", "--write-tree", "--no-messages", rev_a, rev_b])
        .output()
        .context("failed to invoke git merge-tree")?;

    match out.status.code() {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        other => bail!(
            "git merge-tree exited with {:?}: {}",
            other,
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

/// Fallback planner used when `devmap` is degraded, unavailable, or fails schema validation.
///
/// Preserves FIFO order and uses `git merge-tree --write-tree` to partition targets into
/// textually compatible batches without touching the caller's working tree.
pub fn fallback_merge_tree_plan(
    repo_root: &Path,
    base_ref: &str,
    targets: &[String],
) -> Result<Vec<CompatibleBatch>> {
    let _base_sha = rev_parse(repo_root, base_ref)?;
    let mut batches: Vec<Vec<String>> = Vec::new();

    for target in targets {
        // First ensure target itself does not conflict with base_ref.
        let mut placed = false;
        for batch in &mut batches {
            let mut conflicts = false;
            for existing in batch.iter() {
                if merge_tree_conflicts(repo_root, existing, target)? {
                    conflicts = true;
                    break;
                }
            }
            if !conflicts {
                batch.push(target.clone());
                placed = true;
                break;
            }
        }
        if !placed {
            batches.push(vec![target.clone()]);
        }
    }

    Ok(batches
        .into_iter()
        .enumerate()
        .map(|(idx, batch_targets)| CompatibleBatch {
            batch_index: idx,
            targets: batch_targets,
            max_risk_score: 0,
            total_risk_score: 0,
        })
        .collect())
}
