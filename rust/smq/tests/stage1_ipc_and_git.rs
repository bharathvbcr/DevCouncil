use smq::devmap::{
    parse_affected_output, parse_merge_queue_plan_output, AffectedOutcome, DevmapClient,
    DevmapError, PlanOutcome,
};
use smq::git::{
    create_bundle, create_speculative_merge, fallback_merge_tree_plan, rev_parse,
    QuarantinedWorktree, SpeculativeMergeError,
};
use smq::state::{PlanSource, QueueState, RunPhase, StateStore, TargetOutcome, TargetRecord};
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .env("GIT_AUTHOR_NAME", "tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .args(args)
        .output()
        .expect("git command should run");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_test_repo() -> TempDir {
    let dir = TempDir::new().unwrap();
    git(dir.path(), &["init", "-b", "main"]);
    fs::write(dir.path().join("README.md"), "hello\n").unwrap();
    fs::write(dir.path().join("shared.txt"), "line1\n").unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-m", "initial"]);
    dir
}

#[test]
fn parses_clean_conflicts_and_degraded_devmap_exit_codes() {
    let clean_json = serde_json::json!({
        "status": "clean",
        "verified": true,
        "csr_graph_available": true,
        "base_head_sha": "abc123",
        "degraded_reason": null,
        "has_conflicts": false,
        "targets_requested": 2,
        "targets_analyzed": 2,
        "recommended_order": ["pr-1", "pr-2"],
        "compatible_batches": [
            {
                "batch_index": 0,
                "targets": ["pr-1", "pr-2"],
                "max_risk_score": 10,
                "total_risk_score": 15
            }
        ]
    });
    let outcome = parse_merge_queue_plan_output(Some(0), clean_json.to_string().as_bytes(), b"")
        .expect("clean plan should parse");
    match outcome {
        PlanOutcome::Clean(rep) => {
            assert_eq!(rep.compatible_batches.len(), 1);
            assert_eq!(rep.compatible_batches[0].targets, vec!["pr-1", "pr-2"]);
        }
        other => panic!("expected Clean, got {other:?}"),
    }

    let conflict_json = serde_json::json!({
        "status": "conflicts",
        "verified": true,
        "csr_graph_available": true,
        "base_head_sha": "abc123",
        "degraded_reason": null,
        "has_conflicts": true,
        "targets_requested": 2,
        "targets_analyzed": 2,
        "recommended_order": ["pr-1", "pr-2"],
        "compatible_batches": [
            { "batch_index": 0, "targets": ["pr-1"], "max_risk_score": 5, "total_risk_score": 5 },
            { "batch_index": 1, "targets": ["pr-2"], "max_risk_score": 8, "total_risk_score": 8 }
        ]
    });
    let outcome = parse_merge_queue_plan_output(Some(1), conflict_json.to_string().as_bytes(), b"")
        .expect("conflict plan should parse");
    match outcome {
        PlanOutcome::Conflicts(rep) => {
            assert_eq!(rep.compatible_batches.len(), 2);
        }
        other => panic!("expected Conflicts, got {other:?}"),
    }

    let degraded_json = serde_json::json!({
        "status": "degraded",
        "verified": false,
        "csr_graph_available": false,
        "base_head_sha": null,
        "degraded_reason": "missing CSR sidecar",
        "has_conflicts": null,
        "targets_requested": 2,
        "targets_analyzed": 0,
        "recommended_order": [],
        "compatible_batches": []
    });
    let outcome = parse_merge_queue_plan_output(Some(2), degraded_json.to_string().as_bytes(), b"")
        .expect("degraded plan should parse");
    match outcome {
        PlanOutcome::Degraded { reason, .. } => {
            assert!(reason.contains("missing CSR sidecar"));
        }
        other => panic!("expected Degraded, got {other:?}"),
    }
}

#[test]
fn schema_mismatch_fails_closed() {
    // 1. Unsupported schema_version
    let bad_ver = serde_json::json!({
        "schema_version": 99,
        "status": "clean",
        "verified": true,
        "csr_graph_available": true,
        "has_conflicts": false,
        "targets_requested": 1,
        "targets_analyzed": 1,
        "recommended_order": ["pr-1"],
        "compatible_batches": []
    });
    let err = parse_merge_queue_plan_output(Some(0), bad_ver.to_string().as_bytes(), b"")
        .expect_err("unsupported schema_version must fail closed");
    assert!(matches!(err, DevmapError::SchemaMismatch(_)));

    // 2. Exit code contradicts status
    let contradict = serde_json::json!({
        "status": "clean",
        "verified": true,
        "csr_graph_available": true,
        "has_conflicts": false,
        "targets_requested": 1,
        "targets_analyzed": 1,
        "recommended_order": ["pr-1"],
        "compatible_batches": []
    });
    let err = parse_merge_queue_plan_output(Some(1), contradict.to_string().as_bytes(), b"")
        .expect_err("exit code 1 with status=clean must fail closed");
    assert!(matches!(err, DevmapError::SchemaMismatch(_)));

    // 3. Missing required field `compatible_batches`
    let missing_batches = serde_json::json!({
        "status": "clean",
        "verified": true,
        "csr_graph_available": true,
        "has_conflicts": false,
        "targets_requested": 1,
        "targets_analyzed": 1,
        "recommended_order": ["pr-1"]
    });
    let err = parse_merge_queue_plan_output(Some(0), missing_batches.to_string().as_bytes(), b"")
        .expect_err("missing compatible_batches must fail closed");
    assert!(matches!(err, DevmapError::SchemaMismatch(_)));
}

#[test]
fn parses_affected_tests_and_fallbacks_when_incomplete() {
    let ok_json = serde_json::json!({
        "targets": ["src/lib.rs"],
        "tests": {
            "items": [
                { "path": "tests/a_test.rs", "depth": 1, "symbols": ["foo"], "reached_symbols": 1 },
                { "path": "tests/b_test.rs", "depth": 2, "symbols": ["bar"], "reached_symbols": 1 }
            ],
            "truncated": false,
            "resolution": "available"
        }
    });
    let res = parse_affected_output(Some(0), ok_json.to_string().as_bytes(), b"")
        .expect("affected output should parse");
    assert_eq!(
        res,
        AffectedOutcome::Selected(vec![
            "tests/a_test.rs".to_string(),
            "tests/b_test.rs".to_string()
        ])
    );

    let unavailable_json = serde_json::json!({
        "targets": ["src/lib.rs"],
        "tests": {
            "items": [],
            "truncated": false,
            "resolution": { "unavailable": { "reason": "no resolver edges" } }
        }
    });
    let res = parse_affected_output(Some(0), unavailable_json.to_string().as_bytes(), b"")
        .expect("unavailable resolution should fallback cleanly");
    assert!(matches!(res, AffectedOutcome::FallbackAll { .. }));
}

#[test]
fn speculative_merge_and_merge_tree_fallback_never_modify_caller_checkout() {
    let repo = init_test_repo();
    let root = repo.path();

    // Branch A modifies a.txt
    git(root, &["checkout", "-b", "branch-a"]);
    fs::write(root.join("a.txt"), "from a\n").unwrap();
    git(root, &["add", "a.txt"]);
    git(root, &["commit", "-m", "add a"]);

    // Branch B modifies b.txt (compatible with A)
    git(root, &["checkout", "main"]);
    git(root, &["checkout", "-b", "branch-b"]);
    fs::write(root.join("b.txt"), "from b\n").unwrap();
    git(root, &["add", "b.txt"]);
    git(root, &["commit", "-m", "add b"]);

    // Branch C conflicts with branch-a on a.txt
    git(root, &["checkout", "main"]);
    git(root, &["checkout", "-b", "branch-c"]);
    fs::write(root.join("a.txt"), "from c conflicting\n").unwrap();
    git(root, &["add", "a.txt"]);
    git(root, &["commit", "-m", "add conflicting a"]);

    // Return caller to main with a dirty untracked file to prove caller checkout stays untouched.
    git(root, &["checkout", "main"]);
    fs::write(root.join("caller_local.txt"), "keep me\n").unwrap();
    let caller_head_before = rev_parse(root, "HEAD").unwrap();

    // Fallback merge-tree plan should batch [branch-a, branch-b] together and [branch-c] separately.
    let targets = vec![
        "branch-a".to_string(),
        "branch-b".to_string(),
        "branch-c".to_string(),
    ];
    let batches = fallback_merge_tree_plan(root, "main", &targets).unwrap();
    assert_eq!(batches.len(), 2);
    assert_eq!(batches[0].targets, vec!["branch-a", "branch-b"]);
    assert_eq!(batches[1].targets, vec!["branch-c"]);

    // Speculative merge in quarantined worktree
    {
        let wt = QuarantinedWorktree::create(root, "main").unwrap();
        let merged = create_speculative_merge(
            &wt,
            "main",
            &["branch-a".to_string(), "branch-b".to_string()],
        )
        .expect("compatible branches should merge cleanly");
        assert_ne!(merged.head_sha, merged.base_sha);
        assert!(merged.changed_files.contains(&"a.txt".to_string()));
        assert!(merged.changed_files.contains(&"b.txt".to_string()));

        // Bundle creation should produce a valid git bundle header.
        let bundle = create_bundle(&wt).expect("bundle should be created");
        assert!(bundle.starts_with(b"# v2 git bundle") || bundle.starts_with(b"# v3 git bundle"));

        // Conflicting speculative merge must return Conflict and abort cleanly.
        let conflict = create_speculative_merge(
            &wt,
            "main",
            &["branch-a".to_string(), "branch-c".to_string()],
        );
        assert!(matches!(
            conflict,
            Err(SpeculativeMergeError::Conflict { .. })
        ));
    }

    // Verify caller checkout was completely untouched.
    assert_eq!(rev_parse(root, "HEAD").unwrap(), caller_head_before);
    assert_eq!(
        fs::read_to_string(root.join("caller_local.txt")).unwrap(),
        "keep me\n"
    );
    assert!(!root.join("a.txt").exists());
    assert!(!root.join("b.txt").exists());
}

#[test]
fn atomic_state_store_roundtrips_and_redacts_tokens() {
    let dir = TempDir::new().unwrap();
    let store = StateStore::new(dir.path());
    assert!(store.load().unwrap().is_none());

    let mut state = QueueState::new(
        "run-1",
        Some("owner/repo".to_string()),
        "main",
        true,
        PlanSource::Devmap,
        Some("failed with ghp_secret1234567890".to_string()),
    );
    state.phase = RunPhase::Completed;
    state.targets.push(TargetRecord {
        target: "pr-1".to_string(),
        pr_number: Some(1),
        head_sha: Some("deadbeef".to_string()),
        outcome: TargetOutcome::PassedDryRun,
        detail: Some("Authorization: Bearer my_super_secret_tok".to_string()),
        status_posted: false,
    });

    store.save_atomic(&state, &["my_super_secret_tok"]).unwrap();
    let loaded = store.load().unwrap().expect("state should load");
    assert_eq!(loaded.run_id, "run-1");
    assert!(!loaded
        .fallback_reason
        .as_deref()
        .unwrap()
        .contains("ghp_secret1234567890"));
    assert!(!loaded.targets[0]
        .detail
        .as_deref()
        .unwrap()
        .contains("my_super_secret_tok"));

    // Verify devmap spawn failure reports SpawnFailed cleanly.
    let client = DevmapClient::new("/nonexistent/devmap-binary");
    let err = client
        .merge_queue_plan(dir.path(), Some("main"), &["pr-1".to_string()])
        .expect_err("nonexistent binary should fail");
    assert!(matches!(err, DevmapError::SpawnFailed(_)));
}
