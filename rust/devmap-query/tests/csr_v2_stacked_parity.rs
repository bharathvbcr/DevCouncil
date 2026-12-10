//! Query engine and stacked-lane parity between CSR v2 mmap-backed edges
//! and SQLite-built edges.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use devmap_analyze::analyze;
use devmap_extract::extract_file;
use devmap_extract::paths::store_path;
use devmap_query::model::Request;
use devmap_query::{
    provision_stacked_worktree, publish_base_snapshot, StackedStore, StoreQueryEngine,
};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "devmap-query-csr-v2-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn build_store(db_path: &Path, repo_root: Option<&Path>, files: &[(&str, &str)]) {
    if let Some(parent) = db_path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let extractions: Vec<_> = files.iter().map(|(p, c)| extract_file(p, c)).collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = analyze(&extractions, &resolution);
    let store = Store::open(db_path).unwrap();
    let head_sha = repo_root
        .and_then(|root| {
            let out = Command::new("git")
                .current_dir(root)
                .args(["rev-parse", "HEAD"])
                .output()
                .ok()?;
            out.status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        })
        .unwrap_or_else(|| "unknown".to_string());
    store
        .save_generation_with_metadata(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                repo_root: repo_root.map(|p| p.to_string_lossy().into_owned()),
                ..GenerationWriteOpts::default()
            },
            &head_sha,
        )
        .unwrap();
}

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn store_query_engine_answers_match_between_csr_v2_mmap_and_sqlite_fallback() {
    let dir = temp_dir("engine");
    let db_path = dir.join("devmap.sqlite");
    build_store(
        &db_path,
        None,
        &[
            (
                "base.py",
                "def leaf(x):\n    return x + 1\n\ndef unused_helper():\n    return 0\n",
            ),
            (
                "mid.py",
                "from base import leaf\n\ndef middle(x):\n    return leaf(x) * 2\n",
            ),
            (
                "app.py",
                "from mid import middle\n\ndef entry():\n    return middle(5)\n",
            ),
            (
                "test_app.py",
                "from app import entry\n\ndef test_entry():\n    assert entry() == 12\n",
            ),
        ],
    );
    let csr_path = Store::csr_sidecar_path(&db_path);
    assert!(csr_path.is_file());

    let run_queries = |store: &Store| {
        let engine = StoreQueryEngine::new(store);
        let impact = engine
            .impact(Request {
                query: "leaf".into(),
                token_budget: 4_000,
                min_confidence: 0.0,
                max_depth: 4,
            })
            .unwrap();
        let affected = engine
            .affected_tests(&["base.py".into()], 4_000, 0.0, 4)
            .unwrap();
        let deps = engine
            .dependencies(Request {
                query: "app.py".into(),
                token_budget: 4_000,
                min_confidence: 0.0,
                max_depth: 2,
            })
            .unwrap();
        let dead = engine.dead_symbols(4_000).unwrap();
        (
            serde_json::to_string(&impact).unwrap(),
            serde_json::to_string(&affected).unwrap(),
            serde_json::to_string(&deps).unwrap(),
            serde_json::to_string(&dead).unwrap(),
        )
    };

    let ro_mmap = Store::open_read_only(&db_path).unwrap();
    let (_, edges_mmap) = ro_mmap.generation_edges_with_id().unwrap().unwrap();
    assert!(edges_mmap.is_mmap_backed());
    let mmap_answers = run_queries(&ro_mmap);

    // Remove sidecar so read-only store falls back to SQLite.
    fs::remove_file(&csr_path).unwrap();
    let ro_sql = Store::open_read_only(&db_path).unwrap();
    let (_, edges_sql) = ro_sql.generation_edges_with_id().unwrap().unwrap();
    assert!(!edges_sql.is_mmap_backed());
    let sql_answers = run_queries(&ro_sql);

    assert_eq!(mmap_answers.0, sql_answers.0, "impact JSON differs");
    assert_eq!(mmap_answers.1, sql_answers.1, "affected_tests JSON differs");
    assert_eq!(mmap_answers.2, sql_answers.2, "dependencies JSON differs");
    assert_eq!(mmap_answers.3, sql_answers.3, "dead_symbols JSON differs");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn stacked_store_answers_match_with_csr_v2_base_vs_sqlite_base() {
    let dir = temp_dir("stacked");
    let main_repo = dir.join("main");
    let lane_repo = dir.join("lane");
    fs::create_dir_all(main_repo.join("src")).unwrap();

    run_git(&main_repo, &["init"]);
    run_git(&main_repo, &["config", "user.email", "test@example.com"]);
    run_git(&main_repo, &["config", "user.name", "Test"]);

    let base_py = "def leaf(x):\n    return x + 1\n";
    let mid_py = "from base import leaf\n\ndef middle(x):\n    return leaf(x)\n";
    fs::write(main_repo.join("src/base.py"), base_py).unwrap();
    fs::write(main_repo.join("src/mid.py"), mid_py).unwrap();
    run_git(&main_repo, &["add", "."]);
    run_git(&main_repo, &["commit", "-m", "init"]);

    // Build donor store and publish immutable base snapshot (which carries CSR v2).
    let donor_db = store_path(&main_repo);
    build_store(
        &donor_db,
        Some(&main_repo),
        &[("src/base.py", base_py), ("src/mid.py", mid_py)],
    );
    let _ = publish_base_snapshot(&main_repo).unwrap();

    // Provision a linked worktree lane.
    run_git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-b",
            "lane-1",
            lane_repo.to_str().unwrap(),
        ],
    );
    let _lease = provision_stacked_worktree(&main_repo, &lane_repo).unwrap();

    // Open stacked store and confirm base uses mmap CSR v2.
    let stacked_mmap = StackedStore::open(&lane_repo).unwrap();
    let (_, base_edges_mmap) = stacked_mmap
        .base_store()
        .generation_edges_with_id()
        .unwrap()
        .unwrap();
    assert!(
        base_edges_mmap.is_mmap_backed(),
        "stacked base store must use mmap CSR v2"
    );

    let run_stacked = |stacked: &StackedStore| {
        let engine = StoreQueryEngine::new(stacked.base_store()).with_stacked(Some(stacked));
        let impact = engine
            .impact(Request {
                query: "leaf".into(),
                token_budget: 4_000,
                min_confidence: 0.0,
                max_depth: 4,
            })
            .unwrap();
        let deps = engine
            .dependencies(Request {
                query: "src/mid.py".into(),
                token_budget: 4_000,
                min_confidence: 0.0,
                max_depth: 2,
            })
            .unwrap();
        (
            serde_json::to_string(&impact).unwrap(),
            serde_json::to_string(&deps).unwrap(),
        )
    };
    let mmap_answers = run_stacked(&stacked_mmap);

    // Compare against a flat SQLite-only store (with .csr removed) for the same files.
    let flat_db = dir.join("flat.sqlite");
    build_store(
        &flat_db,
        Some(&main_repo),
        &[("src/base.py", base_py), ("src/mid.py", mid_py)],
    );
    let flat_csr = Store::csr_sidecar_path(&flat_db);
    if flat_csr.exists() {
        fs::remove_file(&flat_csr).unwrap();
    }
    let flat_store = Store::open_read_only(&flat_db).unwrap();
    let (_, flat_edges) = flat_store.generation_edges_with_id().unwrap().unwrap();
    assert!(!flat_edges.is_mmap_backed());
    let flat_engine = StoreQueryEngine::new(&flat_store);
    let flat_impact = flat_engine
        .impact(Request {
            query: "leaf".into(),
            token_budget: 4_000,
            min_confidence: 0.0,
            max_depth: 4,
        })
        .unwrap();
    let flat_deps = flat_engine
        .dependencies(Request {
            query: "src/mid.py".into(),
            token_budget: 4_000,
            min_confidence: 0.0,
            max_depth: 2,
        })
        .unwrap();

    assert_eq!(
        mmap_answers.0,
        serde_json::to_string(&flat_impact).unwrap(),
        "stacked CSR v2 impact JSON differs from flat SQLite"
    );
    assert_eq!(
        mmap_answers.1,
        serde_json::to_string(&flat_deps).unwrap(),
        "stacked CSR v2 dependencies JSON differs from flat SQLite"
    );

    let _ = fs::remove_dir_all(&dir);
}
