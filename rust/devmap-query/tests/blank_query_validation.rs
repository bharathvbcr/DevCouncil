//! Blank queries must fail with an explicit validation error across search,
//! semantic search, ask, and ask_evidence — on built stores, unbuilt stores,
//! and filtered queries — while non-blank queries over an empty symbol corpus
//! continue to return empty `Available` results.

use devmap_extract::extract_file;
use devmap_extract::model::Extraction;
use devmap_query::{
    NameQueryFilter, Request, ResolutionAvailability, StoreQueryEngine, ASK_DEFAULT_MIN_CONFIDENCE,
};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

fn store_of(files: &[(&str, &str)]) -> Store {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().unwrap();
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
        )
        .unwrap();
    store
}

fn built_store() -> Store {
    store_of(&[("cache.py", "def cache_lookup(key):\n    return key\n")])
}

fn search_request(query: &str) -> Request<String> {
    Request {
        query: query.to_string(),
        token_budget: 2_000,
        min_confidence: 0.0,
        max_depth: 1,
    }
}

#[test]
fn blank_queries_fail_on_built_store_and_with_filter() {
    let store = built_store();
    let engine = StoreQueryEngine::new(&store);
    let filter = NameQueryFilter::new(&["cache.py".to_string()], &[], &[])
        .unwrap()
        .expect("non-empty filter");

    for blank in ["", "   ", "\t\n"] {
        assert!(
            engine.search(search_request(blank)).is_err(),
            "search({blank:?}) must return Err"
        );
        assert!(
            engine
                .search_filtered(search_request(blank), Some(&filter))
                .is_err(),
            "search_filtered({blank:?}, Some(filter)) must return Err"
        );
        assert!(
            engine.search_semantic(blank, 2_000).is_err(),
            "search_semantic({blank:?}) must return Err"
        );
        assert!(
            engine
                .ask(blank, 2_000, ASK_DEFAULT_MIN_CONFIDENCE)
                .is_err(),
            "ask({blank:?}) must return Err"
        );
        assert!(
            engine
                .ask_evidence(blank, 2_000, ASK_DEFAULT_MIN_CONFIDENCE)
                .is_err(),
            "ask_evidence({blank:?}) must return Err"
        );
    }
}

#[test]
fn blank_queries_fail_on_unbuilt_store() {
    let store = Store::open_in_memory().unwrap();
    let engine = StoreQueryEngine::new(&store);

    for blank in ["", "   "] {
        assert!(
            engine.search(search_request(blank)).is_err(),
            "unbuilt search({blank:?}) must return Err"
        );
        assert!(
            engine.search_semantic(blank, 2_000).is_err(),
            "unbuilt search_semantic({blank:?}) must return Err"
        );
        assert!(
            engine
                .ask(blank, 2_000, ASK_DEFAULT_MIN_CONFIDENCE)
                .is_err(),
            "unbuilt ask({blank:?}) must return Err"
        );
        assert!(
            engine
                .ask_evidence(blank, 2_000, ASK_DEFAULT_MIN_CONFIDENCE)
                .is_err(),
            "unbuilt ask_evidence({blank:?}) must return Err"
        );
    }
}

#[test]
fn non_blank_queries_on_empty_symbol_corpus_stay_available_empty() {
    // A persisted generation with an empty source file has zero symbols.
    let store = store_of(&[("empty.py", "")]);
    let engine = StoreQueryEngine::new(&store);

    let sem = engine.search_semantic("cache_lookup", 2_000).unwrap();
    assert!(matches!(sem.resolution, ResolutionAvailability::Available));
    assert!(sem.items.is_empty());

    let ask = engine
        .ask("cache lookup", 2_000, ASK_DEFAULT_MIN_CONFIDENCE)
        .unwrap();
    assert!(matches!(ask.resolution, ResolutionAvailability::Available));
    assert!(ask.items.is_empty());

    // Blank queries on that same empty-symbol corpus still fail.
    assert!(engine.search_semantic("   ", 2_000).is_err());
    assert!(engine
        .ask("   ", 2_000, ASK_DEFAULT_MIN_CONFIDENCE)
        .is_err());
}
