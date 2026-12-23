//! Schema v47: the shared `symbols` dictionary, the ledger's backing table and
//! the templated reason text.
//!
//! v47 changes how the unresolved ledger is *stored* and is required to change
//! nothing a reader sees. Each test here states one half of that: what the
//! store now holds, and that `generation_unresolved` and `unresolved_rows`
//! still hand back exactly the text the resolver produced.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_analyze::analyze;
use devmap_extract::extract_file;
use devmap_resolve::model::{
    Resolution, ResolutionResult, UnresolvedClass, UnresolvedKind, UnresolvedReference,
};
use devmap_store::schema::CURRENT_SCHEMA_VERSION;
use devmap_store::{GenerationWriteOpts, Store};
use rusqlite::Connection;

#[allow(dead_code)]
#[path = "support/v27_shape.rs"]
mod v27_shape;

fn tmp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-{label}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

const SOURCES: [(&str, &str); 2] = [
    ("pkg/hub.py", "def hub():\n    return 1\n"),
    ("pkg/spoke.py", "def spoke():\n    return 2\n"),
];

/// A ledger row shaped like the resolver's most common one: the reason names
/// the row's own callee, quoted, and its own source file.
fn ladder_row(n: usize) -> UnresolvedReference {
    let file = SOURCES[n % 2].0;
    let callee = format!("callee_{n}");
    UnresolvedReference {
        source_file: file.into(),
        // Several rows to a symbol, so the dictionary is smaller than the ledger.
        source_symbol: format!("{file}::sym_{}", n / 3),
        callee_name: callee.clone(),
        kind: UnresolvedKind::Call,
        resolution: std::sync::Arc::new(Resolution::Unresolved {
            reason: format!(
                "no resolution ladder rung matched \"{callee}\" in {file} family Python"
            ),
        }),
        class: UnresolvedClass::Unresolved,
        receiver: if n.is_multiple_of(2) {
            None
        } else {
            Some(format!("recv_{n}"))
        },
        site: None,
    }
}

/// A row whose reason carries bytes hostile to templating: quotes and
/// backslashes `Debug` escapes, the slot characters themselves, a callee that
/// is a word of its own sentence, and a reason that names neither column.
fn hostile_rows() -> Vec<UnresolvedReference> {
    let file = SOURCES[0].0;
    let make = |symbol: &str, callee: &str, reason: String| UnresolvedReference {
        source_file: file.into(),
        source_symbol: symbol.to_string(),
        callee_name: callee.to_string(),
        kind: UnresolvedKind::Call,
        resolution: std::sync::Arc::new(Resolution::Unresolved { reason }),
        class: UnresolvedClass::Unresolved,
        receiver: None,
        site: None,
    };
    vec![
        make(
            "pkg/hub.py::quoted",
            "q\"uote\\",
            format!("no rung matched \"q\"uote\\\" in {file}"),
        ),
        make(
            "pkg/hub.py::slots",
            "f",
            format!("raw \u{1} and \u{2} beside \"f\" in {file}"),
        ),
        make(
            "pkg/hub.py::slot-in-name",
            "has\u{1}mark\u{2}",
            format!("no rung matched \"has\u{1}mark\u{2}\" in {file}"),
        ),
        make(
            "pkg/hub.py::word",
            "in",
            format!("no rung matched \"in\" in {file} in in"),
        ),
        make(
            "pkg/hub.py::plain",
            "g",
            "the callee is a local binding whose value is not known".to_string(),
        ),
        make(
            "pkg/hub.py::empty",
            "",
            format!("no rung matched \"\" in {file}"),
        ),
        make(
            "sym with no path prefix \u{e9}\u{4e2d}",
            "h",
            format!("twice {file} {file} \"h\"\"h\""),
        ),
    ]
}

fn save(store: &Store, unresolved: Vec<UnresolvedReference>) {
    let extractions: Vec<_> = SOURCES
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let resolution = ResolutionResult {
        edges: Vec::new(),
        receiver_types: Default::default(),
        reexport_chains: Default::default(),
        unresolved,
    };
    let analysis = analyze(&extractions, &resolution);
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
        )
        .unwrap();
}

type Row = (String, String, String, String, String, Option<String>);

/// What every reader is entitled to see for `rows`: the formatted resolution,
/// never a template.
fn expected(rows: &[UnresolvedReference]) -> Vec<Row> {
    let mut want: Vec<Row> = rows
        .iter()
        .map(|row| {
            (
                row.source_file.clone(),
                row.source_symbol.clone(),
                row.callee_name.clone(),
                format!("{:?}", row.resolution),
                row.class.label().to_string(),
                row.receiver.clone(),
            )
        })
        .collect();
    want.sort();
    want
}

/// The latest generation's ledger through `generation_unresolved`.
fn view_rows(db: &Path) -> Vec<Row> {
    let conn = Connection::open(db).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT source_file, source_symbol, callee_name, reason, classification, receiver
               FROM generation_unresolved
              WHERE generation_id = (SELECT max(id) FROM generations)",
        )
        .unwrap();
    let mut rows = stmt
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<Row>, _>>()
        .unwrap();
    rows.sort();
    rows
}

fn count(db: &Path, sql: &str) -> i64 {
    Connection::open(db)
        .unwrap()
        .query_row(sql, [], |row| row.get(0))
        .unwrap()
}

fn live_ids(db: &Path) -> Vec<i64> {
    let conn = Connection::open(db).unwrap();
    let mut stmt = conn
        .prepare("SELECT unresolved_id FROM unresolved_ledger WHERE valid_to IS NULL")
        .unwrap();
    let ids = stmt
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<Vec<i64>, _>>()
        .unwrap();
    ids
}

#[test]
fn the_ledger_is_a_backing_table_behind_a_view_of_the_old_name() {
    assert_eq!(CURRENT_SCHEMA_VERSION, 47);
    let dir = tmp_dir("v47-shape");
    let db = dir.join("devmap.sqlite");
    drop(Store::open(&db).unwrap());
    let conn = Connection::open(&db).unwrap();
    let kind = |name: &str| -> String {
        conn.query_row(
            "SELECT type FROM sqlite_master WHERE name = ?1",
            [name],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(kind("symbols"), "table");
    assert_eq!(kind("unresolved_ledger"), "table");
    assert_eq!(kind("unresolved_rows"), "view");
    assert_eq!(kind("generation_unresolved"), "view");
    // The view keeps the columns the table had, in the order it had them, so a
    // reader that selects from it by name or by position reads what it did.
    let columns: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info('unresolved_rows') ORDER BY cid")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        columns,
        [
            "unresolved_id",
            "source_file_id",
            "source_symbol",
            "callee_name",
            "reason_id",
            "classification_id",
            "receiver",
            "valid_from",
            "valid_to"
        ]
    );
    // All four ledger indexes are on the backing table, under their old names.
    let mut indexes: Vec<(String, String)> = conn
        .prepare(
            "SELECT name, tbl_name FROM sqlite_master
              WHERE type = 'index' AND name LIKE 'idx_unresolved_rows_%' ORDER BY name",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    indexes.sort();
    let names: Vec<&str> = indexes.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        [
            "idx_unresolved_rows_callee",
            "idx_unresolved_rows_closed",
            "idx_unresolved_rows_live_source",
            "idx_unresolved_rows_source_symbol"
        ]
    );
    assert!(indexes
        .iter()
        .all(|(_, table)| table == "unresolved_ledger"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn readers_see_the_formatted_reason_while_the_pool_holds_one_template() {
    let dir = tmp_dir("v47-template");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();
    let rows: Vec<UnresolvedReference> = (0..120).map(ladder_row).collect();
    save(&store, rows.clone());

    assert_eq!(view_rows(&db), expected(&rows));
    // 120 sentences, each naming a different callee: one template, and the
    // class label beside it.
    assert_eq!(count(&db, "SELECT COUNT(*) FROM unresolved_texts"), 2);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM unresolved_texts WHERE substr(text, 1, 1) = char(1)"
        ),
        1
    );
    // 80 distinct symbols over 120 rows, each stored once.
    assert_eq!(count(&db, "SELECT COUNT(*) FROM symbols"), 80);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(DISTINCT source_symbol_id) FROM unresolved_ledger"
        ),
        80
    );
    // `unresolved_rows` still answers by symbol text.
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM unresolved_rows WHERE source_symbol = 'pkg/hub.py::sym_0'"
        ),
        2
    );
    // The store's own reader agrees with the view.
    let latest = store.latest_unresolved(1000).unwrap();
    assert_eq!(latest.len(), 120);
    for (symbol, callee, reason) in &latest {
        let row = rows
            .iter()
            .find(|row| &row.source_symbol == symbol && &row.callee_name == callee)
            .expect("a row the write was given");
        assert_eq!(reason, &format!("{:?}", row.resolution));
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn hostile_reasons_and_names_read_back_byte_for_byte() {
    let dir = tmp_dir("v47-hostile");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();
    let mut rows = hostile_rows();
    rows.extend((0..9).map(ladder_row));
    save(&store, rows.clone());
    assert_eq!(view_rows(&db), expected(&rows));

    // And again through the warm path, which resolves texts by point lookup.
    rows.push(ladder_row(500));
    rows.remove(0);
    save(&store, rows.clone());
    assert_eq!(view_rows(&db), expected(&rows));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_warm_write_keeps_unchanged_rows_and_reuses_the_template() {
    let dir = tmp_dir("v47-warm");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();
    let first: Vec<UnresolvedReference> = (0..60).map(ladder_row).collect();
    save(&store, first.clone());
    let cold_ids = live_ids(&db);
    let texts_after_cold = count(&db, "SELECT COUNT(*) FROM unresolved_texts");
    let symbols_after_cold = count(&db, "SELECT COUNT(*) FROM symbols");

    // Two rows dropped, two added.
    let mut second: Vec<UnresolvedReference> = (2..60).map(ladder_row).collect();
    second.push(ladder_row(61));
    second.push(ladder_row(62));
    save(&store, second.clone());

    assert_eq!(view_rows(&db), expected(&second));
    let warm_ids = live_ids(&db);
    let kept = cold_ids.iter().filter(|id| warm_ids.contains(id)).count();
    assert_eq!(kept, 58, "rows that did not change must not be rewritten");
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM unresolved_texts"),
        texts_after_cold,
        "two more sites of the same shape need no new text"
    );
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM symbols"),
        symbols_after_cold + 2,
        "rows 61 and 62 each belong to a symbol the dictionary did not hold"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_v45_ledger_migrates_onto_templates_the_writer_recognises() {
    let dir = tmp_dir("v47-migrate");
    let db = dir.join("devmap.sqlite");
    let mut rows: Vec<UnresolvedReference> = (0..90).map(ladder_row).collect();
    rows.extend(hostile_rows());
    {
        let store = Store::open(&db).unwrap();
        save(&store, rows.clone());
    }
    let want = expected(&rows);

    // Put the store back into the shape a v45 binary wrote: flat symbol text,
    // one whole sentence per distinct reason, no dictionary.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        conn.execute_batch(v27_shape::REDUCE_V47_TO_V46).unwrap();
        conn.execute_batch("PRAGMA user_version = 45;").unwrap();
    }
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('symbols', 'unresolved_ledger')"
        ),
        0
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM unresolved_texts WHERE substr(text, 1, 1) = char(1)"
        ),
        0,
        "the reduction must leave whole sentences, or the reopen migrates nothing"
    );
    let sentences = count(&db, "SELECT COUNT(*) FROM unresolved_texts");
    assert!(sentences > 90, "one sentence per site: {sentences}");
    assert_eq!(
        view_rows(&db),
        want,
        "the reduced store reads the same ledger"
    );

    // Opening walks the v46 and v47 rungs.
    let store = Store::open(&db).expect("a v45 store must migrate and open");
    assert_eq!(count(&db, "PRAGMA user_version"), 47);
    assert_eq!(
        view_rows(&db),
        want,
        "the migration changed what a reader sees"
    );
    let texts_after = count(&db, "SELECT COUNT(*) FROM unresolved_texts");
    assert!(
        texts_after < 20,
        "90 sites of one shape must have collapsed onto a template: {texts_after} texts"
    );

    // The next build must find its own rows: same reasons, so the same text
    // ids, so nothing is closed and nothing is inserted but the one new row.
    let migrated_ids = live_ids(&db);
    rows.push(ladder_row(700));
    save(&store, rows.clone());
    assert_eq!(view_rows(&db), expected(&rows));
    let after_ids = live_ids(&db);
    let kept = migrated_ids
        .iter()
        .filter(|id| after_ids.contains(id))
        .count();
    assert_eq!(
        kept,
        migrated_ids.len(),
        "the first build after the migration rewrote rows it should have recognised"
    );
    assert_eq!(after_ids.len(), migrated_ids.len() + 1);
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM unresolved_texts"),
        texts_after,
        "the writer produced a text the migration did not"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_prune_retires_symbols_and_templates_nothing_names() {
    let dir = tmp_dir("v47-prune");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();
    // Each generation's rows live in symbols and reasons of their own.
    let batch = |tag: usize| -> Vec<UnresolvedReference> {
        (0..12)
            .map(|n| {
                let mut row = ladder_row(n);
                row.source_symbol = format!("{}::gen{tag}_sym_{}", row.source_file, n / 3);
                row.resolution = std::sync::Arc::new(Resolution::Unresolved {
                    reason: format!(
                        "generation {tag} could not match \"{}\" in {}",
                        row.callee_name, row.source_file
                    ),
                });
                row
            })
            .collect()
    };
    let mut last = Vec::new();
    for tag in 0..6 {
        last = batch(tag);
        save(&store, last.clone());
    }
    store.prune_generations_except_latest(1).unwrap();
    assert_eq!(view_rows(&db), expected(&last));
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM symbols
              WHERE id NOT IN (SELECT source_symbol_id FROM unresolved_ledger)
                AND id NOT IN (SELECT source_symbol_id FROM edge_ranges)
                AND id NOT IN (SELECT target_symbol_id FROM edge_ranges)
                AND id NOT IN (SELECT owner_symbol_id FROM literal_sites)"
        ),
        0,
        "a symbol outlived every row that named it"
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM unresolved_texts
              WHERE id NOT IN (SELECT reason_id FROM unresolved_ledger)
                AND id NOT IN (SELECT classification_id FROM unresolved_ledger)"
        ),
        0,
        "a text outlived every row that named it"
    );
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM pragma_foreign_key_check"),
        0
    );
    let _ = fs::remove_dir_all(&dir);
}
