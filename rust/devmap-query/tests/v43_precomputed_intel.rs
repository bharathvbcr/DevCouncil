//! Integration tests for Change 2: v43 precomputed `diagnostics` and `intel`
//! reader cutover with transparent fallback.
//!
//! Covers:
//! 1. Exact JSON parity between v43 precomputed reads and dynamic fallback
//!    across unscoped, `--path` scoped, and `--kind` filtered `intel` and
//!    `diagnostics`.
//! 2. Proof that clean v43 `diagnostics` and `intel` do not touch
//!    `file_payloads` or `generation_edge_snapshots` (succeed even when
//!    `generation_edge_snapshots` is deleted and `file_payloads.extraction_json`
//!    is corrupted).
//! 3. Out-of-band `edge_rows` anomaly guard triggers transparent fallback.
//! 4. Dirty `StackedStore` worktree overlay falls back dynamically and
//!    reflects uncommitted edits.

use devmap_analyze::analyze;
use devmap_extract::extract_file;
use devmap_query::{DiagnosticsOptions, GraphIntelKind, StackedStore, StoreQueryEngine};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};
use rusqlite::Connection;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

fn tmp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-query-v43-{label}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn build_git_fixture(label: &str) -> (PathBuf, PathBuf, Store) {
    let dir = tmp_dir(label);
    let repo = dir.join("repo");
    fs::create_dir_all(repo.join("src/sub")).unwrap();
    fs::create_dir_all(repo.join("tests")).unwrap();

    let files = vec![
        (
            "src/core.py",
            "def hub():\n    x = 1\n    y = 2\n    return x + y\n\ndef helper():\n    return hub()\n",
        ),
        (
            "src/a.py",
            "from src.b import b_fn\nfrom src.core import hub\n\ndef a_fn():\n    return b_fn() + hub()\n",
        ),
        (
            "src/b.py",
            "from src.a import a_fn\nfrom src.core import hub\n\ndef b_fn():\n    return a_fn() + hub()\n",
        ),
        (
            "src/sub/leaf.py",
            "from src.core import hub\n\ndef leaf_fn():\n    return hub() + 10\n",
        ),
        (
            "src/orphan.py",
            "def orphan_fn():\n    return 99\n",
        ),
        (
            "tests/test_core.py",
            "from src.core import hub\n\ndef test_hub():\n    assert hub() == 3\n",
        ),
    ];

    for (rel, content) in &files {
        fs::write(repo.join(rel), content).unwrap();
    }

    // Initialize a git repo with one commit so `inventory::churn` succeeds and
    // exercises hotspot scoring against `generation_file_coupling`.
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&repo)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git command");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);

    let extractions: Vec<_> = files
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = analyze(&extractions, &resolution);

    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                repo_root: Some(repo.to_string_lossy().into_owned()),
                ..Default::default()
            },
        )
        .unwrap();

    (repo, db, store)
}

#[test]
fn v43_precomputed_and_dynamic_fallback_have_exact_json_parity() {
    let (_repo, db, store) = build_git_fixture("parity");
    let engine = StoreQueryEngine::new(&store);

    // 1. Capture precomputed v43 outputs across all modes.
    let pre_intel_full = serde_json::to_value(engine.graph_intel(2000, None, None).unwrap()).unwrap();
    let pre_intel_gods = serde_json::to_value(
        engine
            .graph_intel(2000, Some(GraphIntelKind::GodNodes), None)
            .unwrap(),
    )
    .unwrap();
    let pre_intel_cycles = serde_json::to_value(
        engine
            .graph_intel(2000, Some(GraphIntelKind::CircularImports), None)
            .unwrap(),
    )
    .unwrap();
    let pre_intel_hotspots = serde_json::to_value(
        engine
            .graph_intel(2000, Some(GraphIntelKind::Hotspots), None)
            .unwrap(),
    )
    .unwrap();
    let pre_intel_scoped_file = serde_json::to_value(
        engine
            .graph_intel(2000, Some(GraphIntelKind::GodNodes), Some("src/core.py"))
            .unwrap(),
    )
    .unwrap();
    let pre_intel_scoped_dir = serde_json::to_value(
        engine
            .graph_intel(2000, None, Some("src/sub"))
            .unwrap(),
    )
    .unwrap();

    let pre_diag_full = serde_json::to_value(
        engine
            .diagnostics_with_options(
                4000,
                &DiagnosticsOptions {
                    include_churn: true,
                    ..Default::default()
                },
            )
            .unwrap(),
    )
    .unwrap();
    let scoped = vec!["src/core.py".to_string()];
    let pre_diag_scoped = serde_json::to_value(
        engine
            .diagnostics_with_options(
                4000,
                &DiagnosticsOptions {
                    paths: &scoped,
                    include_churn: true,
                    ..Default::default()
                },
            )
            .unwrap(),
    )
    .unwrap();
    let pre_diag_no_churn = serde_json::to_value(
        engine
            .diagnostics_with_options(
                4000,
                &DiagnosticsOptions {
                    include_churn: false,
                    ..Default::default()
                },
            )
            .unwrap(),
    )
    .unwrap();

    // 2. Delete `generation_intel_meta` to simulate a pre-v43 / unpopulated
    // store and force the dynamic fallback path.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute("DELETE FROM generation_intel_meta", []).unwrap();
    }
    let gen_id = store.latest_generation_id().unwrap().unwrap();
    assert!(store.precomputed_intel_meta(gen_id).unwrap().is_none());

    let dyn_intel_full = serde_json::to_value(engine.graph_intel(2000, None, None).unwrap()).unwrap();
    let dyn_intel_gods = serde_json::to_value(
        engine
            .graph_intel(2000, Some(GraphIntelKind::GodNodes), None)
            .unwrap(),
    )
    .unwrap();
    let dyn_intel_cycles = serde_json::to_value(
        engine
            .graph_intel(2000, Some(GraphIntelKind::CircularImports), None)
            .unwrap(),
    )
    .unwrap();
    let dyn_intel_hotspots = serde_json::to_value(
        engine
            .graph_intel(2000, Some(GraphIntelKind::Hotspots), None)
            .unwrap(),
    )
    .unwrap();
    let dyn_intel_scoped_file = serde_json::to_value(
        engine
            .graph_intel(2000, Some(GraphIntelKind::GodNodes), Some("src/core.py"))
            .unwrap(),
    )
    .unwrap();
    let dyn_intel_scoped_dir = serde_json::to_value(
        engine
            .graph_intel(2000, None, Some("src/sub"))
            .unwrap(),
    )
    .unwrap();

    let dyn_diag_full = serde_json::to_value(
        engine
            .diagnostics_with_options(
                4000,
                &DiagnosticsOptions {
                    include_churn: true,
                    ..Default::default()
                },
            )
            .unwrap(),
    )
    .unwrap();
    let dyn_diag_scoped = serde_json::to_value(
        engine
            .diagnostics_with_options(
                4000,
                &DiagnosticsOptions {
                    paths: &scoped,
                    include_churn: true,
                    ..Default::default()
                },
            )
            .unwrap(),
    )
    .unwrap();
    let dyn_diag_no_churn = serde_json::to_value(
        engine
            .diagnostics_with_options(
                4000,
                &DiagnosticsOptions {
                    include_churn: false,
                    ..Default::default()
                },
            )
            .unwrap(),
    )
    .unwrap();

    assert_eq!(pre_intel_full, dyn_intel_full, "intel full mismatch");
    assert_eq!(pre_intel_gods, dyn_intel_gods, "intel god_nodes mismatch");
    assert_eq!(pre_intel_cycles, dyn_intel_cycles, "intel circular_imports mismatch");
    assert_eq!(pre_intel_hotspots, dyn_intel_hotspots, "intel hotspots mismatch");
    assert_eq!(
        pre_intel_scoped_file, dyn_intel_scoped_file,
        "intel scoped file mismatch"
    );
    assert_eq!(
        pre_intel_scoped_dir, dyn_intel_scoped_dir,
        "intel scoped dir mismatch"
    );
    assert_eq!(pre_diag_full, dyn_diag_full, "diagnostics full mismatch");
    assert_eq!(pre_diag_scoped, dyn_diag_scoped, "diagnostics scoped mismatch");
    assert_eq!(
        pre_diag_no_churn, dyn_diag_no_churn,
        "diagnostics no_churn mismatch"
    );
}

#[test]
fn v43_diagnostics_and_intel_do_not_touch_file_payloads_or_edge_snapshots() {
    let (_repo, db, _store) = build_git_fixture("no_payload_touch");

    // Corrupt `file_payloads.extraction_json` and wipe `generation_edge_snapshots`.
    // Any code path attempting to decode `file_payloads` or read
    // `generation_edge_snapshots` would fail; v43 precomputed reads must succeed.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute("DELETE FROM generation_edge_snapshots", [])
            .unwrap();
        conn.execute(
            "UPDATE file_payloads SET extraction_json = X'DEADBEEF'",
            [],
        )
        .unwrap();
    }

    let store = Store::open_read_only(&db).unwrap();
    let engine = StoreQueryEngine::new(&store);

    let intel = engine.graph_intel(2000, None, None).unwrap();
    assert!(!intel.god_nodes.items.is_empty());
    assert!(!intel.circular_imports.items.is_empty());
    assert!(intel.hotspots_computed);
    assert!(!intel.hotspots.items.is_empty());

    let diag = engine
        .diagnostics_with_options(
            4000,
            &DiagnosticsOptions {
                include_churn: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(!diag.graph_intel.god_nodes.is_empty());
    assert!(!diag.graph_intel.circular_imports.is_empty());
    assert!(diag.graph_intel.hotspots_computed);
}

#[test]
fn out_of_band_edge_rows_anomaly_triggers_fallback() {
    let (_repo, db, _store) = build_git_fixture("anomaly");
    let conn = Connection::open(&db).unwrap();
    conn.execute("UPDATE edge_rows SET resolution = NULL", [])
        .unwrap();

    let store = Store::open_read_only(&db).unwrap();
    let gen_id = store.latest_generation_id().unwrap().unwrap();
    assert!(
        store.precomputed_intel_meta(gen_id).unwrap().is_none(),
        "anomaly guard must reject precomputed tables when edge_rows has missing resolution"
    );
}

#[test]
fn dirty_stacked_worktree_falls_back_dynamically() {
    let dir = tmp_dir("stacked");
    let base_repo = dir.join("base");
    let lane_repo = dir.join("lane");
    fs::create_dir_all(base_repo.join("src")).unwrap();

    let files = vec![
        ("src/core.py", "def hub():\n    return 1\n"),
        (
            "src/caller.py",
            "from src.core import hub\n\ndef call_hub():\n    return hub()\n",
        ),
    ];
    for (rel, content) in &files {
        fs::write(base_repo.join(rel), content).unwrap();
    }

    let git = |repo: &std::path::Path, args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(repo)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git command");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&base_repo, &["init", "-q"]);
    git(&base_repo, &["add", "."]);
    git(&base_repo, &["commit", "-q", "-m", "init"]);
    let head = String::from_utf8(
        Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&base_repo)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();

    let extractions: Vec<_> = files
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = analyze(&extractions, &resolution);

    let base_db = base_repo.join(".devcouncil/codeintel/devmap.sqlite");
    fs::create_dir_all(base_db.parent().unwrap()).unwrap();
    {
        let base_store = Store::open(&base_db).unwrap();
        base_store
            .bind_repo_root(&base_repo.canonicalize().unwrap())
            .unwrap();
        base_store
            .save_generation_with_metadata(
                &extractions,
                &resolution,
                &analysis,
                GenerationWriteOpts::default(),
                &head,
            )
            .unwrap();
    }

    git(
        &base_repo,
        &["worktree", "add", "-b", "lane", lane_repo.to_str().unwrap()],
    );
    devmap_query::provision_stacked_worktree(&base_repo, &lane_repo).unwrap();

    // Add an uncommitted file in the lane to create a dirty stacked overlay.
    fs::write(
        lane_repo.join("src/new_caller.py"),
        "from src.core import hub\n\ndef extra_caller():\n    return hub() * 2\n",
    )
    .unwrap();

    let mut stacked = StackedStore::open(&lane_repo).unwrap();
    stacked.sync_worktree().unwrap();
    assert!(stacked.has_delta_changes());
    let engine = StoreQueryEngine::new(stacked.base_store()).with_stacked(Some(&stacked));

    let intel = engine
        .graph_intel(
            2000,
            Some(GraphIntelKind::GodNodes),
            Some("src/new_caller.py"),
        )
        .unwrap();
    assert!(
        intel
            .god_nodes
            .items
            .iter()
            .any(|n| n.path == "src/new_caller.py"),
        "dirty stacked overlay must fall back dynamically and reflect uncommitted files"
    );
}
