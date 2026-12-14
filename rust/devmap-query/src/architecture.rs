//! Live architectural layer, subsystem, and cross-subsystem edge queries over
//! normalized SQLite tables (`generation_*`) and stacked worktree delta
//! overlays (`delta.sqlite`).

use std::collections::{BTreeMap, BTreeSet};

use devmap_store::architecture::{
    build_subsystem_summary, infer_layer, layer_rank, materialize_subsystem_edges,
    materialize_subsystem_hierarchy, subsystem_id_for_path, LeafSubsystemInput, StoredArchitecture,
    StoredFileSubsystem, StoredSubsystem, MAX_SAMPLE_SUBSYSTEM_EDGES,
};
use devmap_store::{DeltaArchitectureOverrides, DeltaEdgeRecord, DeltaSymbolRecord};
use serde::{Deserialize, Serialize};

use crate::engine::BYTES_PER_TOKEN;
use crate::model::{ResolutionAvailability, SourceFreshness};

/// Default token budget for `devmap architecture` / `devmap_architecture`.
pub const DEFAULT_ARCHITECTURE_BUDGET: u32 = 2_000;

/// Query parameters for architectural layer/subsystem inspection.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ArchitectureQuery {
    /// Restrict to a subsystem id or directory prefix (e.g. `"rust/devmap-store"`).
    pub subsystem: Option<String>,
    /// Restrict to an architectural layer (case-insensitive, e.g. `"data"`, `"api"`).
    pub layer: Option<String>,
    /// Roll up subsystems and edges to this directory hierarchy depth (`0` = top-level areas; `None` = leaf directories).
    pub depth: Option<u32>,
    /// Token budget bounding the returned subsystems and edges.
    pub budget: u32,
}

/// One architectural layer in an [`ArchitectureReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchitectureLayer {
    pub layer: String,
    pub rank: i32,
    pub subsystem_count: u32,
    pub file_count: u32,
}

/// One subsystem in an [`ArchitectureReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArchitectureSubsystem {
    pub subsystem_id: String,
    pub name: String,
    pub layer: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub depth: u32,
    pub is_leaf: bool,
    pub summary: String,
    pub cohesion_score: f32,
    pub file_count: u32,
    pub symbol_count: u32,
    pub entry_points: Vec<String>,
    pub outbound_edges: u32,
    pub inbound_edges: u32,
}

/// One directed cross-subsystem dependency edge in an [`ArchitectureReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchitectureEdge {
    pub source_subsystem: String,
    pub target_subsystem: String,
    pub edge_count: u32,
    pub sample_edges: Vec<String>,
}

/// Live architectural query response with standard truncation and freshness
/// envelope fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchitectureReport {
    pub generation_id: u32,
    pub layers: Vec<ArchitectureLayer>,
    pub subsystems: Vec<ArchitectureSubsystem>,
    pub edges: Vec<ArchitectureEdge>,
    pub shown: u32,
    pub hidden: u32,
    pub total: u32,
    pub truncated: bool,
    pub total_layers: u32,
    pub edges_shown: u32,
    pub edges_hidden: u32,
    pub edges_total: u32,
    pub edges_truncated: bool,
    pub resolution: ResolutionAvailability,
    pub source_freshness: SourceFreshness,
}

impl ArchitectureReport {
    /// Unavailable report when no persisted generation exists.
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            generation_id: 0,
            layers: Vec::new(),
            subsystems: Vec::new(),
            edges: Vec::new(),
            shown: 0,
            hidden: 0,
            total: 0,
            truncated: false,
            total_layers: 0,
            edges_shown: 0,
            edges_hidden: 0,
            edges_total: 0,
            edges_truncated: false,
            resolution: ResolutionAvailability::Unavailable {
                reason: reason.into(),
            },
            source_freshness: SourceFreshness::unverified("no persisted generation is available"),
        }
    }
}

/// Merge base generation architecture tables with per-worktree `delta.sqlite`
/// overrides.
///
/// When `overrides` has no dirty paths (e.g. an older `delta.sqlite` without
/// architecture rows or a clean worktree), returns `base` unchanged.
pub fn merge_architecture_with_delta(
    base: StoredArchitecture,
    overrides: &DeltaArchitectureOverrides,
    delta_symbols: &[DeltaSymbolRecord],
    delta_edges: &[DeltaEdgeRecord],
) -> StoredArchitecture {
    if overrides.dirty_paths.is_empty()
        && overrides.file_subsystems.is_empty()
        && overrides.subsystem_edges.is_empty()
    {
        return base;
    }

    let dirty_set: BTreeSet<&str> = overrides.dirty_paths.iter().map(String::as_str).collect();
    let tombstone_set: BTreeSet<&str> = overrides
        .tombstoned_paths
        .iter()
        .map(String::as_str)
        .collect();

    // Base subsystem metadata (cohesion, base direct symbol counts) keyed by subsystem_id.
    let mut base_child_symbol_sums: BTreeMap<String, u32> = BTreeMap::new();
    for s in &base.subsystems {
        if let Some(ref parent) = s.parent_id {
            let entry = base_child_symbol_sums.entry(parent.clone()).or_default();
            *entry = entry.saturating_add(s.symbol_count);
        }
    }
    let base_sub_map: BTreeMap<String, StoredSubsystem> = base
        .subsystems
        .into_iter()
        .map(|s| (s.subsystem_id.clone(), s))
        .collect();

    // Start from base files minus any dirty/tombstoned paths.
    let mut merged_files: BTreeMap<String, StoredFileSubsystem> = BTreeMap::new();
    let mut base_file_counts: BTreeMap<String, u32> = BTreeMap::new();
    for f in base.files {
        *base_file_counts.entry(f.subsystem_id.clone()).or_default() += 1;
        if !dirty_set.contains(f.file_path.as_str()) {
            merged_files.insert(f.file_path.clone(), f);
        }
    }

    // Track delta symbol counts per subsystem for dirty non-tombstoned files.
    let mut delta_symbol_counts_by_sub: BTreeMap<String, u32> = BTreeMap::new();
    let mut delta_file_counts_by_sub: BTreeMap<String, u32> = BTreeMap::new();
    for rec in &overrides.file_subsystems {
        if tombstone_set.contains(rec.path.as_str()) {
            continue;
        }
        merged_files.insert(
            rec.path.clone(),
            StoredFileSubsystem {
                file_path: rec.path.clone(),
                subsystem_id: rec.subsystem_id.clone(),
                layer_name: rec.layer_name.clone(),
                is_entry_point: rec.is_entry_point,
            },
        );
        *delta_symbol_counts_by_sub
            .entry(rec.subsystem_id.clone())
            .or_default() += rec.symbol_count;
        *delta_file_counts_by_sub
            .entry(rec.subsystem_id.clone())
            .or_default() += 1;
    }

    // Group merged files by subsystem_id.
    let mut files_by_sub: BTreeMap<String, Vec<&StoredFileSubsystem>> = BTreeMap::new();
    for file in merged_files.values() {
        files_by_sub
            .entry(file.subsystem_id.clone())
            .or_default()
            .push(file);
    }

    let mut leaf_inputs: BTreeMap<String, LeafSubsystemInput> = BTreeMap::new();

    for (sub_id, sub_files) in &files_by_sub {
        let paths: Vec<&str> = sub_files.iter().map(|f| f.file_path.as_str()).collect();
        let (inferred_layer, inferred_rank) = infer_layer(sub_id, &paths);
        let layer_name = base_sub_map
            .get(sub_id)
            .filter(|b| b.is_leaf)
            .map(|b| b.layer_name.as_str())
            .unwrap_or(inferred_layer);
        let rank = if base_sub_map.get(sub_id).is_some_and(|b| b.is_leaf) {
            layer_rank(layer_name)
        } else {
            inferred_rank
        };
        let file_count = sub_files.len() as u32;
        let mut entry_points: Vec<String> = sub_files
            .iter()
            .filter(|f| f.is_entry_point)
            .map(|f| f.file_path.clone())
            .collect();
        entry_points.sort();
        entry_points.dedup();

        // Approximate updated direct symbol count: preserve base direct symbol
        // count adjusted for delta additions/removals.
        let base_sym = base_sub_map
            .get(sub_id)
            .map(|b| {
                let child_syms = base_child_symbol_sums.get(sub_id).copied().unwrap_or(0);
                b.symbol_count.saturating_sub(child_syms)
            })
            .unwrap_or(0);
        let base_fc = base_file_counts.get(sub_id).copied().unwrap_or(0);
        let delta_syms = delta_symbol_counts_by_sub.get(sub_id).copied().unwrap_or(0);
        let delta_fc = delta_file_counts_by_sub.get(sub_id).copied().unwrap_or(0);
        let symbol_count = if base_fc == 0 {
            delta_syms
        } else if delta_fc == 0 && file_count == base_fc {
            base_sym
        } else {
            // Pro-rate surviving base files and add delta symbol counts.
            let surviving_base = file_count.saturating_sub(delta_fc);
            let scaled_base = ((u64::from(base_sym) * u64::from(surviving_base))
                / u64::from(base_fc.max(1))) as u32;
            scaled_base.saturating_add(delta_syms)
        };

        let cohesion_score = base_sub_map
            .get(sub_id)
            .map(|b| b.cohesion_score)
            .unwrap_or(0.0);

        leaf_inputs.insert(
            sub_id.clone(),
            LeafSubsystemInput {
                layer_name: layer_name.to_string(),
                layer_rank: rank,
                file_count,
                symbol_count,
                cohesion_score,
                entry_points,
                all_test_files: layer_name == "tests",
            },
        );
    }

    let active_subs: BTreeSet<&str> = files_by_sub.keys().map(String::as_str).collect();
    let (subsystems, layers) = materialize_subsystem_hierarchy(leaf_inputs);

    // Merge leaf cross-subsystem edges, then re-materialize ancestor edges.
    let mut edge_acc: BTreeMap<(String, String), (u32, BTreeSet<String>)> = BTreeMap::new();
    for edge in base.edges {
        if edge.direct_edge_count == 0 {
            continue;
        }
        if !active_subs.contains(edge.source_subsystem.as_str())
            || !active_subs.contains(edge.target_subsystem.as_str())
        {
            continue;
        }
        // Filter out sample edges whose source or target file was modified/tombstoned.
        let mut surviving_samples = BTreeSet::new();
        let mut removed_samples = 0u32;
        for sample in &edge.sample_edges {
            let involves_dirty = sample.split_once(" -> ").is_some_and(|(src, dst)| {
                dirty_set.contains(src.trim()) || tombstone_set.contains(dst.trim())
            });
            if involves_dirty {
                removed_samples = removed_samples.saturating_add(1);
            } else {
                surviving_samples.insert(sample.clone());
            }
        }
        let adjusted_count = edge.direct_edge_count.saturating_sub(removed_samples);
        if adjusted_count > 0 {
            edge_acc.insert(
                (edge.source_subsystem, edge.target_subsystem),
                (adjusted_count, surviving_samples),
            );
        }
    }

    // Apply persisted `delta_subsystem_edges` rows.
    for d_edge in &overrides.subsystem_edges {
        if tombstone_set.contains(d_edge.path.as_str()) {
            continue;
        }
        if d_edge.source_subsystem == d_edge.target_subsystem {
            continue;
        }
        let entry = edge_acc
            .entry((
                d_edge.source_subsystem.clone(),
                d_edge.target_subsystem.clone(),
            ))
            .or_insert_with(|| (0, BTreeSet::new()));
        entry.0 = entry.0.saturating_add(1);
        if entry.1.len() < MAX_SAMPLE_SUBSYSTEM_EDGES {
            entry
                .1
                .insert(format!("{} -> {}", d_edge.source_file, d_edge.target_file));
        }
    }

    // Also resolve any delta call edges whose target matches a delta symbol in
    // another subsystem.
    let mut delta_sym_to_file: BTreeMap<&str, &str> = BTreeMap::new();
    for sym in delta_symbols {
        if !tombstone_set.contains(sym.path.as_str()) {
            delta_sym_to_file
                .entry(sym.qualified_name.as_str())
                .or_insert(sym.path.as_str());
            delta_sym_to_file
                .entry(sym.name.as_str())
                .or_insert(sym.path.as_str());
        }
    }
    let mut seen_delta_calls: BTreeSet<(&str, &str)> = BTreeSet::new();
    for d_edge in delta_edges {
        if d_edge.edge_kind != "Calls" || tombstone_set.contains(d_edge.path.as_str()) {
            continue;
        }
        let Some(&target_file) = delta_sym_to_file.get(d_edge.target_symbol.as_str()) else {
            continue;
        };
        let src_sub = subsystem_id_for_path(&d_edge.path);
        let dst_sub = subsystem_id_for_path(target_file);
        if src_sub != dst_sub && seen_delta_calls.insert((d_edge.path.as_str(), target_file)) {
            let entry = edge_acc
                .entry((src_sub, dst_sub))
                .or_insert_with(|| (0, BTreeSet::new()));
            entry.0 = entry.0.saturating_add(1);
            if entry.1.len() < MAX_SAMPLE_SUBSYSTEM_EDGES {
                entry
                    .1
                    .insert(format!("{} -> {}", d_edge.path, target_file));
            }
        }
    }

    let edges = materialize_subsystem_edges(edge_acc);

    StoredArchitecture {
        generation_id: base.generation_id,
        layers,
        subsystems,
        files: merged_files.into_values().collect(),
        edges,
    }
}

fn estimate_subsystem_tokens(sub: &ArchitectureSubsystem) -> u32 {
    let bytes = sub.subsystem_id.len()
        + sub.layer.len()
        + sub.summary.len()
        + sub.entry_points.iter().map(String::len).sum::<usize>()
        + 64;
    ((bytes as u32).div_ceil(BYTES_PER_TOKEN)).max(1)
}

fn estimate_edge_tokens(edge: &ArchitectureEdge) -> u32 {
    let bytes = edge.source_subsystem.len()
        + edge.target_subsystem.len()
        + edge.sample_edges.iter().map(String::len).sum::<usize>()
        + 32;
    ((bytes as u32).div_ceil(BYTES_PER_TOKEN)).max(1)
}

/// Filter and budget a [`StoredArchitecture`] snapshot into an
/// [`ArchitectureReport`].
pub fn build_architecture_report(
    arch: StoredArchitecture,
    query: &ArchitectureQuery,
) -> ArchitectureReport {
    let budget = if query.budget == 0 {
        DEFAULT_ARCHITECTURE_BUDGET
    } else {
        query.budget
    };

    let sub_filter = query
        .subsystem
        .as_deref()
        .map(|raw| raw.trim().replace('\\', "/").trim_matches('/').to_string())
        .filter(|s| !s.is_empty());
    let layer_filter = query
        .layer
        .as_deref()
        .map(|raw| raw.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    // Precompute direct-child symbol sums so mixed directories (those with both
    // direct files and child subsystems) report exact direct symbol counts when
    // viewed below their rolled-up depth.
    let mut child_symbol_sums: BTreeMap<&str, u32> = BTreeMap::new();
    for sub in &arch.subsystems {
        if let Some(ref parent) = sub.parent_id {
            let entry = child_symbol_sums.entry(parent.as_str()).or_default();
            *entry = entry.saturating_add(sub.symbol_count);
        }
    }

    // Select the exact depth cut across all subsystems before applying
    // subsystem/layer filters:
    // - `depth: None` -> leaf (direct-file) subsystems only.
    // - `depth: Some(max_depth)` -> `depth == max_depth` (rolled-up) or
    //   `is_leaf && depth < max_depth` (direct files above the cut).
    let in_depth_cut = |sub: &StoredSubsystem| -> bool {
        match query.depth {
            Some(max_depth) => sub.depth == max_depth || (sub.is_leaf && sub.depth < max_depth),
            None => sub.is_leaf,
        }
    };
    let cut_depths: BTreeMap<&str, u32> = arch
        .subsystems
        .iter()
        .filter(|sub| in_depth_cut(sub))
        .map(|sub| (sub.subsystem_id.as_str(), sub.depth))
        .collect();

    // Select edges belonging to this depth cut and compute inbound/outbound
    // counts strictly over cut edges to avoid double-counting rolled-up levels.
    let mut cut_edges: Vec<ArchitectureEdge> = Vec::new();
    let mut outbound_counts: BTreeMap<&str, u32> = BTreeMap::new();
    let mut inbound_counts: BTreeMap<&str, u32> = BTreeMap::new();
    for edge in &arch.edges {
        let Some(&src_depth) = cut_depths.get(edge.source_subsystem.as_str()) else {
            continue;
        };
        let Some(&dst_depth) = cut_depths.get(edge.target_subsystem.as_str()) else {
            continue;
        };
        let count = match query.depth {
            None => edge.direct_edge_count,
            Some(max_depth) => {
                if src_depth < max_depth && dst_depth < max_depth {
                    edge.direct_edge_count
                } else {
                    edge.edge_count
                }
            }
        };
        if count == 0 {
            continue;
        }
        *outbound_counts
            .entry(edge.source_subsystem.as_str())
            .or_default() += count;
        *inbound_counts
            .entry(edge.target_subsystem.as_str())
            .or_default() += count;
        cut_edges.push(ArchitectureEdge {
            source_subsystem: edge.source_subsystem.clone(),
            target_subsystem: edge.target_subsystem.clone(),
            edge_count: count,
            sample_edges: edge.sample_edges.clone(),
        });
    }

    // Filter subsystems within the selected depth cut.
    let mut matched_subsystems: Vec<ArchitectureSubsystem> = arch
        .subsystems
        .iter()
        .filter(|sub| {
            if !in_depth_cut(sub) {
                return false;
            }
            if let Some(ref f) = sub_filter {
                if sub.subsystem_id != *f && !sub.subsystem_id.starts_with(&format!("{f}/")) {
                    return false;
                }
            }
            if let Some(ref lf) = layer_filter {
                if sub.layer_name.to_ascii_lowercase() != *lf {
                    return false;
                }
            }
            true
        })
        .map(|sub| {
            // Use rolled-up stats when this row sits at the requested depth cut;
            // use direct-only stats for leaf rows shown above the cut or when
            // `depth` is `None` so mixed directories never double-count children.
            let use_direct = match query.depth {
                None => true,
                Some(max_depth) => sub.depth < max_depth,
            };
            let (file_count, symbol_count, entry_points, summary) = if use_direct
                && sub.direct_file_count > 0
                && sub.direct_file_count < sub.file_count
            {
                let direct_files = sub.direct_file_count;
                let child_syms = child_symbol_sums
                    .get(sub.subsystem_id.as_str())
                    .copied()
                    .unwrap_or(0);
                let direct_syms = sub.symbol_count.saturating_sub(child_syms);
                let direct_eps: Vec<String> = sub
                    .entry_points
                    .iter()
                    .filter(|ep| subsystem_id_for_path(ep) == sub.subsystem_id)
                    .cloned()
                    .collect();
                let direct_summary = build_subsystem_summary(
                    &sub.subsystem_id,
                    &sub.layer_name,
                    direct_files,
                    direct_syms,
                    &direct_eps,
                );
                (direct_files, direct_syms, direct_eps, direct_summary)
            } else {
                (
                    sub.file_count,
                    sub.symbol_count,
                    sub.entry_points.clone(),
                    sub.summary.clone(),
                )
            };
            ArchitectureSubsystem {
                subsystem_id: sub.subsystem_id.clone(),
                name: sub.name.clone(),
                layer: sub.layer_name.clone(),
                parent_id: sub.parent_id.clone(),
                depth: sub.depth,
                is_leaf: sub.is_leaf,
                summary,
                cohesion_score: sub.cohesion_score,
                file_count,
                symbol_count,
                entry_points,
                outbound_edges: outbound_counts
                    .get(sub.subsystem_id.as_str())
                    .copied()
                    .unwrap_or(0),
                inbound_edges: inbound_counts
                    .get(sub.subsystem_id.as_str())
                    .copied()
                    .unwrap_or(0),
            }
        })
        .collect();

    // Order deterministically: layer rank, then file_count descending, then subsystem_id.
    matched_subsystems.sort_by(|a, b| {
        layer_rank(&a.layer)
            .cmp(&layer_rank(&b.layer))
            .then_with(|| b.file_count.cmp(&a.file_count))
            .then_with(|| a.subsystem_id.cmp(&b.subsystem_id))
    });

    let matched_ids: BTreeSet<&str> = matched_subsystems
        .iter()
        .map(|s| s.subsystem_id.as_str())
        .collect();
    let has_subset_filter = sub_filter.is_some() || layer_filter.is_some();

    let mut matched_edges: Vec<ArchitectureEdge> = cut_edges
        .into_iter()
        .filter(|edge| {
            if !has_subset_filter {
                return true;
            }
            matched_ids.contains(edge.source_subsystem.as_str())
                || matched_ids.contains(edge.target_subsystem.as_str())
        })
        .collect();
    matched_edges.sort_by(|a, b| {
        b.edge_count
            .cmp(&a.edge_count)
            .then_with(|| a.source_subsystem.cmp(&b.source_subsystem))
            .then_with(|| a.target_subsystem.cmp(&b.target_subsystem))
    });

    // Recompute layer summaries for the matched set.
    let mut layer_acc: BTreeMap<String, (i32, u32, u32)> = BTreeMap::new();
    for sub in &matched_subsystems {
        let entry = layer_acc
            .entry(sub.layer.clone())
            .or_insert((layer_rank(&sub.layer), 0, 0));
        entry.1 = entry.1.saturating_add(1);
        entry.2 = entry.2.saturating_add(sub.file_count);
    }
    let mut layers: Vec<ArchitectureLayer> = layer_acc
        .into_iter()
        .map(
            |(layer, (rank, subsystem_count, file_count))| ArchitectureLayer {
                layer,
                rank,
                subsystem_count,
                file_count,
            },
        )
        .collect();
    layers.sort_by(|a, b| a.rank.cmp(&b.rank).then_with(|| a.layer.cmp(&b.layer)));

    // Apply token budget: reserve ~70% for subsystems and ~30% for edges (with
    // leftover subsystem budget rolling into edges).
    let total = matched_subsystems.len() as u32;
    let edges_total = matched_edges.len() as u32;
    let sub_budget = ((u64::from(budget) * 7) / 10).max(1) as u32;
    let mut spent_sub = 0u32;
    let mut kept_subsystems = Vec::new();
    for sub in matched_subsystems {
        let cost = estimate_subsystem_tokens(&sub);
        if !kept_subsystems.is_empty() && spent_sub.saturating_add(cost) > sub_budget {
            break;
        }
        spent_sub = spent_sub.saturating_add(cost);
        kept_subsystems.push(sub);
    }

    let edge_budget = budget.saturating_sub(spent_sub);
    let mut spent_edges = 0u32;
    let mut kept_edges = Vec::new();
    for edge in matched_edges {
        let cost = estimate_edge_tokens(&edge);
        if !kept_edges.is_empty() && spent_edges.saturating_add(cost) > edge_budget {
            break;
        }
        if kept_edges.is_empty() && edge_budget == 0 {
            break;
        }
        spent_edges = spent_edges.saturating_add(cost);
        kept_edges.push(edge);
    }

    let shown = kept_subsystems.len() as u32;
    let hidden = total.saturating_sub(shown);
    let edges_shown = kept_edges.len() as u32;
    let edges_hidden = edges_total.saturating_sub(edges_shown);
    let edges_truncated = edges_hidden > 0;
    let truncated = hidden > 0 || edges_truncated;

    ArchitectureReport {
        generation_id: arch.generation_id,
        total_layers: layers.len() as u32,
        layers,
        subsystems: kept_subsystems,
        edges: kept_edges,
        shown,
        hidden,
        total,
        truncated,
        edges_shown,
        edges_hidden,
        edges_total,
        edges_truncated,
        resolution: ResolutionAvailability::Available,
        source_freshness: SourceFreshness::unverified("pending verdict"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use devmap_store::architecture::{StoredLayer, StoredSubsystemEdge};
    use devmap_store::{DeltaFileSubsystemRecord, DeltaSubsystemEdgeRecord};

    fn sample_base_architecture() -> StoredArchitecture {
        StoredArchitecture {
            generation_id: 1,
            layers: vec![
                StoredLayer {
                    layer_name: "api".to_string(),
                    rank: 2,
                    subsystem_count: 1,
                    file_count: 1,
                },
                StoredLayer {
                    layer_name: "core".to_string(),
                    rank: 3,
                    subsystem_count: 1,
                    file_count: 1,
                },
                StoredLayer {
                    layer_name: "data".to_string(),
                    rank: 4,
                    subsystem_count: 1,
                    file_count: 1,
                },
            ],
            subsystems: vec![
                StoredSubsystem {
                    subsystem_id: "api".to_string(),
                    name: "api".to_string(),
                    layer_name: "api".to_string(),
                    parent_id: None,
                    depth: 0,
                    is_leaf: true,
                    direct_file_count: 1,
                    summary: "api subsystem".to_string(),
                    cohesion_score: 0.9,
                    file_count: 1,
                    symbol_count: 4,
                    entry_points: vec!["api/handler.ts".to_string()],
                },
                StoredSubsystem {
                    subsystem_id: "core".to_string(),
                    name: "core".to_string(),
                    layer_name: "core".to_string(),
                    parent_id: None,
                    depth: 0,
                    is_leaf: false,
                    direct_file_count: 0,
                    summary: "core subsystem `core` (1 files, 6 symbols)".to_string(),
                    cohesion_score: 0.8,
                    file_count: 1,
                    symbol_count: 6,
                    entry_points: Vec::new(),
                },
                StoredSubsystem {
                    subsystem_id: "core/domain".to_string(),
                    name: "core/domain".to_string(),
                    layer_name: "core".to_string(),
                    parent_id: Some("core".to_string()),
                    depth: 1,
                    is_leaf: true,
                    direct_file_count: 1,
                    summary: "domain subsystem".to_string(),
                    cohesion_score: 0.8,
                    file_count: 1,
                    symbol_count: 6,
                    entry_points: Vec::new(),
                },
                StoredSubsystem {
                    subsystem_id: "store".to_string(),
                    name: "store".to_string(),
                    layer_name: "data".to_string(),
                    parent_id: None,
                    depth: 0,
                    is_leaf: true,
                    direct_file_count: 1,
                    summary: "store subsystem".to_string(),
                    cohesion_score: 0.95,
                    file_count: 1,
                    symbol_count: 5,
                    entry_points: Vec::new(),
                },
            ],
            files: vec![
                StoredFileSubsystem {
                    file_path: "api/handler.ts".to_string(),
                    subsystem_id: "api".to_string(),
                    layer_name: "api".to_string(),
                    is_entry_point: true,
                },
                StoredFileSubsystem {
                    file_path: "core/domain/model.ts".to_string(),
                    subsystem_id: "core/domain".to_string(),
                    layer_name: "core".to_string(),
                    is_entry_point: false,
                },
                StoredFileSubsystem {
                    file_path: "store/db.ts".to_string(),
                    subsystem_id: "store".to_string(),
                    layer_name: "data".to_string(),
                    is_entry_point: false,
                },
            ],
            edges: vec![
                StoredSubsystemEdge {
                    source_subsystem: "api".to_string(),
                    target_subsystem: "core".to_string(),
                    edge_count: 2,
                    direct_edge_count: 0,
                    sample_edges: vec!["api/handler.ts -> core/domain/model.ts".to_string()],
                },
                StoredSubsystemEdge {
                    source_subsystem: "api".to_string(),
                    target_subsystem: "core/domain".to_string(),
                    edge_count: 2,
                    direct_edge_count: 2,
                    sample_edges: vec!["api/handler.ts -> core/domain/model.ts".to_string()],
                },
            ],
        }
    }

    #[test]
    fn filters_by_subsystem_layer_depth_and_enforces_budget() {
        let base = sample_base_architecture();

        // Unfiltered (`depth: None`) returns only leaf subsystems and leaf edges
        // so total file counts match `generation_file_subsystems`.
        let unfiltered = build_architecture_report(
            base.clone(),
            &ArchitectureQuery {
                budget: 2000,
                ..Default::default()
            },
        );
        assert_eq!(unfiltered.total, 3);
        assert!(unfiltered.subsystems.iter().all(|s| s.is_leaf));
        let unfiltered_files: u32 = unfiltered.subsystems.iter().map(|s| s.file_count).sum();
        assert_eq!(unfiltered_files, base.files.len() as u32);
        assert_eq!(unfiltered.edges.len(), 1);
        assert_eq!(unfiltered.edges[0].target_subsystem, "core/domain");

        let by_layer = build_architecture_report(
            base.clone(),
            &ArchitectureQuery {
                layer: Some("data".to_string()),
                budget: 2000,
                ..Default::default()
            },
        );
        assert_eq!(by_layer.total, 1);
        assert_eq!(by_layer.subsystems[0].subsystem_id, "store");
        assert!(!by_layer.truncated);

        // `depth: Some(0)` selects materialized `core` ancestor (`is_leaf == false`)
        // alongside `api` and `store` (`is_leaf == true`), summing to 100% of files
        // with zero double-counting, and returns the rolled-up `api -> core` edge.
        let by_depth = build_architecture_report(
            base.clone(),
            &ArchitectureQuery {
                depth: Some(0),
                budget: 2000,
                ..Default::default()
            },
        );
        assert_eq!(by_depth.total, 3);
        assert!(by_depth.subsystems.iter().all(|s| s.depth == 0));
        let core_row = by_depth
            .subsystems
            .iter()
            .find(|s| s.subsystem_id == "core")
            .expect("core ancestor at depth 0");
        assert!(!core_row.is_leaf);
        assert_eq!(core_row.file_count, 1);
        assert_eq!(core_row.inbound_edges, 2);
        let api_row = by_depth
            .subsystems
            .iter()
            .find(|s| s.subsystem_id == "api")
            .expect("api leaf at depth 0");
        assert!(api_row.is_leaf);
        assert_eq!(api_row.outbound_edges, 2);
        let store_row = by_depth
            .subsystems
            .iter()
            .find(|s| s.subsystem_id == "store")
            .expect("store leaf at depth 0");
        assert!(store_row.is_leaf);
        let depth0_files: u32 = by_depth.subsystems.iter().map(|s| s.file_count).sum();
        assert_eq!(depth0_files, base.files.len() as u32);
        let depth0_layer_files: u32 = by_depth.layers.iter().map(|l| l.file_count).sum();
        assert_eq!(depth0_layer_files, base.files.len() as u32);
        assert_eq!(by_depth.edges.len(), 1);
        assert_eq!(by_depth.edges[0].source_subsystem, "api");
        assert_eq!(by_depth.edges[0].target_subsystem, "core");

        let by_sub = build_architecture_report(
            base.clone(),
            &ArchitectureQuery {
                subsystem: Some("core".to_string()),
                budget: 2000,
                ..Default::default()
            },
        );
        assert_eq!(by_sub.total, 1);
        assert_eq!(by_sub.subsystems[0].subsystem_id, "core/domain");
        assert_eq!(by_sub.edges.len(), 1);

        // Tiny budget truncates accurately.
        let budgeted = build_architecture_report(
            base,
            &ArchitectureQuery {
                budget: 30,
                ..Default::default()
            },
        );
        assert_eq!(budgeted.total, 3);
        assert!(budgeted.shown < budgeted.total);
        assert_eq!(budgeted.shown + budgeted.hidden, budgeted.total);
        assert!(budgeted.truncated);
    }

    #[test]
    fn mixed_directory_sums_without_double_counting_at_every_depth() {
        let mut leaf_inputs = BTreeMap::new();
        leaf_inputs.insert(
            "core".to_string(),
            LeafSubsystemInput {
                layer_name: "core".to_string(),
                layer_rank: 3,
                file_count: 1,
                symbol_count: 3,
                cohesion_score: 0.9,
                entry_points: vec!["core/lib.rs".to_string()],
                all_test_files: false,
            },
        );
        leaf_inputs.insert(
            "core/domain".to_string(),
            LeafSubsystemInput {
                layer_name: "core".to_string(),
                layer_rank: 3,
                file_count: 2,
                symbol_count: 7,
                cohesion_score: 0.6,
                entry_points: vec!["core/domain/entry.rs".to_string()],
                all_test_files: false,
            },
        );
        let (subsystems, layers) = materialize_subsystem_hierarchy(leaf_inputs);
        let arch = StoredArchitecture {
            generation_id: 1,
            layers,
            subsystems,
            files: Vec::new(),
            edges: Vec::new(),
        };

        // depth = None: core (1 direct file, 3 symbols) + core/domain (2 files, 7 symbols) = 3 files, 10 symbols.
        let none_rep = build_architecture_report(
            arch.clone(),
            &ArchitectureQuery {
                depth: None,
                budget: 2000,
                ..Default::default()
            },
        );
        assert_eq!(none_rep.subsystems.len(), 2);
        assert_eq!(
            none_rep
                .subsystems
                .iter()
                .map(|s| s.file_count)
                .sum::<u32>(),
            3
        );
        assert_eq!(
            none_rep
                .subsystems
                .iter()
                .map(|s| s.symbol_count)
                .sum::<u32>(),
            10
        );

        // depth = Some(0): core rolled up (3 files, 10 symbols).
        let d0_rep = build_architecture_report(
            arch.clone(),
            &ArchitectureQuery {
                depth: Some(0),
                budget: 2000,
                ..Default::default()
            },
        );
        assert_eq!(d0_rep.subsystems.len(), 1);
        assert_eq!(d0_rep.subsystems[0].subsystem_id, "core");
        assert_eq!(d0_rep.subsystems[0].file_count, 3);
        assert_eq!(d0_rep.subsystems[0].symbol_count, 10);

        // depth = Some(1): core direct (1 file, 3 symbols) + core/domain (2 files, 7 symbols) = 3 files, 10 symbols.
        let d1_rep = build_architecture_report(
            arch,
            &ArchitectureQuery {
                depth: Some(1),
                budget: 2000,
                ..Default::default()
            },
        );
        assert_eq!(d1_rep.subsystems.len(), 2);
        assert_eq!(
            d1_rep.subsystems.iter().map(|s| s.file_count).sum::<u32>(),
            3
        );
        assert_eq!(
            d1_rep
                .subsystems
                .iter()
                .map(|s| s.symbol_count)
                .sum::<u32>(),
            10
        );
    }

    #[test]
    fn merge_with_delta_reflects_new_boundary_edge_and_tombstone() {
        let base = sample_base_architecture();
        let overrides = DeltaArchitectureOverrides {
            file_subsystems: vec![DeltaFileSubsystemRecord {
                path: "api/handler.ts".to_string(),
                subsystem_id: "api".to_string(),
                layer_name: "api".to_string(),
                is_entry_point: true,
                symbol_count: 5,
            }],
            subsystem_edges: vec![DeltaSubsystemEdgeRecord {
                path: "api/handler.ts".to_string(),
                source_subsystem: "api".to_string(),
                target_subsystem: "store".to_string(),
                source_file: "api/handler.ts".to_string(),
                target_file: "store/db.ts".to_string(),
            }],
            tombstoned_paths: vec!["core/domain/model.ts".to_string()],
            dirty_paths: vec![
                "api/handler.ts".to_string(),
                "core/domain/model.ts".to_string(),
            ],
        };

        let merged = merge_architecture_with_delta(base, &overrides, &[], &[]);
        // Tombstoned sole file in `core/domain` removes both leaf and its now-empty `core` ancestor.
        assert!(!merged
            .subsystems
            .iter()
            .any(|s| s.subsystem_id == "core/domain" || s.subsystem_id == "core"));
        // New cross-subsystem edge `api -> store` appears immediately.
        assert!(merged
            .edges
            .iter()
            .any(|e| e.source_subsystem == "api" && e.target_subsystem == "store"));
        // Old edges into tombstoned `core/domain` and `core` are removed.
        assert!(!merged
            .edges
            .iter()
            .any(|e| e.target_subsystem == "core/domain" || e.target_subsystem == "core"));
    }

    #[test]
    fn merge_with_delta_updates_nested_leaf_and_every_ancestor_rollup() {
        let base = sample_base_architecture();
        // Add a new file in a deep nested directory `core/engine/v2/run.ts` with
        // an import edge to `store/db.ts`.
        let overrides = DeltaArchitectureOverrides {
            file_subsystems: vec![DeltaFileSubsystemRecord {
                path: "core/engine/v2/run.ts".to_string(),
                subsystem_id: "core/engine/v2".to_string(),
                layer_name: "core".to_string(),
                is_entry_point: true,
                symbol_count: 10,
            }],
            subsystem_edges: vec![DeltaSubsystemEdgeRecord {
                path: "core/engine/v2/run.ts".to_string(),
                source_subsystem: "core/engine/v2".to_string(),
                target_subsystem: "store".to_string(),
                source_file: "core/engine/v2/run.ts".to_string(),
                target_file: "store/db.ts".to_string(),
            }],
            tombstoned_paths: Vec::new(),
            dirty_paths: vec!["core/engine/v2/run.ts".to_string()],
        };

        let merged = merge_architecture_with_delta(base, &overrides, &[], &[]);

        // Leaf and every ancestor (`core/engine`, `core`) exist with updated rollups.
        let leaf = merged
            .subsystems
            .iter()
            .find(|s| s.subsystem_id == "core/engine/v2")
            .expect("new nested leaf");
        assert!(leaf.is_leaf);
        assert_eq!(leaf.file_count, 1);
        assert_eq!(leaf.symbol_count, 10);

        let mid = merged
            .subsystems
            .iter()
            .find(|s| s.subsystem_id == "core/engine")
            .expect("core/engine ancestor");
        assert!(!mid.is_leaf);
        assert_eq!(mid.file_count, 1);
        assert_eq!(mid.symbol_count, 10);
        assert_eq!(mid.parent_id.as_deref(), Some("core"));

        let root = merged
            .subsystems
            .iter()
            .find(|s| s.subsystem_id == "core")
            .expect("core root ancestor");
        assert!(!root.is_leaf);
        assert_eq!(root.file_count, 2); // core/domain (1) + core/engine/v2 (1)
        assert_eq!(root.symbol_count, 16); // 6 + 10
        assert_eq!(root.entry_points, vec!["core/engine/v2/run.ts"]);

        // Rolled-up edge `core -> store` appears at depth=0 alongside `api -> core`.
        let d0 = build_architecture_report(
            merged,
            &ArchitectureQuery {
                depth: Some(0),
                budget: 2000,
                ..Default::default()
            },
        );
        assert_eq!(d0.subsystems.iter().map(|s| s.file_count).sum::<u32>(), 4);
        assert!(d0
            .edges
            .iter()
            .any(|e| e.source_subsystem == "core" && e.target_subsystem == "store"));
    }
}
