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
    let paths = std::collections::BTreeSet::from(["src/core.rs".to_string()]);
    let changed = dc_breaking_check::routes::ChangedFiles {
        paths: &paths,
        before: &|_| Ok(None),
    };
    assert!(
        dc_breaking_check::routes::evaluate_route_contracts(&repo, &store, changed, &cancel)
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

const CALLER: &str = "pub fn run_mid() {\n    compute(1)\n}\n";

/// `compute` in `src/core.rs` gets a new parameter, and `change` makes the rest
/// of the head after `setup` made the rest of the base. The one caller is
/// `run_mid` in `caller_file` of the head.
fn check_one_caller(
    caller_file: &str,
    setup: impl Fn(&Path),
    change: impl Fn(&Path),
) -> dc_breaking_check::BreakingCheckReport {
    let repo = init_repo();
    let commit = || {
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "x"]);
        run_git(&repo, &["rev-parse", "HEAD"])
    };
    write_file(&repo, "src/core.rs", "pub fn compute(x: i32) {}\n");
    setup(&repo);
    let base_sha = commit();
    write_file(&repo, "src/core.rs", "pub fn compute(x: i32, y: i32) {}\n");
    change(&repo);
    let head_sha = commit();
    let store_path = repo.join(".git/devmap.sqlite");
    let caller = format!("{caller_file}::run_mid");
    let edge = (
        caller_file,
        "src/core.rs",
        caller.as_str(),
        "src/core.rs::compute",
        1.0,
    );
    seed_generation_with_edges(&store_path, &head_sha, &[edge]);
    let store = Store::open(&store_path).unwrap();
    let opts = BreakingCheckOptions {
        include_routes: false,
        ..BreakingCheckOptions::default()
    };
    let run = || check_range(&repo, &store, &base_sha, &head_sha, &opts);
    let report = run();
    assert_eq!(
        run().cache_stats.range_cache_hit,
        report.degraded.is_empty(),
        "{report:?}"
    );
    let _ = fs::remove_dir_all(&repo);
    report
}

/// How git is configured to show a diff, and how a file is named, do not decide
/// whether a caller counts as updated.
#[test]
fn changed_lines_are_attributed_whatever_the_git_configuration() {
    let config: &[(&str, &[&str], &str)] = &[
        ("plain", &[], ""),
        ("noprefix", &["diff.noprefix", "true"], ""),
        ("mnemonic", &["diff.mnemonicPrefix", "true"], ""),
        ("external", &["diff.external", "true"], ""),
        ("textconv", &["diff.x.textconv", "true"], "*.rs diff=x\n"),
        ("binary driver", &["diff.x.binary", "true"], "*.rs diff=x\n"),
        ("no renames", &["diff.renames", "false"], ""),
        ("-diff", &[], "*.rs -diff\n"),
    ];
    let mut names = vec!["src/mid.rs", "src/appelé.rs", "src/my mid.rs"];
    if cfg!(unix) {
        names.extend(["src/q\"mid.rs", "src/t\tmid.rs"]);
    }
    for (what, setting, attributes) in config {
        // Each setting with an ordinary name, each name with git as it comes.
        let names = if *what == "plain" {
            &names[..]
        } else {
            &names[..1]
        };
        for &name in names {
            for renamed in [false, true] {
                for (head, updated) in [
                    (format!("// start\n\n{CALLER}"), 0),
                    (CALLER.replace("(1)", "(1, 2)"), 1),
                ] {
                    let before = if renamed { "src/before.rs" } else { name };
                    // Enough other lines for git to see the rename.
                    let rest: String = (0..20).map(|i| format!("// {i}\n")).collect();
                    let report = check_one_caller(
                        name,
                        |repo| {
                            if !setting.is_empty() {
                                run_git(repo, &[&["config"], *setting].concat());
                            }
                            write_file(repo, ".gitattributes", attributes);
                            write_file(repo, before, &format!("{rest}{CALLER}"));
                        },
                        |repo| {
                            fs::remove_file(repo.join(before)).unwrap();
                            write_file(repo, name, &format!("{rest}{head}"));
                        },
                    );
                    let case = format!("{what} {name} renamed={renamed} {report:?}");
                    assert!(report.degraded.is_empty(), "{case}");
                    assert_eq!(report.updated_callers_count, updated, "{case}");
                    assert_eq!(report.blocking_count, 1 - updated, "{case}");
                }
            }
        }
    }
}

/// Two files moved and edited, more than the configured rename limit, are still
/// renames, and hunks the configuration would join do not cover what is between.
#[test]
fn a_rename_limit_or_joined_hunks_do_not_make_a_caller_updated() {
    let pad = |what: &str| -> String { (0..20).map(|i| format!("// {what} {i}\n")).collect() };
    let report = check_one_caller(
        "src/new/mid2.rs",
        |repo| {
            run_git(repo, &["config", "diff.renameLimit", "1"]);
            run_git(repo, &["config", "diff.interHunkContext", "99"]);
            for name in ["mid", "other"] {
                let body = if name == "mid" { CALLER } else { "" };
                write_file(
                    repo,
                    &format!("src/{name}.rs"),
                    &format!("{}{body}fn end() {{}}\n{}", pad(name), pad("end")),
                );
            }
        },
        |repo| {
            for name in ["mid", "other"] {
                let old = repo.join(format!("src/{name}.rs"));
                let text = fs::read_to_string(&old).unwrap();
                fs::remove_file(old).unwrap();
                write_file(
                    repo,
                    &format!("src/new/{name}2.rs"),
                    &format!("// first\n{text}// last\n"),
                );
            }
        },
    );
    assert!(report.degraded.is_empty(), "{report:?}");
    assert_eq!(report.updated_callers_count, 0, "{report:?}");
    assert_eq!(report.blocking_count, 1, "{report:?}");
}

/// A name declared twice is updated when either declaration was edited.
#[test]
fn a_caller_declared_twice_is_updated_by_an_edit_to_either_declaration() {
    let getter = "@property\ndef run_mid():\n    return compute(1)\n\n\n".to_string();
    let setter = "@run_mid.setter\ndef run_mid(v):\n    other(v)\n";
    let rest: String = (0..20).map(|i| format!("# {i}\n")).collect();
    for before in ["src/mid.py", "src/before.py"] {
        for (head, updated) in [(getter.clone(), 0), (getter.replace("(1)", "(1, 2)"), 1)] {
            let report = check_one_caller(
                "src/mid.py",
                |repo| write_file(repo, before, &format!("{rest}{getter}{setter}")),
                |repo| {
                    fs::remove_file(repo.join(before)).unwrap();
                    write_file(
                        repo,
                        "src/mid.py",
                        &format!("# start\n{rest}{head}{setter}"),
                    );
                },
            );
            assert_eq!(report.updated_callers_count, updated, "{before} {report:?}");
            assert_eq!(report.blocking_count, 1 - updated, "{before} {report:?}");
        }
    }
}

/// A file that was only moved, or only made executable, has no changed line,
/// and neither it nor the other files of an ordinary range degrade the check.
#[test]
fn an_ordinary_range_is_whole_and_a_pure_rename_updates_no_caller() {
    for renamed in [true, false] {
        let head = if renamed {
            "src/moved.rs"
        } else {
            "src/mid.rs"
        };
        let report = check_one_caller(
            head,
            |repo| {
                write_file(repo, "src/mid.rs", CALLER);
                write_file(repo, "src/gone.rs", "pub fn gone() {}\n");
                write_file(repo, "src/zero.rs", "// \0 a\n");
                write_file(repo, "logo.png", "\0 a\n");
                let commit = "1".repeat(40);
                let link = format!("160000,{commit},sub.rs");
                fs::create_dir(repo.join("sub.rs")).unwrap();
                run_git(repo, &["update-index", "--add", "--cacheinfo", &link]);
            },
            |repo| {
                if renamed {
                    run_git(repo, &["mv", "src/mid.rs", head]);
                } else {
                    run_git(repo, &["update-index", "--chmod=+x", head]);
                    run_git(repo, &["config", "core.fileMode", "false"]);
                }
                fs::remove_file(repo.join("src/gone.rs")).unwrap();
                write_file(repo, "src/zero.rs", "// \0 b\n");
                write_file(repo, "logo.png", "\0 b\n");
                write_file(repo, "src/empty.rs", "");
                write_file(repo, "src/new.rs", "pub fn new() {}\n");
                let link = format!("160000,{},sub.rs", "2".repeat(40));
                run_git(repo, &["update-index", "--cacheinfo", &link]);
            },
        );
        assert!(report.degraded.is_empty(), "{report:?}");
        assert_eq!(report.updated_callers_count, 0, "{report:?}");
        assert_eq!(report.blocking_count, 1, "{report:?}");
    }
}

/// A backslash in a name is read as a separator, so git has no blob under the
/// path the index would give this file.
#[cfg(unix)]
#[test]
fn a_file_whose_changed_lines_cannot_be_determined_degrades_the_check() {
    for (name, indexed, shown) in [
        ("src\\mid.rs", "src/mid.rs", "src/mid.rs"),
        ("secrets\\mid.rs", "secrets/mid.rs", "secret_path"),
    ] {
        let report = check_one_caller(
            indexed,
            |repo| write_file(repo, name, CALLER),
            |repo| write_file(repo, name, &format!("// start\n\n{CALLER}")),
        );
        assert_eq!(report.verdict, BreakingVerdict::Degraded, "{report:?}");
        assert_eq!(report.degraded.len(), 1, "{report:?}");
        assert_eq!(report.degraded[0].code, "git_diff_failed");
        assert_eq!(report.degraded[0].path.as_deref(), Some(shown));
        assert!(!report.degraded[0].message.contains("mid.rs"));
    }
}

/// Worktrees share one cache, and each new index starts at generation 1. After
/// an upgrade the same files can hold a caller the old resolver missed.
#[test]
fn a_cached_verdict_is_not_served_for_an_index_of_another_resolver() {
    let (repo, _, base_sha) = repo_with_one_caller("src/mid.rs");
    let cache = Store::open(repo.join("cache.sqlite")).unwrap();
    let opts = BreakingCheckOptions {
        include_routes: false,
        ..BreakingCheckOptions::default()
    };
    let check = |name: &str, epoch: &str, edges: &[(&str, &str, &str, &str, f32)]| {
        let path = repo.join(name);
        seed_generation_with_edges(&path, "HEAD", edges);
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE generations SET analysis_json = json_object('resolver_epoch', ?1)",
                [epoch],
            )
            .unwrap();
        let store = Store::open(&path).unwrap();
        let cancel = Cancel::new();
        let cache = Some(&cache);
        let report =
            check_range_cancellable(&repo, &store, cache, &base_sha, "HEAD", &opts, &cancel);
        (report.verdict, report.cache_stats.range_cache_hit)
    };
    let edge = (
        "src/mid.rs",
        "src/core.rs",
        "src/mid.rs::run_mid",
        "src/core.rs::compute",
        1.0,
    );
    assert_eq!(
        check("old.sqlite", "1", &[]),
        (BreakingVerdict::Pass, false)
    );
    assert_eq!(
        check("same.sqlite", "1", &[]),
        (BreakingVerdict::Pass, true)
    );
    assert_eq!(
        check("new.sqlite", "2", &[edge]),
        (BreakingVerdict::Blocking, false)
    );
    let _ = fs::remove_dir_all(&repo);
}

/// Another version of the extractor can read other declarations from the same
/// text. Rows used to be keyed by the bare mode.
#[test]
fn cached_declarations_of_another_extractor_version_are_not_served() {
    use dc_breaking_check::extract::{active_extractor_mode, content_sha256, extract_file_decls};
    let store = Store::open_in_memory().unwrap();
    let text = "pub fn compute(x: i32) {}\n";
    let mode = active_extractor_mode();
    for other in [mode.to_string(), format!("{mode};0.0.1:extract-v1")] {
        assert!(store
            .put_breaking_file_decls("a.rs", &content_sha256(text), &other, "[]")
            .unwrap());
    }
    let (decls, hit) = extract_file_decls(&store, "a.rs", text, true);
    assert_eq!((decls.len(), hit), (1, false));
    assert_eq!(
        extract_file_decls(&store, "a.rs", text, true),
        (decls, true)
    );
}
