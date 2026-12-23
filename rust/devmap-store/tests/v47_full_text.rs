//! Schema v47, fourth part: the full-text indexes hold no copy of the text.
//!
//! What each test states is what a reader of the store could have lost by it:
//! the ranking, the words a page says it found, and the answers of a store
//! that was migrated or edited rather than built.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use devmap_extract::extract_file;
use devmap_extract::model::Extraction;
use devmap_resolve::Resolver;
use devmap_store::ask_fts::{extract_symbol_body_tokens, tokenize, tokenize_for_fts};
use devmap_store::{AskFtsOptions, AskFtsPage, GenerationWriteOpts, Store, CURRENT_SCHEMA_VERSION};
use rusqlite::{params, Connection};

const INDEXES: [&str; 3] = ["nodes_fts", "ask_fts", "ask_body_fts"];

fn temp_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "devmap-v47-full-text-{tag}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// `files` files of thirteen functions each. File `edited` gets bodies that
/// say `replacement` where the others say `original`.
fn sources(files: usize, edited: Option<usize>) -> Vec<Extraction> {
    (0..files)
        .map(|file| {
            let word = if edited == Some(file) {
                "replacement"
            } else {
                "original"
            };
            let mut text = String::new();
            for n in 0..13 {
                let repeats = " retryBudget".repeat(n % 4);
                text.push_str(&format!(
                    "def evictCache{file}Entry{n}(item):\n    note = \"{word} café{repeats} {file}\"\n    return note\n\n"
                ));
            }
            let mut extraction = extract_file(&format!("service/mod{file}.py"), &text);
            extraction.source_code = Some(text);
            for symbol in &mut extraction.symbols {
                if symbol.name.ends_with("Entry3") {
                    symbol.docstring = Some(format!("Quarantine policy for shard {file}"));
                }
            }
            extraction
        })
        .collect()
}

fn save(store: &Store, extractions: &[Extraction]) -> u32 {
    let mut resolver = Resolver::new();
    resolver.index_extractions(extractions);
    let resolution = resolver.resolve_all(extractions).unwrap();
    let analysis = devmap_analyze::analyze(extractions, &resolution);
    store
        .save_generation_with_opts(
            extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
        )
        .unwrap()
}

fn ask(store: &Store, query: &str, paths: Option<&HashSet<String>>) -> AskFtsPage {
    let terms = tokenize(query);
    store
        .ask_fts_candidates(
            &terms,
            &terms,
            // Above every match count here: which of several equal scores
            // makes a page is decided by rowid, and rowids are history.
            1000,
            AskFtsOptions {
                allowed_paths: paths,
                need_bm25_stats: true,
                ..Default::default()
            },
        )
        .unwrap()
        .expect("the store has a generation")
}

/// Everything a page says, in one comparable form. Scores as bits: the claim is
/// the same ranking, not a similar one.
fn said(page: &AskFtsPage) -> String {
    let mut out = format!(
        "{} matches, avg {:x}, present {:?}\n",
        page.total_matches,
        page.avg_doc_len.to_bits(),
        page.present_terms
    );
    for candidate in &page.candidates {
        out.push_str(&format!(
            "{} {:x} {:?}\n",
            candidate.symbol.qualified_name,
            candidate.score.to_bits(),
            candidate.text_terms
        ));
    }
    out
}

fn answers(store: &Store) -> Vec<String> {
    let scope: HashSet<String> = ["service/mod1.py", "service/mod2.py"]
        .map(String::from)
        .into();
    let mut out = Vec::new();
    for query in [
        "retryBudget",
        "quarantine policy retry",
        "evictCache original",
        "café replacement",
    ] {
        out.push(said(&ask(store, query, None)));
        out.push(said(&ask(store, query, Some(&scope))));
    }
    out.push(format!("{:?}", store.search_fts("evictCache2Entry5", 50)));
    out
}

fn count(db: &Path, sql: &str) -> i64 {
    Connection::open(db)
        .unwrap()
        .query_row(sql, [], |row| row.get(0))
        .unwrap()
}

/// Put back the three indexes a v45 store has, text and all, and its stamp.
fn reduce_full_text_to_v45(db: &Path, extractions: &[Extraction]) {
    let mut conn = Connection::open(db).unwrap();
    let tx = conn.transaction().unwrap();
    tx.execute_batch(
        "DROP TABLE nodes_fts; DROP TABLE ask_fts; DROP TABLE ask_body_fts;
         CREATE VIRTUAL TABLE nodes_fts USING fts5(
             name, qualified_name, path, tokenize='unicode61');
         CREATE VIRTUAL TABLE ask_fts USING fts5(
             name, qualified_name, docstring, tokenize='unicode61', detail=column);
         CREATE VIRTUAL TABLE ask_body_fts USING fts5(
             body, tokenize='unicode61', detail=column);
         UPDATE reader_compat SET min_reader_schema = 30;
         PRAGMA user_version = 45;",
    )
    .unwrap();
    for extraction in extractions {
        let payload: i64 = tx
            .query_row(
                "SELECT r.payload_id FROM file_rows r JOIN paths p ON p.id = r.file_id
                  WHERE p.path = ?1 AND r.valid_to IS NULL",
                [&extraction.file_path],
                |row| row.get(0),
            )
            .unwrap();
        for (ord, symbol) in extraction.symbols.iter().enumerate() {
            let rowid = (payload << 24) | ord as i64;
            let body = if symbol.kind == devmap_extract::model::SymbolKind::File {
                String::new()
            } else {
                extract_symbol_body_tokens(
                    extraction.source_code.as_deref().unwrap(),
                    symbol.span.start_byte,
                    symbol.span.end_byte,
                )
            };
            tx.execute(
                "INSERT INTO nodes_fts (rowid, name, qualified_name, path) VALUES (?1, ?2, ?3, ?4)",
                params![
                    rowid,
                    symbol.name,
                    symbol.qualified_name,
                    extraction.file_path
                ],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO ask_fts (rowid, name, qualified_name, docstring) VALUES (?1, ?2, ?3, ?4)",
                params![
                    rowid,
                    tokenize_for_fts(&symbol.name, None),
                    tokenize_for_fts(&symbol.qualified_name, None),
                    tokenize_for_fts(symbol.docstring.as_deref().unwrap_or(""), None)
                ],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO ask_body_fts (rowid, body) VALUES (?1, ?2)",
                params![rowid, body],
            )
            .unwrap();
        }
    }
    tx.commit().unwrap();
}

#[test]
fn the_indexes_keep_no_text_and_a_cold_build_writes_each_as_one_segment() {
    let dir = temp_dir("shape");
    let db = dir.join("devmap.sqlite");
    let extractions = sources(60, None);
    save(&Store::open(&db).unwrap(), &extractions);
    let symbols: i64 = extractions.iter().map(|e| e.symbols.len() as i64).sum();
    for index in INDEXES {
        assert_eq!(
            count(
                &db,
                &format!("SELECT COUNT(*) FROM sqlite_master WHERE name = '{index}_content'")
            ),
            0,
            "{index} must not hold a copy of the text"
        );
        assert_eq!(
            count(&db, &format!("SELECT COUNT(*) FROM {index}")),
            symbols
        );
        // More than one means the write is opening savepoints between rows,
        // each of which writes a segment that then has to be merged.
        assert_eq!(
            count(
                &db,
                &format!("SELECT COUNT(DISTINCT segid) FROM {index}_idx")
            ),
            1,
            "{index}"
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_v45_store_answers_the_same_after_its_text_is_dropped() {
    let dir = temp_dir("migrate");
    let db = dir.join("devmap.sqlite");
    let extractions = sources(12, None);
    let built = {
        let store = Store::open(&db).unwrap();
        save(&store, &extractions);
        answers(&store)
    };
    // Queries that match nothing would agree about anything.
    assert!(built[0].contains("evictCache"), "{}", built[0]);
    assert!(built[1].contains("retry"), "{}", built[1]);

    reduce_full_text_to_v45(&db, &extractions);
    let store = Store::open(&db).unwrap();
    assert_eq!(answers(&store), built);
    assert_eq!(store.search_index_damage_deep().unwrap(), None);
    drop(store);
    assert_eq!(
        count(&db, "PRAGMA user_version"),
        i64::from(CURRENT_SCHEMA_VERSION)
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM sqlite_master
              WHERE name LIKE '%\\_content' ESCAPE '\\' OR name LIKE '%moving%'"
        ),
        0
    );
    let _ = fs::remove_dir_all(&dir);
}

/// `bm25()` divides by a row count and an average length the index keeps. If
/// deleting a row left them alone, every edit would move the scores a little
/// further from a fresh build's.
#[test]
fn a_store_that_deleted_its_way_here_ranks_like_one_built_here() {
    let dir = temp_dir("deleted");
    let edited = sources(12, Some(2));

    let warm_db = dir.join("warm.sqlite");
    let warm = Store::open(&warm_db).unwrap();
    save(&warm, &sources(12, None));
    for file in [5, 9, 2] {
        save(&warm, &sources(12, Some(file)));
    }
    warm.prune_generations_except_latest(1).unwrap();

    let cold = Store::open(dir.join("cold.sqlite")).unwrap();
    save(&cold, &edited);

    assert_eq!(answers(&warm), answers(&cold));
    assert_eq!(warm.search_index_damage_deep().unwrap(), None);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn the_page_names_the_words_found_outside_the_symbols_name() {
    let dir = temp_dir("words");
    let store = Store::open(dir.join("devmap.sqlite")).unwrap();
    save(&store, &sources(4, None));
    let scope: HashSet<String> = ["service/mod1.py".to_string()].into();
    for paths in [None, Some(&scope)] {
        let page = ask(&store, "quarantine original absentword", paths);
        let documented = page
            .candidates
            .iter()
            .find(|c| c.symbol.name == "evictCache1Entry3")
            .expect("the documented symbol matches");
        assert!(documented.text_terms.contains("quarantine"));
        assert!(documented.text_terms.contains("original"));
        assert!(page
            .candidates
            .iter()
            .any(|c| c.text_terms.contains("original") && !c.text_terms.contains("quarantine")));
        assert!(!page.present_terms.contains("absentword"));
    }
    let _ = fs::remove_dir_all(&dir);
}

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
    let store = Store::open(&dir.join("devmap.sqlite")).unwrap();
    save(&store, &extractions);

    let scope: HashSet<String> = ["src/lease.py".to_string()].into();
    for paths in [Some(&scope), None] {
        let page = |limit: usize| -> Vec<(String, usize)> {
            let terms = tokenize("lease");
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
    let _ = fs::remove_dir_all(&dir);
}
