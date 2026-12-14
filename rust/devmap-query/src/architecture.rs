//! Query-time architectural projection over live generation files, edges, and
//! `StackedStore` delta overlays.
//!
//! Computes subsystems, inferred architectural layers, entry points, and
//! cross-subsystem dependencies on demand without requiring a SQLite schema
//! migration or writing derived tables to `delta.sqlite`.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use devmap_analyze::model::CommunityReport;
use devmap_store::Store;
use serde::{Deserialize, Serialize};

use crate::artifacts::file_area;
use crate::cancel::Cancel;
use crate::engine::{BYTES_PER_TOKEN, MAX_TOKEN_BUDGET};
use crate::manifest::is_entry_root;
use crate::model::{Budget, IndexState, RecoveryAction, SourceFreshness};
use crate::stacked::StackedStore;

/// Maximum live files examined during a cold architectural projection before
/// explicitly truncating and attaching a caveat.
pub const MAX_PROJECTION_FILES: usize = 100_000;

/// Maximum edges examined during a cold architectural projection before
/// explicitly truncating and attaching a caveat.
pub const MAX_PROJECTION_EDGES: usize = 500_000;

const SUBSYSTEM_NEIGHBOR_CAP: usize = 32;
const SUBSYSTEM_HANDOFF_CAP: usize = 16;
const ENTRY_POINTS_PER_SUBSYSTEM_CAP: usize = 8;
const SAMPLE_HANDOFFS_PER_EDGE_CAP: usize = 4;
const CANCEL_CHECK_STRIDE: usize = 4_096;

/// Canonical architectural layer ordering from outermost entry/presentation
/// down to foundational data/shared layers, followed by tests, config, and
/// unclassified subsystems.
pub const LAYER_ORDER: &[&str] = &[
    "entry",
    "presentation",
    "api",
    "application",
    "domain",
    "data",
    "infrastructure",
    "shared",
    "tests",
    "config",
    "other",
];

/// Deterministic sort rank for a canonical layer name.
pub fn layer_rank(layer: &str) -> usize {
    LAYER_ORDER
        .iter()
        .position(|candidate| candidate.eq_ignore_ascii_case(layer))
        .unwrap_or(LAYER_ORDER.len())
}

/// Filter and budget parameters for an architectural query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchitectureFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subsystem: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
    #[serde(default = "default_architecture_budget")]
    pub budget: u32,
}

fn default_architecture_budget() -> u32 {
    Budget::ARCHITECTURE
}

impl Default for ArchitectureFilter {
    fn default() -> Self {
        Self {
            subsystem: None,
            layer: None,
            budget: Budget::ARCHITECTURE,
        }
    }
}

/// Summary of one inferred architectural layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerSummary {
    pub layer: String,
    pub subsystem_count: usize,
    pub file_count: usize,
    pub subsystems: Vec<String>,
}

/// One projected subsystem (directory area).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArchitectureSubsystem {
    pub area: String,
    pub layer: String,
    pub file_count: usize,
    pub languages: Vec<String>,
    pub entry_points: Vec<String>,
    pub neighbors: Vec<String>,
    pub handoff_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub community_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_cohesion: Option<f32>,
}

/// Directed coupling between two subsystems.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossSubsystemEdge {
    pub from: String,
    pub to: String,
    pub edge_count: usize,
    pub sample_handoffs: Vec<String>,
}

/// Full unfiltered architectural projection for a `(generation_id, delta)`
/// state. Safe to cache in memory and filter cheaply per request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArchitectureProjection {
    pub generation_id: Option<u32>,
    pub layers: Vec<LayerSummary>,
    pub subsystems: Vec<ArchitectureSubsystem>,
    pub cross_subsystem_edges: Vec<CrossSubsystemEdge>,
    pub total_files: usize,
    pub total_edges: usize,
    pub projection_truncated: bool,
    pub caveats: Vec<String>,
    pub used_stored_communities: bool,
    pub delta_applied: bool,
}

/// Filtered, token-budgeted architectural query response carrying standard
/// DevMap envelope fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArchitectureResponse {
    #[serde(default)]
    pub index_state: IndexState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_action: Option<RecoveryAction>,
    pub source_freshness: SourceFreshness,
    pub generation_id: Option<u32>,
    pub layers: Vec<LayerSummary>,
    pub subsystems: Vec<ArchitectureSubsystem>,
    pub cross_subsystem_edges: Vec<CrossSubsystemEdge>,
    pub shown: u32,
    pub hidden: u32,
    pub total: u32,
    pub truncated: bool,
    pub edges_shown: u32,
    pub edges_total: u32,
    pub edges_truncated: bool,
    pub budget_used: u32,
    pub budget_limit: u32,
    pub used_stored_communities: bool,
    pub delta_applied: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl ArchitectureProjection {
    /// Filter and token-budget a cached or freshly computed projection.
    pub fn query(
        &self,
        filter: &ArchitectureFilter,
        source_freshness: SourceFreshness,
    ) -> ArchitectureResponse {
        let budget_limit = filter.budget.clamp(1, MAX_TOKEN_BUDGET);
        let subsystem_filter = filter
            .subsystem
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.replace('\\', "/").trim_matches('/').to_ascii_lowercase());
        let layer_filter = filter
            .layer
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);

        let matched_subsystems: Vec<&ArchitectureSubsystem> = self
            .subsystems
            .iter()
            .filter(|sub| {
                if let Some(ref wanted_layer) = layer_filter {
                    if !sub.layer.eq_ignore_ascii_case(wanted_layer) {
                        return false;
                    }
                }
                if let Some(ref wanted_sub) = subsystem_filter {
                    let area_lower = sub.area.to_ascii_lowercase();
                    let matches_area = area_lower == *wanted_sub
                        || area_lower.starts_with(&format!("{wanted_sub}/"))
                        || area_lower.contains(wanted_sub.as_str());
                    if !matches_area {
                        return false;
                    }
                }
                true
            })
            .collect();

        let matched_areas: BTreeSet<&str> = matched_subsystems
            .iter()
            .map(|sub| sub.area.as_str())
            .collect();

        let matched_edges: Vec<&CrossSubsystemEdge> =
            if subsystem_filter.is_some() || layer_filter.is_some() {
                self.cross_subsystem_edges
                    .iter()
                    .filter(|edge| {
                        matched_areas.contains(edge.from.as_str())
                            || matched_areas.contains(edge.to.as_str())
                    })
                    .collect()
            } else {
                self.cross_subsystem_edges.iter().collect()
            };

        // Reserve up to 30% of the budget for cross-subsystem edges when edges
        // are present, returning any unused edge budget to subsystems.
        let edge_reserve = if matched_edges.is_empty() {
            0
        } else {
            (budget_limit * 3 / 10).max(1)
        };
        let subsystem_budget = budget_limit.saturating_sub(edge_reserve).max(1);

        let mut shown_subsystems = Vec::new();
        let mut budget_used: u32 = 0;
        for sub in &matched_subsystems {
            let cost = subsystem_tokens(sub);
            if !shown_subsystems.is_empty() && budget_used.saturating_add(cost) > subsystem_budget {
                break;
            }
            if shown_subsystems.is_empty() && cost > budget_limit {
                // Always admit at least one matched item if budget > 0 so the
                // caller sees the top match alongside an honest truncation count,
                // unless budget is strictly smaller than one item's cost and we
                // still record budget_used = cost.
                shown_subsystems.push((*sub).clone());
                budget_used = budget_used.saturating_add(cost);
                break;
            }
            shown_subsystems.push((*sub).clone());
            budget_used = budget_used.saturating_add(cost);
        }

        let remaining_for_edges = budget_limit.saturating_sub(budget_used);
        let mut shown_edges = Vec::new();
        let mut edge_budget_used: u32 = 0;
        for edge in &matched_edges {
            let cost = edge_tokens(edge);
            if edge_budget_used.saturating_add(cost) > remaining_for_edges {
                break;
            }
            shown_edges.push((*edge).clone());
            edge_budget_used = edge_budget_used.saturating_add(cost);
        }
        budget_used = budget_used.saturating_add(edge_budget_used);

        // If edges left unused budget and subsystems were cut, fill remaining
        // budget with additional subsystems.
        while shown_subsystems.len() < matched_subsystems.len() {
            let next = matched_subsystems[shown_subsystems.len()];
            let cost = subsystem_tokens(next);
            if budget_used.saturating_add(cost) > budget_limit {
                break;
            }
            shown_subsystems.push(next.clone());
            budget_used = budget_used.saturating_add(cost);
        }

        let total = matched_subsystems.len() as u32;
        let shown = shown_subsystems.len() as u32;
        let hidden = total.saturating_sub(shown);
        let edges_total = matched_edges.len() as u32;
        let edges_shown = shown_edges.len() as u32;
        let edges_truncated = edges_shown < edges_total;
        let truncated = hidden > 0 || edges_truncated || self.projection_truncated;

        let layers = summarize_layers(&matched_subsystems, &shown_subsystems);

        let mut notes = self.caveats.clone();
        if self.generation_id.is_none() {
            notes.push("no indexed generation exists yet; run `devmap build` first".to_string());
        }
        if hidden > 0 {
            notes.push(format!(
                "showing {shown} of {total} subsystems within budget {budget_limit}; raise budget or filter by subsystem/layer"
            ));
        }
        if edges_truncated {
            notes.push(format!(
                "showing {edges_shown} of {edges_total} cross-subsystem edges within budget {budget_limit}"
            ));
        }
        let note = if notes.is_empty() {
            None
        } else {
            Some(notes.join("; "))
        };

        ArchitectureResponse {
            index_state: IndexState::Ready,
            recovery_action: None,
            source_freshness,
            generation_id: self.generation_id,
            layers,
            subsystems: shown_subsystems,
            cross_subsystem_edges: shown_edges,
            shown,
            hidden,
            total,
            truncated,
            edges_shown,
            edges_total,
            edges_truncated,
            budget_used,
            budget_limit,
            used_stored_communities: self.used_stored_communities,
            delta_applied: self.delta_applied,
            note,
        }
    }
}

/// Project architectural layers, subsystems, entry points, and cross-subsystem
/// edges from live generation files, edges, and optional `StackedStore` delta
/// rows.
pub fn project_architecture(
    store: &Store,
    stacked: Option<&StackedStore>,
    cancel: &Cancel,
) -> Result<ArchitectureProjection> {
    let delta_applied = stacked.is_some_and(StackedStore::has_delta_changes);

    let scope_inputs = match stacked {
        Some(stacked) => stacked.all_indexed_files()?,
        None => store.latest_scope_inputs()?,
    };
    let Some((generation_id, _root, mut indexed_files)) = scope_inputs else {
        return Ok(ArchitectureProjection {
            generation_id: None,
            layers: Vec::new(),
            subsystems: Vec::new(),
            cross_subsystem_edges: Vec::new(),
            total_files: 0,
            total_edges: 0,
            projection_truncated: false,
            caveats: Vec::new(),
            used_stored_communities: false,
            delta_applied,
        });
    };

    let mut projection_truncated = false;
    let mut caveats = Vec::new();
    let total_files = indexed_files.len();
    if indexed_files.len() > MAX_PROJECTION_FILES {
        indexed_files.sort_by(|a, b| a.0.cmp(&b.0));
        indexed_files.truncate(MAX_PROJECTION_FILES);
        projection_truncated = true;
        caveats.push(format!(
            "cold projection capped at {MAX_PROJECTION_FILES} of {total_files} indexed files"
        ));
    }

    // Collect entry roots from delta extractions when available, plus path
    // heuristics for all live files.
    let delta_entry_roots: BTreeSet<&str> = stacked
        .map(|s| {
            s.overlay()
                .added_extractions
                .iter()
                .filter(|(_, ext)| is_entry_root(ext))
                .map(|(path, _)| path.as_str())
                .collect()
        })
        .unwrap_or_default();

    struct AreaAccumulator {
        files: Vec<String>,
        languages: BTreeSet<String>,
        entry_points: BTreeSet<String>,
    }

    let mut areas: BTreeMap<String, AreaAccumulator> = BTreeMap::new();
    let mut file_to_area: BTreeMap<String, String> = BTreeMap::new();

    for (idx, (path, language)) in indexed_files.into_iter().enumerate() {
        if idx.is_multiple_of(CANCEL_CHECK_STRIDE) {
            cancel.check()?;
        }
        let area = file_area(&path);
        let acc = areas
            .entry(area.clone())
            .or_insert_with(|| AreaAccumulator {
                files: Vec::new(),
                languages: BTreeSet::new(),
                entry_points: BTreeSet::new(),
            });
        if !language.is_empty() && language != "unknown" {
            acc.languages.insert(language);
        }
        if delta_entry_roots.contains(path.as_str()) || is_entry_point_path(&path) {
            acc.entry_points.insert(path.clone());
        }
        acc.files.push(path.clone());
        file_to_area.insert(path, area);
    }

    // Optional targeted read of $.communities only when no delta files are dirty.
    let mut used_stored_communities = false;
    let mut area_communities: BTreeMap<String, (usize, f64)> = BTreeMap::new();
    if !delta_applied {
        if let Ok(Some(communities)) = store.communities_in_generation(generation_id) {
            if !communities.is_empty() {
                used_stored_communities = true;
                attach_communities_to_areas(&communities, &file_to_area, &mut area_communities);
            }
        }
    }

    // Read live edges (base or stacked merged edges).
    let edge_data = match stacked {
        Some(stacked) => stacked.generation_edges_with_id(cancel)?,
        None => store.generation_edges_with_id()?,
    };

    let mut total_edges = 0usize;
    let mut edge_counts: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut edge_handoffs: BTreeMap<(String, String), BTreeMap<(String, String), usize>> =
        BTreeMap::new();
    let mut inbound_by_area: BTreeMap<String, usize> = BTreeMap::new();
    let mut outbound_by_area: BTreeMap<String, usize> = BTreeMap::new();

    if let Some((_edge_gen, edge_index)) = edge_data {
        total_edges = edge_index.len();
        let edge_limit = total_edges.min(MAX_PROJECTION_EDGES);
        if total_edges > MAX_PROJECTION_EDGES {
            projection_truncated = true;
            caveats.push(format!(
                "cold projection capped at {MAX_PROJECTION_EDGES} of {total_edges} graph edges"
            ));
        }

        for id in 0..edge_limit as u32 {
            if (id as usize).is_multiple_of(CANCEL_CHECK_STRIDE) {
                cancel.check()?;
            }
            let source_file = edge_index.source_file(id);
            let target_file = edge_index.target_file(id);
            let (Some(source_area), Some(target_area)) =
                (file_to_area.get(source_file), file_to_area.get(target_file))
            else {
                continue;
            };
            if source_area == target_area {
                continue;
            }
            let pair = (source_area.clone(), target_area.clone());
            *edge_counts.entry(pair.clone()).or_insert(0) += 1;
            *outbound_by_area.entry(source_area.clone()).or_insert(0) += 1;
            *inbound_by_area.entry(target_area.clone()).or_insert(0) += 1;

            let handoffs = edge_handoffs.entry(pair).or_default();
            // Bound per-pair handoff map to keep memory bounded on dense repos.
            if handoffs.len() < SUBSYSTEM_HANDOFF_CAP * 4
                || handoffs.contains_key(&(source_file.to_string(), target_file.to_string()))
            {
                *handoffs
                    .entry((source_file.to_string(), target_file.to_string()))
                    .or_insert(0) += 1;
            }
        }
    }

    // Build per-area neighbor and handoff rankings.
    let mut neighbors_by_area: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    let mut handoffs_by_area: BTreeMap<String, BTreeMap<(String, String), usize>> = BTreeMap::new();
    let mut cross_subsystem_edges = Vec::with_capacity(edge_counts.len());

    for ((from, to), count) in &edge_counts {
        *neighbors_by_area
            .entry(from.clone())
            .or_default()
            .entry(to.clone())
            .or_insert(0) += *count;
        *neighbors_by_area
            .entry(to.clone())
            .or_default()
            .entry(from.clone())
            .or_insert(0) += *count;

        let mut ranked_pairs: Vec<(&(String, String), &usize)> = edge_handoffs
            .get(&(from.clone(), to.clone()))
            .map(|m| m.iter().collect())
            .unwrap_or_default();
        ranked_pairs.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));

        let sample_handoffs: Vec<String> = ranked_pairs
            .iter()
            .take(SAMPLE_HANDOFFS_PER_EDGE_CAP)
            .map(|((src, dst), _)| format!("{src} -> {dst}"))
            .collect();

        for ((src, dst), pair_count) in ranked_pairs.into_iter().take(SUBSYSTEM_HANDOFF_CAP) {
            *handoffs_by_area
                .entry(from.clone())
                .or_default()
                .entry((src.clone(), dst.clone()))
                .or_insert(0) += *pair_count;
        }

        cross_subsystem_edges.push(CrossSubsystemEdge {
            from: from.clone(),
            to: to.clone(),
            edge_count: *count,
            sample_handoffs,
        });
    }

    cross_subsystem_edges.sort_by(|a, b| {
        b.edge_count
            .cmp(&a.edge_count)
            .then_with(|| a.from.cmp(&b.from))
            .then_with(|| a.to.cmp(&b.to))
    });

    let mut subsystems = Vec::with_capacity(areas.len());
    for (area, mut acc) in areas {
        acc.files.sort();
        let inbound = inbound_by_area.get(&area).copied().unwrap_or(0);
        let outbound = outbound_by_area.get(&area).copied().unwrap_or(0);
        let layer = infer_subsystem_layer(
            &area,
            &acc.files,
            !acc.entry_points.is_empty(),
            inbound,
            outbound,
        );

        let mut ranked_neighbors: Vec<(&String, &usize)> = neighbors_by_area
            .get(&area)
            .map(|m| m.iter().collect())
            .unwrap_or_default();
        ranked_neighbors.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        let neighbors: Vec<String> = ranked_neighbors
            .into_iter()
            .take(SUBSYSTEM_NEIGHBOR_CAP)
            .map(|(name, _)| name.clone())
            .collect();

        let mut ranked_handoffs: Vec<(&(String, String), &usize)> = handoffs_by_area
            .get(&area)
            .map(|m| m.iter().collect())
            .unwrap_or_default();
        ranked_handoffs.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        let handoff_paths: Vec<String> = ranked_handoffs
            .into_iter()
            .take(SUBSYSTEM_HANDOFF_CAP)
            .map(|((src, dst), _)| format!("{src} -> {dst}"))
            .collect();

        let entry_points: Vec<String> = acc
            .entry_points
            .into_iter()
            .take(ENTRY_POINTS_PER_SUBSYSTEM_CAP)
            .collect();

        let (community_count, avg_cohesion) = match area_communities.get(&area) {
            Some(&(count, sum)) if count > 0 => (Some(count), Some((sum / count as f64) as f32)),
            _ => (None, None),
        };

        subsystems.push(ArchitectureSubsystem {
            area,
            layer: layer.to_string(),
            file_count: acc.files.len(),
            languages: acc.languages.into_iter().collect(),
            entry_points,
            neighbors,
            handoff_paths,
            community_count,
            avg_cohesion,
        });
    }

    // Deterministic ranking: largest subsystems first, then by layer rank and area name.
    subsystems.sort_by(|a, b| {
        b.file_count
            .cmp(&a.file_count)
            .then_with(|| layer_rank(&a.layer).cmp(&layer_rank(&b.layer)))
            .then_with(|| a.area.cmp(&b.area))
    });

    let all_refs: Vec<&ArchitectureSubsystem> = subsystems.iter().collect();
    let layers = summarize_layers(&all_refs, &subsystems);

    Ok(ArchitectureProjection {
        generation_id: Some(generation_id),
        layers,
        subsystems,
        cross_subsystem_edges,
        total_files,
        total_edges,
        projection_truncated,
        caveats,
        used_stored_communities,
        delta_applied,
    })
}

fn attach_communities_to_areas(
    communities: &[CommunityReport],
    file_to_area: &BTreeMap<String, String>,
    area_communities: &mut BTreeMap<String, (usize, f64)>,
) {
    for community in communities {
        let mut touched_areas: BTreeSet<&str> = BTreeSet::new();
        for member in &community.members {
            if let Some(area) = file_to_area.get(member.as_str()) {
                touched_areas.insert(area.as_str());
            } else {
                let fallback = file_area(member);
                if file_to_area.values().any(|a| a == &fallback) {
                    let entry = area_communities.entry(fallback).or_insert((0, 0.0));
                    entry.0 += 1;
                    entry.1 += f64::from(community.cohesion_score);
                }
            }
        }
        for area in touched_areas {
            let entry = area_communities.entry(area.to_string()).or_insert((0, 0.0));
            entry.0 += 1;
            entry.1 += f64::from(community.cohesion_score);
        }
    }
}

fn summarize_layers(
    matched: &[&ArchitectureSubsystem],
    shown: &[ArchitectureSubsystem],
) -> Vec<LayerSummary> {
    let mut by_layer: BTreeMap<&str, (usize, usize, Vec<String>)> = BTreeMap::new();
    for sub in matched {
        let entry = by_layer
            .entry(sub.layer.as_str())
            .or_insert_with(|| (0, 0, Vec::new()));
        entry.0 += 1;
        entry.1 += sub.file_count;
    }
    for sub in shown {
        if let Some(entry) = by_layer.get_mut(sub.layer.as_str()) {
            entry.2.push(sub.area.clone());
        }
    }

    let mut layers: Vec<LayerSummary> = by_layer
        .into_iter()
        .map(
            |(layer, (subsystem_count, file_count, subsystems))| LayerSummary {
                layer: layer.to_string(),
                subsystem_count,
                file_count,
                subsystems,
            },
        )
        .collect();
    layers.sort_by(|a, b| {
        layer_rank(&a.layer)
            .cmp(&layer_rank(&b.layer))
            .then_with(|| a.layer.cmp(&b.layer))
    });
    layers
}

fn is_entry_point_path(path: &str) -> bool {
    let lowered =
        format!("/{}", path.replace('\\', "/").trim_start_matches('/')).to_ascii_lowercase();
    if is_test_like_path(&lowered) {
        return false;
    }
    let file_name = lowered.rsplit('/').next().unwrap_or("");
    matches!(
        file_name,
        "main.rs"
            | "main.py"
            | "main.go"
            | "main.ts"
            | "main.tsx"
            | "main.js"
            | "main.jsx"
            | "__main__.py"
            | "index.ts"
            | "index.tsx"
            | "index.js"
            | "index.jsx"
            | "server.rs"
            | "server.ts"
            | "server.js"
            | "server.py"
            | "app.ts"
            | "app.tsx"
            | "app.js"
            | "app.py"
            | "cli.rs"
            | "cli.py"
            | "cli.ts"
    ) || lowered.contains("/cmd/")
        || lowered.contains("/bin/")
}

fn is_test_like_path(lowered_slash_path: &str) -> bool {
    lowered_slash_path.contains("/tests/")
        || lowered_slash_path.contains("/test/")
        || lowered_slash_path.contains("/__tests__/")
        || lowered_slash_path.contains("/testdata/")
        || lowered_slash_path.contains("/fixtures/")
        || lowered_slash_path.contains("/spec/")
        || lowered_slash_path.contains("/benchmarks/")
        || lowered_slash_path.contains("/fuzz/")
        || lowered_slash_path.ends_with("_test.rs")
        || lowered_slash_path.ends_with("_tests.rs")
        || lowered_slash_path.ends_with("_test.go")
        || lowered_slash_path.ends_with("_test.py")
        || lowered_slash_path.ends_with(".test.ts")
        || lowered_slash_path.ends_with(".test.tsx")
        || lowered_slash_path.ends_with(".test.js")
        || lowered_slash_path.ends_with(".spec.ts")
        || lowered_slash_path.ends_with(".spec.js")
}

/// Infer an architectural layer from a subsystem directory path alone.
fn layer_from_area_segments(area: &str) -> Option<&'static str> {
    let normalized = area.replace('\\', "/").to_ascii_lowercase();
    let segments: Vec<&str> = normalized
        .split('/')
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .collect();

    // Check most-specific / overriding categories first (tests, config).
    for seg in &segments {
        if matches!(
            *seg,
            "tests"
                | "test"
                | "__tests__"
                | "testdata"
                | "fixtures"
                | "benchmarks"
                | "fuzz"
                | "e2e"
                | "specs"
        ) || seg.ends_with("-tests")
            || seg.ends_with("_tests")
        {
            return Some("tests");
        }
    }
    for seg in &segments {
        if matches!(
            *seg,
            "config"
                | "configs"
                | "scripts"
                | "tools"
                | "docs"
                | "doc"
                | "deploy"
                | "docker"
                | "k8s"
                | "terraform"
                | ".github"
                | "migrations"
        ) {
            return Some("config");
        }
    }

    // Walk segments from most-specific (rightmost) to outermost so
    // `rust/devmap-cli/src/commands` resolves to `entry` and
    // `rust/devmap-store/src/db` resolves to `data`.
    for seg in segments.iter().rev() {
        if *seg == "src"
            || *seg == "pkg"
            || *seg == "internal"
            || *seg == "rust"
            || *seg == "backend"
        {
            continue;
        }
        if let Some(layer) = classify_segment(seg) {
            return Some(layer);
        }
    }
    None
}

fn classify_segment(seg: &str) -> Option<&'static str> {
    // Exact or hyphen/underscore-token matching.
    let tokens: Vec<&str> = seg.split(['-', '_']).collect();
    let has = |needle: &str| seg == needle || tokens.contains(&needle);

    if has("cli")
        || has("cmd")
        || has("bin")
        || has("commands")
        || has("entrypoint")
        || has("entry")
    {
        return Some("entry");
    }
    if has("ui")
        || has("frontend")
        || has("web")
        || has("views")
        || has("view")
        || has("components")
        || has("pages")
        || has("templates")
        || has("html")
        || has("viz")
    {
        return Some("presentation");
    }
    if has("api")
        || has("routes")
        || has("route")
        || has("router")
        || has("handlers")
        || has("handler")
        || has("controllers")
        || has("controller")
        || has("endpoints")
        || has("http")
        || has("grpc")
        || has("rpc")
        || has("mcp")
        || has("serve")
        || has("server")
        || has("protocol")
        || has("protocols")
    {
        return Some("api");
    }
    if has("store")
        || has("db")
        || has("database")
        || has("storage")
        || has("persistence")
        || has("cache")
        || has("sql")
        || has("sqlite")
        || has("schema")
        || has("repositories")
        || has("repository")
        || has("csr")
        || has("delta")
    {
        return Some("data");
    }
    if has("service")
        || has("services")
        || has("query")
        || has("engine")
        || has("orchestrator")
        || has("workflow")
        || has("workflows")
        || has("pipeline")
        || has("usecases")
        || has("application")
        || has("app")
    {
        return Some("application");
    }
    if has("domain")
        || has("core")
        || has("model")
        || has("models")
        || has("entities")
        || has("analyze")
        || has("resolve")
        || has("extract")
        || has("policy")
        || has("rules")
        || has("types")
    {
        return Some("domain");
    }
    if has("infra")
        || has("infrastructure")
        || has("runtime")
        || has("platform")
        || has("adapters")
        || has("drivers")
        || has("hooks")
        || has("hook")
        || has("watcher")
        || has("telemetry")
        || has("logging")
        || has("net")
        || has("fs")
        || has("proc")
    {
        return Some("infrastructure");
    }
    if has("shared")
        || has("common")
        || has("utils")
        || has("util")
        || has("helpers")
        || has("support")
        || has("lib")
        || has("redact")
        || has("glob")
        || has("evidence")
    {
        return Some("shared");
    }
    None
}

/// Infer the architectural layer for a subsystem from its area path, contained
/// files, entry-point presence, and cross-subsystem dependency direction.
pub fn infer_subsystem_layer(
    area: &str,
    files: &[String],
    has_entry_points: bool,
    inbound_edges: usize,
    outbound_edges: usize,
) -> &'static str {
    if let Some(layer) = layer_from_area_segments(area) {
        return layer;
    }

    // Fall back to majority vote over file-level hints.
    let mut votes: BTreeMap<&'static str, usize> = BTreeMap::new();
    for path in files {
        let lowered =
            format!("/{}", path.replace('\\', "/").trim_start_matches('/')).to_ascii_lowercase();
        let vote = if is_test_like_path(&lowered) {
            Some("tests")
        } else if lowered.contains("/routes")
            || lowered.contains("/router")
            || lowered.contains("/handler")
            || lowered.contains("/controller")
            || lowered.contains("/api/")
            || lowered.contains("/endpoints")
        {
            Some("api")
        } else if lowered.contains("/store")
            || lowered.contains("/db/")
            || lowered.contains("/schema")
            || lowered.contains("/migrations/")
        {
            Some("data")
        } else if lowered.contains("/service")
            || lowered.contains("/engine")
            || lowered.contains("/query")
        {
            Some("application")
        } else if lowered.contains("/model") || lowered.contains("/domain") {
            Some("domain")
        } else if lowered.contains("/config")
            || lowered.ends_with(".toml")
            || lowered.ends_with(".yaml")
            || lowered.ends_with(".yml")
            || lowered.ends_with(".json")
        {
            Some("config")
        } else {
            None
        };
        if let Some(layer) = vote {
            *votes.entry(layer).or_insert(0) += 1;
        }
    }
    if let Some((best_layer, _)) = votes.into_iter().max_by(|a, b| {
        a.1.cmp(&b.1)
            .then_with(|| layer_rank(b.0).cmp(&layer_rank(a.0)))
    }) {
        return best_layer;
    }

    if has_entry_points {
        return "entry";
    }
    if outbound_edges > 0 && inbound_edges == 0 {
        return "application";
    }
    if inbound_edges > 0 && outbound_edges == 0 {
        return "shared";
    }
    "other"
}

/// Infer an architectural layer for a subsystem entry in `repo_map.json` when
/// rendering `agent_reference.md`.
pub fn infer_layer_for_guide_subsystem(
    area: &str,
    explicit_layer: Option<&str>,
    role_file_counts: Option<&serde_json::Map<String, serde_json::Value>>,
) -> &'static str {
    if let Some(explicit) = explicit_layer {
        if let Some(canonical) = LAYER_ORDER
            .iter()
            .find(|layer| layer.eq_ignore_ascii_case(explicit.trim()))
        {
            return canonical;
        }
    }
    if let Some(layer) = layer_from_area_segments(area) {
        return layer;
    }
    if let Some(counts) = role_file_counts {
        let count_of = |role: &str| {
            counts
                .get(role)
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0)
        };
        let candidates = [
            ("entry", count_of("entry")),
            ("api", count_of("api")),
            ("application", count_of("services")),
            ("domain", count_of("models")),
            ("data", count_of("migrations")),
            ("tests", count_of("tests")),
            ("config", count_of("config") + count_of("docs")),
        ];
        if let Some((layer, count)) = candidates.into_iter().max_by_key(|(_, c)| *c) {
            if count > 0 {
                return layer;
            }
        }
    }
    "other"
}

fn subsystem_tokens(sub: &ArchitectureSubsystem) -> u32 {
    let bpt = BYTES_PER_TOKEN as usize;
    let bytes = sub.area.len()
        + sub.layer.len()
        + sub.languages.iter().map(String::len).sum::<usize>()
        + sub.entry_points.iter().map(String::len).sum::<usize>()
        + sub.neighbors.iter().map(String::len).sum::<usize>()
        + sub.handoff_paths.iter().map(String::len).sum::<usize>()
        + 96;
    bytes.div_ceil(bpt).max(1) as u32
}

fn edge_tokens(edge: &CrossSubsystemEdge) -> u32 {
    let bpt = BYTES_PER_TOKEN as usize;
    let bytes = edge.from.len()
        + edge.to.len()
        + edge.sample_handoffs.iter().map(String::len).sum::<usize>()
        + 48;
    bytes.div_ceil(bpt).max(1) as u32
}

#[cfg(all(test, feature = "parse"))]
mod tests {
    use super::*;
    use devmap_analyze::analyze;
    use devmap_extract::extract_file;
    use devmap_resolve::Resolver;

    fn build_sample_store() -> Store {
        let store = Store::open_in_memory().expect("open in-memory store");
        let extractions = vec![
            extract_file(
                "src/api/routes.ts",
                "import { getUser } from '../services/user_service';\nexport function handleGet() { return getUser(); }\n",
            ),
            extract_file(
                "src/services/user_service.ts",
                "import { loadUser } from '../store/user_repo';\nexport function getUser() { return loadUser(); }\n",
            ),
            extract_file(
                "src/store/user_repo.ts",
                "export function loadUser() { return { id: 1 }; }\n",
            ),
            extract_file(
                "tests/routes.test.ts",
                "import { handleGet } from '../src/api/routes';\nexport function testHandle() { return handleGet(); }\n",
            ),
        ];
        let mut resolver = Resolver::new();
        resolver.index_extractions(&extractions);
        let resolution = resolver
            .resolve_all(&extractions)
            .expect("resolve extractions");
        let analysis = analyze(&extractions, &resolution);
        store
            .save_generation(&extractions, &resolution, &analysis)
            .expect("save generation");
        store
    }

    #[test]
    fn projects_layers_subsystems_and_cross_subsystem_edges() {
        let store = build_sample_store();
        let projection =
            project_architecture(&store, None, &Cancel::new()).expect("project architecture");
        assert_eq!(projection.generation_id, Some(1));
        assert!(!projection.delta_applied);
        assert!(projection.used_stored_communities);
        assert_eq!(projection.total_files, 4);

        let by_area: BTreeMap<&str, &ArchitectureSubsystem> = projection
            .subsystems
            .iter()
            .map(|s| (s.area.as_str(), s))
            .collect();
        assert_eq!(by_area["src/api"].layer, "api");
        assert_eq!(by_area["src/services"].layer, "application");
        assert_eq!(by_area["src/store"].layer, "data");
        assert_eq!(by_area["tests"].layer, "tests");

        assert!(
            projection
                .cross_subsystem_edges
                .iter()
                .any(|e| e.from == "src/api" && e.to == "src/services"),
            "expected api -> services edge, got {:?}",
            projection.cross_subsystem_edges
        );
        assert!(
            projection
                .cross_subsystem_edges
                .iter()
                .any(|e| e.from == "src/services" && e.to == "src/store"),
            "expected services -> store edge, got {:?}",
            projection.cross_subsystem_edges
        );
    }

    #[test]
    fn query_filters_by_layer_subsystem_and_budget() {
        let store = build_sample_store();
        let projection =
            project_architecture(&store, None, &Cancel::new()).expect("project architecture");

        let api_only = projection.query(
            &ArchitectureFilter {
                subsystem: None,
                layer: Some("api".to_string()),
                budget: 2000,
            },
            SourceFreshness::verified(true, 1),
        );
        assert_eq!(api_only.total, 1);
        assert_eq!(api_only.shown, 1);
        assert!(!api_only.truncated);
        assert_eq!(api_only.subsystems[0].area, "src/api");

        let tight_budget = projection.query(
            &ArchitectureFilter {
                subsystem: None,
                layer: None,
                budget: 25,
            },
            SourceFreshness::verified(true, 1),
        );
        assert_eq!(tight_budget.total, 4);
        assert!(tight_budget.shown < tight_budget.total);
        assert!(tight_budget.truncated);
        assert_eq!(tight_budget.shown + tight_budget.hidden, tight_budget.total);
    }
}
