//! Schema v40 wiring index tests: v39->v40 backfill migration, idempotent reopen,
//! read-only open, and zero `file_payloads.extraction_json` decompression on v40.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_analyze::analyze;
use devmap_extract::extract_file;
use devmap_extract::model::{WiringAnnotation, WiringKind};
use devmap_resolve::Resolver;
use devmap_store::wiring_index::{wiring_flags_is_entry_root, wiring_kind_bit};
use devmap_store::{GenerationWriteOpts, Store, CURRENT_SCHEMA_VERSION};
use rusqlite::Connection;

#[allow(dead_code)]
#[path = "support/v27_shape.rs"]
mod v27_shape;

fn scratch_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-v40-{label}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn seed_wired_store(db_path: &std::path::Path, repo_root: &std::path::Path) {
    let mut ext_entry = extract_file("src/main.py", "def run():\n    return 1\n");
    ext_entry.wiring.push(WiringAnnotation {
        kind: WiringKind::ScriptEntry,
        target_symbol: "src/main.py::run".to_string(),
        details: "if __name__ == '__main__'".to_string(),
    });
    ext_entry.wiring.push(WiringAnnotation {
        kind: WiringKind::DynamicImport,
        target_symbol: "src/main.py::run".to_string(),
        details: "plugins.loader".to_string(),
    });

    let mut ext_api = extract_file("src/api.py", "def handle():\n    return 'ok'\n");
    ext_api.wiring.push(WiringAnnotation {
        kind: WiringKind::FrameworkDecorator,
        target_symbol: "src/api.py::handle".to_string(),
        details: "app.route".to_string(),
    });
    ext_api.wiring.push(WiringAnnotation {
        kind: WiringKind::AllowUnwired,
        target_symbol: "src/api.py".to_string(),
        details: "cli_registered".to_string(),
    });

    let mut ext_cfg = extract_file("vite.config.ts", "export default {};\n");
    ext_cfg.wiring.push(WiringAnnotation {
        kind: WiringKind::ToolConfig,
        target_symbol: String::new(),
        details: "vite config".to_string(),
    });

    let ext_plain = extract_file("src/util.py", "def helper():\n    return 2\n");

    let extractions = vec![ext_entry, ext_api, ext_cfg, ext_plain];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolved = resolver.resolve_all(&extractions).unwrap();
    let analysis = analyze(&extractions, &resolved);

    let store = Store::open(db_path).expect("fresh v40 store opens");
    assert_eq!(store.schema_user_version().unwrap(), CURRENT_SCHEMA_VERSION);
    store
        .save_generation_with_metadata(
            &extractions,
            &resolved,
            &analysis,
            GenerationWriteOpts {
                repo_root: Some(repo_root.to_string_lossy().into_owned()),
                ..Default::default()
            },
            "v40-test-head",
        )
        .expect("save_generation_with_metadata succeeds");
}

#[allow(clippy::type_complexity)]
fn collect_metadata(
    store: &Store,
) -> BTreeMap<String, (String, i64, Vec<(WiringKind, String, String)>)> {
    let mut out = BTreeMap::new();
    let completed = store
        .for_each_latest_file_metadata_until(
            &mut || false,
            |path, lang, _hash, _outcome, _engine, wiring_flags, wiring| {
                let mut rows: Vec<(WiringKind, String, String)> = wiring
                    .iter()
                    .map(|w| (w.kind, w.target_symbol.clone(), w.details.clone()))
                    .collect();
                rows.sort_by(|a, b| {
                    format!("{:?}", a.0)
                        .cmp(&format!("{:?}", b.0))
                        .then(a.1.cmp(&b.1))
                        .then(a.2.cmp(&b.2))
                });
                out.insert(path.to_string(), (lang.to_string(), wiring_flags, rows));
            },
        )
        .expect("for_each_latest_file_metadata_until succeeds");
    assert!(completed);
    out
}

#[test]
fn v39_to_v40_migration_backfills_wiring_flags_and_payload_wiring() {
    let dir = scratch_dir("migrate-v39-v40");
    let db_path = dir.join("map.db");
    seed_wired_store(&db_path, &dir);

    let before = {
        let store = Store::open(&db_path).unwrap();
        collect_metadata(&store)
    };
    assert_eq!(before.len(), 4);
    assert!(wiring_flags_is_entry_root(before["src/main.py"].1));
    assert_ne!(
        before["src/main.py"].1 & wiring_kind_bit(WiringKind::DynamicImport),
        0
    );
    assert_ne!(
        before["src/main.py"].1
            & (wiring_kind_bit(WiringKind::ScriptEntry)
                | wiring_kind_bit(WiringKind::DynamicImport)),
        0
    );
    assert_ne!(
        before["src/api.py"].1
            & (wiring_kind_bit(WiringKind::FrameworkDecorator)
                | wiring_kind_bit(WiringKind::AllowUnwired)),
        0
    );
    assert_ne!(
        before["vite.config.ts"].1 & wiring_kind_bit(WiringKind::ToolConfig),
        0
    );

    // Reduce the v40 database back to v39 (drops payload_wiring and wiring_flags).
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(v27_shape::REDUCE_V40_TO_V39)
            .expect("reduce v40 to v39");
        conn.pragma_update(None, "user_version", 39)
            .expect("set user_version = 39");
    }

    // Reopen triggers v39 -> v40 migration and backfill from extraction_json.
    let store = Store::open(&db_path).expect("v39 store migrates cleanly to v40");
    assert_eq!(store.schema_user_version().unwrap(), 40);

    // Every file_payloads row must have a non-NULL wiring_flags column, and
    // payload_wiring must contain the dynamic-import target and liveness exemption.
    {
        let conn = Connection::open(&db_path).unwrap();
        let null_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM file_payloads WHERE wiring_flags IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            null_count, 0,
            "all rows must be backfilled with wiring_flags"
        );

        let detail_rows: Vec<(String, String, String)> = {
            let mut stmt = conn
                .prepare("SELECT kind, target_symbol, details FROM payload_wiring ORDER BY kind, details")
                .unwrap();
            stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
        };
        assert!(
            detail_rows
                .iter()
                .any(|(k, _, d)| k == "DynamicImport" && d == "plugins.loader"),
            "expected DynamicImport target in payload_wiring, got {detail_rows:?}"
        );
        assert!(
            detail_rows
                .iter()
                .any(|(k, _, d)| k == "AllowUnwired" && d == "cli_registered"),
            "expected AllowUnwired liveness exemption in payload_wiring, got {detail_rows:?}"
        );
    }

    let after = collect_metadata(&store);
    assert_eq!(
        before, after,
        "migrated v40 metadata and wiring must match freshly written v40 store"
    );
    drop(store);

    // Idempotent reopen and read-only open must both succeed.
    let reopened = Store::open(&db_path).expect("idempotent reopen succeeds");
    assert_eq!(reopened.schema_user_version().unwrap(), 40);
    drop(reopened);

    let ro = Store::open_read_only(&db_path).expect("read-only open succeeds on v40");
    assert_eq!(collect_metadata(&ro), before);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v40_wiring_and_metadata_queries_never_decompress_extraction_json() {
    let dir = scratch_dir("zero-decompress");
    let db_path = dir.join("map.db");
    seed_wired_store(&db_path, &dir);

    let expected = {
        let store = Store::open(&db_path).unwrap();
        collect_metadata(&store)
    };

    // Corrupt every extraction_json blob so any attempt to read/decompress it fails.
    {
        let conn = Connection::open(&db_path).unwrap();
        let updated = conn
            .execute("UPDATE file_payloads SET extraction_json = X'DEADBEEF'", [])
            .unwrap();
        assert_eq!(updated, 4);
    }

    let store = Store::open_read_only(&db_path).expect("read-only open ignores extraction_json");
    assert!(
        store.latest_extractions().is_err(),
        "sanity check: latest_extractions() must fail when extraction_json is corrupted"
    );

    // Both v40 metadata and wiring iterators must succeed without touching extraction_json.
    let actual = collect_metadata(&store);
    assert_eq!(actual, expected);

    let mut seen_wiring = BTreeMap::new();
    let completed = store
        .for_each_latest_file_wiring_until(
            &mut || false,
            |path, _lang, _outcome, _engine, wiring| {
                let mut mask = 0i64;
                for w in wiring {
                    mask |= wiring_kind_bit(w.kind);
                }
                seen_wiring.insert(path.to_string(), mask);
            },
        )
        .expect("for_each_latest_file_wiring_until must not decompress extraction_json");
    assert!(completed);
    assert_eq!(seen_wiring.len(), 4);
    for (path, (_, expected_flags, _)) in &expected {
        // Mask out extra non-WiringKind bits (bits 24+) when comparing reconstructed annotations.
        let kind_bits = *expected_flags & ((1 << 24) - 1);
        assert_eq!(seen_wiring[path], kind_bits);
    }

    let _ = std::fs::remove_dir_all(&dir);
}
