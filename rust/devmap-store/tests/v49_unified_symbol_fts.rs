//! Schema 49 integration tests: unified contentless `detail=column` `nodes_fts`
//! and sparse `payload_docstrings` (`WITHOUT ROWID`), with `ask_body_fts`
//! untouched.

use devmap_extract::extract_file;
use devmap_extract::model::{Extraction, SymbolKind};
use devmap_resolve::Resolver;
use devmap_store::schema::{
    CURRENT_SCHEMA_VERSION, MIN_READER_SCHEMA_VERSION, SCHEMA_READER_FLOORS,
};
use devmap_store::{AskFtsOptions, GenerationWriteOpts, Store};
use rusqlite::Connection;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-v49-unified-fts-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

type FileSpec<'a> = (&'a str, &'a str, Option<(&'a str, &'a str)>);

fn build_store(db: &Path, files: &[FileSpec<'_>]) -> Store {
    let mut extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, src, doc)| {
            let mut ext = extract_file(path, src);
            if let Some((sym_name, docstring)) = doc {
                if let Some(sym) = ext.symbols.iter_mut().find(|s| s.name == *sym_name) {
                    sym.docstring = Some((*docstring).to_string());
                }
            }
            ext
        })
        .collect();
    // Ensure deterministic order.
    extractions.sort_by(|a, b| a.file_path.cmp(&b.file_path));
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
    store
}

#[test]
fn pre_fix_quoting_fails_under_detail_column_and_v49_queries_succeed() {
    let dir = temp_dir("detail-column-parity");
    let db = dir.join("devmap.sqlite");
    let store = build_store(
        &db,
        &[
            (
                "src/auth/mod.rs",
                "pub fn foo_bar() -> i32 { 1 }\n\
                 pub fn verify_token(token: &str) -> bool { !token.is_empty() }\n",
                Some((
                    "verify_token",
                    "Validates oauth bearer credentials and refreshes session",
                )),
            ),
            (
                "src/web-client/config.ts",
                "export class Config {\n  loadSettings(): void {}\n}\n",
                None,
            ),
        ],
    );

    // 1. Pre-fix `fts_match_query` emitted multi-token quoted phrases such as
    //    `"foo_bar"*` and `"src/auth/mod.rs"*`. Prove that SQLite rejects those
    //    under Schema 49's `detail=column` `nodes_fts` index.
    {
        let conn = Connection::open(&db).unwrap();
        for pre_fix_query in [
            "\"foo_bar\"*",
            "\"src/auth/mod.rs\"*",
            "\"web-client/config.ts\"*",
        ] {
            let err = conn
                .query_row(
                    "SELECT COUNT(*) FROM nodes_fts WHERE nodes_fts MATCH ?1",
                    [pre_fix_query],
                    |row| row.get::<_, i64>(0),
                )
                .expect_err("pre-fix quoted phrase must fail under detail=column");
            let msg = err.to_string();
            assert!(
                msg.contains("phrase queries are not supported"),
                "expected detail=column phrase error for {pre_fix_query}, got: {msg}"
            );
        }
    }

    // 2. Post-fix `search_symbols`, `count_search_symbols`, `search_page`,
    //    `search_fts`, and `find_symbol_definitions_matching` succeed on `_`,
    //    `/`, `.`, `-`, and `::` identifiers.
    let underscore_hits = store.search_symbols("foo_bar", 10).unwrap();
    assert!(
        underscore_hits.iter().any(|s| s.name == "foo_bar"),
        "search_symbols(foo_bar): {underscore_hits:?}"
    );
    assert!(store.count_search_symbols("foo_bar").unwrap() >= 1);

    let path_hits = store.search_symbols("src/auth/mod.rs", 10).unwrap();
    assert!(
        path_hits.iter().any(|s| s.path == "src/auth/mod.rs"),
        "search_symbols(src/auth/mod.rs): {path_hits:?}"
    );

    let hyphen_path_hits = store.search_symbols("web-client/config.ts", 10).unwrap();
    assert!(
        hyphen_path_hits
            .iter()
            .any(|s| s.path == "src/web-client/config.ts"),
        "search_symbols(web-client/config.ts): {hyphen_path_hits:?}"
    );

    let colon_hits = store.search_symbols("auth::verify_token", 10).unwrap();
    assert!(
        colon_hits.iter().any(|s| s.name == "verify_token"),
        "search_symbols(auth::verify_token): {colon_hits:?}"
    );

    let page = store
        .search_page("foo_bar", 10)
        .unwrap()
        .expect("generation exists");
    assert!(page.total >= 1);
    assert!(page.rows.iter().any(|s| s.name == "foo_bar"));

    let fts_hits = store.search_fts("src/auth/mod.rs", 10).unwrap();
    assert!(fts_hits.iter().any(|(_, _, p)| p == "src/auth/mod.rs"));

    let defs = store
        .find_symbol_definitions_matching("foo_bar", "foo_bar")
        .unwrap();
    assert!(
        defs.iter().any(|d| d.name == "foo_bar"),
        "find_symbol_definitions_matching(foo_bar): {defs:?}"
    );

    // 3. `search_symbols` filters to `{name qualified_name path}` and does NOT
    //    match docstring-only terms.
    assert!(
        store.search_symbols("oauth", 10).unwrap().is_empty(),
        "search_symbols must not match docstring-only tokens"
    );

    // 4. `ask_fts_candidates` finds docstring terms when `names_only=false`,
    //    omits them when `names_only=true`, and never matches path-only terms.
    let ask_doc = store
        .ask_fts_candidates(
            &["oauth".into(), "bearer".into()],
            &["oauth".into()],
            10,
            AskFtsOptions::default(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(ask_doc.candidates.len(), 1);
    assert_eq!(ask_doc.candidates[0].symbol.name, "verify_token");

    let ask_names_only = store
        .ask_fts_candidates(
            &["oauth".into(), "bearer".into()],
            &["oauth".into()],
            10,
            AskFtsOptions {
                names_only: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    assert!(
        ask_names_only.candidates.is_empty(),
        "names_only ask must ignore docstring terms"
    );

    // Verify path-only token exclusion: insert a symbol whose path contains
    // `pathonlydir` while its `name` and `qualified_name` do not.
    let path_only_dir = temp_dir("path-only-filter");
    let path_only_db = path_only_dir.join("devmap.sqlite");
    {
        let mut ext = extract_file("pathonlydir/alpha.rs", "pub fn alpha() -> i32 { 1 }\n");
        for sym in &mut ext.symbols {
            sym.qualified_name = sym.name.clone();
        }
        let mut resolver = Resolver::new();
        resolver.index_extractions(&[ext.clone()]);
        let resolution = resolver.resolve_all(&[ext.clone()]).unwrap();
        let analysis = devmap_analyze::analyze(&[ext.clone()], &resolution);
        let s = Store::open(&path_only_db).unwrap();
        s.save_generation_with_opts(
            &[ext],
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
        )
        .unwrap();
        assert!(
            !s.search_symbols("pathonlydir", 10).unwrap().is_empty(),
            "search_symbols must match path column"
        );
        let ask_path_only = s
            .ask_fts_candidates(
                &["pathonlydir".into()],
                &["pathonlydir".into()],
                10,
                AskFtsOptions::default(),
            )
            .unwrap()
            .unwrap();
        assert!(
            ask_path_only.candidates.is_empty(),
            "ask_fts_candidates must not match path-only tokens"
        );
    }
    let _ = std::fs::remove_dir_all(&path_only_dir);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn single_character_symbol_names_remain_searchable_under_v49() {
    let dir = temp_dir("single-char");
    let db = dir.join("devmap.sqlite");
    let store = build_store(
        &db,
        &[(
            "src/math.rs",
            "pub fn f(x: i32) -> i32 { x + 1 }\n\
             pub struct T { pub v: i32 }\n",
            None,
        )],
    );

    let f_hits = store.search_symbols("f", 20).unwrap();
    assert!(
        f_hits.iter().any(|s| s.name == "f"),
        "1-char function `f` must be searchable: {f_hits:?}"
    );
    let t_hits = store.search_symbols("T", 20).unwrap();
    assert!(
        t_hits.iter().any(|s| s.name == "T"),
        "1-char struct `T` must be searchable: {t_hits:?}"
    );
    let defs = store.find_symbol_definitions_matching("f", "f").unwrap();
    assert!(defs.iter().any(|d| d.name == "f"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sparse_payload_docstrings_contentless_nodes_fts_and_v48_migration() {
    let dir = temp_dir("sparse-and-migrate");
    let db = dir.join("devmap.sqlite");
    assert_eq!(CURRENT_SCHEMA_VERSION, 49);
    assert_eq!(MIN_READER_SCHEMA_VERSION, 49);
    assert_eq!(SCHEMA_READER_FLOORS.last(), Some(&(49, 49)));

    {
        let store = build_store(
            &db,
            &[
                (
                    "src/cache.py",
                    "def evict_entry(key):\n    return key\n\n\
                     def parseHTTPResponse(raw):\n    return raw\n",
                    Some(("parseHTTPResponse", "Parses streaming HTTPResponse frames")),
                ),
                (
                    "src/plain.py",
                    "def undocumented_one():\n    return 1\n\n\
                     def undocumented_two():\n    return 2\n",
                    None,
                ),
            ],
        );

        // Verify Schema 49 catalog invariants:
        // - `ask_fts` does not exist
        // - `nodes_fts_content` does not exist (content='')
        // - `ask_body_fts_content` still exists (ask_body_fts untouched)
        // - `payload_docstrings` holds ONLY the 1 non-empty docstring
        let conn = Connection::open(&db).unwrap();
        let exists = |name: &str| -> i64 {
            conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = ?1",
                [name],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(exists("ask_fts"), 0, "ask_fts must be dropped in Schema 49");
        assert_eq!(
            exists("nodes_fts_content"),
            0,
            "nodes_fts must be contentless (no nodes_fts_content shadow table)"
        );
        assert_eq!(
            exists("ask_body_fts_content"),
            1,
            "ask_body_fts must remain completely untouched"
        );
        let doc_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM payload_docstrings", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            doc_rows, 1,
            "payload_docstrings must be sparse (only non-empty docstrings)"
        );

        // Fast-tier readiness and deep integrity check pass on fresh v49 store.
        assert!(store.search_index_unreadable().unwrap().is_none());

        // Scoped and unscoped `ask_fts_candidates` both find camelCase + docstring.
        let scope: HashSet<String> = ["src/cache.py".to_string()].into();
        for paths in [Some(&scope), None] {
            let page = store
                .ask_fts_candidates(
                    &["streaming".into(), "frames".into()],
                    &["streaming".into()],
                    10,
                    AskFtsOptions {
                        allowed_paths: paths,
                        ..Default::default()
                    },
                )
                .unwrap()
                .unwrap();
            assert_eq!(page.candidates.len(), 1);
            assert_eq!(page.candidates[0].symbol.name, "parseHTTPResponse");
            assert_eq!(
                page.candidates[0].symbol.kind,
                SymbolKind::Function.as_str()
            );
        }
    }

    // Reduce to v48 shape (separate `nodes_fts` + `ask_fts`, no `payload_docstrings`)
    // and verify v48 -> v49 migration preserves docstrings and passes repair & strip.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "DROP TABLE IF EXISTS nodes_fts;
             CREATE VIRTUAL TABLE nodes_fts USING fts5(name, qualified_name, path, tokenize='unicode61');
             INSERT INTO nodes_fts (rowid, name, qualified_name, path)
             SELECT (n.payload_id << 24) | n.ord_in_file, n.name, n.qualified_name, p.path
               FROM payload_nodes n
               JOIN file_payloads f ON f.payload_id = n.payload_id
               JOIN paths p ON p.id = f.file_id;
             CREATE VIRTUAL TABLE ask_fts USING fts5(
                 name, qualified_name, docstring, tokenize='unicode61', detail=column
             );
             INSERT INTO ask_fts (rowid, name, qualified_name, docstring)
             SELECT (n.payload_id << 24) | n.ord_in_file,
                    n.name,
                    n.qualified_name,
                    COALESCE(pd.docstring, '')
               FROM payload_nodes n
               LEFT JOIN payload_docstrings pd
                 ON pd.payload_id = n.payload_id AND pd.ord_in_file = n.ord_in_file;
             DROP TABLE payload_docstrings;
             UPDATE reader_compat SET min_reader_schema = 48;
             PRAGMA user_version = 48;",
        )
        .unwrap();
    }

    let migrated = Store::open(&db).unwrap();
    assert!(migrated.search_index_unreadable().unwrap().is_none());
    let hits = migrated
        .ask_fts_candidates(
            &["streaming".into(), "frames".into()],
            &["streaming".into()],
            10,
            AskFtsOptions::default(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(hits.candidates.len(), 1);
    assert_eq!(hits.candidates[0].symbol.name, "parseHTTPResponse");

    // `repair_fts` rebuilds contentless `nodes_fts` from relational tables +
    // `payload_docstrings` without calling FTS5 `VALUES('rebuild')`.
    migrated.repair_fts().unwrap();
    assert!(migrated.search_index_unreadable().unwrap().is_none());
    assert!(migrated
        .search_symbols("evict_entry", 10)
        .unwrap()
        .iter()
        .any(|s| s.name == "evict_entry"));
    let post_repair_doc = migrated
        .ask_fts_candidates(
            &["streaming".into()],
            &["streaming".into()],
            10,
            AskFtsOptions::default(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(post_repair_doc.candidates.len(), 1);
    drop(migrated);

    // `strip_staged_literals` empties `payload_docstrings` and rebuilds `nodes_fts`
    // cleanly so docstrings are gone while symbol names stay searchable.
    devmap_store::strip::strip_staged_literals(&db).unwrap();
    let stripped = Store::open_read_only(&db).unwrap();
    assert!(stripped.search_index_unreadable().unwrap().is_none());
    assert!(stripped
        .ask_fts_candidates(
            &["streaming".into()],
            &["streaming".into()],
            10,
            AskFtsOptions::default(),
        )
        .unwrap()
        .unwrap()
        .candidates
        .is_empty());
    assert!(stripped
        .search_symbols("evict_entry", 10)
        .unwrap()
        .iter()
        .any(|s| s.name == "evict_entry"));

    let _ = std::fs::remove_dir_all(&dir);
}
