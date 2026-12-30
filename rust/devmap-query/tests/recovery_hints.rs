//! End-to-end verification of structured recovery hints across all built-index
//! miss and zero-result query surfaces.

use devmap_extract::extract_file;
use devmap_query::api_routes::{api_impact, ScanBudget};
use devmap_query::model::{RecoveryKind, ResolutionAvailability, SkeletonPresence};
use devmap_query::{Request, StoreQueryEngine};
use devmap_resolve::Resolver;
use devmap_store::Store;
use serde_json::json;

fn build_store(files: &[(&str, &str)]) -> Store {
    let store = Store::open_in_memory().expect("in-memory store");
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).expect("resolve");
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    store
        .save_generation(&extractions, &resolution, &analysis)
        .expect("save generation");
    store
}

fn corpus_store() -> Store {
    build_store(&[
        (
            "src/handlers.py",
            // Imported, not bare: since #186 an unimported cross-file Python
            // name abstains instead of binding through `UniqueGlobal`.
            "from .auth import validate_token\n\n\n\
             def handle_request(req):\n    return validate_token(req)\n\n\
             def handle_response(res):\n    return format_payload(res)\n\n\
             def handle_retry(req):\n    return handle_request(req)\n\n\
             def handle_cancel(req):\n    return handle_request(req)\n\n\
             def handle_timeout(req):\n    return handle_request(req)\n\n\
             def handle_fallback(req):\n    return handle_request(req)\n",
        ),
        (
            "src/auth.py",
            "def validate_token(req):\n    tag = 'session.token'\n    return verify_sig(tag)\n\n\
             def verify_sig(tag):\n    return tag\n",
        ),
        (
            "src/format.py",
            "def format_payload(res):\n    return str(res)\n",
        ),
    ])
}

fn req(query: &str, max_depth: usize) -> Request<String> {
    Request {
        query: query.to_string(),
        token_budget: 4_000,
        min_confidence: 0.0,
        max_depth,
    }
}

#[test]
fn symbol_dependencies_impact_and_trace_return_plain_language_miss_with_candidates() {
    let store = corpus_store();
    let engine = StoreQueryEngine::new(&store);

    for (label, resp) in [
        (
            "deps",
            engine.dependencies(req("handle_requst", 1)).unwrap(),
        ),
        ("impact", engine.impact(req("handle_requst", 3)).unwrap()),
        ("trace", engine.trace(req("handle_requst", 3)).unwrap()),
    ] {
        let ResolutionAvailability::Unavailable { reason } = &resp.resolution else {
            panic!("{label}: expected Unavailable, got {:?}", resp.resolution);
        };
        assert!(
            reason != "handle_requst is not indexed"
                && !reason.contains("has no indexed traversal start"),
            "{label}: should use plain-language miss text, got: {reason}"
        );
        assert!(
            reason.contains("devmap_search"),
            "{label}: should recommend devmap_search: {reason}"
        );
        let recovery = resp
            .recovery
            .as_ref()
            .unwrap_or_else(|| panic!("{label}: expected recovery hint"));
        assert_eq!(recovery.kind, RecoveryKind::SymbolNotFound, "{label}");
        assert_eq!(
            recovery.next_tool.as_deref(),
            Some("devmap_search"),
            "{label}"
        );
        assert!(
            !recovery.suggestions.is_empty() && recovery.suggestions.len() <= 5,
            "{label}: expected 1..=5 suggestions, got {:?}",
            recovery.suggestions
        );
        assert!(
            recovery
                .suggestions
                .iter()
                .any(|s| s.contains("src/handlers.py::handle_request")),
            "{label}: expected close candidate handle_request in {:?}",
            recovery.suggestions
        );
    }
}

#[test]
fn trace_between_identifies_missing_endpoint_and_uses_max_depth_on_exhaustion() {
    let store = corpus_store();
    let engine = StoreQueryEngine::new(&store);

    // Missing `to` endpoint must name `to` with candidates instead of saying "no indexed path".
    let missing_to = engine
        .trace_between(Request {
            query: ("handle_request".into(), "verify_sgg".into()),
            token_budget: 4_000,
            min_confidence: 0.0,
            max_depth: 5,
        })
        .unwrap();
    let ResolutionAvailability::Unavailable { reason } = &missing_to.resolution else {
        panic!("expected Unavailable, got {:?}", missing_to.resolution);
    };
    assert!(
        !reason.contains("no indexed path"),
        "must not falsely claim no indexed path: {reason}"
    );
    assert!(reason.contains("verify_sgg"), "{reason}");
    let recovery = missing_to.recovery.as_ref().expect("recovery hint");
    assert_eq!(recovery.kind, RecoveryKind::EndpointNotFound);
    assert_eq!(recovery.next_tool.as_deref(), Some("devmap_search"));
    assert!(
        recovery
            .suggestions
            .iter()
            .any(|s| s.contains("verify_sig")),
        "expected verify_sig candidate, got {:?}",
        recovery.suggestions
    );

    // Missing `from` endpoint must name `from` with candidates.
    let missing_from = engine
        .trace_between(Request {
            query: ("handle_requst".into(), "verify_sig".into()),
            token_budget: 4_000,
            min_confidence: 0.0,
            max_depth: 5,
        })
        .unwrap();
    let ResolutionAvailability::Unavailable { reason } = &missing_from.resolution else {
        panic!("expected Unavailable, got {:?}", missing_from.resolution);
    };
    assert!(!reason.contains("no indexed path"), "{reason}");
    assert!(reason.contains("handle_requst"), "{reason}");
    let recovery = missing_from.recovery.as_ref().expect("recovery hint");
    assert_eq!(recovery.kind, RecoveryKind::EndpointNotFound);
    assert!(
        recovery
            .suggestions
            .iter()
            .any(|s| s.contains("handle_request")),
        "got {:?}",
        recovery.suggestions
    );

    // Depth exhaustion must mention `depth` instead of `max_depth` or `--depth`.
    let exhausted = engine
        .trace_between(Request {
            query: ("handle_request".into(), "verify_sig".into()),
            token_budget: 4_000,
            min_confidence: 0.0,
            max_depth: 1,
        })
        .unwrap();
    let ResolutionAvailability::Unavailable { reason } = &exhausted.resolution else {
        panic!("expected Unavailable, got {:?}", exhausted.resolution);
    };
    assert!(
        reason.contains("depth") && !reason.contains("max_depth") && !reason.contains("--depth"),
        "exhaustion must name `depth` rather than `max_depth` or `--depth`: {reason}"
    );
    let recovery = exhausted.recovery.as_ref().expect("recovery hint");
    assert_eq!(recovery.kind, RecoveryKind::PathExhausted);
    assert!(
        recovery.message.contains("depth") && !recovery.message.contains("max_depth"),
        "recovery.message must name `depth` rather than `max_depth`: {}",
        recovery.message
    );
}

#[test]
fn skeleton_not_in_index_returns_close_paths_while_preserving_presence_and_resolution() {
    let store = corpus_store();
    let engine = StoreQueryEngine::new(&store);

    let report = engine.skeleton("src/handler.py", 2_000).unwrap();
    assert_eq!(report.presence, SkeletonPresence::NotInIndex);
    assert_eq!(report.resolution, ResolutionAvailability::Available);
    let recovery = report.recovery.as_ref().expect("recovery hint");
    assert_eq!(recovery.kind, RecoveryKind::FileNotInIndex);
    assert_eq!(recovery.next_tool.as_deref(), Some("devmap_search"));
    assert!(
        recovery.suggestions.iter().any(|p| p == "src/handlers.py"),
        "expected src/handlers.py in {:?}",
        recovery.suggestions
    );

    // Unbuilt store remains separate and does not emit built-index recovery.
    let empty_store = Store::open_in_memory().unwrap();
    let unbuilt = StoreQueryEngine::new(&empty_store)
        .skeleton("src/handler.py", 2_000)
        .unwrap();
    assert!(unbuilt.recovery.is_none());
}

#[test]
fn literals_zero_matches_returns_recovery_without_walk_incomplete() {
    let store = corpus_store();
    let engine = StoreQueryEngine::new(&store);

    let exact_miss = engine.literals("session.", true, 2_000).unwrap();
    assert_eq!(exact_miss.total, 0);
    assert_eq!(exact_miss.completeness.walk_incomplete, None);
    let recovery = exact_miss.recovery.as_ref().expect("recovery hint");
    assert_eq!(recovery.kind, RecoveryKind::NoLiteralMatches);
    assert!(
        recovery.message.contains("exact=false"),
        "exact miss should suggest relaxing exact: {}",
        recovery.message
    );
    assert_eq!(recovery.next_tool.as_deref(), Some("devmap_search"));

    let prefix_miss = engine
        .literals("nonexistent_literal", false, 2_000)
        .unwrap();
    assert_eq!(prefix_miss.total, 0);
    assert_eq!(prefix_miss.completeness.walk_incomplete, None);
    let recovery = prefix_miss.recovery.as_ref().expect("recovery hint");
    assert_eq!(recovery.kind, RecoveryKind::NoLiteralMatches);
    assert_eq!(recovery.next_tool.as_deref(), Some("devmap_search"));
}

#[test]
fn single_term_zero_result_search_semantic_and_ask_emit_recovery_and_note_without_walk_incomplete()
{
    let store = corpus_store();
    let engine = StoreQueryEngine::new(&store);

    let search_miss = engine.search(req("zzzznotpresent", 1)).unwrap();
    assert_eq!(search_miss.total, 0);
    assert_eq!(search_miss.walk_incomplete, None);
    assert!(
        search_miss.note.is_some(),
        "expected note on single-term miss"
    );
    let rec = search_miss.recovery.as_ref().expect("search recovery");
    assert_eq!(rec.kind, RecoveryKind::NoSearchMatches);
    assert!(rec.next_tool.is_some());

    let semantic_miss = engine.search_semantic("zzzznotpresent", 4_000).unwrap();
    assert_eq!(semantic_miss.total, 0);
    assert_eq!(semantic_miss.walk_incomplete, None);
    assert!(
        semantic_miss.note.is_some(),
        "expected note on single-term semantic miss"
    );
    let rec = semantic_miss.recovery.as_ref().expect("semantic recovery");
    assert_eq!(rec.kind, RecoveryKind::NoSearchMatches);
    assert_eq!(rec.next_tool.as_deref(), Some("devmap_search"));

    let ask_miss = engine.ask("zzzznotpresent", 4_000, 1.0).unwrap();
    assert_eq!(ask_miss.total, 0);
    assert_eq!(ask_miss.walk_incomplete, None);
    assert!(
        ask_miss.note.is_some(),
        "expected note on single-term ask miss"
    );
    let rec = ask_miss.recovery.as_ref().expect("ask recovery");
    assert_eq!(rec.kind, RecoveryKind::NoSearchMatches);
    assert_eq!(rec.next_tool.as_deref(), Some("devmap_search"));
}

#[test]
fn api_impact_missed_route_returns_close_route_candidates_and_next_tool() {
    let dir =
        std::env::temp_dir().join(format!("devmap-recovery-api-impact-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("server.py"),
        "from fastapi import FastAPI\n\
         app = FastAPI()\n\
         @app.get('/api/users')\n\
         def list_users():\n    return {'users': []}\n\
         @app.post('/api/orders')\n\
         def create_order():\n    return {'id': 1}\n",
    )
    .unwrap();

    let graph = json!({
        "nodes": [
            {"id": "server.py::list_users", "name": "list_users", "path": "server.py", "line": 4, "kind": "function"},
            {"id": "server.py::create_order", "name": "create_order", "path": "server.py", "line": 7, "kind": "function"},
        ],
        "edges": [
            {"kind": "routes_to", "source": "server.py::GET /api/users", "target": "server.py::list_users"},
            {"kind": "routes_to", "source": "server.py::POST /api/orders", "target": "server.py::create_order"},
        ]
    });
    let budget = ScanBudget::default();
    let impact = api_impact(&dir, &graph, &budget, "/api/usrs");
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(impact["found"], json!(false));
    assert_eq!(impact["recovery"]["kind"], json!("route_not_found"));
    assert_eq!(impact["recovery"]["next_tool"], json!("devmap_routes"));
    let suggestions = impact["recovery"]["suggestions"]
        .as_array()
        .expect("suggestions array");
    assert!(
        suggestions
            .iter()
            .any(|v| v.as_str().unwrap_or("").contains("/api/users")),
        "expected /api/users candidate in {suggestions:?}"
    );
}

#[test]
fn non_miss_responses_omit_recovery_field_on_the_wire() {
    let store = corpus_store();
    let engine = StoreQueryEngine::new(&store);

    let hit = engine.search(req("handle_request", 1)).unwrap();
    assert!(hit.total > 0);
    let val = serde_json::to_value(&hit).unwrap();
    assert!(
        val.get("recovery").is_none(),
        "recovery must be omitted when None: {val}"
    );
}

#[test]
fn qualified_moved_file_miss_ranks_closest_file_first_across_graph_queries() {
    let store = build_store(&[
        (
            "src-tauri/src/ipc_error.rs",
            "pub struct CommandError;\n\n\
             pub fn format_ipc_error(err: CommandError) -> CommandError {\n    err\n}\n",
        ),
        (
            "src-tauri/src/runner/error.rs",
            "pub struct CommandError;\n\n\
             pub fn wrap_runner_error(err: CommandError) -> CommandError {\n    err\n}\n",
        ),
        (
            "crates/other/src/errors.rs",
            "pub struct CommandError;\n\n\
             pub fn wrap_other_error(err: CommandError) -> CommandError {\n    err\n}\n",
        ),
        (
            "src-tauri/src/commands.rs",
            "use crate::ipc_error::{CommandError, format_ipc_error};\n\n\
             pub fn run_command(err: CommandError) -> CommandError {\n    format_ipc_error(err)\n}\n",
        ),
    ]);
    let engine = StoreQueryEngine::new(&store);
    let stale_query = "src-tauri/src/error.rs::CommandError";

    for (label, resp) in [
        ("deps", engine.dependencies(req(stale_query, 1)).unwrap()),
        ("impact", engine.impact(req(stale_query, 3)).unwrap()),
        ("trace", engine.trace(req(stale_query, 3)).unwrap()),
    ] {
        let ResolutionAvailability::Unavailable { reason } = &resp.resolution else {
            panic!("{label}: expected Unavailable, got {:?}", resp.resolution);
        };
        let recovery = resp
            .recovery
            .as_ref()
            .unwrap_or_else(|| panic!("{label}: expected recovery hint"));
        assert_eq!(recovery.kind, RecoveryKind::SymbolNotFound, "{label}");
        assert_eq!(
            recovery.suggestions.first().map(String::as_str),
            Some("src-tauri/src/ipc_error.rs::CommandError"),
            "{label}: expected moved file path ranked first, got {:?}",
            recovery.suggestions
        );
        assert!(
            reason.contains("src-tauri/src/ipc_error.rs::CommandError"),
            "{label}: inline reason should include top candidate: {reason}"
        );
    }

    // trace_between with a qualified moved-file miss also ranks it first.
    let trace_miss = engine
        .trace_between(Request {
            query: (stale_query.into(), "run_command".into()),
            token_budget: 4_000,
            min_confidence: 0.0,
            max_depth: 5,
        })
        .unwrap();
    let recovery = trace_miss.recovery.as_ref().expect("recovery hint");
    assert_eq!(recovery.kind, RecoveryKind::EndpointNotFound);
    assert_eq!(
        recovery.suggestions.first().map(String::as_str),
        Some("src-tauri/src/ipc_error.rs::CommandError"),
        "trace_between: expected moved file path ranked first, got {:?}",
        recovery.suggestions
    );
}

#[test]
fn symbol_miss_recovery_respects_cancellation() {
    let store = corpus_store();
    let cancel = devmap_query::cancel::Cancel::new();
    cancel.cancel();
    let engine = StoreQueryEngine::new(&store).with_cancel(cancel);

    assert!(engine.dependencies(req("handle_requst", 1)).is_err());
    assert!(engine.impact(req("handle_requst", 3)).is_err());
    assert!(engine.trace(req("handle_requst", 3)).is_err());
}
