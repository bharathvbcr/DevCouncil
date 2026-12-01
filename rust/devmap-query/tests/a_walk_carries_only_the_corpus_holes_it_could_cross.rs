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
use devmap_store::{GenerationWriteOpts, Store};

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
    let mut extractions = vec![
        extract_file("src/lib.rs", HOST),
        extract_file("kernels/k.metal", KERNELS),
        extract_file("kernels/other.metal", OTHER_KERNELS),
        extract_file("src/other.rs", OTHER_RUST),
    ];
    for extraction in &mut extractions {
        if refused.contains(&extraction.file_path.as_str()) {
            refuse(extraction);
        }
    }
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().expect("in-memory store");
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
        )
        .expect("generation writes");
    store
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
