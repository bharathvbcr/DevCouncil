//! Format-3 content-addressed shared base store parity, zero-copy storage,
//! open-latency benchmark, lease-aware GC, and Format-2 migration tests.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use devmap_extract::extract_file;
use devmap_extract::paths::{
    registered_common_git_dir, stack_delta_path, stack_lease_path, store_path,
};
use devmap_query::stacked::{
    base_blob_dir, bases_blobs_dir, bases_leases_dir, gc_bases_with_policy, gc_unused_bases,
    lease_registry_path, open_lane_base_store, provision_stacked_worktree, GcBasesPolicy,
    StackLease, StackedStore, DEFAULT_BASES_MAX_BYTES, STACK_FORMAT_VERSION,
};
use devmap_query::{Request, StoreQueryEngine};
use devmap_store::{GenerationWriteOpts, Store};

fn private_stack_dir(lane: &Path) -> PathBuf {
    stack_lease_path(lane).parent().unwrap().join("stack")
}

struct TestDir(PathBuf);

impl TestDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "devmap-cas-parity-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        make_writable(&self.0);
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn make_writable(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        if meta.file_type().is_symlink() {
            return;
        }
        let mode = if meta.is_dir() { 0o755 } else { 0o644 };
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
        if meta.is_dir() {
            if let Ok(entries) = fs::read_dir(path) {
                for entry in entries.flatten() {
                    make_writable(&entry.path());
                }
            }
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn git(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(root)
        // Git for Windows checks a worktree out with CRLF under its default
        // autocrlf=true, which would make every lane look edited.
        .args(["-c", "core.autocrlf=false"])
        // git cannot create directories under a `\\?\` verbatim path, which is
        // what `canonicalize` gives on Windows.
        .args(args.iter().map(|arg| arg.trim_start_matches(r"\\?\")))
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed in {}: {}",
        root.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_git_repo(root: &Path) -> PathBuf {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("tests")).unwrap();
    fs::write(
        root.join("src/db.rs"),
        "pub fn run_query() -> i32 { 42 }\npub fn helper_query() -> i32 { run_query() + 1 }\n",
    )
    .unwrap();
    fs::write(
        root.join("src/api.rs"),
        "use crate::db;\npub fn handle_request() -> i32 { db::helper_query() }\n",
    )
    .unwrap();
    fs::write(
        root.join("src/unused.rs"),
        "pub(crate) fn dormant_helper() -> i32 { 7 }\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub mod api;\npub mod db;\npub mod unused;\npub fn entrypoint() -> i32 { api::handle_request() }\n",
    )
    .unwrap();
    fs::write(
        root.join("tests/smoke.rs"),
        "#[test]\nfn test_entrypoint() { let _ = entrypoint(); }\n",
    )
    .unwrap();
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.email", "cas-test@example.com"]);
    git(root, &["config", "user.name", "CAS Test"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);
    root.canonicalize().unwrap()
}

fn index_files(root: &Path, files: &[&str]) {
    let head = git(root, &["rev-parse", "HEAD"]);
    let db = store_path(root);
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    let store = Store::open(&db).unwrap();
    let root_canon = root.canonicalize().unwrap();
    store.bind_repo_root(&root_canon).unwrap();
    let mut exts = Vec::new();
    for rel in files {
        let src = fs::read_to_string(root.join(rel)).unwrap();
        exts.push(extract_file(rel, &src));
    }
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&exts);
    let resolution = resolver.resolve_all(&exts).unwrap();
    let analysis = devmap_analyze::analyze(&exts, &resolution);
    store
        .save_generation_with_metadata(
            &exts,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
            &head,
        )
        .unwrap();
    let _ = store.write_latest_csr_sidecar().unwrap();
}

fn add_worktree(main: &Path, parent: &Path, name: &str) -> PathBuf {
    let wt = parent.join(name);
    git(
        main,
        &["worktree", "add", "-q", "-b", name, wt.to_str().unwrap()],
    );
    wt.canonicalize().unwrap()
}

fn req(query: &str, max_depth: usize) -> Request<String> {
    Request {
        query: query.to_string(),
        token_budget: 4000,
        min_confidence: 0.0,
        max_depth,
    }
}

/// 3 stacked worktrees on a non-reflink filesystem share ONE immutable CAS blob
/// under `<common_git_dir>/devmap/bases/blobs/<sha256>/`, store ZERO per-lane
/// copies of `base.sqlite`, return identical answers across every query surface
/// compared to a standalone store, and stay well within the 400ms hook open budget.
#[test]
fn three_stacked_worktrees_share_one_cas_blob_with_zero_lane_copies_and_query_parity() {
    let tmp = TestDir::new("three-lanes");
    let donor = init_git_repo(&tmp.path().join("donor"));
    let base_files = [
        "src/db.rs",
        "src/api.rs",
        "src/unused.rs",
        "src/lib.rs",
        "tests/smoke.rs",
    ];
    index_files(&donor, &base_files);
    let common = registered_common_git_dir(&donor).unwrap();

    let lanes: Vec<PathBuf> = ["lane-1", "lane-2", "lane-3"]
        .iter()
        .map(|name| add_worktree(&donor, tmp.path(), name))
        .collect();
    let leases: Vec<StackLease> = lanes
        .iter()
        .map(|lane| provision_stacked_worktree(&donor, lane).unwrap())
        .collect();

    // 1. Format 3 + single shared CAS blob + zero per-lane base.sqlite copies.
    let expected_sha = leases[0]
        .base_blob_sha256
        .as_deref()
        .expect("Format-3 lease must record base_blob_sha256");
    for (lane, lease) in lanes.iter().zip(&leases) {
        assert_eq!(lease.format_version, STACK_FORMAT_VERSION);
        assert_eq!(STACK_FORMAT_VERSION, 3);
        assert_eq!(lease.base_blob_sha256.as_deref(), Some(expected_sha));
        assert_eq!(
            lease.base_dir(),
            base_blob_dir(&common, expected_sha),
            "every lane must point at the single shared CAS blob"
        );
        assert!(
            !private_stack_dir(lane).exists(),
            "lane {} must NOT contain a private stack/ copy of base.sqlite",
            lane.display()
        );
        assert!(
            stack_lease_path(lane).is_file(),
            "lane {} must contain stack_lease.json",
            lane.display()
        );
        assert!(
            lease_registry_path(&common, lane).is_file(),
            "common git dir must register a lease for {}",
            lane.display()
        );
    }

    let blob_dirs: Vec<_> = fs::read_dir(bases_blobs_dir(&common))
        .unwrap()
        .flatten()
        .filter(|e| e.path().is_dir())
        .collect();
    assert_eq!(
        blob_dirs.len(),
        1,
        "3 stacked worktrees must share exactly 1 CAS blob directory, found {}",
        blob_dirs.len()
    );

    // 2. Exact query parity across all query surfaces against the standalone donor store.
    let standalone_store = Store::open_read_only(store_path(&donor)).unwrap();
    let standalone_engine = StoreQueryEngine::new(&standalone_store);
    let standalone_search: Vec<String> = standalone_engine
        .search(req("run_query", 1))
        .unwrap()
        .items
        .into_iter()
        .map(|h| format!("{}:{}", h.file_path, h.symbol_name))
        .collect();
    let standalone_sem: Vec<String> = standalone_engine
        .search_semantic("handle request", 4000)
        .unwrap()
        .items
        .into_iter()
        .map(|h| h.symbol_name)
        .collect();
    let standalone_ask: Vec<String> = standalone_engine
        .ask("handle request", 4000, 0.0)
        .unwrap()
        .items
        .into_iter()
        .map(|h| h.symbol_name)
        .collect();
    let standalone_explore = standalone_engine
        .explore("helper_query", 10, 4000, 0.0, 2)
        .unwrap();
    let standalone_impact: Vec<String> = standalone_engine
        .impact(req("run_query", 5))
        .unwrap()
        .items
        .into_iter()
        .map(|e| format!("{}->{}", e.source_symbol, e.target_symbol))
        .collect();

    for lane in &lanes {
        let stacked = StackedStore::open(lane).unwrap();
        let engine = StoreQueryEngine::new(stacked.base_store()).with_stacked(Some(&stacked));

        let search: Vec<String> = engine
            .search(req("run_query", 1))
            .unwrap()
            .items
            .into_iter()
            .map(|h| format!("{}:{}", h.file_path, h.symbol_name))
            .collect();
        assert_eq!(search, standalone_search, "search parity for {lane:?}");

        let sem: Vec<String> = engine
            .search_semantic("handle request", 4000)
            .unwrap()
            .items
            .into_iter()
            .map(|h| h.symbol_name)
            .collect();
        assert_eq!(sem, standalone_sem, "search_semantic parity for {lane:?}");

        let ask: Vec<String> = engine
            .ask("handle request", 4000, 0.0)
            .unwrap()
            .items
            .into_iter()
            .map(|h| h.symbol_name)
            .collect();
        assert_eq!(ask, standalone_ask, "ask parity for {lane:?}");

        let explore = engine.explore("helper_query", 10, 4000, 0.0, 2).unwrap();
        assert_eq!(
            explore.definitions.items.len(),
            standalone_explore.definitions.items.len(),
            "explore parity for {lane:?}"
        );

        let impact: Vec<String> = engine
            .impact(req("run_query", 5))
            .unwrap()
            .items
            .into_iter()
            .map(|e| format!("{}->{}", e.source_symbol, e.target_symbol))
            .collect();
        assert_eq!(impact, standalone_impact, "impact parity for {lane:?}");
    }

    // 3. Per-lane delta isolation: edit lane-1, sync delta, verify lane-1 sees
    // the new symbol while lane-2 & lane-3 remain completely unaffected.
    fs::write(
        lanes[0].join("src/api.rs"),
        "use crate::db;\npub fn handle_request() -> i32 { db::helper_query() }\npub fn lane1_only_endpoint() -> i32 { db::run_query() }\n",
    )
    .unwrap();
    {
        let mut s1 = StackedStore::open(&lanes[0]).unwrap();
        let sync = s1.sync_worktree().unwrap();
        assert_eq!(sync.synced_files, 1);
    }
    assert!(stack_delta_path(&lanes[0]).is_file());
    assert!(!stack_delta_path(&lanes[1]).exists());
    let s1 = StackedStore::open(&lanes[0]).unwrap();
    let e1 = StoreQueryEngine::new(s1.base_store()).with_stacked(Some(&s1));
    assert!(
        !e1.search(req("lane1_only_endpoint", 1))
            .unwrap()
            .items
            .is_empty(),
        "lane-1 must serve its synced delta symbol"
    );
    let s2 = StackedStore::open(&lanes[1]).unwrap();
    let e2 = StoreQueryEngine::new(s2.base_store()).with_stacked(Some(&s2));
    assert!(
        e2.search(req("lane1_only_endpoint", 1))
            .unwrap()
            .items
            .is_empty(),
        "lane-2 must not see lane-1's delta"
    );

    // 4. Open-latency benchmark: 20 opens must stay well under the 400 ms hook budget.
    let mut open_samples = Vec::with_capacity(20);
    for _ in 0..20 {
        let start = Instant::now();
        let s = StackedStore::open(&lanes[1]).unwrap();
        open_samples.push(start.elapsed());
        drop(s);
    }
    open_samples.sort();
    let p95 = open_samples[18];
    assert!(
        p95 < Duration::from_millis(400),
        "Format-3 StackedStore::open p95 latency {p95:?} exceeded 400ms hook budget"
    );
}

/// Lease-aware GC raises the default budget to 4 GiB, never evicts a leased or
/// live-donor newest blob even when `max_bytes` is smaller than the blob, and
/// expires the lease + reclaims the blob once a registered worktree is deleted.
#[test]
fn lease_aware_gc_protects_over_budget_leased_blob_and_reclaims_after_worktree_removal() {
    assert_eq!(
        DEFAULT_BASES_MAX_BYTES,
        4 * 1024 * 1024 * 1024,
        "DEFAULT_BASES_MAX_BYTES must be 4 GiB"
    );

    let tmp = TestDir::new("lease-gc");
    let donor = init_git_repo(&tmp.path().join("donor"));
    let base_files = [
        "src/db.rs",
        "src/api.rs",
        "src/unused.rs",
        "src/lib.rs",
        "tests/smoke.rs",
    ];
    index_files(&donor, &base_files);
    let common = registered_common_git_dir(&donor).unwrap();

    let lane_a = add_worktree(&donor, tmp.path(), "lane-a");
    let lease_a = provision_stacked_worktree(&donor, &lane_a).unwrap();
    let blob_a = lease_a.base_dir();
    assert!(blob_a.is_dir());

    // Advance donor to gen 2 and provision lane-b.
    fs::write(donor.join("src/v2.rs"), "pub fn gen_two() -> i32 { 2 }\n").unwrap();
    git(&donor, &["add", "src/v2.rs"]);
    git(&donor, &["commit", "-q", "-m", "gen2"]);
    index_files(
        &donor,
        &[
            "src/db.rs",
            "src/api.rs",
            "src/unused.rs",
            "src/lib.rs",
            "src/v2.rs",
            "tests/smoke.rs",
        ],
    );
    let lane_b = add_worktree(&donor, tmp.path(), "lane-b");
    let lease_b = provision_stacked_worktree(&donor, &lane_b).unwrap();
    let blob_b = lease_b.base_dir();
    assert_ne!(blob_a, blob_b);

    // Run GC with an aggressive 1-byte budget (simulating an over-budget >1 GiB base).
    // Both gen-1 (actively leased by lane-a) and gen-2 (leased by lane-b + donor's newest)
    // MUST be exempt from OverBudget eviction.
    let tight_policy = GcBasesPolicy {
        max_bytes: Some(1),
        ..GcBasesPolicy::automatic()
    };
    let rep1 = gc_bases_with_policy(&common, &tight_policy).unwrap();
    assert!(
        rep1.removed_generations.is_empty(),
        "GC must not evict leased or newest-donor blobs even under 1-byte budget: {rep1:?}"
    );
    assert_eq!(rep1.removed_expired_leases, 0);
    assert!(
        blob_a.is_dir(),
        "leased gen-1 blob must survive over-budget GC"
    );
    assert!(
        blob_b.is_dir(),
        "newest gen-2 blob must survive over-budget GC"
    );
    StackedStore::open(&lane_a).expect("lane-a still opens after over-budget GC");
    StackedStore::open(&lane_b).expect("lane-b still opens after over-budget GC");

    // Delete lane-a via git worktree remove; the next GC pass must expire lane-a's
    // lease and reclaim gen-1's blob while keeping lane-b's gen-2 blob intact.
    git(
        &donor,
        &["worktree", "remove", "--force", lane_a.to_str().unwrap()],
    );
    let rep2 = gc_unused_bases(&common).unwrap();
    assert_eq!(rep2.removed_expired_leases, 1, "{rep2:?}");
    assert_eq!(
        rep2.removed_generations,
        vec![lease_a.generation_id],
        "{rep2:?}"
    );
    assert!(
        !lease_registry_path(&common, &lane_a).exists(),
        "expired lease file must be removed from bases/leases/"
    );
    assert!(
        !blob_a.exists(),
        "unreferenced gen-1 blob must be reclaimed"
    );
    assert!(blob_b.is_dir(), "gen-2 blob must remain intact");
    assert_eq!(
        fs::read_dir(bases_leases_dir(&common))
            .unwrap()
            .flatten()
            .count(),
        1,
        "only lane-b's lease should remain"
    );
    StackedStore::open(&lane_b).expect("lane-b still opens after lane-a's blob is reclaimed");
}

/// Format-2 legacy leases (with private `stack/base.sqlite` and no
/// `base_blob_sha256`) continue to open cleanly during migration.
#[test]
fn format_2_legacy_lease_still_opens_during_migration() {
    let tmp = TestDir::new("format2-compat");
    let donor = init_git_repo(&tmp.path().join("donor"));
    let base_files = [
        "src/db.rs",
        "src/api.rs",
        "src/unused.rs",
        "src/lib.rs",
        "tests/smoke.rs",
    ];
    index_files(&donor, &base_files);

    let lane = add_worktree(&donor, tmp.path(), "lane-v2");
    let lease_v3 = provision_stacked_worktree(&donor, &lane).unwrap();

    // Materialize a legacy Format-2 private `stack/base.sqlite` copy and rewrite
    // `stack_lease.json` as Format 2 (omitting `base_blob_sha256` and `common_git_dir`).
    let private_dir = private_stack_dir(&lane);
    fs::create_dir_all(&private_dir).unwrap();
    let private_base = private_dir.join("base.sqlite");
    fs::copy(lease_v3.base_sqlite_path(), &private_base).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&private_base, fs::Permissions::from_mode(0o444)).unwrap();
    }
    let meta = fs::metadata(&private_base).unwrap();
    #[cfg(unix)]
    let (mtime_ns, ctime_ns, ino, dev) = {
        use std::os::unix::fs::MetadataExt;
        (
            meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128,
            meta.ctime() as i128 * 1_000_000_000 + meta.ctime_nsec() as i128,
            meta.ino(),
            meta.dev(),
        )
    };
    #[cfg(not(unix))]
    let (mtime_ns, ctime_ns, ino, dev) = (0i128, 0i128, 0u64, 0u64);

    let mut v2_json = serde_json::to_value(&lease_v3).unwrap();
    v2_json["format_version"] = serde_json::json!(2);
    v2_json.as_object_mut().unwrap().remove("base_blob_sha256");
    v2_json.as_object_mut().unwrap().remove("common_git_dir");
    v2_json.as_object_mut().unwrap().remove("csr");
    v2_json["base"]["len"] = serde_json::json!(meta.len());
    v2_json["base"]["mtime_ns"] = serde_json::json!(mtime_ns);
    v2_json["base"]["ctime_ns"] = serde_json::json!(ctime_ns);
    v2_json["base"]["ino"] = serde_json::json!(ino);
    v2_json["base"]["dev"] = serde_json::json!(dev);
    fs::write(
        stack_lease_path(&lane),
        serde_json::to_vec_pretty(&v2_json).unwrap(),
    )
    .unwrap();

    // Both `StackedStore::open` and `open_lane_base_store` must read the Format-2 lane.
    let stacked = StackedStore::open(&lane).expect("Format-2 lease must open during migration");
    assert_eq!(stacked.lease().format_version, 2);
    assert!(!stacked.symbols_for_file("src/db.rs").unwrap().is_empty());
    let mcp_base = open_lane_base_store(&private_base)
        .expect("open_lane_base_store must open Format-2 private base");
    assert_eq!(
        mcp_base.latest_generation_head_sha().unwrap().as_deref(),
        Some(lease_v3.head_sha.as_str())
    );
}
