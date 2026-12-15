//! Verification of plain-language miss prose, inline near-match candidates,
//! scoped trace endpoint diagnostics, and single-term search/semantic/ask
//! recovery notes.

use devmap_extract::extract_file;
use devmap_query::{IndexState, Request, ResolutionAvailability, StoreQueryEngine};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

fn build_store() -> Store {
    let extractions = vec![
        extract_file(
            "auth.py",
            "def validate_token():\n    return True\n\n\
             def validate_session():\n    return validate_token()\n\n\
             def validate_header():\n    return validate_session()\n\n\
             def validate_cookie():\n    return validate_header()\n\n\
             def login_user():\n    return validate_cookie()\n",
        ),
        extract_file(
            "billing.py",
            "def charge_card():\n    return 1\n\n\
             def refund_card():\n    return charge_card()\n",
        ),
    ];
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

fn req(query: &str, max_depth: usize) -> Request<String> {
    Request {
        query: query.to_string(),
        token_budget: 10_000,
        min_confidence: 0.0,
        max_depth,
    }
}

fn unavailable_reason(resolution: &ResolutionAvailability) -> &str {
    match resolution {
        ResolutionAvailability::Unavailable { reason } => reason.as_str(),
        other => panic!("expected Unavailable, got {other:?}"),
    }
}

#[test]
fn symbol_dependencies_impact_and_trace_misses_give_plain_prose_candidates_and_search_hint() {
    let store = build_store();
    let engine = StoreQueryEngine::new(&store);

    for (label, resolution) in [
        (
            "dependencies",
            engine
                .dependencies(req("validate_tokn", 3))
                .unwrap()
                .resolution,
        ),
        (
            "impact",
            engine.impact(req("validate_tokn", 3)).unwrap().resolution,
        ),
        (
            "trace",
            engine.trace(req("validate_tokn", 3)).unwrap().resolution,
        ),
        (
            "impact_layered",
            engine
                .impact_layered(req("validate_tokn", 3))
                .unwrap()
                .edges
                .resolution,
        ),
    ] {
        let reason = unavailable_reason(&resolution);
        assert!(
            !reason.contains("has no indexed traversal start"),
            "{label} still used internal jargon: {reason}"
        );
        assert!(
            reason.contains("validate_tokn is not indexed"),
            "{label} should state symbol is not indexed: {reason}"
        );
        assert!(
            reason.contains("auth.py::validate_token"),
            "{label} should include close file::symbol match: {reason}"
        );
        assert!(
            reason.contains("devmap_search"),
            "{label} should suggest devmap_search: {reason}"
        );
    }

    // Cap inline candidates at 3 even when 4+ symbols share a prefix.
    let prefix_miss = engine.impact(req("validate", 3)).unwrap();
    let reason = unavailable_reason(&prefix_miss.resolution);
    let close_part = reason
        .split("Close matches: ")
        .nth(1)
        .expect("Close matches section")
        .split(". Try devmap_search")
        .next()
        .unwrap();
    assert_eq!(
        close_part.split(", ").count(),
        3,
        "expected at most 3 inline candidates: {reason}"
    );
}

#[test]
fn unbuilt_store_symbol_dependencies_keeps_existing_error_branch() {
    let store = Store::open_in_memory().expect("empty store");
    let engine = StoreQueryEngine::new(&store);
    let answer = engine.dependencies(req("validate_tokn", 3)).unwrap();
    // The zero-generation branch is #129's pre-query readiness gate, which
    // answers before any symbol lookup: the uniform "not built" refusal with a
    // typed `Unbuilt` state and a recovery command, never near-match prose
    // computed from an index that does not exist.
    assert_eq!(
        unavailable_reason(&answer.resolution),
        "no persisted generation is available; the code index has not been built yet"
    );
    assert_eq!(answer.index_state, IndexState::Unbuilt);
    assert!(answer.recovery_action.is_some(), "{answer:?}");
}

#[test]
fn trace_between_distinguishes_missing_endpoints_disconnected_nodes_and_uses_max_depth() {
    let store = build_store();
    let engine = StoreQueryEngine::new(&store);

    let pair = |from: &str, to: &str, max_depth: usize| Request {
        query: (from.to_string(), to.to_string()),
        token_budget: 10_000,
        min_confidence: 0.0,
        max_depth,
    };

    // Missing `from` endpoint names `from` with inline candidates + devmap_search.
    let missing_from = engine
        .trace_between(pair("login_usr", "validate_token", 5))
        .unwrap();
    let reason = unavailable_reason(&missing_from.resolution);
    assert!(reason.contains("source endpoint"), "{reason}");
    assert!(reason.contains("login_usr is not indexed"), "{reason}");
    assert!(reason.contains("auth.py::login_user"), "{reason}");
    assert!(reason.contains("devmap_search"), "{reason}");
    assert!(!reason.contains("no indexed path"), "{reason}");

    // Missing `to` endpoint names `to` with inline candidates + devmap_search.
    let missing_to = engine
        .trace_between(pair("login_user", "validate_tokn", 5))
        .unwrap();
    let reason = unavailable_reason(&missing_to.resolution);
    assert!(reason.contains("target endpoint"), "{reason}");
    assert!(reason.contains("validate_tokn is not indexed"), "{reason}");
    assert!(reason.contains("auth.py::validate_token"), "{reason}");
    assert!(reason.contains("devmap_search"), "{reason}");
    assert!(!reason.contains("no indexed path"), "{reason}");

    // Both endpoints missing names both with close matches + devmap_search.
    let missing_both = engine
        .trace_between(pair("login_usr", "charge_crd", 5))
        .unwrap();
    let reason = unavailable_reason(&missing_both.resolution);
    assert!(
        reason.contains("neither \"login_usr\" nor \"charge_crd\" is indexed"),
        "{reason}"
    );
    assert!(reason.contains("auth.py::login_user"), "{reason}");
    assert!(reason.contains("billing.py::charge_card"), "{reason}");
    assert!(reason.contains("devmap_search"), "{reason}");

    // Both endpoints indexed, disconnected -> "no indexed path".
    let disconnected = engine
        .trace_between(pair("login_user", "charge_card", 5))
        .unwrap();
    let reason = unavailable_reason(&disconnected.resolution);
    assert!(reason.contains("no indexed path"), "{reason}");

    // Depth exhaustion mentions `depth`, never `max_depth` or CLI `--depth`.
    let exhausted = engine
        .trace_between(pair("login_user", "validate_token", 1))
        .unwrap();
    let reason = unavailable_reason(&exhausted.resolution);
    assert!(reason.contains("depth"), "{reason}");
    assert!(!reason.contains("max_depth"), "{reason}");
    assert!(!reason.contains("--depth"), "{reason}");
}

#[test]
fn single_term_zero_result_search_semantic_and_ask_populate_note_without_walk_incomplete() {
    let store = build_store();
    let engine = StoreQueryEngine::new(&store);

    // 1. Keyword search single-term miss
    let kw = engine.search(req("zzzznotpresent", 3)).unwrap();
    assert_eq!(kw.total, 0);
    assert_eq!(kw.walk_incomplete, None);
    let kw_note = kw.note.as_deref().expect("single-term search note");
    assert!(kw_note.contains("does not read file contents"), "{kw_note}");
    assert!(kw_note.contains("devmap_literals"), "{kw_note}");

    // 2. Semantic search single-term miss
    let sem = engine.search_semantic("zzzznotpresent", 10_000).unwrap();
    assert_eq!(sem.total, 0);
    assert_eq!(sem.walk_incomplete, None);
    let sem_note = sem.note.as_deref().expect("single-term semantic note");
    assert!(
        sem_note.contains("does not read file contents"),
        "{sem_note}"
    );
    assert!(sem_note.contains("devmap_literals"), "{sem_note}");

    // 3. Ask single-term miss
    let ask = engine.ask("zzzznotpresent", 10_000, 0.0).unwrap();
    assert_eq!(ask.total, 0);
    assert_eq!(ask.walk_incomplete, None);
    let ask_note = ask.note.as_deref().expect("single-term ask note");
    assert!(ask_note.contains("does not read file bodies"), "{ask_note}");
    assert!(ask_note.contains("devmap_literals"), "{ask_note}");

    // Multi-term miss keeps walk_incomplete and leaves note None.
    let multi = engine.search(req("zzzznotpresent yyyyabsent", 3)).unwrap();
    assert_eq!(multi.total, 0);
    assert!(multi.walk_incomplete.is_some());
    assert_eq!(multi.note, None);
}
