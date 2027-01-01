//! Schema 49: god-node lists are shared across unchanged generations and symbol
//! IDs are interned through `symbol_texts`.

#[path = "support/v45_shape.rs"]
mod v45_shape;

use devmap_analyze::{analyze, GodNode, PrecomputedGraphIntel};
use devmap_extract::{extract_file, Extraction};
use devmap_resolve::Resolver;
use devmap_store::{
    strip::strip_staged_literals, GenerationWriteOpts, Store, CURRENT_SCHEMA_VERSION,
    MIN_READER_SCHEMA_VERSION,
};
use rusqlite::Connection;
use std::fs;
use std::path::{Path, PathBuf};

fn scratch(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "devmap-v49-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn sample_tree() -> Vec<Extraction> {
    vec![
        extract_file(
            "src/core.py",
            "def hub():\n    return leaf()\n\ndef leaf():\n    return 1\n",
        ),
        extract_file(
            "src/api/handler.py",
            "from src.core import hub, leaf\n\ndef handle():\n    return hub() + leaf()\n",
        ),
        extract_file(
            "src/api/worker.py",
            "from src.core import hub\n\ndef run():\n    return hub()\n",
        ),
        extract_file("src/notes.py", "def standalone():\n    return 42\n"),
    ]
}

fn pipeline(
    extractions: &[Extraction],
) -> (
    devmap_resolve::ResolutionResult,
    devmap_analyze::AnalysisSummary,
) {
    let mut resolver = Resolver::new();
    resolver.index_extractions(extractions);
    let resolution = resolver.resolve_all(extractions).unwrap();
    let analysis = analyze(extractions, &resolution);
    (resolution, analysis)
}

#[test]
fn unchanged_incremental_build_shares_god_node_list_and_prunes_cleanly() {
    assert_eq!(CURRENT_SCHEMA_VERSION, 50);
    assert_eq!(MIN_READER_SCHEMA_VERSION, 50);

    let dir = scratch("carry-forward");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();

    let files1 = sample_tree();
    let (res1, ana1) = pipeline(&files1);
    let gen1 = store.save_generation(&files1, &res1, &ana1).unwrap();

    // Incremental build with a same-size literal edit in `src/notes.py` (no edge,
    // file-membership, or symbol-size changes): must share gen1's god-node list
    // via a single row in `god_node_lists`.
    let mut files2 = files1.clone();
    files2[3] = extract_file("src/notes.py", "def standalone():\n    return 43\n");
    let (res2, ana2) = pipeline(&files2);
    let architecture = devmap_store::derive_generation_architecture(0, &files2, &res2, &ana2);
    let gen2 = store
        .save_generation_with_opts(
            &[files2[3].clone()],
            &res2,
            &ana2,
            GenerationWriteOpts {
                affected_paths: vec!["src/notes.py".to_string()],
                architecture: Some(architecture),
                ..Default::default()
            },
        )
        .unwrap();

    let conn = Connection::open(&db).unwrap();
    let (list1, list2): (i64, i64) = (
        conn.query_row(
            "SELECT list_id FROM god_node_lists WHERE generation_id = ?1",
            [gen1],
            |r| r.get(0),
        )
        .unwrap(),
        conn.query_row(
            "SELECT list_id FROM god_node_lists WHERE generation_id = ?1",
            [gen2],
            |r| r.get(0),
        )
        .unwrap(),
    );
    assert_eq!(list1, i64::from(gen1));
    assert_eq!(
        list2, list1,
        "unchanged incremental build must reuse list_id instead of copying god_node_reports"
    );

    let distinct_lists: i64 = conn
        .query_row(
            "SELECT COUNT(DISTINCT list_id) FROM god_node_reports",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(distinct_lists, 1);

    // Exact query parity between gen1 and gen2 (repo-wide & path-scoped, with & without sizes).
    for scope in [None, Some("src/api"), Some("src/core.py")] {
        for include_sizes in [true, false] {
            let r1 = store
                .precomputed_god_nodes(gen1, scope, None, include_sizes)
                .unwrap();
            let r2 = store
                .precomputed_god_nodes(gen2, scope, None, include_sizes)
                .unwrap();
            assert_eq!(
                r1, r2,
                "parity mismatch for scope={scope:?} sizes={include_sizes}"
            );
        }
    }

    // Prune gen1 while keeping gen2: gen2 still points to list1, so god_node_reports must survive.
    let pruned = store.prune_generations_keeping(1, &[]).unwrap();
    assert_eq!(pruned, 1);
    let remaining_lists: i64 = conn
        .query_row("SELECT COUNT(*) FROM god_node_lists", [], |r| r.get(0))
        .unwrap();
    assert_eq!(remaining_lists, 1);
    let (after_prune_nodes, after_prune_total) =
        store.precomputed_god_nodes(gen2, None, None, true).unwrap();
    assert!(after_prune_total > 0);
    assert_eq!(after_prune_nodes.len(), after_prune_total);

    // Now write a modified build that changes edges, creating a new list_id,
    // and prune gen2: old list1 must be retired from god_node_reports.
    let mut files3 = files1.clone();
    files3.push(extract_file(
        "src/api/extra.py",
        "from src.core import hub, leaf\n\ndef extra():\n    return hub() + leaf()\n",
    ));
    let (res3, ana3) = pipeline(&files3);
    let gen3 = store.save_generation(&files3, &res3, &ana3).unwrap();
    let list3: i64 = conn
        .query_row(
            "SELECT list_id FROM god_node_lists WHERE generation_id = ?1",
            [gen3],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(list3, i64::from(gen3));
    assert_ne!(list3, list1);

    let pruned2 = store.prune_generations_keeping(1, &[]).unwrap();
    assert_eq!(pruned2, 1);
    let orphaned: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM god_node_reports WHERE list_id = ?1",
            [list1],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        orphaned, 0,
        "unreferenced god_node_reports list must be retired on prune"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn synthetic_god_node_symbol_is_interned_and_protected_from_symbol_text_sweep() {
    let dir = scratch("synthetic-symbol");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();

    let files = sample_tree();
    let (res, ana) = pipeline(&files);
    let synthetic_id = "src/synthetic.py::never_in_edges_hub".to_string();
    let custom_intel = PrecomputedGraphIntel {
        god_nodes: vec![
            GodNode {
                id: synthetic_id.clone(),
                path: "src/synthetic.py".to_string(),
                name: "never_in_edges_hub".to_string(),
                degree: 99,
                fan_in: 50,
                fan_out: 49,
                body_nodes: Some(120),
                byte_span: Some(4096),
            },
            GodNode {
                id: "src/core.py::hub".to_string(),
                path: "src/core.py".to_string(),
                name: "hub".to_string(),
                degree: 3,
                fan_in: 2,
                fan_out: 1,
                body_nodes: Some(10),
                byte_span: Some(100),
            },
        ],
        circular_imports: Vec::new(),
        file_coupling: Vec::new(),
    };
    let gen1 = store
        .save_generation_with_opts(
            &files,
            &res,
            &ana,
            GenerationWriteOpts {
                precomputed_intel: Some(custom_intel),
                ..Default::default()
            },
        )
        .unwrap();

    // Read back with and without sizes.
    let (with_sizes, total) = store.precomputed_god_nodes(gen1, None, None, true).unwrap();
    assert_eq!(total, 2);
    assert_eq!(with_sizes[0].id, synthetic_id);
    assert_eq!(with_sizes[0].degree, 99);
    assert_eq!(with_sizes[0].body_nodes, Some(120));
    assert_eq!(with_sizes[0].byte_span, Some(4096));

    let (without_sizes, total_no_sizes) = store
        .precomputed_god_nodes(gen1, None, None, false)
        .unwrap();
    assert_eq!(total_no_sizes, 2);
    assert_eq!(without_sizes[0].id, synthetic_id);
    assert_eq!(without_sizes[0].body_nodes, None);
    assert_eq!(without_sizes[0].byte_span, None);

    // Trigger a thorough prune after saving a second generation that does NOT
    // have the synthetic symbol, while keeping both generations: `retire_symbol_texts`
    // runs with `thorough = true` and MUST keep `synthetic_id` because gen1's
    // `god_node_reports` still references it.
    let _gen2 = store.save_generation(&files, &res, &ana).unwrap();
    // Run `strip_staged_literals` on a copy, which calls `Store::retire_symbol_texts(&tx, true)`.
    let stripped = dir.join("stripped.sqlite");
    fs::copy(&db, &stripped).unwrap();
    strip_staged_literals(&stripped).unwrap();

    let stripped_store = Store::open_read_only(&stripped).unwrap();
    let (after_strip, total_after_strip) = stripped_store
        .precomputed_god_nodes(gen1, None, None, true)
        .unwrap();
    assert_eq!(total_after_strip, 2);
    assert_eq!(after_strip[0].id, synthetic_id);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn v48_migrates_to_v49_with_exact_rank_and_view_parity() {
    let dir = scratch("migrate-v48-v49");
    let db = dir.join("devmap.sqlite");

    let files = sample_tree();
    let (res, ana) = pipeline(&files);
    let gen1 = {
        let store = Store::open(&db).unwrap();
        store.save_generation(&files, &res, &ana).unwrap()
    };

    // Capture expected results before downgrading.
    let (expected_all, expected_all_total);
    let (expected_scoped, expected_scoped_total);
    let (expected_limited, expected_limited_total);
    {
        let store = Store::open_read_only(&db).unwrap();
        (expected_all, expected_all_total) =
            store.precomputed_god_nodes(gen1, None, None, true).unwrap();
        (expected_scoped, expected_scoped_total) = store
            .precomputed_god_nodes(gen1, Some("src/api"), None, false)
            .unwrap();
        (expected_limited, expected_limited_total) = store
            .precomputed_god_nodes(gen1, None, Some(2), true)
            .unwrap();
    }
    assert!(expected_all_total >= 2);

    // Downgrade to v48 shape and also inject a synthetic god-node row whose
    // symbol ID is not in `symbol_texts` to verify backfill interns missing IDs.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(v45_shape::REDUCE_V49_TO_V48).unwrap();
        let file_id: i64 = conn
            .query_row("SELECT id FROM paths WHERE path = 'src/core.py'", [], |r| {
                r.get(0)
            })
            .unwrap();
        conn.execute(
            "INSERT INTO generation_god_nodes
             (generation_id, file_id, id, degree, fan_in, fan_out, body_nodes, byte_span)
             VALUES (?1, ?2, 'src/core.py::migrated_only_symbol', 500, 250, 250, 42, 999)",
            rusqlite::params![gen1, file_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE generation_intel_meta SET god_nodes_total = god_nodes_total + 1 WHERE generation_id = ?1",
            [gen1],
        )
        .unwrap();
    }

    // Re-open as writer: runs v48 -> v49 -> v50 migration.
    let store = Store::open(&db).unwrap();
    let conn = Connection::open(&db).unwrap();
    let user_ver: i32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(user_ver, 50);
    let floor: i32 = conn
        .query_row(
            "SELECT min_reader_schema FROM reader_compat WHERE singleton = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(floor, 50);

    let (migrated_all, migrated_all_total) =
        store.precomputed_god_nodes(gen1, None, None, true).unwrap();
    assert_eq!(migrated_all_total, expected_all_total + 1);
    assert_eq!(migrated_all[0].id, "src/core.py::migrated_only_symbol");
    assert_eq!(migrated_all[0].degree, 500);
    assert_eq!(&migrated_all[1..], expected_all.as_slice());

    let (migrated_scoped, migrated_scoped_total) = store
        .precomputed_god_nodes(gen1, Some("src/api"), None, false)
        .unwrap();
    assert_eq!(migrated_scoped_total, expected_scoped_total);
    assert_eq!(migrated_scoped, expected_scoped);

    let (migrated_limited, migrated_limited_total) = store
        .precomputed_god_nodes(gen1, None, Some(2), true)
        .unwrap();
    assert_eq!(migrated_limited_total, expected_limited_total + 1);
    assert_eq!(migrated_limited[0].id, "src/core.py::migrated_only_symbol");
    assert_eq!(migrated_limited[1], expected_limited[0]);

    // Compatibility view `generation_god_nodes` returns all migrated rows.
    let view_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM generation_god_nodes WHERE generation_id = ?1",
            [gen1],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(view_count as usize, migrated_all_total);

    // Repo-wide scan must not require a temp B-tree sort.
    let plan: Vec<String> = conn
        .prepare(
            "EXPLAIN QUERY PLAN
             SELECT s.text, g.degree, g.fan_in, g.fan_out, g.body_nodes, g.byte_span
               FROM god_node_reports g
               JOIN symbol_texts s ON s.id = g.symbol_id
              WHERE g.list_id = ?1
              ORDER BY g.ordinal ASC
              LIMIT 10",
        )
        .unwrap()
        .query_map([gen1], |r| r.get::<_, String>(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        !plan.iter().any(|step| step.contains("TEMP B-TREE")),
        "repo-wide god_node_reports query must use PK order without temp B-tree: {plan:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// What the store at `db` lacks of what a schema 48 binary asks for.
fn missing_for_a_v48_reader(db: &Path) -> Vec<String> {
    let conn = Connection::open(db).unwrap();
    let mut missing = Vec::new();
    let mut asked = 0;
    for line in include_str!("support/v48_reader_requires.txt").lines() {
        if line.starts_with('#') {
            continue;
        }
        let mut words = line.split(' ');
        let (relation, rest) = (words.next().unwrap(), words);
        for name in rest {
            asked += 1;
            let (sql, args) = if relation == "index" {
                (
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?2 AND ?1 = 'index'",
                    [relation, name],
                )
            } else {
                (
                    "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = ?2",
                    [relation, name],
                )
            };
            let found: i64 = conn.query_row(sql, args, |row| row.get(0)).unwrap();
            if found != 1 {
                missing.push(format!("{relation} {name}"));
            }
        }
    }
    assert!(asked > 400, "the frozen list was read: {asked}");
    missing
}

/// The floor row `(49, 48)` promises a schema 48 binary that it can read this
/// store. That binary checks for more than the number, and refuses a store that
/// lacks one index it knows by name.
#[test]
fn a_fresh_and_a_migrated_store_keep_what_a_v48_reader_requires() {
    let dir = scratch("v48-reader");
    let db = dir.join("devmap.sqlite");
    let files = sample_tree();
    let (res, ana) = pipeline(&files);
    let store = Store::open(&db).unwrap();
    store.save_generation(&files, &res, &ana).unwrap();
    drop(store);
    let fresh = missing_for_a_v48_reader(&db);

    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(v45_shape::REDUCE_V49_TO_V48).unwrap();
    drop(conn);
    assert_eq!(missing_for_a_v48_reader(&db), Vec::<String>::new());
    drop(Store::open(&db).unwrap());
    let migrated = missing_for_a_v48_reader(&db);

    assert_eq!((fresh, migrated), (Vec::new(), Vec::new()));
    let _ = fs::remove_dir_all(&dir);
}

/// Readers take the stored order as the rank, so the write owns it: a caller's
/// list in another order must not become the answer.
#[test]
fn a_precomputed_list_is_ranked_when_it_is_written() {
    let dir = scratch("ranked-at-write");
    let store = Store::open(dir.join("devmap.sqlite")).unwrap();
    let files = sample_tree();
    let (res, ana) = pipeline(&files);
    let node = |id: &str, degree| GodNode {
        id: id.to_string(),
        path: "src/core.py".to_string(),
        name: id.to_string(),
        degree,
        fan_in: degree,
        fan_out: 0,
        body_nodes: None,
        byte_span: None,
    };
    let generation = store
        .save_generation_with_opts(
            &files,
            &res,
            &ana,
            GenerationWriteOpts {
                precomputed_intel: Some(PrecomputedGraphIntel {
                    god_nodes: vec![node("b", 3), node("c", 9), node("a", 3)],
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap();
    let (nodes, _) = store
        .precomputed_god_nodes(generation, None, None, true)
        .unwrap();
    let order: Vec<(&str, u32)> = nodes.iter().map(|n| (n.id.as_str(), n.degree)).collect();
    assert_eq!(order, [("c", 9), ("a", 3), ("b", 3)]);
    let _ = fs::remove_dir_all(&dir);
}
