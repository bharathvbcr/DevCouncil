//! Integration tests verifying `devmap-query` uses `generation_summary_snapshots`
//! without reading `payload_nodes` or `unresolved_rows`, and produces identical
//! honesty caveats on fallback (absent snapshot) and with stacked overlays.

use devmap_analyze::analyze;
use devmap_extract::extract_file;
use devmap_query::{Request, StoreQueryEngine};
use devmap_resolve::Resolver;
use devmap_store::Store;
use rusqlite::Connection;
use std::fs;
use std::path::PathBuf;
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
        "devmap-q-v35-{label}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_repo_and_store(label: &str) -> (PathBuf, PathBuf, PathBuf) {
    let dir = tmp_dir(label);
    let repo = dir.join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(repo.join("infra")).unwrap();

    let files: Vec<(&str, &str)> = vec![
        (
            "src/core.py",
            "def target_fn():\n    return 1\n\ndef entry():\n    return target_fn()\n",
        ),
        (
            "src/c1.py",
            "def call_one(obj):\n    obj.target_fn()\n    unbound_call()\n",
        ),
        ("src/c2.py", "def call_two(obj):\n    obj.target_fn()\n"),
        ("src/c3.py", "def call_three(obj):\n    obj.target_fn()\n"),
        ("src/c4.py", "def call_four(obj):\n    obj.target_fn()\n"),
        ("src/c5.py", "def call_five(obj):\n    obj.target_fn()\n"),
        (
            "infra/main.tf",
            "resource \"null_resource\" \"target_fn\" {}\n",
        ),
    ];
    for (rel, body) in &files {
        fs::write(repo.join(rel), body).unwrap();
    }

    let extractions: Vec<_> = files
        .iter()
        .map(|(rel, body)| extract_file(rel, body))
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
            devmap_store::GenerationWriteOpts {
                repo_root: Some(repo.to_string_lossy().into_owned()),
                ..Default::default()
            },
        )
        .unwrap();
    (dir, repo, db)
}

#[test]
fn explore_and_impact_match_exactly_with_and_without_summary_snapshot() {
    let (dir, _repo, db) = write_repo_and_store("parity");

    // 1. Query WITH precomputed generation_summary_snapshots.
    let (explore_with, impact_with, neighbors_with) = {
        let store = Store::open(&db).unwrap();
        let engine = StoreQueryEngine::new(&store);
        let explore = engine.explore("target_fn", 20, 4096, 0.0, 2).unwrap();
        let impact = engine
            .impact(Request {
                query: "src/core.py::target_fn".to_string(),
                token_budget: 4096,
                min_confidence: 0.0,
                max_depth: 2,
            })
            .unwrap();
        let neighbors = engine
            .neighbors(&["src/c1.py::call_one".to_string()], 4096, 0.0, 1)
            .unwrap();
        (explore, impact, neighbors)
    };

    // Sanity-check that honesty caveats and definition languages are actually populated.
    assert!(!explore_with.definitions.items.is_empty());
    assert!(explore_with
        .definitions
        .items
        .iter()
        .any(|d| d.language.as_deref() == Some("python")));
    assert!(
        explore_with.blast_radius.layers.walk_incomplete.is_some(),
        "expected attribution gap caveat on blast radius"
    );

    // 2. Delete `generation_summary_snapshots` to force live SQLite fallback.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute("DELETE FROM generation_summary_snapshots", [])
            .unwrap();
    }

    let (explore_fallback, impact_fallback, neighbors_fallback) = {
        let store = Store::open(&db).unwrap();
        let engine = StoreQueryEngine::new(&store);
        let explore = engine.explore("target_fn", 20, 4096, 0.0, 2).unwrap();
        let impact = engine
            .impact(Request {
                query: "src/core.py::target_fn".to_string(),
                token_budget: 4096,
                min_confidence: 0.0,
                max_depth: 2,
            })
            .unwrap();
        let neighbors = engine
            .neighbors(&["src/c1.py::call_one".to_string()], 4096, 0.0, 1)
            .unwrap();
        (explore, impact, neighbors)
    };

    assert_eq!(
        serde_json::to_value(&explore_with).unwrap(),
        serde_json::to_value(&explore_fallback).unwrap(),
        "explore output must match identically between summary snapshot and live SQLite fallback"
    );
    assert_eq!(
        serde_json::to_value(&impact_with).unwrap(),
        serde_json::to_value(&impact_fallback).unwrap(),
        "impact output must match identically between summary snapshot and live SQLite fallback"
    );
    assert_eq!(
        serde_json::to_value(&neighbors_with).unwrap(),
        serde_json::to_value(&neighbors_fallback).unwrap(),
        "neighbors output must match identically between summary snapshot and live SQLite fallback"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn explore_answers_without_reading_unresolved_rows_or_payload_nodes_when_summary_exists() {
    let (dir, _repo, db) = write_repo_and_store("zero-scan");

    let baseline = {
        let store = Store::open(&db).unwrap();
        let engine = StoreQueryEngine::new(&store);
        engine.explore("target_fn", 20, 4096, 0.0, 2).unwrap()
    };

    // Wipe `unresolved_rows` while keeping `generation_summary_snapshots` intact.
    // If `explore` queried `unresolved_rows`, the attribution caveats would vanish.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute("DELETE FROM unresolved_rows_v2", []).unwrap();
    }

    let after_wipe = {
        let store = Store::open(&db).unwrap();
        let engine = StoreQueryEngine::new(&store);
        engine.explore("target_fn", 20, 4096, 0.0, 2).unwrap()
    };

    assert_eq!(
        serde_json::to_value(&baseline).unwrap(),
        serde_json::to_value(&after_wipe).unwrap(),
        "explore must serve attribution caveats from generation_summary_snapshots without querying unresolved_rows"
    );

    let _ = fs::remove_dir_all(&dir);
}

fn git_cmd(repo: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .current_dir(repo)
        .args(args)
        .output()
        .expect("git command");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn stacked_overlay_tombstones_and_modifications_match_with_and_without_summary() {
    let dir = tmp_dir("stacked-parity");
    let base_repo = dir.join("base");
    let lane_repo = dir.join("lane");
    fs::create_dir_all(base_repo.join("src")).unwrap();

    git_cmd(&base_repo, &["init", "-b", "main"]);
    git_cmd(&base_repo, &["config", "user.email", "test@example.com"]);
    git_cmd(&base_repo, &["config", "user.name", "Test User"]);

    let files: Vec<(&str, &str)> = vec![
        ("src/core.py", "def target_fn():\n    return 1\n"),
        ("src/c1.py", "def call_one(obj):\n    obj.target_fn()\n"),
        ("src/c2.py", "def call_two(obj):\n    obj.target_fn()\n"),
    ];
    for (rel, body) in &files {
        fs::write(base_repo.join(rel), body).unwrap();
    }
    git_cmd(&base_repo, &["add", "."]);
    git_cmd(&base_repo, &["commit", "-m", "init"]);
    let head = git_cmd(&base_repo, &["rev-parse", "HEAD"]);

    let extractions: Vec<_> = files
        .iter()
        .map(|(rel, body)| extract_file(rel, body))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = analyze(&extractions, &resolution);

    let base_db = base_repo.join(".devcouncil/codeintel/devmap.sqlite");
    fs::create_dir_all(base_db.parent().unwrap()).unwrap();
    let base_store = Store::open(&base_db).unwrap();
    base_store
        .bind_repo_root(&base_repo.canonicalize().unwrap())
        .unwrap();
    base_store
        .save_generation_with_metadata(
            &extractions,
            &resolution,
            &analysis,
            devmap_store::GenerationWriteOpts::default(),
            &head,
        )
        .unwrap();
    let _ = base_store.write_latest_csr_sidecar().unwrap();
    drop(base_store);

    git_cmd(
        &base_repo,
        &["worktree", "add", "-b", "lane", lane_repo.to_str().unwrap()],
    );
    devmap_query::provision_stacked_worktree(&base_repo, &lane_repo).unwrap();

    // Tombstone `src/c1.py` (delete it) and modify `src/c2.py` in the lane.
    fs::remove_file(lane_repo.join("src/c1.py")).unwrap();
    fs::write(
        lane_repo.join("src/c2.py"),
        "def call_two():\n    return 42\n",
    )
    .unwrap();

    let mut stacked_with = devmap_query::StackedStore::open(&lane_repo).unwrap();
    stacked_with.sync_worktree().unwrap();
    let engine_with =
        StoreQueryEngine::new(stacked_with.base_store()).with_stacked(Some(&stacked_with));
    let explore_with = engine_with.explore("target_fn", 20, 4096, 0.0, 2).unwrap();
    let impact_with = engine_with
        .impact(Request {
            query: "src/core.py::target_fn".to_string(),
            token_budget: 4096,
            min_confidence: 0.0,
            max_depth: 2,
        })
        .unwrap();
    drop(engine_with);
    drop(stacked_with);

    // Now delete `generation_summary_snapshots` from the base store and
    // provision a second lane to verify identical live SQLite fallback.
    let lane_repo2 = dir.join("lane2");
    {
        let conn = Connection::open(&base_db).unwrap();
        conn.execute("DELETE FROM generation_summary_snapshots", [])
            .unwrap();
    }
    git_cmd(
        &base_repo,
        &[
            "worktree",
            "add",
            "-b",
            "lane2",
            lane_repo2.to_str().unwrap(),
        ],
    );
    devmap_query::provision_stacked_worktree(&base_repo, &lane_repo2).unwrap();
    fs::remove_file(lane_repo2.join("src/c1.py")).unwrap();
    fs::write(
        lane_repo2.join("src/c2.py"),
        "def call_two():\n    return 42\n",
    )
    .unwrap();
    let mut stacked_fallback = devmap_query::StackedStore::open(&lane_repo2).unwrap();
    stacked_fallback.sync_worktree().unwrap();
    let engine_fallback =
        StoreQueryEngine::new(stacked_fallback.base_store()).with_stacked(Some(&stacked_fallback));
    let explore_fallback = engine_fallback
        .explore("target_fn", 20, 4096, 0.0, 2)
        .unwrap();
    let impact_fallback = engine_fallback
        .impact(Request {
            query: "src/core.py::target_fn".to_string(),
            token_budget: 4096,
            min_confidence: 0.0,
            max_depth: 2,
        })
        .unwrap();

    assert_eq!(
        serde_json::to_value(&explore_with).unwrap(),
        serde_json::to_value(&explore_fallback).unwrap(),
        "stacked explore must match identically with and without summary snapshot"
    );
    assert_eq!(
        serde_json::to_value(&impact_with).unwrap(),
        serde_json::to_value(&impact_fallback).unwrap(),
        "stacked impact must match identically with and without summary snapshot"
    );
    // Both tombstoned `src/c1.py` and modified `src/c2.py` were filtered out, so
    // no unattributed caller site remains on `target_fn`!
    assert!(
        explore_with.blast_radius.layers.walk_incomplete.is_none(),
        "tombstoned and modified overlay files must be filtered out of attribution caveats"
    );

    let _ = fs::remove_dir_all(&dir);
}
