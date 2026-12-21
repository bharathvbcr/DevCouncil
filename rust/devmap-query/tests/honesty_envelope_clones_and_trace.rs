//! Regression tests for shared `HonestyEnvelope` wiring in `clones` and
//! two-endpoint `trace_between`.

use devmap_extract::extract_file;
use devmap_extract::model::{Extraction, ExtractionEngine, ParseOutcome, SymbolKind};
use devmap_query::{
    HonestyCategory, HonestyCaveat, Request, ResolutionAvailability, StoreQueryEngine,
};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

fn save_store(extractions: Vec<Extraction>) -> Store {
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
        .expect("save generation");
    store
}

/// Generating > 256 near-identical functions triggers LSH bucket overflow
/// (`MAX_LSH_BUCKET = 256`). `clones` must preserve `lsh_incomplete`,
/// `lsh_buckets_skipped`, and `lsh_candidates_affected` while also populating
/// `groups.walk_incomplete` and structured `groups.honesty`.
#[test]
fn clones_with_skipped_lsh_buckets_populates_walk_incomplete_and_honesty() {
    let mut body = String::new();
    for i in 0..270 {
        body.push_str(&format!(
            "def compute_item_{i}(alpha, beta, gamma, delta):\n\
             \x20\x20\x20\x20step1 = alpha + beta + {i}\n\
             \x20\x20\x20\x20step2 = step1 * gamma - delta\n\
             \x20\x20\x20\x20step3 = step2 + alpha * 2\n\
             \x20\x20\x20\x20if step3 > 10:\n\
             \x20\x20\x20\x20\x20\x20\x20\x20return step3 - beta\n\
             \x20\x20\x20\x20return step3 + gamma\n\n"
        ));
    }
    let store = save_store(vec![extract_file("bulk.py", &body)]);
    let engine = StoreQueryEngine::new(&store);

    let report = engine.clones(4_000, None, 1, None).expect("clones");
    assert!(
        report.lsh_incomplete,
        "fixture assumption: 270 near-clones should overflow an LSH bucket"
    );
    assert!(report.lsh_buckets_skipped > 0);
    assert!(report.lsh_candidates_affected > 0);
    assert!(
        report
            .groups
            .walk_incomplete
            .as_deref()
            .is_some_and(|w| w.contains("LSH") && w.contains("bucket")),
        "groups.walk_incomplete must disclose skipped LSH buckets, got {:?}",
        report.groups.walk_incomplete
    );
    assert!(
        report.groups.honesty.caveats.iter().any(|caveat| matches!(
            caveat,
            HonestyCaveat::WalkCap {
                count: Some(c),
                ..
            } if *c == report.lsh_buckets_skipped
        )),
        "groups.honesty must carry a WalkCap caveat for skipped LSH buckets, got {:?}",
        report.groups.honesty
    );
}

/// A corpus with pattern-recovered files (`ParseOutcome::Fallback`) marks the
/// analysis `Partial`. `clones` must surface that degradation in
/// `groups.walk_incomplete` and `groups.honesty`.
#[test]
fn clones_with_pattern_recovered_corpus_populates_walk_incomplete_and_honesty() {
    let clean = extract_file(
        "clean.py",
        "def alpha(x, y):\n    total = x + y\n    return total * 2\n",
    );
    let mut fallback = extract_file("legacy.cob", "IDENTIFICATION DIVISION.\n");
    fallback.engine = ExtractionEngine::RegexFallback {
        requested_language: "cobol".to_string(),
    };
    fallback.parse_outcome = ParseOutcome::Fallback {
        reason: "no grammar linked for cobol".to_string(),
    };
    if let Some(sym) = fallback.symbols.first_mut() {
        sym.kind = SymbolKind::File;
    }

    let store = save_store(vec![clean, fallback]);
    let engine = StoreQueryEngine::new(&store);

    let report = engine.clones(4_000, None, 1, None).expect("clones");
    assert!(
        report
            .groups
            .walk_incomplete
            .as_deref()
            .is_some_and(|w| w.contains("pattern-recovered") || w.contains("partial")),
        "groups.walk_incomplete must disclose partial/pattern-recovered corpus, got {:?}",
        report.groups.walk_incomplete
    );
    assert!(
        report
            .groups
            .honesty
            .caveats
            .iter()
            .any(|c| c.category() == HonestyCategory::ParseFailure),
        "groups.honesty must include a ParseFailure caveat for pattern-recovered corpus, got {:?}",
        report.groups.honesty
    );
}

/// Two-endpoint `trace_between` must populate structured `response.honesty` and
/// `response.walk_incomplete` when `PathSearch::Exhausted` truncates the search.
#[test]
fn trace_between_exhausted_populates_structured_honesty() {
    let source = "\
def step_a():
    return step_b()

def step_b():
    return step_c()

def step_c():
    return step_d()

def step_d():
    return 42
";
    let store = save_store(vec![extract_file("chain.py", source)]);
    let engine = StoreQueryEngine::new(&store);

    let response = engine
        .trace_between(Request {
            query: (
                "chain.py::step_a".to_string(),
                "chain.py::step_d".to_string(),
            ),
            token_budget: 2_000,
            min_confidence: 0.0,
            max_depth: 1,
        })
        .expect("trace_between");
    assert!(
        matches!(
            response.resolution,
            ResolutionAvailability::Unavailable { .. }
        ),
        "depth-1 trace over a 3-hop chain must be Unavailable (exhausted), got {:?}",
        response.resolution
    );
    assert!(
        response.walk_incomplete.is_some(),
        "exhausted trace_between must populate walk_incomplete, got {:?}",
        response.walk_incomplete
    );
    assert!(
        !response.honesty.is_empty(),
        "exhausted trace_between must populate structured honesty, got {:?}",
        response.honesty
    );
    assert!(
        response
            .honesty
            .caveats
            .iter()
            .any(|c| matches!(c, HonestyCaveat::DepthStop { depth: 1, .. })),
        "exhausted depth-1 trace_between must emit DepthStop(1), got {:?}",
        response.honesty
    );

    // Control: sufficient depth finds the path with an empty honesty summary.
    let found = engine
        .trace_between(Request {
            query: (
                "chain.py::step_a".to_string(),
                "chain.py::step_d".to_string(),
            ),
            token_budget: 2_000,
            min_confidence: 0.0,
            max_depth: 5,
        })
        .expect("trace_between found");
    assert!(matches!(
        found.resolution,
        ResolutionAvailability::Available
    ));
    assert!(
        found.honesty.is_empty(),
        "clean found path should have empty honesty: {:?}",
        found.honesty
    );
    assert!(found.walk_incomplete.is_none());
}
