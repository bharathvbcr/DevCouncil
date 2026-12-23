use devmap_store::{Store, CURRENT_SCHEMA_VERSION};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "devmap-embedded-reader-{}-{stamp}-{}",
            std::process::id(),
            NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
    fn db(&self) -> PathBuf {
        self.0.join("devmap.sqlite")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).expect("remove reader fixture");
    }
}

#[test]
fn a_reader_never_creates_a_store() {
    let temp = Scratch::new();
    assert!(Store::open_read_only(temp.db()).is_err());
    assert!(!temp.db().exists());
}

#[test]
fn even_a_writable_database_is_read_only_to_an_embedding_reader() {
    let temp = Scratch::new();
    drop(Store::open(temp.db()).unwrap());
    let before = fs::read(temp.db()).unwrap();
    let reader = Store::open_read_only(temp.db()).unwrap();
    assert!(reader.is_read_only());
    assert_eq!(reader.latest_generation_id().unwrap(), None);
    let error = reader
        .enqueue_pending_paths(&["src/a.rs".into()])
        .unwrap_err();
    assert!(error.to_string().contains("read-only"));
    drop(reader);
    assert_eq!(before, fs::read(temp.db()).unwrap());
}

#[test]
fn a_reader_cannot_create_or_take_the_writer_lock() {
    let temp = Scratch::new();
    drop(Store::open(temp.db()).unwrap());
    let lock_path = Store::writer_lock_path(&temp.db());
    // Creating the store took the writer lock and left its file; nothing holds
    // it now, so clear it and assert what this test is about: a reader neither
    // creates nor takes it.
    fs::remove_file(&lock_path).unwrap();
    assert!(!lock_path.exists());

    let reader = Store::open_read_only(temp.db()).unwrap();
    let error = reader
        .lock_writer(std::time::Duration::ZERO)
        .expect_err("an embedding reader took the writer lock");

    assert!(error.to_string().contains("read-only"), "{error}");
    assert!(
        !lock_path.exists(),
        "a refused reader still created {}",
        lock_path.display()
    );
}

#[test]
fn old_future_and_corrupt_stores_are_refused_without_migration() {
    for version in [
        0,
        45,
        CURRENT_SCHEMA_VERSION - 1,
        CURRENT_SCHEMA_VERSION + 1,
    ] {
        let temp = Scratch::new();
        drop(Store::open(temp.db()).unwrap());
        let conn = rusqlite::Connection::open(temp.db()).unwrap();
        // A future store that records no reader floor is one this reader knows
        // nothing about. (A future store whose writer *declared* this reader
        // compatible is admitted — tests/reader_floor.rs holds that case,
        // including that admitting it writes nothing.)
        conn.execute_batch("DROP TABLE IF EXISTS reader_compat")
            .unwrap();
        conn.pragma_update(None, "user_version", version).unwrap();
        drop(conn);
        let before = fs::read(temp.db()).unwrap();
        assert!(
            Store::open_read_only(temp.db()).is_err(),
            "accepted schema {version}"
        );
        assert_eq!(before, fs::read(temp.db()).unwrap());
        assert_eq!(
            Store::stored_schema_version(temp.db()).unwrap(),
            Some(version)
        );
    }
    let temp = Scratch::new();
    fs::write(temp.db(), b"not sqlite").unwrap();
    assert!(Store::open_read_only(temp.db()).is_err());
    assert_eq!(fs::read(temp.db()).unwrap(), b"not sqlite");
}

#[test]
fn concurrent_readers_cannot_enqueue_writer_work() {
    let temp = Scratch::new();
    drop(Store::open(temp.db()).unwrap());
    std::thread::scope(|scope| {
        for _ in 0..8 {
            let db = temp.db();
            scope.spawn(move || {
                for _ in 0..25 {
                    let reader = Store::open_read_only(&db).unwrap();
                    assert_eq!(reader.latest_generation_id().unwrap(), None);
                    assert!(reader.enqueue_pending_paths(&["src/a.rs".into()]).is_err());
                }
            });
        }
    });
    assert!(Store::open(temp.db())
        .unwrap()
        .get_pending_paths()
        .unwrap()
        .is_empty());
}

#[cfg(unix)]
#[test]
fn a_fifo_is_refused_before_sqlite_can_block_opening_it() {
    let temp = Scratch::new();
    let result = std::process::Command::new("mkfifo")
        .arg(temp.db())
        .status()
        .unwrap();
    assert!(result.success());
    let error = match Store::open_read_only(temp.db()) {
        Ok(_) => panic!("reader accepted a FIFO"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("regular file"));
}

#[test]
fn two_worktrees_cannot_bind_the_same_store_even_before_a_generation_exists() {
    let temp = Scratch::new();
    let a = temp.0.join("a");
    let b = temp.0.join("b");
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    let store = Store::open(temp.db()).unwrap();
    store.bind_repo_root(&a).unwrap();
    assert!(store
        .bind_repo_root(&b)
        .unwrap_err()
        .to_string()
        .contains("belongs to worktree"));
    assert!(store
        .enqueue_pending_paths_under_root(&b, &["x.py".into()])
        .is_err());
    assert!(store.get_pending_paths().unwrap().is_empty());
    let reader = Store::open_read_only(temp.db()).unwrap();
    reader.validate_repo_root(&a).unwrap();
    assert!(reader.validate_repo_root(&b).is_err());
}

/// A repo-local store travels with `mv`, a restore or a drive change, still
/// stamped with the absolute root it was built at. Once that root is gone the
/// stamp names nobody, so the next writer at the new location takes the store
/// over — and the queue it carries with it, which is repo-relative.
#[test]
fn a_store_whose_worktree_moved_rebinds_to_the_new_root_and_keeps_its_queue() {
    let temp = Scratch::new();
    let a = temp.0.join("a");
    let b = temp.0.join("b");
    fs::create_dir(&a).unwrap();
    let store = Store::open(temp.db()).unwrap();
    assert_eq!(store.bind_repo_root(&a).unwrap(), None);
    store
        .enqueue_pending_paths_under_root(&a, &["x.py".into()])
        .unwrap();
    fs::rename(&a, &b).unwrap();

    // A reader cannot rebind; it has to name the remedy that applies to a
    // store that moved, not "use a separate --db".
    let reader = Store::open_read_only(temp.db()).unwrap();
    let refusal = reader.validate_repo_root(&b).unwrap_err().to_string();
    assert!(refusal.contains("no longer exists"), "{refusal}");
    assert!(refusal.contains("devmap build"), "{refusal}");
    assert!(!refusal.contains("separate --db"), "{refusal}");

    let previous = store
        .bind_repo_root(&b)
        .expect("a writer at the new root takes over a store whose owner is gone")
        .expect("the rebind reports the root it replaced");
    assert!(previous.ends_with("a"), "{previous}");
    assert_eq!(store.bind_repo_root(&b).unwrap(), None, "already bound");
    assert_eq!(store.get_pending_paths().unwrap(), vec!["x.py".to_string()]);
    reader.validate_repo_root(&b).unwrap();
    assert!(reader.validate_repo_root(&a).is_err());
}

/// The refusal survives where it is right: both worktrees still exist, as
/// after a `cp -R`, and the message says so instead of implying a move.
#[test]
fn a_store_whose_owner_still_exists_is_refused_with_an_accurate_message() {
    let temp = Scratch::new();
    let a = temp.0.join("a");
    let b = temp.0.join("b");
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    let store = Store::open(temp.db()).unwrap();
    store.bind_repo_root(&a).unwrap();
    let refusal = store.bind_repo_root(&b).unwrap_err().to_string();
    assert!(refusal.contains("belongs to worktree"), "{refusal}");
    assert!(refusal.contains("still exists"), "{refusal}");
    // A requesting root that does not exist is never a rebind target, even
    // when the recorded owner is gone too.
    fs::remove_dir(&a).unwrap();
    let missing = temp.0.join("missing");
    assert!(store.bind_repo_root(&missing).is_err());
    assert!(Store::open_read_only(temp.db())
        .unwrap()
        .validate_repo_root(&b)
        .is_err());
}

#[test]
fn two_hundred_fifty_six_concurrent_edit_sessions_preserve_every_unique_event() {
    let temp = Scratch::new();
    // Independent connections model independent sessions, rather than sharing
    // one Rust mutex and accidentally serializing before SQLite is reached.
    let stores: Vec<_> = (0..256).map(|_| Store::open(temp.db()).unwrap()).collect();
    let barrier = std::sync::Barrier::new(stores.len());
    std::thread::scope(|scope| {
        for (session, store) in stores.iter().enumerate() {
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                let paths: Vec<_> = (0..100)
                    .map(|edit| format!("session_{session}/edit_{edit}.py"))
                    .collect();
                store.enqueue_pending_paths(&paths).unwrap();
            });
        }
    });
    let claims = stores[0].claim_pending_batch(30_000).unwrap();
    assert_eq!(claims.len(), 25_600);
    assert_eq!(
        claims
            .iter()
            .map(|claim| &claim.path)
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        25_600
    );
    assert_eq!(
        stores[0].clear_claimed_pending_paths(&claims).unwrap(),
        25_600
    );
    assert!(stores[0].get_pending_paths().unwrap().is_empty());
}

#[test]
fn missing_queue_identity_is_corruption_not_an_empty_queue() {
    let temp = Scratch::new();
    let store = Store::open(temp.db()).unwrap();
    store.enqueue_pending_paths(&["pending.py".into()]).unwrap();
    drop(store);
    let conn = rusqlite::Connection::open(temp.db()).unwrap();
    conn.execute("DELETE FROM pending_state", []).unwrap();
    drop(conn);
    assert!(
        Store::open_read_only(temp.db()).is_err(),
        "reader accepted missing queue identity"
    );
    assert!(
        Store::open(temp.db()).is_err(),
        "writer accepted missing queue identity"
    );
}

#[cfg(unix)]
#[test]
fn symlinked_database_names_cannot_bypass_writer_ownership() {
    let temp = Scratch::new();
    drop(Store::open(temp.db()).unwrap());
    let alias = temp.0.join("alias.sqlite");
    std::os::unix::fs::symlink(temp.db(), &alias).unwrap();
    let _owner = Store::lock_writer_at(&temp.db(), std::time::Duration::ZERO).unwrap();
    assert!(
        Store::lock_writer_at(&alias, std::time::Duration::ZERO).is_err(),
        "a symlink bypassed the active writer"
    );
}

#[test]
fn hardlinked_databases_are_refused_before_diverging_wal_or_lock_files() {
    let temp = Scratch::new();
    drop(Store::open(temp.db()).unwrap());
    // Creation left its (unheld) lock file; what is asserted below is that the
    // refusals create none.
    fs::remove_file(Store::writer_lock_path(&temp.db())).unwrap();
    let alias = temp.0.join("alias.sqlite");
    fs::hard_link(temp.db(), &alias).unwrap();
    let before = fs::read(temp.db()).unwrap();
    for path in [temp.db(), alias.clone()] {
        let writer = Store::open(&path)
            .err()
            .expect("hardlink writer was accepted");
        assert!(
            writer.to_string().contains("multiple hard links"),
            "{writer}"
        );
        let reader = Store::open_read_only(&path)
            .err()
            .expect("hardlink reader could miss another name's WAL");
        assert!(
            reader.to_string().contains("multiple hard links"),
            "{reader}"
        );
        let lock = Store::lock_writer_at(&path, std::time::Duration::ZERO)
            .expect_err("hardlink acquired independent writer ownership");
        assert!(lock.to_string().contains("multiple hard links"), "{lock}");
        assert!(!Store::writer_lock_path(&path).exists());
    }
    assert_eq!(fs::read(temp.db()).unwrap(), before);
    fs::remove_file(alias).unwrap();
    drop(Store::open_read_only(temp.db()).unwrap());
    drop(Store::lock_writer_at(&temp.db(), std::time::Duration::ZERO).unwrap());
}

#[cfg(unix)]
#[test]
fn a_filesystem_read_only_open_still_validates_queue_identity() {
    use std::os::unix::fs::PermissionsExt;
    let temp = Scratch::new();
    drop(Store::open(temp.db()).unwrap());
    fs::set_permissions(temp.db(), fs::Permissions::from_mode(0o444)).unwrap();
    if !restriction_holds(temp.db()) {
        return;
    }
    assert!(
        Store::open(temp.db()).unwrap().is_read_only(),
        "fixture must open read-only"
    );
    // A separate fixture avoids a read-only connection leaving read-only WAL sidecars.
    let temp = Scratch::new();
    drop(Store::open(temp.db()).unwrap());
    let conn = rusqlite::Connection::open(temp.db()).unwrap();
    conn.execute("DELETE FROM pending_state", []).unwrap();
    drop(conn);
    fs::set_permissions(temp.db(), fs::Permissions::from_mode(0o444)).unwrap();
    assert!(
        Store::open(temp.db()).is_err(),
        "read-only fallback skipped validation"
    );
}

#[test]
fn open_read_only_unsupported_schema_is_typed_not_substring() {
    // Plan D: classification must survive a wording change of the Display text.
    let temp = Scratch::new();
    drop(Store::open(temp.db()).unwrap());
    {
        let conn = rusqlite::Connection::open(temp.db()).unwrap();
        conn.execute("PRAGMA user_version = 11", []).unwrap();
    }
    let err = match Store::open_read_only(temp.db()) {
        Ok(_) => panic!("schema-behind must refuse"),
        Err(err) => err,
    };
    let (found, expected) = Store::unsupported_schema_versions(&err).unwrap_or_else(|| {
        panic!(
            "open_read_only must return a typed unsupported-schema error, not a bare string; got: {err}"
        )
    });
    assert_eq!(found, 11, "found schema must be what was stamped");
    assert_eq!(
        expected, CURRENT_SCHEMA_VERSION,
        "expected must be this binary's schema"
    );
}

#[test]
fn a_queue_burst_can_wait_out_a_long_writer_without_losing_the_edit() {
    let temp = Scratch::new();
    let store = Store::open(temp.db()).unwrap();
    let blocker = rusqlite::Connection::open(temp.db()).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let task = std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        store.enqueue_pending_paths(&["after-long-writer.py".into()])
    });
    started_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    // Longer than the ordinary connection's five-second busy timeout. Queue
    // producers need their own bounded admission budget for concurrent bursts.
    std::thread::sleep(std::time::Duration::from_secs(6));
    blocker.execute_batch("ROLLBACK").unwrap();
    task.join()
        .unwrap()
        .expect("the enqueue must survive temporary writer contention");
    let store = Store::open(temp.db()).unwrap();
    assert_eq!(
        store.get_pending_paths().unwrap(),
        vec!["after-long-writer.py"]
    );
}

#[cfg(unix)]
include!("../../testsupport/restriction.rs");

/// A reader handed to a long-lived caller (the MCP cache keeps one per path)
/// must follow a writer that commits in place. A quiescent WAL store has no
/// `-wal`, and opening it `?immutable=1` would pin the reader to the bytes it
/// first read: no locking, no change detection, no view of later frames.
#[cfg(unix)]
#[test]
fn a_long_lived_reader_sees_a_commit_made_in_place_after_it_opened() {
    use std::os::unix::fs::MetadataExt;
    let temp = Scratch::new();
    drop(Store::open(temp.db()).unwrap());
    let mut wal = temp.db().into_os_string();
    wal.push("-wal");
    assert!(
        !std::path::Path::new(&wal).exists(),
        "precondition: a quiescent WAL store has no -wal"
    );
    let inode = fs::metadata(temp.db()).unwrap().ino();
    let reader = Store::open_read_only(temp.db()).unwrap();
    assert!(reader.get_pending_paths().unwrap().is_empty());

    let writer = Store::open(temp.db()).unwrap();
    writer
        .enqueue_pending_paths(&["src/after_the_reader_opened.rs".into()])
        .unwrap();
    assert_eq!(
        fs::metadata(temp.db()).unwrap().ino(),
        inode,
        "the writer commits in place, so a cache keyed on the inode never evicts"
    );
    assert_eq!(
        reader.get_pending_paths().unwrap(),
        vec!["src/after_the_reader_opened.rs".to_string()],
        "reader opened before the commit must see it while the writer is attached"
    );
    drop(writer);
    assert_eq!(
        reader.get_pending_paths().unwrap(),
        vec!["src/after_the_reader_opened.rs".to_string()],
        "and after the writer closed and checkpointed"
    );
}
