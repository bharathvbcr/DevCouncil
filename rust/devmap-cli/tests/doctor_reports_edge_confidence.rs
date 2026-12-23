//! `devmap doctor` carries the edges check the Go `dcmap doctor` was retired
//! without: stored edges whose confidence contradicts their resolution kind.
//!
//! Three readings, never two. Zero is a measurement and passes; a count above
//! zero warns; and a store that could not be measured reports `null` with a
//! warning saying the check is unknown — an unmeasured count must not read as a
//! clean one. The count comes from `Store::edge_confidence_mismatches`, the same
//! SQL owner `devmap status` reports, and doctor must still create no store.

use std::path::{Path, PathBuf};
use std::process::Command;

use devmap_store::Store;

fn devmap() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_devmap"))
}

fn json(root: &Path, args: &[&str]) -> serde_json::Value {
    let out = Command::new(devmap())
        .args(args)
        .current_dir(root)
        .output()
        .unwrap_or_else(|error| panic!("devmap {args:?}: {error}"));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "devmap {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("devmap {args:?} stdout is not JSON ({error}): {stdout}"))
}

fn fixture(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "devmap-doctor-edges-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    without_verbatim_prefix(root.canonicalize().unwrap())
}

/// On Windows `canonicalize` returns a `\\?\` verbatim path, and `git worktree
/// add` cannot create directories under one ("Invalid argument"). The drive
/// form names the same directory.
fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    if let Some(plain) = path.to_str().and_then(|p| p.strip_prefix(r"\\?\")) {
        return PathBuf::from(plain);
    }
    path
}

#[test]
fn doctor_counts_edges_whose_confidence_contradicts_their_evidence() {
    let root = fixture("tamper");
    std::fs::write(root.join("lib.py"), "def helper():\n    return 42\n").unwrap();
    std::fs::write(
        root.join("app.py"),
        "from lib import helper\n\n\ndef main():\n    return helper()\n",
    )
    .unwrap();
    let build = Command::new(devmap())
        .args(["build", "."])
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&build.stderr)
    );

    let clean = json(&root, &["--json", "doctor"]);
    assert_eq!(
        clean["edge_confidence_mismatches"], 0,
        "a clean generation is a measured zero: {clean}"
    );
    assert!(
        clean["edge_confidence_warning"].is_null(),
        "zero is the passing reading and carries no warning: {clean}"
    );

    let db = devmap_extract::paths::store_path(&root);
    // `edge_rows`, not the `generation_edges` view, which is not updatable.
    // Every writer routes through `ResolvedEdge::resolved`, so SQL is the only
    // way such a row can exist.
    let changed = rusqlite::Connection::open(&db)
        .unwrap()
        .execute(
            "UPDATE edge_ranges SET confidence = 0.2
             WHERE edge_id IN (
               SELECT edge_id FROM edge_rows
                WHERE valid_to IS NULL
                  AND edge_kind = 'Calls'
                  AND resolution IN ('ImportScoped', 'SameFile', 'UniqueGlobal', 'ReceiverType'))",
            [],
        )
        .unwrap();
    assert!(changed >= 1, "the fixture must hold a resolved call edge");

    let tampered = json(&root, &["--json", "doctor"]);
    assert_eq!(
        tampered["edge_confidence_mismatches"],
        serde_json::json!(changed),
        "every contradicted row is counted: {tampered}"
    );
    let warning = tampered["edge_confidence_warning"]
        .as_str()
        .unwrap_or_default();
    assert!(
        warning.contains(&changed.to_string()),
        "a count above zero warns and names the count: {tampered}"
    );
    assert_eq!(
        tampered["edge_confidence_mismatches"],
        serde_json::json!(Store::open_read_only(&db)
            .unwrap()
            .edge_confidence_mismatches()
            .unwrap()),
        "doctor reports the SQL owner `status` uses, not a recount"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn doctor_without_a_store_reports_the_edges_check_as_unknown_and_creates_nothing() {
    let root = fixture("no-store");
    let db = devmap_extract::paths::store_path(&root);

    let payload = json(&root, &["--json", "doctor"]);
    assert!(
        payload["edge_confidence_mismatches"].is_null(),
        "nothing was measured, so the count is null, never 0: {payload}"
    );
    let warning = payload["edge_confidence_warning"]
        .as_str()
        .unwrap_or_default();
    assert!(
        warning.contains("unknown"),
        "an unmeasured check must say it is unknown rather than pass silently: {payload}"
    );
    assert!(
        !db.exists(),
        "doctor is a probe and must not create a store at {}",
        db.display()
    );

    let _ = std::fs::remove_dir_all(&root);
}

fn run_doctor(root: &Path, args: &[&str]) -> (std::process::ExitStatus, serde_json::Value) {
    let out = Command::new(devmap())
        .args(args)
        .current_dir(root)
        .output()
        .unwrap_or_else(|error| panic!("devmap {args:?}: {error}"));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let payload = serde_json::from_str(stdout.trim()).unwrap_or_else(|error| {
        panic!(
            "devmap {args:?} stdout is not JSON ({error}): stdout={stdout}, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (out.status, payload)
}

fn setup_stacked_worktree(name: &str) -> (PathBuf, PathBuf, PathBuf) {
    let base = fixture(name);
    let main_repo = base.join("main");
    let lane = base.join("lane");
    std::fs::create_dir_all(&main_repo).unwrap();
    std::fs::write(
        main_repo.join("lib.py"),
        "def helper():\n    return 42\n\ndef other():\n    return helper()\n",
    )
    .unwrap();

    let git = |dir: &Path, args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&main_repo, &["init", "-q"]);
    git(&main_repo, &["config", "user.email", "test@example.com"]);
    git(&main_repo, &["config", "user.name", "Test"]);
    git(&main_repo, &["add", "."]);
    git(&main_repo, &["commit", "-q", "-m", "init"]);

    let build = Command::new(devmap())
        .args(["build", "."])
        .current_dir(&main_repo)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&build.stderr)
    );

    git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "lane-branch",
            lane.to_str().unwrap(),
        ],
    );

    let seed = Command::new(devmap())
        .args(["seed", "--stacked", "--from", main_repo.to_str().unwrap()])
        .current_dir(&lane)
        .output()
        .unwrap();
    assert!(
        seed.status.success(),
        "seed --stacked failed: {}",
        String::from_utf8_lossy(&seed.stderr)
    );

    assert!(
        !devmap_extract::paths::store_path(&lane).exists(),
        "stacked lane should not have a full devmap.sqlite"
    );
    assert!(
        devmap_extract::paths::stack_lease_path(&lane).is_file(),
        "stacked lane must have stack_lease.json"
    );

    (base, main_repo, lane)
}

fn leased_base_sqlite(lane: &Path) -> PathBuf {
    let lease_path = devmap_extract::paths::stack_lease_path(lane);
    devmap_query::stacked::StackLease::read_from(&lease_path)
        .expect("read stack_lease.json")
        .base_sqlite_path()
}

fn assert_no_wal_or_shm(db: &Path) {
    for suffix in ["-wal", "-shm"] {
        let sidecar = PathBuf::from(format!("{}{}", db.display(), suffix));
        assert!(
            !sidecar.exists(),
            "read-only doctor probe must not leave sidecar {}",
            sidecar.display()
        );
    }
}

fn drop_sidecars(db: &Path) {
    for suffix in ["-wal", "-shm"] {
        let sidecar = PathBuf::from(format!("{}{}", db.display(), suffix));
        let _ = std::fs::remove_file(sidecar);
    }
}

fn mutate_sealed_base(base_sqlite: &Path, mutate: impl FnOnce(&Path)) {
    let original_perms = std::fs::metadata(base_sqlite).unwrap().permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // SQLite writes its journal beside the file, in a directory sealed too.
        let dir = base_sqlite.parent().unwrap();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(base_sqlite, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    #[cfg(not(unix))]
    {
        let mut perms = original_perms.clone();
        perms.set_readonly(false);
        std::fs::set_permissions(base_sqlite, perms).unwrap();
    }

    mutate(base_sqlite);
    drop_sidecars(base_sqlite);

    std::fs::set_permissions(base_sqlite, original_perms).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = base_sqlite.parent().unwrap();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    }
}

fn smash_page_of(db: &Path, table: &str) {
    use std::io::{Seek, SeekFrom, Write};
    let (root_page, page_size) = {
        let conn = rusqlite::Connection::open(db).unwrap();
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
        let root_page: i64 = conn
            .query_row(
                "SELECT rootpage FROM sqlite_master WHERE name = ?1",
                [table],
                |row| row.get(0),
            )
            .unwrap();
        let page_size: i64 = conn
            .query_row("PRAGMA page_size", [], |row| row.get(0))
            .unwrap();
        (root_page, page_size)
    };
    assert!(root_page > 0, "`{table}` must be a real b-tree table");
    let mut file = std::fs::OpenOptions::new().write(true).open(db).unwrap();
    file.seek(SeekFrom::Start(((root_page - 1) * page_size) as u64))
        .unwrap();
    file.write_all(&vec![0xA5u8; page_size as usize]).unwrap();
    file.sync_all().unwrap();
}

#[test]
fn doctor_accepts_valid_stacked_worktree_without_missing_store_warning() {
    let (base, _main_repo, lane) = setup_stacked_worktree("stacked");
    let base_sqlite = leased_base_sqlite(&lane);

    let payload = json(&lane, &["--json", "doctor"]);
    assert_eq!(
        payload["edge_confidence_mismatches"], 0,
        "valid stacked worktree should measure 0 edge mismatches from base snapshot: {payload}"
    );
    assert!(
        payload["edge_confidence_warning"].is_null(),
        "valid stacked worktree must not emit a missing-store warning: {payload}"
    );
    assert_eq!(
        payload["search_index_damaged"],
        serde_json::json!(false),
        "valid stacked worktree should measure search_index_damaged: false: {payload}"
    );
    assert!(
        payload["search_index_warning"].is_null(),
        "valid stacked worktree must not emit a search_index_warning: {payload}"
    );
    assert_eq!(
        payload["missing_indexes"],
        serde_json::json!([]),
        "valid stacked worktree should measure missing_indexes: []: {payload}"
    );
    assert!(
        payload["store_index_warning"].is_null(),
        "valid stacked worktree must not emit a store_index_warning: {payload}"
    );
    assert_no_wal_or_shm(&base_sqlite);

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn doctor_stacked_worktree_detects_damaged_fts_shadow_table() {
    let (base, _main_repo, lane) = setup_stacked_worktree("stacked-fts-corrupt");
    let base_sqlite = leased_base_sqlite(&lane);

    mutate_sealed_base(&base_sqlite, |db| {
        smash_page_of(db, "nodes_fts_data");
    });

    let (status, payload) = run_doctor(&lane, &["--json", "doctor", "--fail-on-warnings"]);
    assert_eq!(
        status.code(),
        Some(1),
        "doctor --fail-on-warnings must exit 1 when leased base FTS is corrupt: {payload}"
    );
    assert_eq!(
        payload["search_index_damaged"],
        serde_json::json!(true),
        "damaged FTS shadow table must report search_index_damaged: true: {payload}"
    );
    assert!(
        payload["search_index_warning"].is_string(),
        "damaged FTS shadow table must emit search_index_warning: {payload}"
    );
    assert_eq!(
        payload["edge_confidence_mismatches"], 0,
        "FTS damage tolerance must still allow edge confidence measurement: {payload}"
    );
    assert!(payload["edge_confidence_warning"].is_null(), "{payload}");
    assert_eq!(
        payload["missing_indexes"],
        serde_json::json!([]),
        "{payload}"
    );
    assert!(payload["store_index_warning"].is_null(), "{payload}");
    assert_no_wal_or_shm(&base_sqlite);

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn doctor_stacked_worktree_detects_missing_fts_rows() {
    let (base, _main_repo, lane) = setup_stacked_worktree("stacked-fts-missing-rows");
    let base_sqlite = leased_base_sqlite(&lane);

    mutate_sealed_base(&base_sqlite, |db| {
        let conn = rusqlite::Connection::open(db).unwrap();
        let deleted = conn.execute("DELETE FROM nodes_fts", []).unwrap();
        assert!(deleted >= 1, "fixture must have FTS rows to delete");
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
    });

    let (status, payload) = run_doctor(&lane, &["--json", "doctor", "--fail-on-warnings"]);
    assert_eq!(
        status.code(),
        Some(1),
        "doctor --fail-on-warnings must exit 1 when leased base has missing FTS rows: {payload}"
    );
    assert_eq!(
        payload["search_index_damaged"],
        serde_json::json!(true),
        "missing FTS rows must report search_index_damaged: true: {payload}"
    );
    assert!(
        payload["search_index_warning"].is_string(),
        "missing FTS rows must emit search_index_warning: {payload}"
    );
    assert_eq!(payload["edge_confidence_mismatches"], 0, "{payload}");
    assert!(payload["edge_confidence_warning"].is_null(), "{payload}");
    assert_eq!(
        payload["missing_indexes"],
        serde_json::json!([]),
        "{payload}"
    );
    assert!(payload["store_index_warning"].is_null(), "{payload}");
    assert_no_wal_or_shm(&base_sqlite);

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn doctor_stacked_worktree_detects_dropped_declared_index() {
    let (base, _main_repo, lane) = setup_stacked_worktree("stacked-dropped-index");
    let base_sqlite = leased_base_sqlite(&lane);
    let dropped = "idx_unresolved_rows_callee";

    mutate_sealed_base(&base_sqlite, |db| {
        let conn = rusqlite::Connection::open(db).unwrap();
        conn.execute_batch(&format!("DROP INDEX IF EXISTS \"{dropped}\";"))
            .unwrap();
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
    });

    let (status, payload) = run_doctor(&lane, &["--json", "doctor", "--fail-on-warnings"]);
    assert_eq!(
        status.code(),
        Some(1),
        "doctor --fail-on-warnings must exit 1 when leased base is missing a declared index: {payload}"
    );
    assert_eq!(
        payload["missing_indexes"],
        serde_json::json!([dropped]),
        "dropped declared index must be listed in missing_indexes: {payload}"
    );
    let index_warning = payload["store_index_warning"].as_str().unwrap_or_default();
    assert!(
        index_warning.contains(dropped),
        "store_index_warning must name the dropped index: {payload}"
    );
    assert!(payload["edge_confidence_mismatches"].is_null(), "{payload}");
    assert!(payload["edge_confidence_warning"].is_string(), "{payload}");
    assert!(payload["search_index_damaged"].is_null(), "{payload}");
    // A missing declared B-tree index is reported under `store_index_warning`
    // alone, never as search-index damage (the contract
    // `status_doctor_and_auto_rebuild_handle_dropped_declared_index` pins for
    // an unstacked store); a leased base reads the same.
    assert!(
        payload["search_index_warning"].is_null(),
        "a missing declared index must not populate search_index_warning: {payload}"
    );
    assert_no_wal_or_shm(&base_sqlite);

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn doctor_stacked_worktree_reports_corrupt_lease() {
    let (base, _main_repo, lane) = setup_stacked_worktree("stacked-corrupt-lease");
    let lease_path = devmap_extract::paths::stack_lease_path(&lane);
    std::fs::write(&lease_path, "{not valid json").unwrap();

    let (status, payload) = run_doctor(&lane, &["--json", "doctor", "--fail-on-warnings"]);
    assert_eq!(
        status.code(),
        Some(1),
        "doctor --fail-on-warnings must exit 1 when stack_lease.json is corrupt: {payload}"
    );
    assert!(payload["edge_confidence_mismatches"].is_null(), "{payload}");
    let edge_warning = payload["edge_confidence_warning"]
        .as_str()
        .unwrap_or_default();
    assert!(
        edge_warning.contains("corrupt or unreadable"),
        "edge_confidence_warning must report corrupt lease: {payload}"
    );
    assert!(payload["search_index_damaged"].is_null(), "{payload}");
    let search_warning = payload["search_index_warning"].as_str().unwrap_or_default();
    assert!(
        search_warning.contains("corrupt or unreadable"),
        "search_index_warning must report corrupt lease: {payload}"
    );
    assert!(payload["missing_indexes"].is_null(), "{payload}");
    assert!(payload["store_index_warning"].is_null(), "{payload}");

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn doctor_stacked_worktree_handles_wrong_schema_base_snapshot() {
    let (base, _main_repo, lane) = setup_stacked_worktree("stacked-wrong-schema");
    let base_sqlite = leased_base_sqlite(&lane);

    mutate_sealed_base(&base_sqlite, |db| {
        let conn = rusqlite::Connection::open(db).unwrap();
        conn.pragma_update(None, "user_version", 99).unwrap();
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
    });

    let (status, payload) = run_doctor(&lane, &["--json", "doctor", "--fail-on-warnings"]);
    assert_eq!(
        status.code(),
        Some(1),
        "doctor --fail-on-warnings must exit 1 when leased base has wrong schema: {payload}"
    );
    assert!(
        payload["search_index_damaged"].is_null(),
        "wrong schema base must keep search_index_damaged null: {payload}"
    );
    assert!(
        payload["search_index_warning"].is_null(),
        "wrong schema base must keep search_index_warning null: {payload}"
    );
    assert!(
        payload["missing_indexes"].is_null(),
        "wrong schema base must keep missing_indexes null: {payload}"
    );
    assert!(
        payload["store_index_warning"].is_null(),
        "wrong schema base must keep store_index_warning null: {payload}"
    );
    assert!(payload["edge_confidence_mismatches"].is_null(), "{payload}");
    let edge_warning = payload["edge_confidence_warning"]
        .as_str()
        .unwrap_or_default();
    assert!(
        edge_warning.contains("store schema is 99"),
        "edge_confidence_warning must report schema mismatch: {payload}"
    );
    assert_no_wal_or_shm(&base_sqlite);

    let _ = std::fs::remove_dir_all(&base);
}
