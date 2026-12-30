//! Schema 47: rows name their text by id, and the v45 relation names are views.

#[path = "support/v45_shape.rs"]
mod v45_shape;

use devmap_analyze::analyze;
use devmap_extract::{extract_file, Extraction, SymbolKind};
use devmap_resolve::Resolver;
use devmap_store::full_text;
use devmap_store::payload_stage::PayloadStagingDb;
use devmap_store::{
    interruption, GenerationSidecars, GenerationWriteOpts, Store, VacuumAction,
    CURRENT_SCHEMA_VERSION,
};
use rusqlite::Connection;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn scratch(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("devmap-v47-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

const APP: &str = "import missing\n\n\ndef caller(items):\n    total = 0\n    \
for item in items:\n        if item > 3:\n            total += helper(item) + item.weigh()\n        \
elif item < 0:\n            total -= len(str(item))\n        else:\n            total += 1\n    \
missing.go()\n    return \"app-literal\", \"shared-literal\", total\n\n\ndef helper(item):\n    \
return item, \"shared-literal\"\n";

fn extractions(round: usize) -> Vec<Extraction> {
    vec![
        extract_file("app.py", APP),
        extract_file(
            "lib.py",
            &format!("from app import helper\n\n\ndef lib_{round}():\n    return helper(\"lib-literal-{round}\")\n"),
        ),
    ]
}

fn commit(store: &Store, extractions: &[Extraction]) {
    let mut resolver = Resolver::new();
    resolver.index_extractions(extractions);
    let resolution = resolver.resolve_all(extractions).unwrap();
    let analysis = analyze(extractions, &resolution);
    store
        .save_generation(extractions, &resolution, &analysis)
        .unwrap();
}

/// A value with its type. rusqlite prints text as a list of its bytes, in which
/// nothing a test looks for is ever found.
fn cell(value: rusqlite::types::ValueRef<'_>) -> String {
    match value.as_str() {
        Ok(text) => format!("Text({text:?})"),
        Err(_) => format!("{value:?}"),
    }
}

fn rows(conn: &Connection, sql: &str) -> Vec<String> {
    let mut stmt = conn.prepare(sql).unwrap();
    let columns = stmt.column_count();
    let rows = stmt
        .query_map([], |row| {
            (0..columns)
                .map(|at| Ok(cell(row.get_ref(at)?)))
                .collect::<Result<Vec<_>, _>>()
                .map(|cells| cells.join("|"))
        })
        .unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}

/// Every relation the schema moved, read by its v45 name and columns.
const MOVED: [&str; 8] = [
    "SELECT * FROM edge_rows ORDER BY 1",
    "SELECT * FROM generation_edges ORDER BY 1, 2",
    "SELECT * FROM unresolved_rows ORDER BY 1",
    "SELECT * FROM unresolved_texts ORDER BY 1",
    "SELECT * FROM generation_unresolved ORDER BY 1, 2",
    "SELECT * FROM payload_literals ORDER BY 1, 3, 4, 5",
    "SELECT * FROM generation_literals ORDER BY 1, 2, 4, 5, 6",
    "SELECT * FROM payload_clone_blocks ORDER BY 1, 2",
];

fn moved_rows(path: &Path) -> Vec<Vec<String>> {
    let conn = Connection::open(path).unwrap();
    let read: Vec<Vec<String>> = MOVED.iter().map(|sql| rows(&conn, sql)).collect();
    for (sql, rows) in MOVED.iter().zip(&read) {
        assert!(
            !rows.is_empty(),
            "the fixture leaves nothing to compare in: {sql}"
        );
        assert!(
            !rows.iter().any(|row| row.contains("Null|Null|Null")),
            "{sql} reads lost text"
        );
    }
    read
}

#[test]
fn a_v45_store_migrates_in_place_and_answers_as_it_did() {
    let dir = scratch("migrate");
    let db = dir.join("store.sqlite");
    {
        let store = Store::open(&db).unwrap();
        commit(&store, &extractions(0));
        commit(&store, &extractions(1));
    }
    let fresh = moved_rows(&db);
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(v45_shape::REDUCE_TO_V45).unwrap();
        for table in [
            "edge_rows",
            "unresolved_rows",
            "payload_literals",
            "payload_clone_blocks",
        ] {
            let kind: String = conn
                .query_row(
                    "SELECT type FROM sqlite_master WHERE name = ?1",
                    [table],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(kind, "table", "{table} is a v45 table again");
        }
    }
    assert_eq!(
        moved_rows(&db),
        fresh,
        "the reduction itself must lose nothing"
    );

    let store = Store::open(&db).unwrap();
    assert_eq!(moved_rows(&db), fresh);
    let conn = Connection::open(&db).unwrap();
    assert_eq!(rows(&conn, "PRAGMA integrity_check"), [r#"Text("ok")"#]);
    assert!(rows(&conn, "PRAGMA foreign_key_check").is_empty());

    // It is a store the writer can go on with, and the next generation is the
    // one a store that never migrated would hold.
    commit(&store, &extractions(2));
    let never_migrated = dir.join("fresh.sqlite");
    {
        let store = Store::open(&never_migrated).unwrap();
        for round in 0..3 {
            commit(&store, &extractions(round));
        }
    }
    assert_eq!(moved_rows(&db), moved_rows(&never_migrated));
    let _ = fs::remove_dir_all(&dir);
}

const UPGRADE_DB: &str = "DEVMAP_V47_UPGRADE_DB";
/// Set, the child is told its disk does not say how much is free.
const UPGRADE_FREE_UNKNOWN: &str = "DEVMAP_V47_UPGRADE_FREE_UNKNOWN";
const UPGRADE_ARGS: [&str; 4] = ["--exact", "upgrading_process", "--ignored", "--nocapture"];

/// The child of the interrupted-upgrade tests: open one store, which upgrades it.
///
/// A process of its own, because an unwinding thread rolls back through
/// rusqlite's `Drop` and would show Rust's destructors, not SQLite's recovery.
#[test]
#[ignore = "child process for the interrupted-upgrade tests in this file"]
fn upgrading_process() {
    let Some(db) = std::env::var_os(UPGRADE_DB) else {
        return;
    };
    let open = || Store::open(Path::new(&db));
    let opened = if std::env::var_os(UPGRADE_FREE_UNKNOWN).is_some() {
        devmap_store::disk_space::with_free_bytes(|_| None, open)
    } else {
        open()
    };
    match opened {
        Ok(_) => println!("UPGRADED"),
        Err(error) => println!("REFUSED {error}"),
    }
}

/// A closed v45 store whose upgrade writes megabytes of log, and its rows.
fn large_v45_store(db: &Path) -> Vec<Vec<String>> {
    {
        let store = Store::open(db).unwrap();
        commit(&store, &extractions(0));
    }
    {
        let conn = Connection::open(db).unwrap();
        conn.execute_batch(v45_shape::REDUCE_TO_V45).unwrap();
        conn.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 20000)
             INSERT INTO payload_literals
                 (payload_id, line, span_start, value, qualified_name, symbol_name)
             SELECT (SELECT MIN(payload_id) FROM file_payloads), i, 1000000 + i,
                    printf('filler-%0200d', i), 'app.py::filler', 'filler'
               FROM n;",
        )
        .unwrap();
    }
    assert_eq!(schema_version(db), 45);
    moved_rows(db)
}

fn schema_version(db: &Path) -> i32 {
    Connection::open(db)
        .unwrap()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap()
}

/// An interrupted upgrade left the v45 store as it was, and the next open
/// finishes the job.
fn assert_whole_then_upgrades(db: &Path, before: &[Vec<String>]) {
    assert_eq!(schema_version(db), 45);
    assert_eq!(moved_rows(db), before);
    drop(Store::open(db).expect("the next open upgrades the store"));
    assert_eq!(schema_version(db), CURRENT_SCHEMA_VERSION);
    assert_eq!(moved_rows(db), before);
    let conn = Connection::open(db).unwrap();
    assert_eq!(rows(&conn, "PRAGMA integrity_check"), [r#"Text("ok")"#]);
}

#[test]
fn an_upgrade_killed_halfway_leaves_the_v45_store_whole() {
    let dir = scratch("killed-upgrade");
    let original = dir.join("v45.sqlite");
    let before = large_v45_store(&original);
    let mut halfway = 0;
    // An upgrade can finish before the kill arrives; that attempt shows nothing.
    for attempt in 0..40 {
        if halfway == 3 {
            break;
        }
        let db = dir.join(format!("store-{attempt}.sqlite"));
        let log = dir.join(format!("store-{attempt}.sqlite-wal"));
        fs::copy(&original, &db).unwrap();
        let logged = || fs::metadata(&log).map_or(0, |meta| meta.len());
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(UPGRADE_ARGS)
            .env(UPGRADE_DB, &db)
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("spawn the upgrading process");
        let deadline = Instant::now() + Duration::from_secs(60);
        while logged() < 256 * 1024 && child.try_wait().unwrap().is_none() {
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the upgrade wrote nothing for a minute");
            }
            std::thread::sleep(Duration::from_micros(100));
        }
        let _ = child.kill();
        child.wait().unwrap();
        if logged() == 0 || schema_version(&db) != 45 {
            continue;
        }
        halfway += 1;
        assert_whole_then_upgrades(&db, &before);
    }
    assert_eq!(halfway, 3, "no kill landed while the upgrade was writing");
    let _ = fs::remove_dir_all(&dir);
}

/// The file-size limit stands in for a full disk: SQLite's write fails partway
/// through the log, as it does when the space runs out.
#[cfg(unix)]
#[test]
fn an_upgrade_that_runs_out_of_room_leaves_the_v45_store_whole() {
    let dir = scratch("full-upgrade");
    let db = dir.join("store.sqlite");
    let before = large_v45_store(&db);
    let output = Command::new("sh")
        .args(["-c", "trap '' XFSZ; ulimit -f 2048 && exec \"$0\" \"$@\""])
        .arg(std::env::current_exe().unwrap())
        .args(UPGRADE_ARGS)
        .env(UPGRADE_DB, &db)
        .output()
        .expect("spawn the upgrading process");
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(
        said.contains("REFUSED"),
        "the upgrade had to fail: {said}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_whole_then_upgrades(&db, &before);
    let _ = fs::remove_dir_all(&dir);
}

/// Refused before the first write: a full disk hurts every other program on it,
/// and the log a failed upgrade wrote stays until its last reader is gone.
#[test]
fn an_upgrade_without_room_for_it_is_refused_before_it_writes() {
    let dir = scratch("no-room");
    let db = dir.join("store.sqlite");
    let before = large_v45_store(&db);
    let bytes = fs::read(&db).unwrap();
    let size = bytes.len() as u64;
    let need = devmap_store::disk_space::upgrade_needs(size);
    assert!(need > size, "the store is copied into the log");

    let refused =
        devmap_store::disk_space::with_free_bytes(move |_| Some(need - 1), || Store::open(&db));
    let error = refused.err().expect("the upgrade is refused").to_string();
    for part in ["free", "schema 45", "store.sqlite"] {
        assert!(error.contains(part), "{part:?} is not in: {error}");
    }
    assert!(fs::read(&db).unwrap() == bytes, "the store was written to");
    let log = dir.join("store.sqlite-wal");
    assert_eq!(fs::metadata(&log).map_or(0, |meta| meta.len()), 0);

    assert_eq!(schema_version(&db), 45);
    drop(
        devmap_store::disk_space::with_free_bytes(move |_| Some(need), || Store::open(&db))
            .expect("exactly enough is enough"),
    );
    assert_eq!(moved_rows(&db), before);
    // A store at this schema needs no room to be opened.
    drop(devmap_store::disk_space::with_free_bytes(|_| Some(0), || Store::open(&db)).unwrap());
    let _ = fs::remove_dir_all(&dir);
}

/// A store in another journal mode is switched to a log on opening, which is a
/// write as well. The refusal comes before that too.
#[test]
fn a_refused_upgrade_does_not_change_the_journal_mode() {
    let dir = scratch("no-room-rollback-journal");
    let db = dir.join("store.sqlite");
    large_v45_store(&db);
    let mode = Connection::open(&db).unwrap();
    assert_eq!(
        rows(&mode, "PRAGMA journal_mode=DELETE"),
        [r#"Text("delete")"#]
    );
    drop(mode);
    let bytes = fs::read(&db).unwrap();
    let refused = devmap_store::disk_space::with_free_bytes(|_| Some(0), || Store::open(&db));
    assert!(refused.is_err());
    assert!(fs::read(&db).unwrap() == bytes, "the store was written to");
    let _ = fs::remove_dir_all(&dir);
}

/// Leave committed pages in the log of the store at `db`, which stay there for
/// as long as the returned reader is open.
fn leave_a_log_behind(db: &Path) -> Connection {
    let reader = Connection::open(db).unwrap();
    assert_eq!(rows(&reader, "PRAGMA user_version"), ["Integer(45)"]);
    let writer = Connection::open(db).unwrap();
    writer
        .execute_batch(
            "PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE leftover (text TEXT);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 5000)
             INSERT INTO leftover SELECT printf('%0200d', i) FROM n;
             DROP TABLE leftover;",
        )
        .unwrap();
    reader
}

/// What a killed upgrade left in the log is room the next one can have, so it
/// is emptied before the answer is no.
#[test]
fn a_leftover_log_is_emptied_before_an_upgrade_is_refused() {
    let dir = scratch("no-room-leftover-log");
    let db = dir.join("store.sqlite");
    let before = large_v45_store(&db);
    let log = {
        let path = dir.join("store.sqlite-wal");
        move || fs::metadata(&path).map_or(0, |meta| meta.len())
    };
    let reader = leave_a_log_behind(&db);
    assert!(log() > 1 << 20, "no log was left: {}", log());
    let refused = devmap_store::disk_space::with_free_bytes(|_| Some(0), || Store::open(&db));
    let error = refused.err().expect("the upgrade is refused").to_string();
    assert!(error.contains("was not upgraded"), "{error}");
    assert_eq!(log(), 0, "the leftover log still takes room");
    drop(reader);
    assert_whole_then_upgrades(&db, &before);
    let _ = fs::remove_dir_all(&dir);
}

/// The same log on a disk that has just enough room without it: once it is
/// emptied, the upgrade goes on.
#[test]
fn an_upgrade_goes_on_in_the_room_a_leftover_log_took() {
    let dir = scratch("room-under-leftover-log");
    let db = dir.join("store.sqlite");
    large_v45_store(&db);
    let reader = leave_a_log_behind(&db);
    let size: u64 = reader
        .query_row(
            "SELECT page_count * page_size FROM pragma_page_count, pragma_page_size",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
        .unsigned_abs();
    let room = devmap_store::disk_space::upgrade_needs(size);
    let path = dir.join("store.sqlite-wal");
    let log = move || fs::metadata(&path).map_or(0, |meta| meta.len());
    assert!(log() > 1 << 20, "no log was left: {}", log());
    let free = move |_: &Path| Some(room.saturating_sub(log()));
    drop(devmap_store::disk_space::with_free_bytes(free, || Store::open(&db)).unwrap());
    assert_eq!(schema_version(&db), CURRENT_SCHEMA_VERSION);
    drop(reader);
    let _ = fs::remove_dir_all(&dir);
}

/// A filesystem that does not say how much is free cannot be checked. The
/// upgrade goes on, because its one transaction leaves the old store whole.
#[test]
fn an_upgrade_goes_on_where_free_space_is_unknown() {
    let dir = scratch("unknown-room");
    let db = dir.join("store.sqlite");
    let before = large_v45_store(&db);
    let output = Command::new(std::env::current_exe().unwrap())
        .args(UPGRADE_ARGS)
        .env(UPGRADE_DB, &db)
        .env(UPGRADE_FREE_UNKNOWN, "1")
        .output()
        .expect("spawn the upgrading process");
    assert!(String::from_utf8_lossy(&output.stdout).contains("UPGRADED"));
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(said.contains("could not tell how much space"), "{said}");
    assert_eq!(schema_version(&db), CURRENT_SCHEMA_VERSION);
    assert_eq!(moved_rows(&db), before);
    let _ = fs::remove_dir_all(&dir);
}

/// Once it is through, the store is as small as it can be and the log is empty,
/// also beside an idle reader. That the pages move after the commit and not in
/// it is what the test under a busy reader shows.
#[test]
fn an_upgrade_leaves_no_free_pages_and_no_log() {
    let dir = scratch("reclaim");
    let db = dir.join("store.sqlite");
    large_v45_store(&db);
    // Text the old tables held inline, so that most of the store is given back.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 60000)
             INSERT INTO payload_literals
                 (payload_id, line, span_start, value, qualified_name, symbol_name)
             SELECT (SELECT MIN(payload_id) FROM file_payloads), i, 9000000 + i,
                    printf('same-%0400d', 0), 'app.py::filler', 'filler'
               FROM n;",
        )
        .unwrap();
    }
    let size = fs::metadata(&db).unwrap().len();
    // An idle reader: its connection is open and reads nothing. While it is
    // there the log is not removed, so its length is what the upgrade left.
    let reader = Connection::open(&db).unwrap();
    assert_eq!(rows(&reader, "PRAGMA user_version"), ["Integer(45)"]);
    drop(Store::open(&db).expect("the store upgrades"));
    let log = fs::metadata(dir.join("store.sqlite-wal")).map_or(0, |meta| meta.len());
    assert_eq!(log, 0, "the upgrade left its log behind");
    let after = fs::metadata(&db).unwrap().len();
    assert!(after < size / 2, "{size} bytes before, {after} after");
    assert_eq!(rows(&reader, "PRAGMA freelist_count"), ["Integer(0)"]);
    drop(reader);
    let _ = fs::remove_dir_all(&dir);
}

/// While a reader keeps the log from being emptied, moving the freed pages only
/// makes it longer. The upgrade leaves them for a later build.
#[test]
fn an_upgrade_under_a_reader_does_not_lengthen_the_log_to_free_pages() {
    let dir = scratch("reclaim-under-reader");
    let db = dir.join("store.sqlite");
    let before = large_v45_store(&db);
    let reader = Connection::open(&db).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    assert_eq!(rows(&reader, "PRAGMA user_version"), ["Integer(45)"]);
    let store = Store::open(&db).expect("the store upgrades beside a reader");
    let free = |conn: &Connection| -> i64 {
        conn.query_row("PRAGMA freelist_count", [], |row| row.get(0))
            .unwrap()
    };
    let conn = Connection::open(&db).unwrap();
    assert!(free(&conn) > 0, "the pages were moved under a reader");
    assert_eq!(rows(&reader, "PRAGMA user_version"), ["Integer(45)"]);
    reader.execute_batch("COMMIT").unwrap();
    drop((reader, conn, store));
    assert_eq!(moved_rows(&db), before);
    let _ = fs::remove_dir_all(&dir);
}

/// A failed upgrade hands its log back although a reader is still attached.
#[cfg(unix)]
#[test]
fn a_failed_upgrade_does_not_leave_its_log_behind() {
    let dir = scratch("failed-log");
    let db = dir.join("store.sqlite");
    let before = large_v45_store(&db);
    let reader = Connection::open(&db).unwrap();
    assert_eq!(rows(&reader, "PRAGMA user_version"), ["Integer(45)"]);
    let output = Command::new("sh")
        .args(["-c", "trap '' XFSZ; ulimit -f 2048 && exec \"$0\" \"$@\""])
        .arg(std::env::current_exe().unwrap())
        .args(UPGRADE_ARGS)
        .env(UPGRADE_DB, &db)
        .output()
        .expect("spawn the upgrading process");
    assert!(String::from_utf8_lossy(&output.stdout).contains("REFUSED"));
    let log = fs::metadata(dir.join("store.sqlite-wal")).map_or(0, |meta| meta.len());
    assert_eq!(log, 0, "the failed upgrade left {log} bytes of log");
    drop(reader);
    assert_whole_then_upgrades(&db, &before);
    let _ = fs::remove_dir_all(&dir);
}

/// Reasons outlive the rows that named them until a prune. With no row left to
/// fill the symbol dictionary first, the reasons are what it starts with.
#[test]
fn a_v45_store_with_reasons_and_no_rows_migrates_with_its_symbol_index() {
    let dir = scratch("reasons-only");
    let db = dir.join("store.sqlite");
    drop(Store::open(&db).unwrap());
    let reasons = [
        "NameNotFound(\"\\\"missing\\\" in app.py family python\")",
        "NameNotFound(\"\\\"other\\\" in app.py family python\")",
    ];
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(v45_shape::REDUCE_TO_V45).unwrap();
        conn.execute("INSERT INTO paths (path) VALUES ('app.py')", [])
            .unwrap();
        for reason in reasons {
            conn.execute("INSERT INTO unresolved_texts (text) VALUES (?1)", [reason])
                .unwrap();
        }
    }

    let _store = Store::open(&db).expect("the store migrates");
    let conn = Connection::open(&db).unwrap();
    let count = |sql: &str| -> i64 { conn.query_row(sql, [], |row| row.get(0)).unwrap() };
    assert_eq!(count("SELECT COUNT(*) FROM symbol_texts"), 2);
    let kept: Vec<String> = conn
        .prepare("SELECT text FROM unresolved_texts ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(kept, reasons);
    assert_eq!(
        count("SELECT COUNT(*) FROM sqlite_master WHERE name = 'idx_symbol_texts_text'"),
        1,
        "the migration kept the index that makes a symbol one row"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// Schema 47 kept the reader floor at 30, so it had to answer a reader of
/// schema 30. Schema 48 refuses that reader; a store that an earlier schema 48
/// build stamped with a floor of 30 still admits it. These are the statements
/// such a reader (Waylode's vendored copy at schema 30) sends for `status` and
/// for a search, copied from its `db/generation.rs` and `db/query.rs`.
#[test]
fn a_schema_30_reader_is_answered_by_the_search_index() {
    let dir = scratch("reader-30");
    let db = dir.join("store.sqlite");
    let store = Store::open(&db).unwrap();
    commit(&store, &extractions(0));
    let conn = Connection::open(&db).unwrap();
    let count = |sql: &str| -> i64 { conn.query_row(sql, [], |row| row.get(0)).unwrap() };

    let symbols = count("SELECT COUNT(*) FROM payload_nodes");
    assert!(symbols > 0);
    for shadow in ["nodes_fts_content", "nodes_fts_docsize"] {
        assert_eq!(count(&format!("SELECT COUNT(*) FROM {shadow}")), symbols);
    }
    assert_eq!(
        count(
            "SELECT COUNT(*)
               FROM generations g
               JOIN file_rows r
                 ON g.id >= r.valid_from AND (r.valid_to IS NULL OR g.id < r.valid_to)
               JOIN payload_nodes n ON n.payload_id = r.payload_id
               JOIN nodes_fts f ON f.rowid = ((n.payload_id << 24) | n.ord_in_file)
              WHERE g.id = 1"
        ),
        symbols
    );
    let found: (String, String, String) = conn
        .query_row(
            "SELECT name, qualified_name, path
               FROM nodes_fts
              WHERE (nodes_fts.rowid >> 24) IN (
                        SELECT r.payload_id
                          FROM generations g
                          JOIN file_rows r
                            ON g.id >= r.valid_from
                           AND (r.valid_to IS NULL OR g.id < r.valid_to)
                         WHERE g.id = 1)
                AND nodes_fts MATCH '\"lib_0\"'
              ORDER BY rowid
              LIMIT 10",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!((found.0.as_str(), found.2.as_str()), ("lib_0", "lib.py"));
    let _ = fs::remove_dir_all(&dir);
}

/// The migration carries the search index across unread, so one that is
/// damaged neither blocks it nor costs the answers that never touch it.
#[test]
fn a_damaged_search_index_migrates_and_can_be_repaired() {
    let dir = scratch("fts");
    let db = dir.join("store.sqlite");
    {
        let store = Store::open(&db).unwrap();
        commit(&store, &extractions(0));
    }
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(v45_shape::REDUCE_TO_V45).unwrap();
        let (root, page): (i64, i64) = conn
            .query_row(
                "SELECT rootpage, (SELECT page_size FROM pragma_page_size)
                   FROM sqlite_master WHERE name = 'nodes_fts_docsize'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        drop(conn);
        let (root, page) = (root as u64, page as u64);
        use std::io::{Seek, SeekFrom, Write};
        let mut file = fs::OpenOptions::new().write(true).open(&db).unwrap();
        file.seek(SeekFrom::Start((root - 1) * page)).unwrap();
        file.write_all(&vec![0xff; page as usize]).unwrap();
    }
    let store = Store::open(&db).unwrap();
    assert!(!moved_rows(&db)[0].is_empty(), "the edges read either way");
    store.repair_fts().unwrap();
    let found = store.search_fts("lib_0", 10).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].2, "lib.py");
    assert!(store.search_fts("no_such_symbol", 10).unwrap().is_empty());
    let _ = fs::remove_dir_all(&dir);
}

fn literal_values(path: &Path) -> Vec<String> {
    let conn = Connection::open(path).unwrap();
    let mut stmt = conn
        .prepare("SELECT text FROM literal_values ORDER BY text")
        .unwrap();
    let texts = stmt.query_map([], |row| row.get(0)).unwrap();
    texts.collect::<Result<_, _>>().unwrap()
}

#[test]
fn a_literal_value_leaves_the_dictionary_with_its_last_row() {
    let dir = scratch("retire");
    let db = dir.join("store.sqlite");
    let store = Store::open(&db).unwrap();
    commit(&store, &extractions(0));
    commit(&store, &extractions(1));
    let held = literal_values(&db);
    assert!(held.contains(&"lib-literal-0".to_string()), "{held:?}");
    store.prune_generations_except_latest(1).unwrap();
    let held = literal_values(&db);
    assert!(!held.contains(&"lib-literal-0".to_string()), "{held:?}");
    for kept in ["lib-literal-1", "shared-literal", "app-literal"] {
        assert!(held.contains(&kept.to_string()), "{kept}: {held:?}");
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn literal_search_reads_the_dictionary_as_it_read_the_rows() {
    let dir = scratch("search");
    let store = Store::open(dir.join("store.sqlite")).unwrap();
    commit(&store, &extractions(0));
    commit(&store, &extractions(1));
    let search = |query: &str, exact| {
        let page = store.search_literals(query, exact, 50).unwrap().unwrap();
        assert_eq!(page.total as usize, page.rows.len());
        page.rows
            .into_iter()
            .map(|row| (row.file_path, row.value, row.symbol_name))
            .collect::<Vec<_>>()
    };
    let row = |path: &str, value: &str, name: &str| {
        (path.to_string(), value.to_string(), name.to_string())
    };
    let shared = [
        row("app.py", "shared-literal", "caller"),
        row("app.py", "shared-literal", "helper"),
    ];
    assert_eq!(search("shared-literal", true), shared);
    assert_eq!(search("shared-", false), shared, "prefix");
    assert_eq!(search("ared-lit", false), shared, "substring");
    assert_eq!(
        search("lib-literal", false),
        [row("lib.py", "lib-literal-1", "lib_1")]
    );
    assert!(search("lib-literal", true).is_empty());
    assert!(
        search("SHARED-LITERAL", false).is_empty(),
        "case is significant"
    );
    assert!(search("shared%", false).is_empty(), "wildcards are text");
    let _ = fs::remove_dir_all(&dir);
}

const SECRET: &str = "hunter2-planted-credential";

/// `config/secrets/keys.py` as an extractor older than the withholding rule
/// left it, beside an ordinary file.
fn extractions_from_before_the_rule() -> Vec<Extraction> {
    let path = "config/secrets/keys.py";
    assert!(devmap_extract::secret::is_secret_path(path));
    let mut stale = extract_file(path, "def key():\n    return \"placeholder\"\n");
    assert!(!stale.literals.is_empty());
    for literal in &mut stale.literals {
        literal.value = SECRET.to_string();
    }
    let mut all = extractions(0);
    all.push(stale);
    all
}

fn assert_absent(path: &Path, needle: &str, when: &str) {
    for suffix in ["", "-wal", "-journal"] {
        let mut file = path.as_os_str().to_os_string();
        file.push(suffix);
        let Ok(bytes) = fs::read(&file) else { continue };
        assert!(
            !bytes
                .windows(needle.len())
                .any(|at| at == needle.as_bytes()),
            "{when}: {} holds `{needle}`",
            Path::new(&file).display()
        );
    }
}

/// Both ways a payload is written, each handed an extraction that still
/// carries a secret file's value.
#[test]
fn no_payload_writer_puts_a_secret_files_value_on_disk() {
    let dir = scratch("secret");
    let all = extractions_from_before_the_rule();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&all);
    let resolution = resolver.resolve_all(&all).unwrap();
    let analysis = analyze(&all, &resolution);

    let owned = dir.join("owned.sqlite");
    Store::open(&owned)
        .unwrap()
        .save_generation(&all, &resolution, &analysis)
        .unwrap();

    let staged = dir.join("staged.sqlite");
    let mut stage = PayloadStagingDb::create_in_dir(&dir).unwrap();
    stage.stage_batch(&all).unwrap();
    assert_absent(stage.path(), SECRET, "the staging file");
    let store = Store::open(&staged).unwrap();
    store
        .save_generation_staged_with_policy(
            &all,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
            GenerationSidecars::default(),
            "0000000000000000000000000000000000000000",
            None,
            None,
            &stage,
        )
        .unwrap();
    drop(store);

    let expected = literal_values(&owned);
    assert!(expected.contains(&"<withheld: secret_path>".to_string()));
    for db in [&owned, &staged] {
        assert_absent(db, SECRET, "the committed store");
        assert_eq!(literal_values(db), expected, "{}", db.display());
        assert_eq!(moved_rows(db), moved_rows(&owned), "{}", db.display());
    }
    let _ = fs::remove_dir_all(&dir);
}

/// A value already at rest from before the rule: the next build withholds it in
/// the dictionary, and does not take the same text from an ordinary file.
#[test]
fn the_scrub_empties_the_dictionary_of_a_secret_files_values() {
    let dir = scratch("scrub");
    let db = dir.join("store.sqlite");
    let store = Store::open(&db).unwrap();
    let all = extractions_from_before_the_rule();
    commit(&store, &all);
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute("INSERT INTO literal_values (text) VALUES (?1)", [SECRET])
            .unwrap();
        let planted = conn
            .execute(
                "UPDATE literal_rows SET value_id = last_insert_rowid()
                  WHERE value_id = (SELECT id FROM literal_values WHERE text LIKE '<withheld%')",
                [],
            )
            .unwrap();
        assert_eq!(planted, 1);
    }
    assert!(literal_values(&db).contains(&SECRET.to_string()));
    commit(&store, &extractions(1));
    let held = literal_values(&db);
    assert!(!held.contains(&SECRET.to_string()), "{held:?}");
    assert!(held.contains(&"shared-literal".to_string()));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn stripping_a_snapshot_leaves_no_byte_of_any_literal() {
    let dir = scratch("strip");
    let db = dir.join("store.sqlite");
    // A value no symbol, path or reason repeats, so any hit is the literal.
    let planted = "zq9-strip-me-7f3a";
    let mut all = extractions(0);
    all[0].literals[0].value = planted.to_string();
    {
        let store = Store::open(&db).unwrap();
        commit(&store, &all);
    }
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }
    let holds = |path: &Path| {
        fs::read(path)
            .unwrap()
            .windows(planted.len())
            .any(|at| at == planted.as_bytes())
    };
    assert!(holds(&db), "the value must be there to strip");
    full_text::leave_words_of_deleted_rows(&Connection::open(&db).unwrap(), "zq9gone").unwrap();
    assert_eq!(deleted_words(&db), [300; 3]);
    devmap_store::strip::strip_staged_literals(&db).unwrap();
    assert_eq!(deleted_words(&db), [0; 3]);
    assert_absent(&db, planted, "the stripped snapshot");
    assert!(literal_values(&db).is_empty());
    let conn = Connection::open(&db).unwrap();
    assert!(rows(&conn, "SELECT * FROM payload_literals").is_empty());
    assert!(
        !rows(&conn, "SELECT * FROM edge_rows").is_empty(),
        "only literals go"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// A literal relation the strip does not know the tables of must stop the
/// export, not pass as already empty.
#[test]
fn stripping_refuses_a_literal_relation_it_did_not_empty() {
    let dir = scratch("strip-unknown");
    let db = dir.join("store.sqlite");
    drop(Store::open(&db).unwrap());
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "DROP VIEW generation_literals; DROP VIEW payload_literals;
             CREATE TABLE elsewhere (value TEXT); INSERT INTO elsewhere VALUES ('kept');
             CREATE VIEW payload_literals AS SELECT value FROM elsewhere;",
        )
        .unwrap();
    }
    let error = devmap_store::strip::strip_staged_literals(&db).unwrap_err();
    assert!(error.to_string().contains("payload_literals"), "{error:#}");
    let _ = fs::remove_dir_all(&dir);
}

/// Every table is decided on before it can leave the machine.
#[test]
fn stripping_refuses_a_table_nobody_decided_on() {
    let dir = scratch("strip-undecided");
    let db = dir.join("store.sqlite");
    drop(Store::open(&db).unwrap());
    devmap_store::strip::strip_staged_literals(&db).expect("the schema's own tables are known");
    Connection::open(&db)
        .unwrap()
        .execute_batch("CREATE TABLE added_later (said TEXT)")
        .unwrap();
    let error = devmap_store::strip::strip_staged_literals(&db).unwrap_err();
    assert!(error.to_string().contains("added_later"), "{error:#}");
    let _ = fs::remove_dir_all(&dir);
}

/// A closed store of two generations that no longer says it was cleaned, with
/// `LEFTOVER` in it where nothing names it.
fn store_with_leftovers(db: &Path) {
    {
        let store = Store::open(db).unwrap();
        commit(&store, &extractions(0));
        commit(&store, &extractions(1));
    }
    let conn = Connection::open(db).unwrap();
    conn.execute("INSERT INTO symbol_texts (text) VALUES (?1)", [LEFTOVER])
        .unwrap();
    full_text::leave_words_of_deleted_rows(&conn, "zq9leftword").unwrap();
    conn.pragma_update(None, "application_id", 0).unwrap();
}

/// How many words of deleted rows each full-text index of the store holds.
fn deleted_words(db: &Path) -> [usize; 3] {
    let conn = Connection::open(db).unwrap();
    full_text::INDEXES.map(|index| {
        full_text::words_of_deleted_rows(&conn, index)
            .unwrap()
            .len()
    })
}

const LEFTOVER: &str = "zq9-left-over-5e1c";

/// A new store has nothing older in it. One that may have is cleaned once, and
/// the bytes go with the rows.
#[test]
fn older_text_is_taken_out_once() {
    let dir = scratch("older-text");
    let db = dir.join("store.sqlite");
    assert!(!Store::open(&db).unwrap().may_hold_older_text().unwrap());
    store_with_leftovers(&db);
    assert_eq!(deleted_words(&db), [300; 3], "a merge does not drop them");
    let store = Store::open(&db).unwrap();
    assert!(store.may_hold_older_text().unwrap());
    assert!(store.freelist_needs_vacuum_without_checkpoint().unwrap());
    let cleaned = store.vacuum_if_needed().unwrap();
    assert_eq!(cleaned.action, VacuumAction::CleanedOlderText);
    assert_absent(&db, LEFTOVER, "the cleaned store");
    assert_eq!(deleted_words(&db), [0; 3]);
    assert_eq!(store.generation_count().unwrap(), 1);
    assert!(!store.may_hold_older_text().unwrap());
    assert_eq!(
        store.vacuum_if_needed().unwrap().action,
        VacuumAction::Declined
    );
    // Still a store to write to.
    commit(&store, &extractions(2));
    assert!(!store.may_hold_older_text().unwrap());
    let _ = fs::remove_dir_all(&dir);
}

/// A store without a generation has nothing to prune, and can hold words all
/// the same.
#[test]
fn a_store_without_a_generation_is_cleaned_too() {
    let dir = scratch("older-text-empty");
    let db = dir.join("store.sqlite");
    drop(Store::open(&db).unwrap());
    {
        let conn = Connection::open(&db).unwrap();
        full_text::leave_words_of_deleted_rows(&conn, "zq9leftword").unwrap();
        conn.pragma_update(None, "application_id", 0).unwrap();
    }
    assert_eq!(deleted_words(&db), [300; 3]);
    let store = Store::open(&db).unwrap();
    assert_eq!(store.take_out_older_text().unwrap(), None);
    assert!(!store.may_hold_older_text().unwrap());
    drop(store);
    assert_eq!(deleted_words(&db), [0; 3]);
    let _ = fs::remove_dir_all(&dir);
}

/// Without room for the rewrite the build goes on, and the store keeps saying
/// that it was not cleaned.
#[test]
fn a_clean_up_without_room_is_left_for_later_and_said_to_be() {
    let dir = scratch("older-text-no-room");
    let db = dir.join("store.sqlite");
    store_with_leftovers(&db);
    let store = Store::open(&db).unwrap();
    let kept = devmap_store::disk_space::with_free_bytes(
        |_| Some(0),
        || {
            assert!(store
                .take_out_older_text()
                .unwrap()
                .unwrap()
                .contains("free"));
            store.vacuum_if_needed().unwrap()
        },
    );
    assert_ne!(kept.action, VacuumAction::CleanedOlderText);
    assert!(store.may_hold_older_text().unwrap());
    assert_eq!(store.generation_count().unwrap(), 2, "nothing was given up");
    assert_eq!(store.take_out_older_text().unwrap(), None);
    assert!(!store.may_hold_older_text().unwrap());
    let _ = fs::remove_dir_all(&dir);
}

const INTERRUPTED_DB: &str = "DEVMAP_V47_INTERRUPTED_DB";
const INTERRUPTED_AT: &str = "DEVMAP_V47_INTERRUPTED_AT";
const STEPS: [&str; 3] = [
    "the rows are gone",
    "the file is rewritten",
    "the log is empty",
];

/// Run by `a_clean_up_that_stops_is_not_taken_for_done` in a process of its own.
#[test]
#[ignore = "aborts; run by its parent"]
fn interrupted_process() {
    let Some(db) = std::env::var_os(INTERRUPTED_DB) else {
        return;
    };
    let at = std::env::var(INTERRUPTED_AT).unwrap();
    let step = STEPS.into_iter().find(|step| *step == at).unwrap();
    let store = Store::open(Path::new(&db)).unwrap();
    let _ = interruption::stopping(step, interruption::Stop::Abort, || store.vacuum_if_needed());
    println!("NOT ABORTED");
}

/// A store with a stamp that an earlier version then wrote to: its older
/// generation is that version's, and only its rows say so.
fn stamped_store_with_an_older_generation(db: &Path) {
    let store = Store::open(db).unwrap();
    commit(&store, &extractions(0));
    let conn = Connection::open(db).unwrap();
    conn.execute(
        "UPDATE file_payloads SET analyzer_version = '0.2.5:extract-v148'",
        [],
    )
    .unwrap();
    conn.execute("INSERT INTO symbol_texts (text) VALUES (?1)", [LEFTOVER])
        .unwrap();
    commit(&store, &extractions(1));
    let stamp: i32 = conn
        .query_row("PRAGMA application_id", [], |row| row.get(0))
        .unwrap();
    assert!(stamp > 0, "it was stamped when it was made");
}

/// Wherever it stops, by an error or with the process, the store opens, answers
/// from the latest generation, and does not say that it is clean. The next
/// build finishes the work.
#[test]
fn a_clean_up_that_stops_is_not_taken_for_done() {
    for step in STEPS {
        for killed in [false, true] {
            let dir = scratch(if killed {
                "older-text-kill"
            } else {
                "older-text-fail"
            });
            let db = dir.join("store.sqlite");
            stamped_store_with_an_older_generation(&db);
            if killed {
                let child = Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "interrupted_process", "--ignored", "--nocapture"])
                    .env(INTERRUPTED_DB, &db)
                    .env(INTERRUPTED_AT, step)
                    .output()
                    .unwrap();
                assert!(!child.status.success(), "{step}: {child:?}");
                assert!(!String::from_utf8_lossy(&child.stdout).contains("NOT ABORTED"));
            } else {
                let store = Store::open(&db).unwrap();
                let went_on = interruption::stopping(step, interruption::Stop::Fail, || {
                    store.vacuum_if_needed()
                });
                assert_ne!(
                    went_on.expect("the build goes on").action,
                    VacuumAction::CleanedOlderText,
                    "{step}"
                );
            }
            let store = Store::open(&db).unwrap();
            assert!(store.may_hold_older_text().unwrap(), "{step}, {killed}");
            let conn = Connection::open(&db).unwrap();
            let sound: String = conn
                .query_row("PRAGMA integrity_check", [], |row| row.get(0))
                .unwrap();
            assert_eq!(sound, "ok", "{step}, {killed}");
            assert_eq!(store.latest_extractions().unwrap().len(), 2);
            drop(conn);
            assert_eq!(
                store.vacuum_if_needed().unwrap().action,
                VacuumAction::CleanedOlderText,
                "{step}, {killed}"
            );
            assert!(!store.may_hold_older_text().unwrap());
            assert_absent(&db, LEFTOVER, step);
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

/// Every row that names a generation or a stored file names one that is left.
#[test]
fn a_cleaned_store_has_no_row_of_an_older_generation() {
    let dir = scratch("older-rows");
    let db = dir.join("store.sqlite");
    stamped_store_with_an_older_generation(&db);
    let store = Store::open(&db).unwrap();
    assert_eq!(store.take_out_older_text().unwrap(), None);
    let conn = Connection::open(&db).unwrap();
    let columns: Vec<(String, String)> = conn
        .prepare(
            "SELECT t.name, c.name FROM sqlite_master t, pragma_table_info(t.name) c
              WHERE t.type = 'table' AND c.name IN ('generation_id', 'payload_id', 'valid_to')
                AND t.name NOT IN ('build_history', 'fts_integrity_watermark')",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(columns.len() > 20, "{columns:?}");
    for (table, column) in columns {
        let older = match column.as_str() {
            "generation_id" => "generation_id <> (SELECT max(id) FROM generations)",
            "payload_id" => "payload_id NOT IN (SELECT payload_id FROM file_rows)",
            _ => "valid_to IS NOT NULL",
        };
        let rows: i64 = conn
            .query_row(
                &format!("SELECT count(*) FROM \"{table}\" WHERE {older}"),
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0, "{table}.{column}");
    }
    let _ = fs::remove_dir_all(&dir);
}

/// An ordinary prune can delete the last row that shows what an earlier version
/// wrote. The stamp goes with it.
#[test]
fn a_prune_does_not_leave_a_stamp_that_is_wrong() {
    let dir = scratch("older-text-prune");
    let db = dir.join("store.sqlite");
    stamped_store_with_an_older_generation(&db);
    let store = Store::open(&db).unwrap();
    assert_eq!(store.prune_generations_keeping(1, &[]).unwrap(), 1);
    assert!(store.may_hold_older_text().unwrap());
    let _ = fs::remove_dir_all(&dir);
}

/// An earlier version that died before its commit wrote to the cache only, and
/// the next build deletes that row before it cleans.
#[test]
fn a_cached_extraction_of_an_earlier_version_is_older_text() {
    let dir = scratch("older-text-cache");
    let db = dir.join("store.sqlite");
    let store = Store::open(&db).unwrap();
    commit(&store, &extractions(0));
    assert!(!store.may_hold_older_text().unwrap());
    Connection::open(&db)
        .unwrap()
        .execute(
            "INSERT INTO extraction_cache VALUES (1, 'python', '1', '0.2.5:extract-v148', ?1, 0)",
            [LEFTOVER],
        )
        .unwrap();
    assert!(store.may_hold_older_text().unwrap());
    assert_eq!(store.prune_extraction_cache().unwrap(), 1);
    assert!(store.may_hold_older_text().unwrap(), "its bytes are left");
    assert_eq!(store.take_out_older_text().unwrap(), None);
    assert!(!store.may_hold_older_text().unwrap());
    assert_absent(&db, LEFTOVER, "the cleaned store");
    let _ = fs::remove_dir_all(&dir);
}

/// Nothing is deleted and nothing rewritten while somebody reads.
#[test]
fn a_clean_up_waits_for_a_reader() {
    let dir = scratch("older-text-reader");
    let db = dir.join("store.sqlite");
    stamped_store_with_an_older_generation(&db);
    let store = Store::open(&db).unwrap();
    let reader = Connection::open(&db).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let count = |conn: &Connection| -> i64 {
        conn.query_row("SELECT count(*) FROM generations", [], |row| row.get(0))
            .unwrap()
    };
    assert_eq!(count(&reader), 2);
    commit(&store, &extractions(2));
    let waits = store.take_out_older_text().unwrap();
    assert!(waits.unwrap().contains("reading"));
    assert_eq!(store.generation_count().unwrap(), 3);
    assert_eq!(count(&reader), 2, "the reader keeps its view");
    reader.execute_batch("COMMIT").unwrap();
    assert_eq!(store.take_out_older_text().unwrap(), None);
    assert_absent(&db, LEFTOVER, "the cleaned store");
    let _ = fs::remove_dir_all(&dir);
}

/// The stamp is about the past. An earlier version that writes to a cleaned
/// store does not renew it, and what it wrote is found by its number.
#[test]
fn a_cleaned_store_an_earlier_version_wrote_to_is_not_clean() {
    let dir = scratch("older-text-again");
    let db = dir.join("store.sqlite");
    let store = Store::open(&db).unwrap();
    commit(&store, &extractions(0));
    assert!(!store.may_hold_older_text().unwrap());
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "UPDATE file_payloads SET analyzer_version = '0.2.5:extract-v148'
          WHERE payload_id = (SELECT MIN(payload_id) FROM file_payloads)",
    )
    .unwrap();
    assert!(store.may_hold_older_text().unwrap());
    // It is in the latest generation: only a build can replace it.
    assert!(store
        .take_out_older_text()
        .unwrap()
        .unwrap()
        .contains("earlier extractor"));
    assert!(store.may_hold_older_text().unwrap());
    let _ = fs::remove_dir_all(&dir);
}

/// What one symbol writes and whether it is exported, each read for that symbol
/// alone.
#[test]
fn a_symbol_is_looked_up_by_itself() {
    let store = Store::open_in_memory().unwrap();
    let files = vec![
        extract_file(
            "kernel.rs",
            "pub fn run() -> &'static str {\n    \"blur_pass\"\n}\n",
        ),
        extract_file(
            "prose.rs",
            "fn note() -> &'static str {\n    \"not an identifier\"\n}\n",
        ),
    ];
    let function = |at: usize| {
        files[at]
            .symbols
            .iter()
            .find(|symbol| symbol.kind == SymbolKind::Function)
            .unwrap()
    };
    let name_in = |at: usize| function(at).qualified_name.clone();
    let (run, note) = (name_in(0), name_in(1));
    commit(&store, &files);
    let generation = store.latest_generation_id().unwrap().unwrap();
    let writes = |symbols: &[(&str, &str)]| {
        store
            .writes_identifier_literal_in(generation, symbols)
            .unwrap()
    };
    assert_eq!(writes(&[(&run, "kernel.rs")]), Some(true));
    assert_eq!(writes(&[(&note, "prose.rs")]), Some(false));
    assert_eq!(
        writes(&[
            (&note, "prose.rs"),
            ("nowhere.rs::gone", "nowhere.rs"),
            (&run, "kernel.rs")
        ]),
        Some(true)
    );
    assert_eq!(writes(&[(&run, "prose.rs")]), Some(false));
    assert_eq!(
        store
            .writes_identifier_literal_in(generation + 1, &[(&run, "kernel.rs")])
            .unwrap(),
        None
    );

    let exported = |file: usize, path: &str| {
        store
            .symbol_export_status_at_generation(generation, &[(name_in(file), path.to_string())])
            .unwrap()
            .unwrap()
            .get(&name_in(file))
            .copied()
    };
    assert_eq!(exported(0, "kernel.rs"), Some(function(0).is_exported));
    assert_eq!(exported(1, "prose.rs"), Some(function(1).is_exported));
    assert_ne!(exported(0, "kernel.rs"), exported(1, "prose.rs"));
    assert_eq!(exported(0, "prose.rs"), None);
}

/// Schema 49: `literal_rows` is a packed-rowid table (not `WITHOUT ROWID`),
/// `idx_literal_rows_owner` is absent, duplicate literals in one payload are
/// ignored, and both `writes_identifier_literal_in` and `search_literals`
/// execute with `SEARCH` plans only and preserve identical results across
/// v48 -> v49 migration.
#[test]
fn literal_rows_packed_rowid_schema49_parity() {
    let dir = scratch("packed-rowid-v49");
    let db = dir.join("store.sqlite");

    let mut files = vec![
        extract_file(
            "kernel.rs",
            "pub fn run() -> &'static str {\n    \"blur_pass\"\n}\n",
        ),
        extract_file(
            "prose.rs",
            "fn note() -> &'static str {\n    \"not an identifier\"\n}\n",
        ),
    ];
    // Duplicate an existing literal site in the same payload to verify Rust
    // deduplication matches the old 4-column PRIMARY KEY (INSERT OR IGNORE).
    let dup = files[0].literals[0].clone();
    files[0].literals.push(dup);

    let run = files[0]
        .symbols
        .iter()
        .find(|symbol| symbol.kind == SymbolKind::Function)
        .unwrap()
        .qualified_name
        .clone();
    let note = files[1]
        .symbols
        .iter()
        .find(|symbol| symbol.kind == SymbolKind::Function)
        .unwrap()
        .qualified_name
        .clone();

    {
        let store = Store::open(&db).unwrap();
        commit(&store, &files);
    }

    let conn = Connection::open(&db).unwrap();
    let table_sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'literal_rows'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        !table_sql.to_ascii_uppercase().contains("WITHOUT ROWID"),
        "literal_rows must be a standard rowid table: {table_sql}"
    );
    let owner_index_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
              WHERE type = 'index' AND name = 'idx_literal_rows_owner'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        owner_index_count, 0,
        "idx_literal_rows_owner must be absent in schema 49"
    );

    // Every rowid must pack (payload_id << 24) | ord.
    let bad_rowids: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM literal_rows WHERE (rowid >> 24) <> payload_id",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        bad_rowids, 0,
        "all literal_rows rowids must pack payload_id"
    );

    // Duplicate literal in kernel.rs must have been ignored.
    let blur_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM payload_literals WHERE value = 'blur_pass'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(blur_count, 1, "duplicate literal site must be deduplicated");

    // Query plan for writes_identifier_literal_in must use SEARCH only (no SCAN).
    let owner_plan = rows(
        &conn,
        "EXPLAIN QUERY PLAN
         SELECT v.text FROM literal_rows l
           LEFT JOIN literal_values v ON v.id = l.value_id
          WHERE l.rowid >= (1 << 24) AND l.rowid < (2 << 24)
            AND l.owner_id = (SELECT id FROM symbol_texts WHERE text = 'kernel.rs::run')",
    );
    assert!(
        owner_plan.iter().any(|step| step.contains("SEARCH")),
        "owner lookup must use SEARCH: {owner_plan:#?}"
    );
    assert!(
        !owner_plan.iter().any(|step| step.contains("SCAN")),
        "owner lookup must not SCAN: {owner_plan:#?}"
    );

    // Query plan for search_literals (exact value lookup) must use idx_payload_literals_value.
    let value_plan = rows(
        &conn,
        "EXPLAIN QUERY PLAN
         SELECT p.path, l.line, l.span_start, x.text, q.text, n.text
           FROM literal_rows l
           JOIN file_rows r ON r.payload_id = l.payload_id
           JOIN generations g
             ON g.id = 1 AND g.id >= r.valid_from AND (r.valid_to IS NULL OR g.id < r.valid_to)
           JOIN paths p ON p.id = r.file_id
           LEFT JOIN literal_values x ON x.id = l.value_id
           LEFT JOIN symbol_texts q   ON q.id = l.owner_id
           LEFT JOIN symbol_texts n   ON n.id = l.name_id
          WHERE l.value_id = (SELECT v.id FROM literal_values v WHERE v.text = 'blur_pass')",
    );
    assert!(
        value_plan
            .iter()
            .any(|step| step.contains("idx_payload_literals_value")),
        "literal search must use idx_payload_literals_value: {value_plan:#?}"
    );
    assert!(
        !value_plan.iter().any(|step| step.contains("SCAN")),
        "literal search must not SCAN: {value_plan:#?}"
    );

    // Verify store APIs on the fresh schema-49 DB.
    let store = Store::open(&db).unwrap();
    let generation = store.latest_generation_id().unwrap().unwrap();
    assert_eq!(
        store
            .writes_identifier_literal_in(generation, &[(&run, "kernel.rs")])
            .unwrap(),
        Some(true)
    );
    assert_eq!(
        store
            .writes_identifier_literal_in(generation, &[(&note, "prose.rs")])
            .unwrap(),
        Some(false)
    );
    let page = store
        .search_literals("blur_pass", true, 10)
        .unwrap()
        .unwrap();
    assert_eq!(page.total, 1);
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0].file_path, "kernel.rs");
    assert_eq!(page.rows[0].value, "blur_pass");

    // Simulate a schema-48 store (WITHOUT ROWID + idx_literal_rows_owner) and
    // verify migrate_to_v49 produces identical rows and packed rowids.
    let before_rows = rows(&conn, "SELECT * FROM payload_literals ORDER BY 1, 3, 4, 5");
    drop(store);
    conn.execute_batch(
        "CREATE TABLE literal_rows_v48 (
             payload_id INTEGER NOT NULL REFERENCES file_payloads(payload_id),
             span_start INTEGER NOT NULL,
             value_id   INTEGER NOT NULL,
             owner_id   INTEGER NOT NULL,
             name_id    INTEGER NOT NULL,
             line       INTEGER NOT NULL,
             PRIMARY KEY (payload_id, span_start, value_id, owner_id)
         ) WITHOUT ROWID;
         INSERT INTO literal_rows_v48
             (payload_id, span_start, value_id, owner_id, name_id, line)
         SELECT payload_id, span_start, value_id, owner_id, name_id, line
           FROM literal_rows;
         DROP VIEW IF EXISTS generation_literals;
         DROP VIEW IF EXISTS payload_literals;
         DROP TABLE literal_rows;
         ALTER TABLE literal_rows_v48 RENAME TO literal_rows;
         CREATE INDEX idx_payload_literals_value ON literal_rows(value_id);
         CREATE INDEX idx_literal_rows_owner ON literal_rows(owner_id);
         CREATE VIEW payload_literals AS
         SELECT l.payload_id AS payload_id,
                l.line       AS line,
                l.span_start AS span_start,
                v.text       AS value,
                q.text       AS qualified_name,
                n.text       AS symbol_name
           FROM literal_rows l
           LEFT JOIN literal_values v ON v.id = l.value_id
           LEFT JOIN symbol_texts q   ON q.id = l.owner_id
           LEFT JOIN symbol_texts n   ON n.id = l.name_id;
         CREATE VIEW generation_literals AS
         SELECT g.id          AS generation_id,
                r.file_id     AS file_id,
                l.line        AS line,
                l.span_start  AS span_start,
                l.value       AS value,
                l.qualified_name AS qualified_name,
                l.symbol_name AS symbol_name
           FROM file_rows r
           JOIN generations g
             ON g.id >= r.valid_from
            AND (r.valid_to IS NULL OR g.id < r.valid_to)
           JOIN payload_literals l ON l.payload_id = r.payload_id;
         PRAGMA user_version = 48;",
    )
    .unwrap();
    drop(conn);

    let migrated = Store::open(&db).unwrap();
    assert_eq!(schema_version(&db), CURRENT_SCHEMA_VERSION);
    let conn = Connection::open(&db).unwrap();
    assert_eq!(
        rows(&conn, "SELECT * FROM payload_literals ORDER BY 1, 3, 4, 5"),
        before_rows
    );
    let migrated_bad_rowids: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM literal_rows WHERE (rowid >> 24) <> payload_id",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(migrated_bad_rowids, 0);
    let migrated_owner_idx: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
              WHERE type = 'index' AND name = 'idx_literal_rows_owner'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(migrated_owner_idx, 0);
    assert_eq!(
        migrated
            .writes_identifier_literal_in(generation, &[(&run, "kernel.rs")])
            .unwrap(),
        Some(true)
    );
    assert_eq!(rows(&conn, "PRAGMA integrity_check"), [r#"Text("ok")"#]);
    let _ = fs::remove_dir_all(&dir);
}
