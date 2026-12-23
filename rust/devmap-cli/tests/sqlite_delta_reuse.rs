//! End-to-end CLI tests for SQLite-backed delta reuse, incremental analysis,
//! zero external sidecars, `cache pack`/`unpack` roundtrip, and tiered FTS5
//! health probes.

use std::path::{Path, PathBuf};
use std::process::Command;

fn devmap() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_devmap"))
}

fn scratch(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "devmap-sqlite-delta-cli-{label}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_devmap_json(root: &Path, args: &[&str]) -> serde_json::Value {
    let out = Command::new(devmap())
        .arg("--json")
        .args(args)
        .current_dir(root)
        .output()
        .expect("run devmap");
    assert!(
        out.status.success(),
        "devmap {:?} failed:\nstdout: {}\nstderr: {}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON from devmap {:?}: {e}\nstdout: {}",
            args,
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

fn write_multi_module_python_repo(root: &Path, modules: usize) {
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    for i in 0..modules {
        std::fs::write(
            src.join(format!("mod_{i}.py")),
            format!(
                "def leaf_{i}(x):\n    return x + {i}\n\n\ndef caller_{i}(x):\n    return leaf_{i}(x) * 2\n"
            ),
        )
        .unwrap();
    }
    std::fs::write(
        src.join("hub.py"),
        "from mod_0 import caller_0\nfrom mod_1 import caller_1\n\n\ndef hub(x):\n    return caller_0(x) + caller_1(x)\n",
    )
    .unwrap();
}

#[test]
fn incremental_cli_build_uses_sqlite_delta_and_incremental_analysis_with_zero_sidecars() {
    let root = scratch("zero-sidecar-inc");
    write_multi_module_python_repo(&root, 24);

    let cold = run_devmap_json(&root, &["build", "."]);
    assert_eq!(cold["delta_index_used"].as_bool(), Some(false));
    assert_eq!(cold["incremental_analysis"].as_bool(), Some(false));
    assert_eq!(cold["files_resolved"].as_u64(), Some(25));

    // Verify ZERO external `.bin.zst` or `.json.zst` sidecars exist.
    let delta_dir = devmap_store::reuse_cache::delta_reuse_dir(&root);
    let reuse_dir = devmap_store::reuse_cache::reuse_dir(&root);
    assert!(!delta_dir.exists(), "delta_reuse_dir must not exist");
    assert!(!reuse_dir.exists(), "legacy reuse_dir must not exist");

    // Edit one independent leaf module body.
    std::fs::write(
        root.join("src/mod_23.py"),
        "def leaf_23(x):\n    return x + 2300\n\n\ndef caller_23(x):\n    return leaf_23(x) * 3\n",
    )
    .unwrap();

    let inc = run_devmap_json(&root, &["build", "."]);
    assert_eq!(
        inc["delta_index_used"].as_bool(),
        Some(true),
        "single-file body edit must use SQLite delta path: {inc}"
    );
    assert_eq!(
        inc["incremental_analysis"].as_bool(),
        Some(true),
        "single-file body edit must invoke analyze_incremental: {inc}"
    );
    assert_eq!(
        inc["files_resolved"].as_u64(),
        Some(1),
        "only the 1 edited file should be re-resolved: {inc}"
    );
    assert!(
        !delta_dir.exists(),
        "incremental build must not create delta_reuse_dir"
    );
    assert!(
        !reuse_dir.exists(),
        "incremental build must not create reuse_dir"
    );

    // Verify only the 1 affected row in delta_file_state was bumped to gen 2.
    let store = devmap_store::Store::open(devmap_extract::paths::store_path(&root)).unwrap();
    let gen_id = inc["generation_id"].as_u64().unwrap() as u32;
    assert_eq!(store.delta_file_state_count().unwrap(), 25);
    assert_eq!(
        store.delta_file_state_count_at_generation(gen_id).unwrap(),
        1
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cache_pack_and_unpack_into_fresh_worktree_executes_incremental_delta_build() {
    let base_repo = scratch("cache-pack-base");
    let target_repo = scratch("cache-pack-target");
    write_multi_module_python_repo(&base_repo, 12);
    write_multi_module_python_repo(&target_repo, 12);

    let cold = run_devmap_json(&base_repo, &["build", "."]);
    assert_eq!(cold["delta_index_used"].as_bool(), Some(false));

    let archive = base_repo.join("snapshot.tar.gz");
    let pack = run_devmap_json(
        &base_repo,
        &[
            "cache",
            "pack",
            "--allow-plaintext",
            "--out",
            archive.to_str().unwrap(),
        ],
    );
    // Confirm the packed manifest contains NO external resolution-delta-*,
    // resolution-reuse-*, or local resolver sidecar entries.
    let entries = pack["entries"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|e| e["path"].as_str().map(str::to_string))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    assert!(
        !entries.iter().any(|p| {
            p.starts_with("resolution-delta-")
                || p.starts_with("resolution-reuse-")
                || p.contains(devmap_store::RESOLVER_SNAPSHOT_SIDECAR_NAME)
                || p.contains(devmap_store::RESOLVER_STATE_SIDECAR_NAME)
        }),
        "cache pack must not package external delta/reuse sidecar dirs or local resolver sidecars: {entries:?}"
    );

    // Plant a stale resolution-delta-* dir in target_repo to verify unpack cleans it.
    let stale_delta = devmap_extract::paths::state_dir(&target_repo).join("resolution-delta-stale");
    std::fs::create_dir_all(&stale_delta).unwrap();
    std::fs::write(stale_delta.join("old.bin.zst"), b"old").unwrap();

    let _unpack = run_devmap_json(
        &target_repo,
        &[
            "cache",
            "unpack",
            "--allow-plaintext",
            "--allow-foreign-repo",
            "--in",
            archive.to_str().unwrap(),
        ],
    );
    assert!(
        !stale_delta.exists(),
        "cache unpack must remove stale external resolution-delta-* directories"
    );
    let target_db = devmap_extract::paths::store_path(&target_repo);
    let target_legacy_sidecar = devmap_store::resolver_snapshot_sidecar_path(&target_db).unwrap();
    let target_state_sidecar = devmap_store::resolver_state_sidecar_path(&target_db).unwrap();
    assert!(
        !target_legacy_sidecar.exists(),
        "cache unpack must omit legacy resolver-snapshot.bin.zst"
    );
    assert!(
        !target_state_sidecar.exists(),
        "cache unpack must omit local resolver-state.sqlite"
    );

    // First local build after unpack cleanly falls back to full resolution
    // (still reusing cached extractions from devmap.sqlite) and populates the
    // local `resolver-state.sqlite` sidecar.
    std::fs::write(
        target_repo.join("src/mod_11.py"),
        "def leaf_11(x):\n    return x + 999\n\n\ndef caller_11(x):\n    return leaf_11(x) * 2\n",
    )
    .unwrap();
    let first_local = run_devmap_json(&target_repo, &["build", "."]);
    assert_eq!(
        first_local["delta_index_used"].as_bool(),
        Some(false),
        "first build after unpack without local sidecar must fall back cleanly: {first_local}"
    );
    assert!(
        target_state_sidecar.is_file(),
        "first local build after unpack must populate resolver-state.sqlite"
    );
    assert!(
        !target_legacy_sidecar.exists(),
        "first local build after unpack must not populate legacy resolver-snapshot.bin.zst"
    );

    // Second edit in target_repo executes the incremental delta fast path using
    // the freshly populated local sidecar.
    std::fs::write(
        target_repo.join("src/mod_11.py"),
        "def leaf_11(x):\n    return x + 1000\n\n\ndef caller_11(x):\n    return leaf_11(x) * 3\n",
    )
    .unwrap();
    let inc = run_devmap_json(&target_repo, &["build", "."]);
    assert_eq!(
        inc["delta_index_used"].as_bool(),
        Some(true),
        "subsequent build after populating local sidecar must run incremental delta build: {inc}"
    );
    assert_eq!(
        inc["incremental_analysis"].as_bool(),
        Some(true),
        "subsequent build after populating local sidecar must run incremental analysis: {inc}"
    );
    assert_eq!(inc["files_resolved"].as_u64(), Some(1));

    let _ = std::fs::remove_dir_all(&base_repo);
    let _ = std::fs::remove_dir_all(&target_repo);
}

#[test]
fn cli_tiered_fts5_fast_probe_and_full_deep_integrity_catch_corruption() {
    let root = scratch("tiered-fts-cli");
    write_multi_module_python_repo(&root, 4);
    run_devmap_json(&root, &["build", "."]);

    // Corrupt `nodes_fts_config`: incremental build's fast probe must refuse.
    let db = devmap_extract::paths::store_path(&root);
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute("DELETE FROM nodes_fts_config", []).unwrap();
    }
    let out = Command::new(devmap())
        .args(["build", "."])
        .current_dir(&root)
        .output()
        .expect("run devmap build on corrupt nodes_fts_config");
    assert!(
        !out.status.success(),
        "incremental build fast FTS5 probe must refuse a store with corrupt nodes_fts_config"
    );

    // Status and `--full` must also refuse the damaged store.
    let full_out = Command::new(devmap())
        .args(["build", ".", "--full"])
        .current_dir(&root)
        .output()
        .expect("run devmap build --full on corrupt nodes_fts_config");
    assert!(
        !full_out.status.success(),
        "--full build deep FTS5 check must refuse a damaged store"
    );

    let _ = std::fs::remove_dir_all(&root);
}
