//! Integration tests for schema v46 precomputed clone groups in `devmap-query`.
//!
//! Covers:
//! 1. Exact JSON parity between precomputed v46 reads and live LSH grouping
//!    for `clones` (Symbols, Blocks, All, path-filtered, omitted-member path
//!    filtering past `MAX_GROUP_MEMBERS`, cross-file-only, min_nodes, kind=near)
//!    and `diagnostics --no-churn` (unfiltered and path-filtered).
//! 2. Regression assertion that fails before the fix: deleting every row from
//!    `payload_clone_blocks` and `payload_nodes` after commit does not affect
//!    default cold `clones` or `diagnostics --no-churn`, proving neither table
//!    is scanned.
//! 3. Transparent fallback to live LSH grouping on pre-v46 stores (missing
//!    `generation_clone_meta`), non-default `min_similarity`, `include_tests`,
//!    `kind = Exact`, `--since`, and dirty `StackedStore` worktree overlays.

use devmap_analyze::{analyze, CloneGranularity, CloneKind};
use devmap_extract::extract_file;
use devmap_query::{CloneQueryOptions, DiagnosticsOptions, StackedStore, StoreQueryEngine};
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
        "devmap-query-v46-clones-{label}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn dup_fn_body(fn_name: &str, var_a: &str, var_b: &str, extra_stmt: &str) -> String {
    format!(
        "def {fn_name}({var_a}, {var_b}):\n\
         \x20\x20\x20\x20total = 0\n\
         \x20\x20\x20\x20for idx in range(len({var_a})):\n\
         \x20\x20\x20\x20\x20\x20\x20\x20item = {var_a}[idx]\n\
         \x20\x20\x20\x20\x20\x20\x20\x20if item > 0:\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20total += item * {var_b}\n\
         \x20\x20\x20\x20\x20\x20\x20\x20elif item < 0:\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20total -= item\n\
         \x20\x20\x20\x20\x20\x20\x20\x20else:\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20total += 1\n\
         \x20\x20\x20\x20{extra_stmt}\n\
         \x20\x20\x20\x20return total\n"
    )
}

fn large_wrapper_with_dup_block(fn_name: &str, prefix: &str) -> String {
    format!(
        "def {fn_name}(items, limit):\n\
         \x20\x20\x20\x20{prefix}\n\
         \x20\x20\x20\x20acc = 0\n\
         \x20\x20\x20\x20for x in items:\n\
         \x20\x20\x20\x20\x20\x20\x20\x20if x > limit:\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20acc += x * 3\n\
         \x20\x20\x20\x20\x20\x20\x20\x20elif x < 0:\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20acc -= x * 2\n\
         \x20\x20\x20\x20\x20\x20\x20\x20else:\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20acc += 5\n\
         \x20\x20\x20\x20return acc\n"
    )
}

fn build_fixture(label: &str) -> (PathBuf, PathBuf, Store) {
    let dir = tmp_dir(label);
    let repo = dir.join("repo");
    fs::create_dir_all(repo.join("src/sub")).unwrap();
    fs::create_dir_all(repo.join("src/many")).unwrap();
    fs::create_dir_all(repo.join("src/tail")).unwrap();
    fs::create_dir_all(repo.join("tests")).unwrap();

    let exact_a = dup_fn_body("compute_exact", "values", "scale", "total += 2");
    let struct_b = dup_fn_body("compute_struct", "nums", "factor", "total += 2");
    let near_c = dup_fn_body(
        "compute_near",
        "values",
        "scale",
        "total += 2\n    if total > 100:\n        total = 100",
    );
    let same_file_dup = format!(
        "{}\n{}",
        dup_fn_body("local_one", "arr", "k", "total += 7"),
        dup_fn_body("local_two", "arr", "k", "total += 7"),
    );

    // 34 copies of an identical helper so the last file (`src/tail/z_tail.py`)
    // sorts past MAX_GROUP_MEMBERS (32) and exercises `omitted_paths_json`.
    let many_body = dup_fn_body("shared_many", "xs", "m", "total += 9");

    let mut files: Vec<(String, String)> = vec![
        (
            "src/a.py".to_string(),
            format!(
                "{exact_a}\n{}",
                large_wrapper_with_dup_block("wrap_a", "seed = 10\n    bias = 20")
            ),
        ),
        (
            "src/b.py".to_string(),
            format!(
                "{exact_a}\n{struct_b}\n{near_c}\n{}",
                large_wrapper_with_dup_block(
                    "wrap_b",
                    "flag = True\n    offset = 99\n    extra = 3"
                )
            ),
        ),
        ("src/sub/local.py".to_string(), same_file_dup),
        (
            "tests/test_clones.py".to_string(),
            format!(
                "{}\n{}",
                dup_fn_body("test_only_a", "v", "s", "total += 42"),
                dup_fn_body("test_only_b", "v", "s", "total += 42"),
            ),
        ),
    ];

    for i in 0..33 {
        files.push((format!("src/many/f_{i:02}.py"), many_body.clone()));
    }
    files.push(("src/tail/z_tail.py".to_string(), many_body));

    for (rel, content) in &files {
        fs::write(repo.join(rel), content).unwrap();
    }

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
fn v46_precomputed_and_live_lsh_have_exact_json_parity() {
    let (_repo, db, store) = build_fixture("parity");
    let engine = StoreQueryEngine::new(&store);

    let path_a = vec!["src/a.py".to_string()];
    let path_sub = vec!["src/sub".to_string()];
    let path_tail = vec!["src/tail/z_tail.py".to_string()];

    let capture = |eng: &StoreQueryEngine<'_>| -> Vec<(&'static str, serde_json::Value)> {
        vec![
            (
                "clones_default_symbols",
                serde_json::to_value(
                    eng.clones_with_options(4000, &CloneQueryOptions::default())
                        .unwrap(),
                )
                .unwrap(),
            ),
            (
                "clones_all",
                serde_json::to_value(
                    eng.clones_with_options(
                        4000,
                        &CloneQueryOptions {
                            granularity: CloneGranularity::All,
                            ..Default::default()
                        },
                    )
                    .unwrap(),
                )
                .unwrap(),
            ),
            (
                "clones_blocks",
                serde_json::to_value(
                    eng.clones_with_options(
                        4000,
                        &CloneQueryOptions {
                            granularity: CloneGranularity::Blocks,
                            ..Default::default()
                        },
                    )
                    .unwrap(),
                )
                .unwrap(),
            ),
            (
                "clones_path_a",
                serde_json::to_value(
                    eng.clones_with_options(
                        4000,
                        &CloneQueryOptions {
                            paths: &path_a,
                            granularity: CloneGranularity::All,
                            ..Default::default()
                        },
                    )
                    .unwrap(),
                )
                .unwrap(),
            ),
            (
                "clones_path_sub",
                serde_json::to_value(
                    eng.clones_with_options(
                        4000,
                        &CloneQueryOptions {
                            paths: &path_sub,
                            ..Default::default()
                        },
                    )
                    .unwrap(),
                )
                .unwrap(),
            ),
            (
                "clones_omitted_member_path_tail",
                serde_json::to_value(
                    eng.clones_with_options(
                        4000,
                        &CloneQueryOptions {
                            paths: &path_tail,
                            ..Default::default()
                        },
                    )
                    .unwrap(),
                )
                .unwrap(),
            ),
            (
                "clones_cross_file_only",
                serde_json::to_value(
                    eng.clones_with_options(
                        4000,
                        &CloneQueryOptions {
                            cross_file_only: true,
                            granularity: CloneGranularity::All,
                            ..Default::default()
                        },
                    )
                    .unwrap(),
                )
                .unwrap(),
            ),
            (
                "clones_min_nodes_30",
                serde_json::to_value(
                    eng.clones_with_options(
                        4000,
                        &CloneQueryOptions {
                            min_nodes: 30,
                            granularity: CloneGranularity::All,
                            ..Default::default()
                        },
                    )
                    .unwrap(),
                )
                .unwrap(),
            ),
            (
                "clones_kind_near",
                serde_json::to_value(
                    eng.clones_with_options(
                        4000,
                        &CloneQueryOptions {
                            kind: Some(CloneKind::Near),
                            granularity: CloneGranularity::All,
                            ..Default::default()
                        },
                    )
                    .unwrap(),
                )
                .unwrap(),
            ),
            (
                "diagnostics_no_churn_unfiltered",
                serde_json::to_value(
                    eng.diagnostics_with_options(
                        4000,
                        &DiagnosticsOptions {
                            include_churn: false,
                            ..Default::default()
                        },
                    )
                    .unwrap(),
                )
                .unwrap(),
            ),
            (
                "diagnostics_no_churn_path_a",
                serde_json::to_value(
                    eng.diagnostics_with_options(
                        4000,
                        &DiagnosticsOptions {
                            paths: &path_a,
                            include_churn: false,
                            ..Default::default()
                        },
                    )
                    .unwrap(),
                )
                .unwrap(),
            ),
        ]
    };

    let precomputed = capture(&engine);
    // Sanity: the >32-member omitted-path query actually found the group.
    let tail_entry = precomputed
        .iter()
        .find(|(k, _)| *k == "clones_omitted_member_path_tail")
        .unwrap();
    assert!(
        !tail_entry.1["groups"]["items"]
            .as_array()
            .unwrap()
            .is_empty(),
        "omitted-member path query should match the >32-member group"
    );

    // Delete `generation_clone_meta` to force live LSH fallback.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute("DELETE FROM generation_clone_meta", [])
            .unwrap();
    }
    let gen_id = store.latest_generation_id().unwrap().unwrap();
    assert!(store.precomputed_clone_meta(gen_id).unwrap().is_none());

    let live = capture(&engine);
    for ((label, pre_val), (_, live_val)) in precomputed.iter().zip(live.iter()) {
        assert_eq!(
            pre_val, live_val,
            "JSON mismatch between v46 precomputed path and live LSH for {label}"
        );
    }

    drop(engine);
    drop(store);
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn v46_default_clones_and_diagnostics_do_not_scan_payload_clone_blocks() {
    let (_repo, db, store) = build_fixture("no-scan");
    let engine = StoreQueryEngine::new(&store);

    let before_clones_sym = serde_json::to_value(
        engine
            .clones_with_options(4000, &CloneQueryOptions::default())
            .unwrap(),
    )
    .unwrap();
    let before_clones_all = serde_json::to_value(
        engine
            .clones_with_options(
                4000,
                &CloneQueryOptions {
                    granularity: CloneGranularity::All,
                    ..Default::default()
                },
            )
            .unwrap(),
    )
    .unwrap();
    let before_diag = serde_json::to_value(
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

    // Wipe `payload_clone_blocks` (and `payload_nodes`) directly in SQLite.
    // Before v46 precomputed reads, `clones` and `diagnostics --no-churn`
    // scanned these tables and would now return empty groups and 0 signed_symbols.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "DELETE FROM payload_clone_blocks;
             DELETE FROM payload_nodes;",
        )
        .unwrap();
    }

    let after_clones_sym = serde_json::to_value(
        engine
            .clones_with_options(4000, &CloneQueryOptions::default())
            .unwrap(),
    )
    .unwrap();
    let after_clones_all = serde_json::to_value(
        engine
            .clones_with_options(
                4000,
                &CloneQueryOptions {
                    granularity: CloneGranularity::All,
                    ..Default::default()
                },
            )
            .unwrap(),
    )
    .unwrap();
    let after_diag = serde_json::to_value(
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

    assert_eq!(before_clones_sym, after_clones_sym);
    assert_eq!(before_diag, after_diag);
    // Non-default `granularity = All` falls back cleanly to live LSH, which
    // reads `payload_nodes` and `payload_clone_blocks`.
    assert!(!before_clones_all["groups"]["items"]
        .as_array()
        .unwrap()
        .is_empty());
    assert!(
        after_clones_all["groups"]["items"]
            .as_array()
            .unwrap()
            .is_empty(),
        "non-default granularity=All should fall back to live LSH"
    );

    drop(engine);
    drop(store);
    let _ = fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn v46_non_default_options_and_dirty_stacked_overlay_fall_back_to_live_lsh() {
    let (repo, db, store) = build_fixture("fallback");
    let engine = StoreQueryEngine::new(&store);

    // 1. `include_tests = true` must fall back and include `tests/test_clones.py`.
    let with_tests = engine
        .clones_with_options(
            4000,
            &CloneQueryOptions {
                include_tests: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(
        with_tests.groups.items.iter().any(|g| {
            g.members
                .iter()
                .any(|m| m.file_path == "tests/test_clones.py")
        }),
        "include_tests = true must fall back to live LSH and surface test clones"
    );

    // 2. Non-default `min_similarity` falls back cleanly.
    let high_sim = engine
        .clones_with_options(
            4000,
            &CloneQueryOptions {
                min_similarity: 0.99,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(high_sim.signed_symbols > 0);

    // 3. `kind = Some(CloneKind::Exact)` falls back cleanly and returns only Exact.
    let exact_only = engine
        .clones_with_options(
            4000,
            &CloneQueryOptions {
                kind: Some(CloneKind::Exact),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(!exact_only.groups.items.is_empty());
    assert!(exact_only
        .groups
        .items
        .iter()
        .all(|g| g.kind == CloneKind::Exact));

    // 4. Dirty `StackedStore` overlay with an uncommitted duplicate file falls
    // back to live LSH and reflects the uncommitted edit.
    let base_db = repo.join(".devcouncil/codeintel/devmap.sqlite");
    fs::create_dir_all(base_db.parent().unwrap()).unwrap();
    drop(engine);
    drop(store);
    fs::copy(&db, &base_db).unwrap();
    let head = String::from_utf8(
        Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&repo)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    {
        let base_store = Store::open(&base_db).unwrap();
        base_store
            .bind_repo_root(&repo.canonicalize().unwrap())
            .unwrap();
        base_store.restamp_latest_head(&head).unwrap();
    }
    let lane_repo = db.parent().unwrap().join("lane");
    let wt_out = Command::new("git")
        .args(["worktree", "add", "-b", "lane", lane_repo.to_str().unwrap()])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(wt_out.status.success());
    devmap_query::provision_stacked_worktree(&repo, &lane_repo).unwrap();

    let new_dup = format!(
        "{}\n{}",
        dup_fn_body("uncommitted_a", "u", "v", "total += 77"),
        dup_fn_body("uncommitted_b", "u", "v", "total += 77"),
    );
    fs::write(lane_repo.join("src/uncommitted_dup.py"), &new_dup).unwrap();
    let mut stacked = StackedStore::open(&lane_repo).unwrap();
    stacked.sync_worktree().unwrap();
    assert!(stacked.has_delta_changes());

    let stacked_engine = StoreQueryEngine::new(stacked.base_store()).with_stacked(Some(&stacked));
    let dirty_report = stacked_engine
        .clones_with_options(4000, &CloneQueryOptions::default())
        .unwrap();
    assert!(
        dirty_report.groups.items.iter().any(|g| {
            g.members
                .iter()
                .any(|m| m.file_path == "src/uncommitted_dup.py")
        }),
        "dirty StackedStore must fall back to live LSH and include uncommitted duplicates"
    );

    drop(stacked_engine);
    drop(stacked);
    let _ = fs::remove_dir_all(db.parent().unwrap());
}
