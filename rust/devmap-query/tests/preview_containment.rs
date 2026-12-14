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
    let _ = std::fs::remove_dir_all(&dir);
}

/// Build a multi-file fixture with a caller and a test caller for `src/foo.py`.
fn multi_file_fixture(root: &Path) -> Store {
    let foo_src = "def compute(rows):\n    return sum(rows)\n";
    let caller = "from src.foo import compute\n\ndef run(xs):\n    return compute(xs)\n";
    let test_caller =
        "from src.caller import run\n\ndef test_run():\n    assert run([1, 2]) == 3\n";
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("src/foo.py"), foo_src).unwrap();
    std::fs::write(root.join("src/caller.py"), caller).unwrap();
    std::fs::write(root.join("tests/test_caller.py"), test_caller).unwrap();
    let extractions = vec![
        extract_file("src/foo.py", foo_src),
        extract_file("src/caller.py", caller),
        extract_file("tests/test_caller.py", test_caller),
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
    store
}

/// `preview` must return identical `file_path`, `symbols`, and non-empty
/// `broken_callers` for canonical relative, `./`-prefixed, and in-root absolute
/// paths.
#[test]
fn preview_normalizes_dot_slash_and_absolute_paths_to_identical_broken_callers() {
    let dir = scratch("preview-norm");
    let root = dir.join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let store = multi_file_fixture(&root);
    let engine = StoreQueryEngine::new(&store);

    // Breaking signature change: remove `compute` (or change its parameters).
    let broken_edit = "def compute(rows, scale):\n    return sum(rows) * scale\n";
    let abs_path = root.join("src/foo.py").to_string_lossy().into_owned();

    let canonical = engine
        .preview(
            "src/foo.py",
            broken_edit,
            4_000,
            PREVIEW_CALLER_MIN_CONFIDENCE,
        )
        .expect("canonical preview");
    let dot_slash = engine
        .preview(
            "./src/foo.py",
            broken_edit,
            4_000,
            PREVIEW_CALLER_MIN_CONFIDENCE,
        )
        .expect("dot-slash preview");
    let absolute = engine
        .preview(&abs_path, broken_edit, 4_000, PREVIEW_CALLER_MIN_CONFIDENCE)
        .expect("absolute preview");

    assert!(
        !canonical.broken_callers.items.is_empty(),
        "fixture must have at least one broken caller"
    );
    for report in [&canonical, &dot_slash, &absolute] {
        assert_eq!(report.file_path, "src/foo.py");
        assert!(report.file_is_indexed);
        assert_eq!(report.compared_against, "disk");
        assert_eq!(
            serde_json::to_value(&report.symbols).unwrap(),
            serde_json::to_value(&canonical.symbols).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&report.broken_callers.items).unwrap(),
            serde_json::to_value(&canonical.broken_callers.items).unwrap()
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// `dependencies_at_rung`, `impact`, `neighbors`, `trace`, `trace_between`, and
/// `affected_tests` must match `./` and `<repo_root>/` paths (including
/// `file::symbol` targets).
#[test]
fn traversal_and_dependency_queries_normalize_dot_slash_and_absolute_paths() {
    let dir = scratch("traversal-norm");
    let root = dir.join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let store = multi_file_fixture(&root);
    let engine = StoreQueryEngine::new(&store);

    let abs_foo = root.join("src/foo.py").to_string_lossy().into_owned();
    let abs_caller = root.join("src/caller.py").to_string_lossy().into_owned();
    let req = |query: String| devmap_query::Request {
        query,
        token_budget: 4_000,
        min_confidence: 0.0,
        max_depth: 3,
    };
    fn as_json<T: serde::Serialize>(v: &T) -> serde_json::Value {
        serde_json::to_value(v).unwrap()
    }

    // dependencies_at_rung on file path
    let deps_canon = engine
        .dependencies_at_rung(req("src/caller.py".into()), None, None)
        .unwrap();
    let deps_dot = engine
        .dependencies_at_rung(req("./src/caller.py".into()), None, None)
        .unwrap();
    let deps_abs = engine
        .dependencies_at_rung(req(abs_caller.clone()), None, None)
        .unwrap();
    assert!(!deps_canon.items.is_empty());
    assert_eq!(as_json(&deps_dot.items), as_json(&deps_canon.items));
    assert_eq!(as_json(&deps_abs.items), as_json(&deps_canon.items));

    // impact on file path and file::symbol
    for (canon, dot, abs) in [
        (
            "src/foo.py".to_string(),
            "./src/foo.py".to_string(),
            abs_foo.clone(),
        ),
        (
            "src/foo.py::compute".to_string(),
            "./src/foo.py::compute".to_string(),
            format!("{abs_foo}::compute"),
        ),
    ] {
        let imp_c = engine.impact(req(canon)).unwrap();
        let imp_d = engine.impact(req(dot)).unwrap();
        let imp_a = engine.impact(req(abs)).unwrap();
        assert!(!imp_c.items.is_empty());
        assert_eq!(as_json(&imp_d.items), as_json(&imp_c.items));
        assert_eq!(as_json(&imp_a.items), as_json(&imp_c.items));
    }

    // neighbors
    let n_c = engine
        .neighbors(&["src/foo.py::compute".into()], 4_000, 0.0, 3)
        .unwrap();
    let n_d = engine
        .neighbors(&["./src/foo.py::compute".into()], 4_000, 0.0, 3)
        .unwrap();
    let n_a = engine
        .neighbors(&[format!("{abs_foo}::compute")], 4_000, 0.0, 3)
        .unwrap();
    assert!(!n_c[0].callers.items.is_empty());
    assert_eq!(
        as_json(&n_d[0].callers.items),
        as_json(&n_c[0].callers.items)
    );
    assert_eq!(
        as_json(&n_a[0].callers.items),
        as_json(&n_c[0].callers.items)
    );

    // trace & trace_between
    let tr_c = engine.trace(req("src/caller.py::run".into())).unwrap();
    let tr_d = engine.trace(req("./src/caller.py::run".into())).unwrap();
    let tr_a = engine.trace(req(format!("{abs_caller}::run"))).unwrap();
    assert!(!tr_c.items.is_empty());
    assert_eq!(as_json(&tr_d.items), as_json(&tr_c.items));
    assert_eq!(as_json(&tr_a.items), as_json(&tr_c.items));

    let tb_c = engine
        .trace_between(devmap_query::Request {
            query: ("src/caller.py::run".into(), "src/foo.py::compute".into()),
            token_budget: 4_000,
            min_confidence: 0.0,
            max_depth: 3,
        })
        .unwrap();
    let tb_a = engine
        .trace_between(devmap_query::Request {
            query: (format!("{abs_caller}::run"), "./src/foo.py::compute".into()),
            token_budget: 4_000,
            min_confidence: 0.0,
            max_depth: 3,
        })
        .unwrap();
    assert!(!tb_c.items.is_empty());
    assert_eq!(as_json(&tb_a.items), as_json(&tb_c.items));

    // affected_tests
    let aff_c = engine
        .affected_tests(&["src/foo.py::compute".into()], 4_000, 0.0, 3)
        .unwrap();
    let aff_d = engine
        .affected_tests(&["./src/foo.py::compute".into()], 4_000, 0.0, 3)
        .unwrap();
    let aff_a = engine
        .affected_tests(&[format!("{abs_foo}::compute")], 4_000, 0.0, 3)
        .unwrap();
    assert!(!aff_c.tests.items.is_empty());
    assert_eq!(as_json(&aff_d.tests.items), as_json(&aff_c.tests.items));
    assert_eq!(as_json(&aff_a.tests.items), as_json(&aff_c.tests.items));

    let _ = std::fs::remove_dir_all(&dir);
}
