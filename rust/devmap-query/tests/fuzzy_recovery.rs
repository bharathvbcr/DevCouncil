//! Integration tests verifying structured `recovery` hints backed by the
//! persisted trigram index across all 7 built-index miss surfaces:
//!
//! 1. `dependencies` (`symbol_not_indexed`)
//! 2. `impact` / `trace` (`traversal_start_not_indexed`)
//! 3. `trace_between` (`missing_from_endpoint`, `missing_to_endpoint`,
//!    `missing_endpoints`, `no_indexed_path`, `depth_exhausted` with `max_depth`)
//! 4. `skeleton` (`file_not_in_index`)
//! 5. `literals` (`no_exact_literal_match`, `no_literal_match`, secret redaction)
//! 6. single-term `search`, `search_semantic`, `ask` (`no_matches` with
//!    `walk_incomplete == None`)
//! 7. `api_impact` (`route_not_found`) & `cypher` (7 clause-specific syntax
//!    errors + `unknown_relationship`)

use devmap_extract::extract_file;
use devmap_query::{Request, SkeletonPresence, StoreQueryEngine};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};
use std::path::{Path, PathBuf};

const AUTH_RS: &str = r#"
pub fn verify_bearer_token(raw: &str) -> bool {
    let tag = "auth.token.verified";
    let _ = (raw, tag);
    check_signature(raw)
}

pub fn check_signature(raw: &str) -> bool {
    raw.len() > 4
}

pub fn entry_handler(raw: &str) -> bool {
    verify_bearer_token(raw)
}

pub fn isolated_worker() -> &'static str {
    "worker.heartbeat.ok"
}
"#;

const PAYMENTS_RS: &str = r#"
pub fn reconcile_invoice_ledger() -> &'static str {
    "billing.invoice.reconciled"
}
"#;

const SECRET_ENV: &str = r#"
API_KEY="sk_live_never_suggest_this_secret_999"
"#;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "devmap-fuzzy-recovery-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn build_fixture_store(root: &Path) -> Store {
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/auth_service.rs"), AUTH_RS).unwrap();
    std::fs::write(root.join("src/payments_ledger.rs"), PAYMENTS_RS).unwrap();
    std::fs::write(root.join(".env"), SECRET_ENV).unwrap();

    let exts = vec![
        extract_file("src/auth_service.rs", AUTH_RS),
        extract_file("src/payments_ledger.rs", PAYMENTS_RS),
        extract_file(".env", SECRET_ENV),
    ];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&exts);
    let resolution = resolver.resolve_all(&exts).unwrap();
    let analysis = devmap_analyze::analyze(&exts, &resolution);

    let store = Store::open_in_memory().unwrap();
    store
        .save_generation_with_opts(
            &exts,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                repo_root: Some(root.to_string_lossy().into_owned()),
                ..GenerationWriteOpts::default()
            },
        )
        .unwrap();
    store
}

#[test]
fn dependencies_impact_and_trace_return_symbol_fuzzy_recovery() {
    let root = scratch("deps-impact-trace");
    let store = build_fixture_store(&root);
    let engine = StoreQueryEngine::new(&store);

    // 1. dependencies miss
    let deps = engine
        .dependencies(Request {
            query: "verify_berer_token".to_string(),
            token_budget: 2000,
            min_confidence: 0.0,
            max_depth: 2,
        })
        .unwrap();
    assert_eq!(deps.total, 0);
    assert!(deps.walk_incomplete.is_none());
    let rec = deps.recovery.as_ref().expect("dependencies miss recovery");
    assert_eq!(rec.code, "symbol_not_indexed");
    assert_eq!(rec.next_tool.as_deref(), Some("search"));
    assert!(
        rec.candidates
            .iter()
            .any(|c| c.value == "verify_bearer_token"),
        "expected verify_bearer_token in {:?}",
        rec.candidates
    );

    // 2. impact miss
    let imp = engine
        .impact(Request {
            query: "check_signatur".to_string(),
            token_budget: 2000,
            min_confidence: 0.0,
            max_depth: 3,
        })
        .unwrap();
    assert_eq!(imp.total, 0);
    let rec = imp.recovery.as_ref().expect("impact miss recovery");
    assert_eq!(rec.code, "traversal_start_not_indexed");
    assert!(
        rec.candidates.iter().any(|c| c.value == "check_signature"),
        "expected check_signature in {:?}",
        rec.candidates
    );

    // 3. trace miss
    let tr = engine
        .trace(Request {
            query: "reconcile_invoce_ledger".to_string(),
            token_budget: 2000,
            min_confidence: 0.0,
            max_depth: 3,
        })
        .unwrap();
    assert_eq!(tr.total, 0);
    let rec = tr.recovery.as_ref().expect("trace miss recovery");
    assert_eq!(rec.code, "traversal_start_not_indexed");
    assert!(
        rec.candidates
            .iter()
            .any(|c| c.value == "reconcile_invoice_ledger"),
        "expected reconcile_invoice_ledger in {:?}",
        rec.candidates
    );
}

#[test]
fn trace_between_distinguishes_missing_endpoints_no_path_and_depth_exhausted() {
    let root = scratch("trace-between");
    let store = build_fixture_store(&root);
    let engine = StoreQueryEngine::new(&store);

    // Missing `from` only
    let miss_from = engine
        .trace_between(Request {
            query: ("entry_handlr".to_string(), "check_signature".to_string()),
            token_budget: 2000,
            min_confidence: 0.0,
            max_depth: 4,
        })
        .unwrap();
    let rec = miss_from
        .recovery
        .as_ref()
        .expect("missing_from_endpoint recovery");
    assert_eq!(rec.code, "from_endpoint_not_indexed");
    assert!(
        rec.candidates.iter().any(|c| c.value == "entry_handler"),
        "expected entry_handler in {:?}",
        rec.candidates
    );

    // Missing `to` only
    let miss_to = engine
        .trace_between(Request {
            query: ("entry_handler".to_string(), "check_signatur".to_string()),
            token_budget: 2000,
            min_confidence: 0.0,
            max_depth: 4,
        })
        .unwrap();
    let rec = miss_to
        .recovery
        .as_ref()
        .expect("missing_to_endpoint recovery");
    assert_eq!(rec.code, "to_endpoint_not_indexed");
    assert!(
        rec.candidates.iter().any(|c| c.value == "check_signature"),
        "expected check_signature in {:?}",
        rec.candidates
    );

    // Missing both
    let miss_both = engine
        .trace_between(Request {
            query: ("entry_handlr".to_string(), "check_signatur".to_string()),
            token_budget: 2000,
            min_confidence: 0.0,
            max_depth: 4,
        })
        .unwrap();
    let rec = miss_both
        .recovery
        .as_ref()
        .expect("missing_endpoints recovery");
    assert_eq!(rec.code, "endpoints_not_indexed");

    // Both exist, no indexed path
    let no_path = engine
        .trace_between(Request {
            query: ("entry_handler".to_string(), "isolated_worker".to_string()),
            token_budget: 2000,
            min_confidence: 0.0,
            max_depth: 4,
        })
        .unwrap();
    let rec = no_path.recovery.as_ref().expect("no_indexed_path recovery");
    assert_eq!(rec.code, "no_indexed_path");

    // Depth exhausted (entry_handler -> verify_bearer_token -> check_signature needs depth 2; ask depth 1)
    let shallow = engine
        .trace_between(Request {
            query: ("entry_handler".to_string(), "check_signature".to_string()),
            token_budget: 2000,
            min_confidence: 0.0,
            max_depth: 1,
        })
        .unwrap();
    let rec = shallow.recovery.as_ref().expect("depth_exhausted recovery");
    assert_eq!(rec.code, "trace_budget_exhausted");
    assert!(
        rec.message.contains("max_depth") && !rec.message.contains("--depth"),
        "expected max_depth parameter name, got: {}",
        rec.message
    );
}

#[test]
fn skeleton_literals_and_single_term_search_semantic_ask_return_recovery_without_walk_incomplete() {
    let root = scratch("skeleton-literals-search");
    let store = build_fixture_store(&root);
    let engine = StoreQueryEngine::new(&store);

    // 4. skeleton miss
    let skel = engine.skeleton("src/auth_servce.rs", 2000).unwrap();
    assert_eq!(skel.presence, SkeletonPresence::NotInIndex);
    let rec = skel.recovery.as_ref().expect("skeleton miss recovery");
    assert_eq!(rec.code, "path_not_in_index");
    assert!(
        rec.candidates
            .iter()
            .any(|c| c.value == "src/auth_service.rs"),
        "expected src/auth_service.rs in {:?}",
        rec.candidates
    );

    // 5a. literals exact miss
    let lit_exact = engine.literals("auth.token", true, 2000).unwrap();
    assert_eq!(lit_exact.total, 0);
    assert!(lit_exact.walk_incomplete.is_none());
    let rec = lit_exact
        .recovery
        .as_ref()
        .expect("exact literal miss recovery");
    assert_eq!(rec.code, "literal_not_found");
    assert!(
        rec.candidates
            .iter()
            .any(|c| c.value == "auth.token.verified"),
        "expected auth.token.verified in {:?}",
        rec.candidates
    );

    // 5b. literals substring miss
    let lit_sub = engine
        .literals("billing.invoce.reconciled", false, 2000)
        .unwrap();
    assert_eq!(lit_sub.total, 0);
    assert!(lit_sub.walk_incomplete.is_none());
    let rec = lit_sub
        .recovery
        .as_ref()
        .expect("substring literal miss recovery");
    assert_eq!(rec.code, "literal_not_found");
    assert!(
        rec.candidates
            .iter()
            .any(|c| c.value == "billing.invoice.reconciled"),
        "expected billing.invoice.reconciled in {:?}",
        rec.candidates
    );

    // 5c. secret-path literal never leaked in recovery candidates
    let lit_secret = engine
        .literals("sk_live_never_suggest_this_secret", false, 2000)
        .unwrap();
    assert_eq!(lit_secret.total, 0);
    if let Some(rec) = &lit_secret.recovery {
        assert!(
            !rec.candidates
                .iter()
                .any(|c| c.value.contains("sk_live_never_suggest")),
            "secret literal must never appear in recovery candidates: {:?}",
            rec.candidates
        );
    }

    // 6a. single-term search miss: recovery present, walk_incomplete MUST be None
    let search_miss = engine
        .search(Request {
            query: "verify_berer_token".to_string(),
            token_budget: 2000,
            min_confidence: 0.0,
            max_depth: 1,
        })
        .unwrap();
    assert_eq!(search_miss.total, 0);
    assert!(
        search_miss.walk_incomplete.is_none(),
        "complete-index single-term search miss must not set walk_incomplete"
    );
    let rec = search_miss
        .recovery
        .as_ref()
        .expect("single-term search recovery");
    assert_eq!(rec.code, "no_matches");
    assert!(
        rec.candidates
            .iter()
            .any(|c| c.value == "verify_bearer_token"),
        "expected verify_bearer_token in {:?}",
        rec.candidates
    );

    // 6b. single-term semantic search miss: recovery present, walk_incomplete MUST be None
    let sem_miss = engine
        .search_semantic("reconcileinvoiceledgr", 2000)
        .unwrap();
    assert_eq!(sem_miss.total, 0);
    assert!(
        sem_miss.walk_incomplete.is_none(),
        "complete-index single-term semantic miss must not set walk_incomplete"
    );
    let rec = sem_miss
        .recovery
        .as_ref()
        .expect("single-term semantic recovery");
    assert_eq!(rec.code, "no_matches");
    assert!(
        rec.candidates
            .iter()
            .any(|c| c.value == "reconcile_invoice_ledger"),
        "expected reconcile_invoice_ledger in {:?}",
        rec.candidates
    );

    // 6c. single-term ask miss: recovery present, walk_incomplete MUST be None
    let ask_miss = engine.ask("verifybearertokn", 2000, 0.0).unwrap();
    assert_eq!(ask_miss.total, 0);
    assert!(
        ask_miss.walk_incomplete.is_none(),
        "complete-index single-term ask miss must not set walk_incomplete"
    );
    let rec = ask_miss
        .recovery
        .as_ref()
        .expect("single-term ask recovery");
    assert_eq!(rec.code, "no_matches");
    assert!(
        rec.candidates
            .iter()
            .any(|c| c.value == "verify_bearer_token"),
        "expected verify_bearer_token in {:?}",
        rec.candidates
    );
}

#[test]
fn api_impact_and_cypher_return_structured_recovery_hints() {
    let root = scratch("api-impact-cypher");
    std::fs::write(
        root.join("routes.js"),
        r#"
app.get('/api/v1/invoices', listInvoices);
app.post('/api/v1/sessions', createSession);
"#,
    )
    .unwrap();
    let ext = extract_file(
        "routes.js",
        &std::fs::read_to_string(root.join("routes.js")).unwrap(),
    );
    let mut resolver = Resolver::new();
    resolver.index_extractions(std::slice::from_ref(&ext));
    let resolution = resolver.resolve_all(std::slice::from_ref(&ext)).unwrap();
    let analysis = devmap_analyze::analyze(std::slice::from_ref(&ext), &resolution);
    let store = Store::open_in_memory().unwrap();
    store
        .save_generation_with_opts(
            std::slice::from_ref(&ext),
            &resolution,
            &analysis,
            GenerationWriteOpts {
                repo_root: Some(root.to_string_lossy().into_owned()),
                ..GenerationWriteOpts::default()
            },
        )
        .unwrap();

    let graph = devmap_query::graph_core_for_store(&store).unwrap();
    let budget = devmap_query::api_routes::ScanBudget::default();
    let impact = devmap_query::api_routes::api_impact(&root, &graph, &budget, "/api/v1/invoces");
    assert_eq!(impact["found"], serde_json::json!(false));
    assert_eq!(
        impact["recovery"]["code"],
        serde_json::json!("route_not_found")
    );
    let cands = impact["recovery"]["candidates"]
        .as_array()
        .expect("route candidates");
    assert!(
        cands.iter().any(|c| c["value"]
            .as_str()
            .is_some_and(|v| v.contains("/api/v1/invoices"))),
        "expected /api/v1/invoices in {cands:?}"
    );

    // Cypher clause-specific errors + unknown_relationship recovery
    for (query, expected_code) in [
        ("SELECT * FROM nodes", "missing_match"),
        ("MATCH (a)", "missing_return"),
        ("MATCH (a) RETURN", "empty_return"),
        ("MATCH (a) RETURN a LIMIT abc", "invalid_limit"),
        ("MATCH (a) RETURN a LIMIT 1 LIMIT 2", "duplicate_limit"),
        ("MATCH (a) WHERE RETURN a", "invalid_where_clause"),
        ("MATCH (x) RETURN x", "invalid_match_pattern"),
    ] {
        let out = devmap_query::cypher::run(&graph, query, 50);
        assert_eq!(out["ok"], serde_json::json!(false), "{query}: {out}");
        assert_eq!(
            out["code"],
            serde_json::json!(expected_code),
            "{query}: {out}"
        );
        assert_eq!(
            out["recovery"]["code"],
            serde_json::json!(expected_code),
            "{query}: {out}"
        );
    }

    let bad_rel = devmap_query::cypher::run(&graph, "MATCH (a)-[r:calss]->(b) RETURN a, b", 50);
    assert_eq!(bad_rel["ok"], serde_json::json!(false));
    assert_eq!(bad_rel["code"], serde_json::json!("unknown_relationship"));
    let rel_cands = bad_rel["recovery"]["candidates"]
        .as_array()
        .expect("relationship candidates");
    assert!(
        rel_cands.iter().any(|c| c["value"] == "calls"),
        "expected `calls` in {rel_cands:?}"
    );
}
