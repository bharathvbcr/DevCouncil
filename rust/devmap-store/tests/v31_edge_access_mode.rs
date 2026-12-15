//! Schema v31 (`edge_rows.access_mode`) persistence, v30 reader compatibility,
//! `generation_edges` / `GenerationEdges` round-trip, and `delta.sqlite` legacy
//! fallback tests.

#[allow(dead_code)]
#[path = "support/v27_shape.rs"]
mod v27_shape;

use devmap_analyze::analyze;
use devmap_extract::cache::EXTRACTION_SCHEMA_VERSION;
use devmap_extract::extract_file;
use devmap_extract::model::{
    AccessMode as ExtractAccessMode, Confidence, EdgeKind, ExtractedReference, ReferenceKind, Span,
};
use devmap_resolve::model::AccessMode;
use devmap_resolve::{ResolutionResult, ResolvedEdge, Resolver};
use devmap_store::{
    AccessModeCounts, DeltaEdgeRecord, DeltaStore, GenerationWriteOpts, Store,
    CURRENT_SCHEMA_VERSION, MIN_READER_SCHEMA_VERSION,
};
use rusqlite::{Connection, OpenFlags};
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
            "devmap-v31-access-mode-{}-{stamp}-{}",
            std::process::id(),
            NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn db(&self) -> PathBuf {
        self.0.join("devmap.sqlite")
    }

    fn delta_db(&self) -> PathBuf {
        self.0.join("delta.sqlite")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn ref_edge(source_symbol: &str, access_mode: Option<AccessMode>) -> ResolvedEdge {
    ResolvedEdge {
        source_file: "src/worker.py".into(),
        target_file: "src/state.py".into(),
        source_symbol: source_symbol.into(),
        target_symbol: "src/state.py::COUNTER".into(),
        edge_kind: EdgeKind::References,
        confidence: Confidence::DETERMINISTIC,
        resolution: None,
        details: None,
        evidence: None,
        access_mode,
    }
}

fn save_with_access_modes(store: &Store) -> u32 {
    let state_ext = extract_file("src/state.py", "COUNTER = 0\n");
    let worker_ext = extract_file(
        "src/worker.py",
        "def reader():\n    return 1\n\ndef writer():\n    return 2\n\ndef updater():\n    return 3\n\ndef untagged():\n    return 4\n",
    );
    let extractions = vec![state_ext, worker_ext];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let mut resolution: ResolutionResult = resolver.resolve_all(&extractions).unwrap();

    resolution
        .edges
        .push(ref_edge("src/worker.py::reader", Some(AccessMode::Read)));
    resolution
        .edges
        .push(ref_edge("src/worker.py::writer", Some(AccessMode::Write)));
    resolution.edges.push(ref_edge(
        "src/worker.py::updater",
        Some(AccessMode::ReadWrite),
    ));
    // Explicitly unrecorded (`access_mode: None`), which must NEVER be backfilled as `read`.
    resolution
        .edges
        .push(ref_edge("src/worker.py::untagged", None));

    let analysis = analyze(&extractions, &resolution);
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
        )
        .unwrap()
}

#[test]
fn resolved_edge_access_modes_persist_and_preserve_unrecorded() {
    let temp = Scratch::new();
    let store = Store::open(temp.db()).unwrap();
    let gen_id = save_with_access_modes(&store);

    // 1. Raw SQLite verification on edge_rows and generation_edges.
    let conn = Connection::open(temp.db()).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT source_symbol, access_mode
               FROM generation_edges
              WHERE generation_id = ?1
                AND target_symbol = 'src/state.py::COUNTER'
              ORDER BY source_symbol",
        )
        .unwrap();
    let rows: Vec<(String, Option<String>)> = stmt
        .query_map([gen_id], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        rows,
        vec![
            ("src/state.py".to_string(), None),
            (
                "src/worker.py::reader".to_string(),
                Some("read".to_string())
            ),
            ("src/worker.py::untagged".to_string(), None),
            (
                "src/worker.py::updater".to_string(),
                Some("read_write".to_string())
            ),
            (
                "src/worker.py::writer".to_string(),
                Some("write".to_string())
            ),
        ]
    );

    // 2. Store query methods distinguish read/write/read_write/unrecorded (None).
    let reads = store
        .edges_for_symbol_by_access_mode("src/state.py::COUNTER", Some(Some("read")), 0.0)
        .unwrap();
    assert_eq!(reads.len(), 1);
    assert_eq!(reads[0].source_symbol, "src/worker.py::reader");
    assert_eq!(reads[0].access_mode.as_deref(), Some("read"));

    let writes = store
        .edges_for_symbol_by_access_mode("src/state.py::COUNTER", Some(Some("write")), 0.0)
        .unwrap();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].source_symbol, "src/worker.py::writer");
    assert_eq!(writes[0].access_mode.as_deref(), Some("write"));

    let read_writes = store
        .edges_for_symbol_by_access_mode("src/state.py::COUNTER", Some(Some("read_write")), 0.0)
        .unwrap();
    assert_eq!(read_writes.len(), 1);
    assert_eq!(read_writes[0].source_symbol, "src/worker.py::updater");
    assert_eq!(read_writes[0].access_mode.as_deref(), Some("read_write"));

    let unrecorded = store
        .edges_for_symbol_by_access_mode("src/state.py::COUNTER", Some(None), 0.0)
        .unwrap();
    assert_eq!(unrecorded.len(), 2);
    assert!(unrecorded
        .iter()
        .any(|e| e.source_symbol == "src/worker.py::untagged" && e.access_mode.is_none()));
    assert!(unrecorded
        .iter()
        .any(|e| e.source_symbol == "src/state.py" && e.access_mode.is_none()));

    let counts = store
        .access_mode_counts_for_symbol("src/state.py::COUNTER", 0.0)
        .unwrap();
    assert_eq!(
        counts,
        AccessModeCounts {
            read: 1,
            write: 1,
            read_write: 1,
            unrecorded: 2,
        }
    );

    // 3. GenerationEdges in-memory edge index preserves access_mode and None.
    let index = store.generation_edges().unwrap().unwrap();
    let indexed_modes: Vec<(String, Option<String>)> = (0..u32::try_from(index.len()).unwrap())
        .map(|i| index.stored_edge(i))
        .filter(|e| e.target_symbol == "src/state.py::COUNTER")
        .map(|e| (e.source_symbol, e.access_mode))
        .collect();
    assert!(indexed_modes.contains(&("src/worker.py::reader".into(), Some("read".into()))));
    assert!(indexed_modes.contains(&("src/worker.py::writer".into(), Some("write".into()))));
    assert!(indexed_modes.contains(&("src/worker.py::updater".into(), Some("read_write".into()))));
    assert!(indexed_modes.contains(&("src/worker.py::untagged".into(), None)));
}

#[test]
fn v30_reader_admits_v31_store_and_reads_edges_with_all_access_modes() {
    let temp = Scratch::new();
    let store = Store::open(temp.db()).unwrap();
    let gen_id = save_with_access_modes(&store);
    drop(store);

    // Simulate a v30 reader checking admission against reader_compat and running
    // the exact v30 10-column projection on generation_edges.
    const V30_READER_SCHEMA: i32 = 30;
    let ro = Connection::open_with_flags(
        temp.db(),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .unwrap();

    let user_version: i32 = ro
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(user_version, CURRENT_SCHEMA_VERSION);
    assert_eq!(CURRENT_SCHEMA_VERSION, 40);

    let min_reader_schema: i32 = ro
        .query_row(
            "SELECT min_reader_schema FROM reader_compat WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(min_reader_schema, MIN_READER_SCHEMA_VERSION);
    assert_eq!(min_reader_schema, V30_READER_SCHEMA);
    assert!(
        V30_READER_SCHEMA >= min_reader_schema,
        "a v30 reader must be admitted by a v31 store's reader_compat floor"
    );

    // Run the v30 10-column SELECT against generation_edges (ignoring the new 11th column).
    let mut stmt = ro
        .prepare(
            "SELECT e.ordinal, sp.path, tp.path, e.source_symbol, e.target_symbol,
                    e.edge_kind, e.confidence, e.resolution, e.candidate_total
               FROM generation_edges e
               JOIN paths sp ON sp.id = e.source_file_id
               JOIN paths tp ON tp.id = e.target_file_id
              WHERE e.generation_id = ?1
                AND e.target_symbol = 'src/state.py::COUNTER'
              ORDER BY e.source_symbol",
        )
        .unwrap();
    let v30_rows: Vec<String> = stmt
        .query_map([gen_id], |row| row.get::<_, String>(3))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        v30_rows,
        vec![
            "src/state.py",
            "src/worker.py::reader",
            "src/worker.py::untagged",
            "src/worker.py::updater",
            "src/worker.py::writer",
        ],
        "v30 reader must read all edges (read, write, read_write, NULL) cleanly"
    );
}

#[test]
fn v30_to_v31_migration_preserves_existing_edges_as_unrecorded() {
    let temp = Scratch::new();
    let store = Store::open(temp.db()).unwrap();
    let _gen_id = save_with_access_modes(&store);
    drop(store);

    // Reduce the store back to v39 shape (no access_mode column, 10-column view).
    {
        let conn = Connection::open(temp.db()).unwrap();
        conn.execute_batch(v27_shape::REDUCE_V40_TO_V39).unwrap();
        conn.execute("PRAGMA user_version = 39", []).unwrap();
    }

    // Re-open with the v40 writer to trigger the v39 -> v40 migration rung.
    let migrated = Store::open(temp.db()).unwrap();
    let counts = migrated
        .access_mode_counts_for_symbol("src/state.py::COUNTER", 0.0)
        .unwrap();
    assert_eq!(
        counts,
        AccessModeCounts {
            read: 0,
            write: 0,
            read_write: 0,
            unrecorded: 5,
        },
        "pre-v31 edges migrated to v31 must stay NULL (unrecorded), never backfilled as read"
    );
}

#[test]
fn delta_store_reads_legacy_schema_as_unrecorded_and_upgrades_on_write_open() {
    let temp = Scratch::new();
    let delta_path = temp.delta_db();

    // Hand-build a pre-v31 delta.sqlite lacking `delta_edges.access_mode`.
    {
        let conn = Connection::open(&delta_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE delta_files (
                 path            TEXT PRIMARY KEY,
                 content_hash    TEXT NOT NULL,
                 tombstoned      INTEGER NOT NULL CHECK (tombstoned IN (0, 1)),
                 extraction_json TEXT,
                 updated_at_ms   INTEGER NOT NULL
             );
             CREATE TABLE delta_symbols (
                 path           TEXT NOT NULL,
                 qualified_name TEXT NOT NULL,
                 name           TEXT NOT NULL,
                 kind           TEXT NOT NULL,
                 span_start     INTEGER NOT NULL,
                 span_end       INTEGER NOT NULL,
                 is_exported    INTEGER NOT NULL CHECK (is_exported IN (0, 1)),
                 content_hash   INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY (path, qualified_name),
                 FOREIGN KEY (path) REFERENCES delta_files(path) ON DELETE CASCADE
             );
             CREATE TABLE delta_edges (
                 id            INTEGER PRIMARY KEY AUTOINCREMENT,
                 path          TEXT NOT NULL,
                 source_symbol TEXT NOT NULL,
                 target_symbol TEXT NOT NULL,
                 edge_kind     TEXT NOT NULL,
                 confidence    INTEGER NOT NULL CHECK (confidence BETWEEN 0 AND 100),
                 FOREIGN KEY (path) REFERENCES delta_files(path) ON DELETE CASCADE
             );
             CREATE TABLE delta_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO delta_meta (key, value) VALUES ('extraction_schema_version', ?1)",
            [EXTRACTION_SCHEMA_VERSION],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO delta_files (path, content_hash, tombstoned, extraction_json, updated_at_ms)
             VALUES ('src/worker.py', 'hash1', 0, NULL, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO delta_edges (path, source_symbol, target_symbol, edge_kind, confidence)
             VALUES ('src/worker.py', 'src/worker.py::legacy', 'src/state.py::COUNTER', 'references', 100)",
            [],
        )
        .unwrap();
    }

    // 1. Read-only open on legacy delta.sqlite must succeed and yield access_mode: None.
    let ro = DeltaStore::open_read_only(&delta_path)
        .unwrap()
        .expect("legacy delta.sqlite must open read-only");
    let snap = ro.load_snapshot().unwrap();
    assert_eq!(snap.edges.len(), 1);
    assert_eq!(snap.edges[0].source_symbol, "src/worker.py::legacy");
    assert_eq!(snap.edges[0].access_mode, None);
    drop(ro);

    // 2. Write open adds nullable access_mode column and persists explicit modes + None.
    let rw = DeltaStore::open(&delta_path).unwrap();
    let ext = extract_file("src/worker.py", "def w():\n    return 1\n");
    rw.upsert_extracted_file(
        "src/worker.py",
        "hash2",
        &ext,
        &[
            DeltaEdgeRecord {
                path: "src/worker.py".into(),
                source_symbol: "src/worker.py::w".into(),
                target_symbol: "src/state.py::COUNTER".into(),
                edge_kind: "references".into(),
                confidence: 100,
                access_mode: Some("write".into()),
            },
            DeltaEdgeRecord {
                path: "src/worker.py".into(),
                source_symbol: "src/worker.py::u".into(),
                target_symbol: "src/state.py::COUNTER".into(),
                edge_kind: "references".into(),
                confidence: 100,
                access_mode: None,
            },
        ],
        2,
    )
    .unwrap();
    let updated = rw.load_snapshot().unwrap();
    assert_eq!(updated.edges.len(), 2);
    assert!(updated.edges.iter().any(
        |e| e.source_symbol == "src/worker.py::w" && e.access_mode.as_deref() == Some("write")
    ));
    assert!(updated
        .edges
        .iter()
        .any(|e| e.source_symbol == "src/worker.py::u" && e.access_mode.is_none()));
}

#[test]
fn extracted_reference_access_mode_serde_is_backwards_compatible() {
    assert_eq!(
        EXTRACTION_SCHEMA_VERSION, "123",
        "adding optional access_mode must not bump EXTRACTION_SCHEMA_VERSION"
    );

    let unrecorded = ExtractedReference {
        name: "COUNTER".into(),
        kind: ReferenceKind::Call,
        span: Span {
            start_byte: 0,
            end_byte: 7,
        },
        enclosing_symbol: Some("src/worker.py::reader".into()),
        assigned_to: None,
        receiver_expr: None,
        access_mode: None,
    };
    let json = serde_json::to_string(&unrecorded).unwrap();
    assert!(
        !json.contains("access_mode"),
        "None access_mode must be omitted from JSON for payload stability: {json}"
    );
    let round_tripped: ExtractedReference = serde_json::from_str(&json).unwrap();
    assert_eq!(round_tripped.access_mode, None);

    for (mode, expected) in [
        (ExtractAccessMode::Read, "\"read\""),
        (ExtractAccessMode::Write, "\"write\""),
        (ExtractAccessMode::ReadWrite, "\"read_write\""),
    ] {
        let mut with_mode = unrecorded.clone();
        with_mode.access_mode = Some(mode);
        let encoded = serde_json::to_string(&with_mode).unwrap();
        assert!(encoded.contains(expected), "{encoded} missing {expected}");
        let decoded: ExtractedReference = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.access_mode, Some(mode));
    }
}
