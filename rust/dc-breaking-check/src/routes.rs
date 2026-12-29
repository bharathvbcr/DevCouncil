//! Unified API route impact and response-shape contract checks.
//!
//! Wraps `devmap_query::api_routes::{shape_check_over, api_impact_over}` and scopes
//! findings to routes whose handler or consumer files were touched by the diff.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use devmap_extract::secret::is_secret_path;
use devmap_query::api_routes::{
    api_impact_over, graph_has_routes, handler_text, route_map_for_change, shape_check_over,
    ScanBudget,
};
use devmap_query::{Cancel, StackedStore};
use devmap_store::Store;
use serde_json::{json, Value};

use crate::git::normalize_path;
use crate::model::{CachedSymbolDecl, DegradedReason, RouteContractFinding};

/// What the route check found.
#[derive(Debug)]
pub struct RouteCheck {
    pub findings: Vec<RouteContractFinding>,
    /// Why a break may be missing from `findings`.
    pub degraded: Vec<DegradedReason>,
}

/// A changed file as it was before the change.
pub struct FileBefore {
    pub path: String,
    pub source: String,
    pub decls: Vec<CachedSymbolDecl>,
}

/// The range under check.
#[derive(Clone, Copy)]
pub struct ChangedFiles<'a> {
    pub paths: &'a BTreeSet<String>,
    /// A changed file before the change, by its present path. `None` for a file
    /// that did not exist.
    pub before: &'a dyn Fn(&str) -> anyhow::Result<Option<FileBefore>>,
}

/// Evaluate route response-shape mismatches and API impact for routes
/// associated with the `changed` files. `None` when there was nothing to ask, and so
/// no file of the worktree was read.
pub fn evaluate_route_contracts(
    repo_root: &Path,
    store: &Store,
    changed: ChangedFiles<'_>,
    cancel: &Cancel,
) -> anyhow::Result<Option<RouteCheck>> {
    if changed.paths.is_empty() {
        return Ok(None);
    }
    let graph = devmap_query::graph_core_for_store_cancellable(store, cancel)?;
    evaluate_route_contracts_over_graph(
        repo_root,
        &graph,
        changed,
        &BTreeSet::new(),
        store,
        &scan_budget(cancel),
    )
}

/// Evaluate route response-shape mismatches and API impact over a [`StackedStore`].
pub fn evaluate_route_contracts_stacked(
    repo_root: &Path,
    stacked: &StackedStore,
    changed: ChangedFiles<'_>,
    cancel: &Cancel,
) -> anyhow::Result<Option<RouteCheck>> {
    if changed.paths.is_empty() {
        return Ok(None);
    }
    let graph = devmap_query::graph_core_for_stacked_cancellable(stacked, cancel)?;
    let edited = stacked.overlay().modified_files.keys();
    evaluate_route_contracts_over_graph(
        repo_root,
        &graph,
        changed,
        &edited
            .map(|path| normalize_path(&path.to_string_lossy()))
            .collect(),
        stacked.base_store(),
        &scan_budget(cancel),
    )
}

fn scan_budget(cancel: &Cancel) -> ScanBudget {
    ScanBudget {
        cancel: cancel.clone(),
        ..ScanBudget::default()
    }
}

/// `edited_in_lane` are the files that `indexed` does not hold as they are in
/// the graph.
fn evaluate_route_contracts_over_graph(
    repo_root: &Path,
    graph: &Value,
    changed: ChangedFiles<'_>,
    edited_in_lane: &BTreeSet<String>,
    indexed: &Store,
    budget: &ScanBudget,
) -> anyhow::Result<Option<RouteCheck>> {
    // The scan reads the whole tree, and without a route it answers nothing.
    if !graph_has_routes(graph) {
        return Ok(None);
    }
    let changed_files = changed.paths;
    // One tree scan answers for every route.
    let live = changed_files.union(edited_in_lane).cloned().collect();
    let (mapped, unsearched) = route_map_for_change(repo_root, graph, budget, &live, indexed)?;
    // A cancelled scan holds the consumers it reached, not all of them.
    if mapped["scan"]["cancelled"] == true {
        anyhow::bail!("the route scan was cancelled");
    }
    let checked = shape_check_over(&mapped, None);
    let sites_cut = mapped["scan"]["sites_dropped_budget"].as_u64() != Some(0);
    let mut client_may_be_missing = changed_files.iter().any(|file| unsearched.contains(file));

    let mut unproven = BTreeSet::new();
    let mut edits = HandlerEdits::new(repo_root, changed);
    let mut findings = Vec::new();
    // One check per route, in the order of the map.
    let rows = |of: &Value, key: &str| of[key].as_array().cloned().unwrap_or_default();
    for (row, check) in rows(&mapped, "routes").iter().zip(rows(&checked, "checks")) {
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
        let handlers: Vec<&Value> = row["handlers"].as_array().into_iter().flatten().collect();
        let handler_files: Vec<&str> = handlers
            .iter()
            .filter_map(|handler| handler["path"].as_str())
            .collect();
        let changed_handler = handler_files
            .iter()
            .copied()
            .find(|file| changed_files.contains(*file));
        let handler_file = changed_handler
            .or(handler_files.first().copied())
            .map(str::to_string);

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

        if changed_handler.is_none() && !consumer_touched {
            continue;
        }
        client_may_be_missing |= handler_files.iter().any(|file| unsearched.contains(*file));

        // Read by pattern, a handler can seem to have lost a key that it still
        // returns, so what it lost is a reason to look and not a proven break.
        let read: BTreeSet<&str> = row["consumers"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|client| client["accessed_keys"].as_array().into_iter().flatten())
            .filter_map(Value::as_str)
            .collect();
        let edit = edits.of(&handlers);
        client_may_be_missing |= edit.may_break() && (sites_cut || !unsearched.is_empty());
        let mut unsure: BTreeSet<String> = edit.keys_in_doubt(&read);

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

        // A changed client that reads a key no handler writes out is a break,
        // unless the handler writes none out or mentions the key elsewhere.
        if verdict != "mismatch" || !consumer_touched {
            missing_in_handler.clear();
        }
        let writes_keys_out = row["handler_keys"]
            .as_array()
            .is_some_and(|k| !k.is_empty());
        let mentioned = edits.words_of(&handlers);
        missing_in_handler.retain(|key| {
            let proven = writes_keys_out && !mentioned.contains(key);
            if !proven {
                unsure.insert(key.clone());
            }
            proven
        });
        unsure.retain(|key| !missing_in_handler.contains(key));
        if !unsure.is_empty() {
            let keys: Vec<String> = unsure.into_iter().collect();
            unproven.insert(format!("{verb} {route}: {}", keys.join(", ")));
        }
        if missing_in_handler.is_empty() {
            continue;
        }
        findings.push(RouteContractFinding {
            verb,
            route,
            handler_file,
            missing_in_handler,
            consumer_count: consumers.len(),
            risk,
            blocking: true,
        });
    }

    findings
        .sort_by(|a, b| (!a.blocking, &a.route, &a.verb).cmp(&(!b.blocking, &b.route, &b.verb)));
    let mut degraded = Vec::new();
    let mut degrade = |code: &str, message: String| {
        degraded.push(DegradedReason {
            code: code.to_string(),
            path: None,
            message,
        });
    };
    if client_may_be_missing {
        let message = scan_cut(&mapped["scan"], unsearched.len());
        degrade("route_scan_incomplete", message);
    }
    if !unproven.is_empty() {
        let shown: Vec<&str> = unproven.iter().take(5).map(String::as_str).collect();
        degrade(
            "route_shape_unproven",
            format!(
                "a client reads response fields that the handler may no longer return, on {} \
                 route(s): {}",
                unproven.len(),
                shown.join("; ")
            ),
        );
    }
    Ok(Some(RouteCheck { findings, degraded }))
}

/// Stands for the fields of a handler whose change could not be read.
const UNKNOWN_FIELDS: &str = "(the change of the handler could not be read)";

/// What a change took out of the handlers of one route.
#[derive(Default)]
struct HandlerEdit {
    /// Words that a handler had before and that none has now.
    lost: BTreeSet<String>,
    /// The words of the handlers now, when one of them has no earlier version:
    /// it is new, or it was moved or renamed.
    appeared: Option<BTreeSet<String>>,
    unreadable: bool,
}

impl HandlerEdit {
    fn may_break(&self) -> bool {
        self.unreadable || self.appeared.is_some() || !self.lost.is_empty()
    }

    /// Which of the keys that clients `read` this change may have taken away.
    fn keys_in_doubt(&self, read: &BTreeSet<&str>) -> BTreeSet<String> {
        let mut keys: BTreeSet<String> = read
            .iter()
            .filter(|key| {
                self.lost.contains(**key)
                    || self
                        .appeared
                        .as_ref()
                        .is_some_and(|now| !now.contains(**key))
            })
            .map(|key| key.to_string())
            .collect();
        if self.unreadable && !read.is_empty() {
            keys.insert(UNKNOWN_FIELDS.to_string());
        }
        keys
    }
}

/// Reads handlers as they are and as they were, each file once.
struct HandlerEdits<'a> {
    repo_root: &'a Path,
    changed: ChangedFiles<'a>,
    now: BTreeMap<String, Option<String>>,
    before: BTreeMap<String, Result<Option<FileBefore>, ()>>,
}

impl<'a> HandlerEdits<'a> {
    fn new(repo_root: &'a Path, changed: ChangedFiles<'a>) -> Self {
        Self {
            repo_root,
            changed,
            now: BTreeMap::new(),
            before: BTreeMap::new(),
        }
    }

    /// The words of one handler. `None` when its lines are not known, as in an
    /// index that is older than the file.
    fn words_now(&mut self, handler: &Value) -> Option<BTreeSet<String>> {
        let path = handler["path"].as_str()?;
        let root = self.repo_root;
        let source = self.now.entry(path.to_string()).or_insert_with(|| {
            let limit = devmap_extract::MAX_SOURCE_BYTES;
            devmap_extract::safe_fs::read_repo_source(Some(root), path, limit).ok()
        });
        Some(words(&handler_text(source.as_deref()?, handler)?))
    }

    fn words_of(&mut self, handlers: &[&Value]) -> BTreeSet<String> {
        let words = handlers
            .iter()
            .filter_map(|handler| self.words_now(handler));
        words.flatten().collect()
    }

    fn of(&mut self, handlers: &[&Value]) -> HandlerEdit {
        let mut edit = HandlerEdit::default();
        let now = self.words_of(handlers);
        for handler in handlers {
            let path = handler["path"].as_str().unwrap_or_default();
            // The keys of a secret file are not read, here or by the shape check.
            if !self.changed.paths.contains(path) || is_secret_path(path) {
                continue;
            }
            if self.words_now(handler).is_none() {
                edit.unreadable = true;
                continue;
            }
            let read = self.changed.before;
            let before = self.before.entry(path.to_string());
            match before.or_insert_with(|| read(path).map_err(|_| ())) {
                Err(()) => edit.unreadable = true,
                Ok(before) => match before
                    .as_ref()
                    .and_then(|file| words_before(file, path, handler))
                {
                    Some(old) => edit.lost.extend(old.difference(&now).cloned()),
                    None => edit.appeared = Some(now.clone()),
                },
            }
        }
        edit
    }
}

/// The words of `handler`, now in the file at `path`, before the change.
fn words_before(before: &FileBefore, path: &str, handler: &Value) -> Option<BTreeSet<String>> {
    // A qualified name spells its file, and the file can have moved.
    let id = handler["id"].as_str().unwrap_or_default();
    let name = id.strip_prefix(path).unwrap_or(id);
    let decl = before.decls.iter().find(|decl| {
        let own = decl.qualified_name.as_str();
        own.strip_prefix(before.path.as_str()).unwrap_or(own) == name
    })?;
    let span = json!({"path": before.path, "line": decl.start_line, "end_line": decl.end_line});
    Some(words(&handler_text(&before.source, &span)?))
}

fn words(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '$')
        .filter(|word| !word.is_empty())
        .map(str::to_string)
        .collect()
}

/// Says what the scan left out, in numbers: a path can be a secret one.
fn scan_cut(scan: &Value, unsearched: usize) -> String {
    let count = |key: &str| scan[key].as_u64().unwrap_or(0);
    let over_budget = count("files_skipped_budget");
    let over_size = count("files_over_size");
    let unreadable = (unsearched as u64).saturating_sub(over_budget + over_size);
    format!(
        "the search for clients of a changed route was cut: {over_budget} file(s) past the file \
         or byte limit, {over_size} over the size limit, {unreadable} unreadable, {} call \
         site(s) past the limit",
        count("sites_dropped_budget")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::extract_file_decls;

    const HANDLER: &str = "def me():\n    return {\"name\": 1}\n";

    fn client(key: &str) -> String {
        format!("const res = await fetch('/api/me');\nconst d = await res.json();\nd.{key};\n")
    }

    /// A tree whose files are all in the graph, with `s.py` serving `/api/me`,
    /// and an index that holds none of them.
    struct Tree {
        root: std::path::PathBuf,
        graph: Value,
        store: Store,
    }

    impl Tree {
        fn new(tag: &str, files: &[(&str, &str)]) -> Self {
            let name = format!("dc_routes_{tag}_{}", std::process::id());
            let root = std::env::temp_dir().join(name);
            std::fs::remove_dir_all(&root).ok();
            std::fs::create_dir_all(&root).unwrap();
            let mut nodes = vec![
                json!({"id": "s.py::me", "name": "me", "path": "s.py", "line": 1,
                "end_line": 2, "kind": "function"}),
            ];
            for (path, text) in files.iter().chain(&[("s.py", HANDLER)]) {
                std::fs::write(root.join(path), text).unwrap();
                nodes.push(json!({"id": path, "name": path, "path": path, "line": 0,
                    "kind": "file"}));
            }
            let edges = json!([{"kind": "routes_to", "source": "GET /api/me",
                "target": "s.py::me"}]);
            Self {
                store: Store::open(root.join("index.sqlite")).unwrap(),
                graph: json!({"nodes": nodes, "edges": edges}),
                root,
            }
        }

        /// Checks a change of one file, whose handler returned an `age` before.
        fn check(&self, changed: &str, budget: &ScanBudget) -> anyhow::Result<Option<RouteCheck>> {
            let before = HANDLER.replace("1}", "1, \"age\": 2}");
            self.check_from(&before, changed, budget)
        }

        fn check_from(
            &self,
            before: &str,
            changed: &str,
            budget: &ScanBudget,
        ) -> anyhow::Result<Option<RouteCheck>> {
            let paths = BTreeSet::from([changed.to_string()]);
            let before = |path: &str| {
                Ok(Some(FileBefore {
                    path: path.to_string(),
                    source: before.to_string(),
                    decls: extract_file_decls(&self.store, path, before, false).0,
                }))
            };
            let changed = ChangedFiles {
                paths: &paths,
                before: &before,
            };
            let edited = BTreeSet::new();
            let (root, graph) = (&self.root, &self.graph);
            evaluate_route_contracts_over_graph(root, graph, changed, &edited, &self.store, budget)
        }

        /// Whether the client of the changed handler was found, and whether the
        /// check says that it may have missed one.
        fn found_and_cut(&self, budget: &ScanBudget) -> (bool, bool) {
            let check = self.check("s.py", budget).unwrap().unwrap();
            assert!(check.findings.is_empty());
            let says = |code: &str| check.degraded.iter().any(|reason| reason.code == code);
            (says("route_shape_unproven"), says("route_scan_incomplete"))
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
        let mut tree = Tree::new("stop", &[("c.ts", &client("age"))]);
        let stopped = Cancel::new();
        stopped.cancel();
        let found = tree.check("c.ts", &ScanBudget::default());
        let found = found.unwrap().unwrap().findings;
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].missing_in_handler, ["age"]);
        assert_eq!(found[0].handler_file.as_deref(), Some("s.py"));
        assert!(tree.check("c.ts", &scan_budget(&stopped)).is_err());

        tree.graph["edges"] = json!([]);
        let unasked = tree.check("c.ts", &scan_budget(&stopped));
        assert!(unasked.unwrap().is_none());
    }

    /// Only the handler changed. A field that it no longer mentions and a client
    /// reads is a reason to look; a field that it still mentions is not, however
    /// it is returned, and neither is one that was missing before.
    #[test]
    fn a_changed_handler_is_in_doubt_by_the_fields_it_no_longer_mentions() {
        let budget = ScanBudget::default();
        let doubt = |tag: &str, before: &str, now: &str, reads: &str| {
            let tree = Tree::new(tag, &[("c.ts", &client(reads))]);
            std::fs::write(tree.root.join("s.py"), now).unwrap();
            let check = tree.check_from(before, "s.py", &budget).unwrap().unwrap();
            assert!(check.findings.is_empty(), "{tag}: {:?}", check.findings);
            let reasons = check.degraded.iter();
            reasons
                .map(|d| format!("{} {}", d.code, d.message))
                .collect::<String>()
        };
        let body = |body: &str| format!("def me():\n    {body}\n");
        let both = body("return {\"name\": 1, \"age\": 2}");
        let nested = body("return {\"user\": {\"name\": 1}, \"age\": 2}");
        let call = body("return jsonify(name=1, age=2)");
        for (tag, before) in [("plain", &both), ("nested", &nested), ("call", &call)] {
            let found = doubt(tag, before, HANDLER, "age");
            assert!(found.starts_with("route_shape_unproven "), "{found}");
            assert!(
                found.ends_with("on 1 route(s): GET /api/me: age"),
                "{found}"
            );
        }
        let moved = both.replace("me()", "you()");
        assert_ne!(doubt("moved", &moved, HANDLER, "age"), "");
        assert_eq!(doubt("moved2", &moved, HANDLER, "name"), "");

        assert_eq!(doubt("unread", &both, HANDLER, "name"), "");
        assert_eq!(doubt("added", HANDLER, &both, "name"), "");
        assert_eq!(doubt("older", HANDLER, HANDLER, "ok"), "");
        for (n, now) in [
            "return jsonify({\"name\": 1, \"age\": 2})",
            "return {\"name\": 1} | {\"age\": 2}",
            "return {\"user\": {\"name\": 1}, \"age\": 2}",
            "return dict(name=1, age=2)",
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(doubt(&format!("same{n}"), &both, &body(now), "age"), "");
        }
        // Shorter than the graph says: the index is older than the file.
        let grown = Tree::new("grown", &[("c.ts", &client("age"))]);
        std::fs::write(grown.root.join("s.py"), "\n").unwrap();
        assert_eq!(grown.found_and_cut(&budget), (true, false));
    }

    /// A client that starts to read a key no handler writes out breaks, unless
    /// the text of the handler leaves that open.
    #[test]
    fn a_changed_client_is_broken_only_by_a_handler_that_writes_its_keys_out() {
        let check = |tag: &str, handler: &str| {
            let tree = Tree::new(tag, &[("c.ts", &client("age"))]);
            std::fs::write(tree.root.join("s.py"), handler).unwrap();
            let check = tree.check("c.ts", &ScanBudget::default()).unwrap().unwrap();
            (check.findings.len(), check.degraded.len())
        };
        assert_eq!(check("written", HANDLER), (1, 0));
        assert_eq!(check("none", "def me():\n    return build()\n"), (0, 1));
        let elsewhere = "def me():\n    return {\"name\": 1, **more(age)}\n";
        assert_eq!(check("elsewhere", elsewhere), (0, 1));
    }

    #[test]
    fn an_unreadable_earlier_version_gives_no_verdict() {
        let tree = Tree::new("before", &[("c.ts", &client("age"))]);
        let paths = BTreeSet::from(["s.py".to_string()]);
        let before = |_: &str| anyhow::bail!("git failed");
        let changed = ChangedFiles {
            paths: &paths,
            before: &before,
        };
        let (none, budget) = (BTreeSet::new(), ScanBudget::default());
        let (root, graph) = (&tree.root, &tree.graph);
        let check =
            evaluate_route_contracts_over_graph(root, graph, changed, &none, &tree.store, &budget);
        let check = check.unwrap().unwrap();
        assert!(check.findings.is_empty());
        assert_eq!(check.degraded[0].code, "route_shape_unproven");
    }

    #[test]
    fn a_search_that_stops_at_a_limit_says_so_and_one_that_just_fits_does_not() {
        let last = client("age");
        let sites = "fetch('/other');\n".repeat(3);
        let tree = Tree::new("limits", &[("a.ts", &sites), ("b.ts", ""), ("z.ts", &last)]);
        let default = ScanBudget::default;
        let files = |max_files| {
            tree.found_and_cut(&ScanBudget {
                max_files,
                ..default()
            })
        };
        assert_eq!([files(4), files(3)], [(true, false), (false, true)]);
        let sites = |max_sites| {
            tree.found_and_cut(&ScanBudget {
                max_sites,
                ..default()
            })
        };
        assert_eq!([sites(4), sites(3)], [(true, false), (false, true)]);
        let bytes = last.len() as u64;
        let size = |max_file_bytes| {
            let max_files = 4;
            tree.found_and_cut(&ScanBudget {
                max_files,
                max_file_bytes,
                ..default()
            })
        };
        assert_eq!(
            [size(bytes), size(bytes - 1)],
            [(true, false), (false, true)]
        );
    }

    /// The byte limit is fixed at 64 MiB. With the handler, 63 files of 1 MiB
    /// stay under it and 64 do not; a small file still fits after the one that
    /// was left out. The large files are one file under many names.
    #[test]
    fn a_search_that_stops_at_the_byte_limit_says_so() {
        let filler = " ".repeat(1 << 20);
        let mut tree = Tree::new("bytes", &[("a00.ts", &filler), ("z.ts", &client("age"))]);
        let budget = ScanBudget::default();
        for n in 1..=63 {
            let name = format!("a{n:02}.ts");
            let from = tree.root.join("a00.ts");
            std::fs::hard_link(from, tree.root.join(&name)).unwrap();
            if n == 63 {
                assert_eq!(tree.found_and_cut(&budget), (true, false));
            }
            let nodes = tree.graph["nodes"].as_array_mut().unwrap();
            nodes.push(json!({"id": name, "name": name, "path": name, "line": 0, "kind": "file"}));
        }
        assert_eq!(tree.found_and_cut(&budget), (true, true));
    }

    #[test]
    fn a_break_found_before_the_limit_stands() {
        let tree = Tree::new(
            "both",
            &[("a.ts", &client("age")), ("z.ts", &client("name"))],
        );
        let max_files = 2;
        let budget = ScanBudget {
            max_files,
            ..ScanBudget::default()
        };
        assert_eq!(tree.found_and_cut(&budget), (true, true));
    }

    /// A limit cannot hide a break from a change that touches neither a handler
    /// nor a file that was left out. A changed file is read first, so it is only
    /// left out when it is refused itself.
    #[test]
    fn a_limit_matters_only_to_a_change_it_can_hide_a_break_from() {
        let tree = Tree::new(
            "scope",
            &[("a.ts", ""), ("m.ts", ""), ("z.ts", &client("age"))],
        );
        let max_files = 1;
        let one = ScanBudget {
            max_files,
            ..ScanBudget::default()
        };
        let unrelated = tree.check("m.ts", &one).unwrap().unwrap();
        assert!(unrelated.degraded.is_empty());
        let max_files = 2;
        let two = ScanBudget {
            max_files,
            ..ScanBudget::default()
        };
        assert!(tree.check("z.ts", &two).unwrap().unwrap().degraded.len() == 1);
        let max_file_bytes = 10;
        let small = ScanBudget {
            max_file_bytes,
            ..ScanBudget::default()
        };
        assert!(tree.check("z.ts", &small).unwrap().unwrap().degraded.len() == 1);
    }
}
