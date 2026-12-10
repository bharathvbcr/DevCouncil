//! Schema v31: `payload_nodes.docstring` persistence, v30 -> v31 migration
//! backfill, v30 read-only reader compatibility, and seed scrubbing.

use devmap_extract::extract_file;
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store, CURRENT_SCHEMA_VERSION, MIN_READER_SCHEMA_VERSION};
use rusqlite::Connection;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

fn tmp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-v31-{label}-{}-{nanos}-{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

const PY_SOURCE: &str = r#"
def compute_freshness(items):
    """   Recomputes stale cache entries on demand.   """
    return len(items)

def blank_doc():
    """   """
    return 0

def no_doc():
    return 1
"#;

fn write_fixture(db: &std::path::Path) {
    let mut ext = extract_file("cache.py", PY_SOURCE);
    for sym in &mut ext.symbols {
        match sym.name.as_str() {
            "compute_freshness" => {
                sym.docstring = Some("   Recomputes stale cache entries on demand.   ".into());
            }
            "blank_doc" => {
                sym.docstring = Some("   \n\t  ".into());
            }
            _ => {
                sym.docstring = None;
            }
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
fn v30_store_migrates_to_v31_backfills_docstrings_and_keeps_v30_reader_floor() {
    let dir = tmp_dir("migrate");
    let db = dir.join("devmap.sqlite");
    write_fixture(&db);

    // Fresh v31 store persists trimmed non-empty docstring and NULL otherwise.
    {
        let store = Store::open_read_only(&db).unwrap();
        let symbols = store.all_symbols().unwrap();
        let freshness = symbols
            .iter()
            .find(|s| s.name == "compute_freshness")
            .expect("compute_freshness symbol");
        assert_eq!(
            freshness.docstring.as_deref(),
            Some("Recomputes stale cache entries on demand.")
        );
        let blank = symbols
            .iter()
            .find(|s| s.name == "blank_doc")
            .expect("blank_doc symbol");
        assert_eq!(blank.docstring, None);
        let none = symbols
            .iter()
            .find(|s| s.name == "no_doc")
            .expect("no_doc symbol");
        assert_eq!(none.docstring, None);
    }

    // Downgrade the file to schema v30 (dropping `payload_nodes.docstring`).
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "ALTER TABLE payload_nodes DROP COLUMN docstring;
             UPDATE reader_compat SET min_reader_schema = 30;
             PRAGMA user_version = 30;",
        )
        .unwrap();
    }

    // Reopening as a writer migrates v30 -> v31 and backfills docstrings.
    {
        let store = Store::open(&db).unwrap();
        let symbols = store.all_symbols().unwrap();
        let freshness = symbols
            .iter()
            .find(|s| s.name == "compute_freshness")
            .expect("compute_freshness after migration");
        assert_eq!(
            freshness.docstring.as_deref(),
            Some("Recomputes stale cache entries on demand."),
            "v30 -> v31 migration must backfill payload_nodes.docstring"
        );
        let blank = symbols
            .iter()
            .find(|s| s.name == "blank_doc")
            .expect("blank_doc after migration");
        assert_eq!(blank.docstring, None);
    }

    // Verify user_version == 31 and reader_compat.min_reader_schema == 30 so
    // v30 read-only embedders remain admitted.
    {
        let conn = Connection::open(&db).unwrap();
        let user_version: i32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        let floor: i32 = conn
            .query_row("SELECT min_reader_schema FROM reader_compat", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(user_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(CURRENT_SCHEMA_VERSION, 31);
        assert_eq!(floor, MIN_READER_SCHEMA_VERSION);
        assert_eq!(MIN_READER_SCHEMA_VERSION, 30);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn seed_scrub_clears_payload_nodes_docstrings() {
    let dir = tmp_dir("seed-scrub");
    let db = dir.join("staged.sqlite");
    write_fixture(&db);

    // Confirm docstring is present before scrubbing.
    {
        let conn = Connection::open(&db).unwrap();
        let non_null: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM payload_nodes WHERE docstring IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(non_null, 1);
    }

    devmap_store::seed::strip_staged_literals(&db).unwrap();

    // Confirm payload_nodes.docstring is cleared after scrubbing.
    {
        let conn = Connection::open(&db).unwrap();
        let non_null: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM payload_nodes WHERE docstring IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            non_null, 0,
            "seed scrubbing must clear payload_nodes.docstring"
        );
    }

    // And Store::all_symbols reports no docstrings on the scrubbed store.
    let reopened = Store::open_read_only(&db).unwrap();
    let symbols = reopened.all_symbols().unwrap();
    assert!(
        symbols.iter().all(|s| s.docstring.is_none()),
        "scrubbed seed store must retain no symbol docstrings"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
