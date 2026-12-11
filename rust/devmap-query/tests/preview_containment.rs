//! `preview` must not read files outside the indexed repository.
//!
//! The IPC surface takes `file` straight from the caller. Joined onto the
//! repository root with no traversal check — and used verbatim when absolute —
//! `{"cmd":"preview","file":"../other/secrets.py","content":""}` answers with
//! every symbol name and signature of any file the daemon's uid can read. The
//! containment rule is the one `daemon.rs::collect_pending_path` already
//! applies to watcher paths.

use devmap_extract::extract_file;
use devmap_query::StoreQueryEngine;
use devmap_query::PREVIEW_CALLER_MIN_CONFIDENCE;
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};
use std::path::{Path, PathBuf};

/// A scratch directory named for the test using it.
///
/// No `tempfile` dev-dependency exists in this workspace and this does not add
/// one; the convention here is a process-scoped path under the system temp dir,
/// with the test name in it because these run in parallel in one process.
fn scratch(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("devmap-preview-esc-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // macOS `temp_dir()` is a symlink (`/var` -> `/private/var`); the recorded
    // repo root is always canonical, so the fixture's must be too.
    dir.canonicalize().unwrap()
}

const LIB: &str = "def compute(rows):\n    return sum(rows)\n";

/// Build a store rooted at `root` holding one repository-relative file.
fn fixture(root: &Path) -> Store {
    std::fs::write(root.join("lib.py"), LIB).unwrap();
    let extractions = vec![extract_file("lib.py", LIB)];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().unwrap();
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                repo_root: Some(root.to_string_lossy().into_owned()),
                ..GenerationWriteOpts::default()
            },
        )
        .unwrap();
    store
}

/// A relative path that walks out of the repository is refused, not read.
#[test]
fn a_parent_traversal_is_refused() {
    let dir = scratch("parent");
    let root = dir.join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        dir.join("secrets.py"),
        "def api_key():\n    return 'hunter2'\n",
    )
    .unwrap();
    let store = fixture(&root);

    let error = StoreQueryEngine::new(&store)
        .preview("../secrets.py", "", 2_000, PREVIEW_CALLER_MIN_CONFIDENCE)
        .expect_err("a path escaping the repository root must be refused");
    let message = error.to_string();
    assert!(
        message.contains("outside") || message.contains("traversal"),
        "the refusal must name the containment rule, got: {message}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// An absolute path outside the repository is refused rather than read verbatim.
#[test]
fn an_absolute_path_outside_the_root_is_refused() {
    let dir = scratch("absolute");
    let root = dir.join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let outside = dir.join("secrets.py");
    std::fs::write(&outside, "def api_key():\n    return 'hunter2'\n").unwrap();
    let store = fixture(&root);

    let error = StoreQueryEngine::new(&store)
        .preview(
            &outside.to_string_lossy(),
            "",
            2_000,
            PREVIEW_CALLER_MIN_CONFIDENCE,
        )
        .expect_err("an absolute path outside the repository must be refused");
    assert!(
        error.to_string().contains("outside"),
        "the refusal must say the path is outside the root, got: {error}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A symlink that points out of the repository is refused.
///
/// Component-level checks pass this: every component sits under the root, and
/// only resolving the link shows where the read would actually land.
#[test]
#[cfg(unix)]
fn a_symlink_escaping_the_root_is_refused() {
    let dir = scratch("symlink");
    let root = dir.join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let outside = dir.join("secrets.py");
    std::fs::write(&outside, "def api_key():\n    return 'hunter2'\n").unwrap();
    let store = fixture(&root);
    std::os::unix::fs::symlink(&outside, root.join("link.py")).unwrap();

    let error = StoreQueryEngine::new(&store)
        .preview("link.py", "", 2_000, PREVIEW_CALLER_MIN_CONFIDENCE)
        .expect_err("a symlink resolving outside the repository must be refused");
    assert!(
        error.to_string().contains("outside"),
        "the refusal must say the path resolves outside the root, got: {error}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The guard must refuse escapes without refusing the ordinary case: a file
/// inside the repository still previews, and still compares against disk.
#[test]
fn an_in_root_file_still_previews_against_disk() {
    let dir = scratch("inroot");
    let root = dir.join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let store = fixture(&root);

    let report = StoreQueryEngine::new(&store)
        .preview(
            "lib.py",
            "def compute(rows):\n    return sum(rows)\n\ndef added():\n    return 1\n",
            2_000,
            PREVIEW_CALLER_MIN_CONFIDENCE,
        )
        .expect("an in-root path must preview");
    assert!(report.delta_available);
    assert_eq!(
        report.compared_against, "disk",
        "the on-disk file must still be found through the containment check"
    );
    assert!(
        report
            .symbols
            .iter()
            .any(|symbol| symbol.symbol_name == "added"),
        "the added symbol must be reported: {:?}",
        report.symbols
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// An absolute path *inside* the repository is the daemon's own convention for
/// watcher paths, and stays accepted — the rule is containment, not a blanket
/// ban on absolute paths.
#[test]
fn an_absolute_path_inside_the_root_is_accepted() {
    let dir = scratch("absin");
    let root = dir.join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let store = fixture(&root);

    let report = StoreQueryEngine::new(&store)
        .preview(
            &root.join("lib.py").to_string_lossy(),
            LIB,
            2_000,
            PREVIEW_CALLER_MIN_CONFIDENCE,
        )
        .expect("an absolute path inside the repository must preview");
    assert_eq!(report.compared_against, "disk");
    assert_eq!(report.file_path, "lib.py");
    assert!(report.file_is_indexed);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Preview reports identical `broken_callers` for `src/foo.rs`, `./src/foo.rs`,
/// and `<repo_root>/src/foo.rs`.
#[test]
fn preview_reports_identical_broken_callers_for_canonical_dot_slash_and_absolute_paths() {
    let dir = scratch("preview-canon");
    let root = dir.join("repo");
    std::fs::create_dir_all(root.join("src")).unwrap();

    let foo_src = "pub fn target() -> i32 { 1 }\n";
    let caller_src = "use crate::foo::target;\npub fn invoke() -> i32 { target() }\n";
    std::fs::write(root.join("src/foo.rs"), foo_src).unwrap();
    std::fs::write(root.join("src/caller.rs"), caller_src).unwrap();

    let extractions = vec![
        extract_file("src/foo.rs", foo_src),
        extract_file("src/caller.rs", caller_src),
    ];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().unwrap();
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                repo_root: Some(root.to_string_lossy().into_owned()),
                ..GenerationWriteOpts::default()
            },
        )
        .unwrap();

    let engine = StoreQueryEngine::new(&store);
    let edited_foo = "pub fn renamed() -> i32 { 1 }\n";
    let abs_foo = root.join("src/foo.rs").to_string_lossy().into_owned();

    let canonical = engine
        .preview("src/foo.rs", edited_foo, 4_000, 0.0)
        .expect("canonical relative path previews");
    let dot_slash = engine
        .preview("./src/foo.rs", edited_foo, 4_000, 0.0)
        .expect("./ path previews");
    let absolute = engine
        .preview(&abs_foo, edited_foo, 4_000, 0.0)
        .expect("in-root absolute path previews");

    assert!(
        !canonical.broken_callers.items.is_empty(),
        "fixture must produce at least one broken caller"
    );
    for (label, report) in [
        ("canonical", &canonical),
        ("./", &dot_slash),
        ("absolute", &absolute),
    ] {
        assert_eq!(report.file_path, "src/foo.rs", "{label} file_path");
        assert!(report.file_is_indexed, "{label} file_is_indexed");
        assert_eq!(report.compared_against, "disk", "{label} compared_against");
        assert_eq!(
            report.broken_callers.items.len(),
            canonical.broken_callers.items.len(),
            "{label} broken_callers count must match canonical"
        );
        assert_eq!(
            report
                .broken_callers
                .items
                .iter()
                .map(|c| (&c.caller_file, &c.caller_symbol, &c.target_symbol))
                .collect::<Vec<_>>(),
            canonical
                .broken_callers
                .items
                .iter()
                .map(|c| (&c.caller_file, &c.caller_symbol, &c.target_symbol))
                .collect::<Vec<_>>(),
            "{label} broken_callers entries must match canonical"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Traversal queries (`dependencies_at_rung`, `impact`, `neighbors`, `trace`,
/// `trace_between`, and `affected_tests`) match `./` and `<repo_root>/` paths,
/// including `file::symbol` targets.
#[test]
fn traversal_queries_match_dot_slash_and_in_root_absolute_paths() {
    let dir = scratch("traversal-norm");
    let root = dir.join("repo");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();

    let leaf_src = "def leaf():\n    return 1\n";
    let mid_src = "from leaf import leaf\n\ndef mid():\n    return leaf()\n";
    let test_src = "from mid import mid\n\ndef test_mid():\n    return mid()\n";
    std::fs::write(root.join("src/leaf.py"), leaf_src).unwrap();
    std::fs::write(root.join("src/mid.py"), mid_src).unwrap();
    std::fs::write(root.join("tests/test_mid.py"), test_src).unwrap();

    let extractions = vec![
        extract_file("src/leaf.py", leaf_src),
        extract_file("src/mid.py", mid_src),
        extract_file("tests/test_mid.py", test_src),
    ];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().unwrap();
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                repo_root: Some(root.to_string_lossy().into_owned()),
                ..GenerationWriteOpts::default()
            },
        )
        .unwrap();

    let engine = StoreQueryEngine::new(&store);
    let req = |query: String| devmap_query::Request {
        query,
        token_budget: 4_000,
        min_confidence: 0.0,
        max_depth: 3,
    };

    let abs_mid = root.join("src/mid.py").to_string_lossy().into_owned();
    let abs_leaf = root.join("src/leaf.py").to_string_lossy().into_owned();
    let abs_test = root
        .join("tests/test_mid.py")
        .to_string_lossy()
        .into_owned();

    // 1. dependencies_at_rung
    let deps_canon = engine
        .dependencies_at_rung(req("src/mid.py".into()), None)
        .unwrap();
    let deps_dot = engine
        .dependencies_at_rung(req("./src/mid.py".into()), None)
        .unwrap();
    let deps_abs = engine
        .dependencies_at_rung(req(abs_mid.clone()), None)
        .unwrap();
    assert!(
        !deps_canon.items.is_empty(),
        "fixture mid.py must have deps"
    );
    assert_eq!(deps_dot.items.len(), deps_canon.items.len());
    assert_eq!(deps_abs.items.len(), deps_canon.items.len());

    // 2. impact (file and file::symbol)
    for (canon_q, dot_q, abs_q) in [
        ("src/leaf.py", "./src/leaf.py", abs_leaf.clone()),
        (
            "src/leaf.py::leaf",
            "./src/leaf.py::leaf",
            format!("{abs_leaf}::leaf"),
        ),
    ] {
        let imp_canon = engine.impact(req(canon_q.into())).unwrap();
        let imp_dot = engine.impact(req(dot_q.into())).unwrap();
        let imp_abs = engine.impact(req(abs_q)).unwrap();
        assert!(!imp_canon.items.is_empty(), "impact must match {canon_q}");
        assert_eq!(imp_dot.items.len(), imp_canon.items.len());
        assert_eq!(imp_abs.items.len(), imp_canon.items.len());
    }

    // 3. neighbors
    let nbr_canon = engine
        .neighbors(&["src/mid.py::mid".into()], 4_000, 0.0, 2)
        .unwrap();
    let nbr_dot = engine
        .neighbors(&["./src/mid.py::mid".into()], 4_000, 0.0, 2)
        .unwrap();
    let nbr_abs = engine
        .neighbors(&[format!("{abs_mid}::mid")], 4_000, 0.0, 2)
        .unwrap();
    assert!(!nbr_canon[0].callers.items.is_empty());
    assert!(!nbr_canon[0].callees.items.is_empty());
    assert_eq!(
        nbr_dot[0].callers.items.len(),
        nbr_canon[0].callers.items.len()
    );
    assert_eq!(
        nbr_dot[0].callees.items.len(),
        nbr_canon[0].callees.items.len()
    );
    assert_eq!(
        nbr_abs[0].callers.items.len(),
        nbr_canon[0].callers.items.len()
    );
    assert_eq!(
        nbr_abs[0].callees.items.len(),
        nbr_canon[0].callees.items.len()
    );

    // 4. trace and trace_between
    let trace_canon = engine.trace(req("src/mid.py".into())).unwrap();
    let trace_dot = engine.trace(req("./src/mid.py".into())).unwrap();
    let trace_abs = engine.trace(req(abs_mid.clone())).unwrap();
    assert!(!trace_canon.items.is_empty());
    assert_eq!(trace_dot.items.len(), trace_canon.items.len());
    assert_eq!(trace_abs.items.len(), trace_canon.items.len());

    let between_dot = engine
        .trace_between(devmap_query::Request {
            query: (
                "./tests/test_mid.py::test_mid".into(),
                "./src/leaf.py::leaf".into(),
            ),
            token_budget: 4_000,
            min_confidence: 0.0,
            max_depth: 4,
        })
        .unwrap();
    let between_abs = engine
        .trace_between(devmap_query::Request {
            query: (format!("{abs_test}::test_mid"), format!("{abs_leaf}::leaf")),
            token_budget: 4_000,
            min_confidence: 0.0,
            max_depth: 4,
        })
        .unwrap();
    assert!(!between_dot.items.is_empty());
    assert_eq!(between_abs.items.len(), between_dot.items.len());

    // 5. affected_tests
    let aff_canon = engine
        .affected_tests(&["src/leaf.py::leaf".into()], 4_000, 0.0, 3)
        .unwrap();
    let aff_dot = engine
        .affected_tests(&["./src/leaf.py::leaf".into()], 4_000, 0.0, 3)
        .unwrap();
    let aff_abs = engine
        .affected_tests(&[format!("{abs_leaf}::leaf")], 4_000, 0.0, 3)
        .unwrap();
    assert!(!aff_canon.tests.items.is_empty());
    assert_eq!(aff_dot.tests.items.len(), aff_canon.tests.items.len());
    assert_eq!(aff_abs.tests.items.len(), aff_canon.tests.items.len());

    let _ = std::fs::remove_dir_all(&dir);
}
