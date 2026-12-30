//! Integration tests for shared Rust test selection in `dc-regress-store`.
//!
//! Verifies:
//! 1. Per-file `DEEP_WALK` fallback runs for each changed Rust file whose base
//!    walk at `depth` yielded zero tests, even when another changed file in the
//!    same query already has a shallow test.
//! 2. `StoreGraph::affected_tests` and `widen_affected_tests_report` return
//!    identical widened Rust test sets (with provenance reasons) and exclude
//!    out-of-workspace crates like `examples/demo_trycmd`.

use std::path::Path;
use std::process::Command;

use dc_regress::{AffectedTestReason, CodeGraph};
use dc_regress_store::{widen_affected_tests_report, StoreGraph};
use devmap_query::StoreQueryEngine;
use devmap_store::{GenerationWriteOpts, Store};

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(repo)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn build_store(repo: &Path, rs_files: &[&str]) -> Store {
    let db_path = repo.join(".devmap/index.sqlite");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let store = Store::open(&db_path).expect("open store");
    let head = git(repo, &["rev-parse", "HEAD"]);
    let extractions: Vec<devmap_extract::Extraction> = rs_files
        .iter()
        .map(|rel| {
            let text = std::fs::read_to_string(repo.join(rel)).expect("read rs file");
            devmap_extract::extract_file(rel, &text)
        })
        .collect();
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).expect("resolve");
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    store
        .save_generation_with_metadata(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                repo_root: Some(repo.to_string_lossy().into_owned()),
                ..Default::default()
            },
            &head,
        )
        .expect("save generation");
    store
}

#[test]
fn per_file_deep_walk_not_suppressed_by_another_changed_file_with_shallow_test() {
    let repo = testdir::create("per-file-deep-walk");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir_all(repo.join("tests")).unwrap();
    std::fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"deepdemo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    // File A has a direct shallow test (depth 1).
    std::fs::write(repo.join("src/a.rs"), "pub fn leaf_a() -> i32 { 1 }\n").unwrap();
    std::fs::write(
        repo.join("src/a_test.rs"),
        "use crate::a::leaf_a;\n#[test]\nfn calls_a() { let _ = leaf_a(); }\n",
    )
    .unwrap();
    // File B is reached only through a 4-hop cross-file call chain (depth > 2, <= DEEP_WALK=16).
    std::fs::write(repo.join("src/b.rs"), "pub fn leaf_b() -> i32 { 2 }\n").unwrap();
    std::fs::write(
        repo.join("src/h1.rs"),
        "use crate::b::leaf_b;\npub fn hop1() -> i32 { leaf_b() }\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("src/h2.rs"),
        "use crate::h1::hop1;\npub fn hop2() -> i32 { hop1() }\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("src/h3.rs"),
        "use crate::h2::hop2;\npub fn hop3() -> i32 { hop2() }\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("src/lib.rs"),
        "pub mod a;\npub mod b;\npub mod h1;\npub mod h2;\npub mod h3;\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("src/b_test.rs"),
        "use crate::h3::hop3;\n#[test]\nfn calls_b_deep() { let _ = hop3(); }\n",
    )
    .unwrap();

    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "base"]);

    let store = build_store(
        &repo,
        &[
            "src/a.rs",
            "src/b.rs",
            "src/h1.rs",
            "src/h2.rs",
            "src/h3.rs",
            "src/lib.rs",
            "src/a_test.rs",
            "src/b_test.rs",
        ],
    );
    let graph = StoreGraph::new(&store, &repo).expect("StoreGraph");

    // Ask at depth=2 with seeds from BOTH src/a.rs and src/b.rs.
    // src/a.rs reaches src/a_test.rs at depth 1; src/b.rs needs DEEP_WALK (> 2).
    let seeds = vec![
        "src/a.rs::leaf_a".to_string(),
        "src/b.rs::leaf_b".to_string(),
    ];
    let (tests, _) = graph.affected_tests(&seeds, 2);

    assert!(
        tests
            .iter()
            .any(|t| t.path == "src/a_test.rs" && t.reason.is_none()),
        "expected shallow src/a_test.rs without widened reason: {tests:?}"
    );
    assert!(
        tests
            .iter()
            .any(|t| t.path == "src/b_test.rs" && t.reason == Some(AffectedTestReason::DeepWalk)),
        "expected per-file DEEP_WALK to find src/b_test.rs even though src/a_test.rs was found at depth 2: {tests:?}"
    );

    // `widen_affected_tests_report` (used by `devmap affected`, daemon, MCP) must match.
    let engine = StoreQueryEngine::new(&store);
    let mut affected_report = engine
        .affected_tests_with_cursor(&seeds, 40_000, 0.0, 2, None)
        .expect("affected_tests");
    widen_affected_tests_report(&store, None, &repo, 2, 0.0, &mut affected_report);
    assert!(
        affected_report
            .tests
            .items
            .iter()
            .any(|t| t.path == "src/b_test.rs" && t.reason.as_deref() == Some("deep_walk")),
        "expected affected_tests to also find src/b_test.rs via deep_walk: {:?}",
        affected_report.tests.items
    );
}

#[test]
fn store_graph_and_affected_report_share_widening_and_exclude_out_of_workspace_crates() {
    let repo = testdir::create("workspace-boundary-parity");
    for dir in [
        "crates/snapbox/src",
        "crates/trycmd/src",
        "crates/trycmd/tests",
        "examples/demo_trycmd/src",
        "examples/demo_trycmd/tests",
    ] {
        std::fs::create_dir_all(repo.join(dir)).unwrap();
    }
    std::fs::write(
        repo.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"examples/demo_trycmd\"]\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("crates/snapbox/Cargo.toml"),
        "[package]\nname = \"snapbox\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("crates/snapbox/src/lib.rs"),
        "pub fn check() -> bool { true }\n#[cfg(test)]\nmod tests { #[test] fn unit() { assert!(super::check()); } }\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("crates/trycmd/Cargo.toml"),
        "[package]\nname = \"trycmd\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nsnapbox = { path = \"../snapbox\" }\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("crates/trycmd/src/main.rs"),
        "fn main() { let _ = snapbox::check(); }\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("crates/trycmd/tests/cli.rs"),
        "#[test]\nfn runs_cli() {}\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("examples/demo_trycmd/Cargo.toml"),
        "[workspace]\n[package]\nname = \"demo_trycmd\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nsnapbox = { path = \"../../crates/snapbox\" }\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("examples/demo_trycmd/src/main.rs"),
        "fn main() {}\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("examples/demo_trycmd/tests/demo.rs"),
        "#[test]\nfn broken_example() {}\n",
    )
    .unwrap();

    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "base"]);

    let store = build_store(
        &repo,
        &[
            "crates/snapbox/src/lib.rs",
            "crates/trycmd/src/main.rs",
            "crates/trycmd/tests/cli.rs",
            "examples/demo_trycmd/src/main.rs",
            "examples/demo_trycmd/tests/demo.rs",
        ],
    );
    let graph = StoreGraph::new(&store, &repo).expect("StoreGraph");
    let seeds = vec!["crates/snapbox/src/lib.rs::check".to_string()];

    let (blast_tests, _) = graph.affected_tests(&seeds, 3);
    let blast_paths: Vec<&str> = blast_tests.iter().map(|t| t.path.as_str()).collect();
    assert!(
        blast_paths.contains(&"crates/snapbox/src/lib.rs"),
        "expected inline test in snapbox: {blast_tests:?}"
    );
    assert!(
        blast_paths.contains(&"crates/trycmd/tests/cli.rs"),
        "expected in-workspace binary integration test: {blast_tests:?}"
    );
    assert!(
        !blast_paths.contains(&"examples/demo_trycmd/tests/demo.rs"),
        "out-of-workspace example crate must be excluded: {blast_tests:?}"
    );

    let engine = StoreQueryEngine::new(&store);
    let mut affected_report = engine
        .affected_tests_with_cursor(&seeds, 40_000, 0.0, 3, None)
        .expect("affected_tests");
    widen_affected_tests_report(&store, None, &repo, 3, 0.0, &mut affected_report);
    let affected_paths: Vec<&str> = affected_report
        .tests
        .items
        .iter()
        .map(|t| t.path.as_str())
        .collect();
    assert_eq!(
        blast_paths, affected_paths,
        "blast and affected must return identical widened Rust test sets"
    );
}

include!("../../testsupport/scratch.rs");
