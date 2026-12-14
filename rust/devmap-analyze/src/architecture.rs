//! Pure architectural classification and topological layering for DevMap.
//!
//! Computes a single authoritative [`ArchitectureSummary`] from extracted
//! symbols, exports, routes, wiring, and resolved edges—with no filesystem
//! reads—so `repo_map.json`, `code_graph.json`, and preview payloads all
//! report identical file roles, subsystem layers, and cycle memberships.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

use devmap_extract::model::{confidence_millis, EdgeKind, Extraction, SymbolKind, WiringKind};
use devmap_resolve::model::ResolvedEdge;
use serde::{Deserialize, Serialize};

use crate::dead_clusters::strongly_connected_components;
use crate::model::CommunityReport;

/// Maximum number of subsystem areas selected by [`select_subsystem_communities`].
/// `manifest.rs`'s `CONSUMER_SUBSYSTEM_CAP` is this value, so every area the
/// map emits has an architecture record.
pub const SUBSYSTEM_AREA_CAP: usize = 64;

/// Maximum number of representative public exports recorded per subsystem.
pub const KEY_EXPORTS_CAP: usize = 5;

/// Milliconfidence floor for `extracted` edges, matching `code_graph.rs` and
/// `manifest.rs` (`EXTRACTED_FLOOR_MILLIS`).
const EXTRACTED_FLOOR_MILLIS: i64 = 900;

/// Architectural layer tier assigned to a subsystem from the condensed
/// subsystem dependency DAG.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum LayerTier {
    /// Zero incoming subsystem dependencies and at least one outgoing
    /// dependency: sits at the top of the dependency DAG.
    Entry,
    /// Upper-interior subsystem coordinating between entry points and lower
    /// domain/foundation layers.
    Orchestration,
    /// Lower-interior subsystem (or standalone cyclic cluster) implementing
    /// core domain logic.
    Domain,
    /// Depended on by other subsystems with no outgoing subsystem dependencies.
    Foundation,
    /// No incoming or outgoing dependencies to any other subsystem.
    #[default]
    Isolated,
}

impl LayerTier {
    /// Canonical snake_case string emitted into artifacts.
    pub fn as_str(self) -> &'static str {
        match self {
            LayerTier::Entry => "entry",
            LayerTier::Orchestration => "orchestration",
            LayerTier::Domain => "domain",
            LayerTier::Foundation => "foundation",
            LayerTier::Isolated => "isolated",
        }
    }
}

/// Authoritative architectural metadata for one emitted subsystem area.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubsystemArchitecture {
    pub area: String,
    pub layer: LayerTier,
    pub topological_depth: u32,
    pub in_cycle: bool,
    /// Other subsystem areas in the same strongly connected component when
    /// `in_cycle` is true, sorted deterministically.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cycle_peers: Vec<String>,
    /// Subsystem areas that depend on this subsystem (incoming edges), sorted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub upstream: Vec<String>,
    /// Subsystem areas this subsystem depends on (outgoing edges), sorted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub downstream: Vec<String>,
    /// Structural role -> file count for every file under `area/`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub role_counts: BTreeMap<String, usize>,
    /// Representative public exports in this subsystem (bounded and sorted).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub key_exports: Vec<String>,
    /// Verified first-sentence module docstring from the subsystem's root or
    /// primary documented file, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module_docstring: Option<String>,
}

/// Shared architectural classification persisted on [`crate::model::AnalysisSummary`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchitectureSummary {
    /// Whether the architecture pass ran for this generation.
    #[serde(default)]
    pub computed: bool,
    /// Repo-relative file path -> structural role name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub file_roles: BTreeMap<String, String>,
    /// Subsystem architectural classifications, sorted by `(topological_depth, area)`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subsystems: Vec<SubsystemArchitecture>,
}

impl ArchitectureSummary {
    /// Look up the classified structural role for `path`.
    pub fn role_of(&self, path: &str) -> Option<&str> {
        self.file_roles.get(path).map(String::as_str)
    }

    /// Look up the subsystem architecture record for `area`.
    pub fn subsystem(&self, area: &str) -> Option<&SubsystemArchitecture> {
        self.subsystems.iter().find(|sub| sub.area == area)
    }
}

/// Directory area label for a repo-relative file path (`"."` at repository root).
pub fn file_area(path: &str) -> String {
    Path::new(path)
        .parent()
        .and_then(|parent| parent.to_str())
        .filter(|parent| !parent.is_empty() && *parent != ".")
        .unwrap_or(".")
        .replace('\\', "/")
}

/// Whether an edge kind represents cross-subsystem dependency coupling.
///
/// Mirrors `devmap-query/src/manifest.rs::is_area_coupling` so both crates
/// evaluate the exact same dependency relation.
pub fn is_area_coupling(kind: EdgeKind) -> bool {
    matches!(
        kind,
        EdgeKind::Calls
            | EdgeKind::References
            | EdgeKind::Imports
            | EdgeKind::Extends
            | EdgeKind::Implements
            | EdgeKind::HandlesRoute
    )
}

fn path_suffix(lower_name: &str) -> &str {
    match lower_name.rsplit_once('.') {
        Some((_, suffix)) => suffix,
        None => "",
    }
}

/// Deterministically classify an indexed file into its structural role using
/// path/extension rules, wiring annotations, routes, exports, and AST symbol
/// kinds.
///
/// Ordered most-specific first, first match wins:
/// `tests` > `migrations` > `docs` > `config` > `scripts` > `entry` > `api` >
/// `models` > `services` > `ui` > `library` > `internal` > `other`.
pub fn classify_file_role(ext: &Extraction) -> &'static str {
    let path = ext.file_path.as_str();
    let normalized = path.replace('\\', "/");
    let lowered = format!("/{}", normalized.trim_start_matches('/')).to_ascii_lowercase();
    let lower_name = lowered.rsplit('/').next().unwrap_or("");
    let suffix = path_suffix(lower_name);

    // 1. Tests and fixtures always win so a test under `routes/` or `models/`
    //    never pollutes production role buckets.
    if devmap_extract::languages::is_test_path(path)
        || ext
            .wiring
            .iter()
            .any(|w| matches!(w.kind, WiringKind::TestFile | WiringKind::Fixture))
    {
        return "tests";
    }

    // 2. Database migrations.
    if ["/migrations/", "/migrate", "migration_"]
        .iter()
        .any(|token| lowered.contains(token))
    {
        return "migrations";
    }

    // 3. Documentation (matches `file_kind` doc rules).
    let in_doc_dir = lowered
        .split('/')
        .any(|segment| matches!(segment, "docs" | "doc"));
    if in_doc_dir || matches!(suffix, "md" | "markdown" | "rst" | "adoc") {
        return "docs";
    }

    // 4. Configuration files and tool configs (matches `file_kind` config rules).
    if matches!(
        suffix,
        "yaml" | "yml" | "toml" | "json" | "ini" | "cfg" | "env"
    ) || lower_name.starts_with(".env")
        || ["/config", ".config.", "settings"]
            .iter()
            .any(|token| lowered.contains(token))
        || ext
            .wiring
            .iter()
            .any(|w| matches!(w.kind, WiringKind::ToolConfig))
    {
        return "config";
    }

    // 5. Shell / automation scripts.
    if matches!(suffix, "sh" | "bash" | "zsh" | "ps1" | "bat") {
        return "scripts";
    }

    // 6. Entry points and target roots.
    if [
        "/main.",
        "/index.",
        "/__main__.",
        "/app.",
        "/server.",
        "/cmd/",
    ]
    .iter()
    .any(|token| lowered.contains(token))
        || ext.wiring.iter().any(|w| {
            matches!(
                w.kind,
                WiringKind::ScriptEntry
                    | WiringKind::Launcher
                    | WiringKind::ConfigEntryPoint
                    | WiringKind::TargetRoot
            )
        })
    {
        return "entry";
    }

    // 7. API / route / handler surfaces (from extracted routes, framework
    //    decorators, or path conventions).
    if !ext.routes.is_empty()
        || ext
            .symbols
            .iter()
            .any(|s| matches!(s.kind, SymbolKind::Route | SymbolKind::Endpoint))
        || ext
            .wiring
            .iter()
            .any(|w| matches!(w.kind, WiringKind::FrameworkDecorator))
        || [
            "/router",
            "/routes",
            "/handler",
            "/controller",
            "/api/",
            "/endpoints",
            "/mcp",
            "/rpc",
            "/http",
            "/grpc",
            "/graphql",
        ]
        .iter()
        .any(|token| lowered.contains(token))
    {
        return "api";
    }

    // 8. Data models, schemas, ambient type declarations, and type-dominant ASTs.
    let mut type_decls = 0usize;
    let mut callable_decls = 0usize;
    let mut any_code_decl = false;
    let mut any_exported_decl = ext.exports.iter().any(|e| e.module_specifier.is_some());
    let mut has_ui_symbol = false;

    for sym in &ext.symbols {
        match sym.kind {
            SymbolKind::File
            | SymbolKind::Module
            | SymbolKind::Subsystem
            | SymbolKind::Community => {}
            SymbolKind::Struct | SymbolKind::Enum | SymbolKind::Interface | SymbolKind::Trait => {
                type_decls += 1;
                any_code_decl = true;
                if sym.is_exported {
                    any_exported_decl = true;
                }
            }
            SymbolKind::Class => {
                any_code_decl = true;
                if sym.is_exported {
                    any_exported_decl = true;
                }
            }
            SymbolKind::Function | SymbolKind::Method => {
                callable_decls += 1;
                any_code_decl = true;
                if sym.is_exported {
                    any_exported_decl = true;
                }
            }
            SymbolKind::Macro => {
                any_code_decl = true;
                if sym.is_exported {
                    any_exported_decl = true;
                }
            }
            SymbolKind::Field | SymbolKind::Variable | SymbolKind::EventSubscriber => {
                any_code_decl = true;
            }
            SymbolKind::MarkupAnchor | SymbolKind::StyleRule => {
                has_ui_symbol = true;
            }
            SymbolKind::Route | SymbolKind::Endpoint | SymbolKind::Dependency => {}
        }
    }

    if [
        "/model",
        "/schema",
        "/types.",
        "/type.",
        "/entities",
        "/entity",
        ".proto",
    ]
    .iter()
    .any(|token| lowered.contains(token))
        || ext
            .wiring
            .iter()
            .any(|w| matches!(w.kind, WiringKind::AmbientDeclaration))
        || (type_decls > 0 && type_decls >= callable_decls)
    {
        return "models";
    }

    // 9. Services, clients, adapters, stores, engines, and daemons.
    if [
        "/service",
        "/client",
        "/provider",
        "/adapter",
        "/repository",
        "/store",
        "/db",
        "/storage",
        "/cache",
        "/daemon",
        "/worker",
        "/engine",
    ]
    .iter()
    .any(|token| lowered.contains(token))
    {
        return "services";
    }

    // 10. UI templates, components, markup, and stylesheets.
    if matches!(
        suffix,
        "svelte" | "vue" | "astro" | "tsx" | "jsx" | "html" | "htm" | "css" | "scss"
    ) || has_ui_symbol
    {
        return "ui";
    }

    // 11. Public library / package modules (exports or package markers).
    if any_exported_decl
        || ext.wiring.iter().any(|w| {
            matches!(
                w.kind,
                WiringKind::PackageMarker | WiringKind::ReExportPackage
            )
        })
    {
        return "library";
    }

    // 12. Internal implementation modules with non-exported declarations.
    if any_code_decl {
        return "internal";
    }

    // 13. Unclassified residue.
    "other"
}

/// Deterministic dominant-directory projection of a Louvain community.
pub struct CommunitySelection<'a> {
    pub community: &'a CommunityReport,
    pub area: String,
    pub representative_path: String,
    pub entry_points: Vec<String>,
    pub prod_member_count: usize,
    pub total_member_count: usize,
}

/// Select a community's dominant directory and representative production files.
///
/// Excludes test paths via `devmap_extract::languages::is_test_path` unless the
/// community contains only tests. Prefers non-root directories whenever any
/// non-root candidate exists, choosing the directory with the highest member
/// count and breaking ties deterministically by shorter path length and then
/// lexicographical order.
pub fn select_community_representative(comm: &CommunityReport) -> Option<CommunitySelection<'_>> {
    if comm.members.is_empty() {
        return None;
    }
    let prod_members: Vec<&str> = comm
        .members
        .iter()
        .map(String::as_str)
        .filter(|path| !devmap_extract::languages::is_test_path(path))
        .collect();
    let prod_member_count = prod_members.len();
    let total_member_count = comm.members.len();

    let candidates: Vec<&str> = if prod_member_count > 0 {
        prod_members
    } else {
        comm.members.iter().map(String::as_str).collect()
    };

    let mut by_area: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
    for path in candidates {
        by_area.entry(file_area(path)).or_default().insert(path);
    }

    let has_non_root = by_area.keys().any(|area| area != ".");
    let (area, dominant_members) = by_area
        .into_iter()
        .filter(|(area, _)| !has_non_root || area != ".")
        .min_by(|(left_area, left_members), (right_area, right_members)| {
            right_members
                .len()
                .cmp(&left_members.len())
                .then_with(|| left_area.len().cmp(&right_area.len()))
                .then_with(|| left_area.cmp(right_area))
        })?;

    let representative_path = (*dominant_members.iter().next()?).to_string();
    let entry_points = dominant_members
        .into_iter()
        .take(2)
        .map(str::to_string)
        .collect();

    Some(CommunitySelection {
        community: comm,
        area,
        representative_path,
        entry_points,
        prod_member_count,
        total_member_count,
    })
}

/// Rank communities by production member count descending, then total member
/// count descending, with total deterministic tie-breaking.
pub fn ranked_communities(communities: &[CommunityReport]) -> Vec<CommunitySelection<'_>> {
    let mut ranked: Vec<CommunitySelection<'_>> = communities
        .iter()
        .filter_map(select_community_representative)
        .collect();
    ranked.sort_by(|a, b| {
        b.prod_member_count
            .cmp(&a.prod_member_count)
            .then_with(|| b.total_member_count.cmp(&a.total_member_count))
            .then_with(|| a.area.cmp(&b.area))
            .then_with(|| a.representative_path.cmp(&b.representative_path))
            .then_with(|| a.community.members.cmp(&b.community.members))
            .then_with(|| a.community.name.cmp(&b.community.name))
            .then_with(|| a.community.community_id.cmp(&b.community.community_id))
    });
    ranked
}

/// The subsystems a generation publishes: ranked communities whose dominant
/// area is a real directory with at least one indexed file under it, one per
/// area, at most [`SUBSYSTEM_AREA_CAP`]. The second value counts the
/// communities skipped for having no such area while filling the cap.
///
/// The one rule both the architecture pass and `manifest.rs` select by, so
/// every area the map emits has an architecture record.
pub fn select_subsystem_communities<'a>(
    file_paths: &BTreeSet<&str>,
    communities: &'a [CommunityReport],
) -> (Vec<CommunitySelection<'a>>, usize) {
    let mut seen_areas: BTreeSet<String> = BTreeSet::new();
    let mut kept: Vec<CommunitySelection<'a>> = Vec::new();
    let mut dropped_no_area = 0usize;
    for selection in ranked_communities(communities) {
        if kept.len() >= SUBSYSTEM_AREA_CAP {
            break;
        }
        if selection.area == "." {
            dropped_no_area += 1;
            continue;
        }
        let prefix = format!("{}/", selection.area);
        let has_indexed_files = file_paths
            .range(prefix.as_str()..)
            .next()
            .is_some_and(|path| path.starts_with(&prefix));
        if !has_indexed_files {
            dropped_no_area += 1;
            continue;
        }
        if !seen_areas.insert(selection.area.clone()) {
            continue;
        }
        kept.push(selection);
    }
    (kept, dropped_no_area)
}

/// Select the canonical subsystem directory areas from `communities` by
/// [`select_subsystem_communities`], the rule `manifest.rs` emits by.
pub fn select_subsystem_areas(
    extractions: &[Extraction],
    communities: &[CommunityReport],
) -> Vec<String> {
    let file_paths: BTreeSet<&str> = extractions.iter().map(|e| e.file_path.as_str()).collect();
    select_subsystem_communities(&file_paths, communities)
        .0
        .into_iter()
        .map(|selection| selection.area)
        .collect()
}

/// Compute the authoritative [`ArchitectureSummary`] for a generation.
pub fn analyze_architecture(
    extractions: &[Extraction],
    edges: &[ResolvedEdge],
    communities: &[CommunityReport],
) -> ArchitectureSummary {
    let mut file_roles: BTreeMap<String, String> = BTreeMap::new();
    for ext in extractions {
        file_roles.insert(ext.file_path.clone(), classify_file_role(ext).to_string());
    }

    let subsystem_areas = select_subsystem_areas(extractions, communities);
    if subsystem_areas.is_empty() {
        return ArchitectureSummary {
            computed: true,
            file_roles,
            subsystems: Vec::new(),
        };
    }

    // Longest-prefix match table for assigning file endpoints to subsystem areas.
    let mut lookup_areas = subsystem_areas.clone();
    lookup_areas.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));

    let file_paths: BTreeSet<&str> = extractions.iter().map(|e| e.file_path.as_str()).collect();
    let mut member_file: BTreeMap<&str, &str> = BTreeMap::new();
    for edge in edges {
        if edge.edge_kind == EdgeKind::MemberOf
            && !file_paths.contains(edge.target_file.as_str())
            && file_paths.contains(edge.source_file.as_str())
        {
            member_file
                .entry(edge.target_file.as_str())
                .and_modify(|existing| {
                    if edge.source_file.as_str() < *existing {
                        *existing = edge.source_file.as_str();
                    }
                })
                .or_insert(edge.source_file.as_str());
        }
    }

    // Sorted subsystem areas form the vertices `0..N` of the directed coupling graph.
    let mut sorted_areas = subsystem_areas;
    sorted_areas.sort();
    sorted_areas.dedup();
    let area_index: BTreeMap<&str, u32> = sorted_areas
        .iter()
        .enumerate()
        .map(|(idx, area)| (area.as_str(), idx as u32))
        .collect();

    let mut directed_pairs: BTreeSet<(u32, u32)> = BTreeSet::new();
    let mut upstream_by_area: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
    let mut downstream_by_area: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();

    for edge in edges {
        if !is_area_coupling(edge.edge_kind) {
            continue;
        }
        if confidence_millis(edge.confidence.0) < EXTRACTED_FLOOR_MILLIS {
            continue;
        }
        if edge.source_file == edge.target_file {
            continue;
        }
        let from_file = member_file
            .get(edge.source_file.as_str())
            .copied()
            .unwrap_or(edge.source_file.as_str());
        let to_file = member_file
            .get(edge.target_file.as_str())
            .copied()
            .unwrap_or(edge.target_file.as_str());

        let Some(from_area) = longest_matching_area(from_file, &lookup_areas) else {
            continue;
        };
        let Some(to_area) = longest_matching_area(to_file, &lookup_areas) else {
            continue;
        };
        if from_area == to_area {
            continue;
        }
        let (Some(&u), Some(&v)) = (area_index.get(from_area), area_index.get(to_area)) else {
            continue;
        };
        if directed_pairs.insert((u, v)) {
            downstream_by_area
                .entry(u as usize)
                .or_default()
                .insert(to_area.to_string());
            upstream_by_area
                .entry(v as usize)
                .or_default()
                .insert(from_area.to_string());
        }
    }

    let n = sorted_areas.len();
    let mut adjacency: Vec<Vec<u32>> = vec![Vec::new(); n];
    for &(u, v) in &directed_pairs {
        adjacency[u as usize].push(v);
    }

    let (depths, tiers, in_cycle_flags, cycle_peers) =
        condense_and_layer(&sorted_areas, &adjacency);

    // Index extractions by path for per-subsystem summaries.
    let by_path: BTreeMap<&str, &Extraction> = extractions
        .iter()
        .map(|ext| (ext.file_path.as_str(), ext))
        .collect();

    let mut subsystems: Vec<SubsystemArchitecture> = Vec::with_capacity(n);
    for (idx, area) in sorted_areas.iter().enumerate() {
        let prefix = format!("{area}/");
        let area_extractions: Vec<&Extraction> = by_path
            .iter()
            .filter(|(path, _)| path.starts_with(&prefix))
            .map(|(_, ext)| *ext)
            .collect();

        let mut role_counts: BTreeMap<String, usize> = BTreeMap::new();
        for ext in &area_extractions {
            if let Some(role) = file_roles.get(&ext.file_path) {
                *role_counts.entry(role.clone()).or_default() += 1;
            }
        }

        let key_exports = select_key_exports(area, &area_extractions);
        let module_docstring = select_subsystem_docstring(area, &area_extractions);

        subsystems.push(SubsystemArchitecture {
            area: area.clone(),
            layer: tiers[idx],
            topological_depth: depths[idx],
            in_cycle: in_cycle_flags[idx],
            cycle_peers: cycle_peers[idx].clone(),
            upstream: upstream_by_area
                .remove(&idx)
                .map(|set| set.into_iter().collect())
                .unwrap_or_default(),
            downstream: downstream_by_area
                .remove(&idx)
                .map(|set| set.into_iter().collect())
                .unwrap_or_default(),
            role_counts,
            key_exports,
            module_docstring,
        });
    }

    subsystems.sort_by(|a, b| {
        a.topological_depth
            .cmp(&b.topological_depth)
            .then_with(|| a.area.cmp(&b.area))
    });

    ArchitectureSummary {
        computed: true,
        file_roles,
        subsystems,
    }
}

/// Condense a directed subsystem graph into its SCC DAG and compute exact
/// topological depths, [`LayerTier`] assignments, and cycle memberships.
///
/// Exposed for direct unit testing of acyclic, cyclic, and disconnected graphs.
pub fn condense_and_layer(
    areas: &[String],
    adjacency: &[Vec<u32>],
) -> (Vec<u32>, Vec<LayerTier>, Vec<bool>, Vec<Vec<String>>) {
    let n = areas.len();
    if n == 0 {
        return (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    }

    let mut sccs = strongly_connected_components(adjacency);
    // Sort members inside each SCC and sort SCCs by their smallest member so
    // component numbering is 100% deterministic.
    for scc in &mut sccs {
        scc.sort_unstable();
    }
    sccs.sort();

    let num_sccs = sccs.len();
    let mut comp_of = vec![0usize; n];
    for (cid, scc) in sccs.iter().enumerate() {
        for &node in scc {
            comp_of[node as usize] = cid;
        }
    }

    let mut dag_out: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); num_sccs];
    let mut dag_in_deg: Vec<usize> = vec![0; num_sccs];
    for (u, neighbors) in adjacency.iter().enumerate() {
        let cu = comp_of[u];
        for &v in neighbors {
            let cv = comp_of[v as usize];
            if cu != cv && dag_out[cu].insert(cv) {
                dag_in_deg[cv] += 1;
            }
        }
    }

    // Longest-path topological depth from roots (`dag_in_deg == 0`).
    let mut rem_in = dag_in_deg.clone();
    let mut queue: VecDeque<usize> = VecDeque::new();
    let mut comp_depth: Vec<u32> = vec![0; num_sccs];
    for (cid, &deg) in rem_in.iter().enumerate() {
        if deg == 0 {
            queue.push_back(cid);
        }
    }
    while let Some(c) = queue.pop_front() {
        let next_depth = comp_depth[c].saturating_add(1);
        for &next in &dag_out[c] {
            if next_depth > comp_depth[next] {
                comp_depth[next] = next_depth;
            }
            rem_in[next] -= 1;
            if rem_in[next] == 0 {
                queue.push_back(next);
            }
        }
    }

    let max_depth = comp_depth.iter().copied().max().unwrap_or(0);

    let mut depths = vec![0u32; n];
    let mut tiers = vec![LayerTier::Isolated; n];
    let mut in_cycle_flags = vec![false; n];
    let mut cycle_peers: Vec<Vec<String>> = vec![Vec::new(); n];

    for (cid, scc) in sccs.iter().enumerate() {
        let is_cycle = scc.len() >= 2;
        let in_d = dag_in_deg[cid];
        let out_d = dag_out[cid].len();
        let depth = comp_depth[cid];

        let tier = if in_d == 0 && out_d == 0 && !is_cycle {
            LayerTier::Isolated
        } else if in_d == 0 && out_d > 0 {
            LayerTier::Entry
        } else if out_d == 0 && in_d > 0 {
            LayerTier::Foundation
        } else if in_d == 0 && out_d == 0 && is_cycle {
            LayerTier::Domain
        } else if depth.saturating_mul(2) <= max_depth {
            LayerTier::Orchestration
        } else {
            LayerTier::Domain
        };

        for &node in scc {
            let idx = node as usize;
            depths[idx] = depth;
            tiers[idx] = tier;
            in_cycle_flags[idx] = is_cycle;
            if is_cycle {
                let mut peers: Vec<String> = scc
                    .iter()
                    .filter(|&&other| other != node)
                    .map(|&other| areas[other as usize].clone())
                    .collect();
                peers.sort();
                cycle_peers[idx] = peers;
            }
        }
    }

    (depths, tiers, in_cycle_flags, cycle_peers)
}

fn longest_matching_area<'a>(path: &str, lookup_areas: &'a [String]) -> Option<&'a str> {
    let normalized = path.replace('\\', "/");
    for area in lookup_areas {
        if normalized == *area
            || (normalized.starts_with(area.as_str())
                && normalized.as_bytes().get(area.len()) == Some(&b'/'))
        {
            return Some(area.as_str());
        }
    }
    None
}

fn root_file_priority(area: &str, path: &str) -> u8 {
    let basename = path.rsplit('/').next().unwrap_or(path);
    let area_leaf = area.rsplit('/').next().unwrap_or(area);
    let rel_depth = path
        .strip_prefix(area)
        .map(|rest| rest.trim_start_matches('/').matches('/').count())
        .unwrap_or(99);
    if rel_depth == 0 {
        match basename {
            "lib.rs" | "mod.rs" | "__init__.py" | "index.ts" | "index.tsx" | "index.js"
            | "doc.go" => return 0,
            "main.rs" | "main.py" | "main.go" | "app.py" | "app.ts" => return 1,
            _ => {
                let stem = basename
                    .rsplit_once('.')
                    .map(|(s, _)| s)
                    .unwrap_or(basename);
                if stem == area_leaf {
                    return 2;
                }
                return 3;
            }
        }
    }
    4
}

fn select_subsystem_docstring(area: &str, extractions: &[&Extraction]) -> Option<String> {
    let mut candidates: Vec<(u8, &str, &str)> = extractions
        .iter()
        .filter(|ext| !devmap_extract::languages::is_test_path(&ext.file_path))
        .filter_map(|ext| {
            ext.module_docstring.as_deref().map(|doc| {
                (
                    root_file_priority(area, &ext.file_path),
                    ext.file_path.as_str(),
                    doc,
                )
            })
        })
        .collect();
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    candidates.first().map(|(_, _, doc)| (*doc).to_string())
}

fn select_key_exports(area: &str, extractions: &[&Extraction]) -> Vec<String> {
    let mut ranked: Vec<(u8, u8, &str)> = Vec::new();
    for ext in extractions {
        if devmap_extract::languages::is_test_path(&ext.file_path) {
            continue;
        }
        let file_prio = root_file_priority(area, &ext.file_path);
        for sym in &ext.symbols {
            if !sym.is_exported {
                continue;
            }
            if sym.name.is_empty() || sym.name.starts_with('_') {
                continue;
            }
            let kind_prio = match sym.kind {
                SymbolKind::Struct
                | SymbolKind::Enum
                | SymbolKind::Trait
                | SymbolKind::Interface
                | SymbolKind::Class => 0,
                SymbolKind::Function => 1,
                SymbolKind::Macro => 2,
                _ => continue,
            };
            ranked.push((file_prio, kind_prio, sym.name.as_str()));
        }
    }
    ranked.sort();
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for (_, _, name) in ranked {
        if seen.insert(name) {
            out.push(name.to_string());
            if out.len() >= KEY_EXPORTS_CAP {
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn condense_and_layer_handles_four_tier_acyclic_dag() {
        let areas = vec![
            "a_cli".to_string(),
            "b_orchestrator".to_string(),
            "c_domain".to_string(),
            "d_foundation".to_string(),
            "e_isolated".to_string(),
        ];
        // a -> b -> c -> d; e isolated
        let adj = vec![vec![1], vec![2], vec![3], vec![], vec![]];
        let (depths, tiers, in_cycle, peers) = condense_and_layer(&areas, &adj);

        assert_eq!(depths, vec![0, 1, 2, 3, 0]);
        assert_eq!(
            tiers,
            vec![
                LayerTier::Entry,
                LayerTier::Orchestration,
                LayerTier::Domain,
                LayerTier::Foundation,
                LayerTier::Isolated,
            ]
        );
        assert_eq!(in_cycle, vec![false, false, false, false, false]);
        assert!(peers.iter().all(Vec::is_empty));
    }

    #[test]
    fn condense_and_layer_handles_cyclic_scc_and_downstream_foundation() {
        let areas = vec![
            "api".to_string(),
            "cycle_a".to_string(),
            "cycle_b".to_string(),
            "core".to_string(),
        ];
        // api -> cycle_a <-> cycle_b -> core
        let adj = vec![vec![1], vec![2, 3], vec![1], vec![]];
        let (depths, tiers, in_cycle, peers) = condense_and_layer(&areas, &adj);

        assert_eq!(depths, vec![0, 1, 1, 2]);
        assert_eq!(
            tiers,
            vec![
                LayerTier::Entry,
                LayerTier::Orchestration,
                LayerTier::Orchestration,
                LayerTier::Foundation,
            ]
        );
        assert_eq!(in_cycle, vec![false, true, true, false]);
        assert_eq!(peers[1], vec!["cycle_b".to_string()]);
        assert_eq!(peers[2], vec!["cycle_a".to_string()]);
    }

    #[test]
    fn condense_and_layer_handles_standalone_cycle_deterministically() {
        let areas = vec!["alpha".to_string(), "beta".to_string()];
        let adj = vec![vec![1], vec![0]];
        let (depths, tiers, in_cycle, peers) = condense_and_layer(&areas, &adj);

        assert_eq!(depths, vec![0, 0]);
        assert_eq!(tiers, vec![LayerTier::Domain, LayerTier::Domain]);
        assert_eq!(in_cycle, vec![true, true]);
        assert_eq!(peers[0], vec!["beta".to_string()]);
        assert_eq!(peers[1], vec!["alpha".to_string()]);
    }

    #[cfg(feature = "parse")]
    #[test]
    fn classify_file_role_uses_ast_and_path_signals() {
        let lib = devmap_extract::extract_file(
            "crates/core/src/engine.rs",
            "//! Core engine.\npub fn execute() -> i32 { 1 }\n",
        );
        // `engine` path token -> services; non-service exported module -> library.
        assert_eq!(classify_file_role(&lib), "services");

        let pure_lib = devmap_extract::extract_file(
            "crates/core/src/planner.rs",
            "pub fn plan() -> i32 { 1 }\n",
        );
        assert_eq!(classify_file_role(&pure_lib), "library");

        let types_only = devmap_extract::extract_file(
            "crates/core/src/ir.rs",
            "pub struct Node { pub id: u32 }\npub enum Edge { Call }\n",
        );
        assert_eq!(classify_file_role(&types_only), "models");

        let internal_mod = devmap_extract::extract_file(
            "crates/core/src/helpers.py",
            "def _scratch():\n    return 42\n",
        );
        assert_eq!(classify_file_role(&internal_mod), "internal");

        let test_mod = devmap_extract::extract_file(
            "crates/core/routes/test_api.py",
            "def test_ok():\n    assert True\n",
        );
        assert_eq!(classify_file_role(&test_mod), "tests");
    }
}
