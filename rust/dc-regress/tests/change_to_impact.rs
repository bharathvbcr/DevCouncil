//! The forward direction against a real repository: a change goes in, the
//! symbols/files/modules/tests it affects come out.
//!
//! The library's unit tests drive the parts. What this drives is the join —
//! that a line number out of `git diff` and a byte offset out of the graph
//! describe the same place in the same bytes, and that everything which cannot
//! be placed says so instead of vanishing.
//!
//! Every test here begins by asking what the *pre-change* behaviour is, and
//! most of them assert a property that a plausible-looking implementation gets
//! wrong: that a changed import is reported rather than dropped, that a pure
//! deletion seeds the function it was deleted from, that spans from another
//! revision are refused rather than clamped.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use dc_regress::blast::{blast_change_with_program, UnattributedReason};
use dc_regress::change::{ChangeSet, ChangeStatus, ChangedRange, FileChange};
use dc_regress::{
    AffectedTestFile, BlobIdentity, CodeGraph, ConeEntry, GraphSymbol, WalkCompleteness,
};

static SEQUENCE: AtomicU32 = AtomicU32::new(0);

/// A unique root per test.
///
/// Both the pid and a process-wide counter, because `cargo test` runs these on
/// several threads of one process and a pid-only name collides between them.
fn temp_root(label: &str) -> PathBuf {
    let seq = SEQUENCE.fetch_add(1, Ordering::SeqCst);
    let root = std::env::temp_dir().join(format!(
        "dc-regress-blast-{label}-{}-{seq}",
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
    git(repo, &["commit", "-m", message, "--no-gpg-sign"]);
    git(repo, &["rev-parse", "HEAD"])
}

fn blob_of(repo: &Path, rev: &str, path: &str) -> BlobIdentity {
    BlobIdentity::Blob(git(repo, &["rev-parse", &format!("{rev}:{path}")]))
}

/// A graph built by hand, so the analysis can be driven over shapes without
/// standing up an index.
///
/// Deliberately does **not** hold a node for the file itself. The real adapter
/// filters those out and the trait requires it; a fake that included one would
/// make every test here pass for the wrong reason, because a whole-file span
/// contains every line of every change.
#[derive(Default)]
struct FakeGraph {
    symbols: Vec<GraphSymbol>,
    basis: Option<BlobIdentity>,
    inbound: Vec<ConeEntry>,
    inbound_incomplete: bool,
    tests: Vec<AffectedTestFile>,
    /// Recorded so a test can assert which seeds the walk was actually given.
    seen_seeds: std::cell::RefCell<Vec<String>>,
}

impl CodeGraph for FakeGraph {
    fn symbols_in(&self, file: &str) -> (Vec<GraphSymbol>, BlobIdentity) {
        (
            self.symbols
                .iter()
                .filter(|s| s.file_path == file)
                .cloned()
                .collect(),
            self.basis.clone().unwrap_or(BlobIdentity::Unknown),
        )
    }
    fn cone(&self, _symbol: &str, _depth: u32) -> (Vec<ConeEntry>, WalkCompleteness) {
        (Vec::new(), WalkCompleteness::Complete)
    }
    fn impacted(&self, seeds: &[String], _depth: u32) -> (Vec<ConeEntry>, WalkCompleteness) {
        self.seen_seeds.borrow_mut().extend(seeds.iter().cloned());
        let completeness = if self.inbound_incomplete {
            WalkCompleteness::incomplete("inbound walk stopped by test cap")
        } else {
            WalkCompleteness::Complete
        };
        (self.inbound.clone(), completeness)
    }
    fn affected_tests(
        &self,
        _seeds: &[String],
        _depth: u32,
    ) -> (Vec<AffectedTestFile>, WalkCompleteness) {
        (self.tests.clone(), WalkCompleteness::Complete)
    }
    fn resolve_symptom(&self, _symptom: &str) -> Vec<String> {
        Vec::new()
    }
}

fn change_of(path: &str, ranges: &[(u32, u32)]) -> ChangeSet {
    ChangeSet {
        files: vec![FileChange {
            path: path.to_string(),
            renamed_from: None,
            status: ChangeStatus::Modified,
            ranges: ranges
                .iter()
                .map(|(start, end)| ChangedRange {
                    start_line: *start,
                    end_line: *end,
                    deletion_only: false,
                })
                .collect(),
        }],
        capped: false,
        partial_coverage: None,
    }
}

/// Two functions with a `use` line above them, so there are lines that belong
/// to a symbol and lines that belong to no symbol.
const SOURCE: &str = "use std::fmt;\n\
                      \n\
                      pub fn helper() -> u32 {\n\
                      \x20   1\n\
                      }\n\
                      \n\
                      pub fn other() -> u32 {\n\
                      \x20   2\n\
                      }\n";

fn spans_for(source: &str) -> Vec<GraphSymbol> {
    let helper_start = source.find("pub fn helper").expect("helper");
    let helper_end = source[helper_start..].find("}\n").expect("close") + helper_start + 1;
    let other_start = source.find("pub fn other").expect("other");
    vec![
        GraphSymbol {
            qualified_name: "src/lib.rs::helper".into(),
            file_path: "src/lib.rs".into(),
            span_start: helper_start,
            span_end: helper_end,
            body_exact: None,
        },
        GraphSymbol {
            qualified_name: "src/lib.rs::other".into(),
            file_path: "src/lib.rs".into(),
            span_start: other_start,
            span_end: source.len(),
            body_exact: None,
        },
    ]
}

fn fixture(label: &str) -> (PathBuf, String, FakeGraph) {
    let repo = init_repo(label);
    write(&repo, "src/lib.rs", SOURCE);
    let head = commit(&repo, "base");
    let graph = FakeGraph {
        symbols: spans_for(SOURCE),
        basis: Some(blob_of(&repo, &head, "src/lib.rs")),
        ..Default::default()
    };
    (repo, head, graph)
}

fn run(repo: &Path, graph: &FakeGraph, change: &ChangeSet, head: &str) -> dc_regress::BlastReport {
    blast_change_with_program(
        std::ffi::OsStr::new("git"),
        repo,
        graph,
        change,
        "test",
        head,
        3,
    )
}

#[test]
fn a_line_inside_a_function_seeds_that_function() {
    let (repo, head, graph) = fixture("inside");
    // Line 4 is `    1` — inside `helper`.
    let report = run(&repo, &graph, &change_of("src/lib.rs", &[(4, 4)]), &head);
    assert_eq!(report.seeds.len(), 1, "{report:#?}");
    assert_eq!(report.seeds[0].qualified_name, "src/lib.rs::helper");
    assert_eq!(report.seeds[0].changed_lines, 1);
    assert!(
        report.unattributed.is_empty(),
        "a line inside a symbol is placed, not reported as unplaceable"
    );
    assert!(report.complete);
}

/// The property the whole forward direction is built around. A changed import
/// belongs to no symbol, so a seed-based walk has nothing to start from — and
/// the one thing the report must not do is present that as "affects nothing".
#[test]
fn a_changed_import_is_reported_rather_than_dropped() {
    let (repo, head, graph) = fixture("import");
    // Line 1 is `use std::fmt;` — module-level.
    let report = run(&repo, &graph, &change_of("src/lib.rs", &[(1, 1)]), &head);

    assert!(report.seeds.is_empty(), "no symbol spans line 1");
    assert_eq!(report.unattributed.len(), 1, "{report:#?}");
    assert_eq!(report.unattributed[0].start_line, 1);
    assert!(matches!(
        report.unattributed[0].reason,
        UnattributedReason::OutsideEverySymbol { .. }
    ));
    assert!(
        !report.complete,
        "a change whose lines could not be placed must never read as a complete \
         answer — that is how a changed module constant comes to report an empty \
         blast radius"
    );
    assert!(
        report
            .unavailable
            .iter()
            .any(|u| matches!(u, dc_regress::Unavailable::ChangeUnattributed { .. })),
        "the ledger names the reason: {:#?}",
        report.unavailable
    );
}

/// A top-level constant sits outside every function the same way an import
/// does. Changing only that line must produce `unattributed` and `complete:
/// false` — never an empty complete blast that reads as "affects nothing".
#[test]
fn a_changed_top_level_constant_is_unattributed_and_incomplete() {
    const WITH_CONSTANT: &str = "const LIMIT: u32 = 10;\n\
                                 \n\
                                 pub fn helper() -> u32 {\n\
                                 \x20   LIMIT\n\
                                 }\n";
    let repo = init_repo("constant");
    write(&repo, "src/lib.rs", WITH_CONSTANT);
    let head = commit(&repo, "base");
    let helper_start = WITH_CONSTANT.find("pub fn helper").expect("helper");
    let graph = FakeGraph {
        symbols: vec![GraphSymbol {
            qualified_name: "src/lib.rs::helper".into(),
            file_path: "src/lib.rs".into(),
            span_start: helper_start,
            span_end: WITH_CONSTANT.len(),
            body_exact: None,
        }],
        basis: Some(blob_of(&repo, &head, "src/lib.rs")),
        ..Default::default()
    };
    let report = run(&repo, &graph, &change_of("src/lib.rs", &[(1, 1)]), &head);
    assert!(report.seeds.is_empty(), "no function spans the constant");
    assert_eq!(report.unattributed.len(), 1, "{report:#?}");
    assert!(matches!(
        report.unattributed[0].reason,
        UnattributedReason::OutsideEverySymbol { .. }
    ));
    assert!(
        !report.complete,
        "a constant-only change must never read as a complete empty blast"
    );
}

/// Diagnosis, not attribution. The nearest symbol is named so a reader can see
/// at a glance that the range is a doc comment — but it must not become a
/// seed, because a top-level constant sits in exactly the same position.
#[test]
fn an_unplaced_range_names_its_nearest_symbol_without_seeding_it() {
    let (repo, head, graph) = fixture("nearest");
    let report = run(&repo, &graph, &change_of("src/lib.rs", &[(1, 1)]), &head);
    let UnattributedReason::OutsideEverySymbol {
        ref nearest_symbol, ..
    } = report.unattributed[0].reason
    else {
        panic!("expected an unplaced range: {report:#?}");
    };
    assert_eq!(nearest_symbol.as_deref(), Some("src/lib.rs::helper"));
    assert!(
        report.seeds.is_empty(),
        "naming the nearest symbol must not promote it to a seed"
    );
    assert!(
        graph.seen_seeds.borrow().is_empty(),
        "and the walk must never be handed it"
    );
}

/// A hunk that removed lines and added none has a post-image count of zero.
/// Read literally it touches nothing and the change disappears; it must seed
/// the function the code was removed from.
///
/// The generation still contains that symbol. Reporting it as unaffected —
/// empty seeds, or a complete answer that names nothing — is the lie this
/// pins: the index still knows the span, so the deletion is a seed.
#[test]
fn a_pure_deletion_seeds_the_function_it_was_removed_from() {
    let (repo, head, graph) = fixture("deletion");
    // `@@ -4,2 +3,0 @@` — lines removed from after post-image line 3, which is
    // `pub fn helper() {`.
    let change = ChangeSet {
        files: vec![FileChange {
            path: "src/lib.rs".into(),
            renamed_from: None,
            status: ChangeStatus::Modified,
            ranges: vec![ChangedRange {
                start_line: 3,
                end_line: 4,
                deletion_only: true,
            }],
        }],
        capped: false,
        partial_coverage: None,
    };
    let report = run(&repo, &graph, &change, &head);
    assert_eq!(report.seeds.len(), 1, "{report:#?}");
    assert_eq!(report.seeds[0].qualified_name, "src/lib.rs::helper");
    assert!(
        report.seeds[0].deletion_only,
        "the report must say the evidence is what is no longer there, or a reader \
         looking at the post-image will find nothing and conclude the tool is wrong"
    );
    assert!(
        report
            .seeds
            .iter()
            .any(|seed| seed.qualified_name == "src/lib.rs::helper"),
        "a deleted symbol the current generation still contains must be a seed, \
         never read as unaffected: {report:#?}"
    );
}

/// The defect the basis check exists for. Spans taken against one revision and
/// content from another produce plausible, ordered, wrong line numbers — and
/// every symbol placed through them is wrong with no signal.
#[test]
fn spans_from_another_revision_refuse_rather_than_place_lines_wrongly() {
    let (repo, head, _) = fixture("basis");
    let graph = FakeGraph {
        symbols: spans_for(SOURCE),
        basis: Some(BlobIdentity::Blob(
            "0000000000000000000000000000000000000000".into(),
        )),
        ..Default::default()
    };
    let report = run(&repo, &graph, &change_of("src/lib.rs", &[(4, 4)]), &head);
    assert!(
        report.seeds.is_empty(),
        "nothing may be placed: {report:#?}"
    );
    assert!(matches!(
        report.unattributed[0].reason,
        UnattributedReason::BasisMismatch { .. }
    ));
    assert!(!report.complete);
}

#[test]
fn an_unrecorded_basis_is_refused_like_a_mismatched_one() {
    let (repo, head, _) = fixture("unknown-basis");
    let graph = FakeGraph {
        symbols: spans_for(SOURCE),
        basis: Some(BlobIdentity::Unknown),
        ..Default::default()
    };
    let report = run(&repo, &graph, &change_of("src/lib.rs", &[(4, 4)]), &head);
    assert!(matches!(
        report.unattributed[0].reason,
        UnattributedReason::BasisMismatch { .. }
    ));
}

/// A file the graph knows nothing about — a language the index does not parse,
/// a docs file, a lockfile. It contributes no seeds, and saying so is the
/// difference between "nothing depends on this" and "I did not look".
#[test]
fn a_file_with_no_indexed_symbols_is_named_not_omitted() {
    let (repo, head, graph) = fixture("unindexed");
    let report = run(&repo, &graph, &change_of("README.md", &[(1, 10)]), &head);
    assert!(report.seeds.is_empty());
    assert_eq!(
        report.unattributed[0].reason,
        UnattributedReason::FileNotIndexed
    );
    assert!(!report.complete);
    assert!(
        report.files.iter().any(|f| f.path == "README.md"),
        "the changed file is still in the affected-file list: {:#?}",
        report.files
    );
}

/// Multi-byte content is where line arithmetic done on bytes-as-characters
/// breaks. The span must still land on the line the brace is actually on.
#[test]
fn multibyte_content_does_not_shift_which_symbol_a_line_lands_in() {
    let repo = init_repo("multibyte");
    let source = "use std::fmt;\n\
                  \n\
                  pub fn helper() -> u32 {\n\
                  \x20   // 🎉🎉🎉 three four-byte characters\n\
                  \x20   1\n\
                  }\n";
    write(&repo, "src/lib.rs", source);
    let head = commit(&repo, "base");
    let helper_start = source.find("pub fn helper").expect("helper");
    let graph = FakeGraph {
        symbols: vec![GraphSymbol {
            qualified_name: "src/lib.rs::helper".into(),
            file_path: "src/lib.rs".into(),
            span_start: helper_start,
            span_end: source.rfind('}').expect("close") + 1,
            body_exact: None,
        }],
        basis: Some(blob_of(&repo, &head, "src/lib.rs")),
        ..Default::default()
    };
    // Line 5 is `    1`, the last line inside the function.
    let report = run(&repo, &graph, &change_of("src/lib.rs", &[(5, 5)]), &head);
    assert_eq!(report.seeds.len(), 1, "{report:#?}");
    assert_eq!(report.seeds[0].qualified_name, "src/lib.rs::helper");
    assert_eq!(
        (report.seeds[0].start_line, report.seeds[0].end_line),
        (3, 6),
        "the emoji line must not push the closing brace onto a different line"
    );
}

#[test]
fn a_range_spanning_two_symbols_seeds_both() {
    let (repo, head, graph) = fixture("two");
    // Lines 4 through 8 cross out of `helper`, over the blank, into `other`.
    let report = run(&repo, &graph, &change_of("src/lib.rs", &[(4, 8)]), &head);
    let mut names: Vec<&str> = report
        .seeds
        .iter()
        .map(|s| s.qualified_name.as_str())
        .collect();
    names.sort();
    assert_eq!(names, vec!["src/lib.rs::helper", "src/lib.rs::other"]);
}

/// The lines between two symbols belong to neither. A range that covers a
/// symbol *and* a gap places what it can and reports the rest — it does not
/// round the gap into the nearest symbol.
#[test]
fn only_the_lines_actually_inside_a_symbol_are_counted_to_it() {
    let (repo, head, graph) = fixture("partial");
    // Lines 1 to 4: the import, a blank, and two lines of `helper`.
    let report = run(&repo, &graph, &change_of("src/lib.rs", &[(1, 4)]), &head);
    let helper = report
        .seeds
        .iter()
        .find(|s| s.qualified_name == "src/lib.rs::helper")
        .expect("helper is seeded");
    assert_eq!(
        helper.changed_lines, 2,
        "lines 3 and 4 are inside helper; lines 1 and 2 are not and must not be \
         counted to it: {report:#?}"
    );
}

/// A deleted file has no post-image, so nothing in it can be placed — but the
/// change still touched it, and a report that omits it is answering a narrower
/// question than the one asked.
#[test]
fn a_deleted_file_contributes_no_seeds_and_says_why() {
    let (repo, head, graph) = fixture("deleted");
    let change = ChangeSet {
        files: vec![FileChange {
            path: "src/gone.rs".into(),
            renamed_from: None,
            status: ChangeStatus::Deleted,
            ranges: Vec::new(),
        }],
        capped: false,
        partial_coverage: None,
    };
    let report = run(&repo, &graph, &change, &head);
    assert!(report.seeds.is_empty());
    assert!(matches!(
        report.unattributed[0].reason,
        UnattributedReason::NoPostImageLines { .. }
    ));
    assert!(
        report.files.iter().any(|f| f.path == "src/gone.rs"),
        "the deleted file is still reported as changed"
    );
}

#[test]
fn a_binary_file_contributes_no_seeds_and_says_why() {
    let (repo, head, graph) = fixture("binary");
    let change = ChangeSet {
        files: vec![FileChange {
            path: "logo.png".into(),
            renamed_from: None,
            status: ChangeStatus::Binary,
            ranges: Vec::new(),
        }],
        capped: false,
        partial_coverage: None,
    };
    let report = run(&repo, &graph, &change, &head);
    let UnattributedReason::NoPostImageLines { ref status } = report.unattributed[0].reason else {
        panic!("expected a no-lines reason: {report:#?}");
    };
    assert_eq!(status, "binary");
}

/// A mode-only change with no rename. Nothing inside the content changed, so
/// there is nothing to place and — crucially — nothing missing. The report
/// stays complete.
#[test]
fn a_file_changed_without_any_lines_leaves_the_report_complete() {
    let (repo, head, graph) = fixture("mode-only");
    let change = ChangeSet {
        files: vec![FileChange {
            path: "src/lib.rs".into(),
            renamed_from: None,
            status: ChangeStatus::Modified,
            ranges: Vec::new(),
        }],
        capped: false,
        partial_coverage: None,
    };
    let report = run(&repo, &graph, &change, &head);
    assert!(report.seeds.is_empty());
    assert!(
        report.unattributed.is_empty(),
        "no lines changed, so no line is unaccounted for: {report:#?}"
    );
    assert!(
        report.complete,
        "a mode-only change with no edits is a complete answer, not a degraded one"
    );
}

/// A pure rename with no content edits must still seed indexed symbols from
/// both the new and previous paths and record `FileRenamed` so the report is
/// not falsely marked complete.
#[test]
fn a_pure_rename_seeds_indexed_symbols_and_marks_report_incomplete() {
    let (repo, head, _) = fixture("pure-rename-indexed");
    let mut symbols = spans_for(SOURCE);
    symbols.push(GraphSymbol {
        qualified_name: "src/old.rs::legacy".into(),
        file_path: "src/old.rs".into(),
        span_start: 0,
        span_end: 20,
        body_exact: None,
    });
    let graph = FakeGraph {
        symbols,
        basis: Some(blob_of(&repo, &head, "src/lib.rs")),
        inbound: vec![ConeEntry {
            qualified_name: "src/caller.rs::uses_old".into(),
            file_path: "src/caller.rs".into(),
            distance: 1,
            confidence: 1.0,
        }],
        tests: vec![AffectedTestFile {
            path: "tests/rename_it.rs".into(),
            distance: 1,
        }],
        ..Default::default()
    };
    let change = ChangeSet {
        files: vec![FileChange {
            path: "src/lib.rs".into(),
            renamed_from: Some("src/old.rs".into()),
            status: ChangeStatus::Modified,
            ranges: Vec::new(),
        }],
        capped: false,
        partial_coverage: None,
    };
    let report = run(&repo, &graph, &change, &head);
    let seed_names: Vec<&str> = report
        .seeds
        .iter()
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert!(
        seed_names.contains(&"src/lib.rs::helper")
            && seed_names.contains(&"src/lib.rs::other")
            && seed_names.contains(&"src/old.rs::legacy"),
        "expected seeds from both new and old paths, got: {seed_names:?}"
    );
    assert!(
        report.seeds.iter().all(|s| !s.deletion_only),
        "pure rename seeds must not be marked deletion_only: {:#?}",
        report.seeds
    );
    assert_eq!(report.impacted.len(), 1);
    assert_eq!(report.tests.len(), 1);
    assert_eq!(report.unattributed.len(), 1);
    assert_eq!(
        report.unattributed[0].reason,
        UnattributedReason::FileRenamed {
            from: "src/old.rs".into(),
        }
    );
    assert!(!report.complete, "pure rename must not be marked complete");
}

/// Pure renames of unindexed files (such as docs or config) must still record
/// `FileRenamed` and mark the report incomplete without failing blob reads.
#[test]
fn a_pure_rename_of_an_unindexed_file_records_file_renamed_and_is_incomplete() {
    let (repo, head, graph) = fixture("pure-rename-unindexed");
    let change = ChangeSet {
        files: vec![FileChange {
            path: "docs/new-guide.md".into(),
            renamed_from: Some("docs/old-guide.md".into()),
            status: ChangeStatus::Modified,
            ranges: Vec::new(),
        }],
        capped: false,
        partial_coverage: None,
    };
    let report = run(&repo, &graph, &change, &head);
    assert!(report.seeds.is_empty());
    assert_eq!(report.unattributed.len(), 1);
    assert_eq!(
        report.unattributed[0].reason,
        UnattributedReason::FileRenamed {
            from: "docs/old-guide.md".into(),
        }
    );
    assert!(!report.complete);
}

/// When the graph still holds symbols for a deleted file, those symbols are
/// seeded with `deletion_only: true` so callers and tests are surfaced while
/// the file is still recorded as `NoPostImageLines { status: "deleted" }`.
#[test]
fn a_deleted_file_seeds_indexed_symbols_with_deletion_only() {
    let (repo, head, _) = fixture("deleted-indexed");
    let graph = FakeGraph {
        symbols: vec![GraphSymbol {
            qualified_name: "src/gone.rs::removed_fn".into(),
            file_path: "src/gone.rs".into(),
            span_start: 0,
            span_end: 25,
            body_exact: None,
        }],
        inbound: vec![ConeEntry {
            qualified_name: "src/caller.rs::calls_removed".into(),
            file_path: "src/caller.rs".into(),
            distance: 1,
            confidence: 1.0,
        }],
        tests: vec![AffectedTestFile {
            path: "tests/deleted_it.rs".into(),
            distance: 1,
        }],
        ..Default::default()
    };
    let change = ChangeSet {
        files: vec![FileChange {
            path: "src/gone.rs".into(),
            renamed_from: None,
            status: ChangeStatus::Deleted,
            ranges: Vec::new(),
        }],
        capped: false,
        partial_coverage: None,
    };
    let report = run(&repo, &graph, &change, &head);
    assert_eq!(report.seeds.len(), 1, "{report:#?}");
    assert_eq!(report.seeds[0].qualified_name, "src/gone.rs::removed_fn");
    assert!(report.seeds[0].deletion_only);
    assert_eq!(report.impacted.len(), 1);
    assert_eq!(report.tests.len(), 1);
    assert_eq!(
        report.unattributed[0].reason,
        UnattributedReason::NoPostImageLines {
            status: "deleted".into(),
        }
    );
    assert!(!report.complete);
}

/// The diff and the blob disagreeing means one of them is not describing the
/// revision the analysis was told to run against. That is a different failure
/// from "these lines are module-level" and must not share its name.
#[test]
fn a_range_past_the_end_of_the_file_is_named_as_a_disagreement() {
    let (repo, head, graph) = fixture("past-end");
    let report = run(
        &repo,
        &graph,
        &change_of("src/lib.rs", &[(9_000, 9_001)]),
        &head,
    );
    assert!(matches!(
        report.unattributed[0].reason,
        UnattributedReason::BeyondEndOfFile { .. }
    ));
    assert!(!report.complete);
}

#[test]
fn the_inbound_walk_is_handed_the_seeds_and_its_result_is_reported() {
    let (repo, head, _) = fixture("inbound");
    let graph = FakeGraph {
        symbols: spans_for(SOURCE),
        basis: Some(blob_of(&repo, &head, "src/lib.rs")),
        inbound: vec![
            ConeEntry {
                qualified_name: "src/caller.rs::calls_helper".into(),
                file_path: "src/caller.rs".into(),
                distance: 1,
                confidence: 1.0,
            },
            ConeEntry {
                qualified_name: "src/far.rs::indirect".into(),
                file_path: "src/far.rs".into(),
                distance: 2,
                confidence: 1.0,
            },
        ],
        tests: vec![AffectedTestFile {
            path: "tests/it.rs".into(),
            distance: 1,
        }],
        ..Default::default()
    };
    let report = run(&repo, &graph, &change_of("src/lib.rs", &[(4, 4)]), &head);

    assert_eq!(
        *graph.seen_seeds.borrow(),
        vec!["src/lib.rs::helper".to_string()],
        "the walk starts from the symbol the change landed in"
    );
    assert_eq!(report.impacted.len(), 2);
    assert_eq!(report.impacted[0].distance, 1, "nearest first");
    assert_eq!(report.tests.len(), 1);

    // Files roll up both the changed file and the reached ones.
    let paths: Vec<&str> = report.files.iter().map(|f| f.path.as_str()).collect();
    assert!(paths.contains(&"src/lib.rs"), "{paths:?}");
    assert!(paths.contains(&"src/caller.rs"), "{paths:?}");
    // Modules roll up the directories.
    assert!(
        report.modules.iter().any(|m| m.path == "src" && m.changed),
        "{:#?}",
        report.modules
    );
}

/// A truncated walk is a lower bound. If that does not reach the report, a
/// short list of dependents reads as a complete one.
#[test]
fn a_truncated_inbound_walk_makes_the_report_incomplete() {
    let (repo, head, _) = fixture("truncated");
    let graph = FakeGraph {
        symbols: spans_for(SOURCE),
        basis: Some(blob_of(&repo, &head, "src/lib.rs")),
        inbound_incomplete: true,
        ..Default::default()
    };
    let report = run(&repo, &graph, &change_of("src/lib.rs", &[(4, 4)]), &head);
    assert!(!report.complete);
    assert!(report.unavailable.iter().any(|u| matches!(
        u,
        dc_regress::Unavailable::ImpactIncomplete {
            reason: Some(reason),
            ..
        } if reason.contains("inbound walk stopped by test cap")
    )));
}

/// Two runs over identical input must produce an identical report, or the
/// report cannot be used as evidence and cannot be diffed by a test.
#[test]
fn the_report_is_deterministic_across_runs() {
    let (repo, head, _) = fixture("deterministic");
    let graph = FakeGraph {
        symbols: spans_for(SOURCE),
        basis: Some(blob_of(&repo, &head, "src/lib.rs")),
        inbound: (0..40)
            .map(|index| ConeEntry {
                qualified_name: format!("src/c{index}.rs::f"),
                file_path: format!("src/c{index}.rs"),
                // Equal distances, so only the tie-break decides the order.
                distance: 1,
                confidence: 1.0,
            })
            .collect(),
        ..Default::default()
    };
    let change = change_of("src/lib.rs", &[(4, 4)]);
    let first = run(&repo, &graph, &change, &head);
    let second = run(&repo, &graph, &change, &head);
    assert_eq!(
        serde_json::to_string(&first).expect("serializes"),
        serde_json::to_string(&second).expect("serializes"),
        "a report that cannot reproduce itself is not evidence"
    );
}

#[test]
fn benign_non_symbol_edits_alongside_placed_symbols_stay_complete_and_visible() {
    const MIXED_RUST: &str = "use std::fmt;\n\
                              use std::collections::{\n\
                              \x20   BTreeMap,\n\
                              \x20   HashSet,\n\
                              };\n\
                              \n\
                              // Top-level comment\n\
                              /* multi-line\n\
                              \x20* block comment\n\
                              \x20*/\n\
                              pub fn target(x: i32) -> i32 {\n\
                              \x20   x + 1\n\
                              }\n";
    let repo = init_repo("benign-mixed");
    write(&repo, "src/lib.rs", MIXED_RUST);
    write(&repo, "README.md", "# Docs\nUpdated docs.\n");
    write(&repo, "Cargo.toml", "[package]\nname = \"demo\"\n");
    let head = commit(&repo, "mixed");

    let target_start = MIXED_RUST.find("pub fn target").expect("target");
    let target_end = MIXED_RUST.len();
    let graph = FakeGraph {
        symbols: vec![GraphSymbol {
            qualified_name: "src/lib.rs::target".to_string(),
            file_path: "src/lib.rs".to_string(),
            span_start: target_start,
            span_end: target_end,
            body_exact: None,
        }],
        basis: Some(blob_of(&repo, &head, "src/lib.rs")),
        ..Default::default()
    };

    // Change touches:
    // - src/lib.rs lines 1..10 (single-line import, multi-line import, blank line,
    //   line comment, multi-line block comment) + line 12 (inside `target`)
    // - README.md line 2 (non-source doc, unindexed)
    // - Cargo.toml line 2 (non-source manifest, unindexed)
    let change = ChangeSet {
        files: vec![
            FileChange {
                path: "src/lib.rs".to_string(),
                renamed_from: None,
                status: ChangeStatus::Modified,
                ranges: vec![
                    ChangedRange {
                        start_line: 1,
                        end_line: 10,
                        deletion_only: false,
                    },
                    ChangedRange {
                        start_line: 12,
                        end_line: 12,
                        deletion_only: false,
                    },
                ],
            },
            FileChange {
                path: "README.md".to_string(),
                renamed_from: None,
                status: ChangeStatus::Modified,
                ranges: vec![ChangedRange {
                    start_line: 2,
                    end_line: 2,
                    deletion_only: false,
                }],
            },
            FileChange {
                path: "Cargo.toml".to_string(),
                renamed_from: None,
                status: ChangeStatus::Modified,
                ranges: vec![ChangedRange {
                    start_line: 2,
                    end_line: 2,
                    deletion_only: false,
                }],
            },
        ],
        capped: false,
        partial_coverage: None,
    };

    let report = run(&repo, &graph, &change, &head);
    assert_eq!(report.seeds.len(), 1);
    assert_eq!(report.unattributed.len(), 3, "{report:#?}");
    assert!(
        report.unattributed.iter().all(|u| u.benign),
        "all benign non-symbol/doc entries must be marked benign: {:#?}",
        report.unattributed
    );
    assert!(
        !report
            .unavailable
            .iter()
            .any(|u| matches!(u, dc_regress::Unavailable::ChangeUnattributed { .. })),
        "benign-only unattributed ranges must not emit ChangeUnattributed: {:#?}",
        report.unavailable
    );
    assert!(report.complete, "expected complete report: {report:#?}");
}

#[test]
fn substantive_non_symbol_edit_and_unindexed_source_file_remain_blocking() {
    const WITH_CONST: &str = "const LIMIT: u32 = 10;\n\
                              \n\
                              pub fn helper() -> u32 {\n\
                              \x20   LIMIT\n\
                              }\n";
    let repo = init_repo("substantive-mixed");
    write(&repo, "src/lib.rs", WITH_CONST);
    write(&repo, "src/unindexed.rs", "pub fn other() {}\n");
    let head = commit(&repo, "substantive");

    let helper_start = WITH_CONST.find("pub fn helper").expect("helper");
    let graph = FakeGraph {
        symbols: vec![GraphSymbol {
            qualified_name: "src/lib.rs::helper".to_string(),
            file_path: "src/lib.rs".to_string(),
            span_start: helper_start,
            span_end: WITH_CONST.len(),
            body_exact: None,
        }],
        basis: Some(blob_of(&repo, &head, "src/lib.rs")),
        ..Default::default()
    };

    // Case 1: substantive `const LIMIT` edit alongside placed `helper` stays blocking.
    let change_const = ChangeSet {
        files: vec![FileChange {
            path: "src/lib.rs".to_string(),
            renamed_from: None,
            status: ChangeStatus::Modified,
            ranges: vec![
                ChangedRange {
                    start_line: 1,
                    end_line: 1,
                    deletion_only: false,
                },
                ChangedRange {
                    start_line: 4,
                    end_line: 4,
                    deletion_only: false,
                },
            ],
        }],
        capped: false,
        partial_coverage: None,
    };
    let report_const = run(&repo, &graph, &change_const, &head);
    assert_eq!(report_const.seeds.len(), 1);
    assert_eq!(report_const.unattributed.len(), 1);
    assert!(!report_const.unattributed[0].benign);
    assert!(!report_const.complete);
    assert!(report_const.unavailable.iter().any(|u| matches!(
        u,
        dc_regress::Unavailable::ChangeUnattributed { ranges: 1, .. }
    )));

    // Case 2: unindexed `.rs` source file alongside placed `helper` stays blocking.
    let change_unindexed_src = ChangeSet {
        files: vec![
            FileChange {
                path: "src/lib.rs".to_string(),
                renamed_from: None,
                status: ChangeStatus::Modified,
                ranges: vec![ChangedRange {
                    start_line: 4,
                    end_line: 4,
                    deletion_only: false,
                }],
            },
            FileChange {
                path: "src/unindexed.rs".to_string(),
                renamed_from: None,
                status: ChangeStatus::Modified,
                ranges: vec![ChangedRange {
                    start_line: 1,
                    end_line: 1,
                    deletion_only: false,
                }],
            },
        ],
        capped: false,
        partial_coverage: None,
    };
    let report_unindexed = run(&repo, &graph, &change_unindexed_src, &head);
    assert_eq!(report_unindexed.seeds.len(), 1);
    assert_eq!(report_unindexed.unattributed.len(), 1);
    assert!(!report_unindexed.unattributed[0].benign);
    assert!(!report_unindexed.complete);
    assert!(report_unindexed.unavailable.iter().any(|u| matches!(
        u,
        dc_regress::Unavailable::ChangeUnattributed { ranges: 1, .. }
    )));
}

#[test]
fn zero_seed_docs_only_edit_remains_blocking() {
    let repo = init_repo("docs-only-zero-seeds");
    write(&repo, "README.md", "# Title\nBody\n");
    let head = commit(&repo, "docs");
    let graph = FakeGraph::default();

    let report = run(&repo, &graph, &change_of("README.md", &[(2, 2)]), &head);
    assert!(report.seeds.is_empty());
    assert_eq!(report.unattributed.len(), 1);
    assert!(!report.unattributed[0].benign);
    assert!(!report.complete);
    assert!(report
        .unavailable
        .iter()
        .any(|u| matches!(u, dc_regress::Unavailable::ChangeUnattributed { .. })));
}

#[test]
fn unattributed_change_benign_field_is_strictly_additive_in_json() {
    let blocking = dc_regress::UnattributedChange {
        path: "src/lib.rs".to_string(),
        start_line: 1,
        end_line: 1,
        reason: UnattributedReason::FileNotIndexed,
        benign: false,
    };
    let blocking_json = serde_json::to_value(&blocking).unwrap();
    assert!(
        blocking_json.get("benign").is_none(),
        "benign: false must be omitted for backwards compatibility: {blocking_json}"
    );
    let legacy_roundtrip: dc_regress::UnattributedChange =
        serde_json::from_value(blocking_json).unwrap();
    assert!(!legacy_roundtrip.benign);

    let benign = dc_regress::UnattributedChange {
        benign: true,
        ..blocking
    };
    let benign_json = serde_json::to_value(&benign).unwrap();
    assert_eq!(benign_json["benign"], serde_json::json!(true));
    let benign_roundtrip: dc_regress::UnattributedChange =
        serde_json::from_value(benign_json).unwrap();
    assert!(benign_roundtrip.benign);
}

#[test]
fn unindexed_barrel_reexports_and_license_files_are_benign_when_symbols_placed() {
    let repo = init_repo("barrel-and-license");
    write(&repo, "src/lib.rs", "pub fn placed() -> i32 {\n    42\n}\n");
    write(
        &repo,
        "src/barrel.rs",
        "pub use crate::lib::placed;\nextern crate alloc;\n",
    );
    write(&repo, "LICENSE-MIT", "MIT License\n");
    let head = commit(&repo, "barrel");

    let graph = FakeGraph {
        symbols: vec![GraphSymbol {
            qualified_name: "src/lib.rs::placed".to_string(),
            file_path: "src/lib.rs".to_string(),
            span_start: 0,
            span_end: 31,
            body_exact: None,
        }],
        basis: Some(blob_of(&repo, &head, "src/lib.rs")),
        ..Default::default()
    };

    let change = ChangeSet {
        files: vec![
            FileChange {
                path: "src/lib.rs".to_string(),
                renamed_from: None,
                status: ChangeStatus::Modified,
                ranges: vec![ChangedRange {
                    start_line: 2,
                    end_line: 2,
                    deletion_only: false,
                }],
            },
            FileChange {
                path: "src/barrel.rs".to_string(),
                renamed_from: None,
                status: ChangeStatus::Modified,
                ranges: vec![ChangedRange {
                    start_line: 1,
                    end_line: 2,
                    deletion_only: false,
                }],
            },
            FileChange {
                path: "LICENSE-MIT".to_string(),
                renamed_from: None,
                status: ChangeStatus::Modified,
                ranges: vec![ChangedRange {
                    start_line: 1,
                    end_line: 1,
                    deletion_only: false,
                }],
            },
        ],
        capped: false,
        partial_coverage: None,
    };

    let report = run(&repo, &graph, &change, &head);
    assert_eq!(report.seeds.len(), 1);
    assert_eq!(report.unattributed.len(), 2, "{report:#?}");
    assert!(
        report.unattributed.iter().all(|u| u.benign),
        "barrel re-export and LICENSE-MIT must be marked benign: {:#?}",
        report.unattributed
    );
    assert!(report.complete, "expected complete report: {report:#?}");
}

#[test]
fn whitespace_and_comment_only_hunks_outside_symbols_do_not_trigger_change_unattributed() {
    const WITH_COMMENTS: &str = "use std::fmt;\n\
                                 \n\
                                 // doc comment above helper\n\
                                 /* block comment\n\
                                    second line */\n\
                                 pub fn helper() -> u32 {\n\
                                 \x20   1\n\
                                 }\n";
    let repo = init_repo("benign-non-symbol");
    write(&repo, "src/lib.rs", WITH_COMMENTS);
    let head = commit(&repo, "base");
    let helper_start = WITH_COMMENTS.find("pub fn helper").expect("helper");
    let graph = FakeGraph {
        symbols: vec![GraphSymbol {
            qualified_name: "src/lib.rs::helper".into(),
            file_path: "src/lib.rs".into(),
            span_start: helper_start,
            span_end: WITH_COMMENTS.len(),
            body_exact: None,
        }],
        basis: Some(blob_of(&repo, &head, "src/lib.rs")),
        ..Default::default()
    };

    // Blank line only (line 2) -> benign whitespace, report stays complete.
    let ws_report = run(&repo, &graph, &change_of("src/lib.rs", &[(2, 2)]), &head);
    assert!(
        ws_report.complete,
        "whitespace-only hunk should stay complete: {ws_report:#?}"
    );
    assert!(
        !ws_report
            .unavailable
            .iter()
            .any(|u| matches!(u, dc_regress::Unavailable::ChangeUnattributed { .. })),
        "whitespace-only hunk must not emit ChangeUnattributed: {:#?}",
        ws_report.unavailable
    );
    assert!(matches!(
        ws_report.unattributed.first().map(|u| &u.reason),
        Some(UnattributedReason::OutsideEverySymbol {
            non_symbol_kind: Some(dc_regress::NonSymbolKind::Whitespace),
            ..
        })
    ));

    // Comment-only hunk (lines 3..=5, line + multi-line block comment) -> benign comment, complete.
    let comment_report = run(&repo, &graph, &change_of("src/lib.rs", &[(3, 5)]), &head);
    assert!(
        comment_report.complete,
        "comment-only hunk should stay complete: {comment_report:#?}"
    );
    assert!(matches!(
        comment_report.unattributed.first().map(|u| &u.reason),
        Some(UnattributedReason::OutsideEverySymbol {
            non_symbol_kind: Some(dc_regress::NonSymbolKind::Comment),
            ..
        })
    ));

    // Import line (line 1) edited alongside a symbol body (line 7) -> benign import, complete.
    let import_and_sym = run(
        &repo,
        &graph,
        &change_of("src/lib.rs", &[(1, 1), (7, 7)]),
        &head,
    );
    assert!(
        import_and_sym.complete,
        "import edited alongside a seeded symbol should stay complete: {import_and_sym:#?}"
    );
    assert_eq!(import_and_sym.seeds.len(), 1);
    assert!(matches!(
        import_and_sym.unattributed.first().map(|u| &u.reason),
        Some(UnattributedReason::OutsideEverySymbol {
            non_symbol_kind: Some(dc_regress::NonSymbolKind::Import),
            ..
        })
    ));

    // Unindexed source file must still emit FileNotIndexed + ChangeUnattributed + complete: false.
    let unindexed_report = run(
        &repo,
        &graph,
        &change_of("src/unindexed.rs", &[(1, 3)]),
        &head,
    );
    assert!(!unindexed_report.complete);
    assert_eq!(
        unindexed_report.unattributed[0].reason,
        UnattributedReason::FileNotIndexed
    );
    assert!(unindexed_report
        .unavailable
        .iter()
        .any(|u| matches!(u, dc_regress::Unavailable::ChangeUnattributed { .. })));
}

#[test]
fn c_and_cpp_preprocessor_directives_outside_symbols_remain_incomplete() {
    const C_SOURCE: &str = "#define MAXLEN 10\n\
                            #if DEBUG\n\
                            #pragma once\n\
                            // benign c comment\n\
                            int helper(void) {\n\
                                return 1;\n\
                            }\n";
    let repo = init_repo("c-preprocessor");
    write(&repo, "src/util.c", C_SOURCE);
    write(&repo, "src/util.cpp", C_SOURCE);
    let py_src = "# benign python comment\ndef helper():\n    return 1\n";
    write(&repo, "src/util.py", py_src);
    let head = commit(&repo, "base");

    let c_helper_start = C_SOURCE.find("int helper").expect("helper");
    let c_graph = FakeGraph {
        symbols: vec![GraphSymbol {
            qualified_name: "src/util.c::helper".into(),
            file_path: "src/util.c".into(),
            span_start: c_helper_start,
            span_end: C_SOURCE.len(),
            body_exact: None,
        }],
        basis: Some(blob_of(&repo, &head, "src/util.c")),
        ..Default::default()
    };

    // #define, #if, and #pragma in C must NOT be classified as comments.
    for (line, directive) in [(1, "#define"), (2, "#if"), (3, "#pragma")] {
        let report = run(
            &repo,
            &c_graph,
            &change_of("src/util.c", &[(line, line)]),
            &head,
        );
        assert!(
            !report.complete,
            "C {directive} edit must leave complete: false: {report:#?}"
        );
        assert!(
            report
                .unavailable
                .iter()
                .any(|u| matches!(u, dc_regress::Unavailable::ChangeUnattributed { .. })),
            "C {directive} edit must emit ChangeUnattributed: {:#?}",
            report.unavailable
        );
        assert!(
            matches!(
                report.unattributed.first().map(|u| &u.reason),
                Some(UnattributedReason::OutsideEverySymbol {
                    non_symbol_kind: None,
                    ..
                })
            ),
            "C {directive} edit must have non_symbol_kind: None: {:#?}",
            report.unattributed
        );
    }

    // Same for C++ (.cpp).
    let cpp_graph = FakeGraph {
        symbols: vec![GraphSymbol {
            qualified_name: "src/util.cpp::helper".into(),
            file_path: "src/util.cpp".into(),
            span_start: c_helper_start,
            span_end: C_SOURCE.len(),
            body_exact: None,
        }],
        basis: Some(blob_of(&repo, &head, "src/util.cpp")),
        ..Default::default()
    };
    let cpp_define = run(
        &repo,
        &cpp_graph,
        &change_of("src/util.cpp", &[(1, 1)]),
        &head,
    );
    assert!(
        !cpp_define.complete,
        "C++ #define edit must leave complete: false: {cpp_define:#?}"
    );

    // A genuine C // comment in the same file still classifies as Comment.
    let c_comment = run(&repo, &c_graph, &change_of("src/util.c", &[(4, 4)]), &head);
    assert!(
        c_comment.complete,
        "C // comment should stay complete: {c_comment:#?}"
    );
    assert!(matches!(
        c_comment.unattributed.first().map(|u| &u.reason),
        Some(UnattributedReason::OutsideEverySymbol {
            non_symbol_kind: Some(dc_regress::NonSymbolKind::Comment),
            ..
        })
    ));

    // A Python # comment still classifies as Comment.
    let py_helper_start = py_src.find("def helper").expect("py helper");
    let py_graph = FakeGraph {
        symbols: vec![GraphSymbol {
            qualified_name: "src/util.py::helper".into(),
            file_path: "src/util.py".into(),
            span_start: py_helper_start,
            span_end: py_src.len(),
            body_exact: None,
        }],
        basis: Some(blob_of(&repo, &head, "src/util.py")),
        ..Default::default()
    };
    let py_comment = run(
        &repo,
        &py_graph,
        &change_of("src/util.py", &[(1, 1)]),
        &head,
    );
    assert!(
        py_comment.complete,
        "Python # comment should stay complete: {py_comment:#?}"
    );
}

#[test]
fn go_build_directive_and_mixed_import_and_raw_string_and_deletion_only_remain_incomplete() {
    // 1. Go build tag & side-effect import must remain incomplete.
    const GO_SOURCE: &str = "//go:build linux\n\
                             package main\n\
                             import _ \"net/http/pprof\"\n\
                             func helper() int {\n\
                                 return 1\n\
                             }\n";
    let repo = init_repo("edge-non-symbol");
    write(&repo, "pkg/util.go", GO_SOURCE);

    // 2. Rust: mixed import + re-export on one line, and multiline raw string
    //    containing `/*` inside an earlier function before a `pub use`.
    const RS_SOURCE: &str = "use std::fmt; pub use crate::inner::Thing;\n\
                             \n\
                             pub fn first() -> &'static str {\n\
                                 r#\"\n\
                             /* not a real block comment\n\
                             \"#\n\
                             }\n\
                             pub use crate::inner::Other;\n\
                             pub fn second() -> u32 {\n\
                                 2\n\
                             }\n";
    write(&repo, "src/lib.rs", RS_SOURCE);
    let head = commit(&repo, "base");

    let go_helper_start = GO_SOURCE.find("func helper").expect("go helper");
    let go_graph = FakeGraph {
        symbols: vec![GraphSymbol {
            qualified_name: "pkg/util.go::helper".into(),
            file_path: "pkg/util.go".into(),
            span_start: go_helper_start,
            span_end: GO_SOURCE.len(),
            body_exact: None,
        }],
        basis: Some(blob_of(&repo, &head, "pkg/util.go")),
        ..Default::default()
    };
    let go_build_tag = run(
        &repo,
        &go_graph,
        &change_of("pkg/util.go", &[(1, 1)]),
        &head,
    );
    assert!(
        !go_build_tag.complete,
        "Go //go:build directive must leave complete: false: {go_build_tag:#?}"
    );
    let go_side_effect = run(
        &repo,
        &go_graph,
        &change_of("pkg/util.go", &[(3, 3), (5, 5)]),
        &head,
    );
    assert!(
        !go_side_effect.complete,
        "Go side-effect import must leave complete: false even with a seeded symbol: {go_side_effect:#?}"
    );

    let first_start = RS_SOURCE.find("pub fn first").expect("first");
    let first_end = RS_SOURCE
        .find("pub use crate::inner::Other")
        .expect("other")
        - 1;
    let second_start = RS_SOURCE.find("pub fn second").expect("second");
    let rs_graph = FakeGraph {
        symbols: vec![
            GraphSymbol {
                qualified_name: "src/lib.rs::first".into(),
                file_path: "src/lib.rs".into(),
                span_start: first_start,
                span_end: first_end,
                body_exact: None,
            },
            GraphSymbol {
                qualified_name: "src/lib.rs::second".into(),
                file_path: "src/lib.rs".into(),
                span_start: second_start,
                span_end: RS_SOURCE.len(),
                body_exact: None,
            },
        ],
        basis: Some(blob_of(&repo, &head, "src/lib.rs")),
        ..Default::default()
    };

    // Mixed `use ...; pub use ...;` alongside a seeded symbol must remain incomplete.
    let mixed_import = run(
        &repo,
        &rs_graph,
        &change_of("src/lib.rs", &[(1, 1), (10, 10)]),
        &head,
    );
    assert!(
        !mixed_import.complete,
        "mixed private import + pub use on one line must leave complete: false: {mixed_import:#?}"
    );

    // `pub use` after a function containing a raw string with `/*` must remain incomplete.
    let after_raw_string = run(&repo, &rs_graph, &change_of("src/lib.rs", &[(8, 8)]), &head);
    assert!(
        !after_raw_string.complete,
        "pub use after multiline raw string with /* must leave complete: false: {after_raw_string:#?}"
    );

    // Pure deletion boundary landing on a blank line (line 2) must remain incomplete.
    let deletion_on_blank = ChangeSet {
        files: vec![FileChange {
            path: "src/lib.rs".into(),
            renamed_from: None,
            status: ChangeStatus::Modified,
            ranges: vec![ChangedRange {
                start_line: 2,
                end_line: 2,
                deletion_only: true,
            }],
        }],
        capped: false,
        partial_coverage: None,
    };
    let deletion_report = run(&repo, &rs_graph, &deletion_on_blank, &head);
    assert!(
        !deletion_report.complete,
        "deletion_only hunk on a blank line must leave complete: false: {deletion_report:#?}"
    );
}
