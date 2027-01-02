//! Shared lazy [`EdgeView`] adjacency trait for warm (`&GenerationEdges`) and
//! cold (`IndexedEdgeView`) graph traversals.
//!
//! Only a handle that called `Store::read_edges_by_index` (one opened to answer
//! a single question) uses [`IndexedEdgeView`]. When `GenerationEdges` is not
//! cached, the store has the additive `idx_edge_facts_source_symbol` and
//! `idx_edge_facts_target_symbol` indexes, no live edge anomaly is present,
//! and no stacked worktree delta overrides edges, queries stream only the
//! visited frontier through [`IndexedEdgeView`] with a per-query memoized
//! cache over `Store::numbered_edges_for_symbols_in_generation`.
//!
//! Warm daemon and MCP queries monomorphize every traversal against
//! `&GenerationEdges` with zero virtual-dispatch or extra-allocation overhead.
//!
//! Any edge case that requires whole-graph symbol scanning (such as recovery
//! suggestions for an unindexed symbol miss, component-stem collisions, or a
//! hub hitting `TRAVERSAL_MAX_NODES` where node-cap truncation order could
//! diverge) falls back cleanly to `Store::generation_edges_with_id`. Store read
//! errors and lost symbol/path names always propagate directly without falling
//! back.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::ControlFlow;

use devmap_analyze::model::AnalysisDisclosure;
use devmap_analyze::reverse_walk_skips;
use devmap_analyze::traversal::{
    traverse_graph_indexed, EdgeIdentity, TraversalLimits, TraversalResult, TraversalStop,
};
use devmap_extract::model::{confidence_millis, EdgeKind};
use devmap_resolve::model::ResolvedEdge;
use devmap_store::{ColdEdgeReadiness, GenerationEdges, Store, StoredEdge, SymbolEdgeSide};

use crate::cancel::Cancel;

use super::stored_edge_to_resolved;
use super::traversal::{
    indexed_traversal_starts, indexed_traversal_starts_batch, indexed_traversed_edges,
    refuse_ambiguous, refuse_ambiguous_endpoint,
};
use super::StoreQueryEngine;

/// Lightweight borrowed view of a single edge for monomorphized traversals.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EdgeRef<'a> {
    pub(crate) edge_id: i64,
    pub(crate) source_symbol: &'a str,
    pub(crate) target_symbol: &'a str,
    pub(crate) source_file: &'a str,
    pub(crate) target_file: &'a str,
    pub(crate) kind: EdgeKind,
    pub(crate) kind_label: &'a str,
    pub(crate) confidence: f32,
    pub(crate) resolution: Option<&'a str>,
}

impl EdgeRef<'_> {
    pub(crate) fn to_stored_edge(self) -> StoredEdge {
        StoredEdge {
            source_file: self.source_file.to_string(),
            target_file: self.target_file.to_string(),
            source_symbol: self.source_symbol.to_string(),
            target_symbol: self.target_symbol.to_string(),
            edge_kind: self.kind_label.to_string(),
            confidence: self.confidence,
            resolution: self.resolution.map(str::to_string),
        }
    }
}

/// Unified adjacency view over either a warm in-memory [`GenerationEdges`] or
/// a cold SQLite-backed [`IndexedEdgeView`].
///
/// Hot traversal loops are generic over `V: EdgeView` so Rust monomorphizes
/// the warm `&GenerationEdges` path with zero dynamic dispatch and zero extra
/// allocation.
pub(crate) trait EdgeView {
    /// Generation id of the snapshot being queried.
    fn generation(&self) -> Option<u32>;

    /// Corpus analysis disclosure paired with this generation.
    fn analysis(&self) -> Option<&AnalysisDisclosure>;

    /// True when backed by lazy indexed SQLite reads rather than a full
    /// in-memory [`GenerationEdges`] snapshot.
    fn is_lazy(&self) -> bool;

    /// Resolve traversal starts for `target` in direction `reverse` at
    /// `min_confidence`, enforcing bare-name ambiguity refusal.
    fn resolve_starts(
        &self,
        target: &str,
        reverse: bool,
        min_confidence: f32,
        cancel: &Cancel,
    ) -> anyhow::Result<Vec<(String, String)>>;

    /// Resolve traversal starts for a batch of targets in direction `reverse`
    /// at `min_confidence`.
    fn resolve_starts_batch(
        &self,
        targets: &[&str],
        reverse: bool,
        min_confidence: f32,
        cancel: &Cancel,
    ) -> anyhow::Result<Vec<Vec<(String, String)>>>;

    /// Validate a `trace_between` endpoint across both directions using the
    /// same bare-name disambiguation rule as `impact`/`trace`/`neighbors`.
    fn refuse_ambiguous_endpoint(
        &self,
        target: &str,
        min_confidence: f32,
        cancel: &Cancel,
    ) -> anyhow::Result<()>;

    /// True when `target` is a bare symbol name whose case-insensitive stem
    /// matches a component file in the store, requiring full `component_note`.
    fn has_component_stem_collision(&self, target: &str) -> anyhow::Result<bool>;

    /// Batched frontier prefetch into the view's memoized cache.
    ///
    /// No-op for `&GenerationEdges`; issues one batched SQLite query for any
    /// uncached symbols in [`IndexedEdgeView`].
    fn prefetch_frontier(
        &self,
        symbols: &[&str],
        side: SymbolEdgeSide,
        min_confidence: f32,
        edge_kind_filter: Option<&'static str>,
        cancel: &Cancel,
    ) -> anyhow::Result<()>;

    /// Visit incident edges for `symbol` on `side` (`reverse == true` means
    /// inbound, `reverse == false` means outbound) admitted at
    /// `min_confidence` (using rounded-millis `admits`), in canonical
    /// `ReadOrder`.
    fn for_each_edge<F>(
        &self,
        symbol: &str,
        reverse: bool,
        min_confidence: f32,
        edge_kind_filter: Option<&'static str>,
        cancel: &Cancel,
        f: F,
    ) -> anyhow::Result<()>
    where
        F: FnMut(EdgeRef<'_>) -> anyhow::Result<ControlFlow<()>>;

    /// Execute bounded BFS traversal matching `traverse_graph_indexed`.
    fn traverse_bfs(
        &self,
        start_nodes: &[String],
        reverse: bool,
        min_confidence: f32,
        limits: TraversalLimits,
        cancel: &Cancel,
    ) -> anyhow::Result<TraversalResult>;

    /// Materialize the traversed edges from `traversal` in canonical
    /// `ReadOrder`, applying both `admits(min_confidence)` and
    /// `confidence >= min_confidence`.
    fn materialize_traversed_edges(
        &self,
        traversal: &TraversalResult,
        reverse: bool,
        min_confidence: f32,
        cancel: &Cancel,
    ) -> anyhow::Result<Vec<ResolvedEdge>>;

    /// Collect `EdgeKind::References` edges matching `target` for
    /// `hydrate_accesses`.
    fn hydrate_reference_edges(
        &self,
        target: &str,
        reverse: bool,
        min_confidence: f32,
        cancel: &Cancel,
    ) -> anyhow::Result<Vec<StoredEdge>>;

    /// Validate that seeds not present in `symbol_texts` are not caused by a
    /// lost symbol name row in an existing edge (no-op on `&GenerationEdges`).
    fn validate_missing_seed_names(
        &self,
        _seed_names: &[&str],
        _cancel: &Cancel,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

impl EdgeView for &GenerationEdges {
    #[inline]
    fn generation(&self) -> Option<u32> {
        GenerationEdges::generation(self)
    }

    #[inline]
    fn analysis(&self) -> Option<&AnalysisDisclosure> {
        GenerationEdges::analysis(self)
    }

    #[inline]
    fn is_lazy(&self) -> bool {
        false
    }

    fn resolve_starts(
        &self,
        target: &str,
        reverse: bool,
        min_confidence: f32,
        cancel: &Cancel,
    ) -> anyhow::Result<Vec<(String, String)>> {
        indexed_traversal_starts(self, target, reverse, min_confidence, cancel)
    }

    fn resolve_starts_batch(
        &self,
        targets: &[&str],
        reverse: bool,
        min_confidence: f32,
        cancel: &Cancel,
    ) -> anyhow::Result<Vec<Vec<(String, String)>>> {
        indexed_traversal_starts_batch(self, targets, reverse, min_confidence, cancel)
    }

    fn refuse_ambiguous_endpoint(
        &self,
        target: &str,
        min_confidence: f32,
        cancel: &Cancel,
    ) -> anyhow::Result<()> {
        refuse_ambiguous_endpoint(self, target, min_confidence, cancel)
    }

    #[inline]
    fn has_component_stem_collision(&self, _target: &str) -> anyhow::Result<bool> {
        // Warm path computes `component_note` directly on `GenerationEdges`.
        Ok(false)
    }

    #[inline]
    fn prefetch_frontier(
        &self,
        _symbols: &[&str],
        _side: SymbolEdgeSide,
        _min_confidence: f32,
        _edge_kind_filter: Option<&'static str>,
        _cancel: &Cancel,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    #[inline]
    fn for_each_edge<F>(
        &self,
        symbol: &str,
        reverse: bool,
        min_confidence: f32,
        edge_kind_filter: Option<&'static str>,
        _cancel: &Cancel,
        mut f: F,
    ) -> anyhow::Result<()>
    where
        F: FnMut(EdgeRef<'_>) -> anyhow::Result<ControlFlow<()>>,
    {
        let ids = if reverse {
            self.into_target_symbol(symbol)
        } else {
            self.from_source_symbol(symbol)
        };
        for &id in ids {
            if !self.admits(id, min_confidence) {
                continue;
            }
            if let Some(kind_filter) = edge_kind_filter {
                if self.kind_label(id) != kind_filter {
                    continue;
                }
            }
            let edge = EdgeRef {
                edge_id: i64::from(id),
                source_symbol: self.source_symbol(id),
                target_symbol: self.target_symbol(id),
                source_file: self.source_file(id),
                target_file: self.target_file(id),
                kind: self.kind(id),
                kind_label: self.kind_label(id),
                confidence: self.confidence(id),
                resolution: self.resolution_label(id),
            };
            if let ControlFlow::Break(()) = f(edge)? {
                return Ok(());
            }
        }
        Ok(())
    }

    fn traverse_bfs(
        &self,
        start_nodes: &[String],
        reverse: bool,
        min_confidence: f32,
        limits: TraversalLimits,
        _cancel: &Cancel,
    ) -> anyhow::Result<TraversalResult> {
        let direction = self.directed(reverse, min_confidence);
        Ok(traverse_graph_indexed(start_nodes, &direction, limits))
    }

    fn materialize_traversed_edges(
        &self,
        traversal: &TraversalResult,
        _reverse: bool,
        min_confidence: f32,
        cancel: &Cancel,
    ) -> anyhow::Result<Vec<ResolvedEdge>> {
        indexed_traversed_edges(self, traversal, min_confidence, cancel)
    }

    fn hydrate_reference_edges(
        &self,
        target: &str,
        reverse: bool,
        min_confidence: f32,
        cancel: &Cancel,
    ) -> anyhow::Result<Vec<StoredEdge>> {
        let mut edges = Vec::new();
        let exact_ids = if reverse {
            self.into_target_symbol(target)
        } else {
            self.from_source_symbol(target)
        };
        if !exact_ids.is_empty() {
            for &id in exact_ids {
                cancel.check_every(edges.len())?;
                if self.kind(id) == EdgeKind::References && self.admits(id, min_confidence) {
                    edges.push(self.stored_edge(id));
                }
            }
        } else {
            for (sym, ids) in self.symbols(reverse) {
                if !crate::access::symbol_matches_target(sym, target) {
                    continue;
                }
                for &id in ids {
                    cancel.check_every(edges.len())?;
                    if self.kind(id) == EdgeKind::References && self.admits(id, min_confidence) {
                        edges.push(self.stored_edge(id));
                    }
                }
            }
        }
        Ok(edges)
    }
}

struct CachedEdge {
    edge_id: i64,
    edge: StoredEdge,
    kind: EdgeKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    symbol: String,
    reverse: bool,
    kind_filter: Option<&'static str>,
}

struct CachedAdjacency {
    fetched_min_millis: i64,
    indices: Vec<usize>,
}

#[derive(Default)]
struct FrontierCache {
    arena: Vec<CachedEdge>,
    edge_id_to_idx: HashMap<i64, usize>,
    entries: HashMap<CacheKey, CachedAdjacency>,
}

impl FrontierCache {
    fn intern_edge(&mut self, edge_id: i64, edge: StoredEdge) -> anyhow::Result<usize> {
        if let Some(&idx) = self.edge_id_to_idx.get(&edge_id) {
            return Ok(idx);
        }
        let kind = devmap_store::edge_kind_from_stored(&edge.edge_kind)?;
        let idx = self.arena.len();
        self.arena.push(CachedEdge {
            edge_id,
            edge,
            kind,
        });
        self.edge_id_to_idx.insert(edge_id, idx);
        Ok(idx)
    }

    fn is_covered(
        &self,
        symbol: &str,
        reverse: bool,
        kind_filter: Option<&'static str>,
        min_millis: i64,
    ) -> bool {
        // An unfiltered cache entry (`kind_filter == None`) also covers any
        // kind-filtered request at `fetched_min_millis <= min_millis`.
        if let Some(entry) = self.entries.get(&CacheKey {
            symbol: symbol.to_string(),
            reverse,
            kind_filter,
        }) {
            if entry.fetched_min_millis <= min_millis {
                return true;
            }
        }
        if kind_filter.is_some() {
            if let Some(entry) = self.entries.get(&CacheKey {
                symbol: symbol.to_string(),
                reverse,
                kind_filter: None,
            }) {
                if entry.fetched_min_millis <= min_millis {
                    return true;
                }
            }
        }
        false
    }

    fn get_indices(
        &self,
        symbol: &str,
        reverse: bool,
        kind_filter: Option<&'static str>,
        min_millis: i64,
    ) -> Option<&[usize]> {
        if let Some(entry) = self.entries.get(&CacheKey {
            symbol: symbol.to_string(),
            reverse,
            kind_filter,
        }) {
            if entry.fetched_min_millis <= min_millis {
                return Some(&entry.indices);
            }
        }
        if kind_filter.is_some() {
            if let Some(entry) = self.entries.get(&CacheKey {
                symbol: symbol.to_string(),
                reverse,
                kind_filter: None,
            }) {
                if entry.fetched_min_millis <= min_millis {
                    return Some(&entry.indices);
                }
            }
        }
        None
    }
}

/// Lazy SQLite-backed [`EdgeView`] wrapping `&Store` with a per-query memoized
/// frontier cache over `Store::numbered_edges_for_symbols_in_generation`.
pub(crate) struct IndexedEdgeView<'a> {
    store: &'a Store,
    generation: u32,
    analysis: Option<AnalysisDisclosure>,
    paths: RefCell<Option<Vec<(i64, String)>>>,
    cache: RefCell<FrontierCache>,
}

impl<'a> IndexedEdgeView<'a> {
    pub(crate) fn new(
        store: &'a Store,
        generation: u32,
        analysis: Option<AnalysisDisclosure>,
    ) -> Self {
        Self {
            store,
            generation,
            analysis,
            paths: RefCell::new(None),
            cache: RefCell::new(FrontierCache::default()),
        }
    }

    fn ensure_paths(&self) -> anyhow::Result<()> {
        if self.paths.borrow().is_none() {
            let loaded = self.store.all_paths()?;
            *self.paths.borrow_mut() = Some(loaded);
        }
        Ok(())
    }

    fn starts_inner(
        &self,
        target: &str,
        reverse: bool,
        min_confidence: f32,
        cancel: &Cancel,
    ) -> anyhow::Result<(Vec<(String, String)>, bool)> {
        cancel.check()?;
        self.ensure_paths()?;
        let paths_guard = self.paths.borrow();
        let paths = paths_guard.as_deref().unwrap_or(&[]);

        let side = if reverse {
            SymbolEdgeSide::Inbound
        } else {
            SymbolEdgeSide::Outbound
        };
        let query = crate::query_match::classify(target);
        let mut matched_edges: Vec<StoredEdge> = Vec::new();
        let mut symbol_fallback = false;

        match query {
            crate::query_match::StartQuery::Nothing => {}
            crate::query_match::StartQuery::Qualified { symbol, .. } => {
                let trimmed = target.trim();
                let mut matched_by_file_or_module = false;

                let mut prefixes: Vec<&str> = Vec::new();
                let bytes = trimmed.as_bytes();
                let mut i = 0;
                while i + 1 < bytes.len() {
                    if bytes[i] == b':' && bytes[i + 1] == b':' {
                        let prefix = &trimmed[..i];
                        let suffix = &trimmed[i + 2..];
                        if !prefix.is_empty() && !suffix.is_empty() {
                            prefixes.push(prefix);
                        }
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                let file_ids: Vec<i64> = paths
                    .iter()
                    .filter(|(_, p)| {
                        prefixes.iter().any(|prefix| {
                            crate::query_match::path_matches(p, prefix)
                                || crate::query_match::module_path_matches(p, prefix)
                        })
                    })
                    .map(|(id, _)| *id)
                    .collect();

                if !file_ids.is_empty() {
                    let edges = self.store.edges_for_file_ids_in_generation(
                        self.generation,
                        &file_ids,
                        side,
                        min_confidence,
                    )?;
                    for edge in edges {
                        let (cand_sym, cand_file) = if reverse {
                            (edge.target_symbol.as_str(), edge.target_file.as_str())
                        } else {
                            (edge.source_symbol.as_str(), edge.source_file.as_str())
                        };
                        if !crate::query_match::symbol_matches(cand_sym, symbol) {
                            continue;
                        }
                        if crate::query_match::qualified_file_or_module_matches(
                            trimmed, cand_sym, cand_file,
                        ) {
                            matched_by_file_or_module = true;
                            matched_edges.push(edge);
                        } else if crate::query_match::scoped_symbol_matches(cand_sym, trimmed) {
                            matched_edges.push(edge);
                        }
                    }
                }

                // `scoped_symbol_matches` can only match queries without `/` or `\`.
                if !trimmed.contains(['/', '\\']) {
                    let sym_matches = self.store.symbol_texts_matching(|cand| {
                        crate::query_match::symbol_matches(cand, symbol)
                            && crate::query_match::scoped_symbol_matches(cand, trimmed)
                    })?;
                    if !sym_matches.is_empty() {
                        let sym_ids: Vec<i64> = sym_matches.iter().map(|(id, _)| *id).collect();
                        let extra = self.store.edges_for_symbol_ids_in_generation(
                            self.generation,
                            &sym_ids,
                            side,
                            min_confidence,
                            None,
                        )?;
                        let file_id_set: HashSet<&str> = paths
                            .iter()
                            .filter(|(id, _)| file_ids.contains(id))
                            .map(|(_, p)| p.as_str())
                            .collect();
                        for edge in extra {
                            let cand_file = if reverse {
                                edge.target_file.as_str()
                            } else {
                                edge.source_file.as_str()
                            };
                            if !file_id_set.contains(cand_file) {
                                matched_edges.push(edge);
                            }
                        }
                    }
                }

                if !matched_edges.is_empty() && !matched_by_file_or_module {
                    symbol_fallback = true;
                }
            }
            crate::query_match::StartQuery::Path(path) => {
                let file_ids: Vec<i64> = paths
                    .iter()
                    .filter(|(_, p)| crate::query_match::path_matches(p, path))
                    .map(|(id, _)| *id)
                    .collect();
                if !file_ids.is_empty() {
                    matched_edges = self.store.edges_for_file_ids_in_generation(
                        self.generation,
                        &file_ids,
                        side,
                        min_confidence,
                    )?;
                }
                if matched_edges.is_empty() && !path.contains(['/', '\\']) {
                    let sym_matches = self.store.symbol_texts_matching(|cand| {
                        crate::query_match::symbol_matches(cand, path)
                    })?;
                    let sym_ids: Vec<i64> = sym_matches.iter().map(|(id, _)| *id).collect();
                    matched_edges = self.store.edges_for_symbol_ids_in_generation(
                        self.generation,
                        &sym_ids,
                        side,
                        min_confidence,
                        None,
                    )?;
                    symbol_fallback = true;
                }
            }
            crate::query_match::StartQuery::Symbol(name) => {
                let sym_matches = self
                    .store
                    .symbol_texts_matching(|cand| crate::query_match::symbol_matches(cand, name))?;
                let sym_ids: Vec<i64> = sym_matches.iter().map(|(id, _)| *id).collect();
                matched_edges = self.store.edges_for_symbol_ids_in_generation(
                    self.generation,
                    &sym_ids,
                    side,
                    min_confidence,
                    None,
                )?;
                if matched_edges.is_empty() {
                    let comp_matches = self.store.symbol_texts_matching(|cand| {
                        crate::query_match::component_file_matches(cand, name)
                    })?;
                    let comp_ids: Vec<i64> = comp_matches.iter().map(|(id, _)| *id).collect();
                    matched_edges = self.store.edges_for_symbol_ids_in_generation(
                        self.generation,
                        &comp_ids,
                        side,
                        min_confidence,
                        None,
                    )?;
                }
            }
        }

        // Canonical `edge_read_order` sort before extracting `(symbol, file)`.
        matched_edges.sort_by(StoredEdge::read_order);
        let starts: Vec<(String, String)> = matched_edges
            .into_iter()
            .map(|edge| {
                if reverse {
                    (edge.target_symbol, edge.target_file)
                } else {
                    (edge.source_symbol, edge.source_file)
                }
            })
            .collect();

        let check_ambiguity =
            symbol_fallback || matches!(query, crate::query_match::StartQuery::Symbol(_));
        Ok((starts, check_ambiguity))
    }
}

impl EdgeView for IndexedEdgeView<'_> {
    #[inline]
    fn generation(&self) -> Option<u32> {
        Some(self.generation)
    }

    #[inline]
    fn analysis(&self) -> Option<&AnalysisDisclosure> {
        self.analysis.as_ref()
    }

    #[inline]
    fn is_lazy(&self) -> bool {
        true
    }

    fn resolve_starts(
        &self,
        target: &str,
        reverse: bool,
        min_confidence: f32,
        cancel: &Cancel,
    ) -> anyhow::Result<Vec<(String, String)>> {
        let (starts, check_ambiguity) =
            self.starts_inner(target, reverse, min_confidence, cancel)?;
        if check_ambiguity {
            refuse_ambiguous(target, &starts)?;
        }
        Ok(starts)
    }

    fn resolve_starts_batch(
        &self,
        targets: &[&str],
        reverse: bool,
        min_confidence: f32,
        cancel: &Cancel,
    ) -> anyhow::Result<Vec<Vec<(String, String)>>> {
        let mut out = Vec::with_capacity(targets.len());
        for &target in targets {
            cancel.check()?;
            out.push(self.resolve_starts(target, reverse, min_confidence, cancel)?);
        }
        Ok(out)
    }

    fn refuse_ambiguous_endpoint(
        &self,
        target: &str,
        min_confidence: f32,
        cancel: &Cancel,
    ) -> anyhow::Result<()> {
        let (mut starts, check_out) = self.starts_inner(target, false, min_confidence, cancel)?;
        let (in_starts, check_in) = self.starts_inner(target, true, min_confidence, cancel)?;
        if check_out || check_in {
            starts.extend(in_starts);
            refuse_ambiguous(target, &starts)?;
        }
        Ok(())
    }

    fn has_component_stem_collision(&self, target: &str) -> anyhow::Result<bool> {
        let crate::query_match::StartQuery::Symbol(name) = crate::query_match::classify(target)
        else {
            return Ok(false);
        };
        self.ensure_paths()?;
        let paths_guard = self.paths.borrow();
        let paths = paths_guard.as_deref().unwrap_or(&[]);
        Ok(paths.iter().any(|(_, p)| {
            crate::query_match::component_stem(p)
                .is_some_and(|stem| stem.eq_ignore_ascii_case(name))
        }))
    }

    fn prefetch_frontier(
        &self,
        symbols: &[&str],
        side: SymbolEdgeSide,
        min_confidence: f32,
        edge_kind_filter: Option<&'static str>,
        cancel: &Cancel,
    ) -> anyhow::Result<()> {
        if symbols.is_empty() {
            return Ok(());
        }
        cancel.check()?;
        let min_millis = confidence_millis(min_confidence);
        let need_out = matches!(side, SymbolEdgeSide::Outbound | SymbolEdgeSide::Either);
        let need_in = matches!(side, SymbolEdgeSide::Inbound | SymbolEdgeSide::Either);

        let mut missing: Vec<&str> = Vec::new();
        let mut missing_set: HashSet<&str> = HashSet::new();
        {
            let cache = self.cache.borrow();
            for &sym in symbols {
                if !missing_set.contains(sym) {
                    let out_ok =
                        !need_out || cache.is_covered(sym, false, edge_kind_filter, min_millis);
                    let in_ok =
                        !need_in || cache.is_covered(sym, true, edge_kind_filter, min_millis);
                    if !out_ok || !in_ok {
                        missing.push(sym);
                        missing_set.insert(sym);
                    }
                }
            }
        }
        if missing.is_empty() {
            return Ok(());
        }

        let batch = self.store.numbered_edges_for_symbols_in_generation(
            self.generation,
            &missing,
            side,
            min_confidence,
            edge_kind_filter,
        )?;

        let mut cache = self.cache.borrow_mut();
        let mut out_buckets: HashMap<&str, Vec<usize>> = if need_out {
            missing.iter().map(|&s| (s, Vec::new())).collect()
        } else {
            HashMap::new()
        };
        let mut in_buckets: HashMap<&str, Vec<usize>> = if need_in {
            missing.iter().map(|&s| (s, Vec::new())).collect()
        } else {
            HashMap::new()
        };
        let mut seen_out: HashSet<(String, i64)> = HashSet::new();
        let mut seen_in: HashSet<(String, i64)> = HashSet::new();

        for (edge_id, edge) in batch {
            let src = edge.source_symbol.clone();
            let dst = edge.target_symbol.clone();
            let idx = cache.intern_edge(edge_id, edge)?;
            if need_out {
                if let Some(bucket) = out_buckets.get_mut(src.as_str()) {
                    if seen_out.insert((src, edge_id)) {
                        bucket.push(idx);
                    }
                }
            }
            if need_in {
                if let Some(bucket) = in_buckets.get_mut(dst.as_str()) {
                    if seen_in.insert((dst, edge_id)) {
                        bucket.push(idx);
                    }
                }
            }
        }

        if need_out {
            for (sym, indices) in out_buckets {
                cache.entries.insert(
                    CacheKey {
                        symbol: sym.to_string(),
                        reverse: false,
                        kind_filter: edge_kind_filter,
                    },
                    CachedAdjacency {
                        fetched_min_millis: min_millis,
                        indices,
                    },
                );
            }
        }
        if need_in {
            for (sym, indices) in in_buckets {
                cache.entries.insert(
                    CacheKey {
                        symbol: sym.to_string(),
                        reverse: true,
                        kind_filter: edge_kind_filter,
                    },
                    CachedAdjacency {
                        fetched_min_millis: min_millis,
                        indices,
                    },
                );
            }
        }
        Ok(())
    }

    fn for_each_edge<F>(
        &self,
        symbol: &str,
        reverse: bool,
        min_confidence: f32,
        edge_kind_filter: Option<&'static str>,
        cancel: &Cancel,
        mut f: F,
    ) -> anyhow::Result<()>
    where
        F: FnMut(EdgeRef<'_>) -> anyhow::Result<ControlFlow<()>>,
    {
        let min_millis = confidence_millis(min_confidence);
        let covered = self
            .cache
            .borrow()
            .is_covered(symbol, reverse, edge_kind_filter, min_millis);
        if !covered {
            let side = if reverse {
                SymbolEdgeSide::Inbound
            } else {
                SymbolEdgeSide::Outbound
            };
            self.prefetch_frontier(&[symbol], side, min_confidence, edge_kind_filter, cancel)?;
        }
        let cache = self.cache.borrow();
        let Some(indices) = cache.get_indices(symbol, reverse, edge_kind_filter, min_millis) else {
            return Ok(());
        };
        for &idx in indices {
            let entry = &cache.arena[idx];
            if confidence_millis(entry.edge.confidence) < min_millis {
                continue;
            }
            if let Some(kind_filter) = edge_kind_filter {
                if entry.edge.edge_kind != kind_filter {
                    continue;
                }
            }
            let edge_ref = EdgeRef {
                edge_id: entry.edge_id,
                source_symbol: &entry.edge.source_symbol,
                target_symbol: &entry.edge.target_symbol,
                source_file: &entry.edge.source_file,
                target_file: &entry.edge.target_file,
                kind: entry.kind,
                kind_label: &entry.edge.edge_kind,
                confidence: entry.edge.confidence,
                resolution: entry.edge.resolution.as_deref(),
            };
            if let ControlFlow::Break(()) = f(edge_ref)? {
                return Ok(());
            }
        }
        Ok(())
    }

    fn traverse_bfs(
        &self,
        start_nodes: &[String],
        reverse: bool,
        min_confidence: f32,
        limits: TraversalLimits,
        cancel: &Cancel,
    ) -> anyhow::Result<TraversalResult> {
        let side = if reverse {
            SymbolEdgeSide::Inbound
        } else {
            SymbolEdgeSide::Outbound
        };
        let min_millis = confidence_millis(min_confidence);
        let mut visited: BTreeSet<String> = BTreeSet::new();
        let mut node_depths: BTreeMap<String, usize> = BTreeMap::new();
        let mut enqueued: BTreeSet<String> = BTreeSet::new();
        let mut current_level: Vec<String> = Vec::new();
        let mut traversed_edges: Vec<EdgeIdentity> = Vec::new();
        let mut max_depth_reached = 0usize;
        let mut stop = TraversalStop::default();

        for start in start_nodes {
            if enqueued.contains(start.as_str()) {
                continue;
            }
            if enqueued.len() >= limits.max_nodes {
                stop.starts_dropped += 1;
                continue;
            }
            enqueued.insert(start.clone());
            current_level.push(start.clone());
        }

        let mut sorted_neighbors: Vec<usize> = Vec::new();

        for depth in 0..=limits.max_depth {
            if current_level.is_empty() {
                break;
            }
            cancel.check()?;
            let level_refs: Vec<&str> = current_level.iter().map(String::as_str).collect();
            self.prefetch_frontier(&level_refs, side, min_confidence, None, cancel)?;

            let mut next_level: Vec<String> = Vec::new();
            let cache = self.cache.borrow();

            for curr in &current_level {
                if !visited.insert(curr.clone()) {
                    continue;
                }
                node_depths.insert(curr.clone(), depth);
                max_depth_reached = max_depth_reached.max(depth);

                let indices = cache
                    .get_indices(curr, reverse, None, min_millis)
                    .unwrap_or(&[]);
                let admits = |idx: usize| -> bool {
                    let entry = &cache.arena[idx];
                    if confidence_millis(entry.edge.confidence) < min_millis {
                        return false;
                    }
                    !reverse || !reverse_walk_skips(curr, entry.kind)
                };
                let has_admitted = indices.iter().any(|&idx| admits(idx));
                if depth >= limits.max_depth {
                    if has_admitted {
                        stop.depth_capped = true;
                    }
                    continue;
                }
                if !has_admitted {
                    continue;
                }

                sorted_neighbors.clear();
                sorted_neighbors.extend(indices.iter().copied().filter(|&idx| admits(idx)));
                sorted_neighbors.sort_by(|&a, &b| {
                    let left = &cache.arena[a];
                    let right = &cache.arena[b];
                    let priority = |kind: EdgeKind| match kind {
                        EdgeKind::Contains | EdgeKind::Defines => 0,
                        EdgeKind::Calls => 1,
                        _ => 2,
                    };
                    priority(left.kind)
                        .cmp(&priority(right.kind))
                        .then_with(|| left.edge.source_symbol.cmp(&right.edge.source_symbol))
                        .then_with(|| left.edge.target_symbol.cmp(&right.edge.target_symbol))
                        .then_with(|| left.edge.source_file.cmp(&right.edge.source_file))
                        .then_with(|| left.edge.target_file.cmp(&right.edge.target_file))
                });

                for &idx in &sorted_neighbors {
                    let entry = &cache.arena[idx];
                    let next_node = if reverse {
                        entry.edge.source_symbol.as_str()
                    } else {
                        entry.edge.target_symbol.as_str()
                    };

                    if !enqueued.contains(next_node) && enqueued.len() >= limits.max_nodes {
                        stop.node_capped = true;
                        continue;
                    }

                    if traversed_edges.len() < limits.max_nodes.saturating_sub(1) {
                        traversed_edges.push(EdgeIdentity {
                            source: entry.edge.source_symbol.clone(),
                            target: entry.edge.target_symbol.clone(),
                            edge_kind: entry.edge.edge_kind.clone(),
                            line: 0,
                            col: 0,
                        });
                    } else {
                        stop.edges_unrecorded += 1;
                    }

                    if enqueued.insert(next_node.to_string()) {
                        next_level.push(next_node.to_string());
                    }
                }
            }

            current_level = next_level;
        }

        Ok(TraversalResult {
            stop,
            visited_nodes: visited,
            node_depths,
            traversed_edges,
            max_depth_reached,
        })
    }

    fn materialize_traversed_edges(
        &self,
        traversal: &TraversalResult,
        reverse: bool,
        min_confidence: f32,
        cancel: &Cancel,
    ) -> anyhow::Result<Vec<ResolvedEdge>> {
        let min_millis = confidence_millis(min_confidence);
        let traversed: BTreeSet<(&str, &str, &str)> = traversal
            .traversed_edges
            .iter()
            .map(|edge| {
                (
                    edge.source.as_str(),
                    edge.target.as_str(),
                    edge.edge_kind.as_str(),
                )
            })
            .collect();
        // Every edge in `traversed` was already fetched under `target` (when
        // `reverse == true`) or `source` (when `reverse == false`), so reading
        // from the memoized frontier cache issues zero additional SQL queries.
        let keys: BTreeSet<&str> = traversed
            .iter()
            .map(|(source, target, _)| if reverse { *target } else { *source })
            .collect();

        let cache = self.cache.borrow();
        let mut seen_edge_ids: HashSet<i64> = HashSet::new();
        let mut matched: Vec<StoredEdge> = Vec::new();
        for (checked, &key) in keys.iter().enumerate() {
            cancel.check_every(checked)?;
            let Some(indices) = cache.get_indices(key, reverse, None, min_millis) else {
                continue;
            };
            for &idx in indices {
                let entry = &cache.arena[idx];
                if confidence_millis(entry.edge.confidence) < min_millis
                    || entry.edge.confidence < min_confidence
                {
                    continue;
                }
                if traversed.contains(&(
                    entry.edge.source_symbol.as_str(),
                    entry.edge.target_symbol.as_str(),
                    entry.edge.edge_kind.as_str(),
                )) && seen_edge_ids.insert(entry.edge_id)
                {
                    matched.push(entry.edge.clone());
                }
            }
        }
        matched.sort_by(StoredEdge::read_order);
        let mut edges = Vec::with_capacity(matched.len());
        for (checked, edge) in matched.into_iter().enumerate() {
            cancel.check_every(checked)?;
            edges.push(stored_edge_to_resolved(edge)?);
        }
        Ok(edges)
    }

    fn hydrate_reference_edges(
        &self,
        target: &str,
        reverse: bool,
        min_confidence: f32,
        cancel: &Cancel,
    ) -> anyhow::Result<Vec<StoredEdge>> {
        cancel.check()?;
        let side = if reverse {
            SymbolEdgeSide::Inbound
        } else {
            SymbolEdgeSide::Outbound
        };
        let min_millis = confidence_millis(min_confidence);
        // Check whether `target` has any edge on `side` at floor 0.0 (matching
        // `GenerationEdges::into_target_symbol(target)` / `from_source_symbol(target)`).
        let exact = self.store.edges_for_symbols_in_generation(
            self.generation,
            &[target],
            side,
            0.0,
            None,
        )?;
        if !exact.is_empty() {
            let mut edges = Vec::new();
            for edge in exact {
                cancel.check_every(edges.len())?;
                if edge.edge_kind == "References"
                    && confidence_millis(edge.confidence) >= min_millis
                {
                    edges.push(edge);
                }
            }
            return Ok(edges);
        }

        let sym_matches = self
            .store
            .symbol_texts_matching(|sym| crate::access::symbol_matches_target(sym, target))?;
        if sym_matches.is_empty() {
            return Ok(Vec::new());
        }
        let sym_ids: Vec<i64> = sym_matches.iter().map(|(id, _)| *id).collect();
        let edges = self.store.edges_for_symbol_ids_in_generation(
            self.generation,
            &sym_ids,
            side,
            min_confidence,
            Some("References"),
        )?;
        Ok(edges)
    }

    fn validate_missing_seed_names(
        &self,
        seed_names: &[&str],
        cancel: &Cancel,
    ) -> anyhow::Result<()> {
        if seed_names.is_empty() {
            return Ok(());
        }
        cancel.check()?;
        let resolved: HashSet<String> = self
            .store
            .symbol_ids_for_texts(seed_names)?
            .into_iter()
            .map(|(text, _)| text)
            .collect();
        let unnamed_files: Vec<&str> = seed_names
            .iter()
            .filter(|seed| !resolved.contains(**seed))
            .flat_map(|seed| Store::files_a_name_can_be_in(seed))
            .collect();
        if !unnamed_files.is_empty() {
            let file_ids = self.store.file_ids_for_paths(&unnamed_files)?;
            self.store.edges_for_file_ids_in_generation(
                self.generation,
                &file_ids,
                SymbolEdgeSide::Either,
                0.0,
            )?;
        }
        Ok(())
    }
}

impl<'a> StoreQueryEngine<'a> {
    /// Check whether a cold query on this engine can use indexed SQLite
    /// `edge_facts` lookups without decoding `generation_edge_snapshots`.
    pub(super) fn cold_edge_readiness(&self) -> anyhow::Result<ColdEdgeReadiness> {
        if self.stacked.is_some_and(|s| s.has_delta_changes()) {
            return Ok(ColdEdgeReadiness::Fallback);
        }
        Ok(self.store.cold_edge_readiness()?)
    }
}
