//! Unified API route impact and response-shape contract checks.
//!
//! Wraps `devmap_query::api_routes::{shape_check_over, api_impact_over}` and scopes
//! findings to routes whose handler or consumer files were touched by the diff.

use std::collections::BTreeSet;
use std::path::Path;

use devmap_query::api_routes::{
    api_impact_over, graph_has_routes, route_map_for_change, shape_check_over, ScanBudget,
};
use devmap_query::{Cancel, StackedStore};
use devmap_store::Store;

use crate::model::RouteContractFinding;

/// What the route check found.
#[derive(Debug)]
pub struct RouteCheck {
    pub findings: Vec<RouteContractFinding>,
    /// How many files the change concerns that were not searched to the end. A
    /// break may be missing from `findings` unless it is zero.
    pub unsearched: usize,
}

/// Evaluate route response-shape mismatches and API impact for routes
/// associated with `changed_files`. `None` when there was nothing to ask, and so
/// no file of the worktree was read.
pub fn evaluate_route_contracts(
    repo_root: &Path,
    store: &Store,
    changed_files: &BTreeSet<String>,
    cancel: &Cancel,
) -> anyhow::Result<Option<RouteCheck>> {
    if changed_files.is_empty() {
        return Ok(None);
    }
    let graph = devmap_query::graph_core_for_store_cancellable(store, cancel)?;
    evaluate_route_contracts_over_graph(repo_root, &graph, changed_files, &scan_budget(cancel))
}

/// Evaluate route response-shape mismatches and API impact over a [`StackedStore`].
pub fn evaluate_route_contracts_stacked(
    repo_root: &Path,
    stacked: &StackedStore,
    changed_files: &BTreeSet<String>,
    cancel: &Cancel,
) -> anyhow::Result<Option<RouteCheck>> {
    if changed_files.is_empty() {
        return Ok(None);
    }
    let graph = devmap_query::graph_core_for_stacked_cancellable(stacked, cancel)?;
    evaluate_route_contracts_over_graph(repo_root, &graph, changed_files, &scan_budget(cancel))
}

fn scan_budget(cancel: &Cancel) -> ScanBudget {
    ScanBudget {
        cancel: cancel.clone(),
        ..ScanBudget::default()
    }
}

fn evaluate_route_contracts_over_graph(
    repo_root: &Path,
    graph: &serde_json::Value,
    changed_files: &BTreeSet<String>,
    budget: &ScanBudget,
) -> anyhow::Result<Option<RouteCheck>> {
    // The scan reads the whole tree, and without a route it answers nothing.
    if !graph_has_routes(graph) {
        return Ok(None);
    }
    // One tree scan answers for every route.
    let (mapped, unsearched) = route_map_for_change(repo_root, graph, budget, changed_files);
    // A cancelled scan holds the consumers it reached, not all of them.
    if mapped["scan"]["cancelled"] == true {
        anyhow::bail!("the route scan was cancelled");
    }
    let checked = shape_check_over(&mapped, None);

    // A changed file may be a client of any route. The handler of a touched route
    // is concerned when its keys are not known.
    let mut concerned: BTreeSet<&str> = changed_files.iter().map(String::as_str).collect();
    let mut findings = Vec::new();
    let checks = checked
        .get("checks")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    // One check per route, in the order of the map.
    let rows = mapped["routes"].as_array().into_iter().flatten();
    for (row, check) in rows.zip(checks) {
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
        if row["handler_keys_available"] != true {
            let handlers = row["handlers"].as_array().into_iter().flatten();
            concerned.extend(handlers.filter_map(|handler| handler["path"].as_str()));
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
    let left_out = |file: &&str| unsearched.contains(*file);
    Ok(Some(RouteCheck {
        findings,
        unsearched: concerned.into_iter().filter(left_out).count(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    /// A tree whose files are all in the graph, where `s.py` serves `/api/me`
    /// and `z.ts` reads a key of it that is not there.
    struct Tree {
        root: std::path::PathBuf,
        graph: Value,
    }

    const CLIENT: &str = "const r = await fetch('/api/me');\nconst d = await r.json();\nd.age;\n";

    impl Tree {
        fn new(tag: &str, others: &[(&str, &str)]) -> Self {
            let name = format!("dc_routes_{tag}_{}", std::process::id());
            let root = std::env::temp_dir().join(name);
            std::fs::remove_dir_all(&root).ok();
            std::fs::create_dir_all(&root).unwrap();
            let mut tree = Self {
                graph: json!({
                    "nodes": [{"id": "s.py::me", "name": "me", "path": "s.py", "line": 1,
                        "end_line": 2, "kind": "function"}],
                    "edges": [{"kind": "routes_to", "source": "GET /api/me",
                        "target": "s.py::me"}],
                }),
                root,
            };
            let handler = "def me():\n    return {\"name\": 1}\n";
            for (path, text) in others.iter().chain(&[("s.py", handler), ("z.ts", CLIENT)]) {
                std::fs::write(tree.root.join(path), text).unwrap();
                tree.name(path);
            }
            tree
        }

        fn name(&mut self, path: &str) {
            let node = json!({"id": path, "name": path, "path": path, "line": 0, "kind": "file"});
            self.graph["nodes"].as_array_mut().unwrap().push(node);
        }

        fn check(&self, changed: &str, budget: &ScanBudget) -> anyhow::Result<Option<RouteCheck>> {
            let changed = BTreeSet::from([changed.to_string()]);
            evaluate_route_contracts_over_graph(&self.root, &self.graph, &changed, budget)
        }

        /// How many breaks a change of `changed` has, and how many files that it
        /// concerns were left out.
        fn found(&self, changed: &str, budget: ScanBudget) -> (usize, usize) {
            let check = self.check(changed, &budget).unwrap().unwrap();
            (check.findings.len(), check.unsearched)
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.root).ok();
        }
    }

    /// The scan looks at the flag before it opens a file and nothing else here
    /// does, so with the flag tripped an error means that the scan was entered.
    #[test]
    fn the_tree_is_scanned_only_for_a_route_and_a_stopped_scan_is_no_answer() {
        let mut tree = Tree::new("stop", &[]);
        let cancel = Cancel::new();
        cancel.cancel();
        let stopped = scan_budget(&cancel);
        let found = tree.check("z.ts", &ScanBudget::default());
        let found = found.unwrap().unwrap().findings;
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].missing_in_handler, ["age"]);
        assert!(tree.check("z.ts", &stopped).is_err());

        tree.graph["edges"] = json!([]);
        assert!(tree.check("z.ts", &stopped).unwrap().is_none());
    }

    /// The changed client is the last file by name and the handler comes just
    /// before it. A budget for two files reads these two.
    #[test]
    fn a_limit_cuts_files_that_the_change_does_not_concern() {
        let sites = "fetch('/other');\n".repeat(3);
        let tree = Tree::new("limits", &[("a.ts", &sites), ("b.ts", "")]);
        let default = ScanBudget::default;
        let files = |max_files| ScanBudget {
            max_files,
            ..default()
        };
        assert_eq!(tree.found("z.ts", files(4)), (1, 0));
        assert_eq!(tree.found("z.ts", files(2)), (1, 0));
        assert_eq!(tree.found("z.ts", files(1)), (0, 1));
        assert_eq!(tree.found("z.ts", files(0)), (0, 1));
        // The route has no other client, so a change of this file concerns no route.
        assert_eq!(tree.found("b.ts", files(1)), (0, 0));

        let sites = |max_sites| ScanBudget {
            max_sites,
            ..default()
        };
        assert_eq!(tree.found("z.ts", sites(1)), (1, 0));
        assert_eq!(tree.found("z.ts", sites(0)), (0, 1));
        assert_eq!(tree.found("a.ts", sites(3)), (0, 0));
        assert_eq!(tree.found("a.ts", sites(2)), (0, 1));

        let size = |max_file_bytes| ScanBudget {
            max_file_bytes,
            ..default()
        };
        let bytes = CLIENT.len() as u64;
        assert_eq!(tree.found("z.ts", size(bytes)), (1, 0));
        assert_eq!(tree.found("z.ts", size(bytes - 1)), (0, 1));
    }

    /// The byte limit is fixed at 64 MiB, which these files reach before the
    /// client's turn by name. They are one file under many names.
    #[test]
    fn the_byte_limit_does_not_cut_the_changed_client() {
        let mut tree = Tree::new("bytes", &[("a00.ts", &" ".repeat(1 << 20))]);
        for n in 1..=64 {
            let name = format!("a{n:02}.ts");
            std::fs::hard_link(tree.root.join("a00.ts"), tree.root.join(&name)).unwrap();
            tree.name(&name);
        }
        assert_eq!(tree.found("z.ts", ScanBudget::default()), (1, 0));
    }
}
