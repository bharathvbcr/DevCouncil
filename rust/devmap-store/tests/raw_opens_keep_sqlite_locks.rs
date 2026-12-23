#![cfg(unix)]
//! Nothing this crate does to a store may drop the locks a live connection of
//! the same process holds on it.
//!
//! POSIX record locks belong to the process and the inode, so `close()` on any
//! descriptor of a file releases every lock the process has on that file. A raw
//! open and close of the database drops SQLite's SHARED lock; one of `-shm`
//! drops the WAL write lock, the read marks and the lock that says the WAL index
//! is in use. Another process then writes over a transaction in progress, or
//! rebuilds the index under it: stores left malformed, writers killed by SIGBUS.
//!
//! Every test holds a connection, runs one operation, and asks ANOTHER process
//! what is still locked: a process never conflicts with its own locks.
//! `a_second_open_keeps_the_first_connections_locks.rs` covers the opens
//! themselves; this file covers what runs beside an open connection.

use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use devmap_store::{seed, Store};
use rusqlite::Connection;

const PROBE_DB: &str = "DEVMAP_RAW_OPEN_PROBE_DB";

/// SQLite's lock bytes. In the database: RESERVED, and the 510-byte SHARED
/// range. In `-shm`: the WAL write lock, and the byte every connection using the
/// index holds shared (`UNIX_SHM_DMS`).
const MAIN_RESERVED: (libc::off_t, libc::off_t) = (0x4000_0001, 1);
const MAIN_SHARED: (libc::off_t, libc::off_t) = (0x4000_0002, 510);
const SHM_WRITE: (libc::off_t, libc::off_t) = (120, 1);
const SHM_IN_USE: (libc::off_t, libc::off_t) = (128, 1);

/// The pid holding each lock, 0 for none, and whether SQLite in the other
/// process was refused the write lock.
#[derive(Debug, PartialEq, Eq)]
struct Held {
    main_reserved: i32,
    main_shared: i32,
    shm_write: i32,
    shm_in_use: i32,
    writer_refused: bool,
}

// `F_UNLCK` is an `i16` on macOS and an `i32` on Linux.
#[allow(clippy::useless_conversion)]
fn holder_of(path: &Path, (start, len): (libc::off_t, libc::off_t)) -> i32 {
    let Ok(file) = std::fs::File::open(path) else {
        return 0;
    };
    // SAFETY: an all-zero `flock` is a valid value of that plain C struct, and
    // every field the call reads is set below.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_WRLCK as _;
    lock.l_whence = libc::SEEK_SET as _;
    lock.l_start = start;
    lock.l_len = len;
    // SAFETY: the descriptor is open for the call and `lock` is exclusively
    // borrowed by it.
    let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut lock) };
    assert_eq!(rc, 0, "F_GETLK: {}", std::io::Error::last_os_error());
    if i32::from(lock.l_type) == i32::from(libc::F_UNLCK) {
        0
    } else {
        lock.l_pid
    }
}

/// The child half. Ignored, so a plain `cargo test` never runs it as a test.
#[test]
#[ignore = "child process for the lock tests in this file"]
fn probe_process() {
    let Some(db) = std::env::var_os(PROBE_DB).map(PathBuf::from) else {
        return;
    };
    // The lock table first: a writer that is wrongly admitted changes it.
    let shm = seed::sidecar(&db, "-shm");
    let (reserved, shared) = (holder_of(&db, MAIN_RESERVED), holder_of(&db, MAIN_SHARED));
    let (write, in_use) = (holder_of(&shm, SHM_WRITE), holder_of(&shm, SHM_IN_USE));
    let conn = Connection::open(&db).expect("open in the other process");
    conn.busy_timeout(std::time::Duration::ZERO).unwrap();
    let refused = conn.execute_batch("BEGIN IMMEDIATE").is_err();
    println!("PROBE {reserved} {shared} {write} {in_use} {refused}");
}

fn seen_by_another_process(db: &Path) -> Held {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "probe_process", "--ignored", "--nocapture"])
        .env(PROBE_DB, db)
        .output()
        .expect("spawn the probe");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout
        .split("PROBE ")
        .nth(1)
        .and_then(|rest| rest.lines().next())
        .unwrap_or_else(|| {
            panic!(
                "the probe printed nothing: {stdout} {}",
                String::from_utf8_lossy(&output.stderr)
            )
        });
    let fields: Vec<&str> = line.split_whitespace().collect();
    let pid = |at: usize| fields[at].parse().expect("a pid");
    Held {
        main_reserved: pid(0),
        main_shared: pid(1),
        shm_write: pid(2),
        shm_in_use: pid(3),
        writer_refused: fields[4] == "true",
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "devmap-raw-open-{label}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A store with one real generation, closed.
fn built_store(dir: &Path) -> PathBuf {
    let db = dir.join("devmap.sqlite");
    let source = "def alpha():\n    return 1\n\n\ndef beta():\n    return alpha()\n";
    let extractions = vec![devmap_extract::extract_file("a.py", source)];
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open(&db).unwrap();
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();
    db
}

fn write_something(conn: &Connection) {
    conn.execute(
        "UPDATE pending_state SET revision = revision + 1 WHERE singleton = 1",
        [],
    )
    .unwrap();
}

/// A connection with the write lock held and frames in the WAL.
fn writer_in_a_transaction(db: &Path) -> Connection {
    let conn = Connection::open(db).unwrap();
    write_something(&conn);
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    conn
}

/// A connection inside a read transaction.
fn reader_in_a_transaction(db: &Path) -> Connection {
    let conn = Connection::open(db).unwrap();
    conn.execute_batch("BEGIN; SELECT COUNT(*) FROM generations;")
        .unwrap();
    conn
}

#[track_caller]
fn assert_writer_kept_every_lock(db: &Path) {
    let me = std::process::id() as i32;
    assert_eq!(
        seen_by_another_process(db),
        Held {
            main_reserved: 0,
            main_shared: me,
            shm_write: me,
            shm_in_use: me,
            writer_refused: true,
        },
        "a WAL writer holds SHARED on the database, and the write lock and the in-use lock on -shm"
    );
}

#[track_caller]
fn assert_reader_kept_every_lock(db: &Path) {
    let me = std::process::id() as i32;
    let held = seen_by_another_process(db);
    assert_eq!(
        (held.main_shared, held.shm_in_use),
        (me, me),
        "a live WAL connection holds SHARED on the database and the in-use lock on -shm: {held:?}"
    );
}

/// The control: what the probe sees when nothing runs beside the connection.
#[test]
fn the_probe_sees_a_writers_locks() {
    let dir = Scratch::new("control");
    let db = built_store(&dir.0);
    let _writer = writer_in_a_transaction(&db);
    assert_writer_kept_every_lock(&db);
}

/// `status` and the build's search-index check compare the file with the stored
/// watermark while other connections of the process are at work.
#[test]
fn checking_the_search_index_watermark_keeps_a_writers_locks() {
    let dir = Scratch::new("check");
    let db = built_store(&dir.0);
    let _writer = writer_in_a_transaction(&db);
    let reader = Store::open_read_only(&db).unwrap();
    assert!(reader.search_index_unreadable().unwrap().is_none());
    assert_writer_kept_every_lock(&db);
}

/// Recording the watermark while a reader pins the WAL takes the path that
/// stores the WAL's own position. The locks stay, and the record is one the next
/// reader accepts: a fix that silently stopped recording would fail here.
#[test]
fn recording_the_search_index_watermark_keeps_a_readers_locks() {
    let dir = Scratch::new("record");
    let db = built_store(&dir.0);
    let pin = reader_in_a_transaction(&db);
    write_something(&Connection::open(&db).unwrap());

    let store = Store::open(&db).unwrap();
    assert!(store.search_index_unreadable().unwrap().is_none());
    assert_eq!(
        store.fts_deep_check_calls(),
        1,
        "the outside write must have voided the watermark, so this check records a new one"
    );
    assert_reader_kept_every_lock(&db);

    let next = Store::open_read_only(&db).unwrap();
    assert!(next.search_index_unreadable().unwrap().is_none());
    assert_eq!(next.fts_deep_check_calls(), 0, "the new record must match");

    // And it stops matching at the next frame.
    write_something(&Connection::open(&db).unwrap());
    let after = Store::open_read_only(&db).unwrap();
    assert!(after.search_index_unreadable().unwrap().is_none());
    assert_eq!(
        after.fts_deep_check_calls(),
        1,
        "a later write must void it"
    );
    drop(pin);
}

/// Every open first peeks at the header to learn whether the store is a WAL
/// database. With no `-wal` beside it, another connection can still hold locks.
#[test]
fn peeking_at_the_header_keeps_a_writers_locks() {
    let dir = Scratch::new("peek");
    let db = built_store(&dir.0);
    let writer = Connection::open(&db).unwrap();
    let mode: String = writer
        .query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert!(!seed::sidecar(&db, "-wal").exists());

    drop(Store::open_existing(&db).unwrap().expect("a store"));

    let me = std::process::id() as i32;
    let held = seen_by_another_process(&db);
    assert_eq!(
        (held.main_reserved, held.main_shared, held.writer_refused),
        (me, me, true),
        "a rollback-journal writer holds RESERVED and SHARED on the database: {held:?}"
    );
}

/// Giving a sidecar its write bit back must not open the sidecar.
#[test]
fn repairing_sidecar_modes_keeps_a_readers_locks() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Scratch::new("modes");
    let db = built_store(&dir.0);
    let _pin = reader_in_a_transaction(&db);
    for suffix in ["-wal", "-shm"] {
        std::fs::set_permissions(
            seed::sidecar(&db, suffix),
            std::fs::Permissions::from_mode(0o444),
        )
        .unwrap();
    }

    let store = Store::open(&db).expect("the open repairs the sidecars");

    assert_reader_kept_every_lock(&db);
    for suffix in ["-wal", "-shm"] {
        let mode = std::fs::metadata(seed::sidecar(&db, suffix))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o644, "{suffix} gains owner-write only");
    }
    drop(store);
}

/// Seeding a lane copies a store other connections are using, and pins the
/// donor's WAL with a read transaction of its own while it does.
#[test]
fn staging_a_copy_keeps_the_donors_locks() {
    type Stage = fn(&Path, &Path) -> anyhow::Result<seed::SeedMethod>;
    let stages: [(&str, Stage); 2] = [
        ("stage_seed", seed::stage_seed),
        ("stage_seed_healing_wal", seed::stage_seed_healing_wal),
    ];
    for (name, stage) in stages {
        for wal_has_frames in [false, true] {
            let dir = Scratch::new("stage");
            let db = built_store(&dir.0);
            if wal_has_frames {
                let keep = Connection::open(&db).unwrap();
                write_something(&keep);
                std::mem::forget(keep);
            }
            let _pin = reader_in_a_transaction(&db);
            let staged = dir.0.join("staged.sqlite");
            stage(&db, &staged).unwrap();
            assert_reader_kept_every_lock(&db);
            let copy = Connection::open(&staged).unwrap();
            let check: String = copy
                .query_row("PRAGMA integrity_check", [], |row| row.get(0))
                .unwrap();
            assert_eq!(check, "ok", "{name}, frames in the WAL: {wal_has_frames}");
        }
    }
}
