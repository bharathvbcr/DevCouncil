use std::path::{Path, PathBuf};
use std::process::Command;

use devmap_analyze::{CloneGranularity, CloneKind, DeltaStatus};
use devmap_extract::extract_file;
use devmap_query::{
    CloneQueryOptions, DeadQueryOptions, DeltaMode, DiagnosticsOptions, StoreQueryEngine,
};
use devmap_resolve::Resolver;
use devmap_store::{
    resolve_base_branch_head_shas, GenerationWriteOpts, Store, GENERATION_RETENTION,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "devmap-delta-engine-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(root)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn write_file(root: &Path, rel: &str, content: &str) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent).expect("mkdir");
    }
    std::fs::write(&full, content).expect("write");
}

fn index_repo_at_head(store: &Store, root: &Path, files: &[&str]) -> u32 {
    let head_sha = git(root, &["rev-parse", "HEAD"]);
    let extractions: Vec<_> = files
        .iter()
        .map(|rel| {
            let src = std::fs::read_to_string(root.join(rel)).expect("read source");
            extract_file(rel, &src)
        })
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolved = resolver.resolve_all(&extractions).expect("resolve");
    let analysis = devmap_analyze::analyze(&extractions, &resolved);
    let opts = GenerationWriteOpts {
        repo_root: Some(root.to_string_lossy().into_owned()),
        ..Default::default()
    };
    store
        .save_generation_with_metadata(&extractions, &resolved, &analysis, opts, &head_sha)
        .expect("save generation")
}

const DUP_BODY_A: &str = "\
def _compute_existing_alpha(items, factor):
    total = 0
    for item in items:
        if item > 0:
            total += item * factor
        else:
            total -= item
    return total
";

const DUP_BODY_B: &str = "\
def _compute_existing_beta(items, factor):
    total = 0
    for item in items:
        if item > 0:
            total += item * factor
        else:
            total -= item
    return total
";

const DUP_BODY_C: &str = "\
def _compute_existing_gamma(items, factor):
    total = 0
    for item in items:
        if item > 0:
            total += item * factor
        else:
            total -= item
    return total
";

const NEW_DUP_1: &str = "\
def _brand_new_dup_one(values, offset):
    acc = offset
    for v in values:
        if v % 2 == 0:
            acc += v * 3
        else:
            acc += v + 1
    return acc
";

const NEW_DUP_2: &str = "\
def _brand_new_dup_two(values, offset):
    acc = offset
    for v in values:
        if v % 2 == 0:
            acc += v * 3
        else:
            acc += v + 1
    return acc
";

const UNCHANGED_DUP_1: &str = "\
def _legacy_unchanged_dup_one(records):
    out = []
    for rec in records:
        if rec is not None:
            out.append(rec * 2)
    return out
";

const UNCHANGED_DUP_2: &str = "\
def _legacy_unchanged_dup_two(records):
    out = []
    for rec in records:
        if rec is not None:
            out.append(rec * 2)
    return out
";

#[test]
fn baseline_generation_delta_engine_end_to_end() {
    let dir = TempDir::new("e2e");
    let root = dir.path();

    git(root, &["init", "-b", "main"]);

    // Base commit on `main`:
    // - legacy.py has an existing dead helper `_legacy_dead` and calls `_orphan_later` in untouched.py.
    // - untouched.py defines `_orphan_later` (live at base!).
    // - dup_a.py & dup_b.py form an existing clone group (will be expanded in HEAD).
    // - legacy_dup_1.py & legacy_dup_2.py form an existing clone group (unchanged in HEAD).
    write_file(
        root,
        "legacy.py",
        "from untouched import orphan_later\n\ndef legacy_dead():\n    return 1\n\ndef entry_runner():\n    return orphan_later()\n\nif __name__ == \"__main__\":\n    entry_runner()\n",
    );
    write_file(root, "untouched.py", "def orphan_later():\n    return 42\n");
    write_file(root, "dup_a.py", DUP_BODY_A);
    write_file(root, "dup_b.py", DUP_BODY_B);
    write_file(root, "legacy_dup_1.py", UNCHANGED_DUP_1);
    write_file(root, "legacy_dup_2.py", UNCHANGED_DUP_2);

    git(root, &["add", "."]);
    git(root, &["commit", "-m", "base on main"]);
    let main_sha = git(root, &["rev-parse", "main"]);

    let store_path = root.join(".devmap").join("index.sqlite");
    std::fs::create_dir_all(store_path.parent().unwrap()).unwrap();
    let store = Store::open(&store_path).expect("open store");
    let base_gen = index_repo_at_head(
        &store,
        root,
        &[
            "legacy.py",
            "untouched.py",
            "dup_a.py",
            "dup_b.py",
            "legacy_dup_1.py",
            "legacy_dup_2.py",
        ],
    );

    // Verify base-branch resolution finds `main` SHA.
    let pinned = resolve_base_branch_head_shas(root);
    assert!(
        pinned.contains(&main_sha),
        "expected main sha {main_sha} in pinned list {pinned:?}"
    );

    // Switch to a feature branch and make multiple commits so normal
    // GENERATION_RETENTION (2) would otherwise prune `base_gen`.
    git(root, &["checkout", "-b", "feature/delta"]);

    for i in 0..3 {
        write_file(
            root,
            "legacy.py",
            &format!(
                "from untouched import orphan_later\n\ndef legacy_dead():\n    return 1\n\ndef entry_runner():\n    # iter {i}\n    return orphan_later()\n\nif __name__ == \"__main__\":\n    entry_runner()\n"
            ),
        );
        git(root, &["add", "legacy.py"]);
        git(root, &["commit", "-m", &format!("intermediate {i}")]);
        index_repo_at_head(
            &store,
            root,
            &[
                "legacy.py",
                "untouched.py",
                "dup_a.py",
                "dup_b.py",
                "legacy_dup_1.py",
                "legacy_dup_2.py",
            ],
        );
        let pinned_refs: Vec<&str> = pinned.iter().map(String::as_str).collect();
        store
            .prune_generations_keeping(GENERATION_RETENTION, &pinned_refs)
            .expect("prune keeping main");
    }

    // Final feature commit:
    // 1. Edit legacy.py (keeping `_legacy_dead` unchanged, removing the call to `_orphan_later`).
    // 2. Do NOT touch untouched.py — `_orphan_later` becomes newly dead!
    // 3. Add dup_c.py (expands existing dup_a/dup_b clone group).
    // 4. Add new_dup_1.py and new_dup_2.py (brand-new clone group).
    write_file(
        root,
        "legacy.py",
        "def legacy_dead():\n    return 1\n\ndef entry_runner():\n    return 99\n\nif __name__ == \"__main__\":\n    entry_runner()\n",
    );
    write_file(root, "dup_c.py", DUP_BODY_C);
    write_file(root, "new_dup_1.py", NEW_DUP_1);
    write_file(root, "new_dup_2.py", NEW_DUP_2);
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "feature changes"]);

    let head_gen = index_repo_at_head(
        &store,
        root,
        &[
            "legacy.py",
            "untouched.py",
            "dup_a.py",
            "dup_b.py",
            "dup_c.py",
            "new_dup_1.py",
            "new_dup_2.py",
            "legacy_dup_1.py",
            "legacy_dup_2.py",
        ],
    );
    let pinned_refs: Vec<&str> = pinned.iter().map(String::as_str).collect();
    store
        .prune_generations_keeping(GENERATION_RETENTION, &pinned_refs)
        .expect("prune keeping main");

    // 1. Base generation must still be retained & resolvable by head_sha.
    assert_eq!(
        store.generation_id_for_head_sha(&main_sha).unwrap(),
        Some(base_gen),
        "pinned main generation must survive pruning past GENERATION_RETENTION"
    );

    let engine = StoreQueryEngine::new(&store);

    // 2. Dead symbols in `--delta` mode:
    //    - `_legacy_dead` in edited `legacy.py` is DROPPED (zero noise!).
    //    - `_orphan_later` in UNTOUCHED `untouched.py` is SURFACED as `DeltaStatus::New`!
    let dead_delta = engine
        .dead_symbols_with_options(
            4000,
            &DeadQueryOptions {
                filter: None,
                min_confidence: 0.0,
                since: Some("main"),
                delta: true,
            },
        )
        .expect("dead delta");
    let basis = dead_delta
        .delta_basis
        .as_ref()
        .expect("delta_basis populated");
    assert_eq!(basis.mode, DeltaMode::Delta);
    assert_eq!(basis.base_sha.as_deref(), Some(main_sha.as_str()));
    assert_eq!(basis.base_generation_id, Some(base_gen));
    assert_eq!(basis.head_generation_id, Some(head_gen));
    assert!(basis.delta_incomplete.is_none(), "{basis:?}");

    assert!(
        !dead_delta
            .items
            .iter()
            .any(|r| r.symbol_name == "legacy_dead"),
        "legacy dead symbol in edited file must be suppressed in --delta mode: {:?}",
        dead_delta.items
    );
    let orphan = dead_delta
        .items
        .iter()
        .find(|r| r.symbol_name == "orphan_later")
        .unwrap_or_else(|| {
            let base_rows = store
                .dead_page_filtered_for_generation(base_gen, 100, None)
                .unwrap()
                .map(|p| p.rows);
            let head_rows = store
                .dead_page_filtered_for_generation(head_gen, 100, None)
                .unwrap()
                .map(|p| p.rows);
            panic!(
                "newly orphaned symbol in untouched file must be surfaced; delta={:?} base={:?} head={:?}",
                dead_delta.items, base_rows, head_rows
            )
        });
    assert_eq!(orphan.file_path, "untouched.py");
    assert_eq!(orphan.delta_status, Some(DeltaStatus::New));

    // 3. Clones in `--delta` mode:
    //    - `new_dup_1` + `new_dup_2` => DeltaStatus::New
    //    - `dup_a` + `dup_b` + `dup_c` => DeltaStatus::Expanded
    //    - `legacy_dup_1` + `legacy_dup_2` => DROPPED (unchanged legacy)
    let clones_delta = engine
        .clones_with_options(
            4000,
            &CloneQueryOptions {
                kind: None,
                min_nodes: 0,
                under: None,
                paths: &[],
                include_tests: false,
                cross_file_only: false,
                min_similarity: devmap_analyze::DEFAULT_NEAR_MIN_SIMILARITY,
                min_confidence: 0.0,
                granularity: CloneGranularity::Symbols,
                since: Some("main"),
                delta: true,
            },
        )
        .expect("clones delta");
    let clone_basis = clones_delta
        .delta_basis
        .as_ref()
        .expect("clone delta_basis");
    assert_eq!(clone_basis.mode, DeltaMode::Delta);
    assert!(clone_basis.delta_incomplete.is_none(), "{clone_basis:?}");

    assert!(
        !clones_delta
            .groups
            .items
            .iter()
            .any(|g| g.members.iter().any(|m| m.file_path == "legacy_dup_1.py")),
        "unchanged legacy clone group must be dropped in --delta mode: {:?}",
        clones_delta.groups.items
    );
    let new_group = clones_delta
        .groups
        .items
        .iter()
        .find(|g| g.members.iter().any(|m| m.file_path == "new_dup_1.py"))
        .expect("brand-new clone group must be reported");
    assert_eq!(new_group.delta_status, Some(DeltaStatus::New));

    let expanded_group = clones_delta
        .groups
        .items
        .iter()
        .find(|g| g.members.iter().any(|m| m.file_path == "dup_c.py"))
        .expect("expanded clone group must be reported");
    assert_eq!(expanded_group.delta_status, Some(DeltaStatus::Expanded));
    assert_eq!(expanded_group.members.len(), 3);

    // 4. Multi-path `clones` filtering (non-delta) matches either path and drops others.
    let multi_paths = vec!["dup_a.py".to_string(), "new_dup_1.py".to_string()];
    let multi_clones = engine
        .clones_with_options(
            4000,
            &CloneQueryOptions {
                paths: &multi_paths,
                ..Default::default()
            },
        )
        .expect("multi-path clones");
    assert_eq!(
        multi_clones.groups.items.len(),
        2,
        "expected exactly the 2 groups matching dup_a.py or new_dup_1.py: {:?}",
        multi_clones.groups.items
    );
    assert!(!multi_clones
        .groups
        .items
        .iter()
        .any(|g| g.members.iter().any(|m| m.file_path == "legacy_dup_1.py")));
    assert!(
        multi_clones
            .groups
            .items
            .iter()
            .all(|g| g.confidence > 0.0 && g.confidence <= 1.0 && g.similarity == Some(1.0)),
        "exact clone groups must emit calibrated confidence and similarity=1.0: {:?}",
        multi_clones.groups.items
    );
    let max_conf = multi_clones
        .groups
        .items
        .iter()
        .map(|g| g.confidence)
        .fold(0.0_f32, f32::max);
    let strict_clones = engine
        .clones_with_options(
            4000,
            &CloneQueryOptions {
                paths: &multi_paths,
                min_confidence: (max_conf + 0.01).min(1.0),
                ..Default::default()
            },
        )
        .expect("min_confidence filtered clones");
    assert!(
        strict_clones.groups.items.is_empty(),
        "min_confidence above max group confidence must filter out all clone groups: {:?}",
        strict_clones.groups.items
    );
    assert!(!strict_clones.lsh_incomplete);
    assert_eq!(strict_clones.lsh_buckets_skipped, 0);
    assert_eq!(strict_clones.lsh_candidates_affected, 0);

    // 5. Unified `diagnostics_with_options` with delta + SQL filters.
    let diag = engine
        .diagnostics_with_options(
            8000,
            &DiagnosticsOptions {
                languages: &["python".to_string()],
                kinds: &["function".to_string()],
                min_confidence: 0.3,
                clone_kind: Some(CloneKind::Exact),
                include_churn: false,
                since: Some("main"),
                delta: true,
                ..Default::default()
            },
        )
        .expect("diagnostics delta");
    assert!(diag.delta_basis.is_some());
    assert!(diag
        .delta_basis
        .as_ref()
        .unwrap()
        .delta_incomplete
        .is_none());
    assert!(diag
        .dead
        .items
        .iter()
        .any(|r| r.symbol_name == "orphan_later" && r.delta_status == Some(DeltaStatus::New)));
    assert!(!diag
        .dead
        .items
        .iter()
        .any(|r| r.symbol_name == "legacy_dead"));

    // 6. Fail-closed when base generation is missing from store (fresh store indexed only at HEAD).
    let fresh_store_path = root.join(".devmap").join("head_only.sqlite");
    let fresh_store = Store::open(&fresh_store_path).expect("open head-only store");
    index_repo_at_head(
        &fresh_store,
        root,
        &[
            "legacy.py",
            "untouched.py",
            "dup_a.py",
            "dup_b.py",
            "dup_c.py",
            "new_dup_1.py",
            "new_dup_2.py",
            "legacy_dup_1.py",
            "legacy_dup_2.py",
        ],
    );
    let fresh_engine = StoreQueryEngine::new(&fresh_store);
    let incomplete_dead = fresh_engine
        .dead_symbols_with_options(
            4000,
            &DeadQueryOptions {
                filter: None,
                min_confidence: 0.0,
                since: Some("main"),
                delta: true,
            },
        )
        .expect("fail-closed dead delta");
    let incomplete_basis = incomplete_dead
        .delta_basis
        .as_ref()
        .expect("delta_basis present on missing base");
    assert_eq!(incomplete_basis.base_generation_id, None);
    assert!(
        incomplete_basis.delta_incomplete.is_some(),
        "missing base generation must set delta_incomplete, never silently pass clean: {incomplete_basis:?}"
    );
    assert!(incomplete_dead.items.is_empty());

    let incomplete_clones = fresh_engine
        .clones_with_options(
            4000,
            &CloneQueryOptions {
                since: Some("main"),
                delta: true,
                ..Default::default()
            },
        )
        .expect("fail-closed clones delta");
    assert!(incomplete_clones
        .delta_basis
        .as_ref()
        .and_then(|b| b.delta_incomplete.as_ref())
        .is_some());
    assert!(incomplete_clones.groups.items.is_empty());
}
