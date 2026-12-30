//! Binary-search batch bisection for isolating failing PRs without blocking
//! unrelated passing PRs in the same batch.

use crate::affected::select_affected_tests;
use crate::redact::redact;
use crate::runner::{BatchRunRequest, BatchRunner, RunnerBackend};
use crate::state::{BatchRecord, QueueItem};
use crate::worktree::{QuarantinedWorktree, SpeculativeMergeError};
use anyhow::Result;
use devmap_store::Store;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Outcome of verifying and (if necessary) bisecting a batch of queued items.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BisectOutcome {
    /// Items verified passing (individually or as part of a passing sub-batch).
    pub passed: Vec<QueueItem>,
    /// Individual culprit items isolated by binary search along with redacted logs.
    pub failed: Vec<IsolatedFailure>,
    /// Execution records for every batch/sub-batch evaluation performed.
    pub records: Vec<BatchRecord>,
}

/// A single failing PR/target isolated by bisection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IsolatedFailure {
    pub item: QueueItem,
    pub reason: String,
    pub logs: String,
}

/// Verify `items` as a speculative merge batch. If the batch fails (due to a
/// test failure or speculative merge conflict) and contains more than 1 item,
/// recursively split it in half (`mid = len / 2`) until every passing subset
/// is verified and every failing item is isolated individually.
#[allow(clippy::too_many_arguments)]
pub fn verify_and_bisect(
    repo_root: &Path,
    store: Option<&Store>,
    repo_name: &str,
    base_ref: &str,
    items: &[QueueItem],
    test_cmd: &str,
    runner: &dyn BatchRunner,
    batch_counter: &mut usize,
) -> Result<BisectOutcome> {
    let mut outcome = BisectOutcome {
        passed: Vec::new(),
        failed: Vec::new(),
        records: Vec::new(),
    };
    if items.is_empty() {
        return Ok(outcome);
    }

    bisect_recursive(
        repo_root,
        store,
        repo_name,
        base_ref,
        items,
        test_cmd,
        runner,
        batch_counter,
        &mut outcome,
    )?;

    Ok(outcome)
}

#[allow(clippy::too_many_arguments)]
fn bisect_recursive(
    repo_root: &Path,
    store: Option<&Store>,
    repo_name: &str,
    base_ref: &str,
    items: &[QueueItem],
    test_cmd: &str,
    runner: &dyn BatchRunner,
    batch_counter: &mut usize,
    outcome: &mut BisectOutcome,
) -> Result<()> {
    let current_batch_index = *batch_counter;
    *batch_counter += 1;

    let item_ids: Vec<String> = items.iter().map(|i| i.id.clone()).collect();
    let git_refs: Vec<String> = items.iter().map(|i| i.git_ref.clone()).collect();

    let wt = QuarantinedWorktree::create(repo_root, base_ref)?;
    let merged = match wt.build_speculative_merge(&git_refs) {
        Ok(m) => m,
        Err(SpeculativeMergeError::MergeConflict { target, detail }) => {
            let reason = redact(&format!("speculative merge conflict on {target}: {detail}"));
            outcome.records.push(BatchRecord {
                batch_index: current_batch_index,
                item_ids,
                speculative_sha: None,
                affected_tests: Vec::new(),
                runner: RunnerBackend::Local.as_str().to_string(),
                passed: false,
                log_excerpt: Some(reason.clone()),
            });
            if items.len() == 1 {
                outcome.failed.push(IsolatedFailure {
                    item: items[0].clone(),
                    reason: reason.clone(),
                    logs: reason,
                });
                return Ok(());
            }
            let mid = items.len() / 2;
            let (left, right) = items.split_at(mid);
            bisect_recursive(
                repo_root,
                store,
                repo_name,
                base_ref,
                left,
                test_cmd,
                runner,
                batch_counter,
                outcome,
            )?;
            bisect_recursive(
                repo_root,
                store,
                repo_name,
                base_ref,
                right,
                test_cmd,
                runner,
                batch_counter,
                outcome,
            )?;
            return Ok(());
        }
        Err(SpeculativeMergeError::Other(err)) => return Err(err),
    };

    let affected = select_affected_tests(store, &merged.changed_files)?;
    let run_result = runner.run_batch(&BatchRunRequest {
        repo_name,
        speculative_sha: &merged.speculative_sha,
        worktree: &wt,
        affected_tests: &affected.test_paths,
        test_cmd,
    })?;

    outcome.records.push(BatchRecord {
        batch_index: current_batch_index,
        item_ids,
        speculative_sha: Some(merged.speculative_sha),
        affected_tests: affected.test_paths,
        runner: run_result.backend.as_str().to_string(),
        passed: run_result.passed,
        log_excerpt: if run_result.logs.is_empty() {
            None
        } else {
            Some(redact(&run_result.logs))
        },
    });

    if run_result.passed {
        outcome.passed.extend(items.iter().cloned());
        return Ok(());
    }

    if items.len() == 1 {
        let reason = format!("verification failed (exit {})", run_result.exit_code);
        outcome.failed.push(IsolatedFailure {
            item: items[0].clone(),
            reason,
            logs: redact(&run_result.logs),
        });
        return Ok(());
    }

    // Binary search: split batch in half and evaluate each half independently.
    let mid = items.len() / 2;
    let (left, right) = items.split_at(mid);
    bisect_recursive(
        repo_root,
        store,
        repo_name,
        base_ref,
        left,
        test_cmd,
        runner,
        batch_counter,
        outcome,
    )?;
    bisect_recursive(
        repo_root,
        store,
        repo_name,
        base_ref,
        right,
        test_cmd,
        runner,
        batch_counter,
        outcome,
    )?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::{ForgeOrLocalRunner, RunnerConfig};
    use crate::state::QueueItemStatus;
    use crate::worktree::run_git_checked;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    static SEQ: AtomicU64 = AtomicU64::new(1);

    #[test]
    fn binary_search_isolates_single_failing_pr_in_four_pr_batch() {
        let dir = std::env::temp_dir().join(format!(
            "devmap-mq-bisect-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        run_git_checked(&dir, &["init", "-b", "main"]).unwrap();
        run_git_checked(&dir, &["config", "user.name", "tester"]).unwrap();
        run_git_checked(&dir, &["config", "user.email", "tester@example.com"]).unwrap();
        fs::write(dir.join("base.txt"), "ok\n").unwrap();
        run_git_checked(&dir, &["add", "."]).unwrap();
        run_git_checked(&dir, &["commit", "-m", "init"]).unwrap();

        let specs = [
            ("pr-1", "ok1.txt", "good\n"),
            ("pr-2", "ok2.txt", "good\n"),
            ("pr-3", "broken.txt", "FAIL\n"),
            ("pr-4", "ok4.txt", "good\n"),
        ];
        let mut items = Vec::new();
        for (idx, (branch, file, content)) in specs.iter().enumerate() {
            run_git_checked(&dir, &["checkout", "main"]).unwrap();
            run_git_checked(&dir, &["checkout", "-b", branch]).unwrap();
            fs::write(dir.join(file), content).unwrap();
            run_git_checked(&dir, &["add", "."]).unwrap();
            run_git_checked(&dir, &["commit", "-m", branch]).unwrap();
            let sha = crate::worktree::resolve_commit_sha(&dir, "HEAD").unwrap();
            items.push(QueueItem {
                id: (*branch).into(),
                git_ref: (*branch).into(),
                head_sha: Some(sha),
                pr_number: Some((idx + 1) as u64),
                title: Some((*branch).into()),
                status: QueueItemStatus::Pending,
                message: None,
            });
        }
        run_git_checked(&dir, &["checkout", "main"]).unwrap();

        let runner = ForgeOrLocalRunner::new(RunnerConfig {
            force_local: true,
            timeout: Duration::from_secs(30),
            ..Default::default()
        });
        let mut counter = 0;
        let outcome = verify_and_bisect(
            &dir,
            None,
            "test-repo",
            "main",
            &items,
            "test ! -f broken.txt",
            &runner,
            &mut counter,
        )
        .expect("bisect completes");

        let passed_ids: Vec<&str> = outcome.passed.iter().map(|i| i.id.as_str()).collect();
        let failed_ids: Vec<&str> = outcome.failed.iter().map(|f| f.item.id.as_str()).collect();

        assert_eq!(passed_ids, vec!["pr-1", "pr-2", "pr-4"]);
        assert_eq!(failed_ids, vec!["pr-3"]);
        // 4 -> fail, left [1,2] -> pass, right [3,4] -> fail, [3] -> fail, [4] -> pass => 5 runs
        assert_eq!(outcome.records.len(), 5);

        let _ = fs::remove_dir_all(&dir);
    }
}
