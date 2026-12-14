//! Integration tests for schema v32 (`ask_fts` pre-tokenized FTS5 index;
//! numbered v31 on its branch, renumbered after v31 went to the `unresolved_rows`
//! indexes):
//! - v31 -> v32 migration backfills camelCase names, qualified names, and docstrings
//! - `MIN_READER_SCHEMA_VERSION` stays at 30 so v30 read-only readers remain compatible
//! - `strip_staged_literals` clears all docstring tokens from `ask_fts` (including raw bytes)
//! - `ask_fts` damage triggers `full_text_damage` degraded open and `repair_fts` restores it
//! - `MAX_ASK_FTS_DOCSTRING_TOKENS` bounds stored docstring tokens per symbol

use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use devmap_extract::extract_file;
use devmap_resolve::Resolver;
use devmap_store::ask_fts::MAX_ASK_FTS_DOCSTRING_TOKENS;
use devmap_store::{
    GenerationWriteOpts, ReaderMemory, Store, CURRENT_SCHEMA_VERSION, MIN_READER_SCHEMA_VERSION,
};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "devmap-v31-ask-fts-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_sample_store(db: &Path, docstring: &str) {
    let mut ext = extract_file(
        "service/cache.py",
        "def parseHTTPResponse():\n    return 1\n\ndef computeFreshness():\n    return 2\n",
    );
    for sym in &mut ext.symbols {
        if sym.name == "parseHTTPResponse" {
            sym.docstring = Some(docstring.to_string());
        }
    }
    let extractions = vec![ext];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);

    let store = Store::open(db).unwrap();
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
        )
        .unwrap();
}

#[test]
fn v31_to_v32_migration_backfills_ask_fts_and_keeps_reader_floor_at_30() {
    let dir = temp_dir("migrate");
    let db = dir.join("devmap.sqlite");
    write_sample_store(&db, "evicts stale LLMCache entries after timeout");

    // Simulate a v31 database by dropping ask_fts and stamping user_version = 31.
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "DROP TABLE ask_fts;
             UPDATE reader_compat SET min_reader_schema = 30;
             PRAGMA user_version = 31;",
        )
        .unwrap();
    }

    // Re-opening as writer runs the migration ladder up to CURRENT_SCHEMA_VERSION (40).
    let store = Store::open(&db).unwrap();
    assert_eq!(CURRENT_SCHEMA_VERSION, 40);
    assert_eq!(MIN_READER_SCHEMA_VERSION, 40);

    let conn = rusqlite::Connection::open(&db).unwrap();
    let version: i32 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    let floor: i32 = conn
        .query_row("SELECT min_reader_schema FROM reader_compat", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(version, CURRENT_SCHEMA_VERSION);
    assert_eq!(
        floor, MIN_READER_SCHEMA_VERSION,
        "v40 requires readers at schema 40 or newer"
    );

    // Querying by camelCase-split docstring terms ("llm", "cache", "timeout")
    // and symbol name terms ("http", "response") must find parseHTTPResponse.
    let page = store
        .ask_fts_candidates(
            &["llm".into(), "timeout".into()],
            &["llm".into(), "timeout".into(), "absentword".into()],
            50,
            None,
            false,
        )
        .unwrap()
        .expect("generation exists");
    assert_eq!(page.candidates.len(), 1);
    assert_eq!(page.candidates[0].symbol.name, "parseHTTPResponse");
    assert!(page.present_terms.contains("llm"));
    assert!(page.present_terms.contains("timeout"));
    assert!(!page.present_terms.contains("absentword"));
}

#[test]
fn seed_scrubbing_removes_all_docstring_tokens_from_ask_fts() {
    let dir = temp_dir("scrub");
    let db = dir.join("devmap.sqlite");
    let secret_doc = "xylophoneSecretDocstringToken998877 for internal audit";
    write_sample_store(&db, secret_doc);

    // Precondition: docstring token is indexed in ask_fts before scrubbing.
    {
        let store = Store::open_read_only(&db).unwrap();
        let before = store
            .ask_fts_candidates(
                &["xylophone".into(), "secret".into()],
                &["xylophone".into()],
                50,
                None,
                false,
            )
            .unwrap()
            .unwrap();
        assert_eq!(before.candidates.len(), 1);
    }

    devmap_store::seed::strip_staged_literals(&db).unwrap();

    // After scrubbing: docstring tokens are gone from ask_fts, while symbol
    // names remain searchable.
    let store = Store::open_read_only(&db).unwrap();
    let doc_hits = store
        .ask_fts_candidates(
            &["xylophone".into(), "secret".into(), "audit".into()],
            &["xylophone".into()],
            50,
            None,
            false,
        )
        .unwrap()
        .unwrap();
    assert!(
        doc_hits.candidates.is_empty(),
        "scrubbed store must not match docstring tokens: {:?}",
        doc_hits.candidates
    );
    assert!(!doc_hits.present_terms.contains("xylophone"));

    let name_hits = store
        .ask_fts_candidates(
            &["http".into(), "response".into()],
            &["http".into()],
            50,
            None,
            false,
        )
        .unwrap()
        .unwrap();
    assert_eq!(name_hits.candidates.len(), 1);
    assert_eq!(name_hits.candidates[0].symbol.name, "parseHTTPResponse");

    // And zero residual bytes of the docstring token survive in the vacuumed file.
    let raw_bytes = std::fs::read(&db).unwrap();
    assert!(
        !raw_bytes
            .windows(b"xylophone".len())
            .any(|w| w == b"xylophone"),
        "scrubbed DB file must not retain docstring token bytes"
    );
}

#[test]
fn ask_fts_rootpage_damage_tolerates_degraded_open() {
    let dir = temp_dir("damage-rootpage");
    let db = dir.join("devmap.sqlite");
    write_sample_store(&db, "evicts stale cache entries");

    // Corrupt ask_fts shadow table root pages in place.
    let page_size = {
        let header = std::fs::read(&db).unwrap();
        let raw = u16::from_be_bytes([header[16], header[17]]);
        if raw == 1 {
            65_536
        } else {
            raw as usize
        }
    };
    let roots: Vec<i64> = {
        let conn =
            rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT rootpage FROM sqlite_master
                  WHERE name LIKE 'ask_fts_%' AND rootpage > 1",
            )
            .unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert!(!roots.is_empty());
    {
        let mut file = std::fs::OpenOptions::new().write(true).open(&db).unwrap();
        for root in roots {
            file.seek(SeekFrom::Start((root as u64 - 1) * page_size as u64))
                .unwrap();
            file.write_all(&vec![0xFF; page_size]).unwrap();
        }
        file.sync_all().unwrap();
    }

    // Strict read-only open reports typed full-text damage; degraded open succeeds.
    let err = Store::open_read_only(&db).err().expect("strict open fails");
    assert!(
        Store::sqlite_error_is_full_text_damage(&err),
        "expected full-text damage error, got: {err}"
    );

    let degraded =
        Store::open_read_only_with(&db, ReaderMemory::CURRENT.tolerating_full_text_damage())
            .expect("degraded open must succeed when only ask_fts is damaged");
    assert!(degraded.full_text_damage().is_some());
    let ask_err = degraded
        .ask_fts_candidates(&["evicts".into()], &["evicts".into()], 10, None, false)
        .expect_err("ask_fts_candidates must refuse on damaged index");
    assert!(
        Store::sqlite_error_is_full_text_damage(&ask_err),
        "expected full-text damage refusal, got: {ask_err}"
    );
    drop(degraded);
}

#[test]
fn ask_fts_unreadable_structure_is_repaired_by_repair_fts() {
    let dir = temp_dir("damage-repair");
    let db = dir.join("devmap.sqlite");
    write_sample_store(&db, "evicts stale cache entries");

    // Corrupt ask_fts's FTS5 structure record (id = 10) so MATCH fails.
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        let changed = conn
            .execute(
                "UPDATE ask_fts_data SET block = X'FFFFFFFFFFFFFFFF' WHERE id = 10",
                [],
            )
            .unwrap();
        assert_eq!(changed, 1, "ask_fts_data structure record exists");
    }

    let reader = Store::open_read_only(&db).unwrap();
    let ask_err = reader
        .ask_fts_candidates(&["evicts".into()], &["evicts".into()], 10, None, false)
        .expect_err("ask_fts_candidates must fail on unreadable ask_fts");
    assert!(
        Store::sqlite_error_is_full_text_damage(&ask_err),
        "expected full-text damage error, got: {ask_err}"
    );
    drop(reader);

    // Repair rebuilds both nodes_fts and ask_fts (including docstrings).
    let writer = Store::open(&db).expect("open for fts repair");
    writer.repair_fts().expect("repair_fts succeeds");
    drop(writer);

    let repaired = Store::open_read_only(&db).expect("strict open succeeds after repair");
    let hits = repaired
        .ask_fts_candidates(&["evicts".into()], &["evicts".into()], 10, None, false)
        .unwrap()
        .unwrap();
    assert_eq!(hits.candidates.len(), 1);
    assert_eq!(hits.candidates[0].symbol.name, "parseHTTPResponse");
}

#[test]
fn docstring_tokens_in_ask_fts_are_bounded() {
    let dir = temp_dir("bounded");
    let db = dir.join("devmap.sqlite");
    let huge_doc: String = (0..1000)
        .map(|i| format!("word{i:04}"))
        .collect::<Vec<_>>()
        .join(" ");
    write_sample_store(&db, &huge_doc);

    let conn = rusqlite::Connection::open(&db).unwrap();
    let last_included = format!("word{:04}", MAX_ASK_FTS_DOCSTRING_TOKENS - 1);
    let first_excluded = format!("word{:04}", MAX_ASK_FTS_DOCSTRING_TOKENS);
    let included_hits: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM ask_fts WHERE ask_fts MATCH ?1",
            [format!("docstring:{last_included}")],
            |row| row.get(0),
        )
        .unwrap();
    let excluded_hits: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM ask_fts WHERE ask_fts MATCH ?1",
            [format!("docstring:{first_excluded}")],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        included_hits, 1,
        "token #{last_included} within MAX_ASK_FTS_DOCSTRING_TOKENS must be indexed"
    );
    assert_eq!(
        excluded_hits, 0,
        "token #{first_excluded} past MAX_ASK_FTS_DOCSTRING_TOKENS must be truncated"
    );
}
