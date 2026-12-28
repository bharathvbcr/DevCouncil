//! Unified API route impact and response-shape contract checks.
//!
//! Wraps `devmap_query::api_routes::{shape_check_over, api_impact_over}` and scopes
//! findings to routes whose handler or consumer files were touched by the diff.

use std::collections::BTreeSet;
use std::path::Path;

use devmap_query::api_routes::{
    api_impact_over, graph_has_routes, route_map, shape_check_over, ScanBudget,
};
use devmap_query::{Cancel, StackedStore};
use devmap_store::Store;

use crate::model::RouteContractFinding;

/// Evaluate route response-shape mismatches and API impact for routes
/// associated with `changed_files`. `None` when there was nothing to ask, and so
/// no file of the worktree was read.
pub fn evaluate_route_contracts(
    repo_root: &Path,
    store: &Store,
    changed_files: &BTreeSet<String>,
    cancel: &Cancel,
) -> anyhow::Result<Option<Vec<RouteContractFinding>>> {
    if changed_files.is_empty() {
        return Ok(None);
    }
    let graph = devmap_query::graph_core_for_store_cancellable(store, cancel)?;
    evaluate_route_contracts_over_graph(repo_root, &graph, changed_files, cancel)
}

/// Evaluate route response-shape mismatches and API impact over a [`StackedStore`].
pub fn evaluate_route_contracts_stacked(
    repo_root: &Path,
    stacked: &StackedStore,
    changed_files: &BTreeSet<String>,
    cancel: &Cancel,
) -> anyhow::Result<Option<Vec<RouteContractFinding>>> {
    if changed_files.is_empty() {
        return Ok(None);
    }
    let graph = devmap_query::graph_core_for_stacked_cancellable(stacked, cancel)?;
    evaluate_route_contracts_over_graph(repo_root, &graph, changed_files, cancel)
}

fn evaluate_route_contracts_over_graph(
    repo_root: &Path,
    graph: &serde_json::Value,
    changed_files: &BTreeSet<String>,
    cancel: &Cancel,
) -> anyhow::Result<Option<Vec<RouteContractFinding>>> {
    // The scan reads the whole tree, and without a route it answers nothing.
    if !graph_has_routes(graph) {
        return Ok(None);
    }
    let budget = ScanBudget {
        cancel: cancel.clone(),
        ..ScanBudget::default()
    };
    // One tree scan answers for every route.
    let mapped = route_map(repo_root, graph, &budget);
    // A cancelled scan holds the consumers it reached, not all of them.
    if mapped["scan"]["cancelled"] == true {
        anyhow::bail!("the route scan was cancelled");
    }
    let checked = shape_check_over(&mapped, None);

    let mut findings = Vec::new();
    let checks = checked
        .get("checks")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    for check in checks {
        let route = check
            .get("route")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if route.is_empty() {
            continue;
        }
        let verb = check
            .get("verb")
            .and_then(|v| v.as_str())
            .unwrap_or("ANY")
            .to_string();
        let verdict = check.get("verdict").and_then(|v| v.as_str()).unwrap_or("");
        let handler_file = check
            .get("handler_file")
            .and_then(|v| v.as_str())
            .map(str::to_string);

        // Check if this route's handler file (or any consumer file) was touched.
        let handler_touched = handler_file
            .as_deref()
            .map(|f| changed_files.contains(f))
            .unwrap_or(false);

        let route_id = format!("{verb} {route}");
        let impact = api_impact_over(&mapped, &route_id, None);
        let consumers = impact
            .get("consumers")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let consumer_touched = consumers.iter().any(|c| {
            c.get("path")
                .and_then(|p| p.as_str())
                .map(|p| changed_files.contains(p))
                .unwrap_or(false)
        });

        if !handler_touched && !consumer_touched {
            continue;
        }

        let risk = impact
            .get("risk")
            .and_then(|v| v.as_str())
            .unwrap_or("low")
            .to_string();
        let mut missing_in_handler: Vec<String> = check
            .get("missing_in_handler")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        missing_in_handler.sort();
        missing_in_handler.dedup();

        let is_mismatch = verdict == "mismatch" && !missing_in_handler.is_empty();
        let is_high_risk = risk.eq_ignore_ascii_case("high") && handler_touched;

        if is_mismatch || is_high_risk {
            findings.push(RouteContractFinding {
                verb,
                route,
                handler_file,
                missing_in_handler,
                consumer_count: consumers.len(),
                risk,
                blocking: is_mismatch,
            });
        }
    }

    findings
        .sort_by(|a, b| (!a.blocking, &a.route, &a.verb).cmp(&(!b.blocking, &b.route, &b.verb)));
    Ok(Some(findings))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The scan looks at the flag before it opens a file and nothing else here
    /// does, so with the flag tripped an error means that the scan was entered.
    #[test]
    fn the_tree_is_scanned_only_for_a_route_and_a_stopped_scan_is_no_answer() {
        let root = std::env::temp_dir().join(format!("dc_routes_test_{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("s.py"), "def me():\n    return {\"name\": 1}\n").unwrap();
        let client = "const res = await fetch('/api/me');\nconst d = await res.json();\nd.age;\n";
        std::fs::write(root.join("c.ts"), client).unwrap();
        let mut graph = json!({
            "nodes": [
                {"id": "s.py::me", "name": "me", "path": "s.py", "line": 1, "end_line": 2, "kind": "function"},
                {"id": "c.ts", "name": "c", "path": "c.ts", "line": 0, "kind": "file"},
            ],
            "edges": [{"kind": "routes_to", "source": "GET /api/me", "target": "s.py::me"}],
        });
        let changed = BTreeSet::from(["c.ts".to_string()]);
        let stopped = Cancel::new();
        stopped.cancel();

        let run = |graph: &serde_json::Value, cancel: &Cancel| {
            evaluate_route_contracts_over_graph(&root, graph, &changed, cancel)
        };
        let found = run(&graph, &Cancel::new()).unwrap().unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].missing_in_handler, ["age"]);
        assert!(run(&graph, &stopped).is_err());

        graph["edges"] = json!([]);
        assert!(run(&graph, &stopped).unwrap().is_none());
        std::fs::remove_dir_all(&root).ok();
    }
}
