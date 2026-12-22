//! Failing-before-fix regression tests for Requirement 2 (dual-revision AST
//! attribution over `since` and `until` blobs) and Requirement 4
//! (`CompletenessSummary` & `DepthBounded`).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use dc_regress::blast::blast;
use dc_regress::{
    AffectedTestFile, BlobIdentity, CodeGraph, CompletenessState, ConeEntry, GraphSymbol,
    Unavailable, WalkCaveat, WalkCompleteness,
};

static SEQUENCE: AtomicU32 = AtomicU32::new(0);

fn temp_root(label: &str) -> PathBuf {
    let seq = SEQUENCE.fetch_add(1, Ordering::SeqCst);
    let root = std::env::temp_dir().join(format!(
        "dc-regress-dual-ast-{label}-{}-{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("src")).expect("temp root");
    root
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Ada")
        .env("GIT_AUTHOR_EMAIL", "ada@example.com")
        .env("GIT_COMMITTER_NAME", "Ada")
        .env("GIT_COMMITTER_EMAIL", "ada@example.com")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .unwrap_or_else(|e| panic!("git {args:?}: {e}"));
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_repo(label: &str) -> PathBuf {
    let root = temp_root(label);
    git(&root, &["init", "--initial-branch=main"]);
    git(&root, &["config", "user.name", "Ada"]);
    git(&root, &["config", "user.email", "ada@example.com"]);
    root
}

fn write(repo: &Path, path: &str, body: &str) {
    let full = repo.join(path);
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent).expect("parent");
    }
    std::fs::write(full, body).expect("write");
}

fn commit(repo: &Path, message: &str) -> String {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-m", message]);
    git(repo, &["rev-parse", "HEAD"])
}

fn blob_oid(repo: &Path, rev: &str, path: &str) -> BlobIdentity {
    BlobIdentity::Blob(git(repo, &["rev-parse", &format!("{rev}:{path}")]))
}

struct StubGraph {
    files: Vec<(String, BlobIdentity, Vec<GraphSymbol>)>,
    impacted: Vec<ConeEntry>,
    impact_completeness: WalkCompleteness,
}

impl CodeGraph for StubGraph {
    fn symbols_in(&self, file_path: &str) -> (Vec<GraphSymbol>, BlobIdentity) {
        for (path, basis, symbols) in &self.files {
            if path == file_path {
                return (symbols.clone(), basis.clone());
            }
        }
        (Vec::new(), BlobIdentity::Blob(String::new()))
    }

    fn cone(&self, _seed_qualified_name: &str, _depth: u32) -> (Vec<ConeEntry>, WalkCompleteness) {
        (Vec::new(), WalkCompleteness::Complete)
    }

    fn resolve_symptom(&self, _symptom: &str) -> Vec<String> {
        Vec::new()
    }

    fn impacted(&self, _seeds: &[String], _depth: u32) -> (Vec<ConeEntry>, WalkCompleteness) {
        (self.impacted.clone(), self.impact_completeness.clone())
    }

    fn affected_tests(
        &self,
        _seeds: &[String],
        _depth: u32,
    ) -> (Vec<AffectedTestFile>, WalkCompleteness) {
        (Vec::new(), WalkCompleteness::Complete)
    }
}

fn sym_for(src: &str, file: &str, qname: &str, needle: &str) -> GraphSymbol {
    let start = src.find(needle).expect("needle in src");
    let end = start + needle.len();
    GraphSymbol {
        qualified_name: qname.to_string(),
        file_path: file.to_string(),
        span_start: start,
        span_end: end,
        body_exact: None,
    }
}

#[cfg(feature = "parse")]
#[test]
fn deleted_function_is_seeded_from_since_blob() {
    let repo = init_repo("deleted-fn");
    let before = "\
pub fn keep() -> i32 {
    1
}

pub fn removed_helper() -> i32 {
    42
}
";
    let after = "\
pub fn keep() -> i32 {
    1
}
";
    write(&repo, "src/lib.rs", before);
    let c1 = commit(&repo, "initial");
    write(&repo, "src/lib.rs", after);
    let c2 = commit(&repo, "delete removed_helper");

    let graph = StubGraph {
        files: vec![(
            "src/lib.rs".to_string(),
            blob_oid(&repo, &c2, "src/lib.rs"),
            vec![sym_for(
                after,
                "src/lib.rs",
                "src/lib.rs::keep",
                "pub fn keep() -> i32 {\n    1\n}",
            )],
        )],
        impacted: Vec::new(),
        impact_completeness: WalkCompleteness::Complete,
    };

    let report = blast(&repo, &graph, &c1, &c2, 3);
    assert!(
        report
            .seeds
            .iter()
            .any(|s| s.qualified_name == "src/lib.rs::removed_helper" && s.deletion_only),
        "deleted function must be seeded from since blob; got seeds={:?}, unattributed={:?}",
        report.seeds,
        report.unattributed
    );
    assert!(
        report.complete,
        "cleanly attributed deletion must be complete; unavailable={:?}",
        report.unavailable
    );
}

#[cfg(feature = "parse")]
#[test]
fn modified_rust_attribute_and_doc_comment_map_to_ast_owner() {
    let repo = init_repo("attr-doc");
    let before = "\
/// Old doc
#[inline]
pub fn compute(x: i32) -> i32 {
    x + 1
}
";
    let after = "\
/// Updated doc
#[inline(always)]
pub fn compute(x: i32) -> i32 {
    x + 1
}
";
    write(&repo, "src/lib.rs", before);
    let c1 = commit(&repo, "initial");
    write(&repo, "src/lib.rs", after);
    let c2 = commit(&repo, "update doc and attribute");

    let graph = StubGraph {
        files: vec![(
            "src/lib.rs".to_string(),
            blob_oid(&repo, &c2, "src/lib.rs"),
            vec![sym_for(
                after,
                "src/lib.rs",
                "src/lib.rs::compute",
                "pub fn compute(x: i32) -> i32 {\n    x + 1\n}",
            )],
        )],
        impacted: Vec::new(),
        impact_completeness: WalkCompleteness::Complete,
    };

    let report = blast(&repo, &graph, &c1, &c2, 3);
    assert!(
        report
            .seeds
            .iter()
            .any(|s| s.qualified_name == "src/lib.rs::compute"),
        "attribute and doc comment edit must map to AST owner compute; seeds={:?}, unattributed={:?}",
        report.seeds,
        report.unattributed
    );
    assert!(
        report.unattributed.is_empty(),
        "attribute and doc comment mapped to owner should not remain unattributed; got {:?}",
        report.unattributed
    );
    assert!(report.complete, "unavailable={:?}", report.unavailable);
}

#[cfg(feature = "parse")]
#[test]
fn pure_preimage_comment_deletion_is_benign() {
    let repo = init_repo("del-comment");
    let before = "\
// standalone header comment
// second comment line

pub fn alpha() -> i32 {
    1
}
";
    let after = "\
pub fn alpha() -> i32 {
    1
}
";
    write(&repo, "src/lib.rs", before);
    let c1 = commit(&repo, "initial");
    write(&repo, "src/lib.rs", after);
    let c2 = commit(&repo, "delete comment");

    let graph = StubGraph {
        files: vec![(
            "src/lib.rs".to_string(),
            blob_oid(&repo, &c2, "src/lib.rs"),
            vec![sym_for(
                after,
                "src/lib.rs",
                "src/lib.rs::alpha",
                "pub fn alpha() -> i32 {\n    1\n}",
            )],
        )],
        impacted: Vec::new(),
        impact_completeness: WalkCompleteness::Complete,
    };

    let report = blast(&repo, &graph, &c1, &c2, 3);
    assert!(
        report.complete,
        "pure comment deletion verified via since AST must be benign; unavailable={:?}, unattributed={:?}",
        report.unavailable,
        report.unattributed
    );
}

#[test]
fn non_code_readme_alongside_code_edit_is_benign() {
    let repo = init_repo("readme-benign");
    let before = "pub fn alpha() -> i32 {\n    1\n}\n";
    let after = "pub fn alpha() -> i32 {\n    2\n}\n";
    write(&repo, "src/lib.rs", before);
    write(&repo, "README.md", "# Docs\nold\n");
    let c1 = commit(&repo, "initial");
    write(&repo, "src/lib.rs", after);
    write(&repo, "README.md", "# Docs\nnew\n");
    let c2 = commit(&repo, "update code and readme");

    let graph = StubGraph {
        files: vec![(
            "src/lib.rs".to_string(),
            blob_oid(&repo, &c2, "src/lib.rs"),
            vec![sym_for(
                after,
                "src/lib.rs",
                "src/lib.rs::alpha",
                "pub fn alpha() -> i32 {\n    2\n}",
            )],
        )],
        impacted: Vec::new(),
        impact_completeness: WalkCompleteness::Complete,
    };

    let report = blast(&repo, &graph, &c1, &c2, 3);
    assert!(
        report.complete,
        "non-code README.md alongside code seeds must be benign; unavailable={:?}",
        report.unavailable
    );
}

#[test]
fn budget_exhaustion_on_since_parse_fails_closed() {
    let repo = init_repo("budget-since");
    let before = "pub fn keep() -> i32 { 1 }\n\npub fn gone() -> i32 { 2 }\n";
    let after = "pub fn keep() -> i32 { 1 }\n";
    write(&repo, "src/lib.rs", before);
    let c1 = commit(&repo, "initial");
    write(&repo, "src/lib.rs", after);
    let c2 = commit(&repo, "delete gone");

    let graph = StubGraph {
        files: vec![(
            "src/lib.rs".to_string(),
            blob_oid(&repo, &c2, "src/lib.rs"),
            vec![sym_for(
                after,
                "src/lib.rs",
                "src/lib.rs::keep",
                "pub fn keep() -> i32 { 1 }",
            )],
        )],
        impacted: Vec::new(),
        impact_completeness: WalkCompleteness::Complete,
    };

    let budget = dc_regress::Budget::within(Duration::ZERO);
    let report = dc_regress::blast::blast_bounded(
        std::ffi::OsStr::new("git"),
        &repo,
        &graph,
        &c1,
        &c2,
        3,
        &budget,
    );
    assert!(!report.complete, "zero budget must fail closed");
    assert!(
        report
            .unavailable
            .iter()
            .any(|u| matches!(u, Unavailable::BudgetExhausted { .. })),
        "expected BudgetExhausted; got {:?}",
        report.unavailable
    );
    assert_eq!(
        report.completeness.overall,
        CompletenessState::Incomplete,
        "budget exhaustion must mark overall completeness Incomplete"
    );
}

#[test]
fn completeness_summary_distinguishes_complete_depth_bounded_and_incomplete() {
    let repo = init_repo("completeness-states");
    let before = "pub fn target() -> i32 {\n    1\n}\n";
    let after = "pub fn target() -> i32 {\n    2\n}\n";
    write(&repo, "src/lib.rs", before);
    let c1 = commit(&repo, "initial");
    write(&repo, "src/lib.rs", after);
    let c2 = commit(&repo, "edit target");

    let base_files = vec![(
        "src/lib.rs".to_string(),
        blob_oid(&repo, &c2, "src/lib.rs"),
        vec![sym_for(
            after,
            "src/lib.rs",
            "src/lib.rs::target",
            "pub fn target() -> i32 {\n    2\n}",
        )],
    )];

    // 1. Clean complete walk.
    let complete_graph = StubGraph {
        files: base_files.clone(),
        impacted: Vec::new(),
        impact_completeness: WalkCompleteness::Complete,
    };
    let complete_report = blast(&repo, &complete_graph, &c1, &c2, 3);
    assert!(complete_report.complete);
    assert_eq!(
        complete_report.completeness.diff_attribution,
        CompletenessState::Complete
    );
    assert_eq!(
        complete_report.completeness.impact_walk,
        CompletenessState::Complete
    );
    assert_eq!(
        complete_report.completeness.affected_tests_walk,
        CompletenessState::Complete
    );
    assert_eq!(
        complete_report.completeness.overall,
        CompletenessState::Complete
    );

    // 2. Clean depth-bounded walk: overall is DepthBounded, depth_stop caveat is visible,
    //    and legacy `complete` stays true.
    let depth_graph = StubGraph {
        files: base_files.clone(),
        impacted: Vec::new(),
        impact_completeness: WalkCompleteness::DepthBounded {
            reason: Some("stopped at depth 3".to_string()),
            caveats: vec![WalkCaveat {
                kind: "depth_stop".to_string(),
                message: "stopped at depth 3".to_string(),
                seed_count: None,
            }],
        },
    };
    let depth_report = blast(&repo, &depth_graph, &c1, &c2, 3);
    assert!(depth_report.complete);
    assert_eq!(
        depth_report.completeness.diff_attribution,
        CompletenessState::Complete
    );
    assert_eq!(
        depth_report.completeness.impact_walk,
        CompletenessState::DepthBounded
    );
    assert_eq!(
        depth_report.completeness.affected_tests_walk,
        CompletenessState::Complete
    );
    assert_eq!(
        depth_report.completeness.overall,
        CompletenessState::DepthBounded
    );
    assert!(
        depth_report
            .walk_caveats
            .iter()
            .any(|c| c.kind == "depth_stop"),
        "depth_stop caveat must remain visible: {:?}",
        depth_report.walk_caveats
    );

    // 3. Hard walk cap / call-blind / parse failure: overall is Incomplete and `complete == false`.
    let cap_graph = StubGraph {
        files: base_files,
        impacted: Vec::new(),
        impact_completeness: WalkCompleteness::Incomplete {
            reason: Some("walk hit 5000 node cap".to_string()),
        },
    };
    let cap_report = blast(&repo, &cap_graph, &c1, &c2, 3);
    assert!(!cap_report.complete);
    assert_eq!(
        cap_report.completeness.diff_attribution,
        CompletenessState::Complete
    );
    assert_eq!(
        cap_report.completeness.impact_walk,
        CompletenessState::Incomplete
    );
    assert_eq!(
        cap_report.completeness.overall,
        CompletenessState::Incomplete
    );
}
