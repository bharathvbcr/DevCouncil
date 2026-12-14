//! Normalized architectural layer, subsystem, file-membership, and cross-subsystem
//! edge derivation and storage records.
//!
//! Used by both generation builds (`db/write.rs`) and incremental worktree delta
//! updates (`delta.rs`), and queried directly from normalized SQLite tables
//! without reading `generations.analysis_json`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use devmap_analyze::model::AnalysisSummary;
use devmap_extract::model::{Extraction, WiringKind};
use devmap_resolve::model::ResolutionResult;
use serde::{Deserialize, Serialize};

/// Maximum number of sample file-to-file handoff edges stored per subsystem pair.
pub const MAX_SAMPLE_SUBSYSTEM_EDGES: usize = 8;

/// Normalized row from `generation_layers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredLayer {
    pub layer_name: String,
    pub rank: i32,
    pub subsystem_count: u32,
    pub file_count: u32,
}

/// Normalized row from `generation_subsystems`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredSubsystem {
    pub subsystem_id: String,
    pub name: String,
    pub layer_name: String,
    pub parent_id: Option<String>,
    pub depth: u32,
    pub is_leaf: bool,
    pub direct_file_count: u32,
    pub summary: String,
    pub cohesion_score: f32,
    pub file_count: u32,
    pub symbol_count: u32,
    pub entry_points: Vec<String>,
}

/// Normalized row from `generation_file_subsystems` joined with `paths`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredFileSubsystem {
    pub file_path: String,
    pub subsystem_id: String,
    pub layer_name: String,
    pub is_entry_point: bool,
}

/// Normalized row from `generation_subsystem_edges`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredSubsystemEdge {
    pub source_subsystem: String,
    pub target_subsystem: String,
    pub edge_count: u32,
    pub direct_edge_count: u32,
    pub sample_edges: Vec<String>,
}

/// Complete normalized architectural snapshot for a generation.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StoredArchitecture {
    pub generation_id: u32,
    pub layers: Vec<StoredLayer>,
    pub subsystems: Vec<StoredSubsystem>,
    pub files: Vec<StoredFileSubsystem>,
    pub edges: Vec<StoredSubsystemEdge>,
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

/// Normalize a directory path (such as a Go package directory) into a
/// canonical subsystem identifier.
pub fn normalize_subsystem_dir(dir: &str) -> String {
    let replaced = dir.replace('\\', "/");
    let trimmed = replaced
        .trim_start_matches("./")
        .trim_start_matches('/')
        .trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        ".".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Return `subsystem_id` truncated to its ancestor at `max_depth`, or
/// `subsystem_id` unchanged if its depth is already `<= max_depth`.
pub fn ancestor_at_depth(subsystem_id: &str, max_depth: u32) -> String {
    if subsystem_depth(subsystem_id) <= max_depth {
        return subsystem_id.to_string();
    }
    subsystem_id
        .split('/')
        .take(max_depth as usize + 1)
        .collect::<Vec<_>>()
        .join("/")
}

/// Deterministic architectural layer name and ordering rank for a subsystem.
///
/// Lower rank sits closer to external entry points (UI/CLI/API); higher rank
/// sits closer to storage, infrastructure, or tests.
pub fn infer_layer(subsystem_id: &str, file_paths: &[&str]) -> (&'static str, i32) {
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

/// Deterministic layer rank for a known layer name.
pub fn layer_rank(layer_name: &str) -> i32 {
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

/// Direct-file (leaf) subsystem input used to materialize a complete,
/// referentially intact ancestor hierarchy and layer summary.
#[derive(Debug, Clone)]
pub struct LeafSubsystemInput {
    pub layer_name: String,
    pub layer_rank: i32,
    pub file_count: u32,
    pub symbol_count: u32,
    pub cohesion_score: f32,
    pub entry_points: Vec<String>,
    pub all_test_files: bool,
}

struct AncestorRollupAcc {
    file_count: u32,
    symbol_count: u32,
    entry_points: BTreeSet<String>,
    weighted_cohesion: f64,
    cohesion_weight: u32,
    all_test_files: bool,
}

impl Default for AncestorRollupAcc {
    fn default() -> Self {
        Self {
            file_count: 0,
            symbol_count: 0,
            entry_points: BTreeSet::new(),
            weighted_cohesion: 0.0,
            cohesion_weight: 0,
            all_test_files: true,
        }
    }
}

/// Materialize the full ancestor hierarchy of [`StoredSubsystem`] rows from
/// direct-file leaf subsystems, along with non-double-counted [`StoredLayer`]
/// totals derived strictly from leaf subsystems.
pub fn materialize_subsystem_hierarchy(
    leaves: BTreeMap<String, LeafSubsystemInput>,
) -> (Vec<StoredSubsystem>, Vec<StoredLayer>) {
    let mut layer_acc: BTreeMap<String, (i32, u32, u32)> = BTreeMap::new();
    let mut rollups: BTreeMap<String, AncestorRollupAcc> = BTreeMap::new();

    for (sub_id, leaf) in &leaves {
        let layer_entry =
            layer_acc
                .entry(leaf.layer_name.clone())
                .or_insert((leaf.layer_rank, 0, 0));
        layer_entry.1 = layer_entry.1.saturating_add(1);
        layer_entry.2 = layer_entry.2.saturating_add(leaf.file_count);

        let mut cur = Some(sub_id.clone());
        while let Some(node_id) = cur {
            let acc = rollups.entry(node_id.clone()).or_default();
            acc.file_count = acc.file_count.saturating_add(leaf.file_count);
            acc.symbol_count = acc.symbol_count.saturating_add(leaf.symbol_count);
            for ep in &leaf.entry_points {
                acc.entry_points.insert(ep.clone());
            }
            acc.weighted_cohesion += f64::from(leaf.cohesion_score) * f64::from(leaf.file_count);
            acc.cohesion_weight = acc.cohesion_weight.saturating_add(leaf.file_count);
            acc.all_test_files &= leaf.all_test_files;
            cur = parent_subsystem_of(&node_id);
        }
    }

    let mut subsystems = Vec::with_capacity(rollups.len());
    for (sub_id, acc) in rollups {
        let (is_leaf, direct_file_count, layer_name) = if let Some(leaf) = leaves.get(&sub_id) {
            (true, leaf.file_count, leaf.layer_name.clone())
        } else {
            let probe_paths: &[&str] = if acc.all_test_files && acc.file_count > 0 {
                &["test_ancestor.rs"]
            } else {
                &[]
            };
            let (inferred, _) = infer_layer(&sub_id, probe_paths);
            (false, 0, inferred.to_string())
        };
        let parent_id = parent_subsystem_of(&sub_id);
        let depth = subsystem_depth(&sub_id);
        let cohesion_score = if acc.cohesion_weight > 0 {
            (acc.weighted_cohesion / f64::from(acc.cohesion_weight)) as f32
        } else {
            0.0
        };
        let entry_points: Vec<String> = acc.entry_points.into_iter().collect();
        let summary = build_subsystem_summary(
            &sub_id,
            &layer_name,
            acc.file_count,
            acc.symbol_count,
            &entry_points,
        );

        subsystems.push(StoredSubsystem {
            subsystem_id: sub_id.clone(),
            name: sub_id,
            layer_name,
            parent_id,
            depth,
            is_leaf,
            direct_file_count,
            summary,
            cohesion_score,
            file_count: acc.file_count,
            symbol_count: acc.symbol_count,
            entry_points,
        });
    }

    let mut layers: Vec<StoredLayer> = layer_acc
        .into_iter()
        .map(
            |(layer_name, (rank, subsystem_count, file_count))| StoredLayer {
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

    (subsystems, layers)
}

/// Materialize both direct leaf edges (`direct_edge_count`) and rolled-up
/// cross-subsystem ancestor edges (`edge_count`) at every hierarchy depth cut,
/// dropping intra-ancestor self-loops.
pub fn materialize_subsystem_edges(
    leaf_edges: BTreeMap<(String, String), (u32, BTreeSet<String>)>,
) -> Vec<StoredSubsystemEdge> {
    let mut all_edges: BTreeMap<(String, String), (u32, u32, BTreeSet<String>)> = BTreeMap::new();

    for ((src_leaf, dst_leaf), (count, samples)) in leaf_edges {
        if src_leaf == dst_leaf || count == 0 {
            continue;
        }
        {
            let entry = all_edges
                .entry((src_leaf.clone(), dst_leaf.clone()))
                .or_insert_with(|| (0, 0, BTreeSet::new()));
            entry.1 = entry.1.saturating_add(count);
        }
        let max_d = subsystem_depth(&src_leaf).max(subsystem_depth(&dst_leaf));
        let mut seen_pairs: BTreeSet<(String, String)> = BTreeSet::new();
        for d in 0..=max_d {
            let src_d = ancestor_at_depth(&src_leaf, d);
            let dst_d = ancestor_at_depth(&dst_leaf, d);
            if src_d == dst_d {
                continue;
            }
            if seen_pairs.insert((src_d.clone(), dst_d.clone())) {
                let entry = all_edges
                    .entry((src_d, dst_d))
                    .or_insert_with(|| (0, 0, BTreeSet::new()));
                entry.0 = entry.0.saturating_add(count);
                for sample in &samples {
                    if entry.2.len() >= MAX_SAMPLE_SUBSYSTEM_EDGES {
                        break;
                    }
                    entry.2.insert(sample.clone());
                }
            }
        }
    }

    let mut edges: Vec<StoredSubsystemEdge> = all_edges
        .into_iter()
        .map(
            |((source_subsystem, target_subsystem), (edge_count, direct_edge_count, samples))| {
                StoredSubsystemEdge {
                    source_subsystem,
                    target_subsystem,
                    edge_count,
                    direct_edge_count,
                    sample_edges: samples.into_iter().collect(),
                }
            },
        )
        .collect();
    edges.sort_by(|a, b| {
        b.edge_count
            .cmp(&a.edge_count)
            .then_with(|| a.source_subsystem.cmp(&b.source_subsystem))
            .then_with(|| a.target_subsystem.cmp(&b.target_subsystem))
    });
    edges
}

/// Derive all normalized architecture table rows for a generation from its
/// extractions, resolved edges, and community analysis.
pub fn derive_generation_architecture(
    generation_id: u32,
    extractions: &[Extraction],
    resolution: &ResolutionResult,
    analysis: &AnalysisSummary,
) -> StoredArchitecture {
    // Map file_path -> (subsystem_id, symbol_count, is_entry_point)
    let mut sub_files: BTreeMap<String, Vec<&Extraction>> = BTreeMap::new();
    let mut file_to_subsystem: BTreeMap<String, String> = BTreeMap::new();
    for ext in extractions {
        let sub_id = subsystem_id_for_path(&ext.file_path);
        file_to_subsystem.insert(ext.file_path.clone(), sub_id.clone());
        sub_files.entry(sub_id).or_default().push(ext);
    }

    // Best community cohesion per subsystem from analysis.communities (without
    // relying on analysis_json at query time).
    let mut sub_cohesion: BTreeMap<String, (f32, usize)> = BTreeMap::new();
    for comm in &analysis.communities {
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

    let mut leaf_inputs: BTreeMap<String, LeafSubsystemInput> = BTreeMap::new();
    let mut files = Vec::with_capacity(extractions.len());

    for (sub_id, exts) in &sub_files {
        let mut paths: Vec<&str> = exts.iter().map(|e| e.file_path.as_str()).collect();
        paths.sort_unstable();
        let (layer_name, rank) = infer_layer(sub_id, &paths);
        let mut entry_points: Vec<String> = exts
            .iter()
            .filter(|e| is_entry_point_extraction(e))
            .map(|e| e.file_path.clone())
            .collect();
        entry_points.sort();
        entry_points.dedup();
        let symbol_count: u32 = exts
            .iter()
            .map(|e| e.symbols.len() as u32)
            .fold(0u32, u32::saturating_add);
        let file_count = exts.len() as u32;
        let cohesion_score = sub_cohesion
            .get(sub_id)
            .map(|(score, _)| *score)
            .unwrap_or(0.0);

        for ext in exts {
            files.push(StoredFileSubsystem {
                file_path: ext.file_path.clone(),
                subsystem_id: sub_id.clone(),
                layer_name: layer_name.to_string(),
                is_entry_point: is_entry_point_extraction(ext),
            });
        }

        leaf_inputs.insert(
            sub_id.clone(),
            LeafSubsystemInput {
                layer_name: layer_name.to_string(),
                layer_rank: rank,
                file_count,
                symbol_count,
                cohesion_score,
                entry_points,
                all_test_files: !paths.is_empty() && paths.iter().all(|p| is_test_path(p)),
            },
        );
    }

    files.sort_by(|a, b| a.file_path.cmp(&b.file_path));

    let (subsystems, layers) = materialize_subsystem_hierarchy(leaf_inputs);

    // Cross-subsystem edges from resolved edges (including synthetic Go
    // `package:<dir>/<pkg>` targets normalized to their owning directory).
    let mut leaf_edge_counts: BTreeMap<(String, String), (u32, BTreeSet<String>)> = BTreeMap::new();
    for edge in &resolution.edges {
        let Some(src_sub) = file_to_subsystem.get(&edge.source_file) else {
            continue;
        };
        let dst_sub = if let Some(sub) = file_to_subsystem.get(&edge.target_file) {
            sub.clone()
        } else if let Some(go_dir) =
            devmap_analyze::arch::normalize_go_package_target(&edge.target_file)
        {
            let normalized = normalize_subsystem_dir(go_dir);
            if sub_files.contains_key(&normalized) {
                normalized
            } else {
                continue;
            }
        } else {
            continue;
        };
        if src_sub == &dst_sub {
            continue;
        }
        let entry = leaf_edge_counts
            .entry((src_sub.clone(), dst_sub))
            .or_insert_with(|| (0, BTreeSet::new()));
        entry.0 = entry.0.saturating_add(1);
        if entry.1.len() < MAX_SAMPLE_SUBSYSTEM_EDGES {
            entry
                .1
                .insert(format!("{} -> {}", edge.source_file, edge.target_file));
        }
    }

    let edges = materialize_subsystem_edges(leaf_edge_counts);

    StoredArchitecture {
        generation_id,
        layers,
        subsystems,
        files,
        edges,
    }
}

#[cfg(all(test, feature = "parse"))]
mod tests {
    use crate::delta::{DeltaEdgeRecord, DeltaStore};
    use crate::Store;
    use devmap_analyze::analyze;
    use devmap_extract::extract_file;
    use devmap_resolve::Resolver;

    #[test]
    fn fresh_v36_and_migrated_v35_stores_persist_architecture_tables() {
        let dir = std::env::temp_dir().join(format!(
            "devmap-arch-v36-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let extractions = vec![
            extract_file(
                "api/handler.ts",
                "import { query } from '../store/db';\nexport function handle() {\n  return query();\n}\n",
            ),
            extract_file(
                "store/db.ts",
                "export function query() {\n  return 1;\n}\n",
            ),
        ];
        let mut resolver = Resolver::new();
        resolver.index_extractions(&extractions);
        let resolution = resolver.resolve_all(&extractions).expect("resolve");
        let analysis = analyze(&extractions, &resolution);

        // 1. Fresh v36 store
        let fresh_path = dir.join("fresh.sqlite");
        let fresh = Store::open(&fresh_path).expect("open fresh v36 store");
        let gen_id = fresh
            .save_generation(&extractions, &resolution, &analysis)
            .expect("save generation");
        let arch = fresh
            .latest_architecture()
            .expect("read arch")
            .expect("some arch");
        assert_eq!(arch.generation_id, gen_id);
        assert_eq!(arch.layers.len(), 2);
        assert_eq!(arch.subsystems.len(), 2);
        assert_eq!(arch.files.len(), 2);
        assert_eq!(arch.edges.len(), 1);
        assert_eq!(arch.edges[0].source_subsystem, "api");
        assert_eq!(arch.edges[0].target_subsystem, "store");
        assert!(arch.edges[0].edge_count >= 1);

        // 2. Simulate a v35 store (drop v36 tables + stamp user_version = 35),
        //    then reopen to migrate v35 -> v36 and verify schema & writes.
        let v30_path = dir.join("migrated.sqlite");
        {
            let seed = Store::open(&v30_path).expect("seed");
            drop(seed);
            let conn = rusqlite::Connection::open(&v30_path).unwrap();
            conn.execute_batch(
                "DROP TABLE generation_layers;
                 DROP TABLE generation_subsystems;
                 DROP TABLE generation_file_subsystems;
                 DROP TABLE generation_subsystem_edges;
                 PRAGMA user_version = 35;",
            )
            .unwrap();
        }
        let migrated = Store::open(&v30_path).expect("migrate v35 to v36");
        migrated
            .save_generation(&extractions, &resolution, &analysis)
            .expect("save after migration");
        let mig_arch = migrated
            .latest_architecture()
            .expect("read migrated arch")
            .expect("some migrated arch");
        assert_eq!(mig_arch.subsystems.len(), 2);
        assert_eq!(mig_arch.edges.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delta_architecture_upsert_tombstone_and_legacy_readonly_compat() {
        let dir = std::env::temp_dir().join(format!(
            "devmap-delta-arch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Fresh delta persists file subsystem and cross-subsystem import edge.
        let delta_path = dir.join("delta.sqlite");
        let delta = DeltaStore::open(&delta_path).expect("open delta");
        let ext = extract_file(
            "api/routes.py",
            "def get_user():\n    return 1\n\nif __name__ == '__main__':\n    get_user()\n",
        );
        let edges = vec![DeltaEdgeRecord {
            path: "api/routes.py".to_string(),
            source_symbol: "api/routes.py".to_string(),
            target_symbol: "../store/users.py".to_string(),
            edge_kind: "Imports".to_string(),
            confidence: 95,
        }];
        delta
            .upsert_extracted_file("api/routes.py", "hash1", &ext, &edges, 1000)
            .expect("upsert");

        let overrides = delta.load_architecture_overrides().expect("load overrides");
        assert_eq!(overrides.file_subsystems.len(), 1);
        assert_eq!(overrides.file_subsystems[0].subsystem_id, "api");
        assert_eq!(overrides.file_subsystems[0].layer_name, "api");
        assert!(overrides.file_subsystems[0].is_entry_point);
        assert_eq!(overrides.subsystem_edges.len(), 1);
        assert_eq!(overrides.subsystem_edges[0].source_subsystem, "api");
        assert_eq!(overrides.subsystem_edges[0].target_subsystem, "store");

        // Tombstoning cascades away file_subsystems and subsystem_edges.
        delta
            .tombstone_file("api/routes.py", "TOMBSTONE", 2000)
            .expect("tombstone");
        let after_tombstone = delta.load_architecture_overrides().expect("load overrides");
        assert!(after_tombstone.file_subsystems.is_empty());
        assert!(after_tombstone.subsystem_edges.is_empty());
        assert_eq!(after_tombstone.tombstoned_paths, vec!["api/routes.py"]);

        // 2. Legacy 3-table delta.sqlite opens read-only and returns empty arch overrides.
        let legacy_path = dir.join("legacy.sqlite");
        {
            let conn = rusqlite::Connection::open(&legacy_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE delta_files (path TEXT PRIMARY KEY, content_hash TEXT NOT NULL, tombstoned INTEGER NOT NULL, extraction_json TEXT, updated_at_ms INTEGER NOT NULL);
                 CREATE TABLE delta_symbols (path TEXT NOT NULL, qualified_name TEXT NOT NULL, name TEXT NOT NULL, kind TEXT NOT NULL, span_start INTEGER NOT NULL, span_end INTEGER NOT NULL, is_exported INTEGER NOT NULL, content_hash INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (path, qualified_name));
                 CREATE TABLE delta_edges (id INTEGER PRIMARY KEY AUTOINCREMENT, path TEXT NOT NULL, source_symbol TEXT NOT NULL, target_symbol TEXT NOT NULL, edge_kind TEXT NOT NULL, confidence INTEGER NOT NULL);",
            )
            .unwrap();
        }
        let legacy = DeltaStore::open_read_only(&legacy_path)
            .expect("open legacy read-only")
            .expect("some legacy delta");
        let legacy_overrides = legacy
            .load_architecture_overrides()
            .expect("legacy overrides");
        assert!(legacy_overrides.file_subsystems.is_empty());
        assert!(legacy_overrides.subsystem_edges.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v40_migration_materializes_ancestor_hierarchy_and_captures_go_package_edges() {
        use devmap_extract::model::EdgeKind;
        use devmap_resolve::model::ResolvedEdge;
        use std::collections::BTreeSet;

        let dir = std::env::temp_dir().join(format!(
            "devmap-arch-v40-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let extractions = vec![
            extract_file(
                "backend/go_orchestrator/cmd/main.go",
                "package main\nfunc main() {}\n",
            ),
            extract_file(
                "backend/go_orchestrator/policy/eval.go",
                "package policy\nfunc Eval() int { return 1 }\n",
            ),
            extract_file("api/handler.ts", "export function handle() { return 1; }\n"),
        ];
        let mut resolver = Resolver::new();
        resolver.index_extractions(&extractions);
        let mut resolution = resolver.resolve_all(&extractions).expect("resolve");
        // Inject a synthetic Go package import edge matching `go_import_edge_targets`.
        resolution.edges.push(ResolvedEdge {
            source_file: "backend/go_orchestrator/cmd/main.go".to_string(),
            source_symbol: "backend/go_orchestrator/cmd/main.go".to_string(),
            target_file: "package:backend/go_orchestrator/policy/policy".to_string(),
            target_symbol: "package:backend/go_orchestrator/policy/policy".to_string(),
            edge_kind: EdgeKind::Imports,
            confidence: devmap_extract::model::Confidence(0.95),
            resolution: None,
            evidence: None,
            details: None,
            access_mode: None,
        });
        let analysis = analyze(&extractions, &resolution);

        // 1. Fresh v40 store: verify full ancestor materialization, zero dangling
        //    parent_id links, accurate is_leaf / direct_file_count, and Go package edges.
        let fresh_path = dir.join("fresh_v40.sqlite");
        let fresh = Store::open(&fresh_path).expect("open fresh v40 store");
        fresh
            .save_generation(&extractions, &resolution, &analysis)
            .expect("save generation");
        let arch = fresh
            .latest_architecture()
            .expect("read arch")
            .expect("some arch");

        let sub_ids: BTreeSet<&str> = arch
            .subsystems
            .iter()
            .map(|s| s.subsystem_id.as_str())
            .collect();
        for sub in &arch.subsystems {
            if let Some(ref parent) = sub.parent_id {
                assert!(
                    sub_ids.contains(parent.as_str()),
                    "dangling parent_id `{parent}` on subsystem `{}`",
                    sub.subsystem_id
                );
            }
        }

        // Synthesized ancestors exist with is_leaf == false and rolled-up counts.
        let backend = arch
            .subsystems
            .iter()
            .find(|s| s.subsystem_id == "backend")
            .expect("backend ancestor");
        assert!(!backend.is_leaf);
        assert_eq!(backend.direct_file_count, 0);
        assert_eq!(backend.file_count, 2);
        assert_eq!(backend.depth, 0);

        let go_orch = arch
            .subsystems
            .iter()
            .find(|s| s.subsystem_id == "backend/go_orchestrator")
            .expect("backend/go_orchestrator ancestor");
        assert!(!go_orch.is_leaf);
        assert_eq!(go_orch.direct_file_count, 0);
        assert_eq!(go_orch.file_count, 2);
        assert_eq!(go_orch.parent_id.as_deref(), Some("backend"));
        assert_eq!(go_orch.depth, 1);

        // Leaf directories have is_leaf == true and direct_file_count == 1.
        for leaf_id in [
            "api",
            "backend/go_orchestrator/cmd",
            "backend/go_orchestrator/policy",
        ] {
            let leaf = arch
                .subsystems
                .iter()
                .find(|s| s.subsystem_id == leaf_id)
                .unwrap_or_else(|| panic!("missing leaf {leaf_id}"));
            assert!(leaf.is_leaf, "{leaf_id} should be a leaf");
            assert_eq!(leaf.direct_file_count, 1);
            assert_eq!(leaf.file_count, 1);
        }

        // Layers never double-count synthesized ancestors.
        let total_layer_files: u32 = arch.layers.iter().map(|l| l.file_count).sum();
        assert_eq!(total_layer_files, arch.files.len() as u32);

        // Synthetic Go `package:` edge is captured between cmd and policy, and
        // intra-ancestor self-loops (`backend -> backend`, `backend/go_orchestrator -> backend/go_orchestrator`)
        // are dropped.
        let go_edge = arch
            .edges
            .iter()
            .find(|e| {
                e.source_subsystem == "backend/go_orchestrator/cmd"
                    && e.target_subsystem == "backend/go_orchestrator/policy"
            })
            .expect("Go package import edge should be persisted");
        assert_eq!(go_edge.edge_count, 1);
        assert_eq!(go_edge.direct_edge_count, 1);
        assert!(
            !arch
                .edges
                .iter()
                .any(|e| e.source_subsystem == e.target_subsystem),
            "intra-ancestor self-loops must be dropped"
        );

        // 2. Simulate a v39 store (tables without v40 columns + user_version = 39),
        //    then reopen to migrate v39 -> v40 and verify round-trip.
        let v39_path = dir.join("migrated_v39.sqlite");
        {
            let seed = Store::open(&v39_path).expect("seed");
            drop(seed);
            let conn = rusqlite::Connection::open(&v39_path).unwrap();
            conn.execute_batch(
                "DROP TABLE generation_subsystems;
                 DROP TABLE generation_subsystem_edges;
                 CREATE TABLE generation_subsystems (
                     generation_id     INTEGER NOT NULL,
                     subsystem_id      TEXT NOT NULL,
                     name              TEXT NOT NULL,
                     layer_name        TEXT NOT NULL,
                     parent_id         TEXT,
                     depth             INTEGER NOT NULL,
                     summary           TEXT NOT NULL,
                     cohesion_score    REAL NOT NULL,
                     file_count        INTEGER NOT NULL,
                     symbol_count      INTEGER NOT NULL,
                     entry_points_json TEXT NOT NULL,
                     PRIMARY KEY (generation_id, subsystem_id)
                 ) WITHOUT ROWID;
                 CREATE INDEX idx_generation_subsystems_layer
                     ON generation_subsystems(generation_id, layer_name);
                 CREATE TABLE generation_subsystem_edges (
                     generation_id     INTEGER NOT NULL,
                     source_subsystem  TEXT NOT NULL,
                     target_subsystem  TEXT NOT NULL,
                     edge_count        INTEGER NOT NULL,
                     sample_edges_json TEXT NOT NULL,
                     PRIMARY KEY (generation_id, source_subsystem, target_subsystem)
                 ) WITHOUT ROWID;
                 CREATE INDEX idx_generation_subsystem_edges_target
                     ON generation_subsystem_edges(generation_id, target_subsystem);
                 PRAGMA user_version = 39;",
            )
            .unwrap();
        }
        let migrated = Store::open(&v39_path).expect("migrate v39 to v40");
        migrated
            .save_generation(&extractions, &resolution, &analysis)
            .expect("save after v39->v40 migration");
        let mig_arch = migrated
            .latest_architecture()
            .expect("read migrated arch")
            .expect("some migrated arch");
        assert_eq!(mig_arch.subsystems.len(), arch.subsystems.len());
        assert_eq!(mig_arch.edges.len(), arch.edges.len());

        // 3. DeltaStore also normalizes synthetic Go `package:<dir>/<pkg>` targets.
        let delta_path = dir.join("delta_go.sqlite");
        let delta = DeltaStore::open(&delta_path).expect("open delta");
        let go_delta_edges = vec![DeltaEdgeRecord {
            path: "backend/go_orchestrator/cmd/main.go".to_string(),
            source_symbol: "backend/go_orchestrator/cmd/main.go".to_string(),
            target_symbol: "package:backend/go_orchestrator/policy/policy".to_string(),
            edge_kind: "Imports".to_string(),
            confidence: 95,
        }];
        delta
            .upsert_extracted_file(
                "backend/go_orchestrator/cmd/main.go",
                "hash-go",
                &extractions[0],
                &go_delta_edges,
                1000,
            )
            .expect("upsert go delta");
        let overrides = delta.load_architecture_overrides().expect("load overrides");
        assert_eq!(overrides.subsystem_edges.len(), 1);
        assert_eq!(
            overrides.subsystem_edges[0].source_subsystem,
            "backend/go_orchestrator/cmd"
        );
        assert_eq!(
            overrides.subsystem_edges[0].target_subsystem,
            "backend/go_orchestrator/policy"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
