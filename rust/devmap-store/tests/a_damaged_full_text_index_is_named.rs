//! A damaged full-text index is reported as that, with the command that fixes it.
//!
//! The index lives in `nodes_fts` (an FTS5 table and its shadow tables) and
//! `nodes_fts_map`, apart from the symbol rows. Damage there surfaced as
//! SQLite's "database disk image is malformed" — a message about the whole
//! database, which invites a rebuild nobody needs — and `devmap status`, which
//! never read the index, reported the store healthy. `devmap repair --fts`
//! existed for exactly this state and nothing pointed at it.
//!
//! Two kinds of damage, each asserted against search *and* status:
//! - **unreadable**: the FTS5 structure record is overwritten, so every MATCH
//!   fails;
//! - **partially lost**: half of one generation's index rows are deleted, so
//!   search silently returns a subset and reports it as the whole answer.
//!
//! And then the repair has to work on that store. A refusal that names a
//! command which itself fails on the damage it names is worse than none.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_extract::paths::fts_path_for_store;
use devmap_store::Store;
use rusqlite::Connection;

fn tmp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-fts-damage-{label}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

const WIDGETS: usize = 40;

/// A store holding one generation of `WIDGETS` functions named `widget_N`, and
/// how many of its symbols a search for `widget` finds (their file's too).
fn indexed_store(dir: &Path) -> (PathBuf, usize) {
    let db = dir.join("devmap.sqlite");
    let source: String = (0..WIDGETS)
        .map(|n| format!("def widget_{n}():\n    return {n}\n\n"))
        .collect();
    let extractions = vec![devmap_extract::extract_file("src/widgets.py", &source)];
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open(&db).unwrap();
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();
    let found = store.search_page("widget", 100).unwrap().unwrap().total as usize;
    assert!(
        found > WIDGETS,
        "fixture precondition: every widget and its file are searchable, found {found}"
    );
    (db, found)
}

fn assert_names_the_index(label: &str, message: &str) {
    assert!(
        message.contains("full-text index") && message.contains("devmap repair --fts"),
        "{label}: the report must name the full-text index and `devmap repair --fts`, \
         got: {message}"
    );
}

fn assert_repair_restores(db: &Path, found: usize) {
    Store::open(db)
        .unwrap()
        .repair_fts()
        .expect("`devmap repair --fts` must work on the damage it is named for");
    let reader = Store::open_read_only(db).unwrap();
    let page = reader.search_page("widget", 100).unwrap().unwrap();
    assert_eq!(page.total as usize, found, "repair must restore every row");
    let status = reader.status(&db.to_string_lossy()).unwrap();
    assert!(
        status
            .degraded_reason
            .as_deref()
            .is_none_or(|reason| !reason.contains("full-text index")),
        "a repaired index must not still be reported damaged: {:?}",
        status.degraded_reason
    );
}

#[test]
fn an_unreadable_index_is_named_by_search_and_status_and_repaired() {
    let dir = tmp_dir("unreadable");
    let (db, found) = indexed_store(&dir);
    {
        let conn = Connection::open(fts_path_for_store(&db)).unwrap();
        // Id 10 is FTS5's structure record: the list of segments every query
        // starts from. Garbage there fails every MATCH.
        let changed = conn
            .execute(
                "UPDATE nodes_fts_data SET block = X'FFFFFFFFFFFFFFFF' WHERE id = 10",
                [],
            )
            .unwrap();
        assert_eq!(
            changed, 1,
            "fixture precondition: the structure record exists"
        );
    }

    let reader = Store::open_read_only(&db).unwrap();
    let error = reader
        .search_page("widget", 100)
        .expect_err("a search over an unreadable index must not answer");
    assert_names_the_index("search", &error.to_string());

    let status = reader.status(&db.to_string_lossy()).unwrap();
    let reason = status
        .degraded_reason
        .clone()
        .expect("status must report an unreadable index as degraded");
    assert_names_the_index("status", &reason);
    assert!(
        !status.is_fresh(),
        "a store with an unreadable index is not fresh"
    );
    drop(reader);

    assert_repair_restores(&db, found);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_partially_lost_index_is_named_by_status_and_repaired() {
    let dir = tmp_dir("partial");
    let (db, found) = indexed_store(&dir);
    let lost = found / 2;
    {
        let conn = Connection::open(fts_path_for_store(&db)).unwrap();
        let removed = conn
            .execute(
                "DELETE FROM nodes_fts WHERE rowid IN (
                     SELECT rowid FROM nodes_fts ORDER BY rowid LIMIT ?1)",
                [lost as i64],
            )
            .unwrap();
        assert_eq!(removed, lost, "fixture precondition: half the rows go");
    }

    let reader = Store::open_read_only(&db).unwrap();
    let status = reader.status(&db.to_string_lossy()).unwrap();
    let reason = status
        .degraded_reason
        .clone()
        .expect("status must report a partially lost index as degraded");
    assert_names_the_index("status", &reason);
    let symbols = status.node_count;
    assert!(
        reason.contains(&format!("{} of {symbols}", symbols - lost)),
        "the reason must say how much of the index is left: {reason}"
    );
    drop(reader);

    assert_repair_restores(&db, found);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_corrupted_non_structure_block_in_nodes_fts_data_is_detected_and_repaired() {
    let dir = tmp_dir("non-structure-block");
    let db = dir.join("devmap.sqlite");
    // Build enough symbols to span multiple segment leaf blocks (`id > 10`) in
    // `nodes_fts_data` so corrupting the last non-structure block leaves
    // `id = 10` (the structure record) and earlier blocks intact.
    let source: String = (0..400)
        .map(|n| format!("def zwidget_{n:04}():\n    return {n}\n\n"))
        .collect();
    let extractions = vec![devmap_extract::extract_file("src/widgets.py", &source)];
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open(&db).unwrap();
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();
    let found = store.search_page("zwidget", 1000).unwrap().unwrap().total as usize;
    assert!(found >= 400, "expected >= 400 matches, got {found}");
    drop(store);

    {
        let fts_db = fts_path_for_store(&db);
        let conn = Connection::open(&fts_db).unwrap();
        let target_id: i64 = conn
            .query_row(
                "SELECT MAX(id) FROM nodes_fts_data WHERE id > 10",
                [],
                |row| row.get(0),
            )
            .expect("a non-structure FTS5 block (id > 10) must exist");
        let changed = conn
            .execute(
                "UPDATE nodes_fts_data SET block = X'FFFFFFFFFFFFFFFF' WHERE id = ?1",
                [target_id],
            )
            .unwrap();
        assert_eq!(changed, 1);
    }

    let reader = Store::open_read_only(&db).unwrap();
    // Both `search_index_damage` (status) and `search_index_unreadable` (build)
    // must detect non-structure block corruption.
    let status_damage = reader
        .search_index_damage()
        .unwrap()
        .expect("search_index_damage must detect non-structure block corruption");
    assert_names_the_index("search_index_damage", &status_damage);
    let build_damage = reader
        .search_index_unreadable()
        .unwrap()
        .expect("search_index_unreadable must detect non-structure block corruption");
    assert_names_the_index("search_index_unreadable", &build_damage);

    // Searching a term in the corrupted leaf block must be classified as typed
    // `FtsDamage` by `fts_verdict` rather than raw whole-file `SQLITE_CORRUPT`.
    let err = reader
        .search_page("zwidget", 1000)
        .expect_err("search over corrupted non-structure block must fail");
    assert!(
        Store::sqlite_error_is_full_text_damage(&err),
        "fts_verdict must classify non-structure block damage as typed FtsDamage, got: {err}"
    );
    assert_names_the_index("search_page", &err.to_string());
    drop(reader);

    Store::open(&db).unwrap().repair_fts().unwrap();
    let repaired = Store::open_read_only(&db).unwrap();
    assert!(repaired.search_index_damage().unwrap().is_none());
    assert!(repaired.search_index_unreadable().unwrap().is_none());
    assert_eq!(
        repaired
            .search_page("zwidget", 1000)
            .unwrap()
            .unwrap()
            .total as usize,
        found
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_corrupted_overflow_page_in_nodes_fts_data_is_detected_and_repaired() {
    use std::io::{Seek, SeekFrom, Write};

    let dir = tmp_dir("overflow-page");
    let db = dir.join("devmap.sqlite");
    let source: String = (0..600)
        .map(|n| format!("def overflow_symbol_long_identifier_{n:04}():\n    return {n}\n\n"))
        .collect();
    let extractions = vec![devmap_extract::extract_file("src/overflow.py", &source)];
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open(&db).unwrap();
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();
    let found = store
        .search_page("overflow_symbol_long_identifier", 1000)
        .unwrap()
        .unwrap()
        .total as usize;
    assert!(found >= 600);
    drop(store);

    // Checkpoint WAL and smash a page of `nodes_fts_data` in the FTS sidecar.
    let fts_db = fts_path_for_store(&db);
    let (target_page, page_size) = {
        let conn = Connection::open(&fts_db).unwrap();
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
        let root_page: i64 = conn
            .query_row(
                "SELECT rootpage FROM sqlite_master WHERE name = 'nodes_fts_data'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let page_size: i64 = conn
            .query_row("PRAGMA page_size", [], |row| row.get(0))
            .unwrap();
        (root_page, page_size)
    };
    {
        let mut file = fs::OpenOptions::new().write(true).open(&fts_db).unwrap();
        file.seek(SeekFrom::Start(((target_page - 1) * page_size) as u64))
            .unwrap();
        file.write_all(&vec![0xA5u8; page_size as usize]).unwrap();
        file.sync_all().unwrap();
    }
    for ext in ["-wal", "-shm"] {
        let mut side = fts_db.as_os_str().to_os_string();
        side.push(ext);
        let _ = fs::remove_file(PathBuf::from(side));
    }

    let reader = Store::open_read_only(&db).unwrap();
    let err = reader
        .search_page("overflow_symbol_long_identifier", 1000)
        .expect_err("search over smashed nodes_fts_data page must fail");
    assert!(
        Store::sqlite_error_is_full_text_damage(&err),
        "smashed nodes_fts_data must be classified as typed FtsDamage, got: {err}"
    );
    assert!(reader.search_index_damage().unwrap().is_some());
    assert!(reader.search_index_unreadable().unwrap().is_some());
    drop(reader);

    // Clean-clone fallback must recover the smashed shadow B-tree root page.
    Store::open_tolerating_full_text_damage(&db)
        .unwrap()
        .repair_fts()
        .expect("clean-clone repair_fts must recover smashed nodes_fts_data page");
    let repaired = Store::open_read_only(&db).unwrap();
    assert!(repaired.search_index_damage().unwrap().is_none());
    assert_eq!(
        repaired
            .search_page("overflow_symbol_long_identifier", 1000)
            .unwrap()
            .unwrap()
            .total as usize,
        found
    );
    let _ = fs::remove_dir_all(&dir);
}
