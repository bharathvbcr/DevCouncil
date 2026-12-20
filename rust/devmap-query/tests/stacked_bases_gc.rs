//! Collection of the shared base snapshots under
//! `<common_git_dir>/devmap/bases/`: what it removes (superseded
//! generations, every entry of a donor checkout that is gone, abandoned
//! staging directories, entries past the age or byte bound), what it must never
//! touch (a staging directory a live publisher may own, the entry provisioning
//! just admitted, symlinks and names that are not its own), how it bounds one
//! pass, and how it behaves under lock contention, concurrent provisioning and
//! filesystem errors.
//!
//! Ported from Waylode's `src-tauri/tests/stacked_bases_gc.rs`, whose
//! `gc_leaves_staging_dirs_and_an_orphaned_donors_newest_generation` pinned
//! the two gaps the tests below close.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use devmap_extract::extract_file;
use devmap_extract::paths::{registered_common_git_dir, store_path};
use devmap_query::stacked::{
    base_generation_dir, bases_root_dir, gc_bases_best_effort, gc_bases_with_policy,
    gc_unused_bases, gc_unused_bases_waiting, provision_stacked_worktree,
    provision_stacked_worktree_with_gc, BaseKey, BaseManifest, GcBasesPolicy, GcBasesReport,
    StackedStore, BASES_LOCK_WAIT, DEFAULT_BASES_MAX_BYTES, STACK_FORMAT_VERSION,
};
use devmap_resolve::model::ResolutionResult;
use devmap_store::schema::CURRENT_SCHEMA_VERSION;
use devmap_store::{GenerationWriteOpts, Store, WriterLockHeld};

struct TestDir(PathBuf);

impl TestDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "devmap-bases-gc-{label}-{}-{n}",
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

/// Base entries are sealed read-only; open everything up so cleanup succeeds.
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
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn init_git_repo(dir: &Path) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["config", "user.email", "test@example.com"]);
    git(dir, &["config", "user.name", "Test"]);
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join("src/lib.rs"), "pub fn base() {}\n").unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "initial"]);
    dir.canonicalize().unwrap()
}

fn add_worktree(main_repo: &Path, parent: &Path, name: &str) -> PathBuf {
    let wt = parent.join(name);
    git(
        main_repo,
        &["worktree", "add", "-q", "-b", name, wt.to_str().unwrap()],
    );
    wt.canonicalize().unwrap()
}

/// A detached linked worktree at the main checkout's HEAD: a lane to stack.
fn add_lane(main_repo: &Path, parent: &Path, name: &str) -> PathBuf {
    let head = git(main_repo, &["rev-parse", "HEAD"]);
    let wt = parent.join(name);
    git(
        main_repo,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            wt.to_str().unwrap(),
            &head,
        ],
    );
    wt.canonicalize().unwrap()
}

/// Index `root` at its HEAD: one generation whose extraction matches the tree.
fn index_checkout(root: &Path) {
    let head = git(root, &["rev-parse", "HEAD"]);
    let source = fs::read_to_string(root.join("src/lib.rs")).unwrap();
    let extraction = extract_file("src/lib.rs", &source);
    let db = store_path(root);
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    let store = Store::open(&db).unwrap();
    let opts = GenerationWriteOpts {
        repo_root: Some(root.to_string_lossy().into_owned()),
        ..Default::default()
    };
    store
        .save_generation_with_metadata(
            &[extraction],
            &ResolutionResult {
                edges: Vec::new(),
                unresolved: Vec::new(),
                receiver_types: Default::default(),
                reexport_chains: Default::default(),
            },
            &devmap_analyze::AnalysisSummary {
                total_files: 1,
                ..Default::default()
            },
            opts,
            &head,
        )
        .unwrap();
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// A published-looking entry written by hand: the collector judges entries by
/// name and manifest, so no store needs to be built for most cases.
fn write_synthetic_base(
    common_git_dir: &Path,
    donor_root: &Path,
    generation_id: u32,
    head_char: char,
    created_at_unix_ms: u64,
    payload_bytes: usize,
) -> (BaseKey, PathBuf) {
    let head_sha: String = std::iter::repeat_n(head_char, 40).collect();
    let epoch: String = std::iter::repeat_n('a', 32).collect();
    let key = BaseKey::new(generation_id, &head_sha, donor_root, &epoch).unwrap();
    let dir = base_generation_dir(common_git_dir, &key);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("base.sqlite"), vec![0x5Au8; payload_bytes]).unwrap();
    let manifest = BaseManifest {
        format_version: STACK_FORMAT_VERSION,
        generation_id,
        schema_version: CURRENT_SCHEMA_VERSION,
        source_repo_root: donor_root.to_string_lossy().into_owned(),
        head_sha,
        epoch,
        created_at_unix_ms,
        base_sqlite_sha256: "0".repeat(64),
        csr_sha256: None,
    };
    fs::write(
        dir.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    (key, dir)
}

/// The name a publisher gives its staging directory for `key`.
fn stage_dir(common_git_dir: &Path, key: &BaseKey, pid: u32, unix_ms: u64) -> PathBuf {
    bases_root_dir(common_git_dir).join(format!(".stage-{}-{pid}-{unix_ms}", key.dir_name()))
}

fn stage_key(donor_root: &Path, generation_id: u32) -> BaseKey {
    let head_sha: String = std::iter::repeat_n('e', 40).collect();
    let epoch: String = std::iter::repeat_n('b', 32).collect();
    BaseKey::new(generation_id, &head_sha, donor_root, &epoch).unwrap()
}

fn write_stage(path: &Path, bytes: usize) {
    fs::create_dir_all(path).unwrap();
    fs::write(path.join("base.sqlite"), vec![1u8; bytes]).unwrap();
}

/// The pid of a process that has exited and been reaped.
fn dead_pid() -> u32 {
    let mut child = Command::new("true").spawn().expect("spawn true");
    let pid = child.id();
    child.wait().unwrap();
    pid
}

/// A child process that stays alive until killed.
struct LiveChild(std::process::Child);

impl LiveChild {
    fn spawn() -> Self {
        Self(
            Command::new("sleep")
                .arg("60")
                .spawn()
                .expect("spawn sleep"),
        )
    }

    fn pid(&self) -> u32 {
        self.0.id()
    }
}

impl Drop for LiveChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn policy_without_bounds() -> GcBasesPolicy {
    GcBasesPolicy {
        max_bytes: None,
        max_age: None,
        ..GcBasesPolicy::default()
    }
}

#[test]
fn gc_removes_superseded_generations_and_keeps_the_newest_per_donor() {
    let tmp = TestDir::new("superseded");
    let main = init_git_repo(&tmp.path().join("main"));
    let donor_a = add_worktree(&main, tmp.path(), "donor-a");
    let common = registered_common_git_dir(&main).unwrap();

    let now = now_unix_ms();
    let (_, main_old) = write_synthetic_base(&common, &main, 1, '1', now - 5_000, 8192);
    let (_, main_new) = write_synthetic_base(&common, &main, 2, '2', now - 1_000, 8192);
    let (_, donor_a_only) = write_synthetic_base(&common, &donor_a, 3, '3', now, 4096);

    let report = gc_unused_bases_waiting(&common, BASES_LOCK_WAIT).unwrap();
    assert_eq!(report.removed_generations, vec![1]);
    assert_eq!(report.retained_generations, vec![2, 3]);
    assert_eq!(report.removed_orphaned_donors, 0);
    assert!(report.reclaimed_bytes >= 8192, "{report:?}");
    assert!(report.retained_bytes >= 8192 + 4096, "{report:?}");
    assert!(!main_old.exists());
    assert!(main_new.is_dir());
    assert!(donor_a_only.is_dir());

    // A second pass has nothing left to remove: the set is bounded at one
    // generation per donor.
    let again = gc_unused_bases(&common).unwrap();
    assert!(again.removed_generations.is_empty(), "{again:?}");
    assert_eq!(again.retained_generations, vec![2, 3]);
}

#[test]
fn gc_reclaims_a_staging_dir_whose_publisher_is_gone() {
    // Gap 1: a publisher killed mid-publish leaves `.stage-*` behind, and
    // nothing used to reclaim it.
    let tmp = TestDir::new("dead-stage");
    let main = init_git_repo(&tmp.path().join("main"));
    let common = registered_common_git_dir(&main).unwrap();
    let key = stage_key(&main, 4);
    // Fresh by its timestamp, so only the dead owner can justify removing it.
    let stage = stage_dir(&common, &key, dead_pid(), now_unix_ms());
    write_stage(&stage, 4096);

    let report = gc_unused_bases(&common).unwrap();
    assert_eq!(report.removed_stale_stages, 1, "{report:?}");
    assert_eq!(report.retained_stages, 0, "{report:?}");
    assert!(report.reclaimed_bytes >= 4096, "{report:?}");
    assert!(
        !stage.exists(),
        "an abandoned staging dir must be reclaimed"
    );
}

#[test]
fn gc_reclaims_an_orphaned_donors_newest_generation() {
    // Gap 2: the last generation of a donor whose worktree was removed has no
    // newer sibling to supersede it, so it used to stay forever.
    let tmp = TestDir::new("orphan");
    let main = init_git_repo(&tmp.path().join("main"));
    let donor = add_worktree(&main, tmp.path(), "donor-gone");
    let common = registered_common_git_dir(&main).unwrap();

    let now = now_unix_ms();
    let (_, main_snap) = write_synthetic_base(&common, &main, 1, 'a', now, 4096);
    let (_, orphan_old) = write_synthetic_base(&common, &donor, 2, 'b', now - 1_000, 4096);
    let (_, orphan_snap) = write_synthetic_base(&common, &donor, 3, 'c', now, 4096);
    git(
        &main,
        &["worktree", "remove", "--force", donor.to_str().unwrap()],
    );

    let report = gc_unused_bases(&common).unwrap();
    assert_eq!(report.removed_generations, vec![2, 3], "{report:?}");
    assert_eq!(report.removed_orphaned_donors, 2, "{report:?}");
    assert_eq!(report.retained_generations, vec![1]);
    assert!(!orphan_snap.exists());
    assert!(!orphan_old.exists());
    assert!(main_snap.is_dir(), "a live donor's newest entry stays");
}

#[test]
fn a_donor_directory_left_without_its_registration_is_orphaned() {
    // `git worktree prune` after the directory lost its `.git`: the path is
    // there but it is no checkout of this repository any more.
    let tmp = TestDir::new("unregistered");
    let main = init_git_repo(&tmp.path().join("main"));
    let donor = add_worktree(&main, tmp.path(), "donor-unregistered");
    let common = registered_common_git_dir(&main).unwrap();
    let (_, snap) = write_synthetic_base(&common, &donor, 5, 'd', now_unix_ms(), 1024);
    fs::remove_file(donor.join(".git")).unwrap();
    git(&main, &["worktree", "prune"]);
    assert!(donor.is_dir());

    let report = gc_unused_bases(&common).unwrap();
    assert_eq!(report.removed_orphaned_donors, 1, "{report:?}");
    assert!(!snap.exists());
}

#[test]
fn an_entry_whose_manifest_names_another_donor_is_not_called_orphaned() {
    // The manifest's donor must hash to the directory's own `src8`; one that
    // does not (damaged, or forged) cannot be trusted to say the donor is gone.
    let tmp = TestDir::new("forged-manifest");
    let main = init_git_repo(&tmp.path().join("main"));
    let common = registered_common_git_dir(&main).unwrap();
    let (_, dir) = write_synthetic_base(&common, &main, 6, 'f', now_unix_ms(), 1024);
    let manifest_path = dir.join("manifest.json");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    manifest["source_repo_root"] = serde_json::Value::from("/nonexistent/donor");
    fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();

    let report = gc_bases_with_policy(&common, &policy_without_bounds()).unwrap();
    assert_eq!(report.removed_orphaned_donors, 0, "{report:?}");
    assert_eq!(report.retained_generations, vec![6]);
    assert!(dir.is_dir());
}

#[test]
fn a_staging_dir_a_live_publisher_may_own_stays_inside_the_grace_window() {
    let tmp = TestDir::new("live-stage");
    let main = init_git_repo(&tmp.path().join("main"));
    let common = registered_common_git_dir(&main).unwrap();
    let live = LiveChild::spawn();
    let now = now_unix_ms();

    let live_fresh = stage_dir(&common, &stage_key(&main, 1), live.pid(), now);
    let own_fresh = stage_dir(&common, &stage_key(&main, 2), std::process::id(), now);
    let live_old = stage_dir(
        &common,
        &stage_key(&main, 3),
        live.pid(),
        now - 2 * 60 * 60 * 1000,
    );
    for stage in [&live_fresh, &own_fresh, &live_old] {
        write_stage(stage, 512);
    }

    let report = gc_unused_bases(&common).unwrap();
    assert_eq!(report.removed_stale_stages, 1, "{report:?}");
    assert_eq!(report.retained_stages, 2, "{report:?}");
    assert!(live_fresh.is_dir(), "a live owner's fresh stage must stay");
    assert!(
        own_fresh.is_dir(),
        "this process's own fresh stage must stay"
    );
    assert!(!live_old.exists(), "a stage past the grace window goes");

    // Without a grace window only a dead owner frees a stage.
    let no_grace = GcBasesPolicy {
        stage_grace_window: None,
        ..GcBasesPolicy::default()
    };
    write_stage(&live_old, 512);
    let report = gc_bases_with_policy(&common, &no_grace).unwrap();
    assert_eq!(report.removed_stale_stages, 0, "{report:?}");
    assert!(live_old.is_dir());
}

#[test]
fn a_held_bases_lock_refuses_the_strict_pass_and_skips_the_best_effort_one() {
    // A publisher holding the lock may be writing its stage: neither pass may
    // touch anything while the lock is held.
    let tmp = TestDir::new("lock-held");
    let main = init_git_repo(&tmp.path().join("main"));
    let common = registered_common_git_dir(&main).unwrap();
    let now = now_unix_ms();
    let (_, superseded) = write_synthetic_base(&common, &main, 1, 'c', now - 2_000, 4096);
    let _ = write_synthetic_base(&common, &main, 2, 'd', now, 4096);
    let in_flight = stage_dir(&common, &stage_key(&main, 3), dead_pid(), now);
    write_stage(&in_flight, 128);

    let held = Store::lock_file_at(
        &bases_root_dir(&common).join(".lock"),
        Duration::from_secs(5),
    )
    .unwrap();

    let err = gc_unused_bases_waiting(&common, Duration::from_millis(120))
        .expect_err("a held bases lock must refuse the strict pass");
    assert!(
        err.downcast_ref::<WriterLockHeld>().is_some(),
        "contention must be the typed refusal: {err:#}"
    );
    assert!(err.to_string().contains("another devmap writer"), "{err:#}");

    let started = Instant::now();
    let report = gc_bases_best_effort(
        &common,
        &GcBasesPolicy {
            lock_wait: Duration::from_millis(120),
            ..GcBasesPolicy::automatic()
        },
    )
    .expect("contention is not an error for the best-effort pass");
    assert!(report.skipped_due_to_lock, "{report:?}");
    assert!(report.removed_generations.is_empty());
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(superseded.is_dir());
    assert!(in_flight.is_dir());
    drop(held);

    let report = gc_unused_bases(&common).unwrap();
    assert_eq!(report.removed_generations, vec![1]);
    assert_eq!(report.removed_stale_stages, 1);
}

#[test]
fn missing_bases_directory_is_an_empty_report_and_a_non_directory_is_an_error() {
    let tmp = TestDir::new("missing");
    let main = init_git_repo(&tmp.path().join("main"));
    let common = registered_common_git_dir(&main).unwrap();
    assert!(!bases_root_dir(&common).exists());

    assert_eq!(gc_unused_bases(&common).unwrap(), GcBasesReport::default());
    assert_eq!(
        gc_bases_best_effort(&common, &GcBasesPolicy::automatic()).unwrap(),
        GcBasesReport::default()
    );
    assert!(
        !bases_root_dir(&common).exists(),
        "a pass with nothing to collect must not create the directory"
    );

    fs::create_dir_all(common.join("devmap")).unwrap();
    fs::write(bases_root_dir(&common), b"not a directory").unwrap();
    assert!(gc_unused_bases(&common).is_err());
    assert!(gc_bases_best_effort(&common, &GcBasesPolicy::automatic()).is_err());

    assert!(gc_unused_bases(&tmp.path().join("no-such-common-dir")).is_err());
}

#[cfg(unix)]
#[test]
fn symlinks_files_and_foreign_names_are_left_alone() {
    let tmp = TestDir::new("odd-entries");
    let main = init_git_repo(&tmp.path().join("main"));
    let common = registered_common_git_dir(&main).unwrap();
    let bases = bases_root_dir(&common);
    let now = now_unix_ms();
    let (_, newest) = write_synthetic_base(&common, &main, 9, '9', now, 64);

    // An outside directory reachable through links that look like ours.
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("precious"), b"keep me").unwrap();
    let old_key = stage_key(&main, 1);
    let gen_link = bases.join(old_key.dir_name());
    std::os::unix::fs::symlink(&outside, &gen_link).unwrap();
    let stage_link = stage_dir(&common, &stage_key(&main, 2), dead_pid(), now);
    std::os::unix::fs::symlink(&outside, &stage_link).unwrap();
    // A regular file with an entry's name, a legacy entry, and stage-like
    // names that do not parse.
    let gen_file = bases.join(stage_key(&main, 3).dir_name());
    fs::write(&gen_file, b"file").unwrap();
    let legacy = bases.join("gen-4");
    fs::create_dir_all(&legacy).unwrap();
    let odd_stage = bases.join(".stage-whatever");
    fs::create_dir_all(&odd_stage).unwrap();
    let odd_pid = bases.join(format!(
        ".stage-{}-x1-{now}",
        stage_key(&main, 5).dir_name()
    ));
    fs::create_dir_all(&odd_pid).unwrap();

    let report = gc_unused_bases(&common).unwrap();
    assert_eq!(report.retained_generations, vec![9], "{report:?}");
    assert!(report.removed_generations.is_empty(), "{report:?}");
    assert_eq!(report.removed_stale_stages, 0, "{report:?}");
    assert!(newest.is_dir());
    assert!(fs::symlink_metadata(&gen_link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(fs::symlink_metadata(&stage_link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read(outside.join("precious")).unwrap(), b"keep me");
    assert!(gen_file.is_file());
    assert!(legacy.is_dir());
    assert!(odd_stage.is_dir());
    assert!(odd_pid.is_dir());
}

#[cfg(unix)]
#[test]
fn an_entry_that_cannot_be_removed_fails_the_strict_pass_and_is_reported_by_the_best_effort_one() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TestDir::new("permission");
    let main = init_git_repo(&tmp.path().join("main"));
    let common = registered_common_git_dir(&main).unwrap();
    let bases = bases_root_dir(&common);
    let now = now_unix_ms();
    let (_, superseded) = write_synthetic_base(&common, &main, 1, '1', now - 1_000, 256);
    let _ = write_synthetic_base(&common, &main, 2, '2', now, 256);
    // The lock file must exist before the directory is sealed.
    drop(Store::lock_file_at(&bases.join(".lock"), Duration::from_secs(1)).unwrap());
    fs::set_permissions(&bases, fs::Permissions::from_mode(0o555)).unwrap();
    if fs::write(bases.join("probe"), b"x").is_ok() {
        // Running as root: a read-only directory is writable, so the error this
        // test needs cannot be produced.
        fs::set_permissions(&bases, fs::Permissions::from_mode(0o755)).unwrap();
        eprintln!("skipped: running as root, a read-only directory is writable");
        return;
    }

    let strict = gc_unused_bases(&common);
    let best_effort = gc_bases_best_effort(&common, &GcBasesPolicy::automatic());
    fs::set_permissions(&bases, fs::Permissions::from_mode(0o755)).unwrap();

    let err = strict.expect_err("an entry that cannot be removed must fail the strict pass");
    assert!(
        format!("{err:#}").contains(&superseded.display().to_string()),
        "{err:#}"
    );
    let report = best_effort.expect("the best-effort pass reports, it does not fail");
    assert_eq!(report.failures.len(), 1, "{report:?}");
    assert!(report.removed_generations.is_empty(), "{report:?}");
    assert_eq!(
        report.retained_generations,
        vec![1, 2],
        "an entry still on disk is retained"
    );
    assert!(superseded.is_dir());

    let report = gc_unused_bases(&common).unwrap();
    assert_eq!(report.removed_generations, vec![1]);
}

#[test]
fn one_pass_is_bounded_and_defers_the_rest() {
    let tmp = TestDir::new("bounded");
    let main = init_git_repo(&tmp.path().join("main"));
    let common = registered_common_git_dir(&main).unwrap();
    let now = now_unix_ms();
    for generation in 1..=6u32 {
        let head = char::from_digit(generation, 10).unwrap();
        write_synthetic_base(
            &common,
            &main,
            generation,
            head,
            now - 10_000 + u64::from(generation),
            64,
        );
    }
    let stage = stage_dir(&common, &stage_key(&main, 7), dead_pid(), now);
    write_stage(&stage, 64);

    let two = GcBasesPolicy {
        max_removals: 2,
        ..policy_without_bounds()
    };
    let report = gc_bases_with_policy(&common, &two).unwrap();
    assert_eq!(report.removed_generations, vec![1, 2], "{report:?}");
    assert_eq!(
        report.deferred, 4,
        "3 superseded entries and a stage: {report:?}"
    );
    assert_eq!(report.retained_generations, vec![3, 4, 5, 6]);
    assert!(stage.is_dir());

    let no_time = GcBasesPolicy {
        time_budget: Duration::ZERO,
        ..policy_without_bounds()
    };
    let report = gc_bases_with_policy(&common, &no_time).unwrap();
    assert!(report.removed_generations.is_empty(), "{report:?}");
    assert_eq!(report.deferred, 4, "{report:?}");

    let report = gc_unused_bases(&common).unwrap();
    assert_eq!(report.removed_generations, vec![3, 4, 5]);
    assert_eq!(report.removed_stale_stages, 1);
    assert_eq!(report.deferred, 0);
    assert_eq!(report.retained_generations, vec![6]);
}

#[test]
fn byte_cap_and_age_evict_the_oldest_and_never_the_protected_entry() {
    let tmp = TestDir::new("cap-age");
    let main = init_git_repo(&tmp.path().join("main"));
    let donor_a = add_worktree(&main, tmp.path(), "donor-a");
    let donor_b = add_worktree(&main, tmp.path(), "donor-b");
    let common = registered_common_git_dir(&main).unwrap();
    let now = now_unix_ms();
    let (_, oldest) = write_synthetic_base(&common, &main, 1, '1', now - 3_000, 10_000);
    let (_, middle) = write_synthetic_base(&common, &donor_a, 2, '2', now - 2_000, 10_000);
    let (key_b, newest) = write_synthetic_base(&common, &donor_b, 3, '3', now - 1_000, 10_000);

    let cap = GcBasesPolicy {
        max_bytes: Some(15_000),
        max_age: None,
        ..GcBasesPolicy::default()
    };
    let report = gc_bases_with_policy(&common, &cap).unwrap();
    assert_eq!(report.removed_generations, vec![1, 2], "{report:?}");
    assert!(report.retained_bytes <= 15_000, "{report:?}");
    assert!(!oldest.exists() && !middle.exists() && newest.is_dir());

    // Past its age, the newest entry goes unless it is protected.
    let (_, stale) = write_synthetic_base(&common, &main, 4, '4', now - 60_000, 10);
    let age = GcBasesPolicy {
        max_bytes: None,
        max_age: Some(Duration::from_secs(30)),
        protected_key: Some(key_b),
        ..GcBasesPolicy::default()
    };
    let report = gc_bases_with_policy(&common, &age).unwrap();
    assert_eq!(report.removed_generations, vec![4], "{report:?}");
    assert!(!stale.exists());
    assert!(newest.is_dir(), "the protected entry stays past its age");
}

#[test]
fn provisioning_collects_an_orphaned_donor_and_its_lanes_still_open() {
    // A lane provisioned from a donor that is later removed serves its own
    // private clone: removing the donor's shared entry cannot strand it.
    let tmp = TestDir::new("provision");
    let main = init_git_repo(&tmp.path().join("main"));
    index_checkout(&main);
    let donor = add_lane(&main, tmp.path(), "donor");
    index_checkout(&donor);
    let lane_from_donor = add_lane(&main, tmp.path(), "lane-from-donor");
    let lane_from_main = add_lane(&main, tmp.path(), "lane-from-main");
    let common = registered_common_git_dir(&main).unwrap();

    let donor_lease = provision_stacked_worktree(&donor, &lane_from_donor).unwrap();
    let dead_stage = stage_dir(&common, &stage_key(&main, 8), dead_pid(), now_unix_ms());
    write_stage(&dead_stage, 64);
    git(
        &main,
        &["worktree", "remove", "--force", donor.to_str().unwrap()],
    );

    // Without a policy provisioning collects nothing.
    let (lease, gc) = provision_stacked_worktree_with_gc(&main, &lane_from_main, None).unwrap();
    assert!(gc.is_none());
    assert!(dead_stage.is_dir());

    let policy = GcBasesPolicy::automatic();
    let (again, gc) =
        provision_stacked_worktree_with_gc(&main, &lane_from_main, Some(&policy)).unwrap();
    assert_eq!(again.generation_id, lease.generation_id);
    let report = gc
        .expect("a policy runs a pass")
        .expect("the pass succeeds");
    assert_eq!(report.removed_orphaned_donors, 1, "{report:?}");
    assert_eq!(report.removed_generations, vec![donor_lease.generation_id]);
    assert_eq!(report.removed_stale_stages, 1, "{report:?}");
    assert_eq!(
        report.retained_generations,
        vec![lease.generation_id],
        "the entry this provision admitted is protected"
    );
    assert!(!dead_stage.exists());

    StackedStore::open(&lane_from_donor)
        .expect("a lane of a collected donor must still open from its private clone");
    StackedStore::open(&lane_from_main).expect("the provisioned lane opens");
}

#[test]
fn concurrent_provisioning_and_collection_never_fail_a_provision_or_strand_a_lane() {
    let tmp = TestDir::new("concurrent");
    let main = init_git_repo(&tmp.path().join("main"));
    index_checkout(&main);
    let common = registered_common_git_dir(&main).unwrap();
    let lanes: Vec<PathBuf> = (0..4)
        .map(|i| add_lane(&main, tmp.path(), &format!("lane-{i}")))
        .collect();
    // Entries of a removed donor and abandoned stages for the collectors to
    // race over.
    let gone = add_worktree(&main, tmp.path(), "gone");
    let now = now_unix_ms();
    for generation in 100..104u32 {
        write_synthetic_base(&common, &gone, generation, 'f', now - 5_000, 64);
        write_stage(
            &stage_dir(&common, &stage_key(&main, generation), dead_pid(), now),
            64,
        );
    }
    git(
        &main,
        &["worktree", "remove", "--force", gone.to_str().unwrap()],
    );

    let start = Arc::new(Barrier::new(lanes.len() + 2));
    let mut provisioners = Vec::new();
    for lane in lanes.clone() {
        let main = main.clone();
        let start = Arc::clone(&start);
        provisioners.push(std::thread::spawn(move || {
            start.wait();
            for _ in 0..3 {
                let policy = GcBasesPolicy::automatic();
                let (_, gc) = provision_stacked_worktree_with_gc(&main, &lane, Some(&policy))
                    .expect("a provision must not fail because a collection runs");
                let report = gc.unwrap().expect("the in-lock pass succeeds");
                assert!(report.failures.is_empty(), "{report:?}");
            }
        }));
    }
    let collector = {
        let common = common.clone();
        let start = Arc::clone(&start);
        std::thread::spawn(move || {
            start.wait();
            for _ in 0..20 {
                let report = gc_bases_best_effort(&common, &GcBasesPolicy::automatic())
                    .expect("best-effort collection never errors under contention");
                assert!(report.failures.is_empty(), "{report:?}");
            }
        })
    };
    start.wait();
    for handle in provisioners {
        handle.join().unwrap();
    }
    collector.join().unwrap();

    let report = gc_unused_bases(&common).unwrap();
    assert_eq!(report.retained_generations.len(), 1, "{report:?}");
    let leftover_stages: Vec<_> = fs::read_dir(bases_root_dir(&common))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".stage-"))
        .collect();
    assert!(leftover_stages.is_empty(), "{leftover_stages:?}");
    for lane in &lanes {
        StackedStore::open(lane).expect("every lane opens after the race");
    }
}

#[cfg(unix)]
#[test]
fn hard_linked_stacked_bases_deduplicate_disk_blocks_preserve_0444_across_gc_and_match_donor_queries(
) {
    use std::collections::HashSet;
    use std::os::unix::fs::MetadataExt;

    let tmp = TestDir::new("hardlink-bench-parity");
    let main = init_git_repo(&tmp.path().join("main"));
    index_checkout(&main);
    let common = registered_common_git_dir(&main).unwrap();

    let lane1 = add_lane(&main, tmp.path(), "lane-1");
    let lane2 = add_lane(&main, tmp.path(), "lane-2");

    let lease1 = provision_stacked_worktree(&main, &lane1).unwrap();
    let lease2 = provision_stacked_worktree(&main, &lane2).unwrap();

    let donor_db = store_path(&main);
    let published_dir = base_generation_dir(
        &common,
        &BaseKey {
            generation_id: lease1.generation_id,
            head_sha: lease1.head_sha.clone(),
            source_repo_root: lease1.source_repo_root.clone(),
            epoch: String::new(),
        },
    );
    let published_db = published_dir.join("base.sqlite");
    let lane1_db = lease1.base_sqlite_path();
    let lane2_db = lease2.base_sqlite_path();

    let donor_meta = fs::metadata(&donor_db).unwrap();
    let pub_meta = fs::metadata(&published_db).unwrap();
    let lane1_meta = fs::metadata(&lane1_db).unwrap();
    let lane2_meta = fs::metadata(&lane2_db).unwrap();

    // Measure unique allocated disk blocks (512-byte units) deduplicated by
    // (dev, ino) across donor, published base, and both stacked lanes.
    let mut seen_inodes = HashSet::new();
    let mut unique_allocated_bytes = 0u64;
    for meta in [&donor_meta, &pub_meta, &lane1_meta, &lane2_meta] {
        if seen_inodes.insert((meta.dev(), meta.ino())) {
            unique_allocated_bytes += meta.blocks() * 512;
        }
    }
    let donor_and_pub_bytes = (donor_meta.blocks() + pub_meta.blocks()) * 512;
    assert_eq!(
        (lane1_meta.dev(), lane1_meta.ino()),
        (pub_meta.dev(), pub_meta.ino()),
        "lane-1 base.sqlite should hard-link the sealed published base on non-reflink filesystems"
    );
    assert_eq!(
        (lane2_meta.dev(), lane2_meta.ino()),
        (pub_meta.dev(), pub_meta.ino()),
        "lane-2 base.sqlite should hard-link the sealed published base on non-reflink filesystems"
    );
    assert!(
        lane1_meta.nlink() >= 3,
        "published base + 2 lanes should share one inode (nlink >= 3, got {})",
        lane1_meta.nlink()
    );
    assert!(
        unique_allocated_bytes <= donor_and_pub_bytes,
        "two stacked lanes must add 0 extra base disk blocks: unique={unique_allocated_bytes}, donor+pub={donor_and_pub_bytes}"
    );
    assert_eq!(lane1_meta.mode() & 0o777, 0o444);
    assert_eq!(lane2_meta.mode() & 0o777, 0o444);

    // Query parity between donor Store and both stacked lanes across query surfaces.
    let donor_store = Store::open(&donor_db).unwrap();
    let donor_gen = donor_store.latest_generation_id().unwrap().unwrap();
    let donor_symbols = donor_store
        .latest_symbols_for_file("src/lib.rs")
        .unwrap()
        .unwrap()
        .rows;
    let donor_search = donor_store.search_symbols("hello", 20).unwrap();
    let donor_dead =
        serde_json::to_value(&donor_store.dead_page(50).unwrap().unwrap().rows).unwrap();
    let cancel = devmap_query::Cancel::new();

    for lane in [&lane1, &lane2] {
        let stacked = StackedStore::open(lane).unwrap();
        let st = stacked.status().unwrap();
        assert_eq!(st.base_generation_id, donor_gen);
        assert_eq!(
            stacked.symbols_for_file("src/lib.rs").unwrap(),
            donor_symbols
        );
        assert_eq!(stacked.search_symbols("hello", 20).unwrap(), donor_search);
        assert_eq!(
            serde_json::to_value(&stacked.dead_page(50, &cancel).unwrap().unwrap().rows).unwrap(),
            donor_dead
        );
        assert_eq!(
            stacked.all_indexed_files().unwrap().unwrap().2,
            vec![("src/lib.rs".to_string(), "rust".to_string())]
        );
    }

    // Advance donor to a new generation and publish it so GC removes gen 1's
    // published cache entry. `make_tree_writable_best_effort` must leave 0444
    // intact on the hard-linked lane inodes, and `StackedStore::open` must
    // still succeed despite the `unlink(2)` `ctime_ns` bump.
    fs::write(main.join("src/lib.rs"), "pub fn hello() -> i32 { 2 }\n").unwrap();
    git(&main, &["add", "src/lib.rs"]);
    git(&main, &["commit", "-m", "second"]);
    index_checkout(&main);
    let lane3 = add_lane(&main, tmp.path(), "lane-3");
    let _lease3 = provision_stacked_worktree(&main, &lane3).unwrap();

    let gc_report = gc_unused_bases(&common).unwrap();
    assert_eq!(gc_report.removed_generations, vec![lease1.generation_id]);
    assert!(
        !published_dir.exists(),
        "superseded published base should be removed by GC"
    );

    for (name, lane, db_path) in [("lane-1", &lane1, &lane1_db), ("lane-2", &lane2, &lane2_db)] {
        let post_gc_meta = fs::metadata(db_path).unwrap();
        assert_eq!(
            post_gc_meta.mode() & 0o777,
            0o444,
            "{name} base.sqlite must remain 0444 after GC unlinks the published base"
        );
        let stacked = StackedStore::open(lane).unwrap_or_else(|e| {
            panic!("{name} failed to open after GC unlinked published base: {e:#}")
        });
        assert_eq!(
            stacked.symbols_for_file("src/lib.rs").unwrap(),
            donor_symbols
        );
    }
}

#[test]
fn single_live_donor_base_exceeding_one_gib_and_budget_is_retained_by_gc() {
    assert_eq!(
        DEFAULT_BASES_MAX_BYTES,
        4 * 1024 * 1024 * 1024,
        "DEFAULT_BASES_MAX_BYTES should be 4 GiB"
    );

    let tmp = TestDir::new("over-1gib-single-donor");
    let main = init_git_repo(&tmp.path().join("main"));
    let common = registered_common_git_dir(&main).unwrap();
    let now = now_unix_ms();

    let (_, dir) = write_synthetic_base(&common, &main, 1, 'a', now - 1_000, 64);
    // Grow base.sqlite sparsely to 1,042 MiB (> 1 GiB) without allocating disk blocks.
    let over_one_gib: u64 = 1_042 * 1024 * 1024 + 64 * 1024;
    {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let base_file = dir.join("base.sqlite");
        devmap_store::seed::set_file_writable(&base_file).unwrap();
        let f = fs::OpenOptions::new().write(true).open(&base_file).unwrap();
        f.set_len(over_one_gib).unwrap();
        drop(f);
        devmap_store::seed::set_file_readonly(&base_file).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        }
    }

    // Even under a 1 GiB cap, the sole live donor's newest base must not be
    // evicted with Eviction::OverBudget.
    let one_gib_policy = GcBasesPolicy {
        max_bytes: Some(1024 * 1024 * 1024),
        max_age: None,
        ..GcBasesPolicy::default()
    };
    let report = gc_bases_with_policy(&common, &one_gib_policy).unwrap();
    assert!(
        report.removed_generations.is_empty(),
        "sole live-donor base > 1 GiB must not be evicted: {report:?}"
    );
    assert_eq!(report.retained_generations, vec![1]);
    assert!(report.retained_bytes >= over_one_gib);
    assert!(dir.is_dir());

    // Default `gc_unused_bases` (4 GiB budget) must also retain it.
    let default_report = gc_unused_bases(&common).unwrap();
    assert!(default_report.removed_generations.is_empty());
    assert_eq!(default_report.retained_generations, vec![1]);
    assert!(dir.is_dir());
}
