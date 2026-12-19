//! Normalized architectural layer, subsystem, file-membership, and cross-subsystem
//! edge derivation and storage records.
//!
//! Used by both generation builds (`db/write.rs`) and incremental worktree delta
//! updates (`delta.rs`), and queried directly from normalized SQLite tables
//! without reading `generations.analysis_json`.

use std::collections::{BTreeMap, BTreeSet};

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

/// Normalize a synthetic Go `package:<dir>/<pkg>` edge target into its owning
/// subsystem directory identifier, or return `None` for non-Go-package targets.
pub fn normalize_go_package_subsystem(target_file: &str) -> Option<String> {
    let go_dir = devmap_analyze::normalize_go_package_target(target_file)?;
    let normalized = go_dir.replace('\\', "/");
    let trimmed = normalized.trim_start_matches("./").trim_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        Some(".".to_string())
    } else {
        Some(trimmed.to_string())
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

/// Deterministic architectural layer name and ordering rank for a subsystem.
///
/// Lower rank sits closer to external entry points (UI/CLI/API); higher rank
/// sits closer to storage, infrastructure, or tests.
pub fn infer_layer(subsystem_id: &str, file_paths: &[&str]) -> (&'static str, i32) {
    devmap_analyze::infer_layer(subsystem_id, file_paths)
}

/// Deterministic layer rank for a known layer name.
pub fn layer_rank(layer_name: &str) -> i32 {
    devmap_analyze::layer_rank(layer_name)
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

/// Derive all normalized architecture table rows for a generation from its
/// extractions, resolved edges, and community analysis.
pub fn derive_generation_architecture(
    generation_id: u32,
    extractions: &[Extraction],
    resolution: &ResolutionResult,
    _analysis: &AnalysisSummary,
) -> StoredArchitecture {
    // Map file_path -> (subsystem_id, symbol_count, is_entry_point)
    let mut sub_files: BTreeMap<String, Vec<&Extraction>> = BTreeMap::new();
    let mut file_to_subsystem: BTreeMap<String, String> = BTreeMap::new();
    for ext in extractions {
        let sub_id = subsystem_id_for_path(&ext.file_path);
        file_to_subsystem.insert(ext.file_path.clone(), sub_id.clone());
        sub_files.entry(sub_id).or_default().push(ext);
    }

    // Single pass over resolved architectural edges (Imports, Calls,
    // Implements, Extends, WiredTo — excluding References and containment noise)
    // to compute both cross-subsystem edges and direct per-subsystem cohesion
    // (internal / total resolved edges touching each subsystem).
    let mut edge_counts: BTreeMap<(String, String), (u32, BTreeSet<String>)> = BTreeMap::new();
    let mut internal_edges: BTreeMap<String, u32> = BTreeMap::new();
    let mut total_edges: BTreeMap<String, u32> = BTreeMap::new();
    for edge in &resolution.edges {
        if !devmap_analyze::is_architectural_edge_kind(edge.edge_kind) {
            continue;
        }
        let Some(src_sub) = file_to_subsystem.get(&edge.source_file) else {
            continue;
        };
        let dst_sub_owned;
        let dst_sub = if let Some(sub) = file_to_subsystem.get(&edge.target_file) {
            sub.as_str()
        } else if let Some(go_sub) = normalize_go_package_subsystem(&edge.target_file) {
            if sub_files.contains_key(&go_sub) {
                dst_sub_owned = go_sub;
                dst_sub_owned.as_str()
            } else {
                continue;
            }
        } else {
            continue;
        };
        if src_sub.as_str() == dst_sub {
            *internal_edges.entry(src_sub.clone()).or_default() += 1;
            *total_edges.entry(src_sub.clone()).or_default() += 1;
            continue;
        }
        *total_edges.entry(src_sub.clone()).or_default() += 1;
        *total_edges.entry(dst_sub.to_string()).or_default() += 1;
        let entry = edge_counts
            .entry((src_sub.clone(), dst_sub.to_string()))
            .or_insert_with(|| (0, BTreeSet::new()));
        entry.0 = entry.0.saturating_add(1);
        if entry.1.len() < MAX_SAMPLE_SUBSYSTEM_EDGES {
            entry
                .1
                .insert(format!("{} -> {}", edge.source_file, edge.target_file));
        }
    }

    let mut subsystems = Vec::with_capacity(sub_files.len());
    let mut files = Vec::with_capacity(extractions.len());
    let mut layer_acc: BTreeMap<String, (i32, u32, u32)> = BTreeMap::new();

    for (sub_id, exts) in &sub_files {
        let mut paths: Vec<&str> = exts.iter().map(|e| e.file_path.as_str()).collect();
        paths.sort_unstable();
        let (layer_name, rank) = infer_layer(sub_id, &paths);
        let parent_id = parent_subsystem_of(sub_id);
        let depth = subsystem_depth(sub_id);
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
        let internal = internal_edges.get(sub_id).copied().unwrap_or(0);
        let total = total_edges.get(sub_id).copied().unwrap_or(0);
        let cohesion_score = if total == 0 {
            0.0
        } else {
            internal as f32 / total as f32
        };
        let summary =
            build_subsystem_summary(sub_id, layer_name, file_count, symbol_count, &entry_points);

        for ext in exts {
            files.push(StoredFileSubsystem {
                file_path: ext.file_path.clone(),
                subsystem_id: sub_id.clone(),
                layer_name: layer_name.to_string(),
                is_entry_point: is_entry_point_extraction(ext),
            });
        }

        let layer_entry = layer_acc
            .entry(layer_name.to_string())
            .or_insert((rank, 0, 0));
        layer_entry.1 = layer_entry.1.saturating_add(1);
        layer_entry.2 = layer_entry.2.saturating_add(file_count);

        subsystems.push(StoredSubsystem {
            subsystem_id: sub_id.clone(),
            name: sub_id.clone(),
            layer_name: layer_name.to_string(),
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

    let edges: Vec<StoredSubsystemEdge> = edge_counts
        .into_iter()
        .map(
            |((source_subsystem, target_subsystem), (edge_count, samples))| StoredSubsystemEdge {
                source_subsystem,
                target_subsystem,
                edge_count,
                sample_edges: samples.into_iter().collect(),
            },
        )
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

    #[test]
    fn delta_insert_file_architecture_ignores_external_slash_imports() {
        let dir = std::env::temp_dir().join(format!(
            "devmap-delta-arch-ext-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let delta = DeltaStore::open(dir.join("delta.sqlite")).expect("open delta");
        let ext = extract_file(
            "api/handler.go",
            "package api\nimport \"encoding/json\"\nimport \"net/http\"\nfunc Handle() {}\n",
        );
        let edges = vec![
            DeltaEdgeRecord {
                path: "api/handler.go".to_string(),
                source_symbol: "api/handler.go".to_string(),
                target_symbol: "encoding/json".to_string(),
                edge_kind: "Imports".to_string(),
                confidence: 95,
            },
            DeltaEdgeRecord {
                path: "api/handler.go".to_string(),
                source_symbol: "api/handler.go".to_string(),
                target_symbol: "github.com/pkg/errors".to_string(),
                edge_kind: "Imports".to_string(),
                confidence: 95,
            },
            DeltaEdgeRecord {
                path: "api/handler.go".to_string(),
                source_symbol: "api/handler.go".to_string(),
                target_symbol: "@types/node".to_string(),
                edge_kind: "Imports".to_string(),
                confidence: 95,
            },
        ];
        delta
            .upsert_extracted_file("api/handler.go", "hash1", &ext, &edges, 1000)
            .expect("upsert");

        let overrides = delta.load_architecture_overrides().expect("load overrides");
        assert!(
            overrides.subsystem_edges.is_empty(),
            "external slash imports must not create delta_subsystem_edges: {:?}",
            overrides.subsystem_edges
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn differential_write_persists_precomputed_architecture_stamped_with_committed_gen_id() {
        let store = Store::open_in_memory().expect("open store");
        let cold_store = Store::open_in_memory().expect("open cold store");

        let api_v1 = extract_file(
            "api/handler.ts",
            "import { query } from '../store/db';\nimport { check } from '../auth/session';\nexport function handle() {\n  return check() + query();\n}\n",
        );
        let store_db = extract_file("store/db.ts", "export function query() {\n  return 1;\n}\n");
        let auth_session = extract_file(
            "auth/session.ts",
            "export function check() {\n  return 2;\n}\n",
        );
        let initial = vec![api_v1, store_db.clone(), auth_session.clone()];
        let mut r1 = Resolver::new();
        r1.index_extractions(&initial);
        let res1 = r1.resolve_all(&initial).expect("resolve initial");
        let ana1 = analyze(&initial, &res1);
        let gen1 = store
            .save_generation(&initial, &res1, &ana1)
            .expect("cold save");
        assert_eq!(gen1, 1);

        // 1. Differential single-file edit passing only the partial `&fresh` slice
        //    plus a precomputed whole-tree architecture stamped with placeholder ID 999.
        let api_v2 = extract_file(
            "api/handler.ts",
            "import { query } from '../store/db';\nimport { check } from '../auth/session';\nexport function handle() {\n  return check() + query() + 1;\n}\n",
        );
        let merged_edit = vec![api_v2.clone(), store_db.clone(), auth_session.clone()];
        let mut r2 = Resolver::new();
        r2.index_extractions(&merged_edit);
        let res2 = r2.resolve_all(&merged_edit).expect("resolve edit");
        let ana2 = analyze(&merged_edit, &res2);
        let precomputed_edit =
            super::derive_generation_architecture(999, &merged_edit, &res2, &ana2);

        let gen2 = store
            .save_generation_with_opts(
                std::slice::from_ref(&api_v2),
                &res2,
                &ana2,
                crate::GenerationWriteOpts {
                    affected_paths: vec!["api/handler.ts".into()],
                    architecture: Some(precomputed_edit),
                    ..Default::default()
                },
            )
            .expect("differential edit with precomputed architecture");
        assert_eq!(gen2, 2);

        cold_store
            .save_generation(&merged_edit, &res2, &ana2)
            .expect("cold edit");
        let actual_edit = store
            .latest_architecture()
            .expect("read edit arch")
            .expect("some edit arch");
        let expected_edit = cold_store
            .latest_architecture()
            .expect("read cold edit arch")
            .expect("some cold edit arch");
        assert_eq!(
            actual_edit.generation_id, gen2,
            "committed gen_id must replace caller placeholder generation_id"
        );
        assert_eq!(actual_edit.layers, expected_edit.layers);
        assert_eq!(actual_edit.subsystems, expected_edit.subsystems);
        assert_eq!(actual_edit.files, expected_edit.files);
        assert_eq!(actual_edit.edges, expected_edit.edges);

        // 2. Differential delete-only write passing an empty `extractions` slice
        //    plus the precomputed whole-tree architecture of the remaining files.
        let remaining = vec![api_v2, store_db];
        let mut r3 = Resolver::new();
        r3.index_extractions(&remaining);
        let res3 = r3.resolve_all(&remaining).expect("resolve delete");
        let ana3 = analyze(&remaining, &res3);
        let precomputed_delete = super::derive_generation_architecture(0, &remaining, &res3, &ana3);

        let gen3 = store
            .save_generation_with_opts(
                &[],
                &res3,
                &ana3,
                crate::GenerationWriteOpts {
                    deleted_paths: vec!["auth/session.ts".into()],
                    architecture: Some(precomputed_delete),
                    ..Default::default()
                },
            )
            .expect("differential delete-only with precomputed architecture");
        assert_eq!(gen3, 3);

        let cold_delete = Store::open_in_memory().expect("open cold delete store");
        cold_delete
            .save_generation(&remaining, &res3, &ana3)
            .expect("cold delete");
        let actual_delete = store
            .latest_architecture()
            .expect("read delete arch")
            .expect("some delete arch");
        let expected_delete = cold_delete
            .latest_architecture()
            .expect("read cold delete arch")
            .expect("some cold delete arch");
        assert_eq!(actual_delete.generation_id, gen3);
        assert_eq!(actual_delete.layers, expected_delete.layers);
        assert_eq!(actual_delete.subsystems, expected_delete.subsystems);
        assert_eq!(actual_delete.files, expected_delete.files);
        assert_eq!(actual_delete.edges, expected_delete.edges);
        assert_eq!(actual_delete.subsystems.len(), 2);
        assert_eq!(actual_delete.edges.len(), 1);
    }

    #[test]
    fn differential_write_without_architecture_is_refused_when_carrying_files() {
        let store = Store::open_in_memory().expect("open store");
        let api_v1 = extract_file(
            "api/handler.ts",
            "import { query } from '../store/db';\nexport function handle() {\n  return query();\n}\n",
        );
        let store_db = extract_file("store/db.ts", "export function query() {\n  return 1;\n}\n");
        let initial = vec![api_v1, store_db.clone()];
        let mut r1 = Resolver::new();
        r1.index_extractions(&initial);
        let res1 = r1.resolve_all(&initial).expect("resolve initial");
        let ana1 = analyze(&initial, &res1);
        let gen1 = store
            .save_generation(&initial, &res1, &ana1)
            .expect("cold save");
        let arch_before = store
            .latest_architecture()
            .expect("read before")
            .expect("some before");

        // 1. Differential edit with non-empty `carry` (`store/db.ts`) and `architecture: None`
        //    must be refused instead of persisting truncated architecture tables.
        let api_v2 = extract_file(
            "api/handler.ts",
            "import { query } from '../store/db';\nexport function handle() {\n  return query() + 1;\n}\n",
        );
        let merged = vec![api_v2.clone(), store_db];
        let mut r2 = Resolver::new();
        r2.index_extractions(&merged);
        let res2 = r2.resolve_all(&merged).expect("resolve edit");
        let ana2 = analyze(&merged, &res2);
        let edit_err = store
            .save_generation_with_opts(
                std::slice::from_ref(&api_v2),
                &res2,
                &ana2,
                crate::GenerationWriteOpts {
                    affected_paths: vec!["api/handler.ts".into()],
                    architecture: None,
                    ..Default::default()
                },
            )
            .expect_err("differential edit without architecture must be refused")
            .to_string();
        assert!(
            edit_err.contains("GenerationWriteOpts::architecture")
                && edit_err.contains("architecture"),
            "refusal should name the missing architecture snapshot: {edit_err}"
        );
        assert_eq!(store.latest_generation_id().unwrap(), Some(gen1));
        assert_eq!(
            store.latest_architecture().unwrap().unwrap().subsystems,
            arch_before.subsystems
        );

        // 2. Differential delete-only with non-empty `carry` (`store/db.ts`) and `architecture: None`
        //    must also be refused.
        let delete_err = store
            .save_generation_with_opts(
                &[],
                &res2,
                &ana2,
                crate::GenerationWriteOpts {
                    deleted_paths: vec!["api/handler.ts".into()],
                    architecture: None,
                    ..Default::default()
                },
            )
            .expect_err("differential delete-only without architecture must be refused")
            .to_string();
        assert!(
            delete_err.contains("GenerationWriteOpts::architecture"),
            "refusal should name the missing architecture snapshot: {delete_err}"
        );
        assert_eq!(store.latest_generation_id().unwrap(), Some(gen1));

        // 3. Differential write where `carry` is empty (every prior file is affected or deleted)
        //    succeeds with `architecture: None` by deriving from `extractions`.
        let only_api = vec![api_v2];
        let mut r3 = Resolver::new();
        r3.index_extractions(&only_api);
        let res3 = r3.resolve_all(&only_api).expect("resolve only_api");
        let ana3 = analyze(&only_api, &res3);
        let gen2 = store
            .save_generation_with_opts(
                &only_api,
                &res3,
                &ana3,
                crate::GenerationWriteOpts {
                    affected_paths: vec!["api/handler.ts".into()],
                    deleted_paths: vec!["store/db.ts".into()],
                    architecture: None,
                    ..Default::default()
                },
            )
            .expect("differential write with empty carry may derive architecture from extractions");
        assert_eq!(gen2, 2);
        let arch_after = store
            .latest_architecture()
            .expect("read after")
            .expect("some after");
        assert_eq!(arch_after.generation_id, gen2);
        assert_eq!(arch_after.files.len(), 1);
        assert_eq!(arch_after.files[0].file_path, "api/handler.ts");
    }

    #[test]
    fn derive_generation_architecture_normalizes_go_package_targets_and_excludes_references() {
        use devmap_extract::model::{Confidence, EdgeKind};
        use devmap_resolve::model::ResolvedEdge;

        let extractions = vec![
            extract_file(
                "backend/go_orchestrator/devcouncil/main.go",
                "package devcouncil\nfunc Run() {}\n",
            ),
            extract_file(
                "backend/go_orchestrator/policy/eval.go",
                "package policy\nfunc Eval() {}\n",
            ),
            extract_file(
                "manvi/internal/runner/run.go",
                "package runner\nfunc Exec() {}\n",
            ),
            extract_file(
                "manvi/internal/store/db.go",
                "package store\nfunc Save() {}\n",
            ),
        ];

        let mut resolver = Resolver::new();
        resolver.index_extractions(&extractions);
        let mut resolution = resolver.resolve_all(&extractions).expect("resolve");
        resolution.edges = vec![
            // Synthetic Go package:* import (DevCouncil pattern) — must be recovered
            ResolvedEdge {
                source_symbol: "backend/go_orchestrator/devcouncil/main.go".to_string(),
                source_file: "backend/go_orchestrator/devcouncil/main.go".to_string(),
                target_symbol: "package:backend/go_orchestrator/policy/policy".to_string(),
                target_file: "package:backend/go_orchestrator/policy/policy".to_string(),
                edge_kind: EdgeKind::Imports,
                confidence: Confidence(0.95),
                resolution: None,
                details: None,
                evidence: None,
                access_mode: None,
            },
            // Synthetic Go package:* import (Manvi pattern) — must be recovered
            ResolvedEdge {
                source_symbol: "manvi/internal/runner/run.go".to_string(),
                source_file: "manvi/internal/runner/run.go".to_string(),
                target_symbol: "package:manvi/internal/store/store".to_string(),
                target_file: "package:manvi/internal/store/store".to_string(),
                edge_kind: EdgeKind::Imports,
                confidence: Confidence(0.95),
                resolution: None,
                details: None,
                evidence: None,
                access_mode: None,
            },
            // External/unindexed Go package:* target — must NOT leak
            ResolvedEdge {
                source_symbol: "manvi/internal/runner/run.go".to_string(),
                source_file: "manvi/internal/runner/run.go".to_string(),
                target_symbol: "package:external/missing/missing".to_string(),
                target_file: "package:external/missing/missing".to_string(),
                edge_kind: EdgeKind::Imports,
                confidence: Confidence(0.95),
                resolution: None,
                details: None,
                evidence: None,
                access_mode: None,
            },
            // Structural Calls edge — must be counted
            ResolvedEdge {
                source_symbol: "backend/go_orchestrator/devcouncil/main.go::Run".to_string(),
                source_file: "backend/go_orchestrator/devcouncil/main.go".to_string(),
                target_symbol: "backend/go_orchestrator/policy/eval.go::Eval".to_string(),
                target_file: "backend/go_orchestrator/policy/eval.go".to_string(),
                edge_kind: EdgeKind::Calls,
                confidence: Confidence(0.9),
                resolution: None,
                details: None,
                evidence: None,
                access_mode: None,
            },
            // References noise edge — must be excluded
            ResolvedEdge {
                source_symbol: "backend/go_orchestrator/devcouncil/main.go::Run".to_string(),
                source_file: "backend/go_orchestrator/devcouncil/main.go".to_string(),
                target_symbol: "backend/go_orchestrator/policy/eval.go::Eval".to_string(),
                target_file: "backend/go_orchestrator/policy/eval.go".to_string(),
                edge_kind: EdgeKind::References,
                confidence: Confidence(0.9),
                resolution: None,
                details: None,
                evidence: None,
                access_mode: None,
            },
        ];
        let analysis = analyze(&extractions, &resolution);

        let arch = super::derive_generation_architecture(1, &extractions, &resolution, &analysis);

        let dc_edge = arch
            .edges
            .iter()
            .find(|e| {
                e.source_subsystem == "backend/go_orchestrator/devcouncil"
                    && e.target_subsystem == "backend/go_orchestrator/policy"
            })
            .expect("DevCouncil Go package:* import edge should be recovered");
        assert_eq!(
            dc_edge.edge_count, 2,
            "expected 1 Go package:* Imports + 1 Calls, excluding References"
        );

        let manvi_edge = arch
            .edges
            .iter()
            .find(|e| {
                e.source_subsystem == "manvi/internal/runner"
                    && e.target_subsystem == "manvi/internal/store"
            })
            .expect("Manvi Go package:* import edge should be recovered");
        assert_eq!(manvi_edge.edge_count, 1);

        assert!(
            !arch
                .edges
                .iter()
                .any(|e| e.target_subsystem == "external/missing"),
            "unindexed external package:* target must not appear in subsystem edges"
        );
    }

    #[test]
    fn derive_generation_architecture_computes_direct_per_subsystem_cohesion() {
        use devmap_extract::model::{Confidence, EdgeKind};
        use devmap_resolve::model::ResolvedEdge;

        let extractions = vec![
            extract_file("pkg/alpha/a.ts", "export function a() {}\n"),
            extract_file("pkg/alpha/b.ts", "export function b() {}\n"),
            extract_file("pkg/beta/c.ts", "export function c() {}\n"),
            extract_file("pkg/beta/d.ts", "export function d() {}\n"),
            extract_file("pkg/gamma/e.ts", "export function e() {}\n"),
        ];

        let mut resolver = Resolver::new();
        resolver.index_extractions(&extractions);
        let mut resolution = resolver.resolve_all(&extractions).expect("resolve");
        resolution.edges = vec![
            // alpha has 1 internal edge and 1 outbound edge -> 1 / 2 = 0.5
            ResolvedEdge {
                source_symbol: "pkg/alpha/a.ts::a".to_string(),
                source_file: "pkg/alpha/a.ts".to_string(),
                target_symbol: "pkg/alpha/b.ts::b".to_string(),
                target_file: "pkg/alpha/b.ts".to_string(),
                edge_kind: EdgeKind::Calls,
                confidence: Confidence(0.95),
                resolution: None,
                details: None,
                evidence: None,
                access_mode: None,
            },
            ResolvedEdge {
                source_symbol: "pkg/alpha/a.ts::a".to_string(),
                source_file: "pkg/alpha/a.ts".to_string(),
                target_symbol: "pkg/beta/c.ts::c".to_string(),
                target_file: "pkg/beta/c.ts".to_string(),
                edge_kind: EdgeKind::Calls,
                confidence: Confidence(0.95),
                resolution: None,
                details: None,
                evidence: None,
                access_mode: None,
            },
            // beta has 2 internal edges + 1 inbound edge from alpha -> 2 / 3
            ResolvedEdge {
                source_symbol: "pkg/beta/c.ts::c".to_string(),
                source_file: "pkg/beta/c.ts".to_string(),
                target_symbol: "pkg/beta/d.ts::d".to_string(),
                target_file: "pkg/beta/d.ts".to_string(),
                edge_kind: EdgeKind::Calls,
                confidence: Confidence(0.95),
                resolution: None,
                details: None,
                evidence: None,
                access_mode: None,
            },
            ResolvedEdge {
                source_symbol: "pkg/beta/d.ts::d".to_string(),
                source_file: "pkg/beta/d.ts".to_string(),
                target_symbol: "pkg/beta/c.ts::c".to_string(),
                target_file: "pkg/beta/c.ts".to_string(),
                edge_kind: EdgeKind::Imports,
                confidence: Confidence(0.95),
                resolution: None,
                details: None,
                evidence: None,
                access_mode: None,
            },
            // References noise must not affect cohesion
            ResolvedEdge {
                source_symbol: "pkg/gamma/e.ts::e".to_string(),
                source_file: "pkg/gamma/e.ts".to_string(),
                target_symbol: "pkg/gamma/e.ts::e".to_string(),
                target_file: "pkg/gamma/e.ts".to_string(),
                edge_kind: EdgeKind::References,
                confidence: Confidence(0.95),
                resolution: None,
                details: None,
                evidence: None,
                access_mode: None,
            },
        ];

        let analysis = analyze(&extractions, &resolution);
        let arch = super::derive_generation_architecture(1, &extractions, &resolution, &analysis);

        let score = |id: &str| {
            arch.subsystems
                .iter()
                .find(|s| s.subsystem_id == id)
                .unwrap()
                .cohesion_score
        };
        assert!((score("pkg/alpha") - 0.5).abs() < 1e-5);
        assert!((score("pkg/beta") - (2.0 / 3.0)).abs() < 1e-5);
        assert!((score("pkg/gamma") - 0.0).abs() < 1e-5);
    }

    #[test]
    fn delta_insert_file_architecture_uses_subsystem_scoped_layers_and_go_package_edges() {
        let dir = std::env::temp_dir().join(format!(
            "devmap-delta-arch-scoped-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let delta = DeltaStore::open(dir.join("delta.sqlite")).expect("open delta");
        // 1. Insert `src/main.ts` first (alone it would infer `core`).
        let main_ext = extract_file("src/main.ts", "export const boot = 1;\n");
        delta
            .upsert_extracted_file("src/main.ts", "h1", &main_ext, &[], 1000)
            .expect("upsert main.ts");

        // 2. Insert `src/App.svelte` into the same subsystem `src` — both files
        //    must now reflect subsystem-scoped layer `ui`.
        let app_ext = extract_file("src/App.svelte", "<script>export let x = 1;</script>\n");
        delta
            .upsert_extracted_file("src/App.svelte", "h2", &app_ext, &[], 1001)
            .expect("upsert App.svelte");

        // 3. Insert a Go file with a synthetic `package:*` import and a `References` edge.
        let go_ext = extract_file(
            "backend/go_orchestrator/devcouncil/main.go",
            "package devcouncil\nfunc Run() {}\n",
        );
        let go_edges = vec![
            DeltaEdgeRecord {
                path: "backend/go_orchestrator/devcouncil/main.go".to_string(),
                source_symbol: "backend/go_orchestrator/devcouncil/main.go".to_string(),
                target_symbol: "package:backend/go_orchestrator/policy/policy".to_string(),
                edge_kind: "Imports".to_string(),
                confidence: 95,
            },
            DeltaEdgeRecord {
                path: "backend/go_orchestrator/devcouncil/main.go".to_string(),
                source_symbol: "backend/go_orchestrator/devcouncil/main.go::Run".to_string(),
                target_symbol: "backend/go_orchestrator/policy/eval.go::Eval".to_string(),
                edge_kind: "References".to_string(),
                confidence: 90,
            },
        ];
        delta
            .upsert_extracted_file(
                "backend/go_orchestrator/devcouncil/main.go",
                "h3",
                &go_ext,
                &go_edges,
                1002,
            )
            .expect("upsert go file");

        let overrides = delta.load_architecture_overrides().expect("load overrides");
        for file in overrides
            .file_subsystems
            .iter()
            .filter(|f| f.subsystem_id == "src")
        {
            assert_eq!(
                file.layer_name, "ui",
                "subsystem `src` should use subsystem-scoped `ui` layer for {}",
                file.path
            );
        }
        assert_eq!(overrides.subsystem_edges.len(), 1);
        assert_eq!(
            overrides.subsystem_edges[0].source_subsystem,
            "backend/go_orchestrator/devcouncil"
        );
        assert_eq!(
            overrides.subsystem_edges[0].target_subsystem,
            "backend/go_orchestrator/policy"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
