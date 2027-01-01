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

use devmap_analyze::model::AnalysisDisclosure;
use devmap_analyze::reverse_walk_skips;
use devmap_store::{ColdEdgeReadiness, GenerationEdges, StoredEdge, SymbolEdgeSide};

use super::traversal::{refuse_ambiguous, TRAVERSAL_MAX_NODES};
use super::StoreQueryEngine;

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

pub(super) struct ColdEvidenceSubgraph {
    pub index: GenerationEdges,
    pub inbound_starts: Vec<Vec<(String, String)>>,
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
        let paths = self.store.all_paths()?;
        let has_component_stem_collision = if let crate::query_match::StartQuery::Symbol(name) =
            crate::query_match::classify(target)
        {
            paths.iter().any(|(_, p)| {
                crate::query_match::component_stem(p)
                    .is_some_and(|stem| stem.eq_ignore_ascii_case(name))
            })
        } else {
            false
        };
        let starts =
            self.resolve_starts_from_store(generation, target, true, min_confidence, &paths)?;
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
                self.opposite_starts_from_store(generation, target, false, &paths)?;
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
            )?);
            outbound_starts.push(self.resolve_starts_from_store(
                generation,
                def_id,
                false,
                min_confidence,
                &paths,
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
                    self.opposite_starts_from_store(generation, def_id, false, &paths)?
                };
                let opp_in = if min_confidence == 0.0 {
                    Vec::new()
                } else {
                    self.opposite_starts_from_store(generation, def_id, true, &paths)?
                };
                if opp_out.is_empty() || opp_in.is_empty() {
                    return Ok(None);
                }
                let syms: Vec<&str> = opp_out
                    .iter()
                    .chain(opp_in.iter())
                    .map(|(s, _)| s.as_str())
                    .collect();
                extra_edges.extend(self.store.numbered_edges_for_symbols_in_generation(
                    generation,
                    &syms,
                    SymbolEdgeSide::Either,
                    0.0,
                    None,
                )?);
            } else if missing_in && min_confidence > 0.0 {
                let opp_out = self.opposite_starts_from_store(generation, def_id, false, &paths)?;
                if opp_out.is_empty() {
                    return Ok(None);
                }
                let syms: Vec<&str> = opp_out.iter().map(|(s, _)| s.as_str()).collect();
                extra_edges.extend(self.store.numbered_edges_for_symbols_in_generation(
                    generation,
                    &syms,
                    SymbolEdgeSide::Outbound,
                    0.0,
                    None,
                )?);
            } else if missing_out && min_confidence > 0.0 {
                let opp_in = self.opposite_starts_from_store(generation, def_id, true, &paths)?;
                if opp_in.is_empty() {
                    return Ok(None);
                }
                let syms: Vec<&str> = opp_in.iter().map(|(s, _)| s.as_str()).collect();
                extra_edges.extend(self.store.numbered_edges_for_symbols_in_generation(
                    generation,
                    &syms,
                    SymbolEdgeSide::Inbound,
                    0.0,
                    None,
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

    /// Resolve inbound starts for implementation `targets` and build a compact
    /// local `GenerationEdges` for a cold `ask --evidence` query:
    /// - inbound BFS up to [`super::hits::EVIDENCE_TEST_DEPTH`] for
    ///   `evidence_related_tests`, and
    /// - outbound `Calls` edges from `hit_symbols` for `crate::evidence::relate`.
    ///
    /// Returns `Ok(None)` when the inbound frontier reaches
    /// `TRAVERSAL_MAX_NODES`, signalling the caller to fall back to
    /// `generation_edges()`.
    pub(super) fn build_cold_subgraph_for_evidence(
        &self,
        generation: u32,
        analysis: Option<AnalysisDisclosure>,
        targets: &[String],
        hit_symbols: &[String],
        min_confidence: f32,
    ) -> anyhow::Result<Option<ColdEvidenceSubgraph>> {
        let mut inbound_starts = Vec::with_capacity(targets.len());
        let in_edges = if targets.is_empty() {
            Vec::new()
        } else {
            let repo_root = self.latest_repo_root()?;
            let normalized: Vec<String> = targets
                .iter()
                .map(|t| crate::path_norm::normalize_query_target(t, repo_root.as_deref()))
                .collect();
            let paths = self.store.all_paths()?;
            for norm in &normalized {
                self.cancel.check()?;
                inbound_starts.push(self.resolve_starts_from_store(
                    generation,
                    norm.trim(),
                    true,
                    min_confidence,
                    &paths,
                )?);
            }
            let in_seeds: Vec<String> = inbound_starts
                .iter()
                .flat_map(|starts| starts.iter().map(|(s, _)| s.clone()))
                .collect();
            let Some(edges) = self.expand_frontier_from_store(
                generation,
                &in_seeds,
                true,
                min_confidence,
                super::hits::EVIDENCE_TEST_DEPTH,
                false,
            )?
            else {
                return Ok(None);
            };
            edges
        };

        let mut unique_hits: Vec<&str> = hit_symbols.iter().map(String::as_str).collect();
        unique_hits.sort_unstable();
        unique_hits.dedup();
        let hit_edges = self.store.numbered_edges_for_symbols_in_generation(
            generation,
            &unique_hits,
            SymbolEdgeSide::Outbound,
            min_confidence,
            Some("Calls"),
        )?;

        let merged = merge_edges([in_edges, hit_edges, Vec::new()]);
        let index = GenerationEdges::from_stored_subgraph(generation, &merged, analysis)?;
        Ok(Some(ColdEvidenceSubgraph {
            index,
            inbound_starts,
        }))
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
    ) -> anyhow::Result<Vec<(String, String)>> {
        let (starts, check_ambiguity) =
            self.starts_from_store(generation, target, reverse, min_confidence, paths)?;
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
    ) -> anyhow::Result<Vec<(String, String)>> {
        let (starts, check_ambiguity) =
            self.starts_from_store(generation, target, reverse, 0.0, paths)?;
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
    ) -> anyhow::Result<(Vec<(String, String)>, bool)> {
        self.cancel.check()?;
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
                    let edges = self.store.edges_for_file_ids_in_generation(
                        generation,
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
                            generation,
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
                        generation,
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
                        generation,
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
                    generation,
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
                        generation,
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

    /// Expand a bounded BFS frontier from `seed_symbols` for `0..=max_depth`
    /// hops (the final iteration fetches incident edges of depth-`max_depth`
    /// nodes so `depth_capped` probes see exact neighbors).
    ///
    /// Returns `Ok(None)` if the discovered node set reaches
    /// `TRAVERSAL_MAX_NODES`, signalling the caller to fall back to
    /// `GenerationEdges` so node-cap truncation order stays 100% identical.
    fn expand_frontier_from_store(
        &self,
        generation: u32,
        seed_symbols: &[String],
        reverse: bool,
        min_confidence: f32,
        max_depth: usize,
        apply_reverse_traversal_filter: bool,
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
            let batch = self.store.numbered_edges_for_symbols_in_generation(
                generation,
                &frontier_refs,
                side,
                min_confidence,
                None,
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
