//! Normalized architectural layer, subsystem, file-membership, and cross-subsystem
//! edge derivation and storage records.
//!
//! Used by both generation builds (`db/write.rs`) and incremental worktree delta
//! updates (`delta.rs`), and queried directly from normalized SQLite tables
//! without reading `generations.analysis_json`.
//!
//! All classification, parent materialization, and coupling math is delegated
//! to the single canonical [`devmap_analyze::arch_model::ArchitectureModel`].

use devmap_analyze::arch_model::{self, ArchitectureModel};
use devmap_analyze::model::AnalysisSummary;
use devmap_extract::model::Extraction;
use devmap_resolve::model::ResolutionResult;
use serde::{Deserialize, Serialize};

/// Maximum number of sample file-to-file handoff edges stored per subsystem pair.
pub const MAX_SAMPLE_SUBSYSTEM_EDGES: usize = arch_model::MAX_SAMPLE_SUBSYSTEM_EDGES;

fn default_topology_role() -> String {
    "isolated".to_string()
}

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
    #[serde(default = "default_topology_role")]
    pub topology_role: String,
    pub parent_id: Option<String>,
    pub depth: u32,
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
    #[serde(default = "default_topology_role")]
    pub topology_role: String,
    pub is_entry_point: bool,
}

/// Normalized row from `generation_subsystem_edges`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredSubsystemEdge {
    pub source_subsystem: String,
    pub target_subsystem: String,
    pub edge_count: u32,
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
pub fn subsystem_id_for_path(path: &str) -> String {
    arch_model::subsystem_id_for_path(path)
}

/// Immediate parent subsystem in the directory hierarchy, if any.
pub fn parent_subsystem_of(subsystem_id: &str) -> Option<String> {
    arch_model::parent_subsystem_of(subsystem_id)
}

/// Zero-based hierarchy depth of a subsystem identifier.
pub fn subsystem_depth(subsystem_id: &str) -> u32 {
    arch_model::subsystem_depth(subsystem_id)
}

/// Deterministic architectural semantic layer name and ordering rank for a subsystem.
pub fn infer_layer(subsystem_id: &str, file_paths: &[&str]) -> (&'static str, i32) {
    arch_model::infer_semantic_layer(subsystem_id, file_paths)
}

/// Deterministic layer rank for a known semantic layer name.
pub fn layer_rank(layer_name: &str) -> i32 {
    arch_model::semantic_layer_rank(layer_name)
}

/// Deterministic topology role (`entry`, `orchestration`, `domain`, `foundation`, `isolated`).
pub fn classify_topology_role(has_entry_root: bool, fan_in: usize, fan_out: usize) -> &'static str {
    arch_model::classify_topology_role(has_entry_root, fan_in, fan_out)
}

/// Whether wiring evidence marks this extraction as an entry point.
pub fn is_entry_point_extraction(ext: &Extraction) -> bool {
    arch_model::is_entry_point_extraction(ext)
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
    arch_model::build_subsystem_summary(
        subsystem_id,
        layer_name,
        file_count,
        symbol_count,
        entry_points,
    )
}

/// Derive all normalized architecture table rows for a generation from the
/// canonical [`ArchitectureModel`].
pub fn derive_generation_architecture(
    generation_id: u32,
    extractions: &[Extraction],
    resolution: &ResolutionResult,
    analysis: &AnalysisSummary,
) -> StoredArchitecture {
    let model = ArchitectureModel::build(extractions, &resolution.edges, &analysis.communities);
    stored_architecture_from_model(generation_id, &model)
}

/// Project a canonical [`ArchitectureModel`] directly into normalized SQLite
/// storage rows.
pub fn stored_architecture_from_model(
    generation_id: u32,
    model: &ArchitectureModel,
) -> StoredArchitecture {
    let layers = model
        .layers
        .iter()
        .map(|l| StoredLayer {
            layer_name: l.layer_name.clone(),
            rank: l.rank,
            subsystem_count: l.subsystem_count,
            file_count: l.file_count,
        })
        .collect();

    let subsystems = model
        .subsystems
        .iter()
        .map(|s| StoredSubsystem {
            subsystem_id: s.subsystem_id.clone(),
            name: s.name.clone(),
            layer_name: s.semantic_layer.clone(),
            topology_role: s.topology_role.clone(),
            parent_id: s.parent_id.clone(),
            depth: s.depth,
            summary: s.summary.clone(),
            cohesion_score: s.cohesion_score,
            file_count: s.file_count,
            symbol_count: s.symbol_count,
            entry_points: s.entry_points.clone(),
        })
        .collect();

    let files = model
        .files
        .iter()
        .map(|f| StoredFileSubsystem {
            file_path: f.file_path.clone(),
            subsystem_id: f.subsystem_id.clone(),
            layer_name: f.semantic_layer.clone(),
            topology_role: f.topology_role.clone(),
            is_entry_point: f.is_entry_point,
        })
        .collect();

    let edges = model
        .edges
        .iter()
        .map(|e| StoredSubsystemEdge {
            source_subsystem: e.source_subsystem.clone(),
            target_subsystem: e.target_subsystem.clone(),
            edge_count: e.edge_count,
            sample_edges: e.sample_edges.clone(),
        })
        .collect();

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
}
