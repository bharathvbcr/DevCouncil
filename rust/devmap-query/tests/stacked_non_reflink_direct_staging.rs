//! Benchmark and parity tests for non-reflink direct stacked worktree staging
//! and adaptive base GC (`DEFAULT_BASES_MAX_BYTES = 4 GiB` + live-donor
//! protection against `Eviction::OverBudget`).
//!
//! Fails before the fix (on non-reflink filesystems like Linux ext4, stacked
//! provisioning previously wrote a duplicate cache copy into
//! `<common_git_dir>/devmap/bases/`, consuming ~3x donor store size, and
//! `gc_unused_bases` evicted a >1 GiB sole live-donor base under the 1 GiB cap)
//! and passes after.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use devmap_analyze::analyze;
use devmap_extract::extract_file;
use devmap_extract::paths::{registered_common_git_dir, store_path};
use devmap_query::stacked::{
    base_generation_dir, bases_root_dir, gc_bases_with_policy, gc_unused_bases,
    provision_stacked_worktree, BaseKey, BaseManifest, GcBasesPolicy, StackedStore,
    DEFAULT_BASES_MAX_BYTES, STACK_FORMAT_VERSION,
};
use devmap_query::{Budget, Request, StoreQueryEngine};
use devmap_resolve::Resolver;
use devmap_store::schema::{CURRENT_SCHEMA_VERSION, MIN_READER_SCHEMA_VERSION};
use devmap_store::seed::probe_reflink_supported;
use devmap_store::{GenerationWriteOpts, Store};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "devmap-nonreflink-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        make_tree_writable(&self.0);
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
fn make_tree_writable(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.is_dir() {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
            if let Ok(entries) = fs::read_dir(dir) {
                for entry in entries.flatten() {
                    make_tree_writable(&entry.path());
                }
            }
        } else if meta.is_file() {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o600));
        }
    }
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        // Git for Windows checks files out with CRLF under its default
        // autocrlf=true, which would make every lane look edited.
        .args(["-c", "core.autocrlf=false"])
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

fn dir_sqlite_bytes(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let p = entry.path();
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.is_dir() {
            total = total.saturating_add(dir_sqlite_bytes(&p));
        } else if meta.is_file()
            && p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e == "sqlite")
        {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

fn build_fixture_repo(label: &str) -> (TempDirGuard, PathBuf, Vec<(&'static str, &'static str)>) {
    let guard = TempDirGuard::new(label);
    let main = guard.path().join("main");
    fs::create_dir_all(&main).unwrap();

    run_git(&main, &["init", "-b", "main"]);
    run_git(&main, &["config", "user.email", "test@example.com"]);
    run_git(&main, &["config", "user.name", "Test"]);

    let files: Vec<(&'static str, &'static str)> = vec![
        (
            "src/core.rs",
            "pub fn compute(x: i32) -> i32 {\n    helper(x) + 1\n}\n\npub fn helper(v: i32) -> i32 {\n    v * 2\n}\n",
        ),
        (
            "src/service.rs",
            "use crate::core::compute;\n\npub fn handle_request(n: i32) -> i32 {\n    compute(n)\n}\n",
        ),
        (
            "src/orphan.rs",
            "pub fn unused_leaf() -> i32 {\n    99\n}\n",
        ),
        (
            "web/api.ts",
            "export function fetchStatus(): string {\n  return formatStatus('ok');\n}\n\nexport function formatStatus(s: string): string {\n  return `[${s}]`;\n}\n",
        ),
    ];

    for (rel, content) in &files {
        let p = main.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&p, content).unwrap();
    }
    run_git(&main, &["add", "."]);
    run_git(&main, &["commit", "-m", "initial fixture"]);
    let head = run_git(&main, &["rev-parse", "HEAD"]);

    let db = store_path(&main);
    fs::create_dir_all(db.parent().unwrap()).unwrap();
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

    (guard, main, files)
}

#[test]
fn non_reflink_direct_staging_bounds_disk_to_2x_preserves_format2_isolation_and_query_parity() {
    assert_eq!(MIN_READER_SCHEMA_VERSION, 30);
    assert_eq!(STACK_FORMAT_VERSION, 3);

    let (guard, main, _files) = build_fixture_repo("parity");
    let lane1 = guard.path().join("lane-1");
    let lane2 = guard.path().join("lane-2");
    run_git(
        &main,
        &["worktree", "add", "-b", "lane-1", lane1.to_str().unwrap()],
    );
    run_git(
        &main,
        &["worktree", "add", "-b", "lane-2", lane2.to_str().unwrap()],
    );

    let common = registered_common_git_dir(&main).unwrap();
    let bases_dir = bases_root_dir(&common);
    fs::create_dir_all(&bases_dir).unwrap();

    let donor_db = store_path(&main);
    let donor_bytes = fs::metadata(&donor_db).unwrap().len();
    assert!(donor_bytes > 0);

    let t0 = Instant::now();
    let lease1 = provision_stacked_worktree(&main, &lane1).unwrap();
    let provision_ms = t0.elapsed().as_millis();
    let lease2 = provision_stacked_worktree(&main, &lane2).unwrap();

    assert_eq!(lease1.format_version, STACK_FORMAT_VERSION);
    assert_eq!(lease2.format_version, STACK_FORMAT_VERSION);
    assert!(lease1.base.ctime_ns > 0);
    assert!(lease2.base.ctime_ns > 0);

    // Format-3 CAS shares one immutable blob under `<common_git_dir>/devmap/bases/blobs/`
    // with zero per-lane `stack/base.sqlite` copies on ALL filesystems (including
    // non-reflink Linux ext4), keeping total SQLite footprint <= 2x donor even
    // across multiple stacked worktrees.
    let _reflink = probe_reflink_supported(&bases_dir, lease1.base_dir().parent().unwrap());
    let bases_sqlite_bytes = dir_sqlite_bytes(&bases_dir);
    let lane1_private_stack = devmap_extract::paths::state_dir(&lane1)
        .join("codeintel")
        .join("stack");
    let lane2_private_stack = devmap_extract::paths::state_dir(&lane2)
        .join("codeintel")
        .join("stack");
    assert!(
        !lane1_private_stack.exists() && !lane2_private_stack.exists(),
        "Format-3 CAS lanes must not create private stack/base.sqlite copies"
    );
    let total_multi_lane_bytes = donor_bytes + bases_sqlite_bytes;
    let max_allowed = donor_bytes.saturating_mul(2) + (donor_bytes / 20) + 65_536;
    assert!(
        total_multi_lane_bytes <= max_allowed,
        "2-worktree SQLite footprint {total_multi_lane_bytes} B exceeded 2x donor ({donor_bytes} B); provision_ms={provision_ms}"
    );

    // Format-3 CAS: donor has its own writable inode, while lane1 and lane2
    // share the single sealed immutable CAS blob inode.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let donor_ino = fs::metadata(&donor_db).unwrap().ino();
        let lane1_ino = fs::metadata(lease1.base_sqlite_path()).unwrap().ino();
        let lane2_ino = fs::metadata(lease2.base_sqlite_path()).unwrap().ino();
        assert_ne!(donor_ino, lane1_ino, "lane1 must not share donor inode");
        assert_ne!(donor_ino, lane2_ino, "lane2 must not share donor inode");
        assert_eq!(
            lane1_ino, lane2_ino,
            "Format-3 lanes must share the single sealed CAS blob inode"
        );
        assert_eq!(lease1.base.ino, lane1_ino);
        assert_eq!(lease2.base.ino, lane2_ino);
    }

    // Query parity across standalone donor store vs direct-staged stacked lane
    // on every core query surface: search, dependencies, impact, trace,
    // dead_symbols, diagnostics, and file extraction.
    let plain_store = Store::open_read_only(&donor_db).unwrap();
    let plain_engine = StoreQueryEngine::new(&plain_store);

    let stacked1 = StackedStore::open(&lane1).unwrap();
    let stacked_engine = StoreQueryEngine::new(stacked1.base_store()).with_stacked(Some(&stacked1));

    let req = |q: &str| Request {
        query: q.to_string(),
        token_budget: Budget::SEARCH,
        min_confidence: 0.0,
        max_depth: 5,
    };

    // 1. Search parity
    let plain_search = plain_engine.search(req("compute")).unwrap();
    let stacked_search = stacked_engine.search(req("compute")).unwrap();
    assert!(!plain_search.items.is_empty());
    assert_eq!(
        serde_json::to_value(&plain_search.items).unwrap(),
        serde_json::to_value(&stacked_search.items).unwrap(),
        "search parity mismatch"
    );

    // 2. Dependencies parity
    let plain_deps = plain_engine.dependencies(req("handle_request")).unwrap();
    let stacked_deps = stacked_engine.dependencies(req("handle_request")).unwrap();
    assert_eq!(
        serde_json::to_value(&plain_deps.items).unwrap(),
        serde_json::to_value(&stacked_deps.items).unwrap(),
        "dependencies parity mismatch"
    );

    // 3. Impact parity
    let plain_impact = plain_engine.impact(req("helper")).unwrap();
    let stacked_impact = stacked_engine.impact(req("helper")).unwrap();
    assert_eq!(
        serde_json::to_value(&plain_impact.items).unwrap(),
        serde_json::to_value(&stacked_impact.items).unwrap(),
        "impact parity mismatch"
    );

    // 4. Trace parity
    let plain_trace = plain_engine.trace(req("compute")).unwrap();
    let stacked_trace = stacked_engine.trace(req("compute")).unwrap();
    assert_eq!(
        serde_json::to_value(&plain_trace.items).unwrap(),
        serde_json::to_value(&stacked_trace.items).unwrap(),
        "trace parity mismatch"
    );

    // 5. File extraction / symbols parity
    for rel in ["src/core.rs", "src/service.rs", "web/api.ts"] {
        let p_syms: Vec<String> = plain_engine
            .latest_extraction_for_path(rel)
            .unwrap()
            .expect("plain extraction present")
            .symbols
            .into_iter()
            .map(|s| s.name)
            .collect();
        let s_syms: Vec<String> = stacked_engine
            .latest_extraction_for_path(rel)
            .unwrap()
            .expect("stacked extraction present")
            .symbols
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(p_syms, s_syms, "symbols parity mismatch on {rel}");
    }

    // 6. Dead symbols & diagnostics parity
    let plain_dead = plain_engine.dead_symbols(100).unwrap();
    let stacked_dead = stacked_engine.dead_symbols(100).unwrap();
    assert_eq!(
        serde_json::to_value(&plain_dead.items).unwrap(),
        serde_json::to_value(&stacked_dead.items).unwrap(),
        "dead_symbols parity mismatch"
    );

    let plain_diag = plain_engine.diagnostics(4000, &[], false).unwrap();
    let stacked_diag = stacked_engine.diagnostics(4000, &[], false).unwrap();
    assert_eq!(plain_diag.unwired.paths, stacked_diag.unwired.paths);

    // 4. Strict `check_identity` including `ctime_ns`: changing metadata on
    // lane2's private `base.sqlite` (even restoring mode to 0444) advances
    // `ctime_ns` and MUST be refused by `StackedStore::open`.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let base2 = lease2.base_sqlite_path();
        fs::set_permissions(&base2, fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(&base2, fs::Permissions::from_mode(0o444)).unwrap();
        // If the filesystem updated ctime_ns (standard POSIX behavior on chmod),
        // StackedStore::open must refuse the lane.
        let now_meta = fs::metadata(&base2).unwrap();
        use std::os::unix::fs::MetadataExt;
        let now_ctime = u64::try_from(now_meta.ctime())
            .unwrap_or(0)
            .saturating_mul(1_000_000_000)
            .saturating_add(u64::try_from(now_meta.ctime_nsec()).unwrap_or(0));
        if now_ctime != lease2.base.ctime_ns {
            let err = StackedStore::open(&lane2)
                .expect_err("ctime_ns change must be refused by check_identity");
            assert!(
                err.to_string().contains("replaced or modified"),
                "unexpected identity error: {err:#}"
            );
        }
    }
}

#[test]
fn gc_bases_default_is_4gib_and_retains_live_donor_base_exceeding_1gib_and_tight_budget() {
    assert_eq!(DEFAULT_BASES_MAX_BYTES, 4 * 1024 * 1024 * 1024);

    let (_guard, main, _files) = build_fixture_repo("gc-over-1gib");
    let common = registered_common_git_dir(&main).unwrap();
    let main_canon = main.canonicalize().unwrap();
    let head = run_git(&main_canon, &["rev-parse", "HEAD"]);

    // Synthesize a live-donor published base whose `base.sqlite` is 1.1 GiB
    // (using a sparse file so it consumes zero real disk blocks in tests, while
    // `metadata().len()` reports > 1 GiB just like a GitPulse store).
    let epoch = "0123456789abcdef0123456789abcdef";
    let key = BaseKey::new(1, &head, &main_canon, epoch).unwrap();
    let entry_dir = base_generation_dir(&common, &key);
    fs::create_dir_all(&entry_dir).unwrap();

    let sparse_db = entry_dir.join("base.sqlite");
    let over_1gib: u64 = 1_100_000_000;
    let f = fs::File::create(&sparse_db).unwrap();
    f.set_len(over_1gib).unwrap();
    drop(f);

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let manifest = BaseManifest {
        format_version: STACK_FORMAT_VERSION,
        generation_id: 1,
        schema_version: CURRENT_SCHEMA_VERSION,
        source_repo_root: main_canon.to_string_lossy().into_owned(),
        head_sha: head,
        epoch: epoch.to_string(),
        created_at_unix_ms: now_ms,
        base_sqlite_sha256: "0".repeat(64),
        csr_sha256: None,
    };
    fs::write(
        entry_dir.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();

    // 1. Default `gc_unused_bases` (4 GiB budget) retains the >1 GiB live-donor base.
    let rep_default = gc_unused_bases(&common).unwrap();
    assert_eq!(rep_default.retained_generations, vec![1], "{rep_default:?}");
    assert!(
        rep_default.removed_generations.is_empty(),
        "{rep_default:?}"
    );
    assert!(entry_dir.is_dir());

    // 2. Even under the old 1 GiB cap (smaller than this single 1.1 GiB base),
    // the sole live donor's newest published base is protected from OverBudget.
    let tight_policy = GcBasesPolicy {
        max_bytes: Some(1024 * 1024 * 1024),
        ..GcBasesPolicy::default()
    };
    let rep_tight = gc_bases_with_policy(&common, &tight_policy).unwrap();
    assert_eq!(rep_tight.retained_generations, vec![1], "{rep_tight:?}");
    assert!(rep_tight.removed_generations.is_empty(), "{rep_tight:?}");
    assert!(entry_dir.is_dir());
}
