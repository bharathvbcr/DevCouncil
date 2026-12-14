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

#[test]
fn typed_cypher_routes_and_api_impact_stamp_health_coverage_and_edge_metadata() {
    use devmap_analyze::model::AnalysisStatus;
    use devmap_query::api_routes::ScanBudget;

    let dir = std::env::temp_dir().join(format!(
        "devmap-typed-cypher-routes-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let server_src = "import express from 'express';\n\
const app = express();\n\
function helper() { return { ok: true }; }\n\
function listItems(req, res) { return res.json(helper()); }\n\
app.get('/api/items', listItems);\n";
    std::fs::write(dir.join("server.js"), server_src).unwrap();

    let extractions = vec![extract_file("server.js", server_src)];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let clean_analysis = devmap_analyze::analyze(&extractions, &resolution);

    let save_with_status = |status: AnalysisStatus| -> Store {
        let mut analysis = clean_analysis.clone();
        analysis.status = status;
        let store = Store::open_in_memory().unwrap();
        let opts = GenerationWriteOpts {
            repo_root: Some(dir.to_string_lossy().into_owned()),
            ..Default::default()
        };
        store
            .save_generation_with_opts(&extractions, &resolution, &analysis, opts)
            .unwrap();
        store
    };

    let budget = ScanBudget::default();

    // 1. Healthy store: Ready, no recovery_action, no walk_incomplete, edge metadata present,
    //    zero-consumer api_impact reports `none_observed`.
    let clean_store = save_with_status(AnalysisStatus::Ok);
    let clean_engine = StoreQueryEngine::new(&clean_store);

    let cypher = clean_engine
        .cypher("MATCH (a)-[r:calls]->(b) RETURN a, r, b LIMIT 50", 50)
        .unwrap();
    assert!(cypher.ok);
    assert_eq!(cypher.index_state, IndexState::Ready);
    assert!(cypher.recovery_action.is_none());
    assert!(cypher.walk_incomplete.is_none());
    assert!(!cypher.rows.is_empty(), "expected call edge row");
    for row in &cypher.rows {
        assert!(row.confidence.is_some(), "missing confidence: {row:?}");
        assert!(
            row.resolution_kind.is_some(),
            "missing resolution_kind: {row:?}"
        );
        assert!(
            row.resolution_source.is_some(),
            "missing resolution_source: {row:?}"
        );
    }

    let routes = clean_engine
        .routes(&dir, &budget, None, Some(4_000))
        .unwrap();
    assert_eq!(routes.index_state, IndexState::Ready);
    assert!(routes.recovery_action.is_none());
    assert!(routes.walk_incomplete.is_none());
    assert_eq!(routes.count, 1);

    let impact = clean_engine
        .api_impact(&dir, &budget, "/api/items")
        .unwrap();
    assert_eq!(impact.index_state, IndexState::Ready);
    assert!(impact.recovery_action.is_none());
    assert!(impact.walk_incomplete.is_none());
    assert!(impact.found);
    assert_eq!(impact.risk, "none_observed");

    // 2. Partial and timed-out stores: Degraded (preserved by StoreQueryEngine::exit),
    //    recovery_action + walk_incomplete set, and zero-consumer api_impact downgraded to unknown.
    for (status, needle) in [
        (
            AnalysisStatus::Partial {
                reason: "1 file failed to parse".to_string(),
            },
            "the analysis is partial: 1 file failed to parse",
        ),
        (
            AnalysisStatus::Timeout {
                reason: "analysis timed out at 5s".to_string(),
            },
            "the analysis timed out: analysis timed out at 5s",
        ),
    ] {
        let degraded_store = save_with_status(status);
        let degraded_engine = StoreQueryEngine::new(&degraded_store);

        let cypher = degraded_engine
            .cypher("MATCH (a)-[r:calls]->(b) RETURN a, b LIMIT 50", 50)
            .unwrap();
        assert_eq!(cypher.index_state, IndexState::Degraded);
        assert!(cypher.recovery_action.is_some());
        assert_eq!(cypher.walk_incomplete.as_deref(), Some(needle));

        let routes = degraded_engine
            .routes(&dir, &budget, None, Some(4_000))
            .unwrap();
        assert_eq!(routes.index_state, IndexState::Degraded);
        assert!(routes.recovery_action.is_some());
        assert_eq!(routes.walk_incomplete.as_deref(), Some(needle));

        let impact = degraded_engine
            .api_impact(&dir, &budget, "/api/items")
            .unwrap();
        assert_eq!(impact.index_state, IndexState::Degraded);
        assert!(impact.recovery_action.is_some());
        assert_eq!(impact.walk_incomplete.as_deref(), Some(needle));
        assert!(impact.found);
        assert_eq!(
            impact.risk, "unknown",
            "incomplete corpus analysis must downgrade zero-consumer risk to unknown"
        );
        assert!(impact
            .risk_reason
            .contains("corpus analysis was incomplete"));
    }

    // 3. Stale store: source file modified after build + status records fresh=false.
    std::fs::write(
        dir.join("server.js"),
        format!("{server_src}\n// modified\n"),
    )
    .unwrap();
    let _ = clean_store.status("in-memory").unwrap();

    let stale_cypher = clean_engine
        .cypher("MATCH (a) RETURN a LIMIT 5", 5)
        .unwrap();
    assert_eq!(stale_cypher.index_state, IndexState::Stale);
    assert!(stale_cypher.recovery_action.is_some());
    assert_eq!(stale_cypher.source_freshness.fresh, Some(false));

    let stale_routes = clean_engine
        .routes(&dir, &budget, None, Some(4_000))
        .unwrap();
    assert_eq!(stale_routes.index_state, IndexState::Stale);
    assert!(stale_routes.recovery_action.is_some());
    assert_eq!(stale_routes.source_freshness.fresh, Some(false));

    let stale_impact = clean_engine
        .api_impact(&dir, &budget, "/api/items")
        .unwrap();
    assert_eq!(stale_impact.index_state, IndexState::Stale);
    assert!(stale_impact.recovery_action.is_some());
    assert_eq!(stale_impact.source_freshness.fresh, Some(false));

    let _ = std::fs::remove_dir_all(&dir);
}
