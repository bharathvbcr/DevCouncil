//! Deterministic containment hierarchy, Louvain dendrogram projection, and
//! SCC-condensed topological architectural layers.
//!
//! Every container and tie-break uses `BTreeMap` / `BTreeSet` so repeated runs
//! on the same generation produce byte-identical outputs. Iterative Tarjan SCC
//! and Kahn topological ranking guarantee cyclic module graphs never recurse
//! infinitely or emit unstable layer assignments.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use devmap_analyze::model::CommunityReport;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::artifacts::file_area;
use crate::inventory::CONTAINMENT_MANIFEST_NAMES;

/// Canonical architectural layer names ordered from lowest (foundation,
/// out-degree 0) to highest (interface / entry layer).
pub const ARCHITECTURAL_LAYER_NAMES: [&str; 5] =
    ["foundation", "core", "domain", "orchestration", "interface"];

/// Map a topological rank in `0..=max_rank` monotonically onto
/// [`ARCHITECTURAL_LAYER_NAMES`].
pub fn layer_name(rank: usize, max_rank: usize) -> &'static str {
    if max_rank == 0 {
        return ARCHITECTURAL_LAYER_NAMES[0];
    }
    let idx = if max_rank < ARCHITECTURAL_LAYER_NAMES.len() {
        rank
    } else {
        (rank * (ARCHITECTURAL_LAYER_NAMES.len() - 1)) / max_rank
    };
    ARCHITECTURAL_LAYER_NAMES[idx.min(ARCHITECTURAL_LAYER_NAMES.len() - 1)]
}

/// Normalize a repo-relative path to forward slashes without leading `./`.
fn normalize_rel(path: &str) -> String {
    let norm = path.replace('\\', "/");
    let trimmed = norm.trim_start_matches("./").trim_end_matches('/');
    if trimmed.is_empty() {
        ".".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Return the ancestor directory chain from `"."` down to `area` (inclusive).
pub fn area_ancestry(area: &str) -> Vec<String> {
    let normalized = normalize_rel(area);
    if normalized == "." {
        return vec![".".to_string()];
    }
    let mut chain = vec![".".to_string()];
    let mut acc = String::new();
    for part in normalized.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(part);
        chain.push(acc.clone());
    }
    chain
}

/// Discover build-manifest paths (`Cargo.toml`, `go.mod`, `package.json`,
/// `pyproject.toml`) relevant to `file_paths`, merging any inventory-discovered
/// paths, manifest files present directly in `file_paths`, and fast direct
/// checks on ancestor directories when `repo_root` is provided.
///
/// Checking only unique ancestor directories avoids spawning `git` on hot query
/// paths (`code_graph` / `graph_core`) while producing the exact same manifest
/// roots as a full repository inventory walk.
pub fn discover_manifest_paths_for_files(
    file_paths: &BTreeSet<String>,
    repo_root: Option<&Path>,
    extra_manifests: Option<&BTreeSet<String>>,
) -> BTreeSet<String> {
    let mut manifests: BTreeSet<String> = BTreeSet::new();
    if let Some(extra) = extra_manifests {
        for path in extra {
            let norm = normalize_rel(path);
            if norm != "." {
                manifests.insert(norm);
            }
        }
    }

    let mut ancestor_dirs: BTreeSet<String> = BTreeSet::new();
    for path in file_paths {
        let norm = normalize_rel(path);
        if let Some(name) = Path::new(&norm).file_name().and_then(|n| n.to_str()) {
            if CONTAINMENT_MANIFEST_NAMES.contains(&name) {
                manifests.insert(norm.clone());
            }
        }
        let area = file_area(&norm);
        for ancestor in area_ancestry(&area) {
            ancestor_dirs.insert(ancestor);
        }
    }

    if let Some(root) = repo_root {
        for dir in &ancestor_dirs {
            let dir_path = if dir == "." {
                root.to_path_buf()
            } else {
                root.join(dir)
            };
            for marker in CONTAINMENT_MANIFEST_NAMES {
                if dir_path.join(marker).is_file() {
                    let rel = if dir == "." {
                        (*marker).to_string()
                    } else {
                        format!("{dir}/{marker}")
                    };
                    manifests.insert(rel);
                }
            }
        }
    }

    manifests
}

/// One node in the deterministic repository containment tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainmentNode {
    pub area: String,
    /// `"root"`, `"workspace"`, `"package"`, or `"module"`.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_area: Option<String>,
    #[serde(default)]
    pub child_areas: Vec<String>,
    pub containment_path: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<String>,
    pub file_count: usize,
}

/// Deterministic containment tree anchored at `"."` with build-manifest
/// package/workspace boundaries and directory ancestry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContainmentTree {
    pub nodes: BTreeMap<String, ContainmentNode>,
}

impl ContainmentTree {
    pub fn build(file_paths: &BTreeSet<String>, manifest_paths: &BTreeSet<String>) -> Self {
        let mut children_map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut parent_map: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut file_counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut manifest_by_dir: BTreeMap<String, String> = BTreeMap::new();

        // Always ensure root exists when there is at least one file.
        if !file_paths.is_empty() {
            parent_map.insert(".".to_string(), None);
            children_map.entry(".".to_string()).or_default();
        }

        // Insert every indexed file's directory ancestry.
        for path in file_paths {
            let area = file_area(path);
            let chain = area_ancestry(&area);
            for (idx, ancestor) in chain.iter().enumerate() {
                *file_counts.entry(ancestor.clone()).or_insert(0) += 1;
                children_map.entry(ancestor.clone()).or_default();
                if idx == 0 {
                    parent_map.entry(ancestor.clone()).or_insert(None);
                } else {
                    let parent = chain[idx - 1].clone();
                    parent_map.insert(ancestor.clone(), Some(parent.clone()));
                    children_map
                        .entry(parent)
                        .or_default()
                        .insert(ancestor.clone());
                }
            }
        }

        // Attach build manifests to their owning directories (only for
        // directories that actually contain indexed files).
        for manifest_path in manifest_paths {
            let dir = file_area(manifest_path);
            if file_counts.contains_key(&dir) {
                manifest_by_dir
                    .entry(dir)
                    .or_insert_with(|| normalize_rel(manifest_path));
            }
        }

        // A manifest directory is a "workspace" if it encloses at least one
        // proper descendant manifest directory; otherwise it is a "package".
        let manifest_dirs: BTreeSet<String> = manifest_by_dir.keys().cloned().collect();
        let mut workspace_dirs: BTreeSet<String> = BTreeSet::new();
        for dir in &manifest_dirs {
            if dir == "." {
                continue;
            }
            let chain = area_ancestry(dir);
            for ancestor in chain.iter().take(chain.len().saturating_sub(1)) {
                if ancestor != "." && manifest_dirs.contains(ancestor) {
                    workspace_dirs.insert(ancestor.clone());
                }
            }
        }

        let mut nodes: BTreeMap<String, ContainmentNode> = BTreeMap::new();
        for (area, count) in file_counts {
            let kind = if area == "." {
                "root"
            } else if workspace_dirs.contains(&area) {
                "workspace"
            } else if manifest_by_dir.contains_key(&area) {
                "package"
            } else {
                "module"
            };
            let parent_area = parent_map.get(&area).cloned().flatten();
            let child_areas: Vec<String> = children_map
                .get(&area)
                .map(|set| set.iter().cloned().collect())
                .unwrap_or_default();
            let containment_path = area_ancestry(&area);
            let manifest = manifest_by_dir.get(&area).cloned();
            nodes.insert(
                area.clone(),
                ContainmentNode {
                    area,
                    kind: kind.to_string(),
                    parent_area,
                    child_areas,
                    containment_path,
                    manifest,
                    file_count: count,
                },
            );
        }

        Self { nodes }
    }

    pub fn node(&self, area: &str) -> Option<&ContainmentNode> {
        self.nodes.get(area)
    }

    pub fn containment_path_for_file(&self, file_path: &str) -> Vec<String> {
        let area = file_area(file_path);
        self.nodes
            .get(&area)
            .map(|n| n.containment_path.clone())
            .unwrap_or_else(|| area_ancestry(&area))
    }
}

/// Architectural layer assignment for a single module/area.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerAssignment {
    pub layer: String,
    pub layer_rank: usize,
    pub scc_id: usize,
    pub in_cycle: bool,
}

/// A strongly connected component containing more than one module.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CycleGroup {
    pub scc_id: usize,
    pub layer: String,
    pub layer_rank: usize,
    pub areas: Vec<String>,
}

/// Topological architectural layer assignments derived by condensing directed
/// inter-module edges into strongly connected components.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArchitecturalLayers {
    pub assignments: BTreeMap<String, LayerAssignment>,
    pub cycle_groups: Vec<CycleGroup>,
    pub max_rank: usize,
}

impl ArchitecturalLayers {
    /// Compute deterministic SCC-condensed topological architectural layers
    /// over `areas` and directed `(source_file, target_file)` edges.
    pub fn compute<'a>(
        initial_areas: &BTreeSet<String>,
        file_edges: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Self {
        let mut area_set: BTreeSet<String> = initial_areas.clone();
        let mut raw_edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

        for (src_file, dst_file) in file_edges {
            let src = file_area(src_file);
            let dst = file_area(dst_file);
            area_set.insert(src.clone());
            area_set.insert(dst.clone());
            if src != dst {
                raw_edges.entry(src).or_default().insert(dst);
            }
        }

        let areas: Vec<String> = area_set.into_iter().collect();
        if areas.is_empty() {
            return Self::default();
        }
        let n = areas.len();
        let index: BTreeMap<&str, usize> = areas
            .iter()
            .enumerate()
            .map(|(i, a)| (a.as_str(), i))
            .collect();

        let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (src, targets) in &raw_edges {
            if let Some(&u) = index.get(src.as_str()) {
                adj[u] = targets
                    .iter()
                    .filter_map(|t| index.get(t.as_str()).copied())
                    .collect();
            }
        }

        // Iterative Tarjan's SCC over deterministic sorted node/edge order.
        let mut sccs = tarjan_scc_iterative(&adj);
        for comp in &mut sccs {
            comp.sort_unstable();
        }
        sccs.sort();

        let num_sccs = sccs.len();
        let mut node_scc = vec![0usize; n];
        for (scc_id, comp) in sccs.iter().enumerate() {
            for &node in comp {
                node_scc[node] = scc_id;
            }
        }

        // Condensation DAG: if u depends on v (u -> v), then scc(u) depends on scc(v).
        let mut scc_deps: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); num_sccs];
        let mut scc_rev: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); num_sccs];
        for (u, neighbors) in adj.iter().enumerate() {
            let cu = node_scc[u];
            for &v in neighbors {
                let cv = node_scc[v];
                if cu != cv {
                    scc_deps[cu].insert(cv);
                    scc_rev[cv].insert(cu);
                }
            }
        }

        // Deterministic Kahn's topological ranking from out-degree-0 SCCs
        // (foundation, rank 0) upwards to dependents.
        let mut remaining_deps: Vec<usize> = scc_deps.iter().map(BTreeSet::len).collect();
        let mut ready: BTreeSet<usize> = remaining_deps
            .iter()
            .enumerate()
            .filter_map(|(c, &deg)| (deg == 0).then_some(c))
            .collect();
        let mut scc_rank = vec![0usize; num_sccs];

        while let Some(c) = ready.pop_first() {
            let r = scc_rank[c];
            for &dependent in &scc_rev[c] {
                if scc_rank[dependent] < r + 1 {
                    scc_rank[dependent] = r + 1;
                }
                remaining_deps[dependent] = remaining_deps[dependent].saturating_sub(1);
                if remaining_deps[dependent] == 0 {
                    ready.insert(dependent);
                }
            }
        }

        let max_rank = scc_rank.iter().copied().max().unwrap_or(0);
        let mut assignments: BTreeMap<String, LayerAssignment> = BTreeMap::new();
        let mut cycle_groups: Vec<CycleGroup> = Vec::new();

        for (scc_id, comp) in sccs.iter().enumerate() {
            let rank = scc_rank[scc_id];
            let layer = layer_name(rank, max_rank).to_string();
            let in_cycle = comp.len() > 1;
            let member_areas: Vec<String> = comp.iter().map(|&i| areas[i].clone()).collect();
            for area in &member_areas {
                assignments.insert(
                    area.clone(),
                    LayerAssignment {
                        layer: layer.clone(),
                        layer_rank: rank,
                        scc_id,
                        in_cycle,
                    },
                );
            }
            if in_cycle {
                cycle_groups.push(CycleGroup {
                    scc_id,
                    layer,
                    layer_rank: rank,
                    areas: member_areas,
                });
            }
        }

        Self {
            assignments,
            cycle_groups,
            max_rank,
        }
    }

    /// Look up the architectural layer for `area`, rolling up deterministically
    /// from descendant areas when `area` is an ancestor containment node
    /// (such as a crate root or workspace) with no direct files of its own.
    pub fn assignment_for_area(&self, area: &str) -> LayerAssignment {
        if let Some(direct) = self.assignments.get(area) {
            return direct.clone();
        }
        let prefix = if area == "." {
            None
        } else {
            Some(format!("{area}/"))
        };
        let mut best_rank: Option<(usize, usize)> = None;
        let mut any_cycle = false;
        for (candidate, assignment) in &self.assignments {
            let matches = match &prefix {
                None => true,
                Some(p) => candidate.starts_with(p),
            };
            if !matches {
                continue;
            }
            any_cycle |= assignment.in_cycle;
            best_rank = match best_rank {
                None => Some((assignment.layer_rank, assignment.scc_id)),
                Some((r, scc)) => {
                    if assignment.layer_rank > r
                        || (assignment.layer_rank == r && assignment.scc_id < scc)
                    {
                        Some((assignment.layer_rank, assignment.scc_id))
                    } else {
                        Some((r, scc))
                    }
                }
            };
        }
        let (rank, scc_id) = best_rank.unwrap_or((0, 0));
        LayerAssignment {
            layer: layer_name(rank, self.max_rank).to_string(),
            layer_rank: rank,
            scc_id,
            in_cycle: any_cycle,
        }
    }

    /// Render a deterministic JSON summary grouped by architectural layer plus
    /// explicit cycle groups.
    pub fn to_summary_json(&self) -> Value {
        let mut by_layer: BTreeMap<&'static str, Vec<String>> = ARCHITECTURAL_LAYER_NAMES
            .iter()
            .map(|&name| (name, Vec::new()))
            .collect();
        for (area, assignment) in &self.assignments {
            if let Some(bucket) = by_layer.get_mut(assignment.layer.as_str()) {
                bucket.push(area.clone());
            }
        }
        let layers: Vec<Value> = ARCHITECTURAL_LAYER_NAMES
            .iter()
            .enumerate()
            .map(|(tier_index, &name)| {
                let areas = by_layer.remove(name).unwrap_or_default();
                json!({
                    "layer": name,
                    "tier_index": tier_index,
                    "area_count": areas.len(),
                    "areas": areas,
                })
            })
            .collect();
        json!({
            "max_rank": self.max_rank,
            "layers": layers,
            "cycle_groups": self.cycle_groups,
        })
    }
}

/// Iterative Tarjan's strongly connected components algorithm.
///
/// Uses an explicit frame stack so deep graphs can never overflow the call
/// stack, and iterates vertices/neighbors in deterministic index order.
fn tarjan_scc_iterative(adj: &[Vec<usize>]) -> Vec<Vec<usize>> {
    let n = adj.len();
    let mut index_counter = 0usize;
    let mut indices = vec![usize::MAX; n];
    let mut lowlink = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut tarjan_stack: Vec<usize> = Vec::new();
    let mut sccs: Vec<Vec<usize>> = Vec::new();

    // Explicit DFS stack: (node, next_neighbor_idx)
    let mut call_stack: Vec<(usize, usize)> = Vec::new();

    for start in 0..n {
        if indices[start] != usize::MAX {
            continue;
        }
        indices[start] = index_counter;
        lowlink[start] = index_counter;
        index_counter += 1;
        tarjan_stack.push(start);
        on_stack[start] = true;
        call_stack.push((start, 0));

        while let Some((v, next_idx)) = call_stack.last_mut() {
            let v_node = *v;
            if *next_idx < adj[v_node].len() {
                let w = adj[v_node][*next_idx];
                *next_idx += 1;
                if indices[w] == usize::MAX {
                    indices[w] = index_counter;
                    lowlink[w] = index_counter;
                    index_counter += 1;
                    tarjan_stack.push(w);
                    on_stack[w] = true;
                    call_stack.push((w, 0));
                } else if on_stack[w] {
                    lowlink[v_node] = lowlink[v_node].min(indices[w]);
                }
            } else {
                call_stack.pop();
                if let Some((parent, _)) = call_stack.last() {
                    lowlink[*parent] = lowlink[*parent].min(lowlink[v_node]);
                }
                if lowlink[v_node] == indices[v_node] {
                    let mut comp = Vec::new();
                    while let Some(w) = tarjan_stack.pop() {
                        on_stack[w] = false;
                        comp.push(w);
                        if w == v_node {
                            break;
                        }
                    }
                    sccs.push(comp);
                }
            }
        }
    }

    sccs
}

/// Deterministic lookup over a multi-level Louvain dendrogram.
#[derive(Debug, Clone, Default)]
pub struct LouvainDendrogram {
    by_id: BTreeMap<u32, CommunityReport>,
    /// File path -> finest (leaf) community id.
    leaf_by_file: BTreeMap<String, u32>,
}

impl LouvainDendrogram {
    pub fn from_communities(communities: &[CommunityReport]) -> Self {
        let mut by_id: BTreeMap<u32, CommunityReport> = BTreeMap::new();
        for c in communities {
            by_id.insert(c.community_id, c.clone());
        }

        // Order communities by (level ASC, name ASC, community_id ASC) so every
        // file maps to its finest leaf community deterministically.
        let mut ordered: Vec<&CommunityReport> = communities.iter().collect();
        ordered.sort_by(|a, b| {
            a.level
                .cmp(&b.level)
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.community_id.cmp(&b.community_id))
        });

        let mut leaf_by_file: BTreeMap<String, u32> = BTreeMap::new();
        for c in ordered {
            for member in &c.members {
                leaf_by_file.entry(member.clone()).or_insert(c.community_id);
            }
        }

        Self {
            by_id,
            leaf_by_file,
        }
    }

    /// Flat leaf community name for `file_path`, or `""` if unassigned.
    pub fn leaf_name_for_file(&self, file_path: &str) -> &str {
        self.leaf_by_file
            .get(file_path)
            .and_then(|id| self.by_id.get(id))
            .map(|c| c.name.as_str())
            .unwrap_or("")
    }

    /// Louvain dendrogram ancestry from finest leaf community up to coarsest
    /// root community (guarded against malformed cycles).
    pub fn path_for_file(&self, file_path: &str) -> Vec<String> {
        let mut chain = Vec::new();
        let mut seen: BTreeSet<u32> = BTreeSet::new();
        let mut current = self.leaf_by_file.get(file_path).copied();
        while let Some(cid) = current {
            if !seen.insert(cid) {
                break;
            }
            let Some(report) = self.by_id.get(&cid) else {
                break;
            };
            chain.push(report.name.clone());
            current = report.parent_id;
        }
        chain
    }

    /// Render the dendrogram entries deterministically for `repo_map.json`.
    pub fn to_json(&self) -> Vec<Value> {
        let mut ordered: Vec<&CommunityReport> = self.by_id.values().collect();
        ordered.sort_by(|a, b| {
            a.level
                .cmp(&b.level)
                .then_with(|| a.community_id.cmp(&b.community_id))
        });
        ordered
            .into_iter()
            .map(|c| {
                json!({
                    "community_id": c.community_id,
                    "name": c.name,
                    "level": c.level,
                    "parent_id": c.parent_id,
                    "child_ids": c.child_ids,
                    "member_count": c.members.len(),
                    "cohesion_score": c.cohesion_score,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn containment_tree_tracks_workspaces_packages_and_modules() {
        let files: BTreeSet<String> = [
            "rust/devmap-analyze/src/lib.rs",
            "rust/devmap-query/src/engine/traversal.rs",
            "backend/go_orchestrator/devcouncil/gating/gate.go",
            "package.json",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let manifests: BTreeSet<String> = [
            "package.json",
            "rust/Cargo.toml",
            "rust/devmap-analyze/Cargo.toml",
            "rust/devmap-query/Cargo.toml",
            "backend/go_orchestrator/go.mod",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        let tree = ContainmentTree::build(&files, &manifests);
        assert_eq!(tree.node(".").unwrap().kind, "root");
        assert_eq!(tree.node("rust").unwrap().kind, "workspace");
        assert_eq!(tree.node("rust/devmap-analyze").unwrap().kind, "package");
        assert_eq!(tree.node("rust/devmap-query").unwrap().kind, "package");
        assert_eq!(
            tree.node("backend/go_orchestrator").unwrap().kind,
            "package"
        );
        assert_eq!(
            tree.node("backend/go_orchestrator/devcouncil/gating")
                .unwrap()
                .kind,
            "module"
        );
        assert_eq!(
            tree.containment_path_for_file("rust/devmap-query/src/engine/traversal.rs"),
            vec![
                ".",
                "rust",
                "rust/devmap-query",
                "rust/devmap-query/src",
                "rust/devmap-query/src/engine",
            ]
        );
    }

    #[test]
    fn scc_condensation_handles_cycles_deterministically() {
        let areas: BTreeSet<String> = ["base", "cyc_a", "cyc_b", "top"]
            .into_iter()
            .map(String::from)
            .collect();
        // top -> cyc_a <-> cyc_b -> base
        let edges = vec![
            ("top/main.rs", "cyc_a/a.rs"),
            ("cyc_a/a.rs", "cyc_b/b.rs"),
            ("cyc_b/b.rs", "cyc_a/a.rs"),
            ("cyc_b/b.rs", "base/lib.rs"),
        ];

        let layers = ArchitecturalLayers::compute(&areas, edges.clone());
        let base = layers.assignment_for_area("base");
        let cyc_a = layers.assignment_for_area("cyc_a");
        let cyc_b = layers.assignment_for_area("cyc_b");
        let top = layers.assignment_for_area("top");

        assert_eq!(base.layer, "foundation");
        assert_eq!(base.layer_rank, 0);
        assert!(!base.in_cycle);

        assert_eq!(cyc_a.scc_id, cyc_b.scc_id);
        assert_eq!(cyc_a.layer_rank, 1);
        assert_eq!(cyc_b.layer_rank, 1);
        assert!(cyc_a.in_cycle);
        assert!(cyc_b.in_cycle);

        assert_eq!(top.layer_rank, 2);
        assert!(!top.in_cycle);
        assert_eq!(layers.cycle_groups.len(), 1);
        assert_eq!(layers.cycle_groups[0].areas, vec!["cyc_a", "cyc_b"]);

        // Reversed edge input order produces byte-identical output.
        let mut rev_edges = edges;
        rev_edges.reverse();
        let layers_rev = ArchitecturalLayers::compute(&areas, rev_edges);
        assert_eq!(layers, layers_rev);
    }
}
