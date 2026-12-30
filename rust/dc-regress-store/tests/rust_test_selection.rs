//! Integration tests for shared Rust test selection in `dc-regress-store`.
//!
//! Verifies:
//! 1. Per-file `DEEP_WALK` fallback runs for each changed Rust file whose base
//!    walk at `depth` yielded zero tests, even when another changed file in the
//!    same query already has a shallow test.
//! 2. `StoreGraph::affected_tests` and `affected_tests_with_rust_selection` return
//!    identical widened Rust test sets (with provenance reasons) and exclude
//!    out-of-workspace crates like `examples/demo_trycmd`.

use std::path::Path;
use std::process::Command;

use dc_regress::{AffectedTestReason, CodeGraph};
use dc_regress_store::{affected_tests_with_rust_selection, StoreGraph};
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
    let db_path = repo.join(".devmap/codeintel/devmap.sqlite");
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

    // `affected_tests_with_rust_selection` (used by `devmap affected`, daemon, MCP) must match.
    let affected_report = affected_at_depth(&store, &repo, &seeds, 40_000, 2);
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

    let affected_report = affected_at_depth(&store, &repo, &seeds, 40_000, 3);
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

/// `devmap affected`'s answer for `seeds` at `budget` tokens.
fn affected_at_depth(
    store: &Store,
    repo: &Path,
    seeds: &[String],
    budget: u32,
    depth: usize,
) -> devmap_query::AffectedTestsReport {
    affected_tests_with_rust_selection(
        &StoreQueryEngine::new(store),
        store,
        None,
        Some(repo),
        seeds,
        budget,
        0.0,
        depth,
        None,
    )
    .expect("affected_tests")
}

/// The selected tests are cut to the budget with the rest of the list, and a
/// test the walk reached is never counted again under a selection reason.
#[test]
fn selected_tests_are_ranked_and_cut_with_the_walked_ones() {
    let repo = testdir::create("selection-budget");
    for dir in ["crates/core/src", "crates/tool/src", "crates/tool/tests"] {
        std::fs::create_dir_all(repo.join(dir)).unwrap();
    }
    let write = |path: &str, text: &str| std::fs::write(repo.join(path), text).unwrap();
    write("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n");
    write(
        "crates/core/Cargo.toml",
        "[package]\nname = \"core_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write("crates/core/src/lib.rs", "pub fn leaf() -> i32 { 1 }\n");
    write(
        "crates/core/src/leaf_test.rs",
        "use crate::leaf;\n#[test]\nfn uses_leaf() { let _ = leaf(); }\n",
    );
    write(
        "crates/tool/Cargo.toml",
        "[package]\nname = \"tool\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ncore_lib = { path = \"../core\" }\n",
    );
    write("crates/tool/src/main.rs", "fn main() {}\n");
    let mut files = vec![
        "crates/core/src/lib.rs".to_string(),
        "crates/core/src/leaf_test.rs".to_string(),
        "crates/tool/src/main.rs".to_string(),
    ];
    for i in 0..20 {
        let path = format!("crates/tool/tests/t{i:02}.rs");
        write(&path, "#[test]\nfn runs() {}\n");
        files.push(path);
    }
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "base"]);
    let files: Vec<&str> = files.iter().map(String::as_str).collect();
    let store = build_store(&repo, &files);
    let seeds = vec!["crates/core/src/lib.rs::leaf".to_string()];

    let whole = affected_at_depth(&store, &repo, &seeds, 40_000, 3);
    assert_eq!(whole.tests.total, 21, "{:?}", whole.tests.items);
    assert!(!whole.tests.truncated);
    for budget in [0, 100, 300] {
        let cut = affected_at_depth(&store, &repo, &seeds, budget, 3);
        assert_eq!(cut.tests.total, whole.tests.total, "budget {budget}");
        assert!(
            cut.tests.shown < whole.tests.total,
            "budget {budget}: {:?}",
            cut.tests
        );
        assert!(
            cut.tests.truncated && cut.completeness.truncated,
            "budget {budget}"
        );
        assert_eq!(
            cut.tests.hidden,
            cut.tests.total - cut.tests.shown,
            "budget {budget}"
        );
        assert!(
            cut.tests.tokens_used <= budget,
            "budget {budget}: {:?}",
            cut.tests
        );
        for test in &cut.tests.items {
            let full = whole.tests.items.iter().find(|t| t.path == test.path);
            assert_eq!(
                full.map(|t| (&t.reason, t.depth)),
                Some((&test.reason, test.depth)),
                "budget {budget}: {}",
                test.path
            );
        }
    }
}

/// In a stacked lane both surfaces read manifests at the lane's own HEAD, not at
/// the commit the base generation was built from.
#[test]
fn a_stacked_lane_gets_the_same_selection_from_blast_and_affected() {
    let root = testdir::create("stacked-selection-parity");
    let repo = root.join("anchor");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"lane_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(repo.join("src/lib.rs"), "pub fn leaf() -> i32 { 1 }\n").unwrap();
    std::fs::write(repo.join("src/main.rs"), "fn main() {}\n").unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "base"]);
    drop(build_store(
        &repo,
        &["Cargo.toml", "src/lib.rs", "src/main.rs"],
    ));

    // The binary's integration test exists only in the lane's commit.
    let lane = root.join("lane");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "lane",
            lane.to_str().unwrap(),
        ],
    );
    devmap_query::provision_stacked_worktree(&repo, &lane).unwrap();
    std::fs::create_dir_all(lane.join("tests")).unwrap();
    std::fs::write(lane.join("tests/cli.rs"), "#[test]\nfn runs() {}\n").unwrap();
    git(&lane, &["add", "tests"]);
    git(&lane, &["commit", "-q", "-m", "add cli test"]);
    let mut stacked = devmap_query::StackedStore::open(&lane).unwrap();
    stacked.sync_worktree().unwrap();

    let seeds = vec!["src/lib.rs::leaf".to_string()];
    let (blast_tests, _) = StoreGraph::from_stacked(&stacked)
        .unwrap()
        .affected_tests(&seeds, 3);
    let engine = StoreQueryEngine::new(stacked.base_store()).with_stacked(Some(&stacked));
    let report = affected_tests_with_rust_selection(
        &engine,
        stacked.base_store(),
        Some(&stacked),
        Some(stacked.worktree_root()),
        &seeds,
        40_000,
        0.0,
        3,
        None,
    )
    .expect("affected_tests");

    let blast_paths: Vec<&str> = blast_tests.iter().map(|t| t.path.as_str()).collect();
    let affected_paths: Vec<&str> = report.tests.items.iter().map(|t| t.path.as_str()).collect();
    assert_eq!(blast_paths, ["tests/cli.rs"], "{:?}", report.tests);
    assert_eq!(affected_paths, blast_paths);
}

/// A change that lands in no symbol still changed its crate: the binary's
/// integration tests and the file's inline tests are selected for it.
#[test]
fn a_change_outside_every_symbol_still_selects_the_rust_tests() {
    let repo = testdir::create("unattributed-selection");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir_all(repo.join("tests")).unwrap();
    std::fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let main = |import: &str| {
        format!(
            "use std::{import} as _;\n\nfn main() {{}}\n\n\
             #[cfg(test)]\nmod tests {{\n    #[test]\n    fn unit() {{}}\n}}\n"
        )
    };
    std::fs::write(repo.join("src/main.rs"), main("fmt::Write")).unwrap();
    std::fs::write(repo.join("tests/cli.rs"), "#[test]\nfn runs() {}\n").unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "base"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    std::fs::write(repo.join("src/main.rs"), main("io::Write")).unwrap();
    git(&repo, &["commit", "-q", "-am", "swap the import"]);
    let head = git(&repo, &["rev-parse", "HEAD"]);

    let store = build_store(&repo, &["src/main.rs", "tests/cli.rs"]);
    let graph = StoreGraph::new(&store, &repo).expect("StoreGraph");
    let report = dc_regress::blast(&repo, &graph, &base, &head, 3);

    assert!(report.seeds.is_empty(), "{:?}", report.seeds);
    let paths: Vec<&str> = report.tests.iter().map(|t| t.path.as_str()).collect();
    assert_eq!(paths, ["src/main.rs", "tests/cli.rs"], "{report:#?}");
    assert!(!report.complete, "the change is still unattributed");
}

include!("../../testsupport/scratch.rs");
