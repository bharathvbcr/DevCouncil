//! Compact, string-interned graph core with lazy line resolution.
//!
//! Replaces the multi-GiB untyped `serde_json::Value` graph DOM for query
//! surfaces (`cypher`, `routes`, `api-impact`, `shape-check`, `export`,
//! `html`) while preserving exact output parity with `build_graph_core_value`.
//!
//! Every distinct string is stored once in a contiguous [`StringPool`] arena
//! addressed by a 4-byte [`StrId`]. Symbol nodes, route nodes, and deduplicated
//! edges are stored in flat `Vec`s using dense integer indices and byte spans;
//! source files are never read from disk until a caller explicitly resolves
//! line numbers via [`LazyLineResolver`].

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use devmap_analyze::model::{AnalysisStatus, AnalysisSummary};
use devmap_extract::languages::Capability;
use devmap_extract::model::{
    file_liveness_for_parts, is_parse_failure_for_parts, ExtractedRoute, Extraction, FileLiveness,
    LineIndex, ParseOutcome, Span, SymbolKind, WiringKind,
};
use devmap_resolve::model::ResolvedEdge;
use devmap_store::{GenerationEdges, GraphCoreSnapshot};
use serde_json::{json, Map, Value};

use crate::artifacts::file_area;
use crate::cancel::Cancel;
use crate::code_graph::{
    community_by_file, confidence_label, edge_kind_label, is_wiring_evidence_parts,
    node_kind_label, node_kind_label_from_stored, reached_dynamically, CODE_GRAPH_SCHEMA_VERSION,
};
use crate::engine::byte_span_to_line_range_in;

/// Dense 32-bit handle into a [`StringPool`]. `StrId::EMPTY` (0) always
/// resolves to `""`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct StrId(u32);

impl StrId {
    pub const EMPTY: Self = Self(0);

    #[inline]
    pub fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// Contiguous string arena: one backing `String` buffer plus `u32` byte
/// offsets. Zero per-string heap allocations after construction.
#[derive(Debug, Clone)]
pub struct StringPool {
    buf: String,
    offsets: Vec<u32>,
}

impl Default for StringPool {
    fn default() -> Self {
        Self {
            buf: String::new(),
            offsets: vec![0, 0],
        }
    }
}

impl StringPool {
    #[inline]
    pub fn get(&self, id: StrId) -> &str {
        let idx = id.0 as usize;
        let start = self.offsets[idx] as usize;
        let end = self.offsets[idx + 1] as usize;
        &self.buf[start..end]
    }

    pub fn len(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    pub fn is_empty(&self) -> bool {
        self.len() <= 1
    }
}

/// Builder for [`StringPool`]. Holds a temporary deduplication map that is
/// dropped in [`Self::finish`] so the retained pool carries no hash table.
struct StringPoolBuilder {
    buf: String,
    offsets: Vec<u32>,
    map: HashMap<Box<str>, StrId>,
}

impl StringPoolBuilder {
    fn new() -> Self {
        let mut map = HashMap::new();
        map.insert(Box::from(""), StrId::EMPTY);
        Self {
            buf: String::new(),
            offsets: vec![0, 0],
            map,
        }
    }

    fn intern(&mut self, s: &str) -> StrId {
        if s.is_empty() {
            return StrId::EMPTY;
        }
        if let Some(&id) = self.map.get(s) {
            return id;
        }
        let id = StrId((self.offsets.len() - 1) as u32);
        self.buf.push_str(s);
        self.offsets.push(self.buf.len() as u32);
        self.map.insert(Box::from(s), id);
        id
    }

    fn finish(self) -> StringPool {
        StringPool {
            buf: self.buf,
            offsets: self.offsets,
        }
    }
}

/// Per-file metadata shared by all symbol and route nodes in that file.
#[derive(Debug, Clone)]
pub struct GraphFile {
    pub path: StrId,
    pub area: StrId,
    pub language: StrId,
    pub community: StrId,
    pub content_hash: u64,
    pub liveness_label: &'static str,
    pub liveness_reason: Option<StrId>,
    pub is_entry_root: bool,
}

/// Compact representation of a symbol or route node in [`TypedGraphCore`].
#[derive(Debug, Clone, Copy)]
pub struct GraphNode {
    pub id: StrId,
    pub name: StrId,
    pub kind: StrId,
    pub file_idx: u32,
    pub span_start: u32,
    pub span_end: u32,
    pub exported: bool,
    pub is_route: bool,
    pub has_explicit_lines: bool,
    pub explicit_line: u32,
    pub explicit_end_line: u32,
}

/// Compact representation of one declared middleware entry on a route node.
#[derive(Debug, Clone)]
pub struct GraphMiddleware {
    pub name: StrId,
    pub qualifier: Option<StrId>,
    pub expression: StrId,
    pub scope: StrId,
}

/// Route-only extras stored out-of-line so symbol nodes pay zero overhead.
#[derive(Debug, Clone)]
pub struct GraphRouteExtras {
    pub node_idx: u32,
    pub route: StrId,
    pub verb: StrId,
    pub framework: StrId,
    pub middleware: Option<Vec<GraphMiddleware>>,
}

/// Compact representation of a deduplicated edge in [`TypedGraphCore`].
#[derive(Debug, Clone, Copy)]
pub struct GraphEdge {
    pub source: StrId,
    pub target: StrId,
    pub kind: StrId,
    pub confidence: StrId,
    /// Numeric confidence when present (used by synthetic `viz` graphs);
    /// `f32::NAN` when confidence is a tri-state label (`"extracted"`, etc.).
    pub confidence_num: f64,
    pub resolution: StrId,
    pub resolution_source: StrId,
    /// Index into `TypedGraphCore::nodes`, or `u32::MAX` if dangling.
    pub source_node: u32,
    /// Index into `TypedGraphCore::nodes`, or `u32::MAX` if dangling.
    pub target_node: u32,
}

/// Lightweight analysis overlays needed by `viz` and `export` without
/// materializing the full `code_graph.json` artifact.
#[derive(Debug, Clone, Default)]
pub struct GraphAnalysisOverlay {
    /// Non-exempt dead symbol id -> confidence label.
    pub dead_code: BTreeMap<String, &'static str>,
    pub unwired_candidates: BTreeSet<String>,
    pub entry_roots: BTreeSet<String>,
    pub unreachable_files: BTreeSet<String>,
    pub liveness_unreachable_unreliable: bool,
    /// Optional raw unresolved handoffs and subsystems (populated by `from_value`
    /// when synthetic tests pass them).
    pub unresolved_handoffs: Vec<Value>,
    pub subsystems: Vec<Value>,
}

/// Compact, string-interned graph projection cached per `generation_id`.
#[derive(Debug, Clone)]
pub struct TypedGraphCore {
    pub generation_id: Option<u32>,
    pub repo_root: Option<String>,
    pub pool: StringPool,
    pub files: Vec<GraphFile>,
    pub nodes: Vec<GraphNode>,
    /// Indices into `nodes`, sorted by `pool.get(nodes[idx].id)` for O(log N)
    /// lookup without keeping a `HashMap` / `BTreeMap` in memory.
    node_by_id: Vec<u32>,
    /// Route extras sorted by `node_idx`.
    pub route_extras: Vec<GraphRouteExtras>,
    pub edges: Vec<GraphEdge>,
    pub analysis_overlay: GraphAnalysisOverlay,
    /// Counts of malformed inputs when built via [`Self::from_value`] (always 0
    /// for store-backed or extraction-backed cores).
    pub raw_invalid_nodes: usize,
    pub raw_invalid_edges: usize,
    /// True when constructed from a raw JSON `Value` that may contain duplicate
    /// node IDs (preserved for `viz` / `export` synthetic tests).
    pub preserves_raw_duplicates: bool,
}

impl TypedGraphCore {
    /// Resolve an interned [`StrId`] to its string slice.
    #[inline]
    pub fn str(&self, id: StrId) -> &str {
        self.pool.get(id)
    }

    #[inline]
    pub fn node_id(&self, idx: usize) -> &str {
        self.pool.get(self.nodes[idx].id)
    }

    #[inline]
    pub fn node_name(&self, idx: usize) -> &str {
        self.pool.get(self.nodes[idx].name)
    }

    #[inline]
    pub fn node_kind(&self, idx: usize) -> &str {
        self.pool.get(self.nodes[idx].kind)
    }

    #[inline]
    pub fn node_file(&self, idx: usize) -> &GraphFile {
        &self.files[self.nodes[idx].file_idx as usize]
    }

    #[inline]
    pub fn node_path(&self, idx: usize) -> &str {
        self.pool.get(self.node_file(idx).path)
    }

    #[inline]
    pub fn node_area(&self, idx: usize) -> &str {
        self.pool.get(self.node_file(idx).area)
    }

    #[inline]
    pub fn node_language(&self, idx: usize) -> &str {
        self.pool.get(self.node_file(idx).language)
    }

    #[inline]
    pub fn node_community(&self, idx: usize) -> &str {
        self.pool.get(self.node_file(idx).community)
    }

    /// Look up a node index by its `id` in O(log N) without allocating.
    pub fn find_node_by_id(&self, id: &str) -> Option<usize> {
        let pos = self
            .node_by_id
            .binary_search_by(|&idx| self.pool.get(self.nodes[idx as usize].id).cmp(id))
            .ok()?;
        Some(self.node_by_id[pos] as usize)
    }

    /// Look up route extras for a node index.
    pub fn route_extras_for(&self, node_idx: usize) -> Option<&GraphRouteExtras> {
        let pos = self
            .route_extras
            .binary_search_by_key(&(node_idx as u32), |r| r.node_idx)
            .ok()?;
        Some(&self.route_extras[pos])
    }

    /// Sorted distinct file paths in the graph (zero extra deduplication when
    /// built from a store snapshot or extractions).
    pub fn file_paths(&self) -> Vec<&str> {
        let mut paths: Vec<&str> = self
            .files
            .iter()
            .map(|f| self.pool.get(f.path))
            .filter(|p| !p.is_empty())
            .collect();
        paths.sort_unstable();
        paths.dedup();
        paths
    }

    /// Build a [`TypedGraphCore`] from a single-snapshot SQLite read and cached
    /// [`GenerationEdges`], without full `Extraction` deserialization and
    /// without reading any source files from disk.
    pub fn from_snapshot_and_edges(
        snapshot: GraphCoreSnapshot,
        edges: &GenerationEdges,
        cancel: &Cancel,
    ) -> anyhow::Result<Self> {
        let communities = community_by_file(&snapshot.analysis);
        let mut pool = StringPoolBuilder::new();

        // Map payload_id -> file_idx. `snapshot.files` is already ordered by path.
        let mut payload_to_file: HashMap<i64, usize> = HashMap::with_capacity(snapshot.files.len());
        let mut files: Vec<GraphFile> = Vec::with_capacity(snapshot.files.len());
        let mut entry_roots: BTreeSet<String> = BTreeSet::new();
        let mut non_authoring_importers: BTreeSet<&str> = BTreeSet::new();
        let mut test_files: BTreeSet<&str> = BTreeSet::new();

        for (file_idx, file_row) in snapshot.files.iter().enumerate() {
            payload_to_file.insert(file_row.payload_id, file_idx);
            let area = file_area(&file_row.path);
            let community = communities
                .get(file_row.path.as_str())
                .copied()
                .unwrap_or_default();
            let liveness =
                file_liveness_for_parts(&file_row.path, &file_row.language, &file_row.wiring);
            let liveness_label = liveness.label();
            let liveness_reason = match &liveness {
                FileLiveness::NotCode { reason } => Some(pool.intern(reason)),
                FileLiveness::Exempt { kind, reason } => {
                    Some(pool.intern(&format!("{kind:?}: {reason}")))
                }
                FileLiveness::Candidate => None,
            };
            let is_entry = crate::manifest::is_entry_root_wiring(&file_row.wiring);
            if is_entry {
                entry_roots.insert(file_row.path.clone());
            }
            if file_row.wiring.iter().any(|w| {
                matches!(
                    w.kind,
                    WiringKind::TestFile | WiringKind::Vendored | WiringKind::GeneratedFile
                )
            }) {
                non_authoring_importers.insert(file_row.path.as_str());
            }
            if file_row
                .wiring
                .iter()
                .any(|w| w.kind == WiringKind::TestFile)
            {
                test_files.insert(file_row.path.as_str());
            }

            let path_id = pool.intern(&file_row.path);
            let area_id = pool.intern(&area);
            let lang_id = pool.intern(&file_row.language);
            let comm_id = pool.intern(community);
            files.push(GraphFile {
                path: path_id,
                area: area_id,
                language: lang_id,
                community: comm_id,
                content_hash: file_row.content_hash,
                liveness_label,
                liveness_reason,
                is_entry_root: is_entry,
            });
        }

        // Group symbols by file_idx so we emit nodes in exact `graph_core` order.
        let mut symbols_by_file: Vec<Vec<usize>> = vec![Vec::new(); snapshot.files.len()];
        for (sym_idx, sym) in snapshot.symbols.iter().enumerate() {
            if let Some(&file_idx) = payload_to_file.get(&sym.payload_id) {
                symbols_by_file[file_idx].push(sym_idx);
            }
        }

        let mut nodes: Vec<GraphNode> = Vec::with_capacity(snapshot.symbols.len());
        let mut route_extras: Vec<GraphRouteExtras> = Vec::new();
        let mut seen_ids: HashMap<StrId, u32> = HashMap::with_capacity(snapshot.symbols.len());

        for (file_idx, file_row) in snapshot.files.iter().enumerate() {
            cancel.check_every(file_idx + 1)?;
            let syms = &mut symbols_by_file[file_idx];
            syms.sort_by(|&a, &b| {
                let left = &snapshot.symbols[a];
                let right = &snapshot.symbols[b];
                left.qualified_name
                    .cmp(&right.qualified_name)
                    .then_with(|| left.span_start.cmp(&right.span_start))
                    .then_with(|| left.span_end.cmp(&right.span_end))
            });

            for &sym_idx in syms.iter() {
                let sym = &snapshot.symbols[sym_idx];
                let id = pool.intern(&sym.qualified_name);
                if seen_ids.contains_key(&id) {
                    continue;
                }
                let node_idx = nodes.len() as u32;
                seen_ids.insert(id, node_idx);
                let name = pool.intern(&sym.name);
                let kind = pool.intern(node_kind_label_from_stored(&sym.kind));
                nodes.push(GraphNode {
                    id,
                    name,
                    kind,
                    file_idx: file_idx as u32,
                    span_start: sym.span_start.min(u32::MAX as usize) as u32,
                    span_end: sym.span_end.min(u32::MAX as usize) as u32,
                    exported: sym.is_exported,
                    is_route: false,
                    has_explicit_lines: false,
                    explicit_line: 0,
                    explicit_end_line: 0,
                });
            }

            // Route nodes in extraction order, identical to `graph_core`.
            for route in &file_row.routes {
                let route_id_str = route.node_id(&file_row.path);
                let id = pool.intern(&route_id_str);
                if seen_ids.contains_key(&id) {
                    continue;
                }
                let node_idx = nodes.len() as u32;
                seen_ids.insert(id, node_idx);
                let display_name = format!("{} {}", route.http_method, route.path_pattern);
                let name = pool.intern(&display_name);
                let kind = pool.intern(node_kind_label(SymbolKind::Route));
                nodes.push(GraphNode {
                    id,
                    name,
                    kind,
                    file_idx: file_idx as u32,
                    span_start: route.span.start_byte.min(u32::MAX as usize) as u32,
                    span_end: route.span.end_byte.min(u32::MAX as usize) as u32,
                    exported: true,
                    is_route: true,
                    has_explicit_lines: false,
                    explicit_line: 0,
                    explicit_end_line: 0,
                });
                let extras = build_route_extras(&mut pool, node_idx, route);
                route_extras.push(extras);
            }
        }

        // Collect edges from `GenerationEdges` with zero String allocations per edge,
        // sort and deduplicate identically to `graph_core`.
        let edge_count = edges.len();
        let mut raw_edges: Vec<(
            &str,
            &str,
            &'static str,
            &'static str,
            &'static str,
            &'static str,
        )> = Vec::with_capacity(edge_count);
        let mut depended_on_by_production: BTreeSet<&str> = BTreeSet::new();
        let mut imported_go_packages: BTreeSet<&str> = BTreeSet::new();

        for i in 0..edge_count {
            cancel.check_every(i + 1)?;
            let id = i as u32;
            let edge_kind = edges.kind(id);
            let conf = edges.confidence(id);
            let evidence = edges.resolution(id);
            raw_edges.push((
                edges.source_symbol(id),
                edges.target_symbol(id),
                edge_kind_label(edge_kind),
                confidence_label(conf),
                evidence.kind.label(),
                evidence.source.label(),
            ));

            // Track production wiring evidence for `unwired_candidates`.
            let src_file = edges.source_file(id);
            let tgt_file = edges.target_file(id);
            if is_wiring_evidence_parts(edge_kind, conf)
                && src_file != tgt_file
                && !non_authoring_importers.contains(src_file)
            {
                if let Some(pkg) = tgt_file.strip_prefix("package:") {
                    if let Some((dir, _)) = pkg.rsplit_once('/') {
                        imported_go_packages.insert(dir);
                    }
                } else if !tgt_file.starts_with("module:") {
                    depended_on_by_production.insert(tgt_file);
                }
            }
        }
        cancel.check()?;

        raw_edges.sort_unstable();
        raw_edges.dedup_by(|left, right| {
            (left.0, left.1, left.2, left.3) == (right.0, right.1, right.2, right.3)
        });

        let mut graph_edges: Vec<GraphEdge> = Vec::with_capacity(raw_edges.len());
        for (source, target, kind, confidence, resolution, resolution_source) in raw_edges {
            let source_id = pool.intern(source);
            let target_id = pool.intern(target);
            let kind_id = pool.intern(kind);
            let conf_id = pool.intern(confidence);
            let res_id = pool.intern(resolution);
            let res_src_id = pool.intern(resolution_source);
            let source_node = seen_ids.get(&source_id).copied().unwrap_or(u32::MAX);
            let target_node = seen_ids.get(&target_id).copied().unwrap_or(u32::MAX);
            graph_edges.push(GraphEdge {
                source: source_id,
                target: target_id,
                kind: kind_id,
                confidence: conf_id,
                confidence_num: f64::NAN,
                resolution: res_id,
                resolution_source: res_src_id,
                source_node,
                target_node,
            });
        }

        // Compute `unwired_candidates` from the lightweight snapshot metadata.
        let dynamic_forms: BTreeSet<&str> = snapshot
            .files
            .iter()
            .filter(|f| !test_files.contains(f.path.as_str()))
            .flat_map(|f| f.wiring.iter())
            .filter(|w| w.kind == WiringKind::DynamicImport)
            .map(|w| w.target_symbol.as_str())
            .collect();
        let mut unwired_candidates: BTreeSet<String> = BTreeSet::new();
        for f in &snapshot.files {
            if depended_on_by_production.contains(f.path.as_str())
                || file_in_imported_go_pkg(&f.path, &f.language, &imported_go_packages)
                || reached_dynamically(&f.path, &dynamic_forms)
            {
                continue;
            }
            if !matches!(
                file_liveness_for_parts(&f.path, &f.language, &f.wiring),
                FileLiveness::Candidate
            ) {
                continue;
            }
            if is_parse_failure_for_parts(&f.parse_outcome, &f.engine)
                || matches!(f.parse_outcome, ParseOutcome::Fallback { .. })
            {
                continue;
            }
            if !devmap_extract::languages::capabilities_for_language(&f.language)
                .contains(Capability::Imports)
            {
                continue;
            }
            unwired_candidates.insert(f.path.clone());
        }

        let overlay = build_analysis_overlay(&snapshot.analysis, unwired_candidates, entry_roots);
        let pool = pool.finish();
        let node_by_id = build_sorted_node_index(&pool, &nodes);

        Ok(Self {
            generation_id: Some(snapshot.generation_id),
            repo_root: snapshot.repo_root,
            pool,
            files,
            nodes,
            node_by_id,
            route_extras,
            edges: graph_edges,
            analysis_overlay: overlay,
            raw_invalid_nodes: 0,
            raw_invalid_edges: 0,
            preserves_raw_duplicates: false,
        })
    }

    /// Build a [`TypedGraphCore`] directly from in-memory [`Extraction`]s and
    /// [`ResolvedEdge`]s (used for parity tests and direct callers).
    pub fn from_extractions(
        extractions: &[Extraction],
        analysis: &AnalysisSummary,
        edges: &[ResolvedEdge],
        repo_root: Option<&str>,
    ) -> Self {
        let communities = community_by_file(analysis);
        let mut pool = StringPoolBuilder::new();

        let mut ordered: Vec<&Extraction> = extractions.iter().collect();
        ordered.sort_by(|left, right| left.file_path.cmp(&right.file_path));

        let mut files: Vec<GraphFile> = Vec::with_capacity(ordered.len());
        let mut nodes: Vec<GraphNode> = Vec::new();
        let mut route_extras: Vec<GraphRouteExtras> = Vec::new();
        let mut seen_ids: HashMap<StrId, u32> = HashMap::new();
        let mut entry_roots: BTreeSet<String> = BTreeSet::new();

        for (file_idx, ext) in ordered.iter().enumerate() {
            let area = file_area(&ext.file_path);
            let community = communities
                .get(ext.file_path.as_str())
                .copied()
                .unwrap_or_default();
            let liveness = ext.file_liveness();
            let liveness_label = liveness.label();
            let liveness_reason = match &liveness {
                FileLiveness::NotCode { reason } => Some(pool.intern(reason)),
                FileLiveness::Exempt { kind, reason } => {
                    Some(pool.intern(&format!("{kind:?}: {reason}")))
                }
                FileLiveness::Candidate => None,
            };
            let is_entry = crate::manifest::is_entry_root_wiring(&ext.wiring);
            if is_entry {
                entry_roots.insert(ext.file_path.clone());
            }

            let path_id = pool.intern(&ext.file_path);
            let area_id = pool.intern(&area);
            let lang_id = pool.intern(&ext.language);
            let comm_id = pool.intern(community);
            files.push(GraphFile {
                path: path_id,
                area: area_id,
                language: lang_id,
                community: comm_id,
                content_hash: ext.content_hash,
                liveness_label,
                liveness_reason,
                is_entry_root: is_entry,
            });

            let mut symbols: Vec<_> = ext.symbols.iter().collect();
            symbols.sort_by(|left, right| {
                left.qualified_name
                    .cmp(&right.qualified_name)
                    .then_with(|| left.span.start_byte.cmp(&right.span.start_byte))
                    .then_with(|| left.span.end_byte.cmp(&right.span.end_byte))
            });

            for symbol in symbols {
                let id = pool.intern(&symbol.qualified_name);
                if seen_ids.contains_key(&id) {
                    continue;
                }
                let node_idx = nodes.len() as u32;
                seen_ids.insert(id, node_idx);
                let name = pool.intern(&symbol.name);
                let kind = pool.intern(node_kind_label(symbol.kind));
                nodes.push(GraphNode {
                    id,
                    name,
                    kind,
                    file_idx: file_idx as u32,
                    span_start: symbol.span.start_byte.min(u32::MAX as usize) as u32,
                    span_end: symbol.span.end_byte.min(u32::MAX as usize) as u32,
                    exported: symbol.is_exported,
                    is_route: false,
                    has_explicit_lines: false,
                    explicit_line: 0,
                    explicit_end_line: 0,
                });
            }

            for route in &ext.routes {
                let route_id_str = route.node_id(&ext.file_path);
                let id = pool.intern(&route_id_str);
                if seen_ids.contains_key(&id) {
                    continue;
                }
                let node_idx = nodes.len() as u32;
                seen_ids.insert(id, node_idx);
                let display_name = format!("{} {}", route.http_method, route.path_pattern);
                let name = pool.intern(&display_name);
                let kind = pool.intern(node_kind_label(SymbolKind::Route));
                nodes.push(GraphNode {
                    id,
                    name,
                    kind,
                    file_idx: file_idx as u32,
                    span_start: route.span.start_byte.min(u32::MAX as usize) as u32,
                    span_end: route.span.end_byte.min(u32::MAX as usize) as u32,
                    exported: true,
                    is_route: true,
                    has_explicit_lines: false,
                    explicit_line: 0,
                    explicit_end_line: 0,
                });
                let extras = build_route_extras(&mut pool, node_idx, route);
                route_extras.push(extras);
            }
        }

        let mut raw_edges: Vec<(
            &str,
            &str,
            &'static str,
            &'static str,
            &'static str,
            &'static str,
        )> = edges
            .iter()
            .map(|edge| {
                let (resolution, resolution_source) = edge
                    .evidence
                    .map(|evidence| (evidence.kind.label(), evidence.source.label()))
                    .unwrap_or(("", ""));
                (
                    edge.source_symbol.as_str(),
                    edge.target_symbol.as_str(),
                    edge_kind_label(edge.edge_kind),
                    confidence_label(edge.confidence.0),
                    resolution,
                    resolution_source,
                )
            })
            .collect();
        raw_edges.sort_unstable();
        raw_edges.dedup_by(|left, right| {
            (left.0, left.1, left.2, left.3) == (right.0, right.1, right.2, right.3)
        });

        let mut graph_edges: Vec<GraphEdge> = Vec::with_capacity(raw_edges.len());
        for (source, target, kind, confidence, resolution, resolution_source) in raw_edges {
            let source_id = pool.intern(source);
            let target_id = pool.intern(target);
            let kind_id = pool.intern(kind);
            let conf_id = pool.intern(confidence);
            let res_id = pool.intern(resolution);
            let res_src_id = pool.intern(resolution_source);
            let source_node = seen_ids.get(&source_id).copied().unwrap_or(u32::MAX);
            let target_node = seen_ids.get(&target_id).copied().unwrap_or(u32::MAX);
            graph_edges.push(GraphEdge {
                source: source_id,
                target: target_id,
                kind: kind_id,
                confidence: conf_id,
                confidence_num: f64::NAN,
                resolution: res_id,
                resolution_source: res_src_id,
                source_node,
                target_node,
            });
        }

        let unwired = crate::code_graph::unwired_candidates(extractions, edges);
        let overlay =
            build_analysis_overlay(analysis, unwired.paths.into_iter().collect(), entry_roots);
        let pool = pool.finish();
        let node_by_id = build_sorted_node_index(&pool, &nodes);

        Self {
            generation_id: None,
            repo_root: repo_root.map(str::to_string),
            pool,
            files,
            nodes,
            node_by_id,
            route_extras,
            edges: graph_edges,
            analysis_overlay: overlay,
            raw_invalid_nodes: 0,
            raw_invalid_edges: 0,
            preserves_raw_duplicates: false,
        }
    }

    /// Build a [`TypedGraphCore`] from a synthetic `serde_json::Value` graph
    /// (used by unit/integration tests and callers that construct JSON fixtures).
    pub fn from_value(graph: &Value) -> Self {
        let mut pool = StringPoolBuilder::new();
        let mut files: Vec<GraphFile> = Vec::new();
        let mut nodes: Vec<GraphNode> = Vec::new();
        let mut route_extras: Vec<GraphRouteExtras> = Vec::new();
        let mut first_node_by_id: HashMap<StrId, u32> = HashMap::new();
        let mut raw_invalid_nodes = 0usize;

        for node in graph["nodes"].as_array().into_iter().flatten() {
            let Some(obj) = node.as_object() else {
                raw_invalid_nodes += 1;
                continue;
            };
            let id_str = obj.get("id").and_then(Value::as_str).unwrap_or("");
            let kind_str = obj.get("kind").and_then(Value::as_str).unwrap_or("");
            let path_str = obj.get("path").and_then(Value::as_str).unwrap_or("");
            if id_str.is_empty() && path_str.is_empty() {
                raw_invalid_nodes += 1;
                continue;
            }
            let name_str = obj
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(if id_str.is_empty() { "" } else { id_str });
            let area_str = obj.get("area").and_then(Value::as_str).unwrap_or("");
            let lang_str = obj.get("language").and_then(Value::as_str).unwrap_or("");
            let comm_str = obj.get("community").and_then(Value::as_str).unwrap_or("");
            let exported = obj
                .get("exported")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let line = obj.get("line").and_then(Value::as_u64).unwrap_or(0) as u32;
            let end_line = obj.get("end_line").and_then(Value::as_u64).unwrap_or(0) as u32;
            let has_explicit_lines = obj.get("line").is_some() || obj.get("end_line").is_some();

            let extras = obj.get("extras");
            let liveness_label = match extras
                .and_then(|e| e.get("liveness"))
                .and_then(Value::as_str)
                .unwrap_or("")
            {
                "candidate" => "candidate",
                "exempt" => "exempt",
                "not_code" => "not_code",
                _ => "",
            };
            let liveness_reason = extras
                .and_then(|e| e.get("liveness_reason"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| pool.intern(s));

            let file_idx = files.len() as u32;
            let path_id = pool.intern(path_str);
            let area_id = pool.intern(area_str);
            let lang_id = pool.intern(lang_str);
            let comm_id = pool.intern(comm_str);
            files.push(GraphFile {
                path: path_id,
                area: area_id,
                language: lang_id,
                community: comm_id,
                content_hash: 0,
                liveness_label,
                liveness_reason,
                is_entry_root: false,
            });

            let id = pool.intern(id_str);
            let name = pool.intern(name_str);
            let kind = pool.intern(kind_str);
            let is_route = kind_str == "route";
            let node_idx = nodes.len() as u32;
            first_node_by_id.entry(id).or_insert(node_idx);

            nodes.push(GraphNode {
                id,
                name,
                kind,
                file_idx,
                span_start: 0,
                span_end: 0,
                exported,
                is_route,
                has_explicit_lines,
                explicit_line: line,
                explicit_end_line: end_line,
            });

            if is_route {
                let route_str = extras
                    .and_then(|e| e.get("route"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let verb_str = extras
                    .and_then(|e| e.get("verb"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let fw_str = extras
                    .and_then(|e| e.get("framework"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let middleware = extras
                    .and_then(|e| e.get("middleware"))
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .map(|entry| {
                                let name = pool.intern(entry["name"].as_str().unwrap_or_default());
                                let qualifier = entry["qualifier"].as_str().map(|q| pool.intern(q));
                                let expression =
                                    pool.intern(entry["expression"].as_str().unwrap_or_default());
                                let scope =
                                    pool.intern(entry["scope"].as_str().unwrap_or_default());
                                GraphMiddleware {
                                    name,
                                    qualifier,
                                    expression,
                                    scope,
                                }
                            })
                            .collect()
                    });
                let route = pool.intern(route_str);
                let verb = pool.intern(verb_str);
                let framework = pool.intern(fw_str);
                route_extras.push(GraphRouteExtras {
                    node_idx,
                    route,
                    verb,
                    framework,
                    middleware,
                });
            }
        }

        let mut edges: Vec<GraphEdge> = Vec::new();
        let mut raw_invalid_edges = 0usize;
        for edge in graph["edges"].as_array().into_iter().flatten() {
            let Some(obj) = edge.as_object() else {
                raw_invalid_edges += 1;
                continue;
            };
            let (Some(src), Some(tgt), Some(kind_str)) = (
                obj.get("source").and_then(Value::as_str),
                obj.get("target").and_then(Value::as_str),
                obj.get("kind").and_then(Value::as_str),
            ) else {
                raw_invalid_edges += 1;
                continue;
            };
            let source_id = pool.intern(src);
            let target_id = pool.intern(tgt);
            let kind_id = pool.intern(kind_str);
            let (conf_id, confidence_num) = match obj.get("confidence") {
                Some(Value::String(s)) => (pool.intern(s), f64::NAN),
                Some(Value::Number(n)) => {
                    let v = n.as_f64().unwrap_or(f64::NAN);
                    if v.is_finite() && (0.0..=1.0).contains(&v) {
                        (StrId::EMPTY, v)
                    } else {
                        (StrId::EMPTY, f64::NAN)
                    }
                }
                _ => (StrId::EMPTY, f64::NAN),
            };
            let res_id = obj
                .get("resolution")
                .and_then(Value::as_str)
                .map(|s| pool.intern(s))
                .unwrap_or(StrId::EMPTY);
            let res_src_id = obj
                .get("resolution_source")
                .and_then(Value::as_str)
                .map(|s| pool.intern(s))
                .unwrap_or(StrId::EMPTY);
            let source_node = first_node_by_id
                .get(&source_id)
                .copied()
                .unwrap_or(u32::MAX);
            let target_node = first_node_by_id
                .get(&target_id)
                .copied()
                .unwrap_or(u32::MAX);
            edges.push(GraphEdge {
                source: source_id,
                target: target_id,
                kind: kind_id,
                confidence: conf_id,
                confidence_num,
                resolution: res_id,
                resolution_source: res_src_id,
                source_node,
                target_node,
            });
        }

        let dead_code: BTreeMap<String, &'static str> = graph
            .get("dead_code")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| {
                        let id = row.get("id")?.as_str()?.to_string();
                        let conf = match row.get("confidence").and_then(Value::as_str).unwrap_or("")
                        {
                            "extracted" => "extracted",
                            "inferred" => "inferred",
                            "ambiguous" => "ambiguous",
                            _ => "",
                        };
                        Some((id, conf))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let string_set = |key: &str| -> BTreeSet<String> {
            graph
                .get(key)
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        };
        let liveness_unreachable_unreliable = graph
            .get("liveness_unreachable_unreliable")
            .and_then(Value::as_bool)
            .or_else(|| {
                graph
                    .pointer("/meta/liveness_unreachable_unreliable")
                    .and_then(Value::as_bool)
            })
            .unwrap_or(false);
        let generation_id = graph
            .pointer("/meta/generation_id")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let unresolved_handoffs = graph
            .get("unresolved_handoffs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let subsystems = graph
            .get("subsystems")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let overlay = GraphAnalysisOverlay {
            dead_code,
            unwired_candidates: string_set("unwired_candidates"),
            entry_roots: string_set("entry_roots"),
            unreachable_files: string_set("unreachable_files"),
            liveness_unreachable_unreliable,
            unresolved_handoffs,
            subsystems,
        };

        let pool = pool.finish();
        let node_by_id = build_sorted_node_index(&pool, &nodes);

        Self {
            generation_id,
            repo_root: None,
            pool,
            files,
            nodes,
            node_by_id,
            route_extras,
            edges,
            analysis_overlay: overlay,
            raw_invalid_nodes,
            raw_invalid_edges,
            preserves_raw_duplicates: true,
        }
    }

    /// Materialize the exact `{ "schema_version", "nodes", "edges" }` JSON
    /// payload produced by `build_graph_core_value`, resolving line numbers
    /// lazily per file.
    pub fn to_graph_core_value(&self) -> Value {
        let mut lines = LazyLineResolver::new();
        let mut nodes_out: Vec<Value> = Vec::with_capacity(self.nodes.len());

        for (idx, node) in self.nodes.iter().enumerate() {
            let file = self.node_file(idx);
            let id = self.pool.get(node.id);
            let kind = self.pool.get(node.kind);
            let path = self.pool.get(file.path);
            let name = self.pool.get(node.name);
            let area = self.pool.get(file.area);
            let language = self.pool.get(file.language);
            let community = self.pool.get(file.community);

            let mut extras = Map::new();
            let (line, end_line) = if kind == "file" {
                (0u32, 0u32)
            } else {
                match lines.resolve_node_lines(self, idx) {
                    Some(pair) => pair,
                    None => {
                        extras.insert(
                            "line_resolution".to_string(),
                            Value::String(
                                "unavailable: source file could not be read from the \
                                 indexed repository root"
                                    .to_string(),
                            ),
                        );
                        (0, 0)
                    }
                }
            };

            if node.is_route {
                if let Some(re) = self.route_extras_for(idx) {
                    extras.insert(
                        "route".to_string(),
                        Value::String(self.pool.get(re.route).to_string()),
                    );
                    extras.insert(
                        "verb".to_string(),
                        Value::String(self.pool.get(re.verb).to_string()),
                    );
                    extras.insert(
                        "framework".to_string(),
                        Value::String(self.pool.get(re.framework).to_string()),
                    );
                    if let Some(middleware) = &re.middleware {
                        extras.insert(
                            "middleware".to_string(),
                            Value::Array(
                                middleware
                                    .iter()
                                    .map(|entry| {
                                        json!({
                                            "name": self.pool.get(entry.name),
                                            "qualifier": entry.qualifier.map(|q| self.pool.get(q)),
                                            "expression": self.pool.get(entry.expression),
                                            "scope": self.pool.get(entry.scope),
                                        })
                                    })
                                    .collect(),
                            ),
                        );
                    }
                }
            } else if kind != "file" {
                let qualname = id
                    .strip_prefix(path)
                    .and_then(|rest| rest.strip_prefix("::"))
                    .unwrap_or(name);
                extras.insert("qualname".to_string(), Value::String(qualname.to_string()));
            } else {
                if !file.liveness_label.is_empty() {
                    extras.insert(
                        "liveness".to_string(),
                        Value::String(file.liveness_label.to_string()),
                    );
                }
                if let Some(reason) = file.liveness_reason {
                    extras.insert(
                        "liveness_reason".to_string(),
                        Value::String(self.pool.get(reason).to_string()),
                    );
                }
            }

            nodes_out.push(json!({
                "id": id,
                "kind": kind,
                "path": path,
                "name": name,
                "line": line,
                "end_line": end_line,
                "area": area,
                "language": language,
                "exported": node.exported,
                "community": community,
                "extras": Value::Object(extras),
            }));
        }

        let mut edges_out: Vec<Value> = Vec::with_capacity(self.edges.len());
        for edge in &self.edges {
            edges_out.push(json!({
                "source": self.pool.get(edge.source),
                "target": self.pool.get(edge.target),
                "kind": self.pool.get(edge.kind),
                "confidence": self.pool.get(edge.confidence),
                "reason": "",
                "resolution": self.pool.get(edge.resolution),
                "resolution_source": self.pool.get(edge.resolution_source),
                "extras": {},
            }));
        }

        json!({
            "schema_version": CODE_GRAPH_SCHEMA_VERSION,
            "nodes": nodes_out,
            "edges": edges_out,
        })
    }
}

/// Per-query lazy `LineIndex` cache. Reads at most the files actually
/// requested by a caller and is dropped when the query completes.
#[derive(Default)]
pub struct LazyLineResolver {
    cache: HashMap<u32, Option<LineIndex>>,
}

impl LazyLineResolver {
    pub fn new() -> Self {
        Self {
            cache: HashMap::new(),
        }
    }

    /// Resolve 1-based `(line, end_line)` for `node_idx`.
    ///
    /// Returns `Some((0, 0))` for file nodes, `Some((line, end_line))` when
    /// explicit lines were provided or the source file matches `content_hash`,
    /// and `None` when the source file could not be read or its hash changed.
    pub fn resolve_node_lines(
        &mut self,
        graph: &TypedGraphCore,
        node_idx: usize,
    ) -> Option<(u32, u32)> {
        let node = &graph.nodes[node_idx];
        if node.has_explicit_lines {
            return Some((node.explicit_line, node.explicit_end_line));
        }
        if graph.node_kind(node_idx) == "file" {
            return Some((0, 0));
        }
        let file_idx = node.file_idx;
        let line_index = self.cache.entry(file_idx).or_insert_with(|| {
            let file = &graph.files[file_idx as usize];
            let rel_path = graph.pool.get(file.path);
            devmap_extract::safe_fs::read_repo_source(
                graph.repo_root.as_deref().map(Path::new),
                rel_path,
                devmap_extract::MAX_SOURCE_BYTES,
            )
            .ok()
            .filter(|text| devmap_extract::source_identity(text) == file.content_hash)
            .map(|text| LineIndex::new(&text))
        });
        line_index.as_ref().map(|li| {
            let span = Span {
                start_byte: node.span_start as usize,
                end_byte: node.span_end as usize,
            };
            byte_span_to_line_range_in(li, &span)
        })
    }

    /// Evict a file's `LineIndex` after streaming all nodes in that file
    /// (keeps peak memory flat during full-graph exports such as GraphML).
    pub fn evict_file(&mut self, file_idx: u32) {
        self.cache.remove(&file_idx);
    }
}

fn build_route_extras(
    pool: &mut StringPoolBuilder,
    node_idx: u32,
    route: &ExtractedRoute,
) -> GraphRouteExtras {
    let route_id = pool.intern(&route.path_pattern);
    let verb_id = pool.intern(&route.http_method);
    let fw_id = pool.intern(&route.framework);
    let middleware = route.middleware.as_ref().map(|entries| {
        entries
            .iter()
            .map(|entry| {
                let name = pool.intern(&entry.name);
                let qualifier = entry.qualifier.as_deref().map(|q| pool.intern(q));
                let expression = pool.intern(&entry.expression);
                let scope = pool.intern(entry.scope.label());
                GraphMiddleware {
                    name,
                    qualifier,
                    expression,
                    scope,
                }
            })
            .collect()
    });
    GraphRouteExtras {
        node_idx,
        route: route_id,
        verb: verb_id,
        framework: fw_id,
        middleware,
    }
}

fn build_sorted_node_index(pool: &StringPool, nodes: &[GraphNode]) -> Vec<u32> {
    let mut indices: Vec<u32> = (0..nodes.len() as u32).collect();
    indices.sort_by(|&a, &b| {
        pool.get(nodes[a as usize].id)
            .cmp(pool.get(nodes[b as usize].id))
            .then_with(|| a.cmp(&b))
    });
    indices
}

fn build_analysis_overlay(
    analysis: &AnalysisSummary,
    unwired_candidates: BTreeSet<String>,
    entry_roots: BTreeSet<String>,
) -> GraphAnalysisOverlay {
    let mut dead_code: BTreeMap<String, &'static str> = BTreeMap::new();
    for report in &analysis.dead_symbols {
        if report.is_exempt {
            continue;
        }
        let id = format!("{}::{}", report.file_path, report.symbol_name);
        dead_code
            .entry(id)
            .or_insert_with(|| confidence_label(report.confidence));
    }
    let liveness_unreachable_unreliable = analysis.dead_clusters.refused_oversized_graph
        || !matches!(analysis.status, AnalysisStatus::Ok);
    let unreachable_files: BTreeSet<String> = analysis
        .dead_clusters
        .unreachable_files
        .iter()
        .cloned()
        .collect();
    GraphAnalysisOverlay {
        dead_code,
        unwired_candidates,
        entry_roots,
        unreachable_files,
        liveness_unreachable_unreliable,
        unresolved_handoffs: Vec::new(),
        subsystems: Vec::new(),
    }
}

fn file_in_imported_go_pkg(file_path: &str, language: &str, imported: &BTreeSet<&str>) -> bool {
    if language != "go" || imported.is_empty() {
        return false;
    }
    let directory = match file_path.rsplit_once('/') {
        Some((directory, _file)) => directory,
        None => "",
    };
    imported.contains(directory)
}
