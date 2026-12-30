//! Quarantined git worktree and speculative merge commit builder.
//!
//! Creates an ephemeral detached worktree under the system temp directory so
//! speculative batch merges, diff extraction, git bundle creation, and local
//! test execution never mutate the caller's checkout or branches.

use crate::redact::redact;
use anyhow::{anyhow, bail, Context, Result};
use dc_proc::{run_bounded, Bounds};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const GIT_OP_BOUNDS: Bounds = Bounds {
    deadline: Duration::from_secs(60),
    stdout_cap: 4 * 1024 * 1024,
    stderr_cap: 1024 * 1024,
};

static WORKTREE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Result of building a speculative merge commit inside a [`QuarantinedWorktree`].
#[derive(Debug, Clone)]
pub struct SpeculativeMergeResult {
    /// Resolved base commit SHA the speculative commit was built on top of.
    pub base_sha: String,
    /// Resulting speculative HEAD commit SHA inside the quarantined worktree.
    pub speculative_sha: String,
    /// Repo-relative file paths changed between `base_sha` and `speculative_sha`.
    pub changed_files: Vec<String>,
}

/// Failure when constructing a speculative merge commit.
#[derive(Debug)]
pub enum SpeculativeMergeError {
    /// A target conflicted with the base or an earlier target in the batch.
    MergeConflict { target: String, detail: String },
    /// Any other git / IO error.
    Other(anyhow::Error),
}

impl std::fmt::Display for SpeculativeMergeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MergeConflict { target, detail } => {
                write!(f, "merge conflict merging '{target}': {detail}")
            }
            Self::Other(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for SpeculativeMergeError {}

impl From<anyhow::Error> for SpeculativeMergeError {
    fn from(err: anyhow::Error) -> Self {
        Self::Other(err)
    }
}

/// An ephemeral detached git worktree removed automatically on [`Drop`].
#[derive(Debug)]
pub struct QuarantinedWorktree {
    repo_root: PathBuf,
    worktree_dir: PathBuf,
    base_sha: String,
}

impl QuarantinedWorktree {
    /// Create a new detached git worktree at `base_ref` in a temporary directory.
    pub fn create(repo_root: &Path, base_ref: &str) -> Result<Self> {
        let base_sha = resolve_commit_sha(repo_root, base_ref)?;
        let seq = WORKTREE_SEQ.fetch_add(1, Ordering::Relaxed);
        let worktree_dir =
            std::env::temp_dir().join(format!("devmap-mq-wt-{}-{seq}", std::process::id()));
        if worktree_dir.exists() {
            let _ = fs::remove_dir_all(&worktree_dir);
        }

        let mut cmd = dc_proc::git(
            repo_root,
            [
                "worktree",
                "add",
                "--detach",
                &worktree_dir.to_string_lossy(),
                &base_sha,
            ],
        )
        .context("failed to prepare git worktree add")?;
        let out = run_bounded(&mut cmd, GIT_OP_BOUNDS).context("failed to run git worktree add")?;
        if !out.status.success() {
            let _ = fs::remove_dir_all(&worktree_dir);
            bail!(
                "git worktree add failed for base '{}': {}",
                base_ref,
                redact(&out.stderr_trimmed())
            );
        }

        Ok(Self {
            repo_root: repo_root.to_path_buf(),
            worktree_dir,
            base_sha,
        })
    }

    /// Path to the quarantined worktree directory.
    pub fn path(&self) -> &Path {
        &self.worktree_dir
    }

    /// Resolved base commit SHA.
    pub fn base_sha(&self) -> &str {
        &self.base_sha
    }

    /// Build a speculative merge commit by merging each target ref in order onto
    /// `base_sha` inside this quarantined worktree.
    pub fn build_speculative_merge(
        &self,
        targets: &[String],
    ) -> std::result::Result<SpeculativeMergeResult, SpeculativeMergeError> {
        if targets.is_empty() {
            return Err(SpeculativeMergeError::Other(anyhow!(
                "cannot build speculative merge for empty batch"
            )));
        }

        // Reset to base_sha in case this worktree is reused.
        run_git_checked(&self.worktree_dir, &["reset", "--hard", &self.base_sha])?;
        run_git_checked(&self.worktree_dir, &["clean", "-fd"])?;

        for target in targets {
            let target_sha = resolve_commit_sha(&self.repo_root, target)?;
            let mut cmd = dc_proc::git(
                &self.worktree_dir,
                [
                    "-c",
                    "user.name=devmap-mq",
                    "-c",
                    "user.email=devmap-mq@local",
                    "merge",
                    "--no-ff",
                    "--no-edit",
                    "-m",
                    &format!("devmap-mq speculative merge {target}"),
                    &target_sha,
                ],
            )
            .map_err(|e| SpeculativeMergeError::Other(anyhow!(e)))?;
            cmd.env("GIT_AUTHOR_DATE", "1700000000 +0000")
                .env("GIT_COMMITTER_DATE", "1700000000 +0000");

            let out = run_bounded(&mut cmd, GIT_OP_BOUNDS)
                .map_err(|e| SpeculativeMergeError::Other(anyhow!(e)))?;
            if !out.status.success() {
                let detail = redact(&format!(
                    "{}\n{}",
                    out.stdout_lossy().trim(),
                    out.stderr_trimmed()
                ));
                // Clean up conflicted merge state inside the quarantined worktree.
                let _ = run_git_checked(&self.worktree_dir, &["merge", "--abort"]);
                return Err(SpeculativeMergeError::MergeConflict {
                    target: target.clone(),
                    detail: detail.trim().to_string(),
                });
            }
        }

        let speculative_sha = resolve_commit_sha(&self.worktree_dir, "HEAD")?;
        let changed_files =
            diff_changed_files(&self.worktree_dir, &self.base_sha, &speculative_sha)?;

        Ok(SpeculativeMergeResult {
            base_sha: self.base_sha.clone(),
            speculative_sha,
            changed_files,
        })
    }

    /// Create a git bundle containing all commits in `base_sha..speculative_sha`
    /// and return the raw bundle bytes for streaming to `forge-sched submit --bundle`.
    pub fn create_bundle_bytes(&self, speculative_sha: &str) -> Result<Vec<u8>> {
        let seq = WORKTREE_SEQ.fetch_add(1, Ordering::Relaxed);
        let bundle_path = std::env::temp_dir().join(format!(
            "devmap-mq-bundle-{}-{seq}.bundle",
            std::process::id()
        ));
        let range = format!("{}..{}", self.base_sha, speculative_sha);
        let res = (|| -> Result<Vec<u8>> {
            // Ensure a ref points at speculative_sha so `git bundle create` has a named ref.
            let mut cmd = dc_proc::git(
                &self.worktree_dir,
                [
                    "bundle",
                    "create",
                    &bundle_path.to_string_lossy(),
                    "HEAD",
                    &format!("^{}", self.base_sha),
                ],
            )
            .context("failed to prepare git bundle create")?;
            let out =
                run_bounded(&mut cmd, GIT_OP_BOUNDS).context("failed to run git bundle create")?;
            if !out.status.success() {
                // Fallback: if HEAD == base_sha (empty diff), bundle HEAD alone.
                let mut fallback = dc_proc::git(
                    &self.worktree_dir,
                    ["bundle", "create", &bundle_path.to_string_lossy(), "HEAD"],
                )
                .context("failed to prepare fallback git bundle create")?;
                let fb_out = run_bounded(&mut fallback, GIT_OP_BOUNDS)
                    .context("failed to run fallback git bundle create")?;
                if !fb_out.status.success() {
                    bail!(
                        "git bundle create failed for range {range}: {}",
                        redact(&out.stderr_trimmed())
                    );
                }
            }
            let bytes = fs::read(&bundle_path)
                .with_context(|| format!("failed to read bundle {}", bundle_path.display()))?;
            Ok(bytes)
        })();
        let _ = fs::remove_file(&bundle_path);
        res
    }
}

impl Drop for QuarantinedWorktree {
    fn drop(&mut self) {
        if let Ok(mut cmd) = dc_proc::git(
            &self.repo_root,
            [
                "worktree",
                "remove",
                "--force",
                &self.worktree_dir.to_string_lossy(),
            ],
        ) {
            let _ = run_bounded(&mut cmd, GIT_OP_BOUNDS);
        }
        let _ = fs::remove_dir_all(&self.worktree_dir);
    }
}

/// Resolve a git ref/branch/commit into a full 40-char commit SHA.
pub fn resolve_commit_sha(repo_root: &Path, git_ref: &str) -> Result<String> {
    let out = run_git_checked(
        repo_root,
        &["rev-parse", "--verify", &format!("{git_ref}^{{commit}}")],
    )?;
    let sha = out.trim().to_string();
    if sha.is_empty() {
        bail!("git rev-parse returned empty SHA for '{git_ref}'");
    }
    Ok(sha)
}

/// Return repo-relative paths changed between `base_sha` and `head_sha`.
pub fn diff_changed_files(repo_root: &Path, base_sha: &str, head_sha: &str) -> Result<Vec<String>> {
    let range = format!("{base_sha}..{head_sha}");
    let out = run_git_checked(repo_root, &["diff", "--name-only", &range])?;
    let mut files: Vec<String> = out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    files.sort();
    files.dedup();
    Ok(files)
}

pub(crate) fn run_git_checked(repo_root: &Path, args: &[&str]) -> Result<String> {
    let mut cmd = dc_proc::git(repo_root, args).context("failed to prepare git command")?;
    let out = run_bounded(&mut cmd, GIT_OP_BOUNDS).context("failed to execute git command")?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            redact(&out.stderr_trimmed())
        );
    }
    Ok(out.stdout_lossy())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_test_repo(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "devmap-mq-wt-test-{}-{name}-{}",
            std::process::id(),
            WORKTREE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        run_git_checked(&dir, &["init", "-b", "main"]).unwrap();
        run_git_checked(&dir, &["config", "user.name", "tester"]).unwrap();
        run_git_checked(&dir, &["config", "user.email", "tester@example.com"]).unwrap();
        fs::write(dir.join("base.txt"), "base\n").unwrap();
        run_git_checked(&dir, &["add", "."]).unwrap();
        run_git_checked(&dir, &["commit", "-m", "initial"]).unwrap();
        dir
    }

    #[test]
    fn speculative_merge_does_not_mutate_caller_checkout_and_cleans_up() {
        let repo = init_test_repo("clean");
        let main_before = resolve_commit_sha(&repo, "HEAD").unwrap();

        run_git_checked(&repo, &["checkout", "-b", "feat-a"]).unwrap();
        fs::write(repo.join("a.txt"), "hello a\n").unwrap();
        run_git_checked(&repo, &["add", "a.txt"]).unwrap();
        run_git_checked(&repo, &["commit", "-m", "feat a"]).unwrap();

        run_git_checked(&repo, &["checkout", "main"]).unwrap();
        run_git_checked(&repo, &["checkout", "-b", "feat-b"]).unwrap();
        fs::write(repo.join("b.txt"), "hello b\n").unwrap();
        run_git_checked(&repo, &["add", "b.txt"]).unwrap();
        run_git_checked(&repo, &["commit", "-m", "feat b"]).unwrap();

        run_git_checked(&repo, &["checkout", "main"]).unwrap();
        // Leave an uncommitted file in the caller checkout to verify zero mutation.
        fs::write(repo.join("dirty.tmp"), "untouched\n").unwrap();

        let wt_path = {
            let wt = QuarantinedWorktree::create(&repo, "main").unwrap();
            let merged = wt
                .build_speculative_merge(&["feat-a".into(), "feat-b".into()])
                .unwrap();
            assert_eq!(merged.base_sha, main_before);
            assert_ne!(merged.speculative_sha, main_before);
            assert_eq!(merged.changed_files, vec!["a.txt", "b.txt"]);

            let bundle = wt.create_bundle_bytes(&merged.speculative_sha).unwrap();
            assert!(!bundle.is_empty(), "bundle bytes must be non-empty");
            wt.path().to_path_buf()
        };

        assert!(
            !wt_path.exists(),
            "quarantined worktree must be removed on drop"
        );
        assert_eq!(resolve_commit_sha(&repo, "HEAD").unwrap(), main_before);
        assert!(repo.join("dirty.tmp").exists());
        assert!(!repo.join("a.txt").exists());
        assert!(!repo.join("b.txt").exists());

        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn speculative_merge_reports_conflict_without_mutating_caller() {
        let repo = init_test_repo("conflict");

        run_git_checked(&repo, &["checkout", "-b", "c-a"]).unwrap();
        fs::write(repo.join("base.txt"), "line from a\n").unwrap();
        run_git_checked(&repo, &["add", "base.txt"]).unwrap();
        run_git_checked(&repo, &["commit", "-m", "c a"]).unwrap();

        run_git_checked(&repo, &["checkout", "main"]).unwrap();
        run_git_checked(&repo, &["checkout", "-b", "c-b"]).unwrap();
        fs::write(repo.join("base.txt"), "line from b\n").unwrap();
        run_git_checked(&repo, &["add", "base.txt"]).unwrap();
        run_git_checked(&repo, &["commit", "-m", "c b"]).unwrap();

        run_git_checked(&repo, &["checkout", "main"]).unwrap();

        let wt = QuarantinedWorktree::create(&repo, "main").unwrap();
        let err = wt
            .build_speculative_merge(&["c-a".into(), "c-b".into()])
            .unwrap_err();
        assert!(matches!(err, SpeculativeMergeError::MergeConflict { .. }));

        drop(wt);
        let _ = fs::remove_dir_all(&repo);
    }
}
