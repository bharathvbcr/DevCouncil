use devmap_extract::extract_file;
use devmap_query::{IndexState, Request, StoreQueryEngine};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

fn req(query: &str, budget: u32) -> Request<String> {
    Request {
        query: query.to_string(),
        token_budget: budget,
        min_confidence: 0.0,
        max_depth: 1,
    }
}

#[test]
fn unbuilt_store_short_circuits_all_readiness_gated_queries() {
    let dir =
        std::env::temp_dir().join(format!("devmap-query-unbuilt-gate-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join(".devmap").join("devmap.sqlite");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();

    // Open an empty store with 0 built generations.
    let store = Store::open(&db_path).unwrap();
    assert_eq!(store.latest_generation_id().unwrap(), None);

    let engine = StoreQueryEngine::new(&store);

    // 1. dependencies_at_rung (file path target)
    let deps = engine
        .dependencies_at_rung(req("src/nonexistent.rs", 1_000), None, None)
        .unwrap();
    assert_eq!(deps.index_state, IndexState::Unbuilt);
    assert_eq!(
        deps.recovery_action.as_ref().map(|r| r.command.as_str()),
        Some("devmap build --manifest")
    );
    let deps_json = serde_json::to_value(&deps).unwrap();
    assert_eq!(deps_json["index_state"], "unbuilt");
    assert_eq!(
        deps_json["recovery_action"]["command"],
        "devmap build --manifest"
    );

    // 2. dependencies_at_rung (symbol target — routes through symbol_dependencies)
    let sym = engine
        .dependencies_at_rung(req("missing_symbol", 1_000), None, None)
        .unwrap();
    assert_eq!(sym.index_state, IndexState::Unbuilt);
    assert_eq!(
        sym.recovery_action.as_ref().map(|r| r.command.as_str()),
        Some("devmap build --manifest")
    );

    // 3. skeleton
    let skel = engine.skeleton("src/nonexistent.rs", 1_000).unwrap();
    assert_eq!(skel.index_state, IndexState::Unbuilt);
    assert_eq!(
        skel.recovery_action.as_ref().map(|r| r.command.as_str()),
        Some("devmap build --manifest")
    );
    assert!(skel.items.is_empty());

    // 4. literals
    let lits = engine.literals("some-literal", false, 1_000).unwrap();
    assert_eq!(lits.index_state, IndexState::Unbuilt);
    assert_eq!(
        lits.recovery_action.as_ref().map(|r| r.command.as_str()),
        Some("devmap build --manifest")
    );
    assert!(lits.items.is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ready_response_omits_recovery_action_from_json() {
    let extractions = vec![extract_file("src/lib.rs", "pub fn alpha() -> i32 { 42 }\n")];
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

    let engine = StoreQueryEngine::new(&store);
    let deps = engine
        .dependencies_at_rung(req("src/lib.rs", 4_000), None, None)
        .unwrap();
    assert_eq!(deps.index_state, IndexState::Ready);
    assert!(deps.recovery_action.is_none());

    let json = serde_json::to_value(&deps).unwrap();
    assert_eq!(json["index_state"], "ready");
    assert!(
        !json.as_object().unwrap().contains_key("recovery_action"),
        "recovery_action must be omitted from JSON when index_state is ready: {json}"
    );

    let skel = engine.skeleton("src/lib.rs", 4_000).unwrap();
    assert_eq!(skel.index_state, IndexState::Ready);
    let skel_json = serde_json::to_value(&skel).unwrap();
    assert_eq!(skel_json["index_state"], "ready");
    assert!(
        !skel_json
            .as_object()
            .unwrap()
            .contains_key("recovery_action"),
        "skeleton recovery_action must be omitted when ready: {skel_json}"
    );

    let lits = engine.literals("42", false, 4_000).unwrap();
    assert_eq!(lits.index_state, IndexState::Ready);
    let lits_json = serde_json::to_value(&lits).unwrap();
    assert_eq!(lits_json["index_state"], "ready");
    assert!(
        !lits_json
            .as_object()
            .unwrap()
            .contains_key("recovery_action"),
        "literals recovery_action must be omitted when ready: {lits_json}"
    );
}
