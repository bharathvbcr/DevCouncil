//! Integration tests verifying that `QueryView` routes `diagnostics`,
//! `arch_check`, `dead_symbols`, and `bloat` through the stacked worktree
//! overlay on dirty lanes while preserving clean-lane and plain-store parity.

use std::path::{Path, PathBuf};
use std::process::Command;

use devmap_analyze::{analyze, CloneCandidate};
use devmap_extract::extract_file;
use devmap_query::{
    provision_stacked_worktree, ArchCheckOptions, NameQueryFilter, StackedStore, StoreQueryEngine,
};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        Self(crate::testdir::create(&format!("query-view-{label}")))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed in {}: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Create a git repo at `<root>/main`, save a persisted generation of `files`,
/// add a git worktree at `<root>/lane`, and provision a stacked worktree lane.
fn setup_stacked_repo(label: &str, files: &[(&str, &str)]) -> (TempDirGuard, PathBuf, PathBuf) {
    setup_stacked_repo_with_hook(label, files, |_| {})
}

fn setup_stacked_repo_with_hook(
    label: &str,
    files: &[(&str, &str)],
    before_provision: impl FnOnce(&Path),
) -> (TempDirGuard, PathBuf, PathBuf) {
    let guard = TempDirGuard::new(label);
    let main = guard.path().join("main");
    let lane = guard.path().join("lane");
    std::fs::create_dir_all(&main).unwrap();

    run_git(&main, &["init", "-b", "main"]);
    run_git(&main, &["config", "user.email", "test@example.com"]);
    run_git(&main, &["config", "user.name", "Test"]);

    for (rel, content) in files {
        let p = main.join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&p, content).unwrap();
    }
    run_git(&main, &["add", "."]);
    run_git(&main, &["commit", "-m", "init"]);
    let head = run_git(&main, &["rev-parse", "HEAD"]);
    run_git(
        &main,
        &["worktree", "add", "-b", "lane", lane.to_str().unwrap()],
    );

    let db = devmap_extract::paths::store_path(&main);
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let store = Store::open(&db).unwrap();
    store.bind_repo_root(&main.canonicalize().unwrap()).unwrap();
    let exts: Vec<_> = files
        .iter()
        .map(|(rel, src)| extract_file(rel, src))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&exts);
    let res = resolver.resolve_all(&exts).unwrap();
    let analysis = analyze(&exts, &res);
    store
        .save_generation_with_metadata(
            &exts,
            &res,
            &analysis,
            GenerationWriteOpts::default(),
            &head,
        )
        .unwrap();
    drop(store);

    before_provision(&db);
    provision_stacked_worktree(&main, &lane).unwrap();
    (guard, main, lane)
}

#[test]
fn dirty_stacked_diagnostics_reflects_unwired_and_graph_intel() {
    let (_guard, main, lane) = setup_stacked_repo(
        "diagnostics",
        &[
            (
                "app.py",
                "def main_entry():\n    return 1\n\nif __name__ == \"__main__\":\n    main_entry()\n",
            ),
            ("orphan.py", "def orphan_helper():\n    return 2\n"),
            ("cyc_a.py", "def alpha():\n    return 1\n"),
            ("cyc_b.py", "def beta():\n    return 2\n"),
        ],
    );

    // Clean stacked lane must match plain base store diagnostics.
    let base_store = Store::open(devmap_extract::paths::store_path(&main)).unwrap();
    let plain_diag = StoreQueryEngine::new(&base_store)
        .diagnostics(4000, &[], false)
        .unwrap();
    let mut stacked = StackedStore::open(&lane).unwrap();
    let clean_diag = StoreQueryEngine::new(stacked.base_store())
        .with_stacked(Some(&stacked))
        .diagnostics(4000, &[], false)
        .unwrap();
    assert_eq!(clean_diag.unwired.paths, plain_diag.unwired.paths);
    assert!(clean_diag.unwired.paths.contains(&"orphan.py".to_string()));
    assert!(clean_diag.graph_intel.circular_imports.is_empty());

    // Mutate stacked worktree:
    // 1) Wire orphan.py from app.py
    // 2) Add a brand-new unwired file new_orphan.py
    // 3) Introduce a circular import between cyc_a.py and cyc_b.py
    std::fs::write(
        lane.join("app.py"),
        "from orphan import orphan_helper\n\ndef main_entry():\n    return orphan_helper()\n\nif __name__ == \"__main__\":\n    main_entry()\n",
    )
    .unwrap();
    std::fs::write(
        lane.join("new_orphan.py"),
        "def brand_new_unused():\n    return 99\n",
    )
    .unwrap();
    std::fs::write(
        lane.join("cyc_a.py"),
        "from cyc_b import beta\n\ndef alpha():\n    return beta()\n",
    )
    .unwrap();
    std::fs::write(
        lane.join("cyc_b.py"),
        "from cyc_a import alpha\n\ndef beta():\n    return alpha()\n",
    )
    .unwrap();
    stacked.sync_worktree().unwrap();

    let dirty_diag = StoreQueryEngine::new(stacked.base_store())
        .with_stacked(Some(&stacked))
        .diagnostics(4000, &[], false)
        .unwrap();

    assert!(
        !dirty_diag.unwired.paths.contains(&"orphan.py".to_string()),
        "wired file must leave unwired.paths: {:?}",
        dirty_diag.unwired.paths
    );
    assert!(
        dirty_diag
            .unwired
            .paths
            .contains(&"new_orphan.py".to_string()),
        "new stacked unwired file must appear in unwired.paths: {:?}",
        dirty_diag.unwired.paths
    );
    assert!(
        dirty_diag.graph_intel.circular_imports.iter().any(|c| {
            c.nodes.contains(&"cyc_a.py".to_string()) && c.nodes.contains(&"cyc_b.py".to_string())
        }),
        "stacked circular import must appear in graph_intel.circular_imports: {:?}",
        dirty_diag.graph_intel.circular_imports
    );
}

#[test]
fn dirty_stacked_arch_check_sees_cycles_local_boundaries_and_since_generation_diff() {
    let (_guard, main, lane) = setup_stacked_repo(
        "arch-check",
        &[
            (
                "src/api/handler.py",
                "from src.core.service import run_core\n\ndef handle():\n    return run_core()\n",
            ),
            ("src/core/service.py", "def run_core():\n    return 1\n"),
        ],
    );

    let base_store = Store::open(devmap_extract::paths::store_path(&main)).unwrap();
    let base_gen = base_store.latest_generation_id().unwrap().unwrap();
    let plain_report = StoreQueryEngine::new(&base_store)
        .arch_check(&ArchCheckOptions {
            min_confidence: Some(0.5),
            ..ArchCheckOptions::default()
        })
        .unwrap();
    assert!(plain_report.passed);
    assert!(plain_report.subsystem_cycles.is_empty());

    let mut stacked = StackedStore::open(&lane).unwrap();
    let clean_report = StoreQueryEngine::new(stacked.base_store())
        .with_stacked(Some(&stacked))
        .arch_check(&ArchCheckOptions {
            min_confidence: Some(0.5),
            ..ArchCheckOptions::default()
        })
        .unwrap();
    assert_eq!(clean_report.passed, plain_report.passed);
    assert_eq!(
        clean_report.cross_subsystem_edges_total,
        plain_report.cross_subsystem_edges_total
    );

    // 1. Add a worktree-only boundary rule forbidding src/core -> src/api and
    //    introduce a reverse edge src/core/service.py -> src/api/handler.py,
    //    which creates both a subsystem cycle and a boundary violation.
    std::fs::create_dir_all(lane.join(".devcouncil")).unwrap();
    std::fs::write(
        lane.join(".devcouncil/boundaries.toml"),
        "[defaults]\nmin_confidence = 0.5\n\n[[rules]]\nfrom = \"src/core\"\nto = \"src/api\"\naction = \"deny\"\nreason = \"core must not depend on api\"\n",
    )
    .unwrap();
    std::fs::write(
        lane.join("src/core/service.py"),
        "from src.api.handler import handle\n\ndef run_core():\n    return handle()\n",
    )
    .unwrap();
    stacked.sync_worktree().unwrap();

    let dirty_report = StoreQueryEngine::new(stacked.base_store())
        .with_stacked(Some(&stacked))
        .arch_check(&ArchCheckOptions {
            since_generation: Some(base_gen),
            ..ArchCheckOptions::default()
        })
        .unwrap();

    assert_eq!(
        dirty_report.config_path.as_deref(),
        Some(".devcouncil/boundaries.toml"),
        "must load local worktree boundary config"
    );
    assert!(
        !dirty_report.passed,
        "stacked cycle and boundary violation must fail arch_check"
    );
    assert!(
        !dirty_report.subsystem_cycles.is_empty(),
        "stacked cross-subsystem cycle must be reported"
    );
    assert!(
        !dirty_report.boundary_violations.is_empty(),
        "local boundary config violation must be reported"
    );
    let diff = dirty_report.diff.expect("since_generation diff expected");
    assert!(diff.available);
    assert!(
        !diff.diff.added_cross_subsystem_edges.is_empty(),
        "diff against retained base generation must show newly added stacked edge: {diff:?}"
    );
}

#[test]
fn dirty_stacked_dead_symbols_populates_and_filters_unwired_candidates() {
    let (_guard, _main, lane) = setup_stacked_repo(
        "dead-unwired",
        &[
            (
                "pkg/app.py",
                "def entry():\n    return 1\n\nif __name__ == \"__main__\":\n    entry()\n",
            ),
            ("pkg/old_orphan.py", "def old_fn():\n    return 2\n"),
            ("other/util.py", "def util_fn():\n    return 3\n"),
        ],
    );

    let mut stacked = StackedStore::open(&lane).unwrap();
    // Wire pkg/old_orphan.py from pkg/app.py, and add a new unwired JS file in other/.
    std::fs::write(
        lane.join("pkg/app.py"),
        "from pkg.old_orphan import old_fn\n\ndef entry():\n    return old_fn()\n\nif __name__ == \"__main__\":\n    entry()\n",
    )
    .unwrap();
    std::fs::write(
        lane.join("other/new_orphan.js"),
        "export function unusedJs() { return 1; }\n",
    )
    .unwrap();
    stacked.sync_worktree().unwrap();

    let engine = StoreQueryEngine::new(stacked.base_store()).with_stacked(Some(&stacked));
    let unfiltered = engine.dead_symbols(4000).unwrap();
    assert_eq!(
        unfiltered.unwired_incomplete, None,
        "dirty stacked dead_symbols must not drop unwired_candidates"
    );
    let unwired = unfiltered
        .unwired_candidates
        .expect("unwired_candidates must be Some on dirty stacked lane");
    assert!(
        !unwired.contains(&"pkg/old_orphan.py".to_string()),
        "wired file must not remain in unwired_candidates: {unwired:?}"
    );
    assert!(
        unwired.contains(&"other/new_orphan.js".to_string()),
        "new stacked unwired file must appear in unwired_candidates: {unwired:?}"
    );

    // Verify paths + languages filtering narrows unwired_candidates.
    let filter = NameQueryFilter::new(&["other".into()], &["javascript".into()], &[])
        .unwrap()
        .unwrap();
    let filtered = engine
        .dead_symbols_filtered(4000, Some(&filter), 0.0)
        .unwrap();
    assert_eq!(filtered.unwired_incomplete, None);
    let filtered_unwired = filtered
        .unwired_candidates
        .expect("filtered unwired_candidates must be Some");
    assert_eq!(filtered_unwired, vec!["other/new_orphan.js".to_string()]);
}

#[test]
fn dirty_stacked_bloat_excludes_unrecognized_kinds_of_deleted_or_modified_base_files() {
    let (_guard, _main, lane) = setup_stacked_repo_with_hook(
        "bloat-unrecognized",
        &[
            ("keep.py", "def kept():\n    return 1\n"),
            ("edit_me.py", "def to_edit():\n    return 2\n"),
            ("delete_me.py", "def to_delete():\n    return 3\n"),
        ],
        |db| {
            // Inject unrecognized symbol kinds into edit_me.py and delete_me.py
            // in the base store before provisioning the stacked worktree.
            let conn = rusqlite::Connection::open(db).expect("open base sqlite");
            let updated = conn
                .execute(
                    "UPDATE payload_nodes
                     SET kind = 'FutureUnknownKind'
                     WHERE name IN ('to_edit', 'to_delete')",
                    [],
                )
                .expect("update payload_nodes");
            assert_eq!(updated, 2);
        },
    );

    let mut stacked = StackedStore::open(&lane).unwrap();
    let (_, clean_unrecognized) = stacked.latest_symbol_sizes().unwrap();
    assert_eq!(
        clean_unrecognized, 2,
        "clean lane must report both base unrecognized symbols"
    );
    let clean_bloat = StoreQueryEngine::new(stacked.base_store())
        .with_stacked(Some(&stacked))
        .bloat(4000, None, None, None, false)
        .unwrap();

    // Delete delete_me.py and modify edit_me.py in the stacked worktree.
    let edited_src = "def edited_replacement():\n    return 42\n";
    std::fs::remove_file(lane.join("delete_me.py")).unwrap();
    std::fs::write(lane.join("edit_me.py"), edited_src).unwrap();
    stacked.sync_worktree().unwrap();

    let (_, dirty_unrecognized) = stacked.latest_symbol_sizes().unwrap();
    assert_eq!(
        dirty_unrecognized, 0,
        "tombstoned and modified base files' unrecognized symbol kinds must be excluded"
    );
    let dirty_bloat = StoreQueryEngine::new(stacked.base_store())
        .with_stacked(Some(&stacked))
        .bloat(4000, None, None, None, false)
        .unwrap();

    // Compare against a fresh cold store containing the exact same worktree files.
    let cold_exts = vec![
        extract_file("keep.py", "def kept():\n    return 1\n"),
        extract_file("edit_me.py", edited_src),
    ];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&cold_exts);
    let cold_res = resolver.resolve_all(&cold_exts).unwrap();
    let cold_analysis = analyze(&cold_exts, &cold_res);
    let cold_store = Store::open_in_memory().unwrap();
    cold_store
        .save_generation(&cold_exts, &cold_res, &cold_analysis)
        .unwrap();
    let cold_bloat = StoreQueryEngine::new(&cold_store)
        .bloat(4000, None, None, None, false)
        .unwrap();

    assert_eq!(
        dirty_bloat.unmeasured_symbols, cold_bloat.unmeasured_symbols,
        "dirty stacked bloat unmeasured_symbols must match cold build (clean was {})",
        clean_bloat.unmeasured_symbols
    );
    assert!(
        dirty_bloat.unmeasured_symbols < clean_bloat.unmeasured_symbols,
        "deleting/editing files with unrecognized kinds must reduce unmeasured_symbols"
    );
}

/// A `#[test]` beside a production function of the same name is told apart by
/// its span: the production copy is reported, as a symbol and by its blocks, and
/// the test copy is not.
#[test]
fn a_test_does_not_hide_the_production_function_of_the_same_name() {
    let mut body = String::from(
        "parse_frame(x: i32) -> i32 {\n    let mut total = x;\n    while total > 0 {\n",
    );
    for i in 1..=80 {
        body.push_str(&format!(
            "        if total % {i} == 0 {{ total += {i}; }} else {{ total += 1; }}\n"
        ));
    }
    body.push_str("    }\n    total\n}\n");
    let prod = format!("pub fn {body}");
    // No `#[cfg(test)]`, so only the attribute on the function marks it.
    let test = format!("mod tests {{\n#[test]\nfn {body}}}\n");
    let prod_first = format!("{prod}{test}");
    let test_first = format!("{test}{prod}");
    let files = [
        ("src/a.rs", prod_first.as_str()),
        ("src/b.rs", test_first.as_str()),
    ];
    let production = [("src/a.rs", 0), ("src/b.rs", test.len())];

    let check = |engine: &StoreQueryEngine, blocks: Vec<CloneCandidate>, read: &str| {
        let clones = engine.clones(100_000, None, 0, None).unwrap();
        let mut members: Vec<(&str, usize)> = clones
            .groups
            .items
            .iter()
            .flat_map(|group| &group.members)
            .map(|member| (member.file_path.as_str(), member.span_start))
            .collect();
        members.sort_unstable();
        assert_eq!(members, production, "{read} clones");

        // The whole-function group stands for its blocks in the report, so the
        // blocks are checked before grouping.
        for (path, start) in production {
            let inside = start..start + prod.len();
            let (kept, tests): (Vec<_>, Vec<_>) = blocks
                .iter()
                .filter(|block| block.file_path == path)
                .map(|block| (inside.contains(&block.span_start), block.is_test_scoped))
                .partition(|(is_prod, _)| *is_prod);
            assert!(!kept.is_empty() && !tests.is_empty(), "{read}: {path}");
            assert!(
                kept.iter().all(|(_, scoped)| !scoped),
                "{read}: {path} hides production blocks"
            );
            assert!(
                tests.iter().all(|(_, scoped)| *scoped),
                "{read}: {path} reports test blocks"
            );
        }

        let bloat = engine.bloat(100_000, None, None, None, false).unwrap();
        let mut oversized: Vec<(&str, usize)> = bloat
            .oversized_symbols
            .items
            .iter()
            .map(|symbol| (symbol.file_path.as_str(), symbol.span_start))
            .collect();
        oversized.sort_unstable();
        assert_eq!(oversized, production, "{read} bloat");
    };

    let (_guard, main, _lane) = setup_stacked_repo("same-name-plain", &files);
    let store = Store::open(devmap_extract::paths::store_path(&main)).unwrap();
    check(
        &StoreQueryEngine::new(&store),
        store.latest_clone_block_candidates().unwrap(),
        "plain",
    );

    let (_guard, _main, lane) = setup_stacked_repo(
        "same-name-stacked",
        &[
            ("src/a.rs", "pub fn a() {}\n"),
            ("src/b.rs", "pub fn b() {}\n"),
        ],
    );
    for (path, source) in files {
        std::fs::write(lane.join(path), source).unwrap();
    }
    let mut stacked = StackedStore::open(&lane).unwrap();
    stacked.sync_worktree().unwrap();
    check(
        &StoreQueryEngine::new(stacked.base_store()).with_stacked(Some(&stacked)),
        stacked.latest_clone_block_candidates().unwrap(),
        "stacked",
    );
}
