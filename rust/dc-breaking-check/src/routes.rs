//! Unified API route impact and response-shape contract checks.
//!
//! Wraps `devmap_query::api_routes::{shape_check_over, api_impact_over}` and scopes
//! findings to routes whose handler or consumer files were touched by the diff.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use devmap_extract::route_sites::{scan_file, ScannedRouteSiteRow};
use devmap_extract::secret::is_secret_path;
use devmap_query::api_routes::{
    api_impact_over, graph_has_routes, handler_text, route_map_for_change, shape_check_over,
    site_calls_route, ScanBudget,
};
use devmap_query::{Cancel, StackedStore};
use devmap_store::Store;
use serde_json::{json, Value};

use crate::bindings::{bindings, file_key, go_module, reexports, Binding, Reexport};
use crate::git::normalize_path;
use crate::model::{CachedSymbolDecl, DegradedReason, RouteContractFinding};
use crate::returns::HandlerText;

/// What the route check found.
#[derive(Debug)]
pub struct RouteCheck {
    pub findings: Vec<RouteContractFinding>,
    /// How many files the change concerns that were not searched to the end. A
    /// break may be missing from `findings` unless it is zero.
    pub unsearched: usize,
    /// Routes with the fields that a client reads and that the handler may no
    /// longer return. The code cannot tell, so they are not in `findings`.
    pub unproven: BTreeSet<String>,
}

impl RouteCheck {
    /// Why a break may be missing from `findings`.
    pub fn degraded(&self) -> Vec<DegradedReason> {
        let mut reasons = Vec::new();
        let mut degrade = |code: &str, message: String| {
            reasons.push(DegradedReason {
                code: code.to_string(),
                path: None,
                message,
            });
        };
        if self.unsearched > 0 {
            degrade(
                "route_scan_incomplete",
                format!(
                    "{} file(s) that this change concerns were not searched to the end: past a \
                     limit of the scan, too large or unreadable",
                    self.unsearched
                ),
            );
        }
        if !self.unproven.is_empty() {
            let shown: Vec<&str> = self.unproven.iter().take(5).map(String::as_str).collect();
            degrade(
                "route_shape_unproven",
                format!(
                    "a client reads response fields that the handler may no longer return, on {} \
                     route(s): {}",
                    self.unproven.len(),
                    shown.join("; ")
                ),
            );
        }
        reasons
    }
}

/// A file as it was before the change.
pub struct FileBefore {
    pub path: String,
    pub source: String,
    pub decls: Vec<CachedSymbolDecl>,
}

/// The range under check.
#[derive(Clone, Copy)]
pub struct ChangedFiles<'a> {
    pub paths: &'a BTreeSet<String>,
    /// A file before the change, by its present path. `None` for a file that did
    /// not exist.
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

    // A changed file may be a client of any route. The handler of a touched route
    // is concerned when a client was found and the handler's keys are not known.
    // When the change edits that handler, any file may be a client that reads a key
    // it no longer returns.
    let mut concerned: BTreeSet<&str> = changed_files.iter().map(String::as_str).collect();
    let mut unproven = BTreeSet::new();
    let mut versions = Versions::new(repo_root, graph, changed, &budget.cancel);
    // Without a client that reads a key there is nothing to lose.
    let mut routes = mapped["routes"].as_array().into_iter().flatten();
    let rebound_files = if routes.any(|row| !keys_read(row).is_empty()) {
        versions.bindings()
    } else {
        Vec::new()
    };
    let mut findings = Vec::new();
    // One check per route, in the order of the map.
    let rows = mapped["routes"].as_array().into_iter().flatten();
    let checks = checked["checks"].as_array().into_iter().flatten();
    for (row, check) in rows.zip(checks) {
        let route = check["route"].as_str().unwrap_or("").to_string();
        if route.is_empty() {
            continue;
        }
        let verb = check["verb"].as_str().unwrap_or("ANY").to_string();
        let handlers: Vec<&Value> = row["handlers"].as_array().into_iter().flatten().collect();
        let handler_files: Vec<&str> = handlers
            .iter()
            .filter_map(|handler| handler["path"].as_str())
            .collect();

        // Check if this route's handler file (or any consumer file) was touched.
        let changed_handler = handler_files
            .iter()
            .find(|path| changed_files.contains(**path));
        let handler_touched = changed_handler.is_some();
        let handler_file = changed_handler
            .or(handler_files.first())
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

        let rebound = Rebound::of(row, &rebound_files);
        let is_rebound = rebound.unreadable || !rebound.dropped.is_empty();
        if !handler_touched && !consumer_touched && !is_rebound {
            continue;
        }
        if handler_touched || is_rebound {
            concerned.extend(unsearched.iter().map(String::as_str));
        }
        // Without a client there is nothing to compare the keys with.
        if row["handler_keys_available"] != true && row["consumers"] != json!([]) {
            concerned.extend(&handler_files);
        }

        // Read by pattern, a handler can seem to have lost a key that it still
        // returns, so what it lost is a reason to look and not a proven break.
        let read = keys_read(row);
        let edit = versions.edit_of(&handlers, &rebound);
        let mut unsure = edit.keys_in_doubt(&read);

        // A client that starts to read a key no handler writes out is a break,
        // unless the handler writes none out or mentions the key elsewhere. A
        // changed client that read it before is one too when the handler wrote it
        // then. Every other key was missing before the change.
        let mut missing_in_handler: Vec<String> = Vec::new();
        if check["verdict"] == "mismatch" {
            let writes_keys_out = row["handler_keys"] != json!([]);
            let mentioned = versions.text_of(&handlers).words;
            let missing = check["missing_in_handler"].as_array().into_iter().flatten();
            for key in missing.filter_map(Value::as_str) {
                let readers = readers_of(row, key);
                let wrote_out = edit.wrote_out.contains(key);
                let starts =
                    versions.reading_starts(key, &readers, row, handler_touched, wrote_out);
                let changed_reader = readers.iter().any(|path| changed_files.contains(*path));
                if starts == Some(false) && !(changed_reader && wrote_out) {
                    continue;
                }
                if starts.is_some() && writes_keys_out && !mentioned.contains(key) {
                    unsure.remove(key);
                    missing_in_handler.push(key.to_string());
                } else {
                    unsure.insert(key.to_string());
                }
            }
        }
        missing_in_handler.sort();
        missing_in_handler.dedup();
        if !unsure.is_empty() {
            let keys: Vec<String> = unsure.into_iter().collect();
            unproven.insert(format!("{verb} {route}: {}", keys.join(", ")));
        }

        let risk = impact
            .get("risk")
            .and_then(|v| v.as_str())
            .unwrap_or("low")
            .to_string();
        let is_mismatch = !missing_in_handler.is_empty();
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

    // A stopped check holds the files it reached, not all of them.
    budget.cancel.check()?;
    findings
        .sort_by(|a, b| (!a.blocking, &a.route, &a.verb).cmp(&(!b.blocking, &b.route, &b.verb)));
    let left_out = |file: &&str| unsearched.contains(*file);
    Ok(Some(RouteCheck {
        findings,
        unsearched: concerned.into_iter().filter(left_out).count(),
        unproven,
    }))
}

/// The keys that clients read from the route of `row`.
fn keys_read(row: &Value) -> BTreeSet<&str> {
    let clients = row["consumers"].as_array().into_iter().flatten();
    clients
        .flat_map(|client| client["accessed_keys"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .collect()
}

/// The files that read `key` from the route of `row`.
fn readers_of<'a>(row: &'a Value, key: &str) -> BTreeSet<&'a str> {
    let clients = row["consumers"].as_array().into_iter().flatten();
    clients
        .filter(|client| {
            let mut keys = client["accessed_keys"].as_array().into_iter().flatten();
            keys.any(|read| read == key)
        })
        .filter_map(|client| client["path"].as_str())
        .collect()
}

/// Stands for the fields of a handler whose change could not be read.
const UNKNOWN_FIELDS: &str = "(the change of the handler could not be read)";

/// What a change took out of the handlers of one route.
#[derive(Default)]
struct HandlerEdit {
    /// What a handler named or wrote out before and none does now.
    lost: BTreeSet<String>,
    /// The handlers now, when one of them has no earlier version: it is new, or it
    /// was moved or renamed. Also when the one it replaced was not found.
    appeared: Option<HandlerText>,
    /// The fields that the changed handlers wrote out before.
    wrote_out: BTreeSet<String>,
    unreadable: bool,
}

impl HandlerEdit {
    /// Adds what `old` could return and `now` cannot.
    fn lose(&mut self, old: &HandlerText, now: &HandlerText) {
        let unnamed = old.words.difference(&now.words);
        let unwritten = old.returned.iter().filter(|field| !now.can_return(field));
        self.lost.extend(unnamed.chain(unwritten).cloned());
    }

    /// Which of the keys that clients `read` this change may have taken away.
    fn keys_in_doubt(&self, read: &BTreeSet<&str>) -> BTreeSet<String> {
        let gone = |key: &str| {
            let appeared = self.appeared.as_ref();
            self.lost.contains(key) || appeared.is_some_and(|now| !now.can_return(key))
        };
        let keys = read.iter().filter(|key| gone(key));
        let mut keys: BTreeSet<String> = keys.map(ToString::to_string).collect();
        if self.unreadable && !read.is_empty() {
            keys.insert(UNKNOWN_FIELDS.to_string());
        }
        keys
    }
}

/// The routes that one changed file registers.
struct FileBindings {
    path: String,
    /// `None` when the earlier version could not be read.
    before: Option<Vec<Binding>>,
    now: Vec<Binding>,
}

/// A handler that a file bound to a route before the change and does not now.
struct Dropped<'a> {
    path: &'a str,
    binding: &'a Binding,
    /// Whether the route is the one it served, and not another one of the same
    /// path that was there before as well.
    replaced: bool,
}

/// How a change bound one route to other handlers.
#[derive(Default)]
struct Rebound<'a> {
    dropped: Vec<Dropped<'a>>,
    /// The present registrations in the file of the route, when that changed.
    now: Vec<&'a Binding>,
    /// The earlier registrations in the file of the route could not be read.
    unreadable: bool,
}

impl<'a> Rebound<'a> {
    fn of(row: &Value, files: &'a [FileBindings]) -> Self {
        let mut rebound = Self::default();
        let is_home = |file: &FileBindings| row["file"] == file.path.as_str();
        let home = files.iter().find(|file| is_home(file));
        let home_before = home.and_then(|file| file.before.as_ref());
        let is_new = home_before.is_some_and(|all| !all.iter().any(|b| b.is_for(row)));
        for file in files {
            let now = file.now.iter().filter(|binding| binding.is_for(row));
            let now: Vec<&Binding> = now.collect();
            let own = is_home(file);
            // A route of the same path in another file is another route, unless
            // that file gave it up.
            if own || now.is_empty() {
                let before = file.before.iter().flatten().filter(|b| b.is_for(row));
                let gone = before.filter(|old| !now.iter().any(|b| b.same_handler(old)));
                rebound.dropped.extend(gone.map(|binding| Dropped {
                    path: &file.path,
                    binding,
                    replaced: own || is_new,
                }));
            }
            if own {
                rebound.unreadable = file.before.is_none();
                rebound.now = now;
            }
        }
        rebound
    }
}

/// How many files are searched for a handler that a route no longer names.
const MAX_HANDLER_FILES: usize = 16;

/// A handler as a module exports it.
#[derive(Clone)]
struct Exported {
    /// The name that is exported: of the handler, or of the class or the object that
    /// has it.
    root: String,
    is_handler: bool,
    /// The handler, and its class when that is known.
    name: String,
    class: Option<String>,
}

impl Exported {
    /// The same handler where `passed_on` takes it from.
    fn through(&self, passed_on: &Reexport) -> Self {
        let root = passed_on.name.clone();
        if root == "*" {
            // The object is a module, which exports the handler itself.
            return Self {
                root: self.name.clone(),
                is_handler: true,
                class: None,
                ..self.clone()
            };
        }
        let mut next = self.clone();
        // A default export is declared by a name that only its own file knows.
        let known = (root != "default").then(|| root.clone());
        if self.is_handler {
            next.name = known.unwrap_or(next.name);
        } else if self.class.is_some() {
            next.class = known;
        }
        Self { root, ..next }
    }
}

/// Reads files as they are and as they were, each one once.
struct Versions<'a> {
    repo_root: &'a Path,
    graph: &'a Value,
    changed: ChangedFiles<'a>,
    cancel: &'a Cancel,
    now: BTreeMap<String, Option<String>>,
    before: BTreeMap<String, Result<Option<FileBefore>, ()>>,
    /// The calls in a file before the change. `None` when it could not be read.
    calls_before: BTreeMap<String, Option<Vec<ScannedRouteSiteRow>>>,
    /// The names that a file passed on before the change.
    reexports_before: BTreeMap<String, Vec<Reexport>>,
    /// The present paths of all files by the `file_key` that each had before.
    modules_before: Option<BTreeMap<String, Vec<String>>>,
}

impl<'a> Versions<'a> {
    fn new(
        repo_root: &'a Path,
        graph: &'a Value,
        changed: ChangedFiles<'a>,
        cancel: &'a Cancel,
    ) -> Self {
        Self {
            repo_root,
            graph,
            changed,
            cancel,
            now: BTreeMap::new(),
            before: BTreeMap::new(),
            calls_before: BTreeMap::new(),
            reexports_before: BTreeMap::new(),
            modules_before: None,
        }
    }

    /// Whether more files read `key` from the route of `row` than before the
    /// change. `readers` are those that do now, as they are in the worktree. They
    /// are counted, because a change can move a client to another file. `None` when
    /// it cannot be told: a file could not be read, the files read the key from
    /// another path and `route_can_have_moved`, or an earlier reader still calls the
    /// route. One of its clients may have moved, or it stopped reading the key. When
    /// the handler `wrote_out` the key before, that makes no difference.
    fn reading_starts(
        &mut self,
        key: &str,
        readers: &BTreeSet<&str>,
        row: &Value,
        route_can_have_moved: bool,
        wrote_out: bool,
    ) -> Option<bool> {
        let part = |name: &str| row[name].as_str().unwrap_or("");
        let (route, verb) = (part("path"), part("verb"));
        let clients = row["consumers"].as_array().into_iter().flatten();
        let clients: BTreeSet<&str> = clients.filter_map(|c| c["path"].as_str()).collect();
        let paths = self.changed.paths.iter().map(String::as_str);
        let others = paths.filter(|path| !readers.contains(path));
        let others = others.filter(|path| devmap_extract::is_indexable_source(path));
        let (mut from_route, mut from_any, mut in_doubt) = (0, 0, 0);
        for path in readers.iter().copied().chain(others) {
            if from_route == readers.len() {
                break;
            }
            let calls = self.calls_before(path)?.iter();
            let reads = calls.filter(|call| call.accessed_keys.iter().any(|read| read == key));
            let mut reads = reads.peekable();
            from_any += usize::from(reads.peek().is_some());
            let here = reads.any(|call| site_calls_route(&call.url, &call.verb, route, verb));
            if here && !wrote_out && !readers.contains(path) && clients.contains(path) {
                in_doubt += 1;
            } else {
                from_route += usize::from(here);
            }
        }
        if from_route == readers.len() {
            Some(false)
        } else if from_route + in_doubt >= readers.len()
            || (route_can_have_moved && from_any >= readers.len())
        {
            None
        } else {
            Some(true)
        }
    }

    fn calls_before(&mut self, path: &str) -> Option<&[ScannedRouteSiteRow]> {
        if !self.calls_before.contains_key(path) {
            if self.cancel.is_cancelled() {
                return None;
            }
            let scan = |file: &FileBefore| scan_file(&file.path, &file.source).rows;
            let before = self.file_before(path);
            let calls = before.map(|file| file.map(scan).unwrap_or_default());
            self.calls_before.insert(path.to_string(), calls);
        }
        self.calls_before.get(path)?.as_deref()
    }

    /// A file before the change. `None` when it could not be read.
    fn file_before(&mut self, path: &str) -> Option<Option<&FileBefore>> {
        if !self.before.contains_key(path) {
            let before = (self.changed.before)(path).map_err(|_| ());
            self.before.insert(path.to_string(), before);
        }
        self.before.get(path)?.as_ref().ok().map(Option::as_ref)
    }

    fn source_now(&mut self, path: &str) -> Option<&str> {
        let root = self.repo_root;
        let source = self.now.entry(path.to_string()).or_insert_with(|| {
            let limit = devmap_extract::MAX_SOURCE_BYTES;
            devmap_extract::safe_fs::read_repo_source(Some(root), path, limit).ok()
        });
        source.as_deref()
    }

    /// The changed files that register a route, or that may have done so.
    fn bindings(&mut self) -> Vec<FileBindings> {
        let mut files = Vec::new();
        let mut earlier = BTreeMap::new();
        for path in self.changed.paths {
            if self.cancel.is_cancelled() {
                break;
            }
            if !devmap_extract::is_indexable_source(path) {
                continue;
            }
            let read = |file: &FileBefore| bindings(&file.path, &file.source);
            let before = self.file_before(path);
            let old_path = before.flatten().map_or(path, |file| &file.path);
            if old_path != path {
                earlier.insert(file_key(path), file_key(old_path));
            }
            let old_path = old_path.clone();
            let mut before = before.map(|file| file.map(read).unwrap_or_default());
            for binding in before.iter_mut().flatten() {
                binding.resolve(&old_path, &BTreeMap::new());
            }
            let now = self.source_now(path).map(|source| bindings(path, source));
            let now = now.unwrap_or_default();
            if !now.is_empty() || before.as_ref().is_none_or(|before| !before.is_empty()) {
                let path = path.clone();
                files.push(FileBindings { path, before, now });
            }
        }
        for file in &mut files {
            for binding in &mut file.now {
                binding.resolve(&file.path, &earlier);
            }
        }
        files
    }

    /// The declarations of `name` in one file before the change, of a method of
    /// `class` when there is one. `None` when they could not be read.
    fn declared_before(
        &mut self,
        path: &str,
        name: &str,
        class: Option<&str>,
    ) -> Option<Vec<HandlerText>> {
        let Some(file) = self.file_before(path)? else {
            return Some(Vec::new());
        };
        let is_in = |decl: &CachedSymbolDecl, class: &str| {
            let own = decl.qualified_name.rsplit("::").next().unwrap_or_default();
            let mut parts = own.rsplit('.');
            parts.next() == Some(name) && parts.next() == Some(class)
        };
        let decls = file.decls.iter().filter(|decl| decl.name == name);
        let decls = decls.filter(|decl| class.is_none_or(|class| is_in(decl, class)));
        decls.map(|decl| text_of_decl(file, decl)).collect()
    }

    /// What a handler that a file no longer binds was before the change: one text
    /// for each declaration that it can be, and none when it cannot be told.
    ///
    /// The flag says that they were found where the registration takes the name
    /// from. Otherwise they only share it, and are a guess.
    fn handler_before(
        &mut self,
        dropped: &Dropped<'_>,
        now: &[&Binding],
    ) -> (Vec<HandlerText>, bool) {
        let (path, binding) = (dropped.path, dropped.binding);
        let name = binding.handler.as_str();
        if name.is_empty() {
            // It is a function, or it wraps one that is written elsewhere.
            let stays = now.iter().any(|now| binding.wraps(&now.handler));
            let known = stays || binding.is_inline;
            let text = known.then(|| binding.arguments.clone());
            return (text.into_iter().collect(), true);
        }
        let class = binding.class.as_deref();
        if binding.module.is_none() {
            match self.declared_before(path, name, class) {
                Some(found) if found.is_empty() => {}
                found => return (found.unwrap_or_default(), true),
            }
        }
        let graph = self.graph;
        let nodes = graph["nodes"].as_array().into_iter().flatten();
        let named = nodes.filter(|node| node["name"] == name && node["kind"] != "file");
        let mut files: BTreeSet<&str> = named.filter_map(|node| node["path"].as_str()).collect();
        let found = if path.ends_with(".go") {
            self.in_go_package_before(path, binding, &files)
        } else if let Some(module) = &binding.module {
            let wanted = Exported {
                root: binding.exported_name().to_string(),
                is_handler: !binding.is_member(),
                name: name.to_string(),
                class: class.map(str::to_string),
            };
            self.exported_before(module, wanted, &files)
        } else {
            Vec::new()
        };
        if !found.is_empty() {
            return (found, true);
        }
        if files.len() > MAX_HANDLER_FILES {
            return (Vec::new(), false);
        }
        files.extend(self.changed_sources());
        (self.all_declared_before(files, name, None), false)
    }

    fn changed_sources(&self) -> impl Iterator<Item = &'a str> {
        let changed = self.changed.paths.iter().map(String::as_str);
        changed.filter(|path| devmap_extract::is_indexable_source(path))
    }

    /// The handler in the package that the file at `path` takes it from: its own one,
    /// or an imported one that is in the repository. `named` are the files that
    /// declare the name now. Empty when it is in neither.
    fn in_go_package_before(
        &mut self,
        path: &str,
        binding: &Binding,
        named: &BTreeSet<&str>,
    ) -> Vec<HandlerText> {
        let (name, class) = (binding.handler.as_str(), binding.class.as_deref());
        let package = match &binding.module {
            Some(module) => self.go_folder_before(path, module),
            // The object before the name can be of any package.
            None if !binding.is_bare() && class.is_none() => None,
            None => Some(folder(&self.path_before(path)).to_string()),
        };
        let Some(package) = package else {
            return Vec::new();
        };
        let mut files = Vec::new();
        for path in named.iter().copied().chain(self.changed_sources()) {
            let before = self.path_before(path);
            let is_part = before.ends_with(".go") && !before.ends_with("_test.go");
            if is_part && folder(&before) == package && !files.contains(&path) {
                files.push(path);
            }
        }
        if files.len() > MAX_HANDLER_FILES {
            return Vec::new();
        }
        self.all_declared_before(files, name, class)
    }

    /// The folder of the package that the file at `path` imports as `module`. `None`
    /// when the `go.mod` of the file does not name it as one of its own.
    fn go_folder_before(&mut self, path: &str, module: &str) -> Option<String> {
        let path = self.path_before(path);
        let mut root = folder(&path);
        loop {
            let place = |rest: &str| {
                Vec::from_iter([root, rest].into_iter().filter(|p| !p.is_empty())).join("/")
            };
            if let Some(Some(file)) = self.file_before(&place("go.mod")) {
                let rest = module.strip_prefix(go_module(&file.source)?)?;
                return (rest.is_empty() || rest.starts_with('/'))
                    .then(|| place(rest.trim_start_matches('/')));
            }
            if root.is_empty() {
                return None;
            }
            root = folder(root);
        }
    }

    /// The handler where `module` takes it from: its own declaration, or the one of a
    /// file whose names it passes on. Empty when that is not found, and when the way is
    /// longer than `MAX_HANDLER_FILES`.
    fn exported_before(
        &mut self,
        module: &str,
        wanted: Exported,
        named: &BTreeSet<&str>,
    ) -> Vec<HandlerText> {
        let mut found = Vec::new();
        let mut seen = BTreeSet::new();
        let mut open = vec![(self.files_of_module(module, named), wanted)];
        while let Some((files, wanted)) = open.pop() {
            for path in files {
                if !seen.insert((path.clone(), wanted.root.clone())) {
                    continue;
                }
                if seen.len() > MAX_HANDLER_FILES {
                    return Vec::new();
                }
                let Some(here) = self.declared_before(&path, &wanted.name, wanted.class.as_deref())
                else {
                    return Vec::new();
                };
                if !here.is_empty() {
                    found.extend(here);
                    continue;
                }
                let Some(passed_on) = self.reexports_before(&path) else {
                    return Vec::new();
                };
                let by_name = passed_on.iter().filter(|r| r.exported == wanted.root);
                let mut next = Vec::from_iter(by_name.map(|r| (r.clone(), wanted.through(r))));
                if next.is_empty() && wanted.root != "default" {
                    let all = passed_on.iter().filter(|r| r.exported == "*");
                    next.extend(all.map(|r| (r.clone(), wanted.clone())));
                }
                for (passed_on, wanted) in next {
                    let files = match &passed_on.module {
                        Some(module) => self.files_of_module(module, named),
                        None => vec![path.clone()],
                    };
                    open.push((files, wanted));
                }
            }
        }
        found
    }

    fn reexports_before(&mut self, path: &str) -> Option<Vec<Reexport>> {
        if !self.reexports_before.contains_key(path) {
            let file = self.file_before(path)?;
            let found = file.map(|file| reexports(&file.path, &file.source));
            let found = found.unwrap_or_default();
            self.reexports_before.insert(path.to_string(), found);
        }
        self.reexports_before.get(path).cloned()
    }

    /// The files that `module` can name, by their present paths: the one at that path,
    /// or else those whose path ends with it. When these are too many, only the ones of
    /// `named`.
    fn files_of_module(&mut self, module: &str, named: &BTreeSet<&str>) -> Vec<String> {
        if self.modules_before.is_none() {
            let graph = self.graph;
            let nodes = graph["nodes"].as_array().into_iter().flatten();
            let files = nodes.filter(|node| node["kind"] == "file");
            let files = files.filter_map(|node| node["path"].as_str());
            let files: BTreeSet<&str> = files.chain(self.changed_sources()).collect();
            let mut modules: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for path in files {
                let key = file_key(&self.path_before(path));
                modules.entry(key).or_default().push(path.to_string());
            }
            self.modules_before = Some(modules);
        }
        let modules = self.modules_before.iter().flatten();
        let mut files = Vec::new();
        for (key, paths) in modules {
            if key == module {
                return paths.clone();
            }
            if key
                .strip_suffix(module)
                .is_some_and(|rest| rest.ends_with('/'))
            {
                files.extend(paths.iter().cloned());
            }
        }
        if files.len() > MAX_HANDLER_FILES {
            files.retain(|path| named.contains(path.as_str()));
        }
        files
    }

    /// The path of a file before the change.
    fn path_before(&mut self, path: &str) -> String {
        let is_changed = self.changed.paths.contains(path);
        let before = is_changed.then(|| self.file_before(path)).flatten();
        let before = before.flatten().map_or(path, |file| &file.path);
        before.to_string()
    }

    /// As `declared_before`, for several files. Empty when one could not be read.
    fn all_declared_before<'p>(
        &mut self,
        paths: impl IntoIterator<Item = &'p str>,
        name: &str,
        class: Option<&str>,
    ) -> Vec<HandlerText> {
        let found = paths
            .into_iter()
            .map(|path| self.declared_before(path, name, class))
            .collect::<Option<Vec<_>>>();
        found.unwrap_or_default().concat()
    }

    /// One handler. `None` when its lines are not known, as in an index that is
    /// older than the file.
    fn text_now(&mut self, handler: &Value) -> Option<HandlerText> {
        let path = handler["path"].as_str()?;
        let text = handler_text(self.source_now(path)?, handler)?;
        Some(HandlerText::read(path, &text))
    }

    /// The handlers of one route whose lines are known.
    fn text_of(&mut self, handlers: &[&Value]) -> HandlerText {
        HandlerText::join(handlers.iter().filter_map(|handler| self.text_now(handler)))
    }

    fn edit_of(&mut self, handlers: &[&Value], rebound: &Rebound<'_>) -> HandlerEdit {
        let mut edit = HandlerEdit::default();
        let mut now = self.text_of(handlers);
        // The graph has no handler for a registration that does not name one.
        if !rebound.dropped.is_empty() {
            let unnamed = rebound.now.iter().filter(|b| b.handler.is_empty());
            let unnamed = unnamed.map(|b| b.arguments.clone());
            now = HandlerText::join(unnamed.chain([now]));
        }
        for handler in handlers {
            let path = handler["path"].as_str().unwrap_or_default();
            // The keys of a secret file are not read, here or by the shape check.
            if !self.changed.paths.contains(path) || is_secret_path(path) {
                continue;
            }
            if self.text_now(handler).is_none() {
                edit.unreadable = true;
                continue;
            }
            let Some(before) = self.file_before(path) else {
                edit.unreadable = true;
                continue;
            };
            let Some(old) = before.and_then(|file| text_before(file, path, handler)) else {
                edit.appeared = Some(now.clone());
                continue;
            };
            edit.lose(&old, &now);
            edit.wrote_out.extend(old.returned);
        }
        if rebound.unreadable {
            edit.appeared = Some(now.clone());
        }
        for dropped in &rebound.dropped {
            // A registration that now wraps the handler still binds it.
            let name = &dropped.binding.handler;
            if rebound.now.iter().any(|b| b.wraps(name)) {
                continue;
            }
            let (old, is_placed) = self.handler_before(dropped, &rebound.now);
            if old.is_empty() || !is_placed {
                edit.appeared = Some(now.clone());
            }
            let is_known = is_placed && old.len() == 1 && dropped.replaced;
            let old = HandlerText::join(old);
            edit.lose(&old, &now);
            if is_known {
                edit.wrote_out.extend(old.returned);
            }
        }
        edit
    }
}

/// The folder of a file or of another folder. Empty for one at the root.
fn folder(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(folder, _)| folder)
}

/// `handler`, now in the file at `path`, before the change.
fn text_before(before: &FileBefore, path: &str, handler: &Value) -> Option<HandlerText> {
    // A qualified name spells its file, and the file can have moved.
    let id = handler["id"].as_str().unwrap_or_default();
    let name = id.strip_prefix(path).unwrap_or(id);
    let decl = before.decls.iter().find(|decl| {
        let own = decl.qualified_name.as_str();
        own.strip_prefix(before.path.as_str()).unwrap_or(own) == name
    })?;
    text_of_decl(before, decl)
}

fn text_of_decl(file: &FileBefore, decl: &CachedSymbolDecl) -> Option<HandlerText> {
    let span = json!({"path": file.path, "line": decl.start_line, "end_line": decl.end_line});
    let text = handler_text(&file.source, &span)?;
    Some(HandlerText::read(&file.path, &text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::extract_file_decls;
    use anyhow::Context;

    /// A tree whose files are all in the graph, where `s.py` serves `/api/me`,
    /// and an index that holds none of them.
    struct Tree {
        root: std::path::PathBuf,
        graph: Value,
        store: Store,
    }

    const HANDLER: &str = "def me():\n    return {\"name\": 1}\n";

    fn client(key: &str) -> String {
        CLIENT.replace("age", key)
    }

    const CLIENT: &str = "const r = await fetch('/api/me');\nconst d = await r.json();\nd.age;\n";

    impl Tree {
        /// With a client `z.ts` that reads a key which is not there.
        fn new(tag: &str, others: &[(&str, &str)]) -> Self {
            Self::of(tag, &[others, &[("z.ts", CLIENT)]].concat())
        }

        fn of(tag: &str, files: &[(&str, &str)]) -> Self {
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
                store: Store::open(root.join("index.sqlite")).unwrap(),
                root,
            };
            for (path, text) in files.iter().chain(&[("s.py", HANDLER)]) {
                std::fs::write(tree.root.join(path), text).unwrap();
                tree.name(path);
            }
            tree
        }

        fn name(&mut self, path: &str) {
            let node = json!({"id": path, "name": path, "path": path, "line": 0, "kind": "file"});
            self.graph["nodes"].as_array_mut().unwrap().push(node);
        }

        /// Checks a change of files (names with a space between), of which a handler
        /// returned an `age` before.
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
            self.check_with(&|_| Ok(before.to_string()), changed, budget)
        }

        /// `before` answers with the text of a changed file before the change. Every
        /// other file was as it is.
        fn check_with(
            &self,
            before: &dyn Fn(&str) -> anyhow::Result<String>,
            changed: &str,
            budget: &ScanBudget,
        ) -> anyhow::Result<Option<RouteCheck>> {
            let paths: BTreeSet<String> = changed.split(' ').map(str::to_string).collect();
            let before = |path: &str| {
                let source = if paths.contains(path) {
                    before(path)?
                } else {
                    std::fs::read_to_string(self.root.join(path))?
                };
                Ok(Some(FileBefore {
                    path: path.to_string(),
                    decls: extract_file_decls(&self.store, path, &source, false).0,
                    source,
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

        /// How many breaks a change of `changed` (names with a space between) has,
        /// and how many files that it concerns were left out.
        fn found(&self, changed: &str, budget: ScanBudget) -> (usize, usize) {
            let check = self.check(changed, &budget).unwrap().unwrap();
            (check.findings.len(), check.unsearched)
        }

        /// Whether the client of the changed handler was found, and whether the
        /// check says that it may have missed one.
        fn found_and_cut(&self, budget: &ScanBudget) -> (bool, bool) {
            let check = self.check("s.py", budget).unwrap().unwrap();
            assert!(check.findings.is_empty());
            let says = |code: &str| check.degraded().iter().any(|reason| reason.code == code);
            (says("route_shape_unproven"), says("route_scan_incomplete"))
        }
    }

    /// What the check says of a `key` that `/api/me` may no longer return.
    fn unproven(key: &str) -> BTreeSet<String> {
        BTreeSet::from([format!("GET /api/me: {key}")])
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
        assert_eq!(found[0].handler_file.as_deref(), Some("s.py"));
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

    /// `b.ts` reads the key that the handler lost and did not change; the client
    /// that changed does not read it.
    #[test]
    fn a_changed_handler_concerns_the_unchanged_clients_that_a_limit_cut() {
        let tree = Tree::new("cut", &[("b.ts", CLIENT)]);
        std::fs::write(tree.root.join("z.ts"), CLIENT.replace("age", "name")).unwrap();
        let files = |max_files| ScanBudget {
            max_files,
            ..ScanBudget::default()
        };
        let whole = tree.check("s.py z.ts", &files(3)).unwrap().unwrap();
        assert!(whole.findings.iter().all(|found| !found.blocking));
        assert_eq!((whole.unproven, whole.unsearched), (unproven("age"), 0));
        assert_eq!(tree.found("s.py z.ts", files(2)), (0, 1));
        // The handler stays as it was, so the change breaks no other client.
        assert_eq!(tree.found("z.ts", files(2)), (0, 0));
    }

    /// `s.py` no longer returns `age` and `z.ts`, which reads it, did not change.
    /// Both are read by pattern, so that is no proven break, and never a pass.
    #[test]
    fn a_key_removed_from_the_handler_alone_gives_no_verdict() {
        let tree = Tree::new("handler_alone", &[("b.ts", "")]);
        let check = tree.check("s.py", &ScanBudget::default());
        let check = check.unwrap().unwrap();
        assert!(check.findings.is_empty(), "{check:?}");
        assert_eq!(check.unproven, unproven("age"));
        assert_eq!(check.degraded().len(), 1);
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
        let check = tree.check("s.py", &ScanBudget::default());
        assert!(check.unwrap().unwrap().degraded().is_empty());
    }

    /// The keys of a changed handler with a client are read before those of the
    /// handlers that nothing calls.
    #[test]
    fn the_key_limit_does_not_cut_a_changed_handler_that_has_a_client() {
        let tree = many_handlers("handler_first");
        let check = tree.check("s.py", &ScanBudget::default());
        let check = check.unwrap().unwrap();
        assert_eq!(check.unproven, unproven("age"));
        assert_eq!(check.unsearched, 0);
    }

    #[test]
    fn a_changed_file_that_is_gone_is_not_left_out() {
        let mut tree = Tree::new("gone", &[("api", "")]);
        for path in ["gone/x.ts", "api/x.ts"] {
            tree.name(path);
            assert_eq!(tree.found(path, ScanBudget::default()), (0, 0), "{path}");
        }
    }

    /// Only the handler changed. A field that it no longer returns and a client
    /// reads is a reason to look; a field that it can still return is not, however
    /// it is returned, and neither is one that was missing before.
    #[test]
    fn a_changed_handler_is_in_doubt_by_the_fields_it_no_longer_mentions() {
        let budget = ScanBudget::default();
        let doubt = |tag: &str, before: &str, now: &str, reads: &str| {
            let tree = Tree::of(tag, &[("c.ts", &client(reads))]);
            std::fs::write(tree.root.join("s.py"), now).unwrap();
            let check = tree.check_from(before, "s.py", &budget).unwrap().unwrap();
            assert!(check.findings.is_empty(), "{tag}: {:?}", check.findings);
            let reasons = check.degraded().into_iter();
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
        // Taken out of what the handler writes out, and named in another place.
        for (n, now) in [
            "return {\"name\": 1}  # the age is gone",
            "log(age=2); return {\"name\": 1}",
            "return {\"name\": age}",
            "return {\"name\": {\"age\": 2}}",
            "return {\"name\": \"age\"}, 200",
        ]
        .into_iter()
        .enumerate()
        {
            let found = doubt(&format!("named{n}"), &both, &body(now), "age");
            assert!(found.ends_with(": GET /api/me: age"), "{now}: {found}");
        }
        // What is returned is not written out in full, so naming it is enough.
        for (n, now) in [
            "out = {\"name\": 1, \"age\": 2}; return out",
            "return {\"name\": 1, **more(age=2)}",
            "return {\"name\": 1}.also(\"age\", 2)",
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(doubt(&format!("open{n}"), &both, &body(now), "age"), "");
        }
        // Shorter than the graph says: the index is older than the file.
        let grown = Tree::of("grown", &[("c.ts", &client("age"))]);
        std::fs::write(grown.root.join("s.py"), "\n").unwrap();
        assert_eq!(grown.found_and_cut(&budget), (true, false));
    }

    /// A client that starts to read a key no handler writes out breaks, unless
    /// the text of the handler leaves that open.
    #[test]
    fn a_changed_client_is_broken_only_by_a_handler_that_writes_its_keys_out() {
        let check = |tag: &str, handler: &str| {
            let tree = Tree::of(tag, &[("c.ts", &client("age"))]);
            std::fs::write(tree.root.join("s.py"), handler).unwrap();
            let check = tree.check("c.ts", &ScanBudget::default()).unwrap().unwrap();
            (check.findings.len(), check.degraded().len())
        };
        assert_eq!(check("written", HANDLER), (1, 0));
        assert_eq!(check("none", "def me():\n    return build()\n"), (0, 1));
        let elsewhere = "def me():\n    return {\"name\": 1, **more(age)}\n";
        assert_eq!(check("elsewhere", elsewhere), (0, 1));
    }

    /// `z.ts` reads `age`, which `s.py` does not return. What the change has done
    /// to that is told by both files as they were.
    #[test]
    fn a_changed_client_answers_only_for_the_fields_it_starts_to_read() {
        let tree = Tree::new("reads", &[("gone.ts", ""), ("b.ts", CLIENT)]);
        std::fs::remove_file(tree.root.join("gone.ts")).unwrap();
        let aged = HANDLER.replace("1}", "1, \"age\": 2}");
        let elsewhere = CLIENT.replace("/api/me", "/v1/me");
        let other = client("name");
        let ask = |changed: &str, handler: &str, z: Option<&str>, gone: &str| {
            let before = |path: &str| match path {
                "s.py" => Ok(handler.to_string()),
                "z.ts" => z.map(str::to_string).context("git failed"),
                _ => Ok(gone.to_string()),
            };
            let check = tree.check_with(&before, changed, &ScanBudget::default());
            let check = check.unwrap().unwrap();
            let breaks = check.findings.iter().filter(|found| found.blocking);
            (breaks.count(), check.unproven.len())
        };
        // It read the field before, or a file that is gone did.
        assert_eq!(ask("z.ts", HANDLER, Some(CLIENT), ""), (0, 0));
        assert_eq!(ask("s.py z.ts", HANDLER, Some(CLIENT), ""), (0, 0));
        assert_eq!(ask("gone.ts z.ts", HANDLER, Some(""), CLIENT), (0, 0));
        // It did not, or read it from another route.
        assert_eq!(ask("z.ts", HANDLER, Some(&other), ""), (1, 0));
        assert_eq!(ask("z.ts", HANDLER, Some(&elsewhere), ""), (1, 0));
        assert_eq!(ask("gone.ts z.ts", HANDLER, Some(""), &other), (1, 0));
        // The change can have moved the route, with the field missing all along.
        assert_eq!(ask("s.py z.ts", HANDLER, Some(&elsewhere), ""), (0, 1));
        // The handler returned it before.
        assert_eq!(ask("s.py z.ts", &aged, Some(CLIENT), ""), (1, 0));
        assert_eq!(ask("z.ts", HANDLER, None, ""), (0, 1));
    }

    #[test]
    fn an_unreadable_earlier_version_gives_no_verdict() {
        let tree = Tree::of("before", &[("c.ts", &client("age"))]);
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
        assert_eq!(check.degraded()[0].code, "route_shape_unproven");
    }

    #[test]
    fn a_search_that_stops_at_a_limit_says_so_and_one_that_just_fits_does_not() {
        let last = client("age");
        let sites = "fetch('/other');\n".repeat(3);
        let tree = Tree::of(
            "handler_limits",
            &[("a.ts", &sites), ("b.ts", ""), ("z.ts", &last)],
        );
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
        let mut tree = Tree::of(
            "handler_bytes",
            &[("a00.ts", &filler), ("z.ts", &client("age"))],
        );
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
        let tree = Tree::of(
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
        let tree = Tree::of(
            "scope",
            &[("a.ts", ""), ("m.ts", ""), ("z.ts", &client("age"))],
        );
        let max_files = 1;
        let one = ScanBudget {
            max_files,
            ..ScanBudget::default()
        };
        let unrelated = tree.check("m.ts", &one).unwrap().unwrap();
        assert!(unrelated.degraded().is_empty());
        // The handler is read right after the changed file, and is left out here.
        assert!(tree.check("z.ts", &one).unwrap().unwrap().degraded().len() == 1);
        let max_file_bytes = 10;
        let small = ScanBudget {
            max_file_bytes,
            ..ScanBudget::default()
        };
        assert!(
            tree.check("z.ts", &small)
                .unwrap()
                .unwrap()
                .degraded()
                .len()
                == 1
        );
    }
}
