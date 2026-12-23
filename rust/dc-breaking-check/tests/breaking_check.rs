//! Integration tests for `dc-breaking-check`:
//! - Deterministic parity & schema contract
//! - 100-file PR cache hit verification (range cache + per-file declaration cache)
//! - Direct & transitive caller resolution with updated-in-diff separation
//! - Buffer evaluation beyond the legacy 16-file cap
//! - Fail-closed store schema drift refusal

use std::fs;
use std::path::Path;
use std::process::Command;

use dc_breaking_check::{
    check_buffers, check_range, BreakingCheckOptions, BreakingVerdict, SCHEMA_VERSION,
};
use devmap_store::Store;

fn run_git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(repo)
        .args(args)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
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

fn init_repo() -> std::path::PathBuf {
    // Tests run in parallel, and two can read the same clock value.
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "dc_breaking_check_test_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    run_git(&dir, &["init", "-b", "main"]);
    dir
}

fn write_file(repo: &Path, rel: &str, content: &str) {
    let full = repo.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(full, content).unwrap();
}

/// Seed a minimal generation with explicit caller edges in SQLite so tests work
/// identically with `--no-default-features` and with `parse` enabled.
fn seed_generation_with_edges(
    store_path: &Path,
    head_sha: &str,
    edges: &[(&str, &str, &str, &str, f32)],
) {
    // Ensure schema is initialized via Store::open.
    let store = Store::open(store_path).expect("open store");
    drop(store);

    let conn = rusqlite::Connection::open(store_path).expect("raw sqlite open");
    conn.execute(
        "INSERT INTO generations (created_at, head_sha, analysis_json)
         VALUES (1.0, ?1, '{}')",
        rusqlite::params![head_sha],
    )
    .unwrap();
    let gen_id: i64 = conn.last_insert_rowid();

    let mut path_ids = std::collections::HashMap::new();
    let mut get_or_insert_path = |p: &str| -> i64 {
        if let Some(&id) = path_ids.get(p) {
            return id;
        }
        conn.execute("INSERT OR IGNORE INTO paths (path) VALUES (?1)", [p])
            .unwrap();
        let id: i64 = conn
            .query_row("SELECT id FROM paths WHERE path = ?1", [p], |r| r.get(0))
            .unwrap();
        path_ids.insert(p.to_string(), id);
        id
    };

    for (src_file, tgt_file, src_sym, tgt_sym, conf) in edges {
        let sf_id = get_or_insert_path(src_file);
        let tf_id = get_or_insert_path(tgt_file);
        // Schema 47 holds an edge's names and labels as ids into `symbols`
        // and `edge_terms`; `edge_rows` is the view that spells them out.
        conn.execute(
            "INSERT OR IGNORE INTO symbols (name) VALUES (?1), (?2)",
            rusqlite::params![src_sym, tgt_sym],
        )
        .unwrap();
        conn.execute_batch(
            "INSERT OR IGNORE INTO edge_terms (id, text)
             SELECT MAX(MAX(id), 63) + 1, 'Calls' FROM edge_terms
              WHERE NOT EXISTS (SELECT 1 FROM edge_terms WHERE text = 'Calls');
             INSERT OR IGNORE INTO edge_terms (id, text)
             SELECT MAX(MAX(id), 63) + 1, 'exact' FROM edge_terms
              WHERE NOT EXISTS (SELECT 1 FROM edge_terms WHERE text = 'exact');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO edge_ranges
                (source_file_id, target_file_id, source_symbol_id, target_symbol_id,
                 edge_kind_id, confidence, resolution_id, candidate_total, valid_from, valid_to)
             VALUES (?1, ?2, (SELECT id FROM symbols WHERE name = ?3),
                     (SELECT id FROM symbols WHERE name = ?4),
                     (SELECT id FROM edge_terms WHERE text = 'Calls'), ?5,
                     (SELECT id FROM edge_terms WHERE text = 'exact'), 1, ?6, NULL)",
            rusqlite::params![sf_id, tf_id, src_sym, tgt_sym, conf, gen_id],
        )
        .unwrap();
    }
}

#[test]
fn transitive_callers_and_updated_in_diff_separation() {
    let repo = init_repo();
    write_file(
        &repo,
        "src/core.rs",
        "pub fn compute(x: i32) -> i32 {\n    x + 1\n}\n",
    );
    write_file(
        &repo,
        "src/mid.rs",
        "pub fn run_mid(x: i32) -> i32 {\n    compute(x)\n}\n",
    );
    write_file(
        &repo,
        "src/top.rs",
        "pub fn run_top(x: i32) -> i32 {\n    run_mid(x)\n}\n",
    );
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "base"]);
    let base_sha = run_git(&repo, &["rev-parse", "HEAD"]);

    let store_path = repo.join(".devmap.sqlite");
    seed_generation_with_edges(
        &store_path,
        &base_sha,
        &[
            (
                "src/mid.rs",
                "src/core.rs",
                "src/mid.rs::run_mid",
                "src/core.rs::compute",
                1.0,
            ),
            (
                "src/top.rs",
                "src/mid.rs",
                "src/top.rs::run_top",
                "src/mid.rs::run_mid",
                1.0,
            ),
        ],
    );
    let store = Store::open(&store_path).unwrap();

    // Commit 1: Break signature of `compute` WITHOUT updating callers.
    write_file(
        &repo,
        "src/core.rs",
        "pub fn compute(x: i32, y: i32) -> i32 {\n    x + y\n}\n",
    );
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "break compute signature"]);
    let broken_head = run_git(&repo, &["rev-parse", "HEAD"]);

    let opts = BreakingCheckOptions {
        include_routes: false,
        ..BreakingCheckOptions::default()
    };
    let rep_broken = check_range(&repo, &store, &base_sha, &broken_head, &opts);
    assert_eq!(rep_broken.schema, SCHEMA_VERSION);
    assert_eq!(rep_broken.verdict, BreakingVerdict::Blocking);
    assert_eq!(rep_broken.blocking_count, 1);
    assert_eq!(
        rep_broken.broken_callers_count, 1,
        "direct caller src/mid.rs::run_mid is broken"
    );
    assert_eq!(
        rep_broken.transitive_broken_callers_count, 1,
        "transitive caller src/top.rs::run_top (depth 2) is broken"
    );
    assert_eq!(rep_broken.updated_callers_count, 0);

    // Deterministic parity: re-running returns an identical verdict & findings.
    let rep_again = check_range(&repo, &store, &base_sha, &broken_head, &opts);
    assert!(rep_again.cache_stats.range_cache_hit);
    assert_eq!(rep_again.verdict, rep_broken.verdict);
    assert_eq!(rep_again.findings, rep_broken.findings);

    // Commit 2: Update BOTH direct and transitive callers in the same PR diff.
    write_file(
        &repo,
        "src/mid.rs",
        "pub fn run_mid(x: i32) -> i32 {\n    compute(x, 1)\n}\n",
    );
    write_file(
        &repo,
        "src/top.rs",
        "pub fn run_top(x: i32) -> i32 {\n    run_mid(x) + 0\n}\n",
    );
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "update callers in same PR"]);
    let fixed_head = run_git(&repo, &["rev-parse", "HEAD"]);

    let rep_fixed = check_range(&repo, &store, &base_sha, &fixed_head, &opts);
    assert_eq!(rep_fixed.verdict, BreakingVerdict::Pass);
    assert_eq!(rep_fixed.blocking_count, 0);
    assert_eq!(rep_fixed.broken_callers_count, 0);
    assert_eq!(rep_fixed.transitive_broken_callers_count, 0);
    assert_eq!(
        rep_fixed.updated_callers_count, 2,
        "both direct and transitive callers were updated in the same PR"
    );

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn cached_rerun_on_100_file_pr_skips_reparsing_unchanged_files() {
    let repo = init_repo();
    for i in 0..100 {
        write_file(
            &repo,
            &format!("src/mod_{i:03}.rs"),
            &format!("pub fn fn_{i}(x: i32) -> i32 {{\n    x + {i}\n}}\n"),
        );
    }
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "base 100 files"]);
    let base_sha = run_git(&repo, &["rev-parse", "HEAD"]);

    // Modify all 100 files in PR1.
    for i in 0..100 {
        write_file(
            &repo,
            &format!("src/mod_{i:03}.rs"),
            &format!("pub fn fn_{i}(x: i32) -> i32 {{\n    x + {i} + 1\n}}\n"),
        );
    }
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "pr1 modify 100 files"]);
    let pr1_head = run_git(&repo, &["rev-parse", "HEAD"]);

    let store_path = repo.join(".devmap.sqlite");
    seed_generation_with_edges(&store_path, &base_sha, &[]);
    let store = Store::open(&store_path).unwrap();

    let opts = BreakingCheckOptions {
        include_routes: false,
        ..BreakingCheckOptions::default()
    };

    // Cold run on 100-file PR: 200 blobs extracted (100 base + 100 head).
    let cold = check_range(&repo, &store, &base_sha, &pr1_head, &opts);
    assert_eq!(cold.verdict, BreakingVerdict::Pass);
    assert!(!cold.cache_stats.range_cache_hit);
    assert_eq!(cold.cache_stats.files_evaluated, 100);
    assert_eq!(cold.cache_stats.file_cache_misses, 200);
    assert_eq!(cold.cache_stats.file_cache_hits, 0);

    // Exact re-run hits range cache in O(1).
    let exact_rerun = check_range(&repo, &store, &base_sha, &pr1_head, &opts);
    assert!(exact_rerun.cache_stats.range_cache_hit);

    // Stacked/rebased PR2 modifies only 1 of the 100 files: 199 of 200 blobs hit file cache!
    write_file(
        &repo,
        "src/mod_000.rs",
        "pub fn fn_0(x: i32) -> i32 {\n    x + 999\n}\n",
    );
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "pr2 tweak 1 file"]);
    let pr2_head = run_git(&repo, &["rev-parse", "HEAD"]);

    let stacked = check_range(&repo, &store, &base_sha, &pr2_head, &opts);
    assert!(!stacked.cache_stats.range_cache_hit);
    assert_eq!(stacked.cache_stats.files_evaluated, 100);
    assert_eq!(stacked.cache_stats.file_cache_hits, 199);
    assert_eq!(stacked.cache_stats.file_cache_misses, 1);

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn check_buffers_has_no_16_file_cap_and_fails_closed_on_schema_mismatch() {
    let repo = init_repo();
    let mut buffers = Vec::new();
    for i in 0..25 {
        let rel = format!("src/f_{i:02}.rs");
        write_file(&repo, &rel, &format!("pub fn f_{i}() -> i32 {{ {i} }}\n"));
        buffers.push((rel, format!("pub fn f_{i}(v: i32) -> i32 {{ v + {i} }}\n")));
    }
    let store_path = repo.join(".devmap.sqlite");
    seed_generation_with_edges(&store_path, "deadbeef", &[]);
    let store = Store::open(&store_path).unwrap();

    let opts = BreakingCheckOptions {
        include_routes: false,
        ..BreakingCheckOptions::default()
    };
    let (rep, cancelled) = check_buffers(&repo, &store, &buffers, &opts, || false);
    assert!(!cancelled);
    assert_eq!(
        rep.files.len(),
        25,
        "must evaluate all 25 files without 16-file cap"
    );
    assert_eq!(rep.cache_stats.files_evaluated, 25);

    // Schema mismatch must fail closed with Degraded verdict.
    let bad_opts = BreakingCheckOptions {
        expected_schema_version: devmap_store::CURRENT_SCHEMA_VERSION + 99,
        ..opts
    };
    let (degraded, _) = check_buffers(&repo, &store, &buffers, &bad_opts, || false);
    assert_eq!(degraded.verdict, BreakingVerdict::Degraded);
    assert_eq!(degraded.degraded[0].code, "store_schema_mismatch");

    let _ = fs::remove_dir_all(&repo);
}
