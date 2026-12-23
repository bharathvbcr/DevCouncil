//! Schema v47, second half: resolved edges on `edge_ranges` and literal sites
//! on `literal_sites`, both naming symbols by `symbols.id`.
//!
//! As for the ledger, v47 changes how these rows are *stored* and is required
//! to change nothing a reader sees. Each test states one half of that: what
//! the store now holds, and that `edge_rows`, `generation_edges`,
//! `payload_literals` and the store's own readers still hand back the text the
//! writer was given.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_analyze::analyze;
use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, ExtractedLiteral, Extraction};
use devmap_resolve::model::{Resolution, ResolutionKind, ResolutionResult, ResolvedEdge};
use devmap_store::schema::{EDGE_KIND_TERMS, EDGE_RESOLUTION_TERMS, FIRST_UNPINNED_EDGE_TERM_ID};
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

const HUB: &str = "pkg/hub.py";
const SPOKE: &str = "pkg/spoke.py";

/// Two files, with literal sites whose owner names exercise each way the short
/// name is stored: the tail of the qualified name (ASCII and multi-byte), a
/// name that is not that tail, an empty name under an empty owner, and a short
/// name that is the whole of the qualified one.
fn extractions(tag: &str) -> Vec<Extraction> {
    let mut hub = extract_file(HUB, "def hub():\n    return 1\n");
    let mut spoke = extract_file(SPOKE, "def spoke():\n    return 2\n");
    let literal = |value: &str, start: usize, qualified: &str, name: &str| ExtractedLiteral {
        value: value.to_string(),
        start_byte: start,
        line: 1,
        enclosing_qualified_name: qualified.to_string(),
        enclosing_name: name.to_string(),
        in_cfg_test: false,
    };
    hub.literals = vec![
        literal(&format!("event:{tag}"), 4, "pkg/hub.py::hub", "hub"),
        literal("event:shared", 9, "pkg/hub.py::hub", "hub"),
        literal(
            "caf\u{e9}",
            14,
            "pkg/hub.py::\u{4e2d}\u{6587}.na\u{ef}ve",
            "na\u{ef}ve",
        ),
        literal("module level", 20, "", ""),
        literal("closure", 30, "pkg/hub.py::hub@12", "hub"),
        literal("whole", 40, "standalone", "standalone"),
        // Two literals at one site: the key keeps the value and the owner.
        literal("twin-a", 50, "pkg/hub.py::hub", "hub"),
        literal("twin-b", 50, "pkg/hub.py::hub", "hub"),
    ];
    spoke.literals = vec![
        literal("event:shared", 3, "pkg/spoke.py::spoke", "spoke"),
        literal("empty short name", 8, "pkg/spoke.py::spoke", ""),
    ];
    vec![hub, spoke]
}

fn edge(source: &str, target: &str, kind: EdgeKind, resolution: Resolution) -> ResolvedEdge {
    ResolvedEdge::resolved(
        SPOKE.to_string(),
        HUB.to_string(),
        source.to_string(),
        target.to_string(),
        kind,
        Arc::new(resolution),
        None,
    )
}

fn edges(tag: &str) -> Vec<ResolvedEdge> {
    let same_file = || Resolution::SameFile {
        target_symbol: "pkg/hub.py::hub".into(),
        target_file: HUB.into(),
    };
    vec![
        edge(
            "pkg/spoke.py::spoke",
            "pkg/hub.py::hub",
            EdgeKind::Calls,
            same_file(),
        ),
        edge(
            "pkg/spoke.py::spoke",
            "pkg/hub.py::hub",
            EdgeKind::References,
            same_file(),
        ),
        edge(
            &format!("pkg/spoke.py::{tag}"),
            "pkg/hub.py::\u{4e2d}\u{6587}.na\u{ef}ve",
            EdgeKind::Calls,
            Resolution::Unresolved {
                reason: "kept as an edge".into(),
            },
        ),
        edge("pkg/spoke.py", "pkg/hub.py", EdgeKind::Imports, same_file()),
    ]
}

fn save(store: &Store, tag: &str) -> (Vec<Extraction>, Vec<ResolvedEdge>) {
    let extractions = extractions(tag);
    let edges = edges(tag);
    let resolution = ResolutionResult {
        edges: edges.clone(),
        receiver_types: Default::default(),
        reexport_chains: Default::default(),
        unresolved: Vec::new(),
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
    (extractions, edges)
}

fn count(db: &Path, sql: &str) -> i64 {
    Connection::open(db)
        .unwrap()
        .query_row(sql, [], |row| row.get(0))
        .unwrap()
}

fn strings(db: &Path, sql: &str) -> Vec<String> {
    let conn = Connection::open(db).unwrap();
    let mut stmt = conn.prepare(sql).unwrap();
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    rows
}

/// The latest generation's edges through `generation_edges`, every text column
/// spelled out, sorted.
fn edge_view(db: &Path) -> Vec<String> {
    let mut rows = strings(
        db,
        "SELECT sp.path || '|' || tp.path || '|' || e.source_symbol || '|' || e.target_symbol
                || '|' || e.edge_kind || '|' || printf('%.3f', e.confidence) || '|'
                || COALESCE(e.resolution, '<null>') || '|' || COALESCE(e.candidate_total, -1)
           FROM generation_edges e
           JOIN paths sp ON sp.id = e.source_file_id
           JOIN paths tp ON tp.id = e.target_file_id
          WHERE e.generation_id = (SELECT max(id) FROM generations)",
    );
    rows.sort();
    rows
}

fn expected_edges(edges: &[ResolvedEdge]) -> Vec<String> {
    let mut want: Vec<String> = edges
        .iter()
        .map(|edge| {
            let resolution = edge.resolution.as_ref().expect("built with a resolution");
            format!(
                "{}|{}|{}|{}|{:?}|{:.3}|{}|-1",
                edge.source_file,
                edge.target_file,
                edge.source_symbol,
                edge.target_symbol,
                edge.edge_kind,
                edge.confidence.0,
                resolution.kind().label(),
            )
        })
        .collect();
    want.sort();
    want
}

/// The latest generation's literal sites through `generation_literals`, which
/// reads the `payload_literals` view.
fn literal_view(db: &Path) -> Vec<String> {
    let mut rows = strings(
        db,
        "SELECT p.path || '|' || l.line || '|' || l.span_start || '|' || l.value || '|'
                || l.qualified_name || '|' || l.symbol_name
           FROM generation_literals l
           JOIN paths p ON p.id = l.file_id
          WHERE l.generation_id = (SELECT max(id) FROM generations)",
    );
    rows.sort();
    rows
}

fn expected_literals(extractions: &[Extraction]) -> Vec<String> {
    let mut want: Vec<String> = extractions
        .iter()
        .flat_map(|extraction| {
            extraction.literals.iter().map(move |lit| {
                format!(
                    "{}|{}|{}|{}|{}|{}",
                    extraction.file_path,
                    lit.line,
                    lit.start_byte,
                    lit.value,
                    lit.enclosing_qualified_name,
                    lit.enclosing_name
                )
            })
        })
        .collect();
    want.sort();
    want
}

/// Every `EdgeKind`, by an exhaustive match: a variant added to the enum does
/// not compile here until it is listed, and the test then says whether the
/// schema pins it.
fn every_edge_kind() -> Vec<EdgeKind> {
    use EdgeKind::*;
    let all = vec![
        Imports,
        Calls,
        Contains,
        Defines,
        Instantiates,
        Extends,
        Implements,
        SubscribesTo,
        HandlesRoute,
        Registers,
        WiredTo,
        MemberOf,
        DependsOn,
        TaintFlow,
        References,
    ];
    for kind in &all {
        match kind {
            Imports | Calls | Contains | Defines | Instantiates | Extends | Implements
            | SubscribesTo | HandlesRoute | Registers | WiredTo | MemberOf | DependsOn
            | TaintFlow | References => {}
        }
    }
    all
}

#[test]
fn the_pinned_term_ids_are_the_resolver_s_kinds_and_a_fresh_store_holds_them() {
    let pinned: Vec<(String, i64)> = EDGE_RESOLUTION_TERMS
        .iter()
        .map(|(_, label, millis)| (label.to_string(), *millis))
        .collect();
    let resolver: Vec<(String, i64)> = ResolutionKind::ALL
        .iter()
        .map(|kind| (kind.label().to_string(), kind.confidence().to_millis()))
        .collect();
    assert_eq!(
        pinned, resolver,
        "the schema pins a resolution kind or a confidence the resolver does not have"
    );
    let kinds: Vec<String> = every_edge_kind()
        .iter()
        .map(|kind| format!("{kind:?}"))
        .collect();
    let pinned_kinds: Vec<String> = EDGE_KIND_TERMS
        .iter()
        .map(|(_, label)| label.to_string())
        .collect();
    assert_eq!(
        pinned_kinds, kinds,
        "the schema pins a different set of edge kinds"
    );

    let mut ids: Vec<i64> = EDGE_RESOLUTION_TERMS
        .iter()
        .map(|(id, _, _)| *id)
        .chain(EDGE_KIND_TERMS.iter().map(|(id, _)| *id))
        .collect();
    assert!(ids
        .iter()
        .all(|id| *id > 0 && *id < FIRST_UNPINNED_EDGE_TERM_ID));
    ids.sort_unstable();
    let before = ids.len();
    ids.dedup();
    assert_eq!(ids.len(), before, "two pinned terms share an id");

    let dir = tmp_dir("v47-terms");
    let db = dir.join("devmap.sqlite");
    drop(Store::open(&db).unwrap());
    let mut want: Vec<String> = EDGE_RESOLUTION_TERMS
        .iter()
        .map(|(id, label, _)| format!("{id}|{label}"))
        .chain(
            EDGE_KIND_TERMS
                .iter()
                .map(|(id, label)| format!("{id}|{label}")),
        )
        .collect();
    want.sort();
    let mut have = strings(&db, "SELECT id || '|' || text FROM edge_terms");
    have.sort();
    assert_eq!(have, want);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn the_views_spell_every_pinned_label_the_way_the_pool_does() {
    let dir = tmp_dir("v47-labels");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();
    save(&store, "a");
    drop(store);
    let conn = Connection::open(&db).unwrap();
    // One row per pinned kind and per pinned resolution, and one under a label
    // the schema does not pin, so the views' `CASE` and its fallback both run.
    conn.execute(
        "INSERT INTO edge_terms (id, text) VALUES (?1, 'NotPinned')",
        [FIRST_UNPINNED_EDGE_TERM_ID + 30],
    )
    .unwrap();
    conn.execute_batch(
        "INSERT INTO edge_ranges
            (source_file_id, target_file_id, source_symbol_id, target_symbol_id, edge_kind_id,
             confidence, resolution_id, candidate_total, valid_from, valid_to)
         SELECT 1, 1, (SELECT MIN(id) FROM symbols), (SELECT MIN(id) FROM symbols), k.id, 1.0,
                r.id, NULL, (SELECT MAX(id) FROM generations), NULL
           FROM edge_terms k, edge_terms r;",
    )
    .unwrap();
    for relation in ["edge_rows", "generation_edges"] {
        let wrong: i64 = conn
            .query_row(
                &format!(
                    "SELECT COUNT(*) FROM {relation} v
                       JOIN edge_ranges e ON e.edge_id = v.{id}
                      WHERE v.edge_kind IS NOT (SELECT text FROM edge_terms WHERE id = e.edge_kind_id)
                         OR v.resolution IS NOT (SELECT text FROM edge_terms WHERE id = e.resolution_id)",
                    id = if relation == "edge_rows" { "edge_id" } else { "ordinal" }
                ),
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            wrong, 0,
            "{relation} spells a label differently from edge_terms"
        );
    }
    let spelled: i64 = conn
        .query_row(
            "SELECT COUNT(DISTINCT edge_kind) FROM edge_rows",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        spelled as usize,
        EDGE_KIND_TERMS.len() + EDGE_RESOLUTION_TERMS.len() + 1,
        "every term was used as a kind once"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// The partial indexes are predicates over `resolution_id`. They must flag the
/// rows the text predicate a v33..v46 store carried would flag.
#[test]
fn the_id_predicate_flags_the_rows_the_text_predicate_did() {
    let dir = tmp_dir("v47-predicate");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();
    save(&store, "a");
    drop(store);
    let conn = Connection::open(&db).unwrap();
    conn.execute(
        "INSERT INTO edge_terms (id, text) VALUES (?1, 'NotARealKind')",
        [FIRST_UNPINNED_EDGE_TERM_ID + 30],
    )
    .unwrap();
    conn.execute_batch(
        "WITH conf(c) AS (VALUES (1.0), (0.9), (0.4), (0.2), (0.0), (0.9004), (0.8996), (0.5))
         INSERT INTO edge_ranges
            (source_file_id, target_file_id, source_symbol_id, target_symbol_id, edge_kind_id,
             confidence, resolution_id, candidate_total, valid_from, valid_to)
         SELECT 1, 1, (SELECT MIN(id) FROM symbols), (SELECT MIN(id) FROM symbols), 33, conf.c,
                r.id, NULL, (SELECT MAX(id) FROM generations), NULL
           FROM conf, (SELECT id FROM edge_terms UNION ALL SELECT NULL) r;",
    )
    .unwrap();
    let ladder: String = ResolutionKind::ALL
        .iter()
        .map(|kind| {
            format!(
                " WHEN '{}' THEN {}",
                kind.label(),
                kind.confidence().to_millis()
            )
        })
        .collect();
    let ids = |sql: &str| -> Vec<i64> {
        let mut stmt = conn.prepare(sql).unwrap();
        let rows = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<Vec<i64>, _>>()
            .unwrap();
        rows
    };
    let by_text = ids(&format!(
        "SELECT edge_id FROM edge_rows
          WHERE valid_to IS NULL AND resolution IS NOT NULL
            AND CAST(ROUND(confidence * 1000) AS INTEGER) != CASE resolution{ladder} ELSE -1 END
          ORDER BY edge_id"
    ));
    let by_index = ids(
        "SELECT edge_id FROM edge_ranges INDEXED BY idx_edge_rows_confidence_mismatch
          WHERE valid_to IS NULL AND resolution_id IS NOT NULL
            AND CAST(ROUND(confidence * 1000) AS INTEGER) != CASE resolution_id
                WHEN 1 THEN 1000 WHEN 2 THEN 1000 WHEN 3 THEN 1000 WHEN 4 THEN 1000
                WHEN 5 THEN 900 WHEN 6 THEN 900 WHEN 7 THEN 200 WHEN 8 THEN 200
                WHEN 9 THEN 400 WHEN 10 THEN 200 WHEN 11 THEN 1000 ELSE -1 END
          ORDER BY edge_id",
    );
    assert!(!by_text.is_empty(), "the matrix must hold mismatches");
    assert_eq!(by_index, by_text);
    let missing_by_text = ids(
        "SELECT edge_id FROM edge_rows WHERE valid_to IS NULL AND resolution IS NULL
          ORDER BY edge_id",
    );
    let missing_by_index = ids(
        "SELECT edge_id FROM edge_ranges INDEXED BY idx_edge_rows_missing_resolution
          WHERE valid_to IS NULL AND resolution_id IS NULL ORDER BY edge_id",
    );
    assert_eq!(missing_by_index.len(), 8);
    assert_eq!(missing_by_index, missing_by_text);
    drop(conn);

    // And the store's own check, which reads the index, counts the same rows.
    let store = Store::open(&db).unwrap();
    assert_eq!(
        store.edge_confidence_mismatches().unwrap(),
        Some(by_text.len())
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn edges_and_literals_are_backing_tables_behind_views_of_the_old_names() {
    let dir = tmp_dir("v47-shape");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();
    let (extractions, edges) = save(&store, "a");

    for (name, kind) in [
        ("edge_ranges", "table"),
        ("literal_sites", "table"),
        ("edge_terms", "table"),
        ("edge_rows", "view"),
        ("payload_literals", "view"),
        ("generation_edges", "view"),
        ("generation_literals", "view"),
    ] {
        assert_eq!(
            strings(
                &db,
                &format!("SELECT type FROM sqlite_master WHERE name = '{name}'")
            ),
            [kind],
            "{name}"
        );
    }
    for (index, table) in [
        ("idx_edge_rows_source", "edge_ranges"),
        ("idx_edge_rows_target", "edge_ranges"),
        ("idx_edge_rows_closed", "edge_ranges"),
        ("idx_edge_rows_confidence_mismatch", "edge_ranges"),
        ("idx_edge_rows_missing_resolution", "edge_ranges"),
        ("idx_payload_literals_value", "literal_sites"),
    ] {
        assert_eq!(
            strings(
                &db,
                &format!(
                    "SELECT tbl_name FROM sqlite_master WHERE type = 'index' AND name = '{index}'"
                )
            ),
            [table],
            "{index}"
        );
    }

    assert_eq!(edge_view(&db), expected_edges(&edges));
    assert_eq!(literal_view(&db), expected_literals(&extractions));
    // No text is stored on the rows themselves: every name is an id.
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM edge_ranges
              WHERE typeof(source_symbol_id) <> 'integer' OR typeof(target_symbol_id) <> 'integer'
                 OR typeof(edge_kind_id) <> 'integer'"
        ),
        0
    );
    // The short name is a tail length wherever it is the tail of the owner's
    // name and not empty, and text otherwise.
    let mut kept = strings(
        &db,
        "SELECT value || '=' || symbol_name FROM literal_sites WHERE symbol_name IS NOT NULL",
    );
    kept.sort();
    assert_eq!(
        kept,
        ["closure=hub", "empty short name=", "module level="],
        "which literal sites keep their short name as text"
    );
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM pragma_foreign_key_check"),
        0
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn the_store_s_readers_return_the_names_the_writer_was_given() {
    let dir = tmp_dir("v47-readers");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();
    save(&store, "a");

    let page = store
        .search_literals("event:shared", true, 50)
        .unwrap()
        .expect("a generation");
    assert_eq!(page.total, 2);
    let got: Vec<(String, String, String)> = page
        .rows
        .iter()
        .map(|row| {
            (
                row.file_path.clone(),
                row.qualified_name.clone(),
                row.symbol_name.clone(),
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            (
                HUB.to_string(),
                "pkg/hub.py::hub".to_string(),
                "hub".to_string()
            ),
            (
                SPOKE.to_string(),
                "pkg/spoke.py::spoke".to_string(),
                "spoke".to_string()
            ),
        ]
    );

    // Substring search, over every way a short name is stored.
    let page = store.search_literals("e", false, 50).unwrap().unwrap();
    let mut got: Vec<String> = page
        .rows
        .iter()
        .map(|row| format!("{}|{}|{}", row.value, row.qualified_name, row.symbol_name))
        .collect();
    got.sort();
    let mut want: Vec<String> = extractions("a")
        .iter()
        .flat_map(|extraction| extraction.literals.clone())
        .filter(|lit| lit.value.contains('e'))
        .map(|lit| {
            format!(
                "{}|{}|{}",
                lit.value, lit.enclosing_qualified_name, lit.enclosing_name
            )
        })
        .collect();
    want.sort();
    assert_eq!(got, want);
    assert_eq!(page.total as usize, want.len());
    // The page cap cuts the rows and not the count.
    let capped = store.search_literals("e", false, 2).unwrap().unwrap();
    assert_eq!(capped.rows.len(), 2);
    assert_eq!(capped.total as usize, want.len());
    assert_eq!(
        capped
            .rows
            .iter()
            .map(|row| row.value.clone())
            .collect::<Vec<_>>(),
        page.rows[..2]
            .iter()
            .map(|row| row.value.clone())
            .collect::<Vec<_>>()
    );

    let generation = store.latest_generation_id().unwrap().unwrap();
    // `whole` is an identifier written by `standalone`; `caf\u{e9}` is not one.
    assert_eq!(
        store
            .writes_identifier_literal_in(generation, &[("standalone", "pkg/hub.py")])
            .unwrap(),
        Some(true)
    );
    assert_eq!(
        store
            .writes_identifier_literal_in(
                generation,
                &[("pkg/hub.py::\u{4e2d}\u{6587}.na\u{ef}ve", "pkg/hub.py")]
            )
            .unwrap(),
        Some(false)
    );
    assert_eq!(
        store
            .writes_identifier_literal_in(generation, &[("no such symbol", "pkg/hub.py")])
            .unwrap(),
        Some(false)
    );

    let callers = store
        .callers_of(&["pkg/hub.py::hub".to_string()], HUB, 0.0)
        .unwrap();
    assert_eq!(callers.len(), 1, "one Calls edge names hub: {callers:?}");
    assert_eq!(callers[0].source_symbol, "pkg/spoke.py::spoke");
    assert_eq!(callers[0].edge_kind, "Calls");
    assert_eq!(callers[0].resolution.as_deref(), Some("SameFile"));
    assert!(store
        .callers_of(&["pkg/hub.py::nobody".to_string()], HUB, 0.0)
        .unwrap()
        .is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_warm_write_keeps_unchanged_edge_rows_and_interns_no_name_twice() {
    let dir = tmp_dir("v47-warm");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();
    save(&store, "a");
    let live = |db: &Path| -> Vec<i64> {
        let conn = Connection::open(db).unwrap();
        let mut stmt = conn
            .prepare("SELECT edge_id FROM edge_ranges WHERE valid_to IS NULL ORDER BY edge_id")
            .unwrap();
        let rows = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<Vec<i64>, _>>()
            .unwrap();
        rows
    };
    let first = live(&db);
    assert_eq!(first.len(), 4);

    // The same graph again: nothing closes, nothing is inserted.
    save(&store, "a");
    assert_eq!(live(&db), first);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM edge_ranges"), 4);

    // One edge changes its source name; the other three keep their rows.
    let (extractions, edges) = save(&store, "b");
    let second = live(&db);
    assert_eq!(second.len(), 4);
    assert_eq!(
        second.iter().filter(|id| first.contains(id)).count(),
        3,
        "the three unchanged edges must keep their rows"
    );
    assert_eq!(edge_view(&db), expected_edges(&edges));
    assert_eq!(literal_view(&db), expected_literals(&extractions));
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM symbols"),
        count(&db, "SELECT COUNT(DISTINCT name) FROM symbols")
    );
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM pragma_foreign_key_check"),
        0
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_v45_store_s_edges_and_literals_migrate_and_read_the_same() {
    let dir = tmp_dir("v47-edge-migrate");
    let db = dir.join("devmap.sqlite");
    let (extractions, edges) = {
        let store = Store::open(&db).unwrap();
        save(&store, "a")
    };
    let want_edges = expected_edges(&edges);
    let want_literals = expected_literals(&extractions);

    // Back into the shape a v45 binary wrote: names and labels as text on
    // every row, no dictionary, no label pool.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        // A label no schema pins must survive the walk as well.
        conn.execute_batch(
            "INSERT INTO edge_terms (id, text) VALUES (90, 'FutureKind');
             UPDATE edge_ranges SET edge_kind_id = 90
              WHERE edge_id = (SELECT MAX(edge_id) FROM edge_ranges);",
        )
        .unwrap();
        conn.execute_batch(v27_shape::REDUCE_V47_TO_V46).unwrap();
        conn.execute_batch("PRAGMA user_version = 45;").unwrap();
    }
    for (name, kind) in [("edge_rows", "table"), ("payload_literals", "table")] {
        assert_eq!(
            strings(
                &db,
                &format!("SELECT type FROM sqlite_master WHERE name = '{name}'")
            ),
            [kind]
        );
    }
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM sqlite_master
              WHERE name IN ('symbols', 'edge_ranges', 'edge_terms', 'literal_sites')"
        ),
        0
    );
    let reduced_edges = edge_view(&db);
    assert_eq!(literal_view(&db), want_literals);
    assert_eq!(reduced_edges.len(), want_edges.len());
    assert_eq!(
        reduced_edges
            .iter()
            .filter(|row| row.contains("|FutureKind|"))
            .count(),
        1
    );

    let store = Store::open(&db).expect("a v45 store must migrate and open");
    assert_eq!(count(&db, "PRAGMA user_version"), 47);
    assert_eq!(
        edge_view(&db),
        reduced_edges,
        "the migration changed an edge"
    );
    assert_eq!(
        literal_view(&db),
        want_literals,
        "the migration changed a literal site"
    );
    assert!(
        count(&db, "SELECT id FROM edge_terms WHERE text = 'FutureKind'")
            >= FIRST_UNPINNED_EDGE_TERM_ID,
        "an unpinned label took a pinned id"
    );
    // The migration stores a short name the way the writer does.
    let mut kept = strings(
        &db,
        "SELECT value || '=' || symbol_name FROM literal_sites WHERE symbol_name IS NOT NULL",
    );
    kept.sort();
    assert_eq!(kept, ["closure=hub", "empty short name=", "module level="]);
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM pragma_foreign_key_check"),
        0
    );

    // The next build recognises the migrated rows: the three edges it still
    // resolves keep their ids, and the one relabelled above is replaced.
    let before: Vec<String> = strings(
        &db,
        "SELECT CAST(edge_id AS TEXT) FROM edge_ranges WHERE valid_to IS NULL",
    );
    let (extractions, edges) = save(&store, "a");
    let after: Vec<String> = strings(
        &db,
        "SELECT CAST(edge_id AS TEXT) FROM edge_ranges WHERE valid_to IS NULL",
    );
    assert_eq!(after.iter().filter(|id| before.contains(id)).count(), 3);
    assert_eq!(edge_view(&db), expected_edges(&edges));
    assert_eq!(literal_view(&db), expected_literals(&extractions));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_prune_keeps_every_symbol_an_edge_or_a_literal_still_names() {
    let dir = tmp_dir("v47-edge-prune");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();
    let mut last = (Vec::new(), Vec::new());
    for tag in ["g0", "g1", "g2", "g3", "g4"] {
        last = save(&store, tag);
    }
    store.prune_generations_except_latest(1).unwrap();
    assert_eq!(edge_view(&db), expected_edges(&last.1));
    assert_eq!(literal_view(&db), expected_literals(&last.0));
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM pragma_foreign_key_check"),
        0
    );
    // Each generation named a symbol of its own (`pkg/spoke.py::<tag>`); only
    // the last one's is left, and nothing the dictionary holds is unnamed.
    assert_eq!(
        strings(
            &db,
            "SELECT name FROM symbols WHERE name LIKE 'pkg/spoke.py::g%'"
        ),
        ["pkg/spoke.py::g4"]
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM symbols
              WHERE id NOT IN (SELECT source_symbol_id FROM edge_ranges)
                AND id NOT IN (SELECT target_symbol_id FROM edge_ranges)
                AND id NOT IN (SELECT source_symbol_id FROM unresolved_ledger)
                AND id NOT IN (SELECT owner_symbol_id FROM literal_sites)"
        ),
        0,
        "a symbol outlived every row that named it"
    );
    let _ = fs::remove_dir_all(&dir);
}
