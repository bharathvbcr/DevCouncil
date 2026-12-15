//! Canonical repository architecture model.
//!
//! Computes subsystems, materialized ancestor directory chains, file
//! memberships, cross-subsystem dependency edges, and dual-axis layer
//! classifications (`semantic_layer` + `topology_role`) in one deterministic
//! pass.
//!
//! Every storage table (`devmap-store`), manifest (`repo_map.json`), graph
//! artifact (`code_graph.json`), HTML visualization (`viz.rs`), and layered
//! impact query (`devmap impact --layers`) projects from this model so all
//! DevMap surfaces agree on subsystem IDs, parent links, semantic layers, and
//! topology roles.
//!
//! All collections use [`BTreeMap`] / [`BTreeSet`] and explicit tie-breakers
//! so repeated runs on the same generation produce identical bytes.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use devmap_extract::model::{Extraction, WiringKind};
use devmap_resolve::model::ResolvedEdge;
use serde::{Deserialize, Serialize};

use crate::model::CommunityReport;

/// Maximum number of sample file-to-file handoff edges retained per subsystem
/// pair.
pub const MAX_SAMPLE_SUBSYSTEM_EDGES: usize = 8;

/// Canonical semantic layer aggregate row (persisted in `generation_layers`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalLayer {
    pub layer_name: String,
    pub rank: i32,
    pub subsystem_count: u32,
    pub file_count: u32,
}

/// Canonical subsystem node (persisted in `generation_subsystems` and projected
/// into `repo_map.json`, `code_graph.json`, `viz.rs`, and `impact --layers`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanonicalSubsystem {
    pub subsystem_id: String,
    pub name: String,
    /// Primary semantic layer (`ui`, `cli`, `api`, `service`, `core`, `data`,
    /// `infra`, `tests`, `other`).
    pub semantic_layer: String,
    /// Coupling/topology role (`entry`, `orchestration`, `domain`,
    /// `foundation`, `isolated`).
    pub topology_role: String,
    pub parent_id: Option<String>,
    pub depth: u32,
    pub summary: String,
    pub cohesion_score: f32,
    pub file_count: u32,
    pub symbol_count: u32,
    pub entry_points: Vec<String>,
}

/// Canonical file-to-subsystem membership row (persisted in
/// `generation_file_subsystems`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalFileSubsystem {
    pub file_path: String,
    pub subsystem_id: String,
    pub semantic_layer: String,
    pub topology_role: String,
    pub is_entry_point: bool,
}

/// Canonical directed cross-subsystem dependency edge (persisted in
/// `generation_subsystem_edges`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalSubsystemEdge {
    pub source_subsystem: String,
    pub target_subsystem: String,
    pub edge_count: u32,
    pub sample_edges: Vec<String>,
}

/// Complete deterministic canonical architecture model for one generation.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ArchitectureModel {
    pub layers: Vec<CanonicalLayer>,
    pub subsystems: Vec<CanonicalSubsystem>,
    pub files: Vec<CanonicalFileSubsystem>,
    pub edges: Vec<CanonicalSubsystemEdge>,
}

impl ArchitectureModel {
    /// Compute the canonical architecture model in a single deterministic pass.
    ///
    /// Materializes every missing intermediate parent directory so every
    /// non-root `parent_id` points to an existing subsystem in `subsystems`
    /// and every ancestor chain terminates at a root (`parent_id == None`).
    pub fn build(
        extractions: &[Extraction],
        edges: &[ResolvedEdge],
        communities: &[CommunityReport],
    ) -> Self {
        // 1. Direct file -> subsystem_id mapping.
        let mut sub_files: BTreeMap<String, Vec<&Extraction>> = BTreeMap::new();
        let mut file_to_subsystem: BTreeMap<String, String> = BTreeMap::new();
        for ext in extractions {
            let sub_id = subsystem_id_for_path(&ext.file_path);
            file_to_subsystem.insert(ext.file_path.clone(), sub_id.clone());
            sub_files.entry(sub_id).or_default().push(ext);
        }

        // 2. Materialize every missing intermediate parent directory so there
        //    are zero dangling `parent_id` references.
        let mut all_sub_ids: BTreeSet<String> = sub_files.keys().cloned().collect();
        materialize_parent_subsystems(&mut all_sub_ids);

        // 3. Best community cohesion per subsystem from Louvain communities.
        let mut sub_cohesion: BTreeMap<String, (f32, usize)> = BTreeMap::new();
        for comm in communities {
            let mut counts: BTreeMap<String, usize> = BTreeMap::new();
            for member in &comm.members {
                let sub_id = subsystem_id_for_path(member);
                *counts.entry(sub_id).or_default() += 1;
            }
            for (sub_id, member_count) in counts {
                let entry = sub_cohesion.entry(sub_id).or_insert((0.0, 0));
                if member_count > entry.1 {
                    *entry = (comm.cohesion_score, member_count);
                }
            }
        }

        // 4. Cross-subsystem edges from resolved edges (between direct file
        //    subsystems).
        let mut edge_counts: BTreeMap<(String, String), (u32, BTreeSet<String>)> = BTreeMap::new();
        for edge in edges {
            let Some(src_sub) = file_to_subsystem.get(&edge.source_file) else {
                continue;
            };
            let Some(dst_sub) = file_to_subsystem.get(&edge.target_file) else {
                continue;
            };
            if src_sub == dst_sub {
                continue;
            }
            let entry = edge_counts
                .entry((src_sub.clone(), dst_sub.clone()))
                .or_insert_with(|| (0, BTreeSet::new()));
            entry.0 = entry.0.saturating_add(1);
            if entry.1.len() < MAX_SAMPLE_SUBSYSTEM_EDGES {
                entry
                    .1
                    .insert(format!("{} -> {}", edge.source_file, edge.target_file));
            }
        }

        let canonical_edges: Vec<CanonicalSubsystemEdge> = edge_counts
            .into_iter()
            .map(
                |((source_subsystem, target_subsystem), (edge_count, samples))| {
                    CanonicalSubsystemEdge {
                        source_subsystem,
                        target_subsystem,
                        edge_count,
                        sample_edges: samples.into_iter().collect(),
                    }
                },
            )
            .collect();

        // 5. Compute subtree-external fan-in / fan-out and descendant file
        //    slices so both leaf subsystems and materialized parent directories
        //    get accurate `topology_role` and `semantic_layer`.
        let mut subtree_paths: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        let mut subtree_has_entry: BTreeSet<&str> = BTreeSet::new();
        for (sub_id, exts) in &sub_files {
            let has_entry = exts.iter().any(|e| is_entry_point_extraction(e));
            for ancestor in self_and_ancestors_in(&all_sub_ids, sub_id) {
                let list = subtree_paths.entry(ancestor).or_default();
                for ext in exts {
                    list.push(ext.file_path.as_str());
                }
                if has_entry {
                    subtree_has_entry.insert(ancestor);
                }
            }
        }
        for paths in subtree_paths.values_mut() {
            paths.sort_unstable();
            paths.dedup();
        }

        let mut fan_in_sets: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        let mut fan_out_sets: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for edge in &canonical_edges {
            let src = edge.source_subsystem.as_str();
            let dst = edge.target_subsystem.as_str();
            for anc in self_and_ancestors_in(&all_sub_ids, src) {
                if !is_in_subsystem_subtree(dst, anc) {
                    fan_out_sets.entry(anc).or_default().insert(dst);
                }
            }
            for anc in self_and_ancestors_in(&all_sub_ids, dst) {
                if !is_in_subsystem_subtree(src, anc) {
                    fan_in_sets.entry(anc).or_default().insert(src);
                }
            }
        }

        // 6. Build canonical subsystems, files, and semantic layer aggregates.
        let mut subsystems = Vec::with_capacity(all_sub_ids.len());
        let mut files = Vec::with_capacity(extractions.len());
        let mut layer_acc: BTreeMap<String, (i32, u32, u32)> = BTreeMap::new();

        for sub_id in &all_sub_ids {
            let direct_exts = sub_files.get(sub_id).map(Vec::as_slice).unwrap_or(&[]);
            let mut direct_paths: Vec<&str> =
                direct_exts.iter().map(|e| e.file_path.as_str()).collect();
            direct_paths.sort_unstable();

            let layer_paths: &[&str] = if !direct_paths.is_empty() {
                &direct_paths
            } else {
                subtree_paths
                    .get(sub_id.as_str())
                    .map(Vec::as_slice)
                    .unwrap_or(&[])
            };
            let (semantic_layer, rank) = infer_semantic_layer(sub_id, layer_paths);

            let fan_in = fan_in_sets.get(sub_id.as_str()).map_or(0, BTreeSet::len);
            let fan_out = fan_out_sets.get(sub_id.as_str()).map_or(0, BTreeSet::len);
            let has_entry_root = subtree_has_entry.contains(sub_id.as_str());
            let topology_role = classify_topology_role(has_entry_root, fan_in, fan_out);

            let parent_id = parent_subsystem_of(sub_id);
            let depth = subsystem_depth(sub_id);

            let mut entry_points: Vec<String> = direct_exts
                .iter()
                .filter(|e| is_entry_point_extraction(e))
                .map(|e| e.file_path.clone())
                .collect();
            entry_points.sort();
            entry_points.dedup();

            let symbol_count: u32 = direct_exts
                .iter()
                .map(|e| e.symbols.len() as u32)
                .fold(0u32, u32::saturating_add);
            let file_count = direct_exts.len() as u32;
            let cohesion_score = sub_cohesion
                .get(sub_id)
                .map(|(score, _)| *score)
                .unwrap_or(0.0);
            let summary = build_subsystem_summary(
                sub_id,
                semantic_layer,
                file_count,
                symbol_count,
                &entry_points,
            );

            for ext in direct_exts {
                files.push(CanonicalFileSubsystem {
                    file_path: ext.file_path.clone(),
                    subsystem_id: sub_id.clone(),
                    semantic_layer: semantic_layer.to_string(),
                    topology_role: topology_role.to_string(),
                    is_entry_point: is_entry_point_extraction(ext),
                });
            }

            let layer_entry = layer_acc
                .entry(semantic_layer.to_string())
                .or_insert((rank, 0, 0));
            layer_entry.1 = layer_entry.1.saturating_add(1);
            layer_entry.2 = layer_entry.2.saturating_add(file_count);

            subsystems.push(CanonicalSubsystem {
                subsystem_id: sub_id.clone(),
                name: sub_id.clone(),
                semantic_layer: semantic_layer.to_string(),
                topology_role: topology_role.to_string(),
                parent_id,
                depth,
                summary,
                cohesion_score,
                file_count,
                symbol_count,
                entry_points,
            });
        }

        files.sort_by(|a, b| a.file_path.cmp(&b.file_path));

        let mut layers: Vec<CanonicalLayer> = layer_acc
            .into_iter()
            .map(
                |(layer_name, (rank, subsystem_count, file_count))| CanonicalLayer {
                    layer_name,
                    rank,
                    subsystem_count,
                    file_count,
                },
            )
            .collect();
        layers.sort_by(|a, b| {
            a.rank
                .cmp(&b.rank)
                .then_with(|| a.layer_name.cmp(&b.layer_name))
        });

        ArchitectureModel {
            layers,
            subsystems,
            files,
            edges: canonical_edges,
        }
    }

    /// Lookup a canonical subsystem by its ID.
    pub fn subsystem_by_id(&self, id: &str) -> Option<&CanonicalSubsystem> {
        self.subsystems
            .binary_search_by(|s| s.subsystem_id.as_str().cmp(id))
            .ok()
            .map(|idx| &self.subsystems[idx])
    }

    /// Lookup a canonical file membership by its repo-relative path.
    pub fn file_by_path(&self, path: &str) -> Option<&CanonicalFileSubsystem> {
        self.files
            .binary_search_by(|f| f.file_path.as_str().cmp(path))
            .ok()
            .map(|idx| &self.files[idx])
    }
}

/// Canonical subsystem identifier for a repository-relative file path.
///
/// Uses the file's normalized parent directory (`/`-separated), or `"."` for
/// top-level files. Matches `devmap-query`'s `file_area` convention.
pub fn subsystem_id_for_path(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    let trimmed = normalized.trim_start_matches("./").trim_start_matches('/');
    match trimmed.rsplit_once('/') {
        Some((parent, _)) if !parent.is_empty() && parent != "." => parent.to_string(),
        _ => ".".to_string(),
    }
}

/// Immediate parent subsystem in the directory hierarchy, if any.
pub fn parent_subsystem_of(subsystem_id: &str) -> Option<String> {
    if subsystem_id == "." || subsystem_id.is_empty() {
        return None;
    }
    subsystem_id
        .rsplit_once('/')
        .map(|(parent, _)| parent.to_string())
        .filter(|parent| !parent.is_empty() && parent != ".")
}

/// Ordered ancestor chain from immediate parent up to the root subsystem.
pub fn ancestor_chain(subsystem_id: &str) -> Vec<String> {
    let mut chain = Vec::new();
    let mut current = parent_subsystem_of(subsystem_id);
    while let Some(parent) = current {
        let next = parent_subsystem_of(&parent);
        chain.push(parent);
        current = next;
    }
    chain
}

/// Insert every missing intermediate parent directory for every subsystem in
/// `sub_ids` so every non-root `parent_id` points to a member of `sub_ids`.
pub fn materialize_parent_subsystems(sub_ids: &mut BTreeSet<String>) {
    let existing: Vec<String> = sub_ids.iter().cloned().collect();
    for sub_id in existing {
        let mut current = parent_subsystem_of(&sub_id);
        while let Some(parent) = current {
            if !sub_ids.insert(parent.clone()) {
                break;
            }
            current = parent_subsystem_of(&parent);
        }
    }
}

/// Zero-based hierarchy depth of a subsystem identifier.
///
/// `"."` and single-segment areas (`"src"`, `"crates"`) have depth `0`;
/// `"src/auth"` has depth `1`; `"rust/devmap-store/src"` has depth `2`.
pub fn subsystem_depth(subsystem_id: &str) -> u32 {
    if subsystem_id == "." || subsystem_id.is_empty() {
        return 0;
    }
    subsystem_id.split('/').count().saturating_sub(1) as u32
}

/// Whether `candidate` is `root` itself or a strict descendant directory of
/// `root`.
pub fn is_in_subsystem_subtree(candidate: &str, root: &str) -> bool {
    if candidate == root {
        return true;
    }
    if root == "." || root.is_empty() {
        return false;
    }
    candidate.len() > root.len()
        && candidate.as_bytes()[root.len()] == b'/'
        && candidate.starts_with(root)
}

fn self_and_ancestors_in<'a>(all_sub_ids: &'a BTreeSet<String>, sub_id: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    if let Some(s) = all_sub_ids.get(sub_id) {
        out.push(s.as_str());
    }
    let mut current = parent_subsystem_of(sub_id);
    while let Some(parent) = current {
        if let Some(p) = all_sub_ids.get(&parent) {
            out.push(p.as_str());
        }
        current = parent_subsystem_of(&parent);
    }
    out
}

/// Deterministic semantic architectural layer name and ordering rank for a
/// subsystem (`ui`, `cli`, `api`, `service`, `core`, `data`, `infra`, `tests`,
/// `other`).
///
/// Lower rank sits closer to external entry points (UI/CLI/API); higher rank
/// sits closer to storage, infrastructure, or tests.
pub fn infer_semantic_layer(subsystem_id: &str, file_paths: &[&str]) -> (&'static str, i32) {
    let lower_area = format!("/{}/", subsystem_id.replace('\\', "/").to_ascii_lowercase());
    let has_seg = |needle: &str| lower_area.contains(needle);

    if has_seg("/test/")
        || has_seg("/tests/")
        || has_seg("/__tests__/")
        || has_seg("/spec/")
        || has_seg("/specs/")
        || has_seg("/testdata/")
        || has_seg("/fixtures/")
        || has_seg("/benchmarks/")
        || (!file_paths.is_empty() && file_paths.iter().all(|p| is_test_path(p)))
    {
        return ("tests", 6);
    }
    if has_seg("/ui/")
        || has_seg("/web/")
        || has_seg("/frontend/")
        || has_seg("/components/")
        || has_seg("/pages/")
        || has_seg("/views/")
        || has_seg("/app/")
    {
        return ("ui", 0);
    }
    if has_seg("/cli/")
        || has_seg("/cmd/")
        || has_seg("/commands/")
        || has_seg("/bin/")
        || lower_area.contains("-cli/")
    {
        return ("cli", 1);
    }
    if has_seg("/api/")
        || has_seg("/routes/")
        || has_seg("/handlers/")
        || has_seg("/controllers/")
        || has_seg("/endpoints/")
        || has_seg("/rpc/")
        || has_seg("/http/")
        || has_seg("/serve/")
        || has_seg("/server/")
        || lower_area.contains("-serve/")
    {
        return ("api", 2);
    }
    if has_seg("/service/")
        || has_seg("/services/")
        || has_seg("/query/")
        || has_seg("/engine/")
        || has_seg("/workflow/")
        || has_seg("/workflows/")
        || lower_area.contains("-query/")
    {
        return ("service", 3);
    }
    if has_seg("/store/")
        || has_seg("/storage/")
        || has_seg("/db/")
        || has_seg("/database/")
        || has_seg("/repo/")
        || has_seg("/repositories/")
        || has_seg("/models/")
        || has_seg("/schema/")
        || has_seg("/migrations/")
        || lower_area.contains("-store/")
    {
        return ("data", 4);
    }
    if has_seg("/infra/")
        || has_seg("/scripts/")
        || has_seg("/tools/")
        || has_seg("/config/")
        || has_seg("/deploy/")
        || has_seg("/ci/")
        || has_seg("/docs/")
        || has_seg("/vendor/")
    {
        return ("infra", 5);
    }
    if has_seg("/core/")
        || has_seg("/domain/")
        || has_seg("/lib/")
        || has_seg("/src/")
        || has_seg("/pkg/")
        || has_seg("/internal/")
        || has_seg("/extract/")
        || has_seg("/resolve/")
        || has_seg("/analyze/")
        || lower_area.contains("-extract/")
        || lower_area.contains("-resolve/")
        || lower_area.contains("-analyze/")
    {
        return ("core", 3);
    }
    ("other", 7)
}

/// Deterministic layer rank for a known semantic layer name.
pub fn semantic_layer_rank(layer_name: &str) -> i32 {
    match layer_name {
        "ui" => 0,
        "cli" => 1,
        "api" => 2,
        "service" | "core" => 3,
        "data" => 4,
        "infra" => 5,
        "tests" => 6,
        _ => 7,
    }
}

/// Deterministic topology role derived from entry roots and directed coupling
/// (`entry`, `orchestration`, `domain`, `foundation`, or `isolated`).
pub fn classify_topology_role(has_entry_root: bool, fan_in: usize, fan_out: usize) -> &'static str {
    if has_entry_root && fan_in == 0 {
        return "entry";
    }
    if fan_in == 0 && fan_out == 0 {
        return "isolated";
    }
    if fan_in > 0 && (fan_out == 0 || fan_in >= fan_out * 2) {
        return "foundation";
    }
    if fan_out > fan_in {
        return "orchestration";
    }
    "domain"
}

fn is_test_path(path: &str) -> bool {
    let lower = path.replace('\\', "/").to_ascii_lowercase();
    lower.contains("/test/")
        || lower.contains("/tests/")
        || lower.contains("__tests__")
        || lower.ends_with("_test.rs")
        || lower.ends_with("_test.go")
        || lower.ends_with("_test.py")
        || lower.ends_with(".test.ts")
        || lower.ends_with(".test.tsx")
        || lower.ends_with(".test.js")
        || lower.ends_with(".spec.ts")
        || lower.ends_with(".spec.js")
        || Path::new(&lower)
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| name.starts_with("test_"))
}

/// Whether wiring evidence marks this extraction as an entry point.
pub fn is_entry_point_extraction(ext: &Extraction) -> bool {
    ext.wiring.iter().any(|w| {
        matches!(
            w.kind,
            WiringKind::ScriptEntry
                | WiringKind::FrameworkDecorator
                | WiringKind::TargetRoot
                | WiringKind::ToolConfig
        )
    })
}

/// Resolve a relative import specifier (e.g. `../store/db` or `./util`) against
/// `source_file` into a normalized repo-relative target path candidate.
pub fn resolve_relative_import_path(source_file: &str, specifier: &str) -> Option<String> {
    let spec = specifier.trim();
    if !(spec.starts_with("./") || spec.starts_with("../")) {
        return None;
    }
    let normalized_source = source_file.replace('\\', "/");
    let mut parts: Vec<&str> = match normalized_source.rsplit_once('/') {
        Some((dir, _)) if !dir.is_empty() && dir != "." => dir.split('/').collect(),
        _ => Vec::new(),
    };
    for seg in spec.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

/// Build a concise deterministic summary for a subsystem.
pub fn build_subsystem_summary(
    subsystem_id: &str,
    layer_name: &str,
    file_count: u32,
    symbol_count: u32,
    entry_points: &[String],
) -> String {
    if entry_points.is_empty() {
        format!(
            "{layer_name} subsystem `{subsystem_id}` ({file_count} files, {symbol_count} symbols)"
        )
    } else {
        format!(
            "{layer_name} subsystem `{subsystem_id}` ({file_count} files, {symbol_count} symbols, {} entry points)",
            entry_points.len()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use devmap_extract::model::{Confidence, EdgeKind, WiringAnnotation};

    fn make_ext(path: &str, is_entry: bool) -> Extraction {
        let mut ext: Extraction = serde_json::from_value(serde_json::json!({
            "file_path": path,
            "language": "rust",
            "content_hash": 1,
            "parse_outcome": "Clean",
            "symbols": [],
            "imports": [],
            "calls": []
        }))
        .expect("valid test Extraction");
        if is_entry {
            ext.wiring.push(WiringAnnotation {
                kind: WiringKind::ScriptEntry,
                target_symbol: format!("{path}::main"),
                details: "main".to_string(),
            });
        }
        ext
    }

    fn make_edge(src: &str, dst: &str) -> ResolvedEdge {
        ResolvedEdge {
            source_file: src.to_string(),
            target_file: dst.to_string(),
            source_symbol: format!("{src}::a"),
            target_symbol: format!("{dst}::b"),
            edge_kind: EdgeKind::Calls,
            confidence: Confidence(0.95),
            resolution: None,
            details: None,
            evidence: None,
            access_mode: None,
        }
    }

    #[test]
    fn materializes_missing_intermediate_parent_directories_with_zero_dangling_parents() {
        let extractions = vec![
            make_ext("rust/devmap-cli/src/main.rs", true),
            make_ext("rust/devmap-store/src/db/write.rs", false),
        ];
        let edges = vec![make_edge(
            "rust/devmap-cli/src/main.rs",
            "rust/devmap-store/src/db/write.rs",
        )];

        let model = ArchitectureModel::build(&extractions, &edges, &[]);
        let ids: BTreeSet<&str> = model
            .subsystems
            .iter()
            .map(|s| s.subsystem_id.as_str())
            .collect();

        // Intermediate parents that have no direct files MUST be materialized.
        for expected in [
            "rust",
            "rust/devmap-cli",
            "rust/devmap-cli/src",
            "rust/devmap-store",
            "rust/devmap-store/src",
            "rust/devmap-store/src/db",
        ] {
            assert!(
                ids.contains(expected),
                "missing materialized subsystem {expected:?}; have {ids:?}"
            );
        }

        // Every non-root parent_id resolves to an existing subsystem row, and
        // every ancestor chain terminates at a root (`parent_id == None`).
        for sub in &model.subsystems {
            if let Some(ref parent) = sub.parent_id {
                assert!(
                    ids.contains(parent.as_str()),
                    "dangling parent_id {parent:?} on subsystem {:?}",
                    sub.subsystem_id
                );
            }
            let mut cur = sub.parent_id.as_deref();
            let mut steps = 0usize;
            while let Some(p) = cur {
                let parent_sub = model
                    .subsystem_by_id(p)
                    .expect("ancestor must exist in model");
                cur = parent_sub.parent_id.as_deref();
                steps += 1;
                assert!(steps < 64, "cycle in parent chain");
            }
        }

        // Dual-axis checks:
        let cli = model.subsystem_by_id("rust/devmap-cli/src").unwrap();
        assert_eq!(cli.semantic_layer, "cli");
        assert_eq!(cli.topology_role, "entry");

        let cli_pkg = model.subsystem_by_id("rust/devmap-cli").unwrap();
        assert_eq!(cli_pkg.semantic_layer, "cli");
        assert_eq!(cli_pkg.topology_role, "entry");

        let db = model.subsystem_by_id("rust/devmap-store/src/db").unwrap();
        assert_eq!(db.semantic_layer, "data");
        assert_eq!(db.topology_role, "foundation");

        let store_pkg = model.subsystem_by_id("rust/devmap-store").unwrap();
        assert_eq!(store_pkg.semantic_layer, "data");
        assert_eq!(store_pkg.topology_role, "foundation");
    }

    #[test]
    fn repeated_builds_are_byte_identical() {
        let extractions = vec![
            make_ext("api/routes/users.rs", true),
            make_ext("core/domain/user.rs", false),
            make_ext("store/db/users.rs", false),
        ];
        let edges = vec![
            make_edge("api/routes/users.rs", "core/domain/user.rs"),
            make_edge("core/domain/user.rs", "store/db/users.rs"),
        ];

        let first = serde_json::to_string(&ArchitectureModel::build(&extractions, &edges, &[]))
            .expect("serialize first");
        let second = serde_json::to_string(&ArchitectureModel::build(&extractions, &edges, &[]))
            .expect("serialize second");
        assert_eq!(first, second);
    }

    #[test]
    fn classify_topology_role_covers_all_five_roles() {
        assert_eq!(classify_topology_role(true, 0, 2), "entry");
        assert_eq!(classify_topology_role(true, 0, 0), "entry");
        assert_eq!(classify_topology_role(false, 0, 0), "isolated");
        assert_eq!(classify_topology_role(false, 3, 0), "foundation");
        assert_eq!(classify_topology_role(true, 4, 0), "foundation");
        assert_eq!(classify_topology_role(false, 4, 2), "foundation");
        assert_eq!(classify_topology_role(false, 1, 3), "orchestration");
        assert_eq!(classify_topology_role(false, 0, 2), "orchestration");
        assert_eq!(classify_topology_role(false, 2, 2), "domain");
        assert_eq!(classify_topology_role(false, 1, 1), "domain");
    }
}
