//! Integration tests for chunked per-file diff streaming, `ChangeCoverage`,
//! and opt-in merge commit parent basis in `dc-regress`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use dc_regress::blast::{blast_commit, BlastReport};
use dc_regress::change::{
    changes_between, changes_for_commit_with_parent, ChangeRefusal, ChangeStatus,
};
use dc_regress::{
    blast, AffectedTestFile, BlobIdentity, CodeGraph, ConeEntry, GraphSymbol, WalkCompleteness,
};

fn temp_repo(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "dc-regress-chunked-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    git(&dir, &["init", "--initial-branch=main"]);
    git(&dir, &["config", "user.name", "Tester"]);
    git(&dir, &["config", "user.email", "tester@example.com"]);
    dir
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct ExactGraph {
    blobs: BTreeMap<String, (Vec<GraphSymbol>, BlobIdentity)>,
}

impl CodeGraph for ExactGraph {
    fn resolve_symptom(&self, _symptom: &str) -> Vec<String> {
        Vec::new()
    }

    fn symbols_in(&self, path: &str) -> (Vec<GraphSymbol>, BlobIdentity) {
        self.blobs
            .get(path)
            .cloned()
            .unwrap_or_else(|| (Vec::new(), BlobIdentity::Unknown))
    }

    fn cone(&self, _symbol: &str, _depth: u32) -> (Vec<ConeEntry>, WalkCompleteness) {
        (Vec::new(), WalkCompleteness::Complete)
    }

    fn impacted(&self, _seeds: &[String], _depth: u32) -> (Vec<ConeEntry>, WalkCompleteness) {
        (Vec::new(), WalkCompleteness::Complete)
    }

    fn affected_tests(
        &self,
        _seeds: &[String],
        _depth: u32,
    ) -> (Vec<AffectedTestFile>, WalkCompleteness) {
        (Vec::new(), WalkCompleteness::Complete)
    }
}

/// Acceptance criterion: `dc-regress` produces a complete `BlastReport` on a
/// 10 MiB, 1,500-file commit range without returning `ChangeRefusal::DiffTooLarge`.
#[test]
fn ten_mib_1500_file_range_produces_complete_blast_report() {
    let dir = temp_repo("10mib-1500");
    std::fs::write(dir.join("README.md"), "base\n").unwrap();
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-m", "base", "--no-gpg-sign"]);
    let base = git(&dir, &["rev-parse", "HEAD"]);

    // 1,500 files x ~7 KiB each = ~10.5 MiB total diff (far past 4 MiB cap
    // and past the old 1,000-file MAX_CHANGED_FILES truncation limit).
    let payload_line = "    let _ = \"abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789\";\n";
    let mut body = String::from("pub fn f() {\n");
    for _ in 0..85 {
        body.push_str(payload_line);
    }
    body.push_str("}\n");
    assert!(body.len() > 7_000);

    let mut graph_blobs = BTreeMap::new();
    let src_dir = dir.join("src");
    std::fs::create_dir_all(&src_dir).unwrap();
    for i in 0..1_500usize {
        let rel = format!("src/f{i:04}.rs");
        std::fs::write(dir.join(&rel), &body).unwrap();
    }
    git(&dir, &["add", "-A"]);
    git(
        &dir,
        &["commit", "-m", "large multi-file change", "--no-gpg-sign"],
    );
    let head = git(&dir, &["rev-parse", "HEAD"]);

    // Resolve the single shared blob OID once (all 1,500 files have identical bytes).
    let blob_oid = git(&dir, &["rev-parse", &format!("{head}:src/f0000.rs")]);
    for i in 0..1_500usize {
        let rel = format!("src/f{i:04}.rs");
        graph_blobs.insert(
            rel.clone(),
            (
                vec![GraphSymbol {
                    qualified_name: format!("mod_{i}::f"),
                    file_path: rel.clone(),
                    span_start: 0,
                    span_end: body.len(),
                    body_exact: None,
                }],
                BlobIdentity::Blob(blob_oid.clone()),
            ),
        );
    }
    let graph = ExactGraph { blobs: graph_blobs };

    let change = changes_between(&dir, &base, &head).expect("chunked streaming must succeed");
    assert!(!change.capped);
    assert_eq!(change.files.len(), 1_500);
    assert_eq!(change.coverage.total_files, 1_500);
    assert_eq!(change.coverage.analyzed_files, 1_500);
    assert_eq!(change.coverage.skipped_files, 0);

    let report: BlastReport = blast(&dir, &graph, &base, &head, 1);
    assert_eq!(report.coverage.total_files, 1_500);
    assert_eq!(report.coverage.analyzed_files, 1_500);
    assert_eq!(report.coverage.skipped_files, 0);
    assert_eq!(report.changed_files.len(), 1_500);
    assert!(
        report.unattributed.is_empty(),
        "every changed line is inside a symbol: {:?}",
        &report.unattributed[..report.unattributed.len().min(3)]
    );
    // Note: 1,500 touched symbols > MAX_SEED_SYMBOLS (256), so SeedsCapped is
    // expected when every file has a symbol, while ChangedFilesCapped and
    // DiffTooLarge must NOT appear.
    assert!(
        !report.unavailable.iter().any(|u| matches!(
            u,
            dc_regress::Unavailable::ChangeUnreadable { .. }
                | dc_regress::Unavailable::ChangedFilesCapped { .. }
                | dc_regress::Unavailable::OwnersUnavailable { .. }
        )),
        "no diff/file-cap/owner degradation expected: {:?}",
        report.unavailable
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// When a single file's diff exceeds DIFF_OUTPUT_CAP (4 MiB), the remaining
/// files are still analyzed, skipped_files == 1, and complete == false.
#[test]
fn single_oversized_file_marks_incomplete_while_analyzing_other_files() {
    let dir = temp_repo("oversized-single");
    std::fs::write(dir.join("small.rs"), "pub fn ok() {}\n").unwrap();
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-m", "base", "--no-gpg-sign"]);
    let base = git(&dir, &["rev-parse", "HEAD"]);

    let small_new = "pub fn ok() {\n    let x = 1;\n}\n";
    std::fs::write(dir.join("small.rs"), small_new).unwrap();
    // > 4.5 MiB single file
    let huge_line = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n";
    let huge = huge_line.repeat(75_000);
    assert!(huge.len() > dc_regress::change::DIFF_OUTPUT_CAP);
    std::fs::write(dir.join("huge.txt"), &huge).unwrap();
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-m", "add huge", "--no-gpg-sign"]);
    let head = git(&dir, &["rev-parse", "HEAD"]);

    let change = changes_between(&dir, &base, &head).expect("must not refuse whole change");
    assert!(change.capped);
    assert_eq!(change.coverage.total_files, 2);
    assert_eq!(change.coverage.analyzed_files, 1);
    assert_eq!(change.coverage.skipped_files, 1);

    let small = change.files.iter().find(|f| f.path == "small.rs").unwrap();
    assert_eq!(small.status, ChangeStatus::Modified);
    assert!(!small.ranges.is_empty());

    let partial = change
        .partial_coverage
        .as_ref()
        .expect("partial_coverage must record oversized file");
    assert_eq!(partial.excluded_paths, vec!["huge.txt"]);

    let blob_oid = git(&dir, &["rev-parse", &format!("{head}:small.rs")]);
    let mut blobs = BTreeMap::new();
    blobs.insert(
        "small.rs".to_string(),
        (
            vec![GraphSymbol {
                qualified_name: "small::ok".to_string(),
                file_path: "small.rs".to_string(),
                span_start: 0,
                span_end: small_new.len(),
                body_exact: None,
            }],
            BlobIdentity::Blob(blob_oid),
        ),
    );
    let graph = ExactGraph { blobs };
    let report = blast(&dir, &graph, &base, &head, 1);
    assert!(
        !report.complete,
        "skipped file must keep report fail-closed"
    );
    assert_eq!(report.seeds.len(), 1);
    assert_eq!(report.coverage.skipped_files, 1);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Acceptance criterion: `dc-regress` rejects merge commits by default and
/// produces an attributed report tagged with `merge_parent_basis` when an
/// explicit parent index is supplied.
#[test]
fn merge_commit_refused_by_default_and_attributed_with_parent_basis() {
    let dir = temp_repo("merge-basis");
    std::fs::write(dir.join("a.rs"), "pub fn a() {}\n").unwrap();
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-m", "base", "--no-gpg-sign"]);

    git(&dir, &["checkout", "-b", "feature"]);
    let feat_content = "pub fn b() {\n    let y = 2;\n}\n";
    std::fs::write(dir.join("b.rs"), feat_content).unwrap();
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-m", "feature", "--no-gpg-sign"]);

    git(&dir, &["checkout", "main"]);
    std::fs::write(dir.join("c.rs"), "pub fn c() {}\n").unwrap();
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-m", "main-advance", "--no-gpg-sign"]);
    let first_parent = git(&dir, &["rev-parse", "HEAD"]);

    git(
        &dir,
        &[
            "merge",
            "--no-ff",
            "feature",
            "-m",
            "merge feature",
            "--no-gpg-sign",
        ],
    );
    let merge_oid = git(&dir, &["rev-parse", "HEAD"]);

    // Default: refused with ChangeRefusal::MergeCommit.
    let err = changes_for_commit_with_parent(&dir, &merge_oid, None)
        .expect_err("merge must be refused by default");
    assert!(matches!(
        err,
        ChangeRefusal::MergeCommit { ref commit, parents: 2 } if commit == &merge_oid
    ));

    // Explicit first-parent basis: succeeds and tags merge_parent_basis.
    let set = changes_for_commit_with_parent(&dir, &merge_oid, Some(1))
        .expect("explicit parent 1 succeeds");
    let basis = set
        .merge_parent_basis
        .as_ref()
        .expect("merge_parent_basis present");
    assert_eq!(basis.commit, merge_oid);
    assert_eq!(basis.parent_index, 1);
    assert_eq!(basis.parent_oid, first_parent);
    assert_eq!(basis.total_parents, 2);
    assert_eq!(set.files.len(), 1);
    assert_eq!(set.files[0].path, "b.rs");

    // Blast report carries merge_parent_basis and completes cleanly.
    let blob_oid = git(&dir, &["rev-parse", &format!("{merge_oid}:b.rs")]);
    let mut blobs = BTreeMap::new();
    blobs.insert(
        "b.rs".to_string(),
        (
            vec![GraphSymbol {
                qualified_name: "b::b".to_string(),
                file_path: "b.rs".to_string(),
                span_start: 0,
                span_end: feat_content.len(),
                body_exact: None,
            }],
            BlobIdentity::Blob(blob_oid),
        ),
    );
    let graph = ExactGraph { blobs };

    let refused = blast_commit(&dir, &graph, &merge_oid, None, 1);
    assert!(!refused.complete);
    assert!(refused.merge_parent_basis.is_none());

    let report = blast_commit(&dir, &graph, &merge_oid, Some(1), 1);
    assert!(report.complete, "unavailable: {:?}", report.unavailable);
    assert_eq!(report.seeds.len(), 1);
    assert_eq!(report.merge_parent_basis, set.merge_parent_basis);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Filenames starting with `-` or containing globs in a multi-batch diff must
/// be read safely as literal paths.
#[test]
fn hostile_filenames_in_batched_diff_are_read_literally() {
    let dir = temp_repo("hostile-batch");
    std::fs::write(dir.join("base.txt"), "base\n").unwrap();
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-m", "base", "--no-gpg-sign"]);
    let base = git(&dir, &["rev-parse", "HEAD"]);

    // Exceed DIFF_BATCH_SIZE (64) to force the batched pathspec streaming path.
    for i in 0..70usize {
        std::fs::write(
            dir.join(format!("file_{i:02}.rs")),
            format!("fn f{i}() {{}}\n"),
        )
        .unwrap();
    }
    std::fs::write(dir.join("--ext-diff.rs"), "fn dash() {}\n").unwrap();
    std::fs::write(dir.join("glob_[a]*.rs"), "fn glob() {}\n").unwrap();
    git(&dir, &["add", "-A"]);
    git(
        &dir,
        &["commit", "-m", "batch with hostile names", "--no-gpg-sign"],
    );
    let head = git(&dir, &["rev-parse", "HEAD"]);

    let change = changes_between(&dir, &base, &head).expect("batched read succeeds");
    assert_eq!(change.coverage.total_files, 72);
    assert_eq!(change.coverage.analyzed_files, 72);
    assert_eq!(change.coverage.skipped_files, 0);
    assert!(change.files.iter().any(|f| f.path == "--ext-diff.rs"));
    assert!(change.files.iter().any(|f| f.path == "glob_[a]*.rs"));

    let _ = std::fs::remove_dir_all(&dir);
}
