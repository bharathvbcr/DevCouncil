//! The corpus half of a walk's `walk_incomplete` — "the analysis is partial"
//! — rides on a walk only when a hole behind it could hold an edge of that
//! walk.
//!
//! The ojas/tessl audit (2026-10-06, §7) found that every `neighbors` and
//! `impact` answer in both repositories carried `walk_incomplete`. Re-measured
//! 2026-12-01 on tessl: the corpus clause was the constant part, and the 16
//! files behind it were `.metal` and `.h` while the walks were over Rust,
//! which neither can call or be called from. `a_walk_names_only_the_gaps_it_touches`
//! made the same move for the attribution half; this is the corpus half.
//!
//! The rule is the resolver's own (`LangFamily::admits`), plus the one edge that
//! crosses families — a host program names a Metal kernel by string — and
//! fails closed: a hole in a family the walk reached keeps the clause, and so
//! does any case the check cannot decide.

use devmap_extract::extract_file;
use devmap_extract::model::{Extraction, ExtractionEngine, ParseOutcome, SymbolKind};
use devmap_query::{Request, StoreQueryEngine};
use devmap_resolve::Resolver;
use devmap_store::{DiscoveryInventory, GenerationWriteOpts, Store};

/// Shape an extraction as a refused parse, exactly as
/// `a_traversal_over_a_hole_says_so` does.
fn refuse(extraction: &mut Extraction) {
    extraction.parse_outcome = ParseOutcome::Failed {
        reason: "forced parse failure".to_string(),
    };
    extraction.engine = ExtractionEngine::Unavailable {
        requested_language: extraction.language.clone(),
    };
    extraction
        .symbols
        .retain(|symbol| symbol.kind == SymbolKind::File);
    extraction.imports.clear();
    extraction.calls.clear();
    extraction.wiring.clear();
}

const HOST: &str = "pub struct Rt;
impl Rt {
    pub fn pipeline(&self, _name: &str) {}
}
pub fn helper() -> u32 {
    1
}
pub fn entry(rt: &Rt) -> u32 {
    rt.pipeline(\"kern\");
    helper()
}
";

const KERNELS: &str = "#include <metal_stdlib>
using namespace metal;
kernel void kern(device float *x [[buffer(0)]]) { x[0] = 1.0f; }
";

const OTHER_KERNELS: &str = "#include <metal_stdlib>
using namespace metal;
kernel void other_kern(device float *x [[buffer(0)]]) { x[0] = 2.0f; }
";

const OTHER_RUST: &str = "pub fn unrelated() -> u32 {
    crate::helper()
}
";

/// `refused` names the files whose extraction is replaced by a refusal.
fn corpus(refused: &[&str]) -> Store {
    corpus_with(refused, |_| {})
}

/// [`corpus`], with the summary changed by `shape` before it is stored.
///
/// Analysed the way both production paths analyse — with discovery measured,
/// here as an empty inventory — because a summary whose refusals were never
/// measured cannot say every cause of its partial verdict is a file.
fn corpus_with(
    refused: &[&str],
    shape: impl FnOnce(&mut devmap_analyze::model::AnalysisSummary),
) -> Store {
    let store = Store::open_in_memory().expect("in-memory store");
    write_corpus(&store, refused, &[], shape);
    store
}

/// Writes the corpus, plus `extra` files, into `store`.
fn write_corpus(
    store: &Store,
    refused: &[&str],
    extra: &[(&str, &str)],
    shape: impl FnOnce(&mut devmap_analyze::model::AnalysisSummary),
) {
    let mut extractions = vec![
        extract_file("src/lib.rs", HOST),
        extract_file("kernels/k.metal", KERNELS),
        extract_file("kernels/other.metal", OTHER_KERNELS),
        extract_file("src/other.rs", OTHER_RUST),
    ];
    extractions.extend(
        extra
            .iter()
            .map(|(path, source)| extract_file(path, source)),
    );
    for extraction in &mut extractions {
        if refused.contains(&extraction.file_path.as_str()) {
            refuse(extraction);
        }
    }
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let mut analysis = devmap_analyze::analyze_with_discovery(
        &extractions,
        &resolution,
        DiscoveryInventory::default().coverage(),
    );
    shape(&mut analysis);
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                discovery_refusals: Some(Vec::new()),
                over_limit: Some(Vec::new()),
                ..GenerationWriteOpts::default()
            },
        )
        .expect("generation writes");
}

fn request(query: &str) -> Request<String> {
    Request {
        query: query.to_string(),
        token_budget: 20_000,
        min_confidence: 0.0,
        max_depth: 10,
    }
}

fn carries_corpus_clause(reason: Option<&str>) -> bool {
    reason.is_some_and(|reason| reason.contains("the analysis is partial"))
}

#[test]
fn the_corpus_is_partial_in_every_case_below() {
    for refused in [&["kernels/other.metal"][..], &["src/other.rs"][..]] {
        let store = corpus(refused);
        let analysis = store.latest_analysis().unwrap().unwrap();
        assert!(
            matches!(analysis.status, devmap_analyze::model::AnalysisStatus::Partial { .. }),
            "{refused:?} must leave the analysis partial, or every clean answer below proves nothing: {:?}",
            analysis.status
        );
    }
}

#[test]
fn a_rust_walk_is_not_qualified_by_an_unread_metal_file() {
    let store = corpus(&["kernels/other.metal"]);
    let engine = StoreQueryEngine::new(&store);
    let impact = engine.impact(request("src/lib.rs::helper")).unwrap();
    assert!(impact.shown > 0, "entry calls helper");
    assert!(
        !carries_corpus_clause(impact.walk_incomplete.as_deref()),
        "a Metal file cannot hold a caller of a Rust function: {:?}",
        impact.walk_incomplete
    );
}

#[test]
fn a_rust_walk_keeps_the_clause_when_a_rust_file_was_not_read() {
    let store = corpus(&["src/other.rs"]);
    let engine = StoreQueryEngine::new(&store);
    let impact = engine.impact(request("src/lib.rs::helper")).unwrap();
    assert!(
        carries_corpus_clause(impact.walk_incomplete.as_deref()),
        "an unread Rust file may hold a caller: {:?}",
        impact.walk_incomplete
    );
    let neighbors = engine
        .neighbors(&["src/lib.rs::helper".to_string()], 20_000, 0.0, 3)
        .unwrap();
    assert!(carries_corpus_clause(
        neighbors[0].callers.walk_incomplete.as_deref()
    ));
}

#[test]
fn a_walk_into_a_kernel_keeps_the_clause_for_an_unread_metal_file() {
    let store = corpus(&["kernels/other.metal"]);
    let engine = StoreQueryEngine::new(&store);
    let impact = engine.impact(request("kernels/k.metal::kern")).unwrap();
    assert!(
        carries_corpus_clause(impact.walk_incomplete.as_deref()),
        "a walk that reached a Metal file is qualified by a Metal hole: {:?}",
        impact.walk_incomplete
    );
}

#[test]
fn host_code_naming_a_kernel_keeps_the_clause_for_its_callees() {
    let store = corpus(&["kernels/other.metal"]);
    let engine = StoreQueryEngine::new(&store);
    let neighbors = engine
        .neighbors(&["src/lib.rs::entry".to_string()], 20_000, 0.0, 3)
        .unwrap();
    assert!(
        carries_corpus_clause(neighbors[0].callees.walk_incomplete.as_deref()),
        "entry writes a kernel name, which an unread Metal file may declare: {:?}",
        neighbors[0].callees.walk_incomplete
    );
    let plain = engine
        .neighbors(&["src/lib.rs::helper".to_string()], 20_000, 0.0, 3)
        .unwrap();
    assert!(
        !carries_corpus_clause(plain[0].callees.walk_incomplete.as_deref()),
        "helper writes no kernel name: {:?}",
        plain[0].callees.walk_incomplete
    );
}

/// The store answers "does this host write a kernel name" by scanning its
/// literal sites, so it is asked only when a `.metal` hole could use the answer.
/// The sites here are unreadable: a read of them fails the walk.
#[test]
fn literal_sites_are_not_read_when_no_metal_file_is_unread() {
    // Its own directory: the store writes sidecars beside the database.
    let dir = std::env::temp_dir().join(format!("devmap-literal-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).expect("store");
    write_corpus(
        &store,
        // A second, clean Go file: a language with no read file at all leaves
        // the analysis `Ok`.
        &["src/gen.go"],
        &[
            (
                "src/gen.go",
                "package tools\n\nfunc Gen() int { return 1 }\n",
            ),
            ("src/ok.go", "package tools\n\nfunc Ok() int { return 2 }\n"),
        ],
        |_| {},
    );
    let changed = rusqlite::Connection::open(&db)
        .unwrap()
        .execute("UPDATE literal_values SET text = CAST(text AS BLOB)", [])
        .unwrap();
    assert!(changed > 0, "the host writes a kernel name");
    let engine = StoreQueryEngine::new(&store);
    let neighbors = engine.neighbors(&["src/lib.rs::entry".to_string()], 20_000, 0.0, 3);
    drop(engine);
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    let neighbors = neighbors.expect("no literal site is read");
    assert!(neighbors[0].callees.shown > 0, "entry calls helper");
    assert!(!carries_corpus_clause(
        neighbors[0].callees.walk_incomplete.as_deref()
    ));
}

/// The Rust walk the clean case above answers without the clause, asked of a
/// store shaped by `shape`: every case here must keep it.
fn rust_walk_keeps_the_clause(
    why: &str,
    shape: impl FnOnce(&mut devmap_analyze::model::AnalysisSummary),
) {
    let store = corpus_with(&["kernels/other.metal"], shape);
    let engine = StoreQueryEngine::new(&store);
    let impact = engine.impact(request("src/lib.rs::helper")).unwrap();
    assert!(impact.shown > 0, "entry calls helper");
    assert!(
        carries_corpus_clause(impact.walk_incomplete.as_deref()),
        "{why}: {:?}",
        impact.walk_incomplete
    );
}

#[test]
fn a_cause_no_file_accounts_for_keeps_the_clause_on_every_walk() {
    rust_walk_keeps_the_clause(
        "a resolver qualification is about the whole corpus, not the Metal file",
        |analysis| analysis.qualify("a resolver rung was switched off"),
    );
}

#[test]
fn a_summary_that_records_no_causes_keeps_the_clause() {
    rust_walk_keeps_the_clause(
        "a summary written before causes were recorded cannot say every cause is a file",
        |analysis| analysis.partial_causes = None,
    );
}

#[test]
fn counts_the_rows_do_not_match_keep_the_clause() {
    rust_walk_keeps_the_clause(
        "a parse failure the generation has no row for is a hole nobody can place",
        |analysis| {
            if let Some(causes) = analysis.partial_causes.as_mut() {
                causes.parse_failed += 1;
            }
        },
    );
}

#[test]
fn a_charged_partial_parse_the_rows_do_not_hold_keeps_the_clause() {
    rust_walk_keeps_the_clause(
        "a charged partial parse with no row is a hole nobody can place",
        |analysis| {
            if let Some(causes) = analysis.partial_causes.as_mut() {
                causes.partial_charged += 1;
            }
        },
    );
}

#[test]
fn unmeasured_discovery_keeps_the_clause() {
    rust_walk_keeps_the_clause(
        "a refusal that was never counted has no row, and could be a Rust file",
        |analysis| {
            if let Some(causes) = analysis.partial_causes.as_mut() {
                causes.discovery_refused = None;
            }
        },
    );
}

#[test]
fn the_recorded_causes_match_the_rows_in_the_clean_case() {
    let store = corpus(&["kernels/other.metal"]);
    let analysis = store.latest_analysis().unwrap().unwrap();
    let causes = analysis
        .partial_causes
        .expect("a partial summary records its causes");
    assert_eq!(
        causes,
        devmap_analyze::model::PartialCauses {
            parse_failed: 1,
            discovery_refused: Some(0),
            ..Default::default()
        },
        "one refused Metal file, discovery measured, nothing corpus-wide"
    );
}
