//! Deterministic package containment tree and dependency-DAG architectural layers.
//!
//! Derived entirely in `devmap-query` from indexed file paths, `ResolvedEdge`
//! slices, and build-manifest markers (`Cargo.toml`, `go.mod`, `package.json`,
//! `pyproject.toml`), without modifying `devmap-analyze` or persisted
//! `AnalysisSummary` blobs.
//!
//! All collections and tie-breaks use `BTreeMap` / `BTreeSet` ordering so
//! repeated builds produce byte-identical containment trees and layer labels.

use std::collections::{BTreeMap, BTreeSet};

use devmap_extract::model::EdgeKind;
use devmap_resolve::model::ResolvedEdge;

use crate::artifacts::file_area;
use crate::code_graph::confidence_label;
use crate::manifest::is_area_coupling;
use crate::model::ArchitecturalLayer;

/// One node in the deterministic package containment hierarchy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HierarchyNode {
    pub area: String,
    pub parent_area: Option<String>,
    pub children: Vec<String>,
    pub hierarchy_path: Vec<String>,
    pub layer: String,
    pub layer_rank: usize,
    pub is_package_root: bool,
}

/// Resolved hierarchy metadata for a single repository-relative file path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHierarchy {
    pub package_area: String,
    pub hierarchy_path: Vec<String>,
    pub layer: String,
    pub layer_rank: usize,
}

/// Complete deterministic package containment tree and architectural layering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageHierarchy {
    /// Sorted map of area path -> hierarchy node.
    pub nodes: BTreeMap<String, HierarchyNode>,
    /// Sorted list of package roots used for DAG layer computation.
    pub package_roots: Vec<String>,
    /// `true` when build manifests anchored the package roots; `false` when
    /// directory-prefix fallback was used.
    pub manifest_anchored: bool,
    /// Disclosed reason when `manifest_anchored` is `false`.
    pub fallback_reason: Option<String>,
    /// Longest-first sorted lookup list of active areas for file resolution.
    lookup_areas: Vec<String>,
}

impl PackageHierarchy {
    /// Resolve a repository-relative file path to its containment path and
    /// architectural layer.
    pub fn resolve_file(&self, file_path: &str) -> FileHierarchy {
        let normalized = normalize_path(file_path);
        let area = file_area(&normalized);
        if area == "." {
            return FileHierarchy {
                package_area: ".".to_string(),
                hierarchy_path: vec![".".to_string()],
                layer: layer_label(0, 0),
                layer_rank: 0,
            };
        }

        if let Some(matched) = self
            .lookup_areas
            .iter()
            .find(|candidate| is_path_under(&normalized, candidate))
        {
            if let Some(node) = self.nodes.get(matched) {
                let mut hierarchy_path = node.hierarchy_path.clone();
                if hierarchy_path.last().map(String::as_str) != Some(area.as_str()) {
                    hierarchy_path.push(area);
                }
                return FileHierarchy {
                    package_area: self.package_for_area(&node.area),
                    hierarchy_path,
                    layer: node.layer.clone(),
                    layer_rank: node.layer_rank,
                };
            }
        }

        FileHierarchy {
            package_area: area.clone(),
            hierarchy_path: directory_prefix_chain(&area),
            layer: layer_label(0, 0),
            layer_rank: 0,
        }
    }

    fn package_for_area(&self, area: &str) -> String {
        if let Some(pkg) = self
            .package_roots
            .iter()
            .rev()
            .find(|root| area == root.as_str() || is_path_under(area, root))
        {
            return pkg.clone();
        }
        // Walk up to the highest ancestor or return the area itself.
        let mut current = area;
        while let Some(node) = self.nodes.get(current) {
            if node.is_package_root {
                return node.area.clone();
            }
            match &node.parent_area {
                Some(parent) => current = parent.as_str(),
                None => return node.area.clone(),
            }
        }
        area.to_string()
    }
}

/// Lightweight edge view for dependency-DAG layer calculation without
/// materializing full `ResolvedEdge` records.
#[derive(Debug, Clone, Copy)]
pub struct HierarchyEdge<'a> {
    pub source_file: &'a str,
    pub target_file: &'a str,
    pub edge_kind: EdgeKind,
    pub confidence: f32,
}

/// Build a deterministic package containment tree and dependency-DAG layer
/// assignment from indexed file paths, resolved edges, seed areas, and
/// discovered build-manifest roots.
///
/// - When `manifest_roots` contains non-root manifest directories (e.g.
///   `rust/devmap-query`, `backend/go_orchestrator`), those directories anchor
///   the containment tree and child directories are linked beneath them.
/// - When `manifest_roots` is empty (for instance when `repo_root` is `None`),
///   the builder falls back cleanly to directory-prefix hierarchy over
///   `seed_areas` (or `file_area`s when `seed_areas` is empty) and records
///   `fallback_reason`.
pub fn build_hierarchy(
    file_paths: &BTreeSet<&str>,
    edges: &[ResolvedEdge],
    seed_areas: &[String],
    manifest_roots: &[String],
    manifest_anchored: bool,
    fallback_reason: Option<String>,
) -> PackageHierarchy {
    let edge_views: Vec<HierarchyEdge<'_>> = edges
        .iter()
        .map(|edge| HierarchyEdge {
            source_file: edge.source_file.as_str(),
            target_file: edge.target_file.as_str(),
            edge_kind: edge.edge_kind,
            confidence: edge.confidence.0,
        })
        .collect();
    build_hierarchy_from_edge_views(
        file_paths,
        &edge_views,
        seed_areas,
        manifest_roots,
        manifest_anchored,
        fallback_reason,
    )
}

/// Same as [`build_hierarchy`], accepting lightweight [`HierarchyEdge`] views
/// (for direct store paths backed by `EdgeIndex`).
pub fn build_hierarchy_from_edge_views(
    file_paths: &BTreeSet<&str>,
    edges: &[HierarchyEdge<'_>],
    seed_areas: &[String],
    manifest_roots: &[String],
    manifest_anchored: bool,
    fallback_reason: Option<String>,
) -> PackageHierarchy {
    let normalized_files: BTreeSet<String> = file_paths.iter().map(|p| normalize_path(p)).collect();

    // Non-`.` manifest roots that actually contain at least one indexed file.
    let active_manifest_roots: BTreeSet<String> = manifest_roots
        .iter()
        .map(|root| normalize_dir(root))
        .filter(|root| root != "." && has_file_under(&normalized_files, root))
        .collect();

    let effective_manifest_anchored = manifest_anchored && !active_manifest_roots.is_empty();

    // Leaf manifest roots: manifest roots that do not contain another manifest root.
    let leaf_manifest_roots: BTreeSet<String> = active_manifest_roots
        .iter()
        .filter(|root| {
            !active_manifest_roots
                .iter()
                .any(|other| other != *root && is_path_under(other, root))
        })
        .cloned()
        .collect();

    let mut active_areas: BTreeSet<String> = BTreeSet::new();

    // Always preserve every valid non-`.` seed area that owns at least one file.
    for seed in seed_areas {
        let norm = normalize_dir(seed);
        if norm != "." && has_file_under(&normalized_files, &norm) {
            active_areas.insert(norm);
        }
    }

    if !active_manifest_roots.is_empty() {
        for root in &active_manifest_roots {
            active_areas.insert(root.clone());
        }

        // Link child directories beneath each manifest root:
        // - depth 1 under every manifest root
        // - depth 2 under leaf manifest roots (e.g. Go subpackages such as
        //   `backend/go_orchestrator/devcouncil/gating`)
        for file in &normalized_files {
            if let Some(enclosing_root) = deepest_ancestor_in(&active_manifest_roots, file) {
                let rel = &file[enclosing_root.len() + 1..];
                let segments: Vec<&str> = rel.split('/').collect();
                if segments.len() >= 2 {
                    let child1 = format!("{enclosing_root}/{}", segments[0]);
                    active_areas.insert(child1);
                }
                if leaf_manifest_roots.contains(&enclosing_root) && segments.len() >= 3 {
                    let child2 = format!("{enclosing_root}/{}/{}", segments[0], segments[1]);
                    active_areas.insert(child2);
                }
            }
        }
    } else if active_areas.is_empty() {
        // Fallback mode with no seed areas (used by `code_graph` and
        // `impact_layered` when `repo_root` is unavailable): derive directory
        // areas from the indexed files and include their top-level directory
        // prefixes so directory-prefix containment forms a real tree.
        for file in &normalized_files {
            let area = file_area(file);
            if area != "." {
                if let Some((top, _)) = area.split_once('/') {
                    active_areas.insert(top.to_string());
                }
                active_areas.insert(area);
            }
        }
    }

    // Build parent -> children containment links via longest strict ancestor.
    let mut parent_of: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut children_of: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for area in &active_areas {
        let parent = deepest_strict_ancestor(&active_areas, area);
        if let Some(ref p) = parent {
            children_of.entry(p.clone()).or_default().push(area.clone());
        }
        parent_of.insert(area.clone(), parent);
    }

    // Determine package units for dependency-DAG layer calculation.
    // When manifest-anchored, leaf manifest roots are the primary package units
    // (plus any top-level active area not covered by a manifest root).
    // In fallback mode, all active areas participate directly in the DAG.
    let package_units: BTreeSet<String> = if !leaf_manifest_roots.is_empty() {
        let mut units = leaf_manifest_roots.clone();
        for area in &active_areas {
            if !active_manifest_roots
                .iter()
                .any(|root| area == root || is_path_under(area, root))
                && parent_of.get(area).and_then(Option::as_ref).is_none()
            {
                units.insert(area.clone());
            }
        }
        units
    } else {
        active_areas.clone()
    };

    let mut package_lookup: Vec<String> = package_units.iter().cloned().collect();
    package_lookup.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));

    // Build package-level dependency graph from ResolvedEdge slices.
    let package_ranks =
        compute_package_dag_ranks(&package_units, &package_lookup, file_paths, edges);
    let max_rank = package_ranks.values().copied().max().unwrap_or(0);

    // Assign (layer_rank, layer) to every active area.
    let mut area_ranks: BTreeMap<String, usize> = BTreeMap::new();
    for area in &active_areas {
        let rank = if let Some(&r) = package_ranks.get(area) {
            r
        } else if let Some(pkg) = package_lookup
            .iter()
            .find(|pkg| area == *pkg || is_path_under(area, pkg))
        {
            package_ranks.get(pkg).copied().unwrap_or(0)
        } else {
            // Workspace container root (e.g. `rust` containing `rust/devmap-*`):
            // take the maximum rank of its descendant packages.
            package_ranks
                .iter()
                .filter(|(pkg, _)| is_path_under(pkg, area))
                .map(|(_, &r)| r)
                .max()
                .unwrap_or(0)
        };
        area_ranks.insert(area.clone(), rank);
    }

    let mut nodes: BTreeMap<String, HierarchyNode> = BTreeMap::new();
    for area in &active_areas {
        let parent_area = parent_of.get(area).cloned().unwrap_or(None);
        let children = children_of.remove(area).unwrap_or_default();
        let hierarchy_path = containment_chain(area, &parent_of);
        let layer_rank = area_ranks.get(area).copied().unwrap_or(0);
        let layer = layer_label(layer_rank, max_rank);
        let is_package_root = active_manifest_roots.contains(area)
            || (!effective_manifest_anchored && parent_area.is_none());
        nodes.insert(
            area.clone(),
            HierarchyNode {
                area: area.clone(),
                parent_area,
                children,
                hierarchy_path,
                layer,
                layer_rank,
                is_package_root,
            },
        );
    }

    let mut lookup_areas: Vec<String> = active_areas.into_iter().collect();
    lookup_areas.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));

    let mut package_roots: Vec<String> = package_units.into_iter().collect();
    package_roots.sort();

    PackageHierarchy {
        nodes,
        package_roots,
        manifest_anchored: effective_manifest_anchored,
        fallback_reason: if effective_manifest_anchored {
            None
        } else {
            fallback_reason
        },
        lookup_areas,
    }
}

/// Group reached impact symbols into deterministic package-derived
/// architectural layers, bounded by `max_nodes_per_layer` and `token_budget`.
pub fn build_architectural_layers(
    hierarchy: &PackageHierarchy,
    seeds: &[String],
    edges: &[ResolvedEdge],
    max_nodes_per_layer: usize,
    token_budget: u32,
) -> Vec<ArchitecturalLayer> {
    if token_budget == 0 || edges.is_empty() {
        return Vec::new();
    }
    let seed_set: BTreeSet<&str> = seeds.iter().map(String::as_str).collect();
    let mut reached_symbols: BTreeMap<&str, &str> = BTreeMap::new();
    for edge in edges {
        if !seed_set.contains(edge.source_symbol.as_str()) {
            reached_symbols
                .entry(edge.source_symbol.as_str())
                .or_insert(edge.source_file.as_str());
        }
        if !seed_set.contains(edge.target_symbol.as_str()) {
            reached_symbols
                .entry(edge.target_symbol.as_str())
                .or_insert(edge.target_file.as_str());
        }
    }
    if reached_symbols.is_empty() {
        return Vec::new();
    }

    // Group by (layer_rank, layer) -> (packages, symbols) in BTreeMap order.
    let mut grouped: BTreeMap<(usize, String), (BTreeSet<String>, BTreeSet<String>)> =
        BTreeMap::new();
    for (symbol, file) in reached_symbols {
        let info = hierarchy.resolve_file(file);
        let entry = grouped.entry((info.layer_rank, info.layer)).or_default();
        entry.0.insert(info.package_area);
        entry.1.insert(symbol.to_string());
    }

    let mut result: Vec<ArchitecturalLayer> = Vec::new();
    let mut tokens_used: u32 = 0;
    for ((layer_rank, layer), (packages, symbols)) in grouped {
        let node_count = u32::try_from(symbols.len()).unwrap_or(u32::MAX);
        let nodes: Vec<String> = symbols.into_iter().take(max_nodes_per_layer).collect();
        let nodes_omitted =
            node_count.saturating_sub(u32::try_from(nodes.len()).unwrap_or(u32::MAX));
        let packages: Vec<String> = packages.into_iter().collect();
        let item = ArchitecturalLayer {
            layer,
            layer_rank,
            packages,
            nodes,
            node_count,
            nodes_omitted,
        };
        let cost = estimate_arch_layer_tokens(&item);
        if !result.is_empty() && tokens_used.saturating_add(cost) > token_budget {
            break;
        }
        if result.is_empty() && cost > token_budget {
            // Trim nodes so at least one summary layer fits if budget allows.
            let mut trimmed = item;
            while !trimmed.nodes.is_empty() && estimate_arch_layer_tokens(&trimmed) > token_budget {
                trimmed.nodes.pop();
                trimmed.nodes_omitted = trimmed.nodes_omitted.saturating_add(1);
            }
            if estimate_arch_layer_tokens(&trimmed) <= token_budget {
                result.push(trimmed);
            }
            break;
        }
        tokens_used = tokens_used.saturating_add(cost);
        result.push(item);
    }

    result
}

/// Deterministic semantic label for a topological layer rank.
pub fn layer_label(rank: usize, max_rank: usize) -> String {
    match (rank, max_rank) {
        (0, _) => "foundation".to_string(),
        (1, 1) => "application".to_string(),
        (1, 2) => "domain".to_string(),
        (2, 2) => "application".to_string(),
        (1, 3) => "core".to_string(),
        (2, 3) => "domain".to_string(),
        (3, 3) => "application".to_string(),
        (1, _) => "core".to_string(),
        (r, m) if r == m => "application".to_string(),
        (r, m) if r + 1 == m => "orchestration".to_string(),
        (2, 4) => "domain".to_string(),
        (r, _) => format!("layer-{r}"),
    }
}

/// Compute topological layer ranks over package units by condensing cycles into
/// strongly connected components with deterministic `BTreeMap` / `BTreeSet`
/// ordering.
fn compute_package_dag_ranks(
    package_units: &BTreeSet<String>,
    package_lookup: &[String],
    file_paths: &BTreeSet<&str>,
    edges: &[HierarchyEdge<'_>],
) -> BTreeMap<String, usize> {
    // Resolve synthetic Go package nodes (`package:<dir>/<pkg>`) to a member
    // file, matching `manifest.rs::area_adjacency`.
    let mut member_file: BTreeMap<&str, &str> = BTreeMap::new();
    for edge in edges {
        if edge.edge_kind == EdgeKind::MemberOf
            && !file_paths.contains(edge.target_file)
            && file_paths.contains(edge.source_file)
        {
            member_file
                .entry(edge.target_file)
                .or_insert(edge.source_file);
        }
    }

    let mut deps: BTreeMap<String, BTreeSet<String>> = package_units
        .iter()
        .map(|unit| (unit.clone(), BTreeSet::new()))
        .collect();

    let mut file_pkg_cache: BTreeMap<String, Option<String>> = BTreeMap::new();

    for edge in edges {
        if !is_area_coupling(edge.edge_kind) {
            continue;
        }
        if confidence_label(edge.confidence) == "ambiguous" {
            continue;
        }
        if edge.source_file == edge.target_file {
            continue;
        }
        let from_pkg = resolve_endpoint_pkg(
            edge.source_file,
            package_lookup,
            file_paths,
            &member_file,
            &mut file_pkg_cache,
        );
        let to_pkg = resolve_endpoint_pkg(
            edge.target_file,
            package_lookup,
            file_paths,
            &member_file,
            &mut file_pkg_cache,
        );
        if let (Some(from), Some(to)) = (from_pkg, to_pkg) {
            if from != to {
                deps.entry(from).or_default().insert(to.clone());
                deps.entry(to).or_default();
            }
        }
    }

    condense_and_rank(&deps)
}

fn resolve_endpoint_pkg(
    raw: &str,
    package_lookup: &[String],
    file_paths: &BTreeSet<&str>,
    member_file: &BTreeMap<&str, &str>,
    cache: &mut BTreeMap<String, Option<String>>,
) -> Option<String> {
    if let Some(cached) = cache.get(raw) {
        return cached.clone();
    }
    let concrete = if file_paths.contains(raw) {
        Some(raw)
    } else {
        member_file.get(raw).copied()
    };
    let resolved = concrete.and_then(|path| {
        let norm = normalize_path(path);
        package_lookup
            .iter()
            .find(|pkg| is_path_under(&norm, pkg))
            .cloned()
    });
    cache.insert(raw.to_string(), resolved.clone());
    resolved
}

/// Condense directed graph `deps` (where `u -> v` means `u` depends on `v`)
/// into strongly connected components using Tarjan's algorithm over sorted
/// `BTreeMap` / `BTreeSet` structures, then assign topological ranks where
/// sinks (`out_degree == 0`) have rank `0` and each dependent has rank
/// `1 + max(dep_ranks)`.
pub fn condense_and_rank(deps: &BTreeMap<String, BTreeSet<String>>) -> BTreeMap<String, usize> {
    // Ensure every target is also present as a key.
    let mut graph: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (node, neighbors) in deps {
        let entry = graph.entry(node.as_str()).or_default();
        for neighbor in neighbors {
            if neighbor != node {
                entry.insert(neighbor.as_str());
            }
        }
    }
    for neighbors in deps.values() {
        for neighbor in neighbors {
            graph.entry(neighbor.as_str()).or_default();
        }
    }

    if graph.is_empty() {
        return BTreeMap::new();
    }

    // Deterministic Tarjan's SCC.
    struct Tarjan<'a> {
        index: usize,
        indices: BTreeMap<&'a str, usize>,
        lowlink: BTreeMap<&'a str, usize>,
        stack: Vec<&'a str>,
        on_stack: BTreeSet<&'a str>,
        sccs: Vec<Vec<&'a str>>,
    }

    impl<'a> Tarjan<'a> {
        fn strongconnect(&mut self, v: &'a str, graph: &BTreeMap<&'a str, BTreeSet<&'a str>>) {
            self.indices.insert(v, self.index);
            self.lowlink.insert(v, self.index);
            self.index += 1;
            self.stack.push(v);
            self.on_stack.insert(v);

            if let Some(neighbors) = graph.get(v) {
                for &w in neighbors {
                    if !self.indices.contains_key(w) {
                        self.strongconnect(w, graph);
                        let low_v = self.lowlink[v];
                        let low_w = self.lowlink[w];
                        if low_w < low_v {
                            self.lowlink.insert(v, low_w);
                        }
                    } else if self.on_stack.contains(w) {
                        let low_v = self.lowlink[v];
                        let idx_w = self.indices[w];
                        if idx_w < low_v {
                            self.lowlink.insert(v, idx_w);
                        }
                    }
                }
            }

            if self.lowlink[v] == self.indices[v] {
                let mut component = Vec::new();
                while let Some(w) = self.stack.pop() {
                    self.on_stack.remove(w);
                    component.push(w);
                    if w == v {
                        break;
                    }
                }
                component.sort_unstable();
                self.sccs.push(component);
            }
        }
    }

    let mut tarjan = Tarjan {
        index: 0,
        indices: BTreeMap::new(),
        lowlink: BTreeMap::new(),
        stack: Vec::new(),
        on_stack: BTreeSet::new(),
        sccs: Vec::new(),
    };

    for &node in graph.keys() {
        if !tarjan.indices.contains_key(node) {
            tarjan.strongconnect(node, &graph);
        }
    }

    // Sort SCCs canonically by their smallest member.
    tarjan.sccs.sort();

    let mut node_to_scc: BTreeMap<&str, usize> = BTreeMap::new();
    for (scc_id, members) in tarjan.sccs.iter().enumerate() {
        for &member in members {
            node_to_scc.insert(member, scc_id);
        }
    }

    // Condensed DAG: scc_id -> set of dependency scc_ids.
    let scc_count = tarjan.sccs.len();
    let mut scc_deps: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); scc_count];
    for (&node, neighbors) in &graph {
        let from_scc = node_to_scc[node];
        for &neighbor in neighbors {
            let to_scc = node_to_scc[neighbor];
            if from_scc != to_scc {
                scc_deps[from_scc].insert(to_scc);
            }
        }
    }

    // Longest-path rank from sinks (rank 0 = no outgoing dependencies).
    let mut scc_ranks: Vec<Option<usize>> = vec![None; scc_count];
    fn compute_rank(
        scc_id: usize,
        scc_deps: &[BTreeSet<usize>],
        memo: &mut [Option<usize>],
    ) -> usize {
        if let Some(rank) = memo[scc_id] {
            return rank;
        }
        let rank = scc_deps[scc_id]
            .iter()
            .map(|&dep| compute_rank(dep, scc_deps, memo) + 1)
            .max()
            .unwrap_or(0);
        memo[scc_id] = Some(rank);
        rank
    }
    for scc_id in 0..scc_count {
        compute_rank(scc_id, &scc_deps, &mut scc_ranks);
    }

    let mut ranks: BTreeMap<String, usize> = BTreeMap::new();
    for (scc_id, members) in tarjan.sccs.into_iter().enumerate() {
        let rank = scc_ranks[scc_id].unwrap_or(0);
        for member in members {
            ranks.insert(member.to_string(), rank);
        }
    }
    ranks
}

fn estimate_arch_layer_tokens(layer: &ArchitecturalLayer) -> u32 {
    let bytes = layer.layer.len()
        + layer.packages.iter().map(String::len).sum::<usize>()
        + layer.nodes.iter().map(String::len).sum::<usize>()
        + 48;
    u32::try_from(bytes.div_ceil(4)).unwrap_or(u32::MAX)
}

fn normalize_path(path: &str) -> String {
    path.replace('\\', "/")
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_string()
}

fn normalize_dir(dir: &str) -> String {
    let trimmed = normalize_path(dir).trim_end_matches('/').to_string();
    if trimmed.is_empty() || trimmed == "." {
        ".".to_string()
    } else {
        trimmed
    }
}

fn is_path_under(path: &str, dir: &str) -> bool {
    if dir == "." {
        return true;
    }
    path.len() > dir.len() && path.starts_with(dir) && path.as_bytes()[dir.len()] == b'/'
}

fn has_file_under(files: &BTreeSet<String>, dir: &str) -> bool {
    files.iter().any(|path| is_path_under(path, dir))
}

fn deepest_ancestor_in(candidates: &BTreeSet<String>, path: &str) -> Option<String> {
    candidates
        .iter()
        .filter(|cand| is_path_under(path, cand))
        .max_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)))
        .cloned()
}

fn deepest_strict_ancestor(candidates: &BTreeSet<String>, area: &str) -> Option<String> {
    candidates
        .iter()
        .filter(|cand| cand.as_str() != area && is_path_under(area, cand))
        .max_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)))
        .cloned()
}

fn containment_chain(area: &str, parent_of: &BTreeMap<String, Option<String>>) -> Vec<String> {
    let mut chain = vec![area.to_string()];
    let mut current = area;
    while let Some(Some(parent)) = parent_of.get(current) {
        chain.push(parent.clone());
        current = parent.as_str();
    }
    chain.reverse();
    chain
}

fn directory_prefix_chain(area: &str) -> Vec<String> {
    let mut chain = Vec::new();
    let mut prefix = String::new();
    for segment in area.split('/') {
        if segment.is_empty() {
            continue;
        }
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(segment);
        chain.push(prefix.clone());
    }
    if chain.is_empty() {
        chain.push(".".to_string());
    }
    chain
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn condense_and_rank_handles_cycles_deterministically() {
        // a -> b -> c -> b (b and c form a cycle depending on d)
        // d -> (nothing) => rank 0
        // {b, c} -> d => rank 1
        // a -> b => rank 2
        let mut deps = BTreeMap::new();
        deps.insert("a".into(), BTreeSet::from(["b".into()]));
        deps.insert("b".into(), BTreeSet::from(["c".into(), "d".into()]));
        deps.insert("c".into(), BTreeSet::from(["b".into()]));
        deps.insert("d".into(), BTreeSet::new());

        let ranks = condense_and_rank(&deps);
        assert_eq!(ranks.get("d"), Some(&0));
        assert_eq!(ranks.get("b"), Some(&1));
        assert_eq!(ranks.get("c"), Some(&1));
        assert_eq!(ranks.get("a"), Some(&2));
    }

    #[test]
    fn layer_labels_are_monotonic_and_distinct() {
        assert_eq!(layer_label(0, 0), "foundation");
        assert_eq!(layer_label(0, 1), "foundation");
        assert_eq!(layer_label(1, 1), "application");
        assert_eq!(layer_label(0, 2), "foundation");
        assert_eq!(layer_label(1, 2), "domain");
        assert_eq!(layer_label(2, 2), "application");
        assert_eq!(layer_label(0, 4), "foundation");
        assert_eq!(layer_label(1, 4), "core");
        assert_eq!(layer_label(2, 4), "domain");
        assert_eq!(layer_label(3, 4), "orchestration");
        assert_eq!(layer_label(4, 4), "application");
    }
}
