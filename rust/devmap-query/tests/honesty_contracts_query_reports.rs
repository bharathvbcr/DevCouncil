//! Regression tests for typed honesty contracts in `ast`, `literals`, and `explore`.

use devmap_extract::extract_file;
use devmap_extract::model::{Extraction, ExtractionEngine, ParseOutcome, SymbolKind};
use devmap_query::ast::{ast_facets, ast_query, AstFilter};
use devmap_query::StoreQueryEngine;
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

fn degraded_corpus() -> Vec<Extraction> {
    let clean = extract_file(
        "src/app.py",
        "def alpha():\n    return 'hello_world'\n\ndef beta():\n    return alpha()\n",
    );
    let mut fallback = extract_file("legacy/prog.cob", "IDENTIFICATION DIVISION.\n");
    fallback.engine = ExtractionEngine::RegexFallback {
        requested_language: "cobol".to_string(),
    };
    fallback.parse_outcome = ParseOutcome::Fallback {
        reason: "no grammar linked for cobol".to_string(),
    };
    if let Some(sym) = fallback.symbols.first_mut() {
        sym.kind = SymbolKind::File;
    }

    let mut failed = extract_file("src/broken.py", "def broken(:\n    pass\n");
    failed.parse_outcome = ParseOutcome::Failed {
        reason: "syntax error".to_string(),
    };

    vec![clean, fallback, failed]
}

#[test]
fn ast_query_and_facets_emit_honesty_and_freshness_on_degraded_store_even_when_empty() {
    let store = save_store(degraded_corpus());

    // Empty match list against a degraded store must still disclose freshness and honesty.
    let answer = ast_query(
        &store,
        &AstFilter {
            query: "definitely_nonexistent_symbol".to_string(),
            limit: 20,
            ..Default::default()
        },
    )
    .expect("ast_query");
    assert_eq!(answer["total"], 0);
    assert!(
        answer.get("source_freshness").is_some(),
        "ast_query must emit source_freshness: {answer}"
    );
    assert!(
        answer
            .get("walk_incomplete")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.is_empty()),
        "ast_query on degraded store must emit walk_incomplete: {answer}"
    );
    assert!(
        answer["honesty"]["caveats"]
            .as_array()
            .is_some_and(|c| !c.is_empty()),
        "ast_query on degraded store must emit honesty.caveats: {answer}"
    );

    let facets = ast_facets(&store).expect("ast_facets");
    assert!(
        facets.get("source_freshness").is_some(),
        "ast_facets must emit source_freshness: {facets}"
    );
    assert!(
        facets
            .get("walk_incomplete")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.is_empty()),
        "ast_facets on degraded store must emit walk_incomplete: {facets}"
    );
    assert!(
        facets["honesty"]["caveats"]
            .as_array()
            .is_some_and(|c| !c.is_empty()),
        "ast_facets on degraded store must emit honesty.caveats: {facets}"
    );
}

#[test]
fn literals_emits_honesty_and_freshness_on_degraded_store_even_when_empty() {
    let store = save_store(degraded_corpus());
    let engine = StoreQueryEngine::new(&store);

    let report = engine
        .literals("definitely_nonexistent_literal", false, 2_000)
        .expect("literals");
    let json = serde_json::to_value(&report).expect("serialize LiteralReport");

    assert_eq!(json["total"], 0);
    assert!(
        json.get("source_freshness").is_some(),
        "LiteralReport must emit source_freshness: {json}"
    );
    assert!(
        json.get("walk_incomplete")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.is_empty()),
        "LiteralReport on degraded store must emit walk_incomplete even on empty results: {json}"
    );
    assert!(
        json["honesty"]["caveats"]
            .as_array()
            .is_some_and(|c| !c.is_empty()),
        "LiteralReport on degraded store must emit honesty.caveats: {json}"
    );
}

#[test]
fn explore_rolls_up_top_level_completeness_honesty_and_freshness() {
    // Build a chain with many callers so inner definitions, callers, or blast_radius truncate/stop.
    let mut src = String::from(
        "def target_fn():\n    return 1\n\ndef target_fn_two():\n    return target_fn()\n",
    );
    for i in 0..12 {
        src.push_str(&format!(
            "def caller_{i}():\n    return target_fn() + {i}\n"
        ));
    }
    let mut degraded = degraded_corpus();
    degraded.push(extract_file("src/chain.py", &src));
    let store = save_store(degraded);
    let engine = StoreQueryEngine::new(&store);

    // Limit=1 with 2 matching `target_fn` definitions forces definitions.truncated = true.
    let report = engine
        .explore("target_fn", 1, 2_000, 0.0, 1)
        .expect("explore");
    let json = serde_json::to_value(&report).expect("serialize ExploreReport");

    assert_eq!(
        json.get("truncated"),
        Some(&serde_json::json!(true)),
        "ExploreReport must roll up top-level truncated=true when definitions are truncated: {json}"
    );
    assert!(
        json.get("source_freshness").is_some(),
        "ExploreReport must emit top-level source_freshness: {json}"
    );
    assert!(
        json.get("walk_incomplete")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.is_empty()),
        "ExploreReport must roll up top-level walk_incomplete from inner responses: {json}"
    );
    assert!(
        json["honesty"]["caveats"]
            .as_array()
            .is_some_and(|c| !c.is_empty()),
        "ExploreReport must roll up top-level honesty.caveats: {json}"
    );
}
