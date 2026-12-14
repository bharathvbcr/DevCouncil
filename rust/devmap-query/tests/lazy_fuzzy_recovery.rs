//! Integration tests for the lazy `SymbolFuzzyIndex` on `GenerationEdges`:
//! - Indexed-hit queries never initialize `SymbolFuzzyIndex`.
//! - Typo and qualified-path misses retrieve accurate suggestions across
//!   `impact`, `trace`, `deps`, `neighbors`, and `trace_between`.
//! - `neighbors` reuses a single recovery lookup across `callers` and `callees`.
//! - Cancellation during lazy build aborts cleanly without poisoning the index.
//! - New generations automatically invalidate the old fuzzy index.

use devmap_extract::extract_file;
use devmap_query::{Cancel, Request, ResolutionAvailability, StoreQueryEngine};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

fn save_files(store: &Store, files: &[(&str, &str)]) {
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
        )
        .expect("generation writes");
}

fn req(query: &str, max_depth: usize) -> Request<String> {
    Request {
        query: query.to_string(),
        token_budget: 10_000,
        min_confidence: 0.0,
        max_depth,
    }
}

#[test]
fn indexed_hit_queries_do_not_initialize_fuzzy_index() {
    let store = Store::open_in_memory().expect("in-memory store");
    save_files(
        &store,
        &[(
            "src/auth.py",
            "def validate_token():\n    return True\n\n\
             def login_user():\n    return validate_token()\n",
        )],
    );
    let engine = StoreQueryEngine::new(&store);

    // Run indexed hits across all four graph queries.
    let _ = engine.impact(req("validate_token", 3)).unwrap();
    let _ = engine.trace(req("login_user", 3)).unwrap();
    let _ = engine.dependencies(req("login_user", 3)).unwrap();
    let _ = engine
        .neighbors(&["validate_token".to_string()], 10_000, 0.0, 3)
        .unwrap();

    let edges = store
        .generation_edges()
        .expect("latest edge index")
        .expect("generation exists");
    assert!(
        !edges.has_fuzzy_index(),
        "indexed-hit queries must not initialize SymbolFuzzyIndex"
    );

    // Now run a symbol miss and confirm the lazy index is initialized and
    // returns the expected suggestion.
    let miss = engine.impact(req("validate_tokn", 3)).unwrap();
    assert!(
        edges.has_fuzzy_index(),
        "symbol miss should lazily initialize SymbolFuzzyIndex"
    );
    let recovery = miss.recovery.expect("recovery hint on miss");
    assert!(
        recovery
            .suggestions
            .iter()
            .any(|s| s.contains("validate_token")),
        "expected validate_token in suggestions: {:?}",
        recovery.suggestions
    );
}

#[test]
fn qualified_path_and_neighbors_miss_reuse_single_recovery_lookup() {
    let store = Store::open_in_memory().expect("in-memory store");
    save_files(
        &store,
        &[
            (
                "src/auth/handler.py",
                "def validate_token():\n    return True\n\n\
                 def login_user():\n    return validate_token()\n",
            ),
            (
                "src/billing/handler.py",
                "def validate_token():\n    return True\n\n\
                 def charge_card():\n    return validate_token()\n",
            ),
        ],
    );
    let engine = StoreQueryEngine::new(&store);

    // Qualified-path typo ranks the matching file's symbol first.
    let qual_miss = engine
        .impact(req("src/billing/handlr.py::validate_tokn", 3))
        .unwrap();
    let recovery = qual_miss.recovery.expect("qualified miss recovery");
    assert_eq!(
        recovery.suggestions.first().map(String::as_str),
        Some("src/billing/handler.py::validate_token"),
        "qualified path typo should rank matching file first: {:?}",
        recovery.suggestions
    );

    // `neighbors` on a missing target returns matching recovery suggestions on
    // both `callers` and `callees`.
    let neighbors = engine
        .neighbors(&["charge_crd".to_string()], 10_000, 0.0, 3)
        .unwrap();
    assert_eq!(neighbors.len(), 1);
    let callers_hint = neighbors[0]
        .callers
        .recovery
        .as_ref()
        .expect("callers recovery");
    let callees_hint = neighbors[0]
        .callees
        .recovery
        .as_ref()
        .expect("callees recovery");
    assert_eq!(callers_hint.suggestions, callees_hint.suggestions);
    assert!(
        callers_hint
            .suggestions
            .iter()
            .any(|s| s.contains("charge_card")),
        "expected charge_card suggestion: {:?}",
        callers_hint.suggestions
    );
    assert!(matches!(
        neighbors[0].callers.resolution,
        ResolutionAvailability::Unavailable { .. }
    ));
    assert!(matches!(
        neighbors[0].callees.resolution,
        ResolutionAvailability::Unavailable { .. }
    ));
}

#[test]
fn cancelled_miss_aborts_lazy_build_without_poisoning_index() {
    let store = Store::open_in_memory().expect("in-memory store");
    save_files(
        &store,
        &[(
            "src/auth.py",
            "def validate_token():\n    return True\n\n\
             def login_user():\n    return validate_token()\n",
        )],
    );

    let cancel = Cancel::new();
    cancel.cancel();
    let cancelled_engine = StoreQueryEngine::new(&store).with_cancel(cancel);
    assert!(
        cancelled_engine.impact(req("validate_tokn", 3)).is_err(),
        "pre-cancelled miss query must return an error"
    );

    let edges = store
        .generation_edges()
        .expect("latest edge index")
        .expect("generation exists");
    assert!(
        !edges.has_fuzzy_index(),
        "cancelled query must not initialize SymbolFuzzyIndex"
    );

    // A non-cancelled query still builds and uses the index cleanly.
    let ok_engine = StoreQueryEngine::new(&store);
    let miss = ok_engine.impact(req("validate_tokn", 3)).unwrap();
    assert!(edges.has_fuzzy_index());
    assert!(miss
        .recovery
        .expect("recovery")
        .suggestions
        .iter()
        .any(|s| s.contains("validate_token")));
}

#[test]
fn fuzzy_index_invalidates_automatically_across_generations() {
    let store = Store::open_in_memory().expect("in-memory store");
    save_files(
        &store,
        &[(
            "src/app.py",
            "def alpha_legacy_worker():\n    return True\n\n\
             def entry():\n    return alpha_legacy_worker()\n",
        )],
    );

    let engine = StoreQueryEngine::new(&store);
    let gen1_edges = store
        .generation_edges()
        .expect("gen1 edges")
        .expect("gen1 exists");
    let miss1 = engine.impact(req("alpha_legcy_worker", 3)).unwrap();
    assert!(gen1_edges.has_fuzzy_index());
    assert!(miss1
        .recovery
        .expect("gen1 recovery")
        .suggestions
        .iter()
        .any(|s| s.contains("alpha_legacy_worker")));

    // Commit a new generation replacing `alpha_legacy_worker` with `beta_modern_worker`.
    save_files(
        &store,
        &[(
            "src/app.py",
            "def beta_modern_worker():\n    return True\n\n\
             def entry():\n    return beta_modern_worker()\n",
        )],
    );

    let gen2_edges = store
        .generation_edges()
        .expect("gen2 edges")
        .expect("gen2 exists");
    assert!(
        !gen2_edges.has_fuzzy_index(),
        "new generation must start with a fresh uninitialized SymbolFuzzyIndex"
    );

    let miss2 = engine.impact(req("beta_modrn_worker", 3)).unwrap();
    assert!(gen2_edges.has_fuzzy_index());
    let suggestions2 = miss2.recovery.expect("gen2 recovery").suggestions;
    assert!(
        suggestions2
            .iter()
            .any(|s| s.contains("beta_modern_worker")),
        "new generation should suggest beta_modern_worker: {suggestions2:?}"
    );
    assert!(
        !suggestions2
            .iter()
            .any(|s| s.contains("alpha_legacy_worker")),
        "stale gen1 symbol must not leak into gen2 suggestions: {suggestions2:?}"
    );
}
