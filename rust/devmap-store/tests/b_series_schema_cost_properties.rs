//! PLAN section 3 properties B6, B7 and B9, asserted against the kernel store.
//!
//! * B6 -- generation prune is a bounded delete: every per-generation delete
//!   the prune issues is answered by an index search on `generation_id`, never
//!   a scan of the table, so its cost follows the pruned generation and not the
//!   rows the retained one holds.
//! * B7 -- cache admission is O(1): admitting one extraction costs the same
//!   whether the cache holds a few rows or tens of thousands.
//! * B9 -- no redundant column in any primary key.

use devmap_extract::cache::CacheKey;
use devmap_extract::extract_file;
use devmap_store::Store;
use rusqlite::Connection;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn scratch_db(label: &str) -> std::path::PathBuf {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("devmap-{label}-{}-{unique}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir.join("devmap.sqlite")
}

fn plan(conn: &Connection, sql: &str) -> Vec<String> {
    let mut statement = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
    let bound = vec![1i64; statement.parameter_count()];
    let rows: Vec<String> = statement
        .query_map(rusqlite::params_from_iter(bound.iter()), |row| {
            row.get::<_, String>(3)
        })
        .expect("plan rows")
        .collect::<Result<_, _>>()
        .expect("every plan row reads");
    rows
}

/// Tables `Store::prune_generations_except_latest` deletes from by
/// `generation_id`, in the order it deletes them. Since v28 the coverage gaps
/// and dead symbols are the relations that are still per-generation; nodes,
/// literals, full-text rows, membership and digests are keyed by payload or by
/// range. v33 added two more, each keyed by `generation_id` as its primary key:
/// the persisted edge snapshot and the status summary. v36 (#295) added the four
/// normalized architecture tables, each with `generation_id` leading its
/// primary key, v39 the three package boundary tables, keyed the same way,
/// v41 (#417) the per-generation summary snapshot, and v44 the four precomputed
/// graph-intelligence summary tables. Since v48 a generation's dead symbols are
/// one row that names a list, and its attribution buckets are ranges. The analysis meta row is keyed by `generation_id` too.
const PRUNED_PER_GENERATION: [&str; 17] = [
    "generation_analysis_meta",
    "generation_coverage_gaps",
    "dead_lists",
    "generation_edge_snapshots",
    "generation_summary_snapshots",
    "generation_intel_meta",
    "god_node_lists",
    "generation_import_cycles",
    "generation_file_coupling",
    "generation_status_summary",
    "generation_layers",
    "generation_subsystems",
    "generation_file_subsystems",
    "generation_subsystem_edges",
    "generation_package_deps",
    "generation_package_members",
    "generation_packages",
];

/// What a generation *reads*, through the compatibility views and the
/// per-generation tables: the rows a prune must leave whole for a retained
/// generation and take from a pruned one.
///
/// `generation_edge_snapshots` and `generation_summary_snapshots` are checked
/// separately below because writers retain only the latest generation's blob.
const READ_BY_GENERATION: [&str; 8] = [
    "nodes_fts_map",
    "generation_nodes",
    "generation_file_rows",
    "generation_coverage_gaps",
    "generation_file_digests",
    "generation_dead_symbols",
    "generation_literals",
    "generation_status_summary",
];

/// Latest-only snapshot blob tables: writers delete superseded rows at commit
/// time, while prune still issues per-generation fallback deletes for older
/// 2-row stores.
const LATEST_ONLY_SNAPSHOT_TABLES: [&str; 2] =
    ["generation_edge_snapshots", "generation_summary_snapshots"];

/// The statements that retire one payload with the rows derived from it, each of
/// which must be answered by a search on the payload id (or, for the full-text
/// index, on the rowid range that payload's symbols occupy).
const PAYLOAD_RETIREMENT: [&str; 4] = [
    "DELETE FROM nodes_fts WHERE rowid >= ?1 AND rowid < ?2",
    "DELETE FROM payload_nodes WHERE payload_id = ?1",
    "DELETE FROM literal_rows WHERE payload_id = ?1",
    "DELETE FROM file_payloads WHERE payload_id = ?1",
];

#[test]
fn b6_every_prune_delete_is_an_index_search_not_a_table_scan() {
    let path = scratch_db("b6-prune-plan");
    drop(Store::open(&path).expect("fresh store"));
    let conn = Connection::open(&path).expect("inspect connection");

    for table in PRUNED_PER_GENERATION {
        let steps = plan(
            &conn,
            &format!("DELETE FROM {table} WHERE generation_id = ?1"),
        );
        assert!(
            steps.iter().any(|step| step.contains("SEARCH"))
                && !steps.iter().any(|step| step.contains("SCAN")),
            "pruning {table} must search by generation_id, got {steps:?}"
        );
    }

    // What a pruned payload takes with it is found by the payload's own id, so
    // retiring one payload costs that payload and not the rows the retained
    // ones hold. The full-text rows are a rowid range, not a membership lookup.
    for statement in PAYLOAD_RETIREMENT {
        let steps = plan(&conn, statement);
        // SQLite reports every virtual-table access as a `SCAN`. What
        // distinguishes a bounded one is the constraint string FTS5 hands back:
        // `><` is both ends of a rowid range, which FTS5 answers by seeking its
        // content table, where an unconstrained read has an empty string.
        let bounded_virtual = statement.starts_with("DELETE FROM nodes_fts")
            && steps
                .iter()
                .all(|step| step.contains("VIRTUAL TABLE INDEX") && step.contains("><"));
        assert!(
            bounded_virtual
                || (steps.iter().any(|step| step.contains("SEARCH"))
                    && !steps.iter().any(|step| step.contains("SCAN"))),
            "{statement} must be an index search, got {steps:?}"
        );
    }
}

/// The deletes `prune_generations_except_latest` really issues, read from its
/// source, so the plan checks above cannot drift from the code they claim to
/// describe. Since #504 the deletes live in `prune_generations_keeping`, which
/// `prune_generations_except_latest` calls with no pinned baselines.
#[test]
fn b6_the_checked_deletes_are_the_ones_prune_issues() {
    let source = include_str!("../src/db/maintenance.rs");
    let start = source
        .find("pub fn prune_generations_keeping")
        .expect("prune is defined in maintenance.rs");
    let body = &source[start..];
    let body = &body[..body[1..]
        .find("\n    pub fn ")
        .map_or(body.len(), |end| end + 1)];

    let suffix = " WHERE generation_id = ?1\"";
    let mut issued: Vec<&str> = body
        .match_indices("DELETE FROM ")
        .filter_map(|(at, marker)| {
            let rest = &body[at + marker.len()..];
            let table = rest.split(' ').next()?;
            rest[table.len()..].starts_with(suffix).then_some(table)
        })
        .collect();
    issued.sort_unstable();
    let mut checked = PRUNED_PER_GENERATION.to_vec();
    checked.sort_unstable();
    assert_eq!(
        issued, checked,
        "prune deletes by generation_id from a different set of tables than the plan check covers"
    );

    // The payload retirement is one function, `delete_unreferenced_payloads`,
    // and `delete_payload_rows` under it. Both live in this file, and their
    // statements are the ones whose plans are checked.
    for statement in PAYLOAD_RETIREMENT {
        let spelled = statement
            .split_once(" WHERE ")
            .map(|(delete, _)| delete)
            .expect("each retirement statement has a WHERE");
        assert!(
            source.contains(spelled),
            "the payload retirement no longer issues `{spelled}`, which the plan check mirrors"
        );
    }
}

/// A store whose four generations each rename the entry function, so every
/// generation closes an edge the one before it opened.
fn four_generations(label: &str) -> (Store, std::path::PathBuf, Vec<u32>) {
    use devmap_resolve::Resolver;
    let path = scratch_db(label);
    let store = Store::open(&path).expect("store");
    let generations = (0..4)
        .map(|revision| {
            let body = format!(
                "def leaf():\n    return {revision}\n\n\ndef caller():\n    return leaf()\n\n\ndef rev_{revision}():\n    return caller()\n"
            );
            let extractions = vec![extract_file("mod.py", &body)];
            let mut resolver = Resolver::new();
            resolver.index_extractions(&extractions);
            let resolution = resolver.resolve_all(&extractions).expect("resolve");
            let analysis = devmap_analyze::analyze(&extractions, &resolution);
            store
                .save_generation(&extractions, &resolution, &analysis)
                .expect("generation")
        })
        .collect();
    (store, path, generations)
}

fn rows_of(conn: &Connection, table: &str, generation: u32) -> i64 {
    conn.query_row(
        &format!("SELECT COUNT(*) FROM {table} WHERE generation_id = ?1"),
        [generation],
        |row| row.get(0),
    )
    .unwrap_or_else(|error| panic!("{table}: {error}"))
}

fn count_of(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |row| row.get(0))
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
}

/// What the bounded delete does, not only how it is planned: pruning removes
/// every per-generation row of exactly the generations outside the retention
/// window, reports how many generations it removed, keeps the retained ones
/// byte-for-count intact, and reclaims the validity-range rows that ended
/// before the oldest retained generation and no others.
#[test]
fn b6_prune_removes_exactly_the_generations_outside_the_window() {
    for (keep, removed) in [(1usize, 3usize), (2, 2)] {
        let (store, path, generations) = four_generations(&format!("b6-prune-{keep}"));
        let inspect = Connection::open(&path).expect("inspect connection");
        let before: Vec<Vec<i64>> = generations
            .iter()
            .map(|generation| {
                READ_BY_GENERATION
                    .iter()
                    .map(|table| rows_of(&inspect, table, *generation))
                    .collect()
            })
            .collect();
        let latest_gen = *generations.last().expect("four generations");
        for (generation, counts) in generations.iter().zip(&before) {
            assert!(
                counts[1] > 0 && counts[0] > 0,
                "fixture precondition: generation {generation} has nodes and FTS members, got {counts:?}"
            );
            assert!(
                counts[7] == 1,
                "fixture precondition: generation {generation} has one status summary, got {counts:?}"
            );
        }
        for table in LATEST_ONLY_SNAPSHOT_TABLES {
            assert_eq!(
                count_of(&inspect, &format!("SELECT COUNT(*) FROM {table}")),
                1,
                "fixture precondition: {table} retains only the latest generation"
            );
            assert_eq!(
                rows_of(&inspect, table, latest_gen),
                1,
                "fixture precondition: {table} holds the latest generation {latest_gen}"
            );
        }
        let oldest_kept = generations[removed];
        assert!(
            count_of(
                &inspect,
                &format!("SELECT COUNT(*) FROM edge_rows WHERE valid_to = {oldest_kept}")
            ) > 0,
            "fixture precondition: an edge ended exactly at the oldest retained generation"
        );
        assert!(
            count_of(
                &inspect,
                &format!("SELECT COUNT(*) FROM edge_rows WHERE valid_to < {oldest_kept}")
            ) > 0,
            "fixture precondition: an edge ended before the retained window"
        );

        let still_readable = count_of(
            &inspect,
            &format!("SELECT COUNT(*) FROM edge_rows WHERE valid_to > {oldest_kept}"),
        );
        let pruned = store.prune_generations_except_latest(keep).expect("prune");
        assert_eq!(
            pruned, removed,
            "keep {keep} of 4 generations removes {removed}"
        );

        let remaining: Vec<u32> = inspect
            .prepare("SELECT id FROM generations ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(remaining, generations[removed..]);
        for (index, generation) in generations.iter().enumerate() {
            let now: Vec<i64> = READ_BY_GENERATION
                .iter()
                .map(|table| rows_of(&inspect, table, *generation))
                .collect();
            if index < removed {
                assert!(
                    now.iter().all(|rows| *rows == 0),
                    "pruned generation {generation} left rows behind: {now:?}"
                );
            } else {
                assert_eq!(
                    now, before[index],
                    "retained generation {generation} lost rows to the prune"
                );
            }
        }
        for table in LATEST_ONLY_SNAPSHOT_TABLES {
            assert_eq!(
                count_of(&inspect, &format!("SELECT COUNT(*) FROM {table}")),
                1,
                "prune must preserve the single latest-generation row in {table}"
            );
            assert_eq!(
                rows_of(&inspect, table, latest_gen),
                1,
                "prune must preserve latest generation {latest_gen} in {table}"
            );
        }
        // What a pruned payload takes with it: every symbol, literal and
        // full-text row that survives belongs to a payload that does, and the
        // index holds exactly the symbols the payload table does. Four
        // generations of one renamed file make three payloads unreachable for
        // `keep = 1` and two for `keep = 2`, so this is not vacuous.
        for orphaned in [
            "SELECT COUNT(*) FROM payload_nodes WHERE payload_id NOT IN \
             (SELECT payload_id FROM file_payloads)",
            "SELECT COUNT(*) FROM payload_literals WHERE payload_id NOT IN \
             (SELECT payload_id FROM file_payloads)",
            "SELECT COUNT(*) FROM file_payloads WHERE payload_id NOT IN \
             (SELECT payload_id FROM file_rows)",
        ] {
            assert_eq!(count_of(&inspect, orphaned), 0, "{orphaned}");
        }
        assert_eq!(
            count_of(&inspect, "SELECT COUNT(*) FROM nodes_fts"),
            count_of(&inspect, "SELECT COUNT(*) FROM payload_nodes"),
            "the full-text index must hold the retained payloads' symbols and no others"
        );
        assert_eq!(
            count_of(&inspect, "SELECT COUNT(*) FROM file_payloads"),
            (generations.len() - removed) as i64,
            "one payload per retained generation of the renamed file"
        );
        // `valid_to <= oldest retained` is unreachable by any retained
        // generation; a range closed later is still read by one of them.
        assert_eq!(
            count_of(
                &inspect,
                &format!("SELECT COUNT(*) FROM edge_rows WHERE valid_to <= {oldest_kept}")
            ),
            0,
            "edge ranges that ended before the retained window must be reclaimed"
        );
        assert_eq!(
            count_of(
                &inspect,
                &format!("SELECT COUNT(*) FROM edge_rows WHERE valid_to > {oldest_kept}")
            ),
            still_readable,
            "ranges still readable by a retained generation must survive"
        );
    }
    // Nothing to prune is a zero, not an error, and deletes nothing.
    let (store, path, generations) = four_generations("b6-prune-noop");
    assert_eq!(store.prune_generations_except_latest(4).unwrap(), 0);
    assert_eq!(store.prune_generations_except_latest(9).unwrap(), 0);
    let inspect = Connection::open(&path).unwrap();
    assert_eq!(
        count_of(&inspect, "SELECT COUNT(*) FROM generations"),
        generations.len() as i64
    );
}

#[test]
fn b6_the_plan_check_is_not_vacuous() {
    let path = scratch_db("b6-plan-detector");
    drop(Store::open(&path).expect("fresh store"));
    let conn = Connection::open(&path).expect("inspect connection");
    let unindexed = plan(&conn, "DELETE FROM dead_reports WHERE symbol_name = ?1");
    assert!(
        unindexed.iter().any(|step| step.contains("SCAN")),
        "a delete on an unindexed column must read as a scan, got {unindexed:?}"
    );
}

fn admission_batch(store: &Store, tag: &str, count: usize) -> Duration {
    let prepared: Vec<_> = (0..count)
        .map(|index| {
            let source = format!("def f_{tag}_{index}():\n    return {index}\n");
            let extraction = extract_file(&format!("pkg/{tag}_{index}.py"), &source);
            (
                CacheKey::for_source(&extraction.language, &source),
                extraction,
            )
        })
        .collect();
    let started = Instant::now();
    for (key, extraction) in &prepared {
        store
            .admit_cached_extraction(key, extraction)
            .expect("admit");
    }
    started.elapsed()
}

fn seed_cache(path: &std::path::Path, rows: i64) {
    let seeder = Connection::open(path).expect("seed connection");
    let payload = "x".repeat(2048);
    seeder.execute_batch("BEGIN").expect("begin");
    {
        let mut insert = seeder
            .prepare(
                "INSERT INTO extraction_cache (content_hash, language, grammar_version, \
                 analyzer_version, payload_json, accessed_at) VALUES (?1, 'seed', 'g', 'a', ?2, 0)",
            )
            .expect("prepare seed insert");
        for row in 0..rows {
            insert
                .execute(rusqlite::params![row, payload])
                .expect("seed row");
        }
    }
    seeder.execute_batch("COMMIT").expect("commit");
}

#[test]
fn b7_admission_cost_does_not_grow_with_the_cache() {
    let path = scratch_db("b7-admission");
    let store = Store::open(&path).expect("store");
    let batch = 200;
    let empty_best = (0..3)
        .map(|round| admission_batch(&store, &format!("empty{round}"), batch))
        .min()
        .expect("three batches");
    seed_cache(&path, 50_000);
    let full_best = (0..5)
        .map(|round| admission_batch(&store, &format!("full{round}"), batch))
        .min()
        .expect("five batches");
    // The cost is only the cost of admission if admission happened: a no-op
    // admit is O(1) too. Every extraction the batches offered is a row, and
    // none of them was diverted to the retry ledger.
    let inspect = Connection::open(&path).expect("inspect connection");
    let count = |sql: &str| -> i64 {
        inspect
            .query_row(sql, [], |row| row.get(0))
            .unwrap_or_else(|error| panic!("{sql}: {error}"))
    };
    assert_eq!(
        count("SELECT COUNT(*) FROM extraction_cache WHERE language != 'seed'"),
        (3 + 5) * batch as i64,
        "every admitted extraction must be a cache row"
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM extraction_retry"),
        0,
        "a clean parse must be admitted, not recorded as a retry"
    );
    // A scan of 50,000 rows of 2 KiB costs orders of magnitude more per
    // admission than a keyed upsert; 8x leaves room for B-tree depth and load.
    assert!(
        full_best < empty_best * 8,
        "admission into a 50k-row cache took {full_best:?} per {batch}, \
         against {empty_best:?} into a near-empty one"
    );
}

#[test]
fn b9_no_primary_key_carries_a_column_its_ordinal_already_determines() {
    let path = scratch_db("b9-primary-keys");
    drop(Store::open(&path).expect("fresh store"));
    let conn = Connection::open(&path).expect("inspect connection");
    let tables: Vec<String> = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND sql IS NOT NULL ORDER BY name",
        )
        .expect("list tables")
        .query_map([], |row| row.get(0))
        .expect("names")
        .collect::<Result<_, _>>()
        .expect("every name reads");

    let mut checked = 0;
    for table in &tables {
        let mut statement = conn
            .prepare(&format!(
                "SELECT name FROM pragma_table_info('{table}') WHERE pk > 0 ORDER BY pk"
            ))
            .expect("table_info");
        let key: Vec<String> = statement
            .query_map([], |row| row.get::<_, String>(0))
            .expect("pk rows")
            .collect::<Result<_, _>>()
            .expect("pk reads");
        if key.iter().any(|column| column == "ordinal") {
            // (generation_id, ordinal) already identifies a row; anything more
            // is the redundant column B9 retired (`payload_hash` in the plan).
            // A dead list is named by the generation that wrote it (v48).
            let owner = match table.as_str() {
                "dead_reports" | "god_node_reports" => "list_id",
                _ => "generation_id",
            };
            assert_eq!(
                key,
                [owner, "ordinal"],
                "{table} primary key carries a redundant column"
            );
            checked += 1;
        }
        // v28's payload-keyed twin of the same rule: a symbol is
        // `(payload_id, ord_in_file)` and nothing else belongs in its key.
        if key.iter().any(|column| column == "ord_in_file") {
            assert_eq!(
                key,
                ["payload_id", "ord_in_file"],
                "{table} primary key carries a redundant column"
            );
            checked += 1;
        }
        assert!(
            !key.iter().any(|column| column == "payload_hash"),
            "{table} keys on payload_hash, which a row's position already determines"
        );
    }
    assert!(
        checked >= 2,
        "B9 must have inspected the ordinal-keyed tables, saw {checked}"
    );
}

/// The statement text of one method of `maintenance.rs`: from its signature to
/// the closing brace at the method's own indentation.
fn method_body<'a>(source: &'a str, signature: &str) -> &'a str {
    let start = source
        .find(signature)
        .unwrap_or_else(|| panic!("maintenance.rs no longer defines `{signature}`"));
    let rest = &source[start..];
    let end = rest
        .find("\n    }\n")
        .unwrap_or_else(|| panic!("`{signature}` has no closing brace"));
    &rest[..end]
}

/// Retention runs `prune_generations_except_latest` with `foreign_keys` off, so
/// the order in which `delete_unreferenced_payloads` retires a payload is no
/// longer enforced by the constraint that used to refuse a wrong one. Pin the
/// order from the schema instead: every table that declares a foreign key to
/// `file_payloads` is either `file_rows`, whose absence is the anti-join that
/// selects the orphans, or a table `delete_payload_rows` clears by `payload_id`
/// before the payload row goes. A new child of `file_payloads` fails here until
/// the retirement learns about it.
#[test]
fn b10_every_child_of_file_payloads_is_cleared_before_the_payload_row() {
    let path = scratch_db("b10-payload-children");
    drop(Store::open(&path).expect("fresh store"));
    let conn = Connection::open(&path).expect("inspect connection");
    let children: Vec<String> = conn
        .prepare(
            "SELECT DISTINCT m.name FROM sqlite_master m, pragma_foreign_key_list(m.name) f
              WHERE m.type = 'table' AND f.\"table\" = 'file_payloads'
              ORDER BY m.name",
        )
        .expect("foreign key children")
        .query_map([], |row| row.get(0))
        .expect("children")
        .collect::<Result<_, _>>()
        .expect("every child reads");
    for expected in [
        "file_rows",
        "literal_rows",
        "payload_nodes",
        "clone_block_rows",
    ] {
        assert!(
            children.iter().any(|child| child == expected),
            "the scan found no `{expected}` among {children:?}; it would pass vacuously"
        );
    }

    let source = include_str!("../src/db/maintenance.rs");
    let clears = method_body(source, "pub(super) fn delete_payload_rows");
    let selects = method_body(source, "pub(super) fn delete_unreferenced_payloads");
    for child in &children {
        if child == "file_rows" {
            assert!(
                selects.contains("NOT IN (SELECT payload_id FROM file_rows)"),
                "a payload named by a `file_rows` range must not be selected for deletion"
            );
        } else {
            assert!(
                clears.contains(&format!("DELETE FROM {child} WHERE payload_id = ?1")),
                "`{child}` references `file_payloads` but `delete_payload_rows` does not clear \
                 it; with foreign keys off during the prune its rows would dangle"
            );
        }
    }
}
