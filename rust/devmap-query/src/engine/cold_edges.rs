//! Cold uncached SQLite-backed edge neighborhood assembly for `explore`,
//! `impact`, and `ask`.
//!
//! Only for a handle that called `Store::read_edges_by_index`: one opened to answer
//! a single question. When `GenerationEdges` is not cached, the store has the additive
//! `idx_edge_facts_source_symbol` and `idx_edge_facts_target_symbol` indexes,
//! no live edge anomaly is present, and no stacked worktree delta overrides
//! edges, these helpers resolve traversal starts and expand bounded BFS
//! frontiers via indexed SQLite queries, building a compact local
//! [`GenerationEdges`] subgraph in canonical `ReadOrder`.
//!
//! Any edge case that needs whole-graph symbol scanning (such as recovery
//! suggestions for an unindexed symbol miss, or a hub reaching
//! `TRAVERSAL_MAX_NODES` where node-cap priority order could diverge) falls
//! back cleanly to `Store::generation_edges_with_id`. A refusal worded over a
//! subgraph reads the decoded edges for its close matches only.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::sync::Arc;

use devmap_analyze::model::AnalysisDisclosure;
use devmap_analyze::reverse_walk_skips;
use devmap_store::{ColdEdgeReadiness, GenerationEdges, StoredEdge, SymbolEdgeSide};

use super::traversal::{refuse_ambiguous, TRAVERSAL_MAX_NODES};
use super::StoreQueryEngine;
use crate::overlay::WorktreeOverlay;
use crate::stacked::{ResolvedDeltaEdges, ResolvedDeltaStatus};

pub(super) struct ColdImpactSubgraph {
    pub index: GenerationEdges,
    pub starts: Vec<(String, String)>,
    pub opposite_starts: Option<Vec<(String, String)>>,
    pub has_component_stem_collision: bool,
}

pub(super) struct ColdExploreSubgraph {
    pub index: GenerationEdges,
    pub inbound_starts: Vec<Vec<(String, String)>>,
    pub outbound_starts: Vec<Vec<(String, String)>>,
}

/// Active stacked overlay and its pre-resolved delta/affected edges for
/// overlay-aware cold frontier filtering and edge injection.
type ActiveDelta<'a> = (&'a WorktreeOverlay, Arc<ResolvedDeltaEdges>);

fn admits_confidence(confidence: f32, min_confidence: f32) -> bool {
    (f64::from(confidence) * 1000.0).round() as i64
        >= (f64::from(min_confidence) * 1000.0).round() as i64
}

impl<'a> StoreQueryEngine<'a> {
    /// Check whether a cold query on this engine can use indexed SQLite
    /// `edge_facts` lookups without decoding `generation_edge_snapshots`.
    ///
    /// On a dirty stacked worktree, returns `Indexed` when the base store has
    /// the edge symbol indexes and bounded delta resolution succeeded (falling
    /// back to `Fallback` on `go.mod` changes, >=50% corpus affected, or when
    /// the base store lacks indexes).
    pub(super) fn cold_edge_readiness(&self) -> anyhow::Result<ColdEdgeReadiness> {
        if let Some(stacked) = self.stacked.filter(|s| s.has_delta_changes()) {
            if let Some((generation, merged)) = stacked.cached_merged_edges()? {
                return Ok(ColdEdgeReadiness::Cached(generation, merged));
            }
            return match self.store.cold_edge_readiness()? {
                ColdEdgeReadiness::NoGeneration => Ok(ColdEdgeReadiness::NoGeneration),
                ColdEdgeReadiness::Indexed {
                    generation,
                    analysis,
                } => match stacked.resolved_delta_edges(generation, &self.cancel)? {
                    ResolvedDeltaStatus::Bounded(_) => Ok(ColdEdgeReadiness::Indexed {
                        generation,
                        analysis,
                    }),
                    ResolvedDeltaStatus::FullFallback => Ok(ColdEdgeReadiness::Fallback),
                },
                // Do not hand out the base store's unmerged cached edges on a
                // dirty stacked lane: fall back to `StackedStore::generation_edges_with_id`.
                ColdEdgeReadiness::Cached(_, _) | ColdEdgeReadiness::Fallback => {
                    Ok(ColdEdgeReadiness::Fallback)
                }
            };
        }
        Ok(self.store.cold_edge_readiness()?)
    }

    fn active_delta_overlay(&self, generation: u32) -> anyhow::Result<Option<ActiveDelta<'a>>> {
        let Some(stacked) = self.stacked.filter(|s| s.has_delta_changes()) else {
            return Ok(None);
        };
        match stacked.resolved_delta_edges(generation, &self.cancel)? {
            ResolvedDeltaStatus::Bounded(resolved) => Ok(Some((stacked.overlay(), resolved))),
            ResolvedDeltaStatus::FullFallback => Ok(None),
        }
    }

    /// Resolve traversal starts and build a compact local `GenerationEdges`
    /// for a cold `impact_layered_with_cursor` query.
    ///
    /// Returns `Ok(None)` when the caller should fall back to
    /// `generation_edges_with_id` (e.g. unindexed symbol needing recovery
    /// suggestions, or frontier hitting `TRAVERSAL_MAX_NODES`).
    pub(super) fn build_cold_subgraph_for_impact(
        &self,
        generation: u32,
        analysis: Option<AnalysisDisclosure>,
        target: &str,
        min_confidence: f32,
        max_depth: usize,
    ) -> anyhow::Result<Option<ColdImpactSubgraph>> {
        let delta = self.active_delta_overlay(generation)?;
        if self.stacked.is_some_and(|s| s.has_delta_changes()) && delta.is_none() {
            return Ok(None);
        }
        let paths = self.store.all_paths()?;
        let has_component_stem_collision = if let crate::query_match::StartQuery::Symbol(name) =
            crate::query_match::classify(target)
        {
            let base_collision = paths.iter().any(|(_, p)| {
                if let Some((overlay, _)) = delta.as_ref() {
                    if overlay.is_file_tombstoned(Path::new(p)) {
                        return false;
                    }
                }
                crate::query_match::component_stem(p)
                    .is_some_and(|stem| stem.eq_ignore_ascii_case(name))
            });
            let delta_collision = delta.as_ref().is_some_and(|(overlay, _)| {
                overlay.added_extractions.keys().any(|p| {
                    crate::query_match::component_stem(p)
                        .is_some_and(|stem| stem.eq_ignore_ascii_case(name))
                })
            });
            base_collision || delta_collision
        } else {
            false
        };
        let starts = self.resolve_starts_from_store(
            generation,
            target,
            true,
            min_confidence,
            &paths,
            delta.as_ref(),
        )?;
        if starts.is_empty() {
            // Check whether `target` is an indexed leaf (has outbound edges at
            // floor 0.0). If not, fall back to full `GenerationEdges` so
            // `suggest_symbols_from_edges` produces identical recovery hints.
            let is_symbol = !matches!(
                crate::query_match::classify(target),
                crate::query_match::StartQuery::Path(_) | crate::query_match::StartQuery::Nothing
            );
            if !is_symbol {
                return Ok(None);
            }
            let opposite_starts =
                self.opposite_starts_from_store(generation, target, false, &paths, delta.as_ref())?;
            if opposite_starts.is_empty() {
                return Ok(None);
            }
            let index = GenerationEdges::from_stored_subgraph(generation, &[], analysis)?;
            return Ok(Some(ColdImpactSubgraph {
                index,
                starts,
                opposite_starts: Some(opposite_starts),
                has_component_stem_collision,
            }));
        }

        let seed_symbols: Vec<String> = starts.iter().map(|(s, _)| s.clone()).collect();
        let Some(edges) = self.expand_frontier_from_store(
            generation,
            &seed_symbols,
            true,
            min_confidence,
            max_depth,
            true,
            delta.as_ref(),
        )?
        else {
            return Ok(None);
        };
        let index = GenerationEdges::from_stored_subgraph(
            generation,
            &merge_edges([edges, Vec::new(), Vec::new()]),
            analysis,
        )?;
        Ok(Some(ColdImpactSubgraph {
            index,
            starts,
            opposite_starts: None,
            has_component_stem_collision,
        }))
    }

    /// Resolve inbound/outbound starts and build a compact local
    /// `GenerationEdges` for a cold `explore` query.
    ///
    /// Returns `Ok(None)` when the caller should fall back to
    /// `generation_edges` (e.g. an isolated definition needing recovery
    /// suggestions, or a hub reaching `TRAVERSAL_MAX_NODES`).
    pub(super) fn build_cold_subgraph_for_explore(
        &self,
        generation: u32,
        analysis: Option<AnalysisDisclosure>,
        def_ids: &[&str],
        min_confidence: f32,
        max_depth: usize,
    ) -> anyhow::Result<Option<ColdExploreSubgraph>> {
        if def_ids.is_empty() {
            let index = GenerationEdges::from_stored_subgraph(generation, &[], analysis)?;
            return Ok(Some(ColdExploreSubgraph {
                index,
                inbound_starts: Vec::new(),
                outbound_starts: Vec::new(),
            }));
        }

        let delta = self.active_delta_overlay(generation)?;
        if self.stacked.is_some_and(|s| s.has_delta_changes()) && delta.is_none() {
            return Ok(None);
        }

        let paths = self.store.all_paths()?;
        let mut inbound_starts = Vec::with_capacity(def_ids.len());
        let mut outbound_starts = Vec::with_capacity(def_ids.len());
        for &def_id in def_ids {
            self.cancel.check()?;
            inbound_starts.push(self.resolve_starts_from_store(
                generation,
                def_id,
                true,
                min_confidence,
                &paths,
                delta.as_ref(),
            )?);
            outbound_starts.push(self.resolve_starts_from_store(
                generation,
                def_id,
                false,
                min_confidence,
                &paths,
                delta.as_ref(),
            )?);
        }

        // If any definition has no edges on one side, `traverse_walked_inner`
        // checks the opposite side at floor 0.0 to distinguish a leaf from an
        // unindexed symbol (which calls `suggest_symbols_from_edges`).
        let mut extra_edges: Vec<(i64, StoredEdge)> = Vec::new();
        for (i, &def_id) in def_ids.iter().enumerate() {
            let missing_in = inbound_starts[i].is_empty();
            let missing_out = outbound_starts[i].is_empty();
            if missing_in && missing_out {
                // Check floor 0.0 on both sides to see if this definition has
                // any edges at all; if completely isolated, fall back so
                // `suggest_symbols_from_edges` produces identical hints.
                let opp_out = if min_confidence == 0.0 {
                    Vec::new()
                } else {
                    self.opposite_starts_from_store(
                        generation,
                        def_id,
                        false,
                        &paths,
                        delta.as_ref(),
                    )?
                };
                let opp_in = if min_confidence == 0.0 {
                    Vec::new()
                } else {
                    self.opposite_starts_from_store(
                        generation,
                        def_id,
                        true,
                        &paths,
                        delta.as_ref(),
                    )?
                };
                if opp_out.is_empty() || opp_in.is_empty() {
                    return Ok(None);
                }
                let syms: Vec<&str> = opp_out
                    .iter()
                    .chain(opp_in.iter())
                    .map(|(s, _)| s.as_str())
                    .collect();
                extra_edges.extend(self.numbered_edges_with_overlay(
                    generation,
                    &syms,
                    SymbolEdgeSide::Either,
                    0.0,
                    None,
                    delta.as_ref(),
                )?);
            } else if missing_in && min_confidence > 0.0 {
                let opp_out = self.opposite_starts_from_store(
                    generation,
                    def_id,
                    false,
                    &paths,
                    delta.as_ref(),
                )?;
                if opp_out.is_empty() {
                    return Ok(None);
                }
                let syms: Vec<&str> = opp_out.iter().map(|(s, _)| s.as_str()).collect();
                extra_edges.extend(self.numbered_edges_with_overlay(
                    generation,
                    &syms,
                    SymbolEdgeSide::Outbound,
                    0.0,
                    None,
                    delta.as_ref(),
                )?);
            } else if missing_out && min_confidence > 0.0 {
                let opp_in = self.opposite_starts_from_store(
                    generation,
                    def_id,
                    true,
                    &paths,
                    delta.as_ref(),
                )?;
                if opp_in.is_empty() {
                    return Ok(None);
                }
                let syms: Vec<&str> = opp_in.iter().map(|(s, _)| s.as_str()).collect();
                extra_edges.extend(self.numbered_edges_with_overlay(
                    generation,
                    &syms,
                    SymbolEdgeSide::Inbound,
                    0.0,
                    None,
                    delta.as_ref(),
                )?);
            }
        }

        // Inbound BFS for `blast_walk_with_summary` (unfiltered, up to
        // `max_depth.max(1)` + probe hop) also covers 1-hop `callers`.
        let in_seeds: Vec<String> = inbound_starts
            .iter()
            .flat_map(|starts| starts.iter().map(|(s, _)| s.clone()))
            .collect();
        let Some(in_edges) = self.expand_frontier_from_store(
            generation,
            &in_seeds,
            true,
            min_confidence,
            max_depth.max(1),
            false,
            delta.as_ref(),
        )?
        else {
            return Ok(None);
        };

        // Outbound BFS for 1-hop `callees` + depth-1 probe hop.
        let out_seeds: Vec<String> = outbound_starts
            .iter()
            .flat_map(|starts| starts.iter().map(|(s, _)| s.clone()))
            .collect();
        let Some(out_edges) = self.expand_frontier_from_store(
            generation,
            &out_seeds,
            false,
            min_confidence,
            1,
            false,
            delta.as_ref(),
        )?
        else {
            return Ok(None);
        };

        let merged = merge_edges([in_edges, out_edges, extra_edges]);
        let index = GenerationEdges::from_stored_subgraph(generation, &merged, analysis)?;
        Ok(Some(ColdExploreSubgraph {
            index,
            inbound_starts,
            outbound_starts,
        }))
    }

    /// Build a compact local `GenerationEdges` containing the bounded `Calls`
    /// neighborhood around `seed_names` for a cold dirty `ask` query, avoiding
    /// `generation_edge_snapshots` decoding while preserving exact PPR parity.
    pub(super) fn build_cold_call_subgraph_for_ask(
        &self,
        generation: u32,
        analysis: Option<AnalysisDisclosure>,
        seed_names: &[String],
        min_confidence: f32,
    ) -> anyhow::Result<Option<GenerationEdges>> {
        let Some(delta) = self.active_delta_overlay(generation)? else {
            return Ok(None);
        };
        let mut visited: BTreeSet<String> = seed_names.iter().cloned().collect();
        if visited.is_empty() {
            return Ok(Some(GenerationEdges::from_stored_subgraph(
                generation,
                &[],
                analysis,
            )?));
        }
        let mut frontier: Vec<String> = visited.iter().cloned().collect();
        let mut collected: Vec<(i64, StoredEdge)> = Vec::new();

        for depth in 0..crate::ask::ASK_NEIGHBORHOOD_MAX_DEPTH {
            self.cancel.check()?;
            if frontier.is_empty() {
                break;
            }
            let frontier_refs: Vec<&str> = frontier.iter().map(String::as_str).collect();
            // Depth 0 uses floor 0.0 so `call_neighborhood_weighted_adjacency`
            // sees exact `any_call_touched_seed` vs `admitted_call_touched_seed`.
            let hop_floor = if depth == 0 { 0.0 } else { min_confidence };
            let batch = self.numbered_edges_with_overlay(
                generation,
                &frontier_refs,
                SymbolEdgeSide::Either,
                hop_floor,
                Some("Calls"),
                Some(&delta),
            )?;
            let mut next_frontier: BTreeSet<String> = BTreeSet::new();
            for (_, edge) in &batch {
                if depth + 1 < crate::ask::ASK_NEIGHBORHOOD_MAX_DEPTH
                    && admits_confidence(edge.confidence, min_confidence)
                {
                    for sym in [&edge.source_symbol, &edge.target_symbol] {
                        if !visited.contains(sym) {
                            next_frontier.insert(sym.clone());
                            if visited.len() + next_frontier.len() >= TRAVERSAL_MAX_NODES {
                                return Ok(None);
                            }
                        }
                    }
                }
            }
            collected.extend(batch);
            visited.extend(next_frontier.iter().cloned());
            frontier = next_frontier.into_iter().collect();
        }

        let merged = merge_edges([collected, Vec::new(), Vec::new()]);
        Ok(Some(GenerationEdges::from_stored_subgraph(
            generation, &merged, analysis,
        )?))
    }

    /// Query numbered edges for `symbols` from `base.sqlite`, mask base edges
    /// overridden by `delta`, and inject matching pre-resolved delta/affected
    /// edges with negative synthetic IDs (`-1 - idx`) so `merge_edges`
    /// deduplicates across hops cleanly.
    fn numbered_edges_with_overlay(
        &self,
        generation: u32,
        symbols: &[&str],
        side: SymbolEdgeSide,
        min_confidence: f32,
        edge_kind_filter: Option<&str>,
        delta: Option<&ActiveDelta<'_>>,
    ) -> anyhow::Result<Vec<(i64, StoredEdge)>> {
        let mut batch = self.store.numbered_edges_for_symbols_in_generation(
            generation,
            symbols,
            side,
            min_confidence,
            edge_kind_filter,
        )?;
        let Some((overlay, resolved)) = delta else {
            return Ok(batch);
        };
        batch.retain(|(_, edge)| !resolved.is_stored_base_edge_masked(overlay, edge));

        let mut injected_indices: HashSet<usize> = HashSet::new();
        for &sym in symbols {
            let mut push_map = |map: &std::collections::HashMap<String, Vec<usize>>| {
                if let Some(indices) = map.get(sym) {
                    for &idx in indices {
                        if !injected_indices.insert(idx) {
                            continue;
                        }
                        let edge = &resolved.edges[idx];
                        if let Some(kind) = edge_kind_filter {
                            if edge.edge_kind != kind {
                                continue;
                            }
                        }
                        if admits_confidence(edge.confidence, min_confidence) {
                            batch.push((-1 - idx as i64, edge.clone()));
                        }
                    }
                }
            };
            match side {
                SymbolEdgeSide::Inbound => push_map(&resolved.by_target_symbol),
                SymbolEdgeSide::Outbound => push_map(&resolved.by_source_symbol),
                SymbolEdgeSide::Either => {
                    push_map(&resolved.by_source_symbol);
                    push_map(&resolved.by_target_symbol);
                }
            }
        }
        Ok(batch)
    }

    /// Resolve traversal starts for `target` directly against SQLite using
    /// exact `query_match` rules and bare-name ambiguity refusal.
    fn resolve_starts_from_store(
        &self,
        generation: u32,
        target: &str,
        reverse: bool,
        min_confidence: f32,
        paths: &[(i64, String)],
        delta: Option<&ActiveDelta<'_>>,
    ) -> anyhow::Result<Vec<(String, String)>> {
        let (starts, check_ambiguity) =
            self.starts_from_store(generation, target, reverse, min_confidence, paths, delta)?;
        if check_ambiguity {
            refuse_ambiguous(target, &starts)?;
        }
        Ok(starts)
    }

    /// The starts on the other side of a target that has none on the side asked
    /// about, at any confidence. Empty when the name is ambiguous there: the
    /// caller then reads the decoded edges, which word that refusal. A store
    /// error or a cancelled query is returned, not taken for "none".
    fn opposite_starts_from_store(
        &self,
        generation: u32,
        target: &str,
        reverse: bool,
        paths: &[(i64, String)],
        delta: Option<&ActiveDelta<'_>>,
    ) -> anyhow::Result<Vec<(String, String)>> {
        let (starts, check_ambiguity) =
            self.starts_from_store(generation, target, reverse, 0.0, paths, delta)?;
        if check_ambiguity && refuse_ambiguous(target, &starts).is_err() {
            return Ok(Vec::new());
        }
        Ok(starts)
    }

    /// Every start `target` names, and whether several must be refused.
    fn starts_from_store(
        &self,
        generation: u32,
        target: &str,
        reverse: bool,
        min_confidence: f32,
        paths: &[(i64, String)],
        delta: Option<&ActiveDelta<'_>>,
    ) -> anyhow::Result<(Vec<(String, String)>, bool)> {
        self.cancel.check()?;
        let side = if reverse {
            SymbolEdgeSide::Inbound
        } else {
            SymbolEdgeSide::Outbound
        };
        let filter_base = |edges: &mut Vec<StoredEdge>| {
            if let Some((overlay, resolved)) = delta {
                edges.retain(|e| !resolved.is_stored_base_edge_masked(overlay, e));
            }
        };
        fn edge_cand(edge: &StoredEdge, reverse: bool) -> (&str, &str) {
            if reverse {
                (edge.target_symbol.as_str(), edge.target_file.as_str())
            } else {
                (edge.source_symbol.as_str(), edge.source_file.as_str())
            }
        }
        let query = crate::query_match::classify(target);
        let mut matched_edges: Vec<StoredEdge> = Vec::new();
        let mut symbol_fallback = false;

        match query {
            crate::query_match::StartQuery::Nothing => {}
            crate::query_match::StartQuery::Qualified { symbol, .. } => {
                let trimmed = target.trim();
                let mut matched_by_file_or_module = false;

                // Collect all file IDs whose path matches any `::` prefix of
                // `trimmed` by path or module path.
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
                    let mut edges = self.store.edges_for_file_ids_in_generation(
                        generation,
                        &file_ids,
                        side,
                        min_confidence,
                    )?;
                    filter_base(&mut edges);
                    for edge in edges {
                        let (cand_sym, cand_file) = edge_cand(&edge, reverse);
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
                        let mut extra = self.store.edges_for_symbol_ids_in_generation(
                            generation,
                            &sym_ids,
                            side,
                            min_confidence,
                            None,
                        )?;
                        filter_base(&mut extra);
                        let file_id_set: HashSet<&str> = paths
                            .iter()
                            .filter(|(id, _)| file_ids.contains(id))
                            .map(|(_, p)| p.as_str())
                            .collect();
                        for edge in extra {
                            let (_, cand_file) = edge_cand(&edge, reverse);
                            if !file_id_set.contains(cand_file) {
                                matched_edges.push(edge);
                            }
                        }
                    }
                }

                if let Some((_, resolved)) = delta {
                    for edge in &resolved.edges {
                        if !admits_confidence(edge.confidence, min_confidence) {
                            continue;
                        }
                        let (cand_sym, cand_file) = edge_cand(edge, reverse);
                        if !crate::query_match::symbol_matches(cand_sym, symbol) {
                            continue;
                        }
                        if crate::query_match::qualified_file_or_module_matches(
                            trimmed, cand_sym, cand_file,
                        ) {
                            matched_by_file_or_module = true;
                            matched_edges.push(edge.clone());
                        } else if !trimmed.contains(['/', '\\'])
                            && crate::query_match::scoped_symbol_matches(cand_sym, trimmed)
                        {
                            matched_edges.push(edge.clone());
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
                        generation,
                        &file_ids,
                        side,
                        min_confidence,
                    )?;
                    filter_base(&mut matched_edges);
                }
                if let Some((_, resolved)) = delta {
                    for edge in &resolved.edges {
                        if !admits_confidence(edge.confidence, min_confidence) {
                            continue;
                        }
                        let (_, cand_file) = edge_cand(edge, reverse);
                        if crate::query_match::path_matches(cand_file, path) {
                            matched_edges.push(edge.clone());
                        }
                    }
                }
                if matched_edges.is_empty() && !path.contains(['/', '\\']) {
                    let sym_matches = self.store.symbol_texts_matching(|cand| {
                        crate::query_match::symbol_matches(cand, path)
                    })?;
                    let sym_ids: Vec<i64> = sym_matches.iter().map(|(id, _)| *id).collect();
                    matched_edges = self.store.edges_for_symbol_ids_in_generation(
                        generation,
                        &sym_ids,
                        side,
                        min_confidence,
                        None,
                    )?;
                    filter_base(&mut matched_edges);
                    if let Some((_, resolved)) = delta {
                        for edge in &resolved.edges {
                            if !admits_confidence(edge.confidence, min_confidence) {
                                continue;
                            }
                            let (cand_sym, _) = edge_cand(edge, reverse);
                            if crate::query_match::symbol_matches(cand_sym, path) {
                                matched_edges.push(edge.clone());
                            }
                        }
                    }
                    symbol_fallback = true;
                }
            }
            crate::query_match::StartQuery::Symbol(name) => {
                let sym_matches = self
                    .store
                    .symbol_texts_matching(|cand| crate::query_match::symbol_matches(cand, name))?;
                let sym_ids: Vec<i64> = sym_matches.iter().map(|(id, _)| *id).collect();
                matched_edges = self.store.edges_for_symbol_ids_in_generation(
                    generation,
                    &sym_ids,
                    side,
                    min_confidence,
                    None,
                )?;
                filter_base(&mut matched_edges);
                if let Some((_, resolved)) = delta {
                    for edge in &resolved.edges {
                        if !admits_confidence(edge.confidence, min_confidence) {
                            continue;
                        }
                        let (cand_sym, _) = edge_cand(edge, reverse);
                        if crate::query_match::symbol_matches(cand_sym, name) {
                            matched_edges.push(edge.clone());
                        }
                    }
                }
                if matched_edges.is_empty() {
                    let comp_matches = self.store.symbol_texts_matching(|cand| {
                        crate::query_match::component_file_matches(cand, name)
                    })?;
                    let comp_ids: Vec<i64> = comp_matches.iter().map(|(id, _)| *id).collect();
                    matched_edges = self.store.edges_for_symbol_ids_in_generation(
                        generation,
                        &comp_ids,
                        side,
                        min_confidence,
                        None,
                    )?;
                    filter_base(&mut matched_edges);
                    if let Some((_, resolved)) = delta {
                        for edge in &resolved.edges {
                            if !admits_confidence(edge.confidence, min_confidence) {
                                continue;
                            }
                            let (cand_sym, _) = edge_cand(edge, reverse);
                            if crate::query_match::component_file_matches(cand_sym, name) {
                                matched_edges.push(edge.clone());
                            }
                        }
                    }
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

    /// Expand a bounded BFS frontier from `seed_symbols` for `0..=max_depth`
    /// hops (the final iteration fetches incident edges of depth-`max_depth`
    /// nodes so `depth_capped` probes see exact neighbors).
    ///
    /// Returns `Ok(None)` if the discovered node set reaches
    /// `TRAVERSAL_MAX_NODES`, signalling the caller to fall back to
    /// `GenerationEdges` so node-cap truncation order stays 100% identical.
    #[allow(clippy::too_many_arguments)]
    fn expand_frontier_from_store(
        &self,
        generation: u32,
        seed_symbols: &[String],
        reverse: bool,
        min_confidence: f32,
        max_depth: usize,
        apply_reverse_traversal_filter: bool,
        delta: Option<&ActiveDelta<'_>>,
    ) -> anyhow::Result<Option<Vec<(i64, StoredEdge)>>> {
        let side = if reverse {
            SymbolEdgeSide::Inbound
        } else {
            SymbolEdgeSide::Outbound
        };
        let mut visited: BTreeSet<String> = seed_symbols.iter().cloned().collect();
        if visited.is_empty() {
            return Ok(Some(Vec::new()));
        }
        if visited.len() >= TRAVERSAL_MAX_NODES {
            return Ok(None);
        }

        let mut frontier: Vec<String> = visited.iter().cloned().collect();
        let mut collected: Vec<(i64, StoredEdge)> = Vec::new();

        for depth in 0..=max_depth {
            self.cancel.check()?;
            if frontier.is_empty() {
                break;
            }
            let frontier_refs: Vec<&str> = frontier.iter().map(String::as_str).collect();
            let batch = self.numbered_edges_with_overlay(
                generation,
                &frontier_refs,
                side,
                min_confidence,
                None,
                delta,
            )?;

            let mut next_frontier: BTreeSet<String> = BTreeSet::new();
            for (_, edge) in &batch {
                let follow = if depth < max_depth {
                    if apply_reverse_traversal_filter && reverse {
                        !reverse_walk_skips(
                            &edge.target_symbol,
                            devmap_store::edge_kind_from_stored(&edge.edge_kind)?,
                        )
                    } else {
                        true
                    }
                } else {
                    false
                };
                if follow {
                    let next = if reverse {
                        &edge.source_symbol
                    } else {
                        &edge.target_symbol
                    };
                    if !visited.contains(next) {
                        next_frontier.insert(next.clone());
                        if visited.len() + next_frontier.len() >= TRAVERSAL_MAX_NODES {
                            return Ok(None);
                        }
                    }
                }
            }
            // A node is in one frontier, and every edge read for it ends there,
            // so no two hops read the same edge.
            collected.extend(batch);
            if depth < max_depth {
                visited.extend(next_frontier.iter().cloned());
                frontier = next_frontier.into_iter().collect();
            } else {
                frontier.clear();
            }
        }

        Ok(Some(collected))
    }
}

/// One edge read by two of the walks is one edge; two edges that agree in every
/// column are two, as they are in the decoded snapshot.
fn merge_edges(parts: [Vec<(i64, StoredEdge)>; 3]) -> Vec<StoredEdge> {
    let mut seen: HashSet<i64> = HashSet::new();
    parts
        .into_iter()
        .flatten()
        .filter(|(edge_id, _)| seen.insert(*edge_id))
        .map(|(_, edge)| edge)
        .collect()
}

#[cfg(all(test, feature = "parse", unix))]
mod dirty_cold_subgraph_tests {
    use super::*;
    use crate::stacked::StackedStore;
    use devmap_extract::paths::{stack_lease_path, store_path};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    fn run_git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "devmap-cold-edges-{tag}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn dirty_stacked_cold_readiness_is_indexed_and_matches_full_merged_without_snapshot_decode() {
        let root = temp_dir("indexed-parity");
        let anchor = root.join("anchor");
        fs::create_dir_all(anchor.join("src")).unwrap();
        run_git(&anchor, &["init", "-b", "main"]);
        run_git(&anchor, &["config", "user.email", "t@example.com"]);
        run_git(&anchor, &["config", "user.name", "T"]);

        let files: &[(&str, &str)] = &[
            (
                "src/core.rs",
                "pub fn unique_target() -> i32 { 1 }\npub fn leaf() -> i32 { 2 }\n",
            ),
            (
                "src/base_caller.rs",
                "pub fn call_both() -> i32 { unique_target() + leaf() }\n",
            ),
            ("src/edit_me.rs", "pub fn edited() -> i32 { leaf() }\n"),
            ("src/drop_me.rs", "pub fn dropped() -> i32 { leaf() }\n"),
            ("src/p1.rs", "pub fn p1() -> i32 { 1 }\n"),
            ("src/p2.rs", "pub fn p2() -> i32 { 2 }\n"),
            ("src/p3.rs", "pub fn p3() -> i32 { 3 }\n"),
            ("src/p4.rs", "pub fn p4() -> i32 { 4 }\n"),
        ];
        let mut exts = Vec::new();
        for (rel, body) in files {
            let p = anchor.join(rel);
            fs::write(&p, body).unwrap();
            exts.push(devmap_extract::extract_file(rel, body));
        }
        run_git(&anchor, &["add", "."]);
        run_git(&anchor, &["commit", "-m", "init"]);

        let head_out = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&anchor)
            .output()
            .unwrap();
        let head_sha = String::from_utf8_lossy(&head_out.stdout).trim().to_string();

        let res = devmap_resolve::Resolver::new().resolve_all(&exts).unwrap();
        let analysis = devmap_analyze::analyze(&exts, &res);
        let anchor_canon = fs::canonicalize(&anchor).unwrap();
        let db_path = store_path(&anchor_canon);
        fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let store = devmap_store::Store::open(&db_path).unwrap();
        store.bind_repo_root(&anchor_canon).unwrap();
        store
            .save_generation_with_metadata(
                &exts,
                &res,
                &analysis,
                devmap_store::GenerationWriteOpts::default(),
                &head_sha,
            )
            .unwrap();
        drop(store);

        let lane = root.join("lane");
        run_git(
            &anchor,
            &["worktree", "add", "-b", "wt", lane.to_str().unwrap()],
        );
        crate::stacked::provision_stacked_worktree(&anchor, &lane).unwrap();
        assert!(stack_lease_path(&lane).is_file());

        // Edit 1 file (also shadowing UniqueGlobal `unique_target`), delete 2nd file.
        fs::write(
            lane.join("src/edit_me.rs"),
            "pub fn unique_target() -> i32 { 9 }\npub fn edited() -> i32 { call_both() + leaf() }\n",
        )
        .unwrap();
        fs::remove_file(lane.join("src/drop_me.rs")).unwrap();

        let mut writer = StackedStore::open(&lane).unwrap();
        writer.sync_worktree().unwrap();
        drop(writer);

        let cold = StackedStore::open(&lane).unwrap();
        cold.base_store().read_edges_by_index();
        let cold_engine = StoreQueryEngine::new(cold.base_store()).with_stacked(Some(&cold));
        assert!(
            matches!(
                cold_engine.cold_edge_readiness().unwrap(),
                ColdEdgeReadiness::Indexed { .. }
            ),
            "dirty stacked worktree with bounded delta must report ColdEdgeReadiness::Indexed"
        );

        let full = StackedStore::open(&lane).unwrap();
        full.generation_edges_with_id(&crate::cancel::Cancel::new())
            .unwrap()
            .unwrap();
        let full_engine = StoreQueryEngine::new(full.base_store()).with_stacked(Some(&full));
        assert!(
            matches!(
                full_engine.cold_edge_readiness().unwrap(),
                ColdEdgeReadiness::Cached(_, _)
            ),
            "warmed stacked worktree must report ColdEdgeReadiness::Cached"
        );

        let req = |q: &str| crate::Request {
            query: q.to_string(),
            token_budget: 4000,
            min_confidence: 0.0,
            max_depth: 4,
        };
        for target in ["leaf", "src/core.rs::unique_target"] {
            assert_eq!(
                serde_json::to_value(cold_engine.impact(req(target)).unwrap()).unwrap(),
                serde_json::to_value(full_engine.impact(req(target)).unwrap()).unwrap(),
                "cold dirty impact({target}) must match full merged graph"
            );
        }
        assert_eq!(
            serde_json::to_value(cold_engine.explore("leaf", 10, 4000, 0.0, 3).unwrap()).unwrap(),
            serde_json::to_value(full_engine.explore("leaf", 10, 4000, 0.0, 3).unwrap()).unwrap(),
        );
        assert_eq!(
            serde_json::to_value(cold_engine.ask("leaf", 4000, 0.0).unwrap()).unwrap(),
            serde_json::to_value(full_engine.ask("leaf", 4000, 0.0).unwrap()).unwrap(),
        );
        assert_eq!(
            cold.base_store().edge_snapshot_decode_calls(),
            0,
            "cold dirty impact/explore/ask must never decode generation_edge_snapshots"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
