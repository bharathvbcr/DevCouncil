//! Regression tests for shared `HonestyEnvelope` wiring in `cypher` and
//! route commands (`routes`, `api-impact`, `shape-check`).

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use devmap_analyze::analyze;
use devmap_extract::extract_file;
use devmap_query::api_routes::{
    api_impact_from_store, route_map_from_store, shape_check_from_store, ScanBudget,
};
use devmap_query::cypher;
use devmap_query::Cancel;
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

fn scratch_dir(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-honesty-cypher-routes-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn build_route_store(tag: &str, files: &[(&str, &str)]) -> (PathBuf, PathBuf, Store) {
    build_route_store_with_status(tag, files, None)
}

/// [`build_route_store`], with the generation's analysis status overridden
/// when `status` is given.
fn build_route_store_with_status(
    tag: &str,
    files: &[(&str, &str)],
    status: Option<devmap_analyze::AnalysisStatus>,
) -> (PathBuf, PathBuf, Store) {
    let dir = scratch_dir(tag);
    let root = dir.join("repo");
    let mut extractions = Vec::new();
    for (rel, content) in files {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&full, content).unwrap();
        extractions.push(extract_file(rel, content));
    }
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let mut analysis = analyze(&extractions, &resolution);
    if let Some(status) = status {
        analysis.status = status;
    }

    let store = Store::open_in_memory().unwrap();
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                repo_root: Some(root.to_string_lossy().into_owned()),
                ..Default::default()
            },
        )
        .unwrap();
    (dir, root, store)
}

#[test]
fn cypher_limit_capped_emits_source_freshness_walk_incomplete_and_honesty() {
    let (dir, _root, store) = build_route_store(
        "cypher-cap",
        &[("src/app.py", "def alpha():\n    return 1\n")],
    );
    let cancel = Cancel::new();

    // LIMIT 9999 exceeds MAX_ROW_LIMIT (500) -> limit_capped = true.
    let capped = cypher::run_from_store(&store, "MATCH (a) RETURN a LIMIT 9999", 50, &cancel)
        .expect("cypher capped");
    assert_eq!(capped["ok"], true);
    assert_eq!(capped["limit_capped"], true);
    assert_eq!(capped["limit_requested"], 9999);
    assert_eq!(capped["limit_applied"], cypher::MAX_ROW_LIMIT);
    assert!(
        capped.get("source_freshness").is_some(),
        "cypher must emit source_freshness: {capped}"
    );
    assert!(
        capped["walk_incomplete"]
            .as_str()
            .is_some_and(|w| w.contains("LIMIT 9999") && w.contains("capped")),
        "capped cypher must emit walk_incomplete: {capped}"
    );
    let caveats = capped["honesty"]["caveats"]
        .as_array()
        .expect("capped cypher must emit honesty.caveats");
    assert!(
        caveats
            .iter()
            .any(|c| c["kind"] == "walk_cap" && c["category"] == "node_limit"),
        "capped cypher must emit WalkCap(NodeLimit) caveat: {caveats:?}"
    );

    // Control: normal uncapped query still has source_freshness and no walk_incomplete/honesty.
    let clean = cypher::run_from_store(&store, "MATCH (a) RETURN a LIMIT 10", 50, &cancel)
        .expect("cypher clean");
    assert_eq!(clean["limit_capped"], false);
    assert!(clean.get("source_freshness").is_some());
    assert!(clean.get("walk_incomplete").is_none(), "{clean}");
    assert!(clean.get("honesty").is_none(), "{clean}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn route_commands_emit_honesty_envelope_for_unreadable_shape_and_budget_cap() {
    let (dir, root, store) = build_route_store(
        "routes-honesty",
        &[
            (
                "api/server.js",
                "function getUsers(req, res) {\n\
                     res.json({ id: 1, name: 'alice' });\n\
                 }\n\
                 app.get('/api/users', getUsers);\n",
            ),
            (
                "web/client.ts",
                "export async function load(dynamicUrl: string) {\n\
                     await fetch('/api/users');\n\
                     await fetch(dynamicUrl);\n\
                 }\n",
            ),
        ],
    );

    let budget = ScanBudget::default();
    let routes = route_map_from_store(&root, &store, &budget, None).expect("routes");
    let impact = api_impact_from_store(&root, &store, &budget, "/api/users").expect("api-impact");
    let shape = shape_check_from_store(&root, &store, &budget, None).expect("shape-check");

    for (name, payload) in [
        ("routes", &routes),
        ("api-impact", &impact),
        ("shape-check", &shape),
    ] {
        assert!(
            payload.get("source_freshness").is_some(),
            "{name} must emit source_freshness: {payload}"
        );
        assert_eq!(payload["scan"]["complete"], false, "{name}: {payload}");
        assert_eq!(
            payload["scan"]["sites_unreadable_shape"], 1,
            "{name}: {payload}"
        );
        assert!(
            payload["walk_incomplete"]
                .as_str()
                .is_some_and(|w| w.contains("unreadable URL")),
            "{name} must emit walk_incomplete for sites_unreadable_shape: {payload}"
        );
        let caveats = payload["honesty"]["caveats"]
            .as_array()
            .unwrap_or_else(|| panic!("{name} must emit honesty.caveats: {payload}"));
        assert!(
            caveats
                .iter()
                .any(|c| c["kind"] == "coverage_gap" && c["count"] == 1),
            "{name} must emit CoverageGap(count=1) caveat: {caveats:?}"
        );
    }

    // Tight file budget caps the scan -> WalkCap(NodeLimit) caveat.
    let tight = ScanBudget {
        max_files: 0,
        ..Default::default()
    };
    let capped_routes = route_map_from_store(&root, &store, &tight, None).expect("capped routes");
    assert_eq!(capped_routes["scan"]["complete"], false);
    assert!(
        capped_routes["honesty"]["caveats"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|c| c["kind"] == "walk_cap")),
        "file-budget-capped routes must emit WalkCap caveat: {capped_routes}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn route_commands_omit_honesty_when_scan_is_complete_and_clean() {
    let (dir, root, store) = build_route_store(
        "routes-clean",
        &[
            (
                "api/server.js",
                "function getHealth(req, res) {\n\
                     res.json({ ok: true });\n\
                 }\n\
                 app.get('/api/health', getHealth);\n",
            ),
            (
                "web/client.ts",
                "export async function ping() {\n\
                     return fetch('/api/health');\n\
                 }\n",
            ),
        ],
    );

    let budget = ScanBudget::default();
    let routes = route_map_from_store(&root, &store, &budget, None).expect("routes");
    assert_eq!(routes["scan"]["complete"], true);
    assert!(routes.get("source_freshness").is_some());
    assert!(routes.get("walk_incomplete").is_none(), "{routes}");
    assert!(routes.get("honesty").is_none(), "{routes}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// A route nothing calls, read by a complete client scan, is `none_observed`
/// only when the generation behind it was analysed completely. With a partial
/// analysis the same zero is `unknown`: routes and handlers come from that
/// generation, and absence in an incomplete corpus is not evidence.
#[test]
fn api_impact_does_not_report_none_observed_over_a_partial_analysis() {
    let files: &[(&str, &str)] = &[(
        "api/server.js",
        "function getQuiet(req, res) {\n\
             res.json({ id: 1 });\n\
         }\n\
         app.get('/api/quiet', getQuiet);\n",
    )];
    let budget = ScanBudget::default();

    let (clean_dir, clean_root, clean_store) = build_route_store("impact-clean", files);
    let clean =
        api_impact_from_store(&clean_root, &clean_store, &budget, "/api/quiet").expect("clean");
    assert_eq!(clean["found"], true, "{clean}");
    assert_eq!(clean["scan"]["complete"], true, "{clean}");
    assert_eq!(clean["consumers"].as_array().map(Vec::len), Some(0));
    assert_eq!(clean["risk"], "none_observed", "{clean}");

    let (partial_dir, partial_root, partial_store) = build_route_store_with_status(
        "impact-partial",
        files,
        Some(devmap_analyze::AnalysisStatus::Partial {
            reason: "1 file(s) failed to parse".to_string(),
        }),
    );
    let partial = api_impact_from_store(&partial_root, &partial_store, &budget, "/api/quiet")
        .expect("partial");
    assert_eq!(partial["found"], true, "{partial}");
    // The client scan itself finished: only the corpus behind it is short.
    assert_eq!(partial["scan"]["complete"], true, "{partial}");
    assert_eq!(partial["consumers"].as_array().map(Vec::len), Some(0));
    assert_eq!(partial["risk"], "unknown", "{partial}");
    let reason = partial["risk_reason"].as_str().unwrap();
    assert!(
        reason.contains("corpus analysis is incomplete")
            && reason.contains("1 file(s) failed to parse")
            && reason.contains("not evidence"),
        "{reason}"
    );
    // The band and the envelope are the same reading of the same status.
    assert!(
        partial["walk_incomplete"]
            .as_str()
            .is_some_and(|w| w.contains("the analysis is partial")),
        "{partial}"
    );

    let _ = std::fs::remove_dir_all(&clean_dir);
    let _ = std::fs::remove_dir_all(&partial_dir);
}
