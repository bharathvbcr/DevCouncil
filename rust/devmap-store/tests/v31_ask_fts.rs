//! Integration tests for schema v32 (`ask_fts` pre-tokenized FTS5 index;
//! numbered v31 on its branch, renumbered after v31 went to the `unresolved_rows`
//! indexes):
//! - v31 -> v32 migration backfills camelCase names, qualified names, and docstrings
//! - v32 kept the reader floor of v30 (`SCHEMA_READER_FLOORS`)
//! - `strip_staged_literals` clears all docstring tokens from `ask_fts` (including raw bytes)
//! - `ask_fts` damage triggers `full_text_damage` degraded open and `repair_fts` restores it
//! - `MAX_ASK_FTS_DOCSTRING_TOKENS` bounds stored docstring tokens per symbol

#[path = "support/v45_shape.rs"]
mod v45_shape;

use std::collections::HashSet;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use devmap_extract::extract_file;
use devmap_resolve::Resolver;
use devmap_store::ask_fts::MAX_ASK_FTS_DOCSTRING_TOKENS;
use devmap_store::{
    AskFtsOptions, GenerationWriteOpts, ReaderMemory, Store, CURRENT_SCHEMA_VERSION,
    MIN_READER_SCHEMA_VERSION, SCHEMA_READER_FLOORS,
};

fn temp_dir(tag: &str) -> PathBuf {
    testdir::create(&format!("ask-fts-{tag}"))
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
fn v31_to_v32_migration_backfills_ask_fts_and_keeps_the_reader_floor() {
    let dir = temp_dir("migrate");
    let db = dir.join("devmap.sqlite");
    write_sample_store(&db, "evicts stale LLMCache entries after timeout");

    // Simulate a v31 database by dropping ask_fts and stamping user_version = 31.
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(v45_shape::REDUCE_TO_V45).unwrap();
        conn.execute_batch(
            "DROP TABLE IF EXISTS ask_fts;
             DROP TABLE IF EXISTS payload_docstrings;
             UPDATE reader_compat SET min_reader_schema = 30;
             PRAGMA user_version = 31;",
        )
        .unwrap();
    }

    // Re-opening as writer runs migrate_to_v32 and every rung through migrate_to_v49.
    let store = Store::open(&db).unwrap();
    assert_eq!(CURRENT_SCHEMA_VERSION, 49);
    assert!(SCHEMA_READER_FLOORS.contains(&(32, 30)));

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
        "the ladder's end records the floor of the schema it stamps"
    );

    // Querying by camelCase-split docstring terms ("llm", "cache", "timeout")
    // and symbol name terms ("http", "response") must find parseHTTPResponse.
    let page = store
        .ask_fts_candidates(
            &["llm".into(), "timeout".into()],
            &["llm".into(), "timeout".into(), "absentword".into()],
            50,
            AskFtsOptions::default(),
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
                AskFtsOptions::default(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(before.candidates.len(), 1);
    }

    devmap_store::strip::strip_staged_literals(&db).unwrap();

    // After scrubbing: docstring tokens are gone from ask_fts, while symbol
    // names remain searchable.
    let store = Store::open_read_only(&db).unwrap();
    let doc_hits = store
        .ask_fts_candidates(
            &["xylophone".into(), "secret".into(), "audit".into()],
            &["xylophone".into()],
            50,
            AskFtsOptions::default(),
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
            AskFtsOptions::default(),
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
                  WHERE name LIKE 'nodes_fts_%' AND rootpage > 1",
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
        .ask_fts_candidates(
            &["evicts".into()],
            &["evicts".into()],
            10,
            AskFtsOptions::default(),
        )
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
                "UPDATE nodes_fts_data SET block = X'FFFFFFFFFFFFFFFF' WHERE id = 10",
                [],
            )
            .unwrap();
        assert_eq!(changed, 1, "nodes_fts_data structure record exists");
    }

    let reader = Store::open_read_only(&db).unwrap();
    let ask_err = reader
        .ask_fts_candidates(
            &["evicts".into()],
            &["evicts".into()],
            10,
            AskFtsOptions::default(),
        )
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
        .ask_fts_candidates(
            &["evicts".into()],
            &["evicts".into()],
            10,
            AskFtsOptions::default(),
        )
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
    let stored_doc: String = conn
        .query_row(
            "SELECT pd.docstring
               FROM payload_docstrings pd
               JOIN payload_nodes pn
                 ON pn.payload_id = pd.payload_id AND pn.ord_in_file = pd.ord_in_file
              WHERE pn.name LIKE '%HTTP%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let count = stored_doc.split_whitespace().count();
    assert_eq!(
        count, MAX_ASK_FTS_DOCSTRING_TOKENS,
        "docstring tokens must be bounded at MAX_ASK_FTS_DOCSTRING_TOKENS"
    );
}

#[test]
fn ask_fts_names_only_and_kind_filters() {
    let mut ext_a = extract_file(
        "service/cache.py",
        "class CacheManager:\n    pass\n\ndef cache_evict():\n    return 1\n",
    );
    for sym in &mut ext_a.symbols {
        if sym.name == "cache_evict" {
            sym.docstring = Some("docstringOnlyQuantumToken".to_string());
        }
    }
    let ext_b = extract_file(
        "other/worker.py",
        "class CacheWorker:\n    pass\n\ndef cache_sync():\n    return 2\n",
    );
    let extractions = vec![ext_a, ext_b];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);

    let store = Store::open_in_memory().unwrap();
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
        )
        .unwrap();

    // 1. Names-only mode must ignore docstring-only tokens for both matches and probes.
    let doc_only = store
        .ask_fts_candidates(
            &["quantum".into()],
            &["quantum".into(), "cache".into()],
            20,
            AskFtsOptions {
                names_only: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    assert!(doc_only.candidates.is_empty());
    assert!(!doc_only.present_terms.contains("quantum"));
    assert!(doc_only.present_terms.contains("cache"));

    // 2. Unscoped kind filter restricts candidates, total_matches, scoped_symbols, and probes.
    let class_kinds: HashSet<String> = ["Class".to_string()].into_iter().collect();
    let classes = store
        .ask_fts_candidates(
            &["cache".into()],
            &["cache".into(), "evict".into()],
            20,
            AskFtsOptions {
                allowed_kinds: Some(&class_kinds),
                names_only: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(classes.total_matches, 2);
    assert_eq!(classes.scoped_symbols, 2);
    assert!(classes.candidates.iter().all(|c| c.symbol.kind == "Class"));
    assert!(classes.present_terms.contains("cache"));
    assert!(
        !classes.present_terms.contains("evict"),
        "evict only exists on a function, not a class: {:?}",
        classes.present_terms
    );

    // 3. Path-scoped + kind-filtered + names-only.
    let service_paths: HashSet<String> = ["service/cache.py".to_string()].into_iter().collect();
    let scoped = store
        .ask_fts_candidates(
            &["cache".into()],
            &["cache".into(), "worker".into(), "quantum".into()],
            20,
            AskFtsOptions {
                allowed_paths: Some(&service_paths),
                allowed_kinds: Some(&class_kinds),
                names_only: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(scoped.total_matches, 1);
    assert_eq!(scoped.scoped_symbols, 1);
    assert_eq!(scoped.candidates[0].symbol.name, "CacheManager");
    assert!(scoped.present_terms.contains("cache"));
    assert!(!scoped.present_terms.contains("worker"));
    assert!(!scoped.present_terms.contains("quantum"));

    // 4. Lightweight kind stats without loading symbol rows.
    let stats = store
        .generation_kind_stats(None, Some(&class_kinds))
        .unwrap()
        .unwrap();
    assert!(stats.present_kinds.contains("Class"));
    assert!(stats.present_kinds.contains("Function"));
    assert_eq!(stats.scoped_symbols, 2);
    assert_eq!(stats.scoped_kind_files, 2);
}

include!("../../testsupport/scratch.rs");

/// Three definitions of one name in one file tie on score, path and qualified
/// name. The page lists them in source order, every time it is asked: the
/// matches are gathered in a hash map, whose own order differs between calls.
#[test]
fn definitions_that_tie_are_listed_in_source_order_every_time() {
    let text = "import os\n\nif os.name == \"nt\":\n    def acquire_lease(item):\n        return item\n\nelif os.name == \"posix\":\n    def acquire_lease(item):\n        return item\n\nelse:\n    def acquire_lease(item):\n        return item\n";
    let mut extraction = extract_file("src/lease.py", text);
    extraction.source_code = Some(text.to_string());
    let extractions = vec![extraction];
    let dir = temp_dir("ties");
    let store = Store::open(dir.join("devmap.sqlite")).unwrap();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();

    let scope: HashSet<String> = ["src/lease.py".to_string()].into();
    for paths in [Some(&scope), None] {
        let page = |limit: usize| -> Vec<(String, usize)> {
            let terms = devmap_store::ask_fts::tokenize("lease");
            store
                .ask_fts_candidates(
                    &terms,
                    &terms,
                    limit,
                    AskFtsOptions {
                        allowed_paths: paths,
                        need_bm25_stats: true,
                        ..Default::default()
                    },
                )
                .unwrap()
                .expect("the store has a generation")
                .candidates
                .iter()
                .map(|candidate| (candidate.symbol.name.clone(), candidate.symbol.span_start))
                .collect()
        };
        let whole = page(1000);
        let spans: Vec<usize> = whole
            .iter()
            .filter(|(name, _)| name == "acquire_lease")
            .map(|(_, span_start)| *span_start)
            .collect();
        assert_eq!(spans.len(), 3, "scoped: {}", paths.is_some());
        assert!(
            spans.windows(2).all(|pair| pair[0] < pair[1]),
            "not in source order: {spans:?}"
        );
        for _ in 0..40 {
            assert_eq!(page(1000), whole, "scoped: {}", paths.is_some());
        }
        // A page too short for all of them holds the first ones, not any.
        for limit in 1..whole.len() {
            for _ in 0..20 {
                assert_eq!(page(limit), whole[..limit], "scoped: {}", paths.is_some());
            }
        }
    }
}
