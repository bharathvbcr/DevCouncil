//! Shared `--since` diff resolution and clone baseline extraction for CLI, IPC, and MCP.
//!
//! Pinned to `StoreGraph::indexed_head()` and bounded by `dc_regress::change`'s
//! `DIFF_OUTPUT_CAP`, `MAX_CHANGED_FILES`, and the caller's cancellation token.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::PathBuf;

use devmap_query::{Cancel, CloneBaseline, DiffScope, InvalidParameter};
use devmap_store::Store;

/// Result of resolving `--since <rev>` against `indexed_head()`.
#[derive(Debug, Clone)]
pub struct ResolvedDiff {
    pub root: PathBuf,
    pub since_oid: String,
    pub diff_scope: DiffScope,
    pub change_set: dc_regress::ChangeSet,
}

/// Validate a `--since` argument before opening the store.
pub fn check_since_arg(since: &str) -> Result<(), String> {
    if since.trim().is_empty() {
        return Err(
            "`since` must name a revision: it is the base point of the diff, and an empty one \
             asks about the whole history rather than a window"
                .to_string(),
        );
    }
    if since.starts_with('-') {
        return Err(format!(
            "`since` is {since:?}, which begins with '-': git would read it as an option, not \
             a revision, so it is refused"
        ));
    }
    Ok(())
}

/// Resolve `since..indexed_head()` into a [`ResolvedDiff`], refusing missing
/// `indexed_head()`, merge commits, unreadable/quoted paths, and oversized diffs.
pub fn resolve_diff_scope(
    store: &Store,
    since: &str,
    cancel: &Cancel,
) -> anyhow::Result<ResolvedDiff> {
    check_since_arg(since).map_err(|message| anyhow::Error::new(InvalidParameter { message }))?;
    cancel.check()?;
    let graph = dc_regress_store::StoreGraph::for_indexed_repo(store)?;
    let root = graph.indexed_repo().to_path_buf();
    let until = graph.indexed_head().map(str::to_string).ok_or_else(|| {
        anyhow::anyhow!(
            "this store recorded no head commit, so there is no revision whose content its \
             spans are known to describe — run `devmap build` in a git repository first"
        )
    })?;
    let program = OsStr::new("git");
    let _config = dc_proc::config_scope();

    let parents = dc_regress::change::parent_count(program, &root, &until)
        .map_err(|refusal| anyhow::anyhow!(refusal.describe()))?;
    if parents > 1 {
        anyhow::bail!(
            "{}",
            dc_regress::ChangeRefusal::MergeCommit {
                commit: until,
                parents,
            }
            .describe()
        );
    }
    cancel.check()?;

    let since_oid = dc_regress::history::commit_oid(program, &root, since)
        .map_err(|refusal| anyhow::anyhow!(refusal.describe()))?;
    cancel.check()?;

    let change_set =
        dc_regress::change::changes_between_with_program(program, &root, since, &until)
            .map_err(|refusal| anyhow::anyhow!(refusal.describe()))?;
    cancel.check()?;

    if change_set.capped {
        anyhow::bail!(
            "the diff between {since} and {until} touched more than {} files and was refused \
             rather than truncated — ask about a narrower range",
            dc_regress::change::MAX_CHANGED_FILES
        );
    }

    let mut changed_files = Vec::new();
    for file in &change_set.files {
        if let dc_regress::ChangeStatus::Unreadable { reason } = &file.status {
            anyhow::bail!("changed path {:?} could not be read: {reason}", file.path);
        }
        if !matches!(file.status, dc_regress::ChangeStatus::Deleted) {
            changed_files.push(file.path.clone());
        }
    }

    Ok(ResolvedDiff {
        root,
        since_oid,
        diff_scope: DiffScope {
            since: since.to_string(),
            until,
            changed_files,
        },
        change_set,
    })
}

/// Build the baseline clone candidate set at `resolved.since_oid`.
///
/// Uses a retained stored generation matching `since_oid` when available, and
/// otherwise extracts only the pre-image blobs of files touched by the diff via
/// a single long-lived `git cat-file --batch` session, checking `cancel` on
/// every file.
pub fn resolve_clone_baseline(
    store: &Store,
    resolved: &ResolvedDiff,
    cancel: &Cancel,
) -> anyhow::Result<CloneBaseline> {
    cancel.check()?;
    if let Some(base_candidates) = store.clone_candidates_for_head_sha(&resolved.since_oid)? {
        return Ok(CloneBaseline::Full(base_candidates));
    }

    let _config = dc_proc::config_scope();
    let reader = dc_regress::BlobReader::new(OsStr::new("git"), &resolved.root);
    let mut replaced_post_paths = HashSet::new();
    let mut pre_candidates = Vec::new();

    for file in &resolved.change_set.files {
        cancel.check()?;
        if !matches!(file.status, dc_regress::ChangeStatus::Deleted) {
            replaced_post_paths.insert(file.path.clone());
        }
        if matches!(
            file.status,
            dc_regress::ChangeStatus::Added | dc_regress::ChangeStatus::Binary
        ) {
            continue;
        }
        let pre_path = file.renamed_from.as_deref().unwrap_or(&file.path);
        match reader.read(&resolved.since_oid, pre_path) {
            Ok(blob) => {
                let extraction = devmap_extract::extract_file(pre_path, &blob.content);
                pre_candidates.extend(devmap_analyze::candidates_from_extractions(&[extraction]));
            }
            Err(dc_regress::history::HistoryRefusal::NotText { .. })
            | Err(dc_regress::history::HistoryRefusal::GitRefused { .. }) => {
                // Binary / non-UTF-8 or non-blob (e.g. gitlink) entry has no text symbols.
            }
            Err(other) => {
                anyhow::bail!(
                    "baseline clone extraction failed for {pre_path} at {}: {}",
                    resolved.since_oid,
                    other.describe()
                );
            }
        }
    }

    Ok(CloneBaseline::PreImageDelta {
        replaced_post_paths,
        pre_candidates,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::process::Command;

    fn git(repo: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Ada")
            .env("GIT_AUTHOR_EMAIL", "ada@example.com")
            .env("GIT_COMMITTER_NAME", "Ada")
            .env("GIT_COMMITTER_EMAIL", "ada@example.com")
            .output()
            .unwrap_or_else(|e| panic!("git {args:?}: {e}"));
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn check_since_arg_refuses_empty_and_dash_prefix() {
        assert!(check_since_arg("").is_err());
        assert!(check_since_arg("   ").is_err());
        assert!(check_since_arg("-n").is_err());
        assert!(check_since_arg("--all").is_err());
        assert!(check_since_arg("HEAD~1").is_ok());
        assert!(check_since_arg("main").is_ok());
    }

    #[test]
    fn resolve_diff_scope_refuses_missing_indexed_head() {
        let store = Store::open_in_memory().unwrap();
        let ext = devmap_extract::extract_file("a.py", "def f():\n    return 1\n");
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(std::slice::from_ref(&ext));
        let resolution = resolver.resolve_all(std::slice::from_ref(&ext)).unwrap();
        let analysis = devmap_analyze::analyze(std::slice::from_ref(&ext), &resolution);
        store
            .save_generation(std::slice::from_ref(&ext), &resolution, &analysis)
            .unwrap();

        let err = resolve_diff_scope(&store, "HEAD~1", &Cancel::new())
            .expect_err("store without indexed_head must be refused");
        let msg = err.to_string();
        assert!(
            msg.contains("recorded no head commit") || msg.contains("no repository"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn resolve_diff_scope_refuses_merge_commit_and_resolves_linear_diff() {
        let dir =
            std::env::temp_dir().join(format!("devmap-diff-scope-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "--initial-branch=main"]);
        git(&dir, &["config", "user.name", "Ada"]);
        git(&dir, &["config", "user.email", "ada@example.com"]);

        let body = "def compute(rows, rate):\n    total = 0\n    for row in rows:\n        if row.active:\n            total += row.amount * rate\n        else:\n            total -= row.penalty\n    return total\n";
        std::fs::write(dir.join("a.py"), body).unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-m", "base", "--no-gpg-sign"]);
        let base_sha = git(&dir, &["rev-parse", "HEAD"]);

        std::fs::write(dir.join("b.py"), body).unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-m", "add b", "--no-gpg-sign"]);
        let head_sha = git(&dir, &["rev-parse", "HEAD"]);

        let devmap_dir = dir.join(".devmap");
        std::fs::create_dir_all(&devmap_dir).unwrap();
        let db_path = devmap_dir.join("devmap.sqlite");
        let store = Store::open(&db_path).unwrap();
        let exts = vec![
            devmap_extract::extract_file("a.py", body),
            devmap_extract::extract_file("b.py", body),
        ];
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&exts);
        let resolution = resolver.resolve_all(&exts).unwrap();
        let analysis = devmap_analyze::analyze(&exts, &resolution);
        store
            .save_generation_with_opts(
                &exts,
                &resolution,
                &analysis,
                devmap_store::GenerationWriteOpts {
                    repo_root: Some(dir.to_string_lossy().into_owned()),
                    ..Default::default()
                },
            )
            .unwrap();
        store.restamp_latest_head(&head_sha).unwrap();

        let resolved = resolve_diff_scope(&store, &base_sha, &Cancel::new()).unwrap();
        assert_eq!(resolved.diff_scope.since, base_sha);
        assert_eq!(resolved.diff_scope.until, head_sha);
        assert_eq!(resolved.diff_scope.changed_files, vec!["b.py".to_string()]);

        // Baseline falls back to PreImageDelta because base_sha has no stored generation.
        let baseline = resolve_clone_baseline(&store, &resolved, &Cancel::new()).unwrap();
        assert!(matches!(baseline, CloneBaseline::PreImageDelta { .. }));

        // Now create a merge commit and index it as HEAD: resolve_diff_scope must refuse it.
        git(&dir, &["checkout", "-b", "side", &base_sha]);
        std::fs::write(dir.join("side.py"), body).unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-m", "side", "--no-gpg-sign"]);
        git(&dir, &["checkout", "main"]);
        git(
            &dir,
            &[
                "merge",
                "--no-ff",
                "-m",
                "merge side",
                "--no-gpg-sign",
                "side",
            ],
        );
        let merge_sha = git(&dir, &["rev-parse", "HEAD"]);

        store
            .save_generation_with_opts(
                &exts,
                &resolution,
                &analysis,
                devmap_store::GenerationWriteOpts {
                    repo_root: Some(dir.to_string_lossy().into_owned()),
                    ..Default::default()
                },
            )
            .unwrap();
        store.restamp_latest_head(&merge_sha).unwrap();
        let merge_err = resolve_diff_scope(&store, &base_sha, &Cancel::new())
            .expect_err("merge commit must be refused");
        assert!(
            merge_err.to_string().to_lowercase().contains("merge"),
            "expected merge refusal, got: {merge_err}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
