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
use std::sync::atomic::{AtomicU32, Ordering};

use dc_regress::{AffectedTestReason, CodeGraph};
use dc_regress_store::{widen_affected_tests_report, StoreGraph};
use devmap_query::{Cancel, QueryCancelled, StoreQueryEngine};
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

    // `widen_affected_tests_report` (used by `devmap affected`, daemon, MCP) must match.
    let affected_report = ask(&StoreQueryEngine::new(&store), &repo, &seeds, 40_000, 2);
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

    let affected_report = ask(&StoreQueryEngine::new(&store), &repo, &seeds, 40_000, 3);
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

/// `cli` runs `core`; both are standalone packages. Extra files are written
/// before the commit. Returns the repository and its files, `Cargo.toml`s
/// included, as an index holds them.
fn core_and_cli(tag: &str, below: &str) -> (std::path::PathBuf, std::path::PathBuf, Vec<String>) {
    let top = testdir::create(tag);
    let root = top.join(below);
    let files = [
        ("core/Cargo.toml", "[package]\nname = \"core1\"\n"),
        ("core/src/lib.rs", "pub fn answer() -> u32 { 42 }\n"),
        (
            "cli/Cargo.toml",
            "[package]\nname = \"cli\"\n[dependencies]\ncore1 = { path = \"../core\" }\n",
        ),
        ("cli/src/main.rs", "fn main() {}\n"),
        ("cli/tests/e2e.rs", "#[test]\nfn runs_cli() {}\n"),
    ];
    for (path, text) in files {
        write(&root, path, text);
    }
    git(&top, &["init", "-q"]);
    git(&top, &["add", "."]);
    git(&top, &["commit", "-q", "-m", "base"]);
    let paths = files.iter().map(|(path, _)| path.to_string()).collect();
    (top, root, paths)
}

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn affected(
    root: &Path,
    files: &[String],
    target: &str,
    budget: u32,
) -> devmap_query::AffectedTestsReport {
    let files: Vec<&str> = files.iter().map(String::as_str).collect();
    let store = build_store(root, &files);
    let engine = StoreQueryEngine::new(&store);
    ask(&engine, root, &[target.to_string()], budget, 3)
}

/// `devmap affected`'s answer from `engine`.
fn ask(
    engine: &StoreQueryEngine<'_>,
    root: &Path,
    targets: &[String],
    budget: u32,
    depth: usize,
) -> devmap_query::AffectedTestsReport {
    let mut report = engine
        .affected_tests_with_cursor(targets, budget, 0.0, depth, None)
        .expect("affected_tests");
    widen_affected_tests_report(engine, Some(root), budget, depth, 0.0, &mut report)
        .expect("not cancelled");
    report
}

/// Widening gaps, leaving out what the walk itself says about its answer.
fn widening_gaps(report: &devmap_query::AffectedTestsReport) -> Vec<String> {
    report
        .tests
        .honesty
        .caveats
        .iter()
        .map(|caveat| caveat.message().to_string())
        .filter(|message| message.contains("rust "))
        .collect()
}

fn paths(report: &devmap_query::AffectedTestsReport) -> Vec<&str> {
    report.tests.items.iter().map(|t| t.path.as_str()).collect()
}

/// `affected` describes the indexed working tree: a file added since the last
/// commit is in it, whether it is the target or a test.
#[test]
fn affected_sees_uncommitted_files() {
    let (_top, root, mut files) = core_and_cli("affected-uncommitted", "");
    write(
        &root,
        "core/src/new.rs",
        "pub fn new() {}\n#[cfg(test)]\nmod t {}\n",
    );
    write(&root, "cli/tests/new.rs", "#[test]\nfn fresh() {}\n");
    write(&root, "tool/src/main.rs", "fn main() {}\n");
    write(&root, "tool/tests/tool.rs", "#[test]\nfn t() {}\n");
    write(
        &root,
        "tool/Cargo.toml",
        "[package]\nname = \"tool\"\n[dependencies]\ncore1 = { path = \"../core\" }\n",
    );
    for path in [
        "core/src/new.rs",
        "cli/tests/new.rs",
        "tool/src/main.rs",
        "tool/tests/tool.rs",
        "tool/Cargo.toml",
    ] {
        files.push(path.to_string());
    }
    let report = affected(&root, &files, "core/src/new.rs", 40_000);
    assert_eq!(
        paths(&report),
        [
            "core/src/new.rs",
            "cli/tests/e2e.rs",
            "cli/tests/new.rs",
            "tool/tests/tool.rs"
        ]
    );
    assert_eq!(widening_gaps(&report), Vec::<String>::new());
}

/// A deleted test cannot be run, though the commit still has it.
#[test]
fn affected_leaves_out_a_test_deleted_from_the_working_tree() {
    let (_top, root, mut files) = core_and_cli("affected-deleted", "");
    std::fs::remove_file(root.join("cli/tests/e2e.rs")).unwrap();
    files.retain(|path| path != "cli/tests/e2e.rs");
    let report = affected(&root, &files, "core/src/lib.rs", 40_000);
    assert_eq!(paths(&report), Vec::<&str>::new());
}

/// Paths in an index rooted below the repository are relative to that root.
#[test]
fn affected_answers_for_an_index_rooted_in_a_subdirectory() {
    let (_top, root, files) = core_and_cli("affected-subdirectory", "rust");
    let report = affected(&root, &files, "core/src/lib.rs", 40_000);
    assert_eq!(paths(&report), ["cli/tests/e2e.rs"]);
    assert_eq!(widening_gaps(&report), Vec::<String>::new());
}

/// Everything needed is in the index, so git's silence is no gap; a target that
/// cannot be read is one.
#[test]
fn affected_needs_no_git_but_names_a_file_it_cannot_read() {
    let (top, root, files) = core_and_cli("affected-without-git", "");
    let store = build_store(&root, &files.iter().map(String::as_str).collect::<Vec<_>>());
    std::fs::rename(top.join(".git"), top.join("not-git")).unwrap();
    let engine = StoreQueryEngine::new(&store);
    let targets = ["core/src/lib.rs".to_string()];
    let report = ask(&engine, &root, &targets, 40_000, 3);
    assert_eq!(paths(&report), ["cli/tests/e2e.rs"]);
    assert_eq!(widening_gaps(&report), Vec::<String>::new());

    std::fs::remove_file(root.join("core/src/lib.rs")).unwrap();
    let gaps = widening_gaps(&ask(&engine, &root, &targets, 40_000, 3));
    assert!(
        gaps.iter().any(|gap| gap.contains("core/src/lib.rs")),
        "{gaps:?}"
    );
}

/// Added tests spend the same budget as the rest. When the walk's own list was
/// already cut, the whole of it is counted, and nothing is counted twice.
#[test]
fn widened_tests_stay_within_the_affected_budget() {
    let (_top, root, mut files) = core_and_cli("affected-budget", "");
    write(&root, "cli/src/run.rs", "pub fn go() {}\n");
    files.push("cli/src/run.rs".to_string());
    let mut manifest = std::fs::read_to_string(root.join("cli/Cargo.toml")).unwrap();
    for i in 0..30 {
        // Calls the change, so the walk finds it. The first twenty are test
        // targets too, so the manifests find those again.
        let walked = format!("cli/src/t{i:02}_test.rs");
        write(
            &root,
            &walked,
            "use crate::run::go;\n#[test]\nfn t() { go(); }\n",
        );
        if i < 20 {
            manifest.push_str(&format!("[[test]]\npath = \"src/t{i:02}_test.rs\"\n"));
        }
        let run = format!("cli/tests/t{i:02}.rs");
        write(&root, &run, "#[test]\nfn t() {}\n");
        files.extend([walked, run]);
    }
    write(&root, "cli/Cargo.toml", &manifest);
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "tests"]);

    let whole = affected(&root, &files, "cli/src/run.rs", 40_000);
    assert!(!whole.tests.truncated);
    assert_eq!(whole.tests.total, 61);
    let walked = whole.tests.items.iter().filter(|t| t.reason.is_none());
    assert_eq!(walked.count(), 30, "{:?}", whole.tests.items);

    let cut = affected(&root, &files, "cli/src/run.rs", 200);
    assert!(cut.tests.truncated && cut.completeness.truncated);
    assert!(cut.tests.tokens_used <= 100, "{}", cut.tests.tokens_used);
    assert_eq!(cut.tests.shown as usize, cut.tests.items.len());
    assert_eq!(cut.tests.total, 61);
    assert_eq!(cut.tests.shown + cut.tests.hidden, cut.tests.total);
    assert_eq!(paths(&cut), paths(&whole)[..cut.tests.items.len()]);
}

/// `blast` must not call an empty list complete here either.
#[test]
fn blast_selects_across_crates_without_a_workspace() {
    let (_top, root, files) = core_and_cli("blast-no-workspace", "");
    let store = build_store(&root, &files.iter().map(String::as_str).collect::<Vec<_>>());
    let graph = StoreGraph::new(&store, &root).expect("StoreGraph");
    let (tests, _) = graph.affected_tests(&["core/src/lib.rs::answer".to_string()], 3);
    let found: Vec<&str> = tests.iter().map(|t| t.path.as_str()).collect();
    assert_eq!(found, ["cli/tests/e2e.rs"]);
}

/// The files `blast` selects for the last commit of `root`, and its report.
fn blast_last_commit(
    root: &Path,
    files: &[String],
) -> (
    Vec<(String, Option<AffectedTestReason>)>,
    dc_regress::BlastReport,
) {
    let files: Vec<&str> = files.iter().map(String::as_str).collect();
    let store = build_store(root, &files);
    let graph = StoreGraph::new(&store, root).expect("StoreGraph");
    let base = git(root, &["rev-parse", "HEAD~1"]);
    let head = git(root, &["rev-parse", "HEAD"]);
    let report = dc_regress::blast(root, &graph, &base, &head, 3);
    let tests = report
        .tests
        .iter()
        .map(|test| (test.path.clone(), test.reason))
        .collect();
    (tests, report)
}

const INLINE: &str = "\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn unit() {}\n}\n";

/// A change that lands in no symbol still changed its crate: the file's inline
/// tests and the integration tests of the binary are selected for it.
#[test]
fn a_change_outside_every_symbol_still_selects_the_rust_tests() {
    let (_top, root, files) = core_and_cli("blast-no-seed", "");
    let main = |import: &str| format!("use std::{import} as _;\n\nfn main() {{}}\n{INLINE}");
    write(&root, "cli/src/main.rs", &main("fmt::Write"));
    git(&root, &["commit", "-q", "-am", "before"]);
    write(&root, "cli/src/main.rs", &main("io::Write"));
    git(&root, &["commit", "-q", "-am", "swap the import"]);

    let (tests, report) = blast_last_commit(&root, &files);
    assert!(report.seeds.is_empty(), "{:?}", report.seeds);
    assert_eq!(
        tests,
        [
            (
                "cli/src/main.rs".to_string(),
                Some(AffectedTestReason::InlineTests)
            ),
            (
                "cli/tests/e2e.rs".to_string(),
                Some(AffectedTestReason::CargoBinaryIntegration)
            ),
        ],
        "{report:#?}"
    );
    assert!(!report.complete, "the change is still unattributed");
}

/// The symbol changed in one file does not speak for another file, of which only
/// a `use` line changed.
#[test]
fn a_file_changed_outside_every_symbol_is_selected_for_beside_a_seeded_one() {
    let (_top, root, mut files) = core_and_cli("blast-mixed", "");
    let lib = |answer: u32| format!("pub fn lone() -> u32 {{ {answer} }}\n");
    let main = |import: &str| format!("use std::{import} as _;\n\nfn main() {{}}\n{INLINE}");
    write(&root, "lone/Cargo.toml", "[package]\nname = \"lone\"\n");
    write(&root, "lone/src/lib.rs", &lib(1));
    write(&root, "cli/src/main.rs", &main("fmt::Write"));
    files.extend(["lone/Cargo.toml", "lone/src/lib.rs"].map(str::to_string));
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "before"]);
    write(&root, "lone/src/lib.rs", &lib(2));
    write(&root, "cli/src/main.rs", &main("io::Write"));
    git(&root, &["commit", "-q", "-am", "both"]);

    let (tests, report) = blast_last_commit(&root, &files);
    let seeds: Vec<&str> = report
        .seeds
        .iter()
        .map(|seed| seed.qualified_name.as_str())
        .collect();
    assert_eq!(seeds, ["lone/src/lib.rs::lone"]);
    let paths: Vec<&str> = tests.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(
        paths,
        ["cli/src/main.rs", "cli/tests/e2e.rs"],
        "{report:#?}"
    );
    assert!(report.complete, "nothing is left out now: {report:#?}");
}

/// A file that a commit removes or moves away has no inline tests to miss, and
/// the crate it left still has to be tested.
#[test]
fn a_removed_or_moved_file_selects_for_the_crate_it_left() {
    for moved in [false, true] {
        let tag = format!("blast-left-{moved}");
        let (_top, root, mut files) = core_and_cli(&tag, "");
        let old = "#[allow(dead_code)]\npub fn old() -> u32 { 7 }\n// one\n// two\n// three\n";
        write(&root, "core/src/old.rs", old);
        write(&root, "lone/Cargo.toml", "[package]\nname = \"lone\"\n");
        write(&root, "lone/src/lib.rs", "");
        files.extend(["lone/Cargo.toml", "lone/src/lib.rs"].map(str::to_string));
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "before"]);
        std::fs::remove_file(root.join("core/src/old.rs")).unwrap();
        if moved {
            write(&root, "lone/src/old.rs", old);
            files.push("lone/src/old.rs".to_string());
        }
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-q", "-m", "take it away"]);

        let (tests, report) = blast_last_commit(&root, &files);
        let paths: Vec<&str> = tests.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(paths, ["cli/tests/e2e.rs"], "moved: {moved}, {report:#?}");
        let said = format!("{:?}", report.unavailable);
        assert!(!said.contains("inline tests unknown"), "{said}");
    }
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
    let engine = StoreQueryEngine::new(&store);
    let seeds = vec!["crates/core/src/lib.rs::leaf".to_string()];

    let whole = ask(&engine, &repo, &seeds, 40_000, 3);
    assert_eq!(whole.tests.total, 21, "{:?}", whole.tests.items);
    assert!(!whole.tests.truncated);
    for budget in [0, 100, 300] {
        let cut = ask(&engine, &repo, &seeds, budget, 3);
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

/// In a stacked lane `blast` reads the lane's own HEAD and `affected` its working
/// tree, and neither reads the commit the base generation was built from.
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
    let report = ask(&engine, stacked.worktree_root(), &seeds, 40_000, 3);

    let blast_paths: Vec<&str> = blast_tests.iter().map(|t| t.path.as_str()).collect();
    let affected_paths: Vec<&str> = report.tests.items.iter().map(|t| t.path.as_str()).collect();
    assert_eq!(blast_paths, ["tests/cli.rs"], "{:?}", report.tests);
    assert_eq!(affected_paths, blast_paths);
}

/// Whoever asked has gone: the widening stops with the caller's own cancel, and
/// does not answer with a list that reads like a finished one.
#[test]
fn a_cancel_stops_the_widening() {
    let (_top, root, files) = core_and_cli("widening-cancelled", "");
    let store = build_store(&root, &files.iter().map(String::as_str).collect::<Vec<_>>());
    let targets = ["core/src/lib.rs".to_string()];
    let widen = |engine: &StoreQueryEngine<'_>, cancelled_first: bool| {
        let mut report = engine
            .affected_tests_with_cursor(&targets, 40_000, 0.0, 3, None)
            .expect("affected_tests");
        if cancelled_first {
            engine.cancel().cancel();
        }
        widen_affected_tests_report(engine, Some(&root), 40_000, 3, 0.0, &mut report)
    };
    assert_eq!(widen(&StoreQueryEngine::new(&store), false), Ok(()));

    // Gone before the widening began.
    let cancel = Cancel::new();
    let engine = StoreQueryEngine::new(&store).with_cancel(cancel.clone());
    assert_eq!(widen(&engine, true), Err(QueryCancelled));

    // Gone while it walked: the hook runs at the end of every engine query, and
    // the first one is the caller's.
    let cancel = Cancel::new();
    let queries = AtomicU32::new(0);
    let engine = StoreQueryEngine::new(&store)
        .with_cancel(cancel.clone())
        .with_interleave_hook(|| {
            if queries.fetch_add(1, Ordering::Relaxed) == 1 {
                cancel.cancel();
            }
        });
    assert_eq!(widen(&engine, false), Err(QueryCancelled));
}

/// An index that cannot say which commit it describes gives the rule nothing to
/// read, and that is said.
#[test]
fn blast_names_the_widening_it_skipped_for_want_of_a_commit() {
    // Below the repository's top there is no `.git` beside the index.
    for below in ["", "rust"] {
        let (_top, root, files) = core_and_cli(&format!("blast-no-commit-{below}"), below);
        let store = build_store(&root, &files.iter().map(String::as_str).collect::<Vec<_>>());
        let seeds = ["core/src/lib.rs::answer".to_string()];
        store.restamp_latest_head("unknown").expect("head");
        let graph = StoreGraph::new(&store, &root).expect("StoreGraph");
        let (tests, completeness) = graph.affected_tests(&seeds, 3);
        assert!(tests.is_empty(), "{tests:?}");
        let said = format!("{completeness:?}");
        assert!(
            completeness.is_incomplete() && said.contains("rust test widening skipped"),
            "{below:?}: {said}"
        );
    }
}

include!("../../testsupport/scratch.rs");
