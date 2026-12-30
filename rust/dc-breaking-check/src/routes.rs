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
    // is concerned when a client was found and the handler's keys are not known.
    // When the change edits that handler, any file may be a client that reads a key
    // it no longer returns.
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
        let handlers = row["handlers"].as_array().into_iter().flatten();
        let handlers: Vec<&str> = handlers.filter_map(|h| h["path"].as_str()).collect();

        // Check if this route's handler file (or any consumer file) was touched.
        let changed_handler = handlers.iter().find(|path| changed_files.contains(**path));
        let handler_touched = changed_handler.is_some();
        let handler_file = changed_handler
            .or(handlers.first())
            .map(ToString::to_string);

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
        if handler_touched {
            concerned.extend(unsearched.iter().map(String::as_str));
        }
        // Without a client there is nothing to compare the keys with.
        if row["handler_keys_available"] != true && row["consumers"] != serde_json::json!([]) {
            concerned.extend(handlers);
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
            let changed = changed.split(' ').map(str::to_string).collect();
            evaluate_route_contracts_over_graph(&self.root, &self.graph, &changed, budget)
        }

        /// How many breaks a change of `changed` (names with a space between) has,
        /// and how many files that it concerns were left out.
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

    /// `s.py` is 1,000 KiB and has 80 handlers, each charged for the whole file, so
    /// the 64 MiB for keys do not reach the one of `/api/me`, the last by path.
    fn many_handlers(tag: &str) -> Tree {
        let mut tree = Tree::new(tag, &[]);
        let handlers = "def me():\n    return {\"name\": 1}\n".repeat(80);
        let text = format!("{handlers}#{}\n", " ".repeat(1_000 << 10));
        std::fs::write(tree.root.join("s.py"), text).unwrap();
        for n in 0..79 {
            let id = format!("s.py::a{n}");
            let edge = json!({"kind": "routes_to", "source": format!("GET /a/{n}"), "target": id});
            let node = json!({"id": id, "name": format!("a{n}"), "path": "s.py",
                "line": 2 * n + 3, "end_line": 2 * n + 4, "kind": "function"});
            tree.graph["edges"].as_array_mut().unwrap().push(edge);
            tree.graph["nodes"].as_array_mut().unwrap().push(node);
        }
        tree
    }

    /// Most of the keys are read for no client, and the changed client's come
    /// first. The other handlers of the file may be left out, changed or not.
    #[test]
    fn the_key_limit_does_not_cut_the_handler_of_the_changed_client() {
        let tree = many_handlers("handlers");
        assert_eq!(tree.found("z.ts", ScanBudget::default()), (1, 0));
        assert_eq!(tree.found("s.py z.ts", ScanBudget::default()), (1, 0));
    }

    /// A changed client that calls all of them needs more than the limit.
    #[test]
    fn a_handler_whose_keys_the_limit_left_out_is_named() {
        let tree = many_handlers("left_out");
        let calls = (0..79).map(|n| format!("fetch('/a/{n}');\n"));
        std::fs::write(
            tree.root.join("z.ts"),
            CLIENT.to_string() + &calls.collect::<String>(),
        )
        .unwrap();
        assert_eq!(tree.found("z.ts", ScanBudget::default()), (0, 1));
    }

    /// `b.ts` reads the missing key and did not change; the client that changed
    /// does not read it.
    #[test]
    fn a_changed_handler_concerns_the_unchanged_clients_that_a_limit_cut() {
        let tree = Tree::new("cut", &[("b.ts", CLIENT)]);
        std::fs::write(tree.root.join("z.ts"), CLIENT.replace("age", "name")).unwrap();
        let files = |max_files| ScanBudget {
            max_files,
            ..ScanBudget::default()
        };
        assert_eq!(tree.found("s.py z.ts", files(3)), (1, 0));
        assert_eq!(tree.found("s.py z.ts", files(2)), (0, 1));
        // The handler stays as it was, so the change breaks no other client.
        assert_eq!(tree.found("z.ts", files(2)), (0, 0));
    }

    /// `s.py` no longer returns `age` and `z.ts`, which reads it, did not change.
    #[test]
    fn a_key_removed_from_the_handler_alone_is_a_break() {
        let tree = Tree::new("handler_alone", &[("b.ts", "")]);
        let check = tree.check("s.py", &ScanBudget::default());
        let check = check.unwrap().unwrap();
        assert_eq!(check.findings.len(), 1, "{check:?}");
        let found = &check.findings[0];
        assert!(found.blocking);
        assert_eq!(found.missing_in_handler, ["age"]);
        assert_eq!(found.handler_file.as_deref(), Some("s.py"));
        assert_eq!(check.unsearched, 0);

        // A client that was not searched may be the one that breaks.
        let files = |max_files| ScanBudget {
            max_files,
            ..ScanBudget::default()
        };
        assert_eq!(tree.found("s.py", files(1)), (0, 2));
        // A handler whose clients read what it returns is fine.
        let agrees = CLIENT.replace("age", "name");
        std::fs::write(tree.root.join("z.ts"), agrees).unwrap();
        assert_eq!(tree.found("s.py", ScanBudget::default()), (0, 0));
    }

    /// The keys of a changed handler with a client are read before those of the
    /// handlers that nothing calls.
    #[test]
    fn the_key_limit_does_not_cut_a_changed_handler_that_has_a_client() {
        let tree = many_handlers("handler_first");
        assert_eq!(tree.found("s.py", ScanBudget::default()), (1, 0));
    }

    #[test]
    fn a_changed_file_that_is_gone_is_not_left_out() {
        let mut tree = Tree::new("gone", &[("api", "")]);
        for path in ["gone/x.ts", "api/x.ts"] {
            tree.name(path);
            assert_eq!(tree.found(path, ScanBudget::default()), (0, 0), "{path}");
        }
    }
}
