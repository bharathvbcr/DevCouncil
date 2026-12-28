//! Integration tests for `dc-breaking-check`:
//! - Deterministic parity & schema contract
//! - 100-file PR cache hit verification (range cache + per-file declaration cache)
//! - Direct & transitive caller resolution with updated-in-diff separation
//! - Buffer evaluation beyond the legacy 16-file cap
//! - Fail-closed store schema drift refusal

#[path = "../../devmap-store/tests/support/v45_shape.rs"]
mod v45_shape;

use std::fs;
use std::path::Path;
use std::process::Command;

use dc_breaking_check::{
    check_buffers, check_range, check_range_cancellable, BreakingCheckOptions, BreakingVerdict,
    SCHEMA_VERSION,
};
use devmap_query::Cancel;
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
    conn.execute_batch(v45_shape::PLANT_BY_V45_NAMES).unwrap();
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
        conn.execute(
            "INSERT INTO edge_rows
                (source_file_id, target_file_id, source_symbol, target_symbol,
                 edge_kind, confidence, resolution, candidate_total, valid_from, valid_to)
             VALUES (?1, ?2, ?3, ?4, 'Calls', ?5, 'exact', 1, ?6, NULL)",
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

/// A signature change whose one caller sits in `caller_file`, seeded as an
/// edge of the head.
fn repo_with_one_caller(caller_file: &str) -> (std::path::PathBuf, Store, String) {
    let repo = init_repo();
    write_file(&repo, "src/core.rs", "pub fn compute(x: i32) {}\n");
    write_file(
        &repo,
        "src/mid.rs",
        "pub fn run_mid() {\n    compute(1)\n}\n",
    );
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "base"]);
    let base_sha = run_git(&repo, &["rev-parse", "HEAD"]);
    write_file(&repo, "src/core.rs", "pub fn compute(x: i32, y: i32) {}\n");
    if caller_file != "src/mid.rs" {
        run_git(&repo, &["mv", "src/mid.rs", caller_file]);
    }
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "head"]);
    let head_sha = run_git(&repo, &["rev-parse", "HEAD"]);
    let store_path = repo.join(".devmap.sqlite");
    seed_generation_with_edges(
        &store_path,
        &head_sha,
        &[(
            caller_file,
            "src/core.rs",
            &format!("{caller_file}::run_mid"),
            "src/core.rs::compute",
            1.0,
        )],
    );
    let store = Store::open(&store_path).unwrap();
    (repo, store, base_sha)
}

/// A verdict computed with narrower options holds fewer findings than a caller
/// asking for the full check must be given.
#[test]
fn a_cached_verdict_answers_only_a_check_with_the_same_options() {
    let (repo, store, base_sha) = repo_with_one_caller("src/mid.rs");
    let narrow = BreakingCheckOptions {
        include_routes: false,
        min_confidence: 1.0,
        max_transitive_depth: 1,
        ..BreakingCheckOptions::default()
    };
    let run = |opts: &BreakingCheckOptions| check_range(&repo, &store, &base_sha, "HEAD", opts);
    assert!(!run(&narrow).cache_stats.range_cache_hit);
    assert!(run(&narrow).cache_stats.range_cache_hit);
    for opts in [
        BreakingCheckOptions {
            include_routes: true,
            ..narrow.clone()
        },
        BreakingCheckOptions {
            min_confidence: 0.5,
            ..narrow.clone()
        },
        BreakingCheckOptions {
            max_transitive_depth: 2,
            ..narrow.clone()
        },
    ] {
        assert!(!run(&opts).cache_stats.range_cache_hit, "{opts:?}");
    }
    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn a_cancelled_check_is_degraded_and_never_cached() {
    let (repo, store, base_sha) = repo_with_one_caller("src/mid.rs");
    let opts = BreakingCheckOptions {
        include_routes: false,
        ..BreakingCheckOptions::default()
    };
    let cancel = Cancel::new();
    cancel.cancel();
    let run = |cancel: &Cancel| {
        check_range_cancellable(&repo, &store, None, &base_sha, "HEAD", &opts, cancel)
    };
    let stopped = run(&cancel);
    assert_eq!(stopped.verdict, BreakingVerdict::Degraded);
    assert_eq!(stopped.degraded[0].code, "cancelled");

    let finished = run(&Cancel::new());
    // Neither of the two files was parsed by the stopped run.
    assert_eq!(finished.cache_stats.file_cache_hits, 0, "{finished:?}");
    assert!(!finished.cache_stats.range_cache_hit);
    assert_eq!(finished.verdict, BreakingVerdict::Blocking);

    // The caller walk and the route scan stop on their own account too: a flag
    // can be tripped while either is running.
    let walk = dc_breaking_check::callers::resolve_callers_transitive_from(
        dc_breaking_check::callers::CallerSource::Plain(&store),
        &["src/core.rs::compute".to_string()],
        "src/core.rs",
        0.5,
        3,
        &Default::default(),
        &cancel,
    );
    assert!(walk.is_err());
    let changed = std::collections::BTreeSet::from(["src/core.rs".to_string()]);
    assert!(
        dc_breaking_check::routes::evaluate_route_contracts(&repo, &store, &changed, &cancel)
            .is_err()
    );
    let _ = fs::remove_dir_all(&repo);
}

/// The hunks tell an updated caller from one that only shares a changed file.
/// Without them a blocking finding stays, and a range without one is no pass.
#[test]
fn findings_are_kept_when_the_changed_hunks_cannot_be_read() {
    for (caller_edited, verdict, blocking) in [
        (false, BreakingVerdict::Blocking, 1),
        (true, BreakingVerdict::Degraded, 0),
    ] {
        let repo = init_repo();
        let caller = "pub fn run_mid() {\n    compute(1)\n}\n";
        write_file(&repo, "src/core.rs", "pub fn compute(x: i32) {}\n");
        write_file(&repo, "src/mid.rs", caller);
        write_file(&repo, "notes.txt", "old\n");
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "base"]);
        let base_sha = run_git(&repo, &["rev-parse", "HEAD"]);
        let lost = run_git(&repo, &["rev-parse", "HEAD:notes.txt"]);
        write_file(&repo, "src/core.rs", "pub fn compute(x: i32, y: i32) {}\n");
        write_file(&repo, "notes.txt", "new\n");
        if caller_edited {
            // Not the caller itself, so with the hunks it would be a finding. Above
            // it, because without a parser a symbol is taken to run to the end of the file.
            write_file(&repo, "src/mid.rs", &format!("// start\n\n{caller}"));
        }
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "head"]);
        let head_sha = run_git(&repo, &["rev-parse", "HEAD"]);
        let store_path = repo.join(".devmap.sqlite");
        seed_generation_with_edges(
            &store_path,
            &head_sha,
            &[(
                "src/mid.rs",
                "src/core.rs",
                "src/mid.rs::run_mid",
                "src/core.rs::compute",
                1.0,
            )],
        );
        let store = Store::open(&store_path).unwrap();
        let run = |use_cache: bool| {
            let opts = BreakingCheckOptions {
                include_routes: false,
                use_cache,
                ..BreakingCheckOptions::default()
            };
            check_range(&repo, &store, &base_sha, "HEAD", &opts)
        };
        let whole = run(false);
        assert_eq!(whole.blocking_count, 1, "{whole:?}");
        assert!(whole.degraded.is_empty(), "{whole:?}");

        // `git diff --name-status` needs no file content; the hunks do.
        let object = repo.join(".git/objects").join(&lost[..2]).join(&lost[2..]);
        let away = repo.join(".git/away");
        fs::rename(&object, &away).unwrap();
        let blind = run(true);
        assert_eq!(blind.verdict, verdict, "{blind:?}");
        assert_eq!(blind.blocking_count, blocking, "{blind:?}");
        assert_eq!(blind.degraded.len(), 1, "{blind:?}");
        assert_eq!(blind.degraded[0].code, "git_diff_failed");

        // Once they can be read again, the partial answer is not served.
        fs::rename(&away, &object).unwrap();
        let again = run(true);
        assert!(!again.cache_stats.range_cache_hit, "{again:?}");
        assert!(again.degraded.is_empty(), "{again:?}");
        assert!(run(true).cache_stats.range_cache_hit);
        let _ = fs::remove_dir_all(&repo);
    }
}
