//! Contract tests for PR-scoped completeness (`repo_coverage_gap` vs
//! `scope_coverage_gap`), explicit `hotspots_status = "not_run"` /
//! `display_truncated`, and exact 1-based AST symbol line spans across
//! `dead_symbols`, `dead_clusters`, `clones`, `diagnostics`, and `preview`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use devmap_analyze::analyze;
use devmap_extract::extract_file;
use devmap_query::{DiagnosticsOptions, StoreQueryEngine};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "devmap-pr-scoped-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn build_store(label: &str, files: &[(&str, &str)]) -> (TempDirGuard, Store) {
    let guard = TempDirGuard::new(label);
    let mut extractions = Vec::new();
    for (rel, content) in files {
        let full = guard.path().join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&full, content).unwrap();
        extractions.push(extract_file(rel, content));
    }
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = analyze(&extractions, &resolution);

    let store = Store::open_in_memory().unwrap();
    let root_str = guard.path().to_string_lossy().to_string();
    store
        .save_generation_with_metadata(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                repo_root: Some(root_str),
                ..GenerationWriteOpts::default()
            },
            "test",
        )
        .unwrap();
    (guard, store)
}

#[test]
fn scoped_diagnostics_separates_unrelated_repo_gap_from_scope_gap_and_emits_spans() {
    let scoped_src = "\
// header comment

fn dead_scoped() -> i32 {
    42
}

fn cycle_a() -> i32 {
    cycle_b()
}

fn cycle_b() -> i32 {
    cycle_a()
}

pub fn public_entry() -> i32 {
    1
}
";
    let unrelated_a = "\
class LedgerA:
    def settle(self):
        return 1
";
    let unrelated_b = "\
class LedgerB:
    def settle(self):
        return 2
";
    let unrelated_src = "\
def run_unrelated(book):
    return book.settle()
";
    let (_guard, store) = build_store(
        "unrelated-gap",
        &[
            ("src/scoped.rs", scoped_src),
            ("src/unrelated_a.py", unrelated_a),
            ("src/unrelated_b.py", unrelated_b),
            ("src/unrelated.py", unrelated_src),
        ],
    );
    let engine = StoreQueryEngine::new(&store);
    let scoped_paths = vec!["src/scoped.rs".to_string()];
    let report = engine
        .diagnostics_with_options(
            4096,
            &DiagnosticsOptions {
                paths: &scoped_paths,
                include_churn: false,
                min_confidence: 0.0,
                ..DiagnosticsOptions::default()
            },
        )
        .unwrap();

    // Unrelated unresolved call in src/unrelated.py must surface in
    // repo_coverage_gap (and walk_incomplete for backward compatibility)
    // without setting scope_coverage_gap on src/scoped.rs.
    assert!(
        report.dead.repo_coverage_gap.is_some(),
        "expected repo_coverage_gap to report unrelated unresolved calls"
    );
    assert!(
        report.dead.scope_coverage_gap.is_none(),
        "expected scope_coverage_gap to be None when unresolved calls do not touch scoped paths, got: {:?}",
        report.dead.scope_coverage_gap
    );
    assert!(
        report.dead.walk_incomplete.is_some(),
        "expected walk_incomplete to remain populated for backward compatibility"
    );

    // Hotspots explicitly reports not_run when churn is disabled, without
    // poisoning graph_intel.incomplete_reason.
    assert!(!report.graph_intel.hotspots_computed);
    assert_eq!(
        report.graph_intel.hotspots_status.as_deref(),
        Some("not_run")
    );
    assert!(report.graph_intel.incomplete_reason.is_none());

    // Exact 1-based AST line spans on dead symbols.
    let dead_row = report
        .dead
        .items
        .iter()
        .find(|row| row.symbol_name.ends_with("dead_scoped"))
        .unwrap_or_else(|| {
            panic!(
                "expected dead_scoped in dead items: {:?}",
                report.dead.items
            )
        });
    assert_eq!(dead_row.span_start, Some(3));
    assert_eq!(dead_row.span_end, Some(5));

    // Exact 1-based AST line spans on dead cluster members.
    let clusters = report
        .dead
        .dead_clusters
        .as_ref()
        .expect("expected dead_clusters");
    assert!(!clusters.is_empty(), "expected at least one dead cluster");
    let member_a = clusters
        .iter()
        .flat_map(|c| c.member_spans.iter())
        .find(|m| m.symbol_name == "cycle_a")
        .expect("expected cycle_a in member_spans");
    assert_eq!(member_a.file_path, "src/scoped.rs");
    assert_eq!(member_a.span_start, Some(7));
    assert_eq!(member_a.span_end, Some(9));

    // Preview emits exact 1-based AST line spans for added and removed symbols.
    let edited_src = "\
// header comment

fn added_symbol() -> i32 {
    99
}
";
    let preview = engine
        .preview("src/scoped.rs", edited_src, 4096, 0.0)
        .unwrap();
    let added = preview
        .symbols
        .iter()
        .find(|s| s.symbol_name == "added_symbol")
        .expect("expected added_symbol in preview");
    assert_eq!(added.span_start, Some(3));
    assert_eq!(added.span_end, Some(5));
    let removed = preview
        .symbols
        .iter()
        .find(|s| s.symbol_name == "dead_scoped")
        .expect("expected dead_scoped removed in preview");
    assert_eq!(removed.span_start, Some(3));
    assert_eq!(removed.span_end, Some(5));
}

#[test]
fn scoped_diagnostics_sets_scope_coverage_gap_when_unresolved_site_touches_scoped_file() {
    let unrelated_a = "\
class LedgerA:
    def settle(self):
        return 1
";
    let unrelated_b = "\
class LedgerB:
    def settle(self):
        return 2
";
    let scoped_src = "\
def entry(book):
    return book.settle()
";
    let (_guard, store) = build_store(
        "scoped-gap",
        &[
            ("src/scoped.py", scoped_src),
            ("src/unrelated_a.py", unrelated_a),
            ("src/unrelated_b.py", unrelated_b),
        ],
    );
    let engine = StoreQueryEngine::new(&store);
    let scoped_paths = vec!["src/scoped.py".to_string()];
    let report = engine
        .diagnostics_with_options(
            4096,
            &DiagnosticsOptions {
                paths: &scoped_paths,
                include_churn: false,
                ..DiagnosticsOptions::default()
            },
        )
        .unwrap();

    assert!(report.dead.repo_coverage_gap.is_some());
    assert!(
        report.dead.scope_coverage_gap.is_some(),
        "expected scope_coverage_gap to be set when unresolved call site is inside scoped file"
    );
}
