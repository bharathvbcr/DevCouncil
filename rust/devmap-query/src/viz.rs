//! A self-contained HTML view of the graph. No network.
//!
//! Ported from `src/devcouncil/indexing/viz.py`. The Python version read
//! `code_graph.json` back off disk to render it; this one projects the same
//! `Value` the graph writer already built, so the picture and the artifact
//! cannot describe different generations.
//!
//! # The cap is the interesting part
//!
//! A layout over 12,000 nodes is not a visualization, it is a hairball. So the view is capped — and a capped view that does not say
//! so is worse than no view, because the reader concludes the graph is small.
//!
//! Nodes are therefore ranked by degree and the *most connected* survive: a cap
//! that keeps hubs shows the shape of the graph, while a cap that keeps whatever
//! the store happened to return first shows an arbitrary sample of leaves. Both
//! counts ride in the payload and the page prints both in its header, so
//! "1,000 of 12,103 nodes" is what the reader sees, never "1,000 nodes".

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Visibility classification shared by file/symbol and subsystem payloads.
/// Directory names alone do not make source code into a note.
pub(crate) fn is_documentation(node: &Value) -> bool {
    let kind = node["kind"].as_str().unwrap_or("");
    let language = node["language"].as_str().unwrap_or("");
    let path = node["path"]
        .as_str()
        .filter(|p| !p.is_empty())
        .or_else(|| node["id"].as_str())
        .unwrap_or("");
    is_documentation_parts(kind, language, path)
}

pub(crate) fn is_documentation_parts(kind: &str, language: &str, path: &str) -> bool {
    let kind = kind.trim().to_ascii_lowercase();
    let language = language.trim().to_ascii_lowercase();
    if matches!(
        kind.as_str(),
        "doc" | "document" | "documentation" | "note" | "notes"
    ) || matches!(
        language.as_str(),
        "markdown" | "md" | "mdx" | "rst" | "restructuredtext" | "asciidoc"
    ) {
        return true;
    }
    let path = path
        .split("::")
        .next()
        .unwrap_or(path)
        .replace('\\', "/")
        .to_ascii_lowercase();
    let name = path.rsplit('/').next().unwrap_or("");
    matches!(name, "notes" | "notes.txt" | "note.txt")
        || matches!(
            name.rsplit_once('.').map(|(_, ext)| ext),
            Some(
                "md" | "mdx" | "markdown" | "mdown" | "mkd" | "mkdn" | "rst" | "adoc" | "asciidoc"
            )
        )
}

/// Edge kinds that mean one *file* depends on another.
const FILE_EDGE_KINDS: &[&str] = &["imports"];

/// Edge kinds that mean one *symbol* reaches another.
const SYMBOL_EDGE_KINDS: &[&str] = &[
    "calls",
    "references",
    "inherits",
    "implements",
    "overrides",
    "named_import",
];

#[derive(Debug, Clone)]
pub struct VizOptions {
    /// Symbol-level rather than file-level.
    pub symbols: bool,
    /// Most nodes to draw. See the module docs: this is a *ranked* cap, and
    /// what it cut is always reported.
    pub max_nodes: usize,
    pub title: String,
}

impl Default for VizOptions {
    fn default() -> Self {
        Self {
            symbols: false,
            // Measured rather than guessed: past roughly this many nodes the
            // layout stops converging in a browser tab and the page reads as
            // hung. A reader who wants more can raise it and wait.
            max_nodes: 1_500,
            title: "Dev Map".to_string(),
        }
    }
}

/// Build the drawing payload: the nodes and links to render, plus what was cut.
pub fn build_payload(graph: &crate::TypedGraphCore, options: &VizOptions) -> Value {
    let overlay = &graph.analysis_overlay;
    let dead = &overlay.dead_code;
    let unwired = &overlay.unwired_candidates;
    let entry_roots = &overlay.entry_roots;

    // IDs are opaque. Reject ambiguous identities instead of picking whichever
    // duplicate happened to arrive last, and resolve symbol ownership by path.
    let mut node_ids: BTreeMap<&str, Option<usize>> = BTreeMap::new();
    let mut invalid_nodes = graph.raw_invalid_nodes;
    for idx in 0..graph.nodes.len() {
        let id = graph.node_id(idx);
        if id.is_empty() {
            invalid_nodes += 1;
            continue;
        }
        if graph.node_kind(idx).is_empty() {
            invalid_nodes += 1;
            continue;
        }
        match node_ids.entry(id) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(Some(idx));
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                invalid_nodes += 1 + usize::from(entry.get().is_some());
                entry.insert(None);
            }
        }
    }
    let node_ids: BTreeMap<&str, usize> = node_ids
        .into_iter()
        .filter_map(|(id, idx)| idx.map(|idx| (id, idx)))
        .collect();
    let mut files: BTreeMap<&str, Option<&str>> = BTreeMap::new();
    for (&id, &idx) in &node_ids {
        if graph.node_kind(idx) == "file" {
            let raw_path = graph.node_path(idx);
            let path = if raw_path.is_empty() { id } else { raw_path };
            files
                .entry(path)
                .and_modify(|owner| *owner = None)
                .or_insert(Some(id));
        }
    }
    let owner = |id: &str| -> Option<&str> {
        let &idx = node_ids.get(id)?;
        if graph.node_kind(idx) == "file" {
            Some(graph.node_id(idx))
        } else {
            let path = graph.node_path(idx);
            if path.is_empty() {
                return None;
            }
            files.get(path).copied().flatten()
        }
    };
    let in_level = |idx: &usize| (graph.node_kind(*idx) != "file") == options.symbols;

    // Merge duplicate source evidence deterministically before projecting it.
    // Unknown confidence stays unknown; mixed resolutions are never promoted
    // to an exact match. Distinct symbol edges contribute once to each link.
    #[derive(Clone)]
    struct Evidence<'a> {
        confidence: Option<f64>,
        resolution: &'a str,
        count: usize,
    }
    let merge = |previous: &mut Evidence<'_>, next: &Evidence<'_>| {
        previous.confidence = previous
            .confidence
            .zip(next.confidence)
            .map(|(a, b)| a.min(b));
        if previous.resolution != next.resolution {
            previous.resolution = "mixed";
        }
    };
    let mut raw: BTreeMap<(&str, &str, &str), Evidence<'_>> = BTreeMap::new();
    let mut invalid_edges = graph.raw_invalid_edges;
    let mut duplicate_edges = 0usize;
    for edge in &graph.edges {
        let kind = graph.str(edge.kind);
        if kind.is_empty() {
            invalid_edges += 1;
            continue;
        }
        if !SYMBOL_EDGE_KINDS.contains(&kind)
            && (options.symbols || !FILE_EDGE_KINDS.contains(&kind))
        {
            continue;
        }
        let source = graph.str(edge.source);
        let target = graph.str(edge.target);
        if source.is_empty() || target.is_empty() {
            invalid_edges += 1;
            continue;
        }
        let (Some(&a), Some(&b)) = (node_ids.get(source), node_ids.get(target)) else {
            invalid_edges += 1;
            continue;
        };
        if options.symbols && (graph.node_kind(a) == "file" || graph.node_kind(b) == "file") {
            continue;
        }
        let res_str = graph.str(edge.resolution);
        let evidence = Evidence {
            confidence: if edge.confidence_num.is_finite() {
                Some(edge.confidence_num)
            } else {
                None
            },
            resolution: if res_str.is_empty() {
                "unknown"
            } else {
                res_str
            },
            count: 1,
        };
        match raw.entry((source, target, kind)) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(evidence);
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                merge(entry.get_mut(), &evidence);
                duplicate_edges += 1;
            }
        }
    }
    let mut projected: BTreeMap<(&str, &str, &str), Evidence<'_>> = BTreeMap::new();
    let mut internal_edges = 0usize;
    for ((source, target, kind), evidence) in raw {
        let (source, target) = if options.symbols {
            (source, target)
        } else {
            let (Some(a), Some(b)) = (owner(source), owner(target)) else {
                invalid_edges += 1;
                continue;
            };
            if a == b {
                internal_edges += 1;
                continue;
            }
            (a, b)
        };
        match projected.entry((source, target, kind)) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(evidence);
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let previous = entry.get_mut();
                merge(previous, &evidence);
                previous.count += evidence.count;
            }
        }
    }
    let mut degree: BTreeMap<&str, usize> = BTreeMap::new();
    for &(source, target, _) in projected.keys() {
        *degree.entry(source).or_default() += 1;
        *degree.entry(target).or_default() += 1;
    }
    let mut candidates: Vec<usize> = node_ids.values().copied().filter(in_level).collect();
    let total_nodes = candidates.len();
    // Most-connected first, then by id so the choice is deterministic across
    // runs (R4) rather than depending on map iteration.
    candidates.sort_by(|&a, &b| {
        let id_a = graph.node_id(a);
        let id_b = graph.node_id(b);
        degree
            .get(id_b)
            .unwrap_or(&0)
            .cmp(degree.get(id_a).unwrap_or(&0))
            .then_with(|| id_a.cmp(id_b))
    });
    let all_candidates = candidates.clone();
    candidates.truncate(options.max_nodes);

    let shown: std::collections::BTreeSet<&str> =
        candidates.iter().map(|&idx| graph.node_id(idx)).collect();

    // Resolve line numbers lazily ONLY for the surviving <= max_nodes nodes.
    let mut lines = crate::LazyLineResolver::new();
    let nodes: Vec<Value> = candidates
        .iter()
        .map(|&idx| {
            let id = graph.node_id(idx);
            let path = graph.node_path(idx);
            let kind = graph.node_kind(idx);
            let language = graph.node_language(idx);
            let name = graph.node_name(idx);
            let name = if name.is_empty() { id } else { name };
            let mut flags = Vec::new();
            if let Some(confidence) = dead.get(id) {
                flags.push(json!({"flag": "dead", "confidence": confidence}));
            }
            if unwired.contains(id) || unwired.contains(path) {
                flags.push(json!({"flag": "unwired"}));
            }
            if entry_roots.contains(path) || entry_roots.contains(id) {
                flags.push(json!({"flag": "entry"}));
            }
            let file = graph.node_file(idx);
            let (liveness, liveness_reason) = if kind == "file" {
                (
                    file.liveness_label,
                    file.liveness_reason.map(|r| graph.str(r)).unwrap_or(""),
                )
            } else {
                ("", "")
            };
            let doc_path = if path.is_empty() { id } else { path };
            let line = lines
                .resolve_node_lines(graph, idx)
                .map(|(l, _)| u64::from(l))
                .unwrap_or(0);
            json!({
                "id": id,
                "name": name,
                "kind": kind,
                "path": path,
                "area": graph.node_area(idx),
                "community": graph.node_community(idx),
                "language": language,
                "liveness": liveness,
                "liveness_reason": liveness_reason,
                "documentation": is_documentation_parts(kind, language, doc_path),
                "line": line,
                "degree": degree.get(id).copied().unwrap_or(0),
                "flags": flags,
            })
        })
        .collect();

    // Only edges whose *both* ends survived the cap. An edge to a node that is
    // not drawn is a line into empty space, and a renderer that binds endpoints
    // by id would invent a phantom node for it — a node the graph does not
    // contain.
    let total_links = projected.len();
    // A node cap alone cannot bound a dense graph. Keep the strongest visible
    // relationships with a deterministic tie break and report the full total.
    const MAX_LINKS: usize = 50_000;
    let mut visible: Vec<_> = projected
        .into_iter()
        .filter(|((a, b, _), _)| shown.contains(a) && shown.contains(b))
        .collect();
    visible.sort_by(|(a_key, a), (b_key, b)| b.count.cmp(&a.count).then_with(|| a_key.cmp(b_key)));
    visible.truncate(MAX_LINKS);
    let links: Vec<Value> = visible
        .into_iter()
        .map(|((source, target, kind), evidence)| {
            json!({
                "source": source, "target": target, "kind": kind,
                "confidence": evidence.confidence, "resolution": evidence.resolution,
                "evidence_count": evidence.count,
            })
        })
        .collect();

    let mut communities: Map<String, Value> = Map::new();
    for node in &nodes {
        if let Some(name) = node.get("community").and_then(Value::as_str) {
            if name.is_empty() {
                continue;
            }
            let entry = communities.entry(name.to_string()).or_insert(json!(0));
            *entry = json!(entry.as_u64().unwrap_or(0) + 1);
        }
    }

    let unresolved = collect_unresolved_handoffs(graph, &all_candidates, &nodes);

    json!({
        "level": if options.symbols { "symbol" } else { "file" },
        "nodes": nodes,
        "links": links,
        // Both numbers, always. The whole reason the cap is safe to have.
        "counts": {
            "nodes_shown": nodes.len(),
            "nodes_total": total_nodes,
            "nodes_truncated": total_nodes > nodes.len(),
            "links_shown": links.len(),
            "links_total": total_links,
            "max_nodes": options.max_nodes,
        },
        "communities": communities,
        "unresolved_handoffs": unresolved.listed,
        "unresolved_handoffs_total": unresolved.total,
        "unresolved_handoffs_by_subsystem": unresolved.by_subsystem,
        "meta": {"projection": {
            "scope": if options.symbols { "symbol relationships" } else { "cross-file dependencies" },
            "invalid_nodes": invalid_nodes, "invalid_edges": invalid_edges,
            "internal_edges_omitted": internal_edges, "duplicate_edges_merged": duplicate_edges,
            "max_links": MAX_LINKS,
        }},
        "generation_id": graph.generation_id.map(Value::from).unwrap_or(Value::Null),
    })
}

fn collect_unresolved_handoffs(
    graph: &crate::TypedGraphCore,
    all_candidates: &[usize],
    surviving_nodes: &[Value],
) -> crate::map_preview::UnresolvedHandoffSummary {
    let mut raw_unresolved: Vec<Value> = Vec::new();
    for item in &graph.analysis_overlay.unresolved_handoffs {
        if let Some(text) = item.get("text").and_then(Value::as_str) {
            let text = text.trim();
            if !text.is_empty() {
                let from = item
                    .get("from")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                raw_unresolved.push(json!({"from": from, "text": text}));
            }
        } else if let Some(text) = item.as_str() {
            let text = text.trim();
            if !text.is_empty() {
                raw_unresolved.push(json!({"from": "", "text": text}));
            }
        }
    }

    let subsystems = &graph.analysis_overlay.subsystems;
    if !subsystems.is_empty() {
        let mut placeable_areas: BTreeSet<String> = BTreeSet::new();
        let norm_trim = |raw: &str| {
            crate::map_preview::normalize(raw.trim())
                .trim_matches('/')
                .to_string()
        };
        for node in surviving_nodes {
            if let Some(area) = node.get("area").and_then(Value::as_str) {
                let area = norm_trim(area);
                if !area.is_empty() && area != "." {
                    placeable_areas.insert(area);
                }
            }
            if let Some(path) = node.get("path").and_then(Value::as_str) {
                let path = norm_trim(path);
                if !path.is_empty() {
                    let derived = crate::artifacts::file_area(&path);
                    if !derived.is_empty() && derived != "." {
                        placeable_areas.insert(derived);
                    }
                    placeable_areas.insert(path);
                }
            }
        }
        let matches_sub_idx = |idx: usize, sub_area: &str| {
            let area = norm_trim(graph.node_area(idx));
            if area == sub_area {
                return true;
            }
            let path = norm_trim(graph.node_path(idx));
            path == sub_area || path.starts_with(&format!("{sub_area}/"))
        };
        let matches_sub_val = |node: &Value, sub_area: &str| {
            let area = node
                .get("area")
                .and_then(Value::as_str)
                .map(norm_trim)
                .unwrap_or_default();
            if area == sub_area {
                return true;
            }
            let path = node
                .get("path")
                .and_then(Value::as_str)
                .map(norm_trim)
                .unwrap_or_default();
            path == sub_area || path.starts_with(&format!("{sub_area}/"))
        };
        for sub in subsystems {
            let raw_area = sub
                .get("area")
                .or_else(|| sub.get("id"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let sub_area = norm_trim(raw_area);
            if sub_area.is_empty() {
                continue;
            }
            let had_nodes = all_candidates
                .iter()
                .any(|&idx| matches_sub_idx(idx, &sub_area));
            let has_surviving = surviving_nodes
                .iter()
                .any(|n| matches_sub_val(n, &sub_area));
            if !had_nodes || has_surviving {
                placeable_areas.insert(sub_area);
            }
        }
        let areas: Vec<String> = placeable_areas.into_iter().collect();
        for sub in subsystems {
            let from = sub
                .get("id")
                .or_else(|| sub.get("area"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let Some(handoffs) = sub.get("handoff_paths").and_then(Value::as_array) else {
                continue;
            };
            for handoff in handoffs {
                let Some(text) = handoff.as_str() else {
                    continue;
                };
                let (_, dst, display) = crate::map_preview::resolve_handoff(text, &areas);
                if dst.is_none() && !display.is_empty() {
                    raw_unresolved.push(json!({"from": from, "text": display}));
                }
            }
        }
    }

    crate::map_preview::summarize_unresolved_handoffs(raw_unresolved)
}

/// Render the code graph: one HTML file, no network.
pub fn render_html(graph: &crate::TypedGraphCore, options: &VizOptions) -> String {
    let payload = build_payload(graph, options);
    render_html_from_payload(payload, options)
}

/// Render the HTML page from an already-built [`build_payload`] value so
/// callers that inspect `payload["counts"]` do not project the graph twice.
pub fn render_html_from_payload(mut payload: Value, options: &VizOptions) -> String {
    let truncated = payload["counts"]["nodes_truncated"]
        .as_bool()
        .unwrap_or(false);
    let unresolved_total = payload["unresolved_handoffs_total"].as_u64().unwrap_or(0) as usize;
    let unresolved_listed = payload["unresolved_handoffs"]
        .as_array()
        .map_or(0, Vec::len);
    let unplaced_note =
        crate::map_preview::format_unplaced_note(unresolved_total, unresolved_listed);

    // The page states the cap itself, from `counts`: "1,000 of 12,103 nodes"
    // and that the view is not the whole graph. A reader who never opens
    // devtools must still be unable to mistake a capped view for the whole
    // graph, so the one thing the page cannot derive from the counts is what
    // to do about it, and that rides here.
    payload["view"] = json!({
        "title": options.title,
        "level": if options.symbols { "symbols" } else { "files" },
        "suffix": "code graph",
        "cap_hint": if truncated {
            "Nodes are ranked by connections, most connected first; raise --max-nodes to widen the view."
        } else {
            ""
        },
        "unplaced_note": unplaced_note,
        "detail_fields": [
            ["Path", "path"], ["Kind", "kind"], ["Area", "area"],
            ["Community", "community"], ["Language", "language"],
            ["Liveness", "liveness"], ["Why", "liveness_reason"],
        ],
        "flag_filters": [["dead", "Dead candidates only"]],
    });
    // One shell, driven by `payload.view`: this view and the repo map differ in
    // what a node *is*, not in how the page works.
    crate::page::render_shell(&format!("{} — code graph", options.title), None, &payload)
}

/// What a page's script reads off its payload that the payload does not carry.
///
/// A page that reads a key no producer emits renders nothing for it, and
/// "nothing to report" is indistinguishable from "never computed" — the dead
/// `unresolved_handoffs_total` note was exactly that. Each `(name, value)` root
/// is a script variable bound to a JSON value (`DATA`, or `META` for
/// `DATA.meta`); every `name.a.b` chain is walked through the value, and a
/// step that names a key an object lacks is reported as `name.a.b`. A step
/// into a non-object (an array's `.length`, a string's method) ends the walk.
#[cfg(test)]
pub(crate) fn page_reads_missing_from(
    page: &str,
    roots: &[(&str, &Value)],
) -> std::collections::BTreeSet<String> {
    let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$';
    let mut missing = std::collections::BTreeSet::new();
    for (name, root) in roots {
        let needle = format!("{name}.");
        let mut from = 0;
        while let Some(found) = page[from..].find(&needle) {
            let start = from + found;
            from = start + needle.len();
            if page[..start]
                .chars()
                .next_back()
                .is_some_and(|c| is_ident(c) || c == '.')
            {
                continue;
            }
            let mut path = (*name).to_string();
            let mut current = *root;
            let mut rest = &page[from..];
            loop {
                let len = rest.find(|c: char| !is_ident(c)).unwrap_or(rest.len());
                if len == 0 {
                    break;
                }
                let key = &rest[..len];
                path.push('.');
                path.push_str(key);
                let Some(object) = current.as_object() else {
                    break;
                };
                let Some(next) = object.get(key) else {
                    missing.insert(path);
                    break;
                };
                current = next;
                rest = &rest[len..];
                match rest.strip_prefix('.') {
                    Some(after) => rest = after,
                    None => break,
                }
            }
        }
    }
    missing
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The page reads only what `render_html` puts in its payload. The
    /// retired subsystem view left a detail pane reading `subsystems`, which
    /// remains repo-map-only, while unplaced handoffs and their counts now
    /// ride explicitly on both payloads.
    ///
    /// Retargeted from the old inline script to the TypeScript that now reads
    /// the payload (`graphView.ts`, `codeGraphPage.ts`): both reach the payload
    /// through the named `DATA` root, which is what this scan can see. The
    /// payload checked is the one the page really embeds, `view` included.
    #[test]
    fn every_key_the_page_reads_is_one_the_payload_carries() {
        let page = [
            include_str!("../assets/code-map/src/page/graphView.ts"),
            include_str!("../assets/code-map/src/page/codeGraphPage.ts"),
        ]
        .join("\n");
        assert!(page.contains("DATA."), "the scan has something to scan");
        for symbols in [false, true] {
            let options = VizOptions {
                symbols,
                ..Default::default()
            };
            let payload = crate::page::embedded_payload(&render_html(&graph(), &options));
            let missing = page_reads_missing_from(&page, &[("DATA", &payload)]);
            assert!(missing.is_empty(), "the page reads {missing:?}");
        }
    }

    #[test]
    fn the_contract_check_reports_a_key_no_producer_emits() {
        let payload = json!({"nodes": [], "meta": {"a": 1}});
        let page = "DATA.nodes.length; DATA.meta.a; DATA.meta.b; DATA.gone; xDATA.no; META.c";
        let missing =
            page_reads_missing_from(page, &[("DATA", &payload), ("META", &payload["meta"])]);
        assert_eq!(
            missing.into_iter().collect::<Vec<_>>(),
            vec!["DATA.gone", "DATA.meta.b", "META.c"]
        );
    }

    fn graph_value() -> Value {
        json!({
            "nodes": [
                {"id": "a.py", "name": "a.py", "kind": "file", "path": "a.py", "community": "core"},
                {"id": "b.py", "name": "b.py", "kind": "file", "path": "b.py", "community": "core"},
                {"id": "c.py", "name": "c.py", "kind": "file", "path": "c.py", "community": "edge"},
                {"id": "a.py::run", "name": "run", "kind": "function", "path": "a.py", "line": 3},
                {"id": "b.py::helper", "name": "helper", "kind": "function", "path": "b.py", "line": 1}
            ],
            "edges": [
                {"source": "a.py", "target": "b.py", "kind": "imports", "confidence": 1.0},
                {"source": "a.py", "target": "c.py", "kind": "imports", "confidence": 1.0},
                {"source": "a.py::run", "target": "b.py::helper", "kind": "calls", "confidence": 0.9}
            ],
            "dead_code": [{"id": "c.py", "confidence": "extracted"}],
            "unwired_candidates": ["c.py"],
            "entry_roots": ["a.py"]
        })
    }

    fn graph() -> crate::TypedGraphCore {
        crate::TypedGraphCore::from_value(&graph_value())
    }

    #[test]
    fn the_two_levels_never_mix_their_nodes() {
        // Files and symbols in one layout draws two graphs on top of each other.
        let files = build_payload(&graph(), &VizOptions::default());
        assert!(files["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|n| n["kind"] == "file"));

        let symbols = build_payload(
            &graph(),
            &VizOptions {
                symbols: true,
                ..Default::default()
            },
        );
        assert!(symbols["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|n| n["kind"] != "file"));
        assert_eq!(symbols["links"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_capped_view_reports_both_numbers() {
        // The claim the whole cap rests on: a reader can never mistake the
        // sample for the graph.
        let payload = build_payload(
            &graph(),
            &VizOptions {
                max_nodes: 2,
                ..Default::default()
            },
        );
        assert_eq!(payload["counts"]["nodes_shown"], json!(2));
        assert_eq!(payload["counts"]["nodes_total"], json!(3));
        assert_eq!(payload["counts"]["nodes_truncated"], json!(true));

        // The page words the cap itself, client-side, from `counts` (bun test
        // `truncationLegend` pins "2 of 3 nodes" and "not the whole graph"; the
        // browser probe pins that the page prints it). What the Rust side owes
        // the page is the numbers, the hint about what to do, and a page that
        // carries the wording at all.
        let html = render_html(
            &graph(),
            &VizOptions {
                max_nodes: 2,
                ..Default::default()
            },
        );
        let embedded = crate::page::embedded_payload(&html);
        assert_eq!(embedded["counts"]["nodes_shown"], json!(2));
        assert_eq!(embedded["counts"]["nodes_total"], json!(3));
        assert!(
            embedded["view"]["cap_hint"]
                .as_str()
                .is_some_and(|hint| hint.contains("--max-nodes")),
            "a capped view says how to widen it"
        );
        assert!(
            html.contains("This is not the whole graph"),
            "the page itself must carry the cap wording, not only the payload"
        );
    }

    #[test]
    fn an_uncapped_view_does_not_claim_truncation() {
        let payload = build_payload(&graph(), &VizOptions::default());
        assert_eq!(payload["counts"]["nodes_truncated"], json!(false));
        let embedded =
            crate::page::embedded_payload(&render_html(&graph(), &VizOptions::default()));
        assert_eq!(embedded["counts"]["nodes_total"], json!(3));
        assert_eq!(embedded["counts"]["nodes_truncated"], json!(false));
        assert_eq!(
            embedded["view"]["cap_hint"],
            json!(""),
            "nothing was cut, so there is nothing to widen"
        );
    }

    #[test]
    fn the_cap_keeps_the_hubs_not_an_arbitrary_sample() {
        // `a.py` has degree 2, the others 1. A cap of one must keep `a.py`, or
        // the picture shows leaves and hides the structure.
        let payload = build_payload(
            &graph(),
            &VizOptions {
                max_nodes: 1,
                ..Default::default()
            },
        );
        assert_eq!(payload["nodes"][0]["id"], json!("a.py"));
    }

    #[test]
    fn no_link_survives_whose_endpoint_was_cut() {
        // A renderer that binds endpoints by id invents a node for an unknown one, which would draw
        // a node the graph does not contain.
        let payload = build_payload(
            &graph(),
            &VizOptions {
                max_nodes: 1,
                ..Default::default()
            },
        );
        assert!(payload["links"].as_array().unwrap().is_empty());
        // Still reported against the true total, so the emptiness is legible.
        // Two imports plus the projected call between a.py and b.py.
        assert_eq!(payload["counts"]["links_total"], json!(3));
    }

    #[test]
    fn flags_come_from_the_graphs_own_verdicts() {
        let payload = build_payload(&graph(), &VizOptions::default());
        let by_id: std::collections::BTreeMap<&str, &Value> = payload["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| (n["id"].as_str().unwrap(), n))
            .collect();
        let flags = |id: &str| -> Vec<String> {
            by_id[id]["flags"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| f["flag"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(flags("a.py"), vec!["entry"]);
        let dead_flags = flags("c.py");
        assert!(dead_flags.contains(&"dead".to_string()));
        assert!(dead_flags.contains(&"unwired".to_string()));
        assert!(flags("b.py").is_empty());
    }

    #[test]
    fn a_symbol_named_like_a_closing_tag_cannot_break_out_of_the_script() {
        // `</script>` inside a JS string literal ends the block whatever JSON
        // thinks, so the rest of the graph would land in the document as markup.
        let mut hostile = graph_value();
        hostile["nodes"].as_array_mut().unwrap().push(json!({
            "id": "x.py", "name": "</script><img src=x onerror=alert(1)>",
            "kind": "file", "path": "x.py"
        }));
        let html = render_html(
            &crate::TypedGraphCore::from_value(&hostile),
            &VizOptions::default(),
        );
        assert!(
            !html.contains("</script><img"),
            "the payload escaped its script block"
        );
        assert!(html.contains("\\u003c/script"));
        // Escaping must not corrupt the value: the page parses it back intact.
        let embedded = crate::page::embedded_payload(&html);
        assert!(embedded["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["name"] == "</script><img src=x onerror=alert(1)>"));
    }

    #[test]
    fn an_empty_generation_renders_a_page_that_says_so() {
        // Rather than a blank canvas, which reads as a broken renderer.
        let html = render_html(
            &crate::TypedGraphCore::from_value(&json!({"nodes": [], "edges": []})),
            &VizOptions::default(),
        );
        let embedded = crate::page::embedded_payload(&html);
        assert_eq!(embedded["counts"]["nodes_total"], json!(0));
        assert!(
            html.contains("No nodes to display"),
            "the page words the empty state"
        );
    }

    #[test]
    fn the_page_carries_its_renderer_and_needs_no_network() {
        let html = render_html(&graph(), &VizOptions::default());
        // Rewritten from `contains("force-graph")`, which pinned the old
        // vendored renderer: the marker is now the shared code-map renderer's
        // own stamp, and the retired renderer must be gone.
        assert!(
            html.contains("devmap-code-map"),
            "the shared renderer must be embedded"
        );
        assert!(!html.contains("force-graph"), "the old renderer is retired");
        assert!(
            !html.contains("src=\"http"),
            "the page must not fetch anything: {}",
            &html[..200.min(html.len())]
        );
    }

    #[test]
    fn ranking_is_deterministic_for_equal_degrees() {
        // R4: two runs must produce the same bytes. Ties break on id.
        let first = build_payload(&graph(), &VizOptions::default());
        let second = build_payload(&graph(), &VizOptions::default());
        assert_eq!(first, second);
    }

    fn graph_with_unplaceable_handoffs(n: usize) -> crate::TypedGraphCore {
        let mut g = graph_value();
        for node in g["nodes"].as_array_mut().unwrap() {
            match node["id"].as_str() {
                Some("a.py") => node["area"] = json!("src/cli"),
                Some("b.py") => node["area"] = json!("core"),
                _ => {}
            }
        }
        g["subsystems"] = json!([
            {
                "area": "src/cli",
                "handoff_paths": (0..n)
                    .map(|i| format!("nowhere/{i}.py -> elsewhere/{i}.py"))
                    .collect::<Vec<_>>()
            },
            {
                "area": "core",
                "handoff_paths": ["a.py -> b.py"]
            }
        ]);
        crate::TypedGraphCore::from_value(&g)
    }

    #[test]
    fn a_handoff_the_view_cannot_place_is_reported_and_noted() {
        let payload = build_payload(&graph_with_unplaceable_handoffs(1), &VizOptions::default());
        assert_eq!(payload["unresolved_handoffs_total"], json!(1));
        assert_eq!(
            payload["unresolved_handoffs"][0],
            json!({"from": "src/cli", "text": "nowhere/0.py -> elsewhere/0.py"})
        );
        assert_eq!(
            payload["unresolved_handoffs_by_subsystem"],
            json!({"src/cli": {"total": 1, "listed": 1}})
        );

        let html = render_html(&graph_with_unplaceable_handoffs(1), &VizOptions::default());
        let embedded = crate::page::embedded_payload(&html);
        assert_eq!(embedded["unresolved_handoffs_total"], json!(1));
        assert_eq!(
            embedded["view"]["unplaced_note"],
            json!("1 handoff unplaced")
        );
        assert!(
            html.contains("1 handoff unplaced"),
            "the rendered page notes the unplaced handoff"
        );

        let clean = build_payload(&graph(), &VizOptions::default());
        assert_eq!(clean["unresolved_handoffs_total"], json!(0));
        assert_eq!(clean["unresolved_handoffs"], json!([]));
        assert_eq!(clean["unresolved_handoffs_by_subsystem"], json!({}));
        let clean_embedded =
            crate::page::embedded_payload(&render_html(&graph(), &VizOptions::default()));
        assert_eq!(clean_embedded["view"]["unplaced_note"], json!(""));
    }

    #[test]
    fn the_unresolved_handoff_list_in_viz_is_capped_but_its_true_total_is_not() {
        let payload = build_payload(
            &graph_with_unplaceable_handoffs(150),
            &VizOptions::default(),
        );
        assert_eq!(
            payload["unresolved_handoffs"].as_array().unwrap().len(),
            100
        );
        assert_eq!(payload["unresolved_handoffs_total"], json!(150));
        assert_eq!(
            payload["unresolved_handoffs_by_subsystem"]["src/cli"],
            json!({"total": 150, "listed": 100})
        );

        let html = render_html(
            &graph_with_unplaceable_handoffs(150),
            &VizOptions::default(),
        );
        let embedded = crate::page::embedded_payload(&html);
        assert_eq!(
            embedded["view"]["unplaced_note"],
            json!("150 handoffs unplaced (100 of 150 listed)")
        );
        assert!(
            html.contains("100 of 150 listed"),
            "the rendered page prints the capped N of M count"
        );
    }
}
