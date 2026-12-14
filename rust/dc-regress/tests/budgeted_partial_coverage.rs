//! Integration tests for risk-prioritized budgeted scans and opt-in
//! first-parent merge summary mode in `dc-regress`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use dc_regress::blast::{blast_change_with_program, blast_commit_with_options, AffectedTestFile};
use dc_regress::change::{
    changes_between, changes_between_paged, changes_for_commit, ChangePage, ChangeRefusal,
    MergeMode,
};
use dc_regress::{
    blast, BlobIdentity, CodeGraph, ConeEntry, GraphSymbol, Unavailable, WalkCompleteness,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("dc_regress_{prefix}_{}_{}", std::process::id(), id));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(repo)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct SimpleGraph {
    symbols: HashMap<String, (Vec<GraphSymbol>, BlobIdentity)>,
    impacted: Vec<ConeEntry>,
    tests: Vec<AffectedTestFile>,
}

impl CodeGraph for SimpleGraph {
    fn symbols_in(&self, file: &str) -> (Vec<GraphSymbol>, BlobIdentity) {
        self.symbols
            .get(file)
            .cloned()
            .unwrap_or_else(|| (Vec::new(), BlobIdentity::Unknown))
    }

    fn cone(&self, _symbol: &str, _depth: u32) -> (Vec<ConeEntry>, WalkCompleteness) {
        (Vec::new(), WalkCompleteness::Complete)
    }

    fn impacted(&self, seeds: &[String], _depth: u32) -> (Vec<ConeEntry>, WalkCompleteness) {
        if seeds.is_empty() {
            (Vec::new(), WalkCompleteness::Complete)
        } else {
            (self.impacted.clone(), WalkCompleteness::Complete)
        }
    }

    fn affected_tests(
        &self,
        seeds: &[String],
        _depth: u32,
    ) -> (Vec<AffectedTestFile>, WalkCompleteness) {
        if seeds.is_empty() {
            (Vec::new(), WalkCompleteness::Complete)
        } else {
            (self.tests.clone(), WalkCompleteness::Complete)
        }
    }

    fn resolve_symptom(&self, _symptom: &str) -> Vec<String> {
        Vec::new()
    }
}

#[test]
fn oversized_diff_prioritizes_source_and_reports_partial_coverage() {
    let dir = TempDir::new("oversized");
    let repo = dir.path();
    git(repo, &["init", "-b", "main"]);

    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir_all(repo.join("fixtures")).unwrap();
    std::fs::create_dir_all(repo.join(".github/workflows")).unwrap();

    std::fs::write(
        repo.join("src/lib.rs"),
        "pub fn core() -> i32 {\n    1\n}\n",
    )
    .unwrap();
    std::fs::write(repo.join(".github/workflows/ci.yml"), "name: ci\n").unwrap();
    std::fs::write(repo.join("fixtures/huge.json"), "{}\n").unwrap();
    git(repo, &["add", "."]);
    git(repo, &["commit", "-m", "base"]);
    let base = git(repo, &["rev-parse", "HEAD"]);

    // Modify source + workflow + write a ~10 MiB fixture file (well over 4 MiB DIFF_OUTPUT_CAP).
    let updated_src = "pub fn core() -> i32 {\n    42\n}\n";
    std::fs::write(repo.join("src/lib.rs"), updated_src).unwrap();
    std::fs::write(
        repo.join(".github/workflows/ci.yml"),
        "name: ci\non: push\n",
    )
    .unwrap();
    let line = "x".repeat(1000) + "\n";
    let huge = line.repeat(10_500); // ~10.5 MiB
    std::fs::write(repo.join("fixtures/huge.json"), &huge).unwrap();

    git(repo, &["add", "."]);
    git(repo, &["commit", "-m", "huge fixture plus source"]);
    let head = git(repo, &["rev-parse", "HEAD"]);

    // 1. Streaming changes_between handles the 10.5 MiB diff without dropping any file.
    let full = changes_between(repo, &base, &head).expect("streaming change set");
    assert_eq!(full.files.len(), 3);
    assert!(full.partial_coverage.is_none());

    // 2. When capped by file limit (page limit 2), priority files are kept and
    // fixtures/huge.json is excluded in PartialCoverage.
    let change = changes_between_paged(
        repo,
        &base,
        &head,
        ChangePage {
            offset: 0,
            limit: 2,
        },
    )
    .expect("paged change set");
    let included_paths: Vec<&str> = change.files.iter().map(|f| f.path.as_str()).collect();
    assert!(
        included_paths.contains(&".github/workflows/ci.yml"),
        "workflow should be prioritized: {included_paths:?}"
    );
    assert!(
        included_paths.contains(&"src/lib.rs"),
        "source file should be prioritized: {included_paths:?}"
    );
    assert!(
        !included_paths.contains(&"fixtures/huge.json"),
        "10 MiB fixture should be excluded: {included_paths:?}"
    );

    let partial = change
        .partial_coverage
        .as_ref()
        .expect("partial_coverage must be present");
    assert_eq!(partial.total_files, 3);
    assert_eq!(partial.included_files, 2);
    assert_eq!(partial.excluded_paths, vec!["fixtures/huge.json"]);

    // 3. blast_change_with_program produces prioritized blast findings with
    // complete == false and Unavailable::PartialCoverage.
    let blob_oid = git(repo, &["rev-parse", &format!("{head}:src/lib.rs")]);
    let mut symbols = HashMap::new();
    symbols.insert(
        "src/lib.rs".to_string(),
        (
            vec![GraphSymbol {
                qualified_name: "crate::core".to_string(),
                file_path: "src/lib.rs".to_string(),
                span_start: 0,
                span_end: updated_src.len(),
                body_exact: None,
            }],
            BlobIdentity::Blob(blob_oid),
        ),
    );
    let graph = SimpleGraph {
        symbols,
        impacted: vec![ConeEntry {
            qualified_name: "crate::caller".to_string(),
            file_path: "src/caller.rs".to_string(),
            distance: 1,
        }],
        tests: vec![AffectedTestFile {
            path: "tests/core_test.rs".to_string(),
            distance: 1,
        }],
    };

    let full_report = blast(repo, &graph, &base, &head, 2);
    assert_eq!(full_report.seeds.len(), 1);
    assert_eq!(full_report.seeds[0].qualified_name, "crate::core");

    let report = blast_change_with_program(
        std::ffi::OsStr::new("git"),
        repo,
        &graph,
        &change,
        &format!("{base}..{head}"),
        &head,
        2,
    );
    assert!(
        !report.complete,
        "partial blast report must never be complete"
    );
    assert_eq!(report.seeds.len(), 1);
    assert_eq!(report.seeds[0].qualified_name, "crate::core");
    assert_eq!(report.impacted.len(), 1);
    assert_eq!(report.impacted[0].qualified_name, "crate::caller");
    assert!(
        report.unavailable.iter().any(|u| matches!(
            u,
            Unavailable::PartialCoverage {
                total_files: 3,
                included_files: 2,
                excluded_paths,
            } if excluded_paths == &vec!["fixtures/huge.json".to_string()]
        )),
        "expected Unavailable::PartialCoverage, got {:?}",
        report.unavailable
    );
}

#[test]
fn merge_commit_refuses_by_default_and_marks_incomplete_in_first_parent_summary() {
    let dir = TempDir::new("merge");
    let repo = dir.path();
    git(repo, &["init", "-b", "main"]);

    std::fs::write(repo.join("a.rs"), "fn a() {}\n").unwrap();
    git(repo, &["add", "."]);
    git(repo, &["commit", "-m", "base"]);

    git(repo, &["checkout", "-b", "feature"]);
    std::fs::write(repo.join("b.rs"), "fn b() {}\n").unwrap();
    git(repo, &["add", "."]);
    git(repo, &["commit", "-m", "feature commit"]);

    git(repo, &["checkout", "main"]);
    std::fs::write(repo.join("c.rs"), "fn c() {}\n").unwrap();
    git(repo, &["add", "."]);
    git(repo, &["commit", "-m", "main commit"]);

    git(
        repo,
        &["merge", "--no-ff", "feature", "-m", "merge feature"],
    );
    let merge_oid = git(repo, &["rev-parse", "HEAD"]);

    // Default MergeMode::Refuse refuses merge commits.
    let refused = changes_for_commit(repo, &merge_oid, MergeMode::Refuse)
        .expect_err("merge must be refused by default");
    assert!(matches!(
        refused,
        ChangeRefusal::MergeCommit { parents: 2, .. }
    ));

    // Opt-in MergeMode::FirstParentSummary succeeds and always marks partial_coverage.
    let summary = changes_for_commit(repo, &merge_oid, MergeMode::FirstParentSummary)
        .expect("first-parent summary should succeed");
    assert_eq!(summary.files.len(), 1);
    assert_eq!(summary.files[0].path, "b.rs");
    assert!(
        summary.partial_coverage.is_some(),
        "first-parent merge summary must always set partial_coverage"
    );

    let graph = SimpleGraph {
        symbols: HashMap::new(),
        impacted: Vec::new(),
        tests: Vec::new(),
    };
    let report =
        blast_commit_with_options(repo, &graph, &merge_oid, 2, MergeMode::FirstParentSummary);
    assert!(
        !report.complete,
        "first-parent merge blast report must always be incomplete"
    );
    assert!(report
        .unavailable
        .iter()
        .any(|u| matches!(u, Unavailable::PartialCoverage { .. })));
}
