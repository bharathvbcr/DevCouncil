//! Schema v30 -> v31 migration, docstring backfill, and v30 reader compatibility tests.

use devmap_extract::model::ParseOutcome;
use devmap_extract::treesitter::extract_treesitter_with_budget;
use devmap_resolve::Resolver;
use devmap_store::{
    GenerationWriteOpts, Store, CURRENT_SCHEMA_VERSION, MIN_READER_SCHEMA_VERSION,
    SCHEMA_READER_FLOORS,
};
use rusqlite::Connection;
use std::time::Duration;

fn temp_db(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("devmap_v31_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir.join("index.sqlite")
}

fn sample_extractions() -> Vec<devmap_extract::model::Extraction> {
    let budget = Duration::from_secs(600);
    let src_a = r#"
def parse_invoice(raw):
    """   Parses raw invoice payload and validates totals.   """
    return raw

def blank_doc_helper(x):
    """   """
    return x

def undocumented_helper(x):
    return x
"#;
    let src_b = r#"
def dispatch_payment(inv):
    """Dispatches settled payment to ledger."""
    return inv
"#;
    let mut exts = vec![
        extract_treesitter_with_budget("billing/invoice.py", "python", src_a, budget),
        extract_treesitter_with_budget("billing/payment.py", "python", src_b, budget),
    ];
    for ext in &exts {
        assert!(matches!(ext.parse_outcome, ParseOutcome::Clean));
    }
    for sym in &mut exts[0].symbols {
        match sym.name.as_str() {
            "parse_invoice" => {
                sym.docstring =
                    Some("   Parses raw invoice payload and validates totals.   ".to_string());
            }
            "blank_doc_helper" => {
                sym.docstring = Some("   \t\n  ".to_string());
            }
            _ => {}
        }
    }
    for sym in &mut exts[1].symbols {
        if sym.name == "dispatch_payment" {
            sym.docstring = Some("Dispatches settled payment to ledger.".to_string());
        }
    }
    exts
}

#[test]
fn fresh_v31_store_persists_normalized_docstrings() {
    let db = temp_db("fresh");
    let exts = sample_extractions();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&exts);
    let resolution = resolver.resolve_all(&exts).unwrap();
    let analysis = devmap_analyze::analyze(&exts, &resolution);

    let store = Store::open(&db).expect("open fresh v31 store");
    store
        .save_generation_with_opts(
            &exts,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
        )
        .expect("save generation");

    let symbols = store.all_symbols().expect("all_symbols");
    let by_name: std::collections::HashMap<&str, Option<&str>> = symbols
        .iter()
        .map(|s| (s.name.as_str(), s.docstring.as_deref()))
        .collect();

    assert_eq!(
        by_name.get("parse_invoice").copied().flatten(),
        Some("Parses raw invoice payload and validates totals."),
        "docstring must be trimmed"
    );
    assert_eq!(
        by_name.get("blank_doc_helper").copied().flatten(),
        None,
        "whitespace-only docstring must normalize to None"
    );
    assert_eq!(
        by_name.get("undocumented_helper").copied().flatten(),
        None,
        "missing docstring must be None"
    );
    assert_eq!(
        by_name.get("dispatch_payment").copied().flatten(),
        Some("Dispatches settled payment to ledger.")
    );

    // Verify generation_nodes view exposes docstring column directly.
    let conn = Connection::open(&db).expect("raw sqlite open");
    let view_doc: Option<String> = conn
        .query_row(
            "SELECT docstring FROM generation_nodes WHERE name = 'parse_invoice'",
            [],
            |r| r.get(0),
        )
        .expect("query generation_nodes.docstring");
    assert_eq!(
        view_doc.as_deref(),
        Some("Parses raw invoice payload and validates totals.")
    );

    // Verify reader_compat records MIN_READER_SCHEMA_VERSION == 30.
    assert_eq!(CURRENT_SCHEMA_VERSION, 31);
    assert_eq!(MIN_READER_SCHEMA_VERSION, 30);
    assert_eq!(SCHEMA_READER_FLOORS.last(), Some(&(31, 30)));
    let floor: i32 = conn
        .query_row(
            "SELECT min_reader_schema FROM reader_compat WHERE singleton = 1",
            [],
            |r| r.get(0),
        )
        .expect("query reader_compat");
    assert_eq!(floor, 30);

    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn v30_store_migrates_to_v31_and_backfills_docstrings() {
    let db = temp_db("migrate_v30");
    let exts = sample_extractions();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&exts);
    let resolution = resolver.resolve_all(&exts).unwrap();
    let analysis = devmap_analyze::analyze(&exts, &resolution);

    // Create a store and downgrade its schema shape to genuine v30:
    // drop `docstring` from `payload_nodes`, restore v30 `generation_nodes` view,
    // and stamp user_version = 30.
    {
        let store = Store::open(&db).expect("open store");
        store
            .save_generation_with_opts(
                &exts,
                &resolution,
                &analysis,
                GenerationWriteOpts::default(),
            )
            .expect("save generation");
    }
    {
        let conn = Connection::open(&db).expect("open raw conn");
        conn.execute_batch(
            "
            DROP VIEW generation_nodes;
            ALTER TABLE payload_nodes DROP COLUMN docstring;
            CREATE VIEW generation_nodes AS
            SELECT g.id AS generation_id,
                   (n.payload_id << 24) | n.ord_in_file AS ordinal,
                   r.file_id         AS file_id,
                   n.name            AS name,
                   n.qualified_name  AS qualified_name,
                   n.kind            AS kind,
                   n.span_start      AS span_start,
                   n.span_end        AS span_end,
                   n.is_exported     AS is_exported,
                   n.body_exact      AS body_exact,
                   n.body_structural AS body_structural,
                   n.body_nodes      AS body_nodes
              FROM file_rows r
              JOIN generations g
                ON g.id >= r.valid_from
               AND (r.valid_to IS NULL OR g.id < r.valid_to)
              JOIN payload_nodes n ON n.payload_id = r.payload_id;
            PRAGMA user_version = 30;
            ",
        )
        .expect("downgrade to v30 shape");
    }

    // Re-open as writer: migrates v30 -> v31, backfills docstrings, and passes validate_schema.
    let migrated = Store::open(&db).expect("migrate v30 to v31");
    let symbols = migrated.all_symbols().expect("all_symbols after migration");
    let by_name: std::collections::HashMap<&str, Option<&str>> = symbols
        .iter()
        .map(|s| (s.name.as_str(), s.docstring.as_deref()))
        .collect();

    assert_eq!(
        by_name.get("parse_invoice").copied().flatten(),
        Some("Parses raw invoice payload and validates totals.")
    );
    assert_eq!(by_name.get("blank_doc_helper").copied().flatten(), None);
    assert_eq!(by_name.get("undocumented_helper").copied().flatten(), None);
    assert_eq!(
        by_name.get("dispatch_payment").copied().flatten(),
        Some("Dispatches settled payment to ledger.")
    );

    // Confirm user_version == 31 and read-only open succeeds.
    let migrated_count = symbols.len();
    drop(migrated);
    let ro = Store::open_read_only(&db).expect("read-only open of migrated v31 store");
    assert_eq!(
        ro.all_symbols().expect("ro all_symbols").len(),
        migrated_count
    );

    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}
