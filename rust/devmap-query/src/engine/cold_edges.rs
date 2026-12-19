//! Cold bounded k-hop SQLite edge subgraph loaders for `explore` and `impact`.
//!
//! When `Store::edge_index` is not already warm in memory (one-shot CLI calls
//! under `--no-daemon`), these helpers materialize only the k-hop neighborhood
//! reachable from the query's seed symbols using schema v46's symbol-keyed
//! `edge_rows` indexes (`idx_edge_rows_source_symbol`,
//! `idx_edge_rows_target_symbol`) and existing file-keyed indexes
//! (`idx_edge_rows_source`, `idx_edge_rows_target`).
//!
//! The resulting local [`GenerationEdges`] carries the exact same
//! [`EdgeOrder::ReadOrder`], stored evidence tiers, [`AnalysisDisclosure`],
//! generation id, and `paths`-integrity refusal semantics as the full
//! `generation_edge_snapshots` decode, so all downstream traversal, confidence
//! filtering, budgeting, and honesty logic runs unchanged.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use devmap_extract::model::EdgeKind;
use devmap_store::{
    edge_admits, EdgeOrder, GenerationEdges, GenerationEdgesBuilder, LiveEdgeFrontierReader,
    LiveEdgeRow,
};

use super::{StoreQueryEngine, MAX_TRAVERSAL_DEPTH, TRAVERSAL_MAX_NODES};

fn is_symbol_node(id: &str) -> bool {
    id.contains("::")
        || (id.contains('.')
            && !id.contains('/')
            && !id.contains('\\')
            && !matches!(
                id.rsplit('.').next().unwrap_or(""),
                "go" | "py"
                    | "rs"
                    | "ts"
                    | "tsx"
                    | "js"
                    | "jsx"
                    | "c"
                    | "h"
                    | "cc"
                    | "cpp"
                    | "cs"
                    | "java"
                    | "kt"
                    | "swift"
                    | "rb"
                    | "php"
                    | "vue"
                    | "svelte"
            ))
}

/// Exact mirror of `traverse_graph_indexed`'s edge admission predicate.
fn traverse_admits(row: &LiveEdgeRow, curr: &str, reverse: bool, min_confidence: f32) -> bool {
    if !edge_admits(row.confidence as f32, min_confidence) {
        return false;
    }
    !reverse
        || !(matches!(row.edge_kind, EdgeKind::Contains | EdgeKind::Defines)
            || (is_symbol_node(curr)
                && matches!(row.edge_kind, EdgeKind::Imports | EdgeKind::MemberOf)))
}

fn edge_priority(kind: EdgeKind) -> u8 {
    match kind {
        EdgeKind::Contains | EdgeKind::Defines => 0,
        EdgeKind::Calls => 1,
        _ => 2,
    }
}

fn push_unique_edges(
    collected: &mut Vec<LiveEdgeRow>,
    seen_ids: &mut HashSet<i64>,
    rows: Vec<LiveEdgeRow>,
) {
    for row in rows {
        if seen_ids.insert(row.edge_id) {
            collected.push(row);
        }
    }
}

fn build_subgraph_index(
    generation: u32,
    analysis: Option<devmap_analyze::model::AnalysisDisclosure>,
    rows: &[LiveEdgeRow],
) -> anyhow::Result<GenerationEdges> {
    let mut builder = GenerationEdgesBuilder::with_capacity(rows.len());
    for row in rows {
        let sf = builder.intern_file(&row.source_file);
        let tf = builder.intern_file(&row.target_file);
        builder
            .push_ranked(
                sf,
                tf,
                &row.source_symbol,
                &row.target_symbol,
                &row.edge_kind_label,
                row.confidence,
                row.resolution.as_deref(),
            )
            .map_err(|e| anyhow::anyhow!("{e}"))?;
    }
    let index = builder
        .finish_with_stored_evidence(analysis, EdgeOrder::ReadOrder)
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .with_generation(generation);
    Ok(index)
}

fn qualified_prefixes(query: &str) -> Vec<&str> {
    let bytes = query.as_bytes();
    let mut prefixes = Vec::new();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b':' && bytes[i + 1] == b':' {
            let prefix = &query[..i];
            let suffix = &query[i + 2..];
            if !prefix.is_empty() && !suffix.is_empty() {
                prefixes.push(prefix);
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    prefixes
}

impl StoreQueryEngine<'_> {
    /// Build a bounded local [`GenerationEdges`] subgraph for cold `explore`
    /// queries without decoding `generation_edge_snapshots`.
    ///
    /// Returns `Ok(None)` when the caller should fall back to
    /// [`Self::generation_edges`] (warm cache already populated, stacked store,
    /// pre-v46 store without symbol indexes, no persisted generation, or an
    /// isolated definition requiring full-graph near-match suggestions).
    pub(super) fn cold_explore_edges(
        &self,
        def_ids: &[&str],
        min_confidence: f32,
        max_depth: usize,
    ) -> anyhow::Result<Option<Arc<GenerationEdges>>> {
        if self.stacked.is_some() || self.store.cached_generation_edges_with_id()?.is_some() {
            return Ok(None);
        }

        let maybe = self
            .store
            .with_live_edge_frontier::<Option<Arc<GenerationEdges>>, anyhow::Error>(|reader| {
                self.cancel.check()?;
                let generation = reader.generation();
                let analysis = reader.analysis_disclosure()?;
                if def_ids.is_empty() {
                    let empty = build_subgraph_index(generation, analysis, &[])?;
                    return Ok(Some(Arc::new(empty)));
                }

                // Expand `def_ids` to all live symbols that could match under
                // `indexed_traversal_starts_batch` (exact id + same-leaf
                // qualified/scoped symbols via `idx_payload_nodes_name`).
                let mut seed_syms: BTreeSet<String> = BTreeSet::new();
                let mut leaf_names: BTreeSet<&str> = BTreeSet::new();
                for &def_id in def_ids {
                    let trimmed = def_id.trim();
                    if !trimmed.is_empty() {
                        seed_syms.insert(trimmed.to_string());
                    }
                    if let crate::query_match::StartQuery::Qualified { symbol, .. } =
                        crate::query_match::classify(trimmed)
                    {
                        let leaf = symbol.rsplit('.').next().unwrap_or(symbol);
                        if !leaf.is_empty() {
                            leaf_names.insert(leaf);
                            let bare = leaf.trim_start_matches(['-', '+']);
                            if !bare.is_empty() {
                                leaf_names.insert(bare);
                            }
                        }
                    }
                }
                if !leaf_names.is_empty() {
                    let leaves: Vec<&str> = leaf_names.into_iter().collect();
                    let candidates = reader.candidate_symbols_for_names(&leaves)?;
                    for (qname, path) in candidates {
                        if def_ids.iter().any(|def_id| {
                            let trimmed = def_id.trim();
                            crate::query_match::qualified_file_or_module_matches(
                                trimmed, &qname, &path,
                            ) || crate::query_match::scoped_symbol_matches(&qname, trimmed)
                        }) {
                            seed_syms.insert(qname);
                        }
                    }
                }

                self.cancel.check()?;
                let seed_refs: Vec<&str> = seed_syms.iter().map(String::as_str).collect();
                let depth0_out = reader.fetch_edges_by_sources(&seed_refs, None)?;
                self.cancel.check()?;
                let depth0_in = reader.fetch_edges_by_targets(&seed_refs, None)?;
                self.cancel.check()?;

                // If any definition has zero edges on BOTH sides, `explore`
                // will call `suggest_symbols_from_edges` which needs full-graph
                // symbol visibility; fall back cleanly in that rare case.
                for &def_id in def_ids {
                    let has_any = depth0_out.iter().any(|e| {
                        crate::query_match::traversal_start_matches(
                            def_id,
                            &e.source_symbol,
                            &e.source_file,
                        )
                    }) || depth0_in.iter().any(|e| {
                        crate::query_match::traversal_start_matches(
                            def_id,
                            &e.target_symbol,
                            &e.target_file,
                        )
                    });
                    if !has_any {
                        return Ok(None);
                    }
                }

                let mut collected: Vec<LiveEdgeRow> =
                    Vec::with_capacity(depth0_out.len() + depth0_in.len());
                let mut seen_ids: HashSet<i64> =
                    HashSet::with_capacity(depth0_out.len() + depth0_in.len());

                // Depth-1 outbound `depth_capped` probes for each definition's
                // `callees` walk (`max_depth = 1`).
                let mut known_admitted_out_sources: HashSet<String> = HashSet::new();
                for row in &depth0_out {
                    if edge_admits(row.confidence as f32, min_confidence) {
                        known_admitted_out_sources.insert(row.source_symbol.clone());
                    }
                }
                for &def_id in def_ids {
                    self.cancel.check()?;
                    let mut depth1_targets: BTreeSet<String> = BTreeSet::new();
                    let mut already_capped = false;
                    for row in &depth0_out {
                        if edge_admits(row.confidence as f32, min_confidence)
                            && crate::query_match::traversal_start_matches(
                                def_id,
                                &row.source_symbol,
                                &row.source_file,
                            )
                        {
                            if known_admitted_out_sources.contains(&row.target_symbol) {
                                already_capped = true;
                                break;
                            }
                            depth1_targets.insert(row.target_symbol.clone());
                        }
                    }
                    if !already_capped && !depth1_targets.is_empty() {
                        let refs: Vec<&str> = depth1_targets.iter().map(String::as_str).collect();
                        if let Some(probe) = reader.probe_edges_by_sources(&refs, |row| {
                            edge_admits(row.confidence as f32, min_confidence)
                        })? {
                            known_admitted_out_sources.insert(probe.source_symbol.clone());
                            push_unique_edges(&mut collected, &mut seen_ids, vec![probe]);
                        }
                    }
                }

                // Inbound k-hop expansion for `blast_radius` (`max_depth`) and
                // `callers` (`max_depth = 1`).
                let depth_cap = max_depth.min(MAX_TRAVERSAL_DEPTH);
                let mut blast_seed_pairs: BTreeSet<(String, String)> = BTreeSet::new();
                for &def_id in def_ids {
                    for row in &depth0_in {
                        if edge_admits(row.confidence as f32, min_confidence)
                            && crate::query_match::traversal_start_matches(
                                def_id,
                                &row.target_symbol,
                                &row.target_file,
                            )
                        {
                            blast_seed_pairs
                                .insert((row.target_symbol.clone(), row.target_file.clone()));
                        }
                    }
                }
                let mut visited: BTreeSet<String> = blast_seed_pairs
                    .into_iter()
                    .take(TRAVERSAL_MAX_NODES)
                    .map(|(sym, _)| sym)
                    .collect();
                let mut frontier: Vec<String> = visited.iter().cloned().collect();

                push_unique_edges(&mut collected, &mut seen_ids, depth0_out);

                let mut depth0_in_opt = Some(depth0_in);
                let mut depth1_in_edges: Vec<LiveEdgeRow> = Vec::new();
                for depth in 0..depth_cap {
                    if frontier.is_empty() {
                        break;
                    }
                    self.cancel.check()?;
                    let layer_rows = if depth == 0 {
                        depth0_in_opt.take().unwrap_or_default()
                    } else {
                        let refs: Vec<&str> = frontier.iter().map(String::as_str).collect();
                        reader.fetch_edges_by_targets(&refs, None)?
                    };

                    let mut by_target: HashMap<&str, Vec<&LiveEdgeRow>> = HashMap::new();
                    for row in &layer_rows {
                        by_target
                            .entry(row.target_symbol.as_str())
                            .or_default()
                            .push(row);
                    }
                    for group in by_target.values_mut() {
                        group.sort_unstable_by(|a, b| a.cmp_read_order(b));
                    }

                    let mut seen_layer: BTreeSet<String> = BTreeSet::new();
                    for node in &frontier {
                        if let Some(group) = by_target.get(node.as_str()) {
                            for row in group {
                                if !edge_admits(row.confidence as f32, min_confidence)
                                    || (row.confidence as f32) < min_confidence
                                {
                                    continue;
                                }
                                if visited.contains(&row.source_symbol)
                                    || seen_layer.contains(&row.source_symbol)
                                {
                                    continue;
                                }
                                if visited.len() + seen_layer.len() >= TRAVERSAL_MAX_NODES {
                                    continue;
                                }
                                seen_layer.insert(row.source_symbol.clone());
                            }
                        }
                    }

                    if depth == 0 {
                        depth1_in_edges = layer_rows.clone();
                    }
                    push_unique_edges(&mut collected, &mut seen_ids, layer_rows);
                    visited.extend(seen_layer.iter().cloned());
                    frontier = seen_layer.into_iter().collect();
                }

                // If `depth_cap == 0`, we still need `depth0_in` in `collected`
                // for each definition's `callers` (`max_depth = 1`).
                if let Some(remaining) = depth0_in_opt.take() {
                    depth1_in_edges = remaining.clone();
                    push_unique_edges(&mut collected, &mut seen_ids, remaining);
                }

                // Depth-`depth_cap` probe for `blast_radius` `depth_capped`.
                if !frontier.is_empty() {
                    self.cancel.check()?;
                    let refs: Vec<&str> = frontier.iter().map(String::as_str).collect();
                    if let Some(probe) = reader.probe_edges_by_targets(&refs, |row| {
                        edge_admits(row.confidence as f32, min_confidence)
                            && (row.confidence as f32) >= min_confidence
                            && !visited.contains(&row.source_symbol)
                    })? {
                        push_unique_edges(&mut collected, &mut seen_ids, vec![probe]);
                    }
                }

                // When `depth_cap <= 1`, depth-1 callers' own inbound edges
                // were not expanded above, so probe each definition's depth-1
                // callers for `callers` `depth_capped` (`max_depth = 1`).
                if depth_cap <= 1 {
                    let mut known_in_targets: HashSet<String> = HashSet::new();
                    for row in &collected {
                        if traverse_admits(row, &row.target_symbol, true, min_confidence) {
                            known_in_targets.insert(row.target_symbol.clone());
                        }
                    }
                    for &def_id in def_ids {
                        self.cancel.check()?;
                        let mut depth1_callers: BTreeSet<String> = BTreeSet::new();
                        let mut already_capped = false;
                        for row in &depth1_in_edges {
                            if traverse_admits(row, &row.target_symbol, true, min_confidence)
                                && crate::query_match::traversal_start_matches(
                                    def_id,
                                    &row.target_symbol,
                                    &row.target_file,
                                )
                            {
                                if known_in_targets.contains(&row.source_symbol) {
                                    already_capped = true;
                                    break;
                                }
                                depth1_callers.insert(row.source_symbol.clone());
                            }
                        }
                        if !already_capped && !depth1_callers.is_empty() {
                            let refs: Vec<&str> =
                                depth1_callers.iter().map(String::as_str).collect();
                            if let Some(probe) = reader.probe_edges_by_targets(&refs, |row| {
                                traverse_admits(row, &row.target_symbol, true, min_confidence)
                            })? {
                                known_in_targets.insert(probe.target_symbol.clone());
                                push_unique_edges(&mut collected, &mut seen_ids, vec![probe]);
                            }
                        }
                    }
                }

                let index = build_subgraph_index(generation, analysis, &collected)?;
                Ok(Some(Arc::new(index)))
            })?;

        Ok(maybe.flatten())
    }

    /// Build a bounded local [`GenerationEdges`] subgraph for a cold single-target
    /// `impact` / `impact_layered` / `dependencies` walk without decoding
    /// `generation_edge_snapshots`.
    ///
    /// Returns `Ok(None)` when the caller should fall back to
    /// [`Self::generation_edges_with_id`] (warm cache already populated, stacked
    /// store, pre-v46 store without symbol indexes, no persisted generation, or
    /// an unmatched target requiring full-graph near-match suggestions).
    pub(super) fn cold_k_hop_edges_for_target(
        &self,
        target: &str,
        reverse: bool,
        min_confidence: f32,
        max_depth: usize,
    ) -> anyhow::Result<Option<(u32, Arc<GenerationEdges>)>> {
        if self.stacked.is_some() || self.store.cached_generation_edges_with_id()?.is_some() {
            return Ok(None);
        }

        let maybe = self
            .store
            .with_live_edge_frontier::<Option<(u32, Arc<GenerationEdges>)>, anyhow::Error>(
                |reader| {
                    self.cancel.check()?;
                    let generation = reader.generation();
                    let analysis = reader.analysis_disclosure()?;
                    let trimmed = target.trim();
                    let query = crate::query_match::classify(trimmed);
                    if matches!(query, crate::query_match::StartQuery::Nothing) {
                        let empty = build_subgraph_index(generation, analysis, &[])?;
                        return Ok(Some((generation, Arc::new(empty))));
                    }

                    let mut collected: Vec<LiveEdgeRow> = Vec::new();
                    let mut seen_ids: HashSet<i64> = HashSet::new();
                    let (depth0_rows, candidate_syms, matched_file_ids, component_fallback_needed) =
                        self.fetch_cold_seed_edges(reader, trimmed, query, reverse)?;

                    if component_fallback_needed {
                        return Ok(None);
                    }

                    // Determine admitted start symbols from `depth0_rows`.
                    let mut starts: BTreeSet<String> = BTreeSet::new();
                    for row in &depth0_rows {
                        if !edge_admits(row.confidence as f32, min_confidence) {
                            continue;
                        }
                        let (sym, file) = if reverse {
                            (row.target_symbol.as_str(), row.target_file.as_str())
                        } else {
                            (row.source_symbol.as_str(), row.source_file.as_str())
                        };
                        let matched = match query {
                            crate::query_match::StartQuery::Nothing => false,
                            crate::query_match::StartQuery::Qualified { .. } => {
                                crate::query_match::traversal_start_matches(trimmed, sym, file)
                            }
                            crate::query_match::StartQuery::Path(path) => {
                                crate::query_match::path_matches(file, path)
                                    || (!path.contains(['/', '\\'])
                                        && crate::query_match::symbol_matches(sym, path))
                            }
                            crate::query_match::StartQuery::Symbol(name) => {
                                crate::query_match::symbol_matches(sym, name)
                                    || crate::query_match::component_file_matches(sym, name)
                            }
                        };
                        if matched {
                            starts.insert(sym.to_string());
                        }
                    }

                    push_unique_edges(&mut collected, &mut seen_ids, depth0_rows);

                    if starts.is_empty() {
                        // Leaf detection: check whether the target exists on the
                        // opposite side of the graph (`!reverse`, confidence 0.0).
                        let opposite_rows = if !matched_file_ids.is_empty() {
                            reader.fetch_edges_by_files(&matched_file_ids, !reverse)?
                        } else if !candidate_syms.is_empty() {
                            let refs: Vec<&str> =
                                candidate_syms.iter().map(String::as_str).collect();
                            if !reverse {
                                reader.fetch_edges_by_targets(&refs, None)?
                            } else {
                                reader.fetch_edges_by_sources(&refs, None)?
                            }
                        } else {
                            Vec::new()
                        };
                        let has_opposite = opposite_rows.iter().any(|row| {
                            let (sym, file) = if !reverse {
                                (row.target_symbol.as_str(), row.target_file.as_str())
                            } else {
                                (row.source_symbol.as_str(), row.source_file.as_str())
                            };
                            crate::query_match::traversal_start_matches(trimmed, sym, file)
                        });
                        if !has_opposite {
                            // Genuine miss: fall back to full `GenerationEdges`
                            // so `suggest_symbols_from_edges` sees every symbol.
                            return Ok(None);
                        }
                        push_unique_edges(&mut collected, &mut seen_ids, opposite_rows);
                        let index = build_subgraph_index(generation, analysis, &collected)?;
                        return Ok(Some((generation, Arc::new(index))));
                    }

                    // Expand `max_depth` hops in the requested direction, matching
                    // `traverse_graph_indexed`'s node cap and priority ordering.
                    let depth_cap = max_depth.min(MAX_TRAVERSAL_DEPTH);
                    let mut enqueued: BTreeSet<String> = BTreeSet::new();
                    let mut frontier: Vec<String> = Vec::new();
                    for sym in starts {
                        if enqueued.len() >= TRAVERSAL_MAX_NODES {
                            break;
                        }
                        if enqueued.insert(sym.clone()) {
                            frontier.push(sym);
                        }
                    }

                    for depth in 0..depth_cap {
                        if frontier.is_empty() {
                            break;
                        }
                        self.cancel.check()?;
                        let layer_rows = if depth == 0 {
                            collected.clone()
                        } else {
                            let refs: Vec<&str> = frontier.iter().map(String::as_str).collect();
                            let rows = if reverse {
                                reader.fetch_edges_by_targets(&refs, None)?
                            } else {
                                reader.fetch_edges_by_sources(&refs, None)?
                            };
                            push_unique_edges(&mut collected, &mut seen_ids, rows.clone());
                            rows
                        };

                        let mut by_curr: HashMap<&str, Vec<&LiveEdgeRow>> = HashMap::new();
                        for row in &layer_rows {
                            let key = if reverse {
                                row.target_symbol.as_str()
                            } else {
                                row.source_symbol.as_str()
                            };
                            by_curr.entry(key).or_default().push(row);
                        }

                        let mut next_frontier: Vec<String> = Vec::new();
                        for curr in &frontier {
                            let Some(group) = by_curr.get_mut(curr.as_str()) else {
                                continue;
                            };
                            group.sort_unstable_by(|a, b| {
                                edge_priority(a.edge_kind)
                                    .cmp(&edge_priority(b.edge_kind))
                                    .then_with(|| a.source_symbol.cmp(&b.source_symbol))
                                    .then_with(|| a.target_symbol.cmp(&b.target_symbol))
                                    .then_with(|| a.source_file.cmp(&b.source_file))
                                    .then_with(|| a.target_file.cmp(&b.target_file))
                            });
                            for row in group.iter() {
                                if !traverse_admits(row, curr, reverse, min_confidence) {
                                    continue;
                                }
                                let next_node = if reverse {
                                    row.source_symbol.as_str()
                                } else {
                                    row.target_symbol.as_str()
                                };
                                if !enqueued.contains(next_node)
                                    && enqueued.len() >= TRAVERSAL_MAX_NODES
                                {
                                    continue;
                                }
                                if enqueued.insert(next_node.to_string()) {
                                    next_frontier.push(next_node.to_string());
                                }
                            }
                        }
                        frontier = next_frontier;
                    }

                    // Probe 1 admitted edge at `depth == depth_cap` so
                    // `stop.depth_capped` matches the full graph identically.
                    if !frontier.is_empty() {
                        self.cancel.check()?;
                        let refs: Vec<&str> = frontier.iter().map(String::as_str).collect();
                        let probe = if reverse {
                            reader.probe_edges_by_targets(&refs, |row| {
                                traverse_admits(row, &row.target_symbol, true, min_confidence)
                            })?
                        } else {
                            reader.probe_edges_by_sources(&refs, |row| {
                                traverse_admits(row, &row.source_symbol, false, min_confidence)
                            })?
                        };
                        if let Some(row) = probe {
                            push_unique_edges(&mut collected, &mut seen_ids, vec![row]);
                        }
                    }

                    let index = build_subgraph_index(generation, analysis, &collected)?;
                    Ok(Some((generation, Arc::new(index))))
                },
            )?;

        Ok(maybe.flatten())
    }

    #[allow(clippy::type_complexity)]
    fn fetch_cold_seed_edges(
        &self,
        reader: &LiveEdgeFrontierReader<'_>,
        trimmed: &str,
        query: crate::query_match::StartQuery<'_>,
        reverse: bool,
    ) -> anyhow::Result<(Vec<LiveEdgeRow>, BTreeSet<String>, Vec<i64>, bool)> {
        let mut rows: Vec<LiveEdgeRow> = Vec::new();
        let mut seen_ids: HashSet<i64> = HashSet::new();
        let mut candidate_syms: BTreeSet<String> = BTreeSet::new();
        let mut matched_file_ids: Vec<i64> = Vec::new();

        match query {
            crate::query_match::StartQuery::Nothing => {}
            crate::query_match::StartQuery::Path(path) => {
                let all_paths = reader.all_paths()?;
                for (id, p) in &all_paths {
                    if crate::query_match::path_matches(p, path) {
                        matched_file_ids.push(*id);
                    }
                }
                if !matched_file_ids.is_empty() {
                    push_unique_edges(
                        &mut rows,
                        &mut seen_ids,
                        reader.fetch_edges_by_files(&matched_file_ids, reverse)?,
                    );
                } else if !path.contains(['/', '\\']) {
                    // Dotted name with no separator that names no file (e.g.
                    // `Thing.go` method): resolve as a symbol.
                    let (sym_rows, syms, _, fallback) = self.fetch_cold_seed_edges(
                        reader,
                        trimmed,
                        crate::query_match::StartQuery::Symbol(path),
                        reverse,
                    )?;
                    return Ok((sym_rows, syms, Vec::new(), fallback));
                }
            }
            crate::query_match::StartQuery::Qualified { symbol, .. } => {
                candidate_syms.insert(trimmed.to_string());
                let prefixes = qualified_prefixes(trimmed);
                if !prefixes.is_empty() {
                    let all_paths = reader.all_paths()?;
                    for (id, p) in &all_paths {
                        if prefixes.iter().any(|pref| {
                            crate::query_match::path_matches(p, pref)
                                || crate::query_match::module_path_matches(p, pref)
                        }) {
                            matched_file_ids.push(*id);
                        }
                    }
                }
                if !matched_file_ids.is_empty() {
                    push_unique_edges(
                        &mut rows,
                        &mut seen_ids,
                        reader.fetch_edges_by_files(&matched_file_ids, reverse)?,
                    );
                }
                let leaf = symbol.rsplit('.').next().unwrap_or(symbol);
                let bare = leaf.trim_start_matches(['-', '+']);
                let mut probe_names: Vec<&str> = Vec::new();
                if !leaf.is_empty() {
                    probe_names.push(leaf);
                }
                if !bare.is_empty() && bare != leaf {
                    probe_names.push(bare);
                }
                if !probe_names.is_empty() {
                    for (qname, path) in reader.candidate_symbols_for_names(&probe_names)? {
                        if crate::query_match::qualified_file_or_module_matches(
                            trimmed, &qname, &path,
                        ) || crate::query_match::scoped_symbol_matches(&qname, trimmed)
                        {
                            candidate_syms.insert(qname);
                        }
                    }
                }
                let sym_refs: Vec<&str> = candidate_syms.iter().map(String::as_str).collect();
                let sym_rows = if reverse {
                    reader.fetch_edges_by_targets(&sym_refs, None)?
                } else {
                    reader.fetch_edges_by_sources(&sym_refs, None)?
                };
                push_unique_edges(&mut rows, &mut seen_ids, sym_rows);
            }
            crate::query_match::StartQuery::Symbol(name) => {
                candidate_syms.insert(name.to_string());
                let leaf = name.rsplit('.').next().unwrap_or(name);
                let bare = leaf.trim_start_matches(['-', '+']);
                let plus = format!("+{bare}");
                let minus = format!("-{bare}");
                let mut probe_names: Vec<&str> = vec![name];
                for cand in [leaf, bare, plus.as_str(), minus.as_str()] {
                    if !cand.is_empty() && !probe_names.contains(&cand) {
                        probe_names.push(cand);
                    }
                }
                for (qname, _) in reader.candidate_symbols_for_names(&probe_names)? {
                    if crate::query_match::symbol_matches(&qname, name) {
                        candidate_syms.insert(qname);
                    }
                }
                // Check `paths` for template-component files whose stem equals
                // `name` (exact or case-folded) so `component_note` and
                // component fallback match the full graph identically.
                let mut exact_components: Vec<String> = Vec::new();
                let mut folded_components: Vec<String> = Vec::new();
                for (_, p) in reader.all_paths()? {
                    if let Some(stem) = crate::query_match::component_stem(&p) {
                        if stem == name {
                            exact_components.push(p);
                        } else if stem.eq_ignore_ascii_case(name) {
                            folded_components.push(p);
                        }
                    }
                }
                for comp in &exact_components {
                    candidate_syms.insert(comp.clone());
                }
                let sym_refs: Vec<&str> = candidate_syms.iter().map(String::as_str).collect();
                let sym_rows = if reverse {
                    reader.fetch_edges_by_targets(&sym_refs, None)?
                } else {
                    reader.fetch_edges_by_sources(&sym_refs, None)?
                };
                push_unique_edges(&mut rows, &mut seen_ids, sym_rows);
                // If a case-folded component exists and no symbol matched, fall
                // back so `component_note` and `suggest_symbols_from_edges`
                // produce exact parity.
                if rows.is_empty() && !folded_components.is_empty() {
                    return Ok((rows, candidate_syms, matched_file_ids, true));
                }
            }
        }

        Ok((rows, candidate_syms, matched_file_ids, false))
    }
}
