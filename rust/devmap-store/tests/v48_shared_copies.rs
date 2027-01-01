//! Schema 48: what every generation used to copy whole is held once.
//!
//! Attribution buckets are compressed runs on validity ranges, a dead list is
//! shared by the generations that have it, and only the newest analysis document
//! carries its own copy of the list. `generation_dead_symbols` is a view now and
//! `generation_scoped_attribution_buckets` stays, empty; a reader that selects
//! it is refused by the reader floor.

#[path = "support/v45_shape.rs"]
mod v45_shape;

use devmap_analyze::analyze;
use devmap_extract::{extract_file, Extraction};
use devmap_resolve::Resolver;
use devmap_store::{ScopedAttributionBucket, ScopedBucketKey, Store, CURRENT_SCHEMA_VERSION};
use rusqlite::{params, Connection};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

fn scratch(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("devmap-v48-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Two classes that share every method name, so each call in `caller` is an
/// unattributed site, and private functions nobody calls.
fn tree(methods: usize, callers: usize, dead: usize) -> Vec<Extraction> {
    let class = |name: &str| {
        let mut text = format!("class {name}:\n");
        for n in 0..methods {
            text.push_str(&format!("    def ping_{n}(self):\n        return {n}\n"));
        }
        text
    };
    let mut files = vec![
        extract_file("lib/core.py", &format!("{}\n\n{}", class("A"), class("B"))),
        extract_file(
            "lib/dead.py",
            &(0..dead)
                .map(|n| format!("def _unused_{n}():\n    return {n}\n\n\n"))
                .collect::<String>(),
        ),
    ];
    for caller in 0..callers {
        let mut text = format!("def call_{caller}(x):\n");
        for n in 0..methods {
            text.push_str(&format!("    x.ping_{n}()\n"));
        }
        files.push(extract_file(&format!("lib/caller_{caller}.py"), &text));
    }
    files
}

fn commit(store: &Store, extractions: &[Extraction]) -> u32 {
    let mut resolver = Resolver::new();
    resolver.index_extractions(extractions);
    let resolution = resolver.resolve_all(extractions).unwrap();
    let analysis = analyze(extractions, &resolution);
    store
        .save_generation(extractions, &resolution, &analysis)
        .unwrap()
}

type Buckets = BTreeMap<ScopedBucketKey, ScopedAttributionBucket>;

fn buckets(store: &Store, generation: u32) -> Buckets {
    let index = store
        .scoped_attribution_index(generation)
        .unwrap()
        .expect("the fixture has unattributed sites");
    index
        .iter()
        .map(|(key, bucket)| (key.clone(), bucket.clone()))
        .collect()
}

fn rows(conn: &Connection, sql: &str) -> Vec<String> {
    let mut stmt = conn.prepare(sql).unwrap();
    let columns = stmt.column_count();
    let rows = stmt
        .query_map([], |row| {
            Ok((0..columns)
                .map(|at| format!("{:?}", row.get_ref(at).unwrap()))
                .collect::<Vec<_>>()
                .join("|"))
        })
        .unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |row| row.get(0)).unwrap()
}

fn version(db: &Path) -> i32 {
    Connection::open(db)
        .unwrap()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap()
}

/// Everything the moved relations answer, for every generation.
#[derive(Debug, PartialEq)]
struct Answers {
    dead: Vec<String>,
    page: Vec<String>,
    buckets: Vec<(u32, Buckets)>,
    analysis: String,
}

fn answers(db: &Path) -> Answers {
    let store = Store::open(db).unwrap();
    let conn = Connection::open(db).unwrap();
    let generations: Vec<u32> = conn
        .prepare("SELECT id FROM generations ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let dead = rows(&conn, "SELECT * FROM generation_dead_symbols ORDER BY 1, 2");
    assert!(!dead.is_empty(), "the fixture has dead symbols");
    Answers {
        dead,
        page: store
            .dead_page(1000)
            .unwrap()
            .unwrap()
            .rows
            .iter()
            .map(|row| format!("{row:?}"))
            .collect(),
        buckets: generations
            .iter()
            .map(|generation| (*generation, buckets(&store, *generation)))
            .collect(),
        analysis: serde_json::to_string(&store.latest_analysis().unwrap().unwrap()).unwrap(),
    }
}

/// Turn the store at `db` into the one schema 47 would have written: one JSON
/// row per bucket and generation, a flat dead table, and the dead list in every
/// analysis document.
fn reduce_to_v47(db: &Path) {
    let held: Vec<(u32, Buckets)> = answers(db).buckets;
    let dead_json = {
        let store = Store::open(db).unwrap();
        let analysis = store.latest_analysis().unwrap().unwrap();
        serde_json::to_string(&analysis.dead_symbols).unwrap()
    };
    let conn = Connection::open(db).unwrap();
    conn.execute_batch(v45_shape::REDUCE_V48_TO_V47).unwrap();
    let mut insert = conn
        .prepare(
            "INSERT INTO generation_scoped_attribution_buckets VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .unwrap();
    conn.execute_batch("BEGIN").unwrap();
    for (generation, buckets) in &held {
        for (key, bucket) in buckets {
            insert
                .execute(params![
                    generation,
                    key.scope_kind.as_str(),
                    key.scope_id,
                    key.callee_name,
                    serde_json::to_string(&bucket.sites).unwrap(),
                    bucket.overflow_count,
                ])
                .unwrap();
        }
    }
    conn.execute(
        "UPDATE generations SET analysis_json = json_set(analysis_json, '$.dead_symbols', json(?1))",
        params![dead_json],
    )
    .unwrap();
    conn.execute_batch("COMMIT;").unwrap();
    assert_eq!(version(db), 47);
}

#[test]
fn a_v47_store_migrates_to_the_store_a_fresh_build_writes() {
    let dir = scratch("migrate");
    let db = dir.join("store.sqlite");
    let never = dir.join("never-migrated.sqlite");
    let trees = [tree(6, 3, 4), tree(7, 3, 4), tree(7, 4, 5)];
    for path in [&db, &never] {
        let store = Store::open(path).unwrap();
        for tree in &trees[..2] {
            commit(&store, tree);
        }
    }
    let fresh = answers(&never);
    reduce_to_v47(&db);
    drop(Store::open(&db).unwrap());
    assert_eq!(version(&db), CURRENT_SCHEMA_VERSION);
    assert_eq!(answers(&db), fresh);
    let conn = Connection::open(&db).unwrap();
    assert_eq!(rows(&conn, "PRAGMA integrity_check"), ["Text([111, 107])"]);
    assert!(rows(&conn, "PRAGMA foreign_key_check").is_empty());
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM generation_scoped_attribution_buckets"
        ),
        0
    );
    assert_eq!(
        rows(
            &conn,
            "SELECT id, json_type(analysis_json, '$.dead_symbols') IS NULL FROM generations"
        ),
        ["Integer(1)|Integer(1)", "Integer(2)|Integer(1)"],
        "schema 50 strips dead_symbols from every generation including the newest"
    );
    drop(conn);

    // The writer goes on from it as from one that never migrated, and a cold
    // build of the last tree agrees with both.
    for path in [&db, &never] {
        let store = Store::open(path).unwrap();
        commit(&store, &trees[2]);
        store.prune_generations_except_latest(2).unwrap();
    }
    let went_on = answers(&db);
    assert_eq!(went_on, answers(&never));
    let cold = dir.join("cold.sqlite");
    let generation = commit(&Store::open(&cold).unwrap(), &trees[2]);
    let cold = answers(&cold);
    assert_eq!(went_on.page, cold.page);
    assert_eq!(went_on.analysis, cold.analysis);
    assert_eq!(went_on.buckets.last().unwrap().1, cold.buckets[0].1);
    assert_eq!(generation, 1);
    let _ = fs::remove_dir_all(&dir);
}

/// A v43 to v47 reader selects the attribution buckets from a table that v48
/// leaves empty, and takes an empty table for a store older than v43: it answers
/// by name alone and drops the caveats the buckets carry, without an error. So
/// the store has to tell such a reader to stay out, however it came to be v48.
#[test]
fn a_reader_that_would_miss_the_buckets_is_told_to_stay_out() {
    let dir = scratch("floor");
    let fresh = dir.join("fresh.sqlite");
    commit(&Store::open(&fresh).unwrap(), &tree(6, 3, 4));

    let migrated = dir.join("migrated.sqlite");
    commit(&Store::open(&migrated).unwrap(), &tree(6, 3, 4));
    reduce_to_v47(&migrated);
    let old_rows = "SELECT COUNT(*) FROM generation_scoped_attribution_buckets";
    assert!(
        count(&Connection::open(&migrated).unwrap(), old_rows) > 0,
        "a v47 store holds what its reader selects"
    );
    drop(Store::open(&migrated).unwrap());

    // A v48 store from a build that still recorded the floor of v47.
    let restamped = dir.join("restamped.sqlite");
    commit(&Store::open(&restamped).unwrap(), &tree(6, 3, 4));
    Connection::open(&restamped)
        .unwrap()
        .execute("UPDATE reader_compat SET min_reader_schema = 30", [])
        .unwrap();
    drop(Store::open(&restamped).unwrap());

    for db in [&fresh, &migrated, &restamped] {
        let conn = Connection::open(db).unwrap();
        assert_eq!(version(db), CURRENT_SCHEMA_VERSION);
        assert!(count(&conn, "SELECT COUNT(*) FROM attribution_chunks") > 0);
        assert_eq!(count(&conn, old_rows), 0, "{}", db.display());
        let floor = count(&conn, "SELECT min_reader_schema FROM reader_compat");
        assert!(
            floor >= 48,
            "{}: floor {floor} admits a reader that finds no buckets",
            db.display()
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

/// The relations keep one copy, whichever generation is asked, and a retained
/// generation keeps it after the one that wrote it is gone.
#[test]
fn a_build_that_changes_no_verdict_writes_no_list_and_no_run() {
    let dir = scratch("shared");
    let db = dir.join("store.sqlite");
    let store = Store::open(&db).unwrap();
    let same = tree(6, 3, 4);
    commit(&store, &same);
    let conn = Connection::open(&db).unwrap();
    let held = || {
        (
            count(&conn, "SELECT COUNT(*) FROM dead_reports"),
            count(&conn, "SELECT COUNT(*) FROM attribution_chunks"),
        )
    };
    let first = held();
    assert!(first.0 > 0 && first.1 > 0);
    for _ in 0..3 {
        commit(&store, &same);
    }
    assert_eq!(held(), first, "an unchanged tree wrote rows again");
    assert_eq!(
        count(&conn, "SELECT COUNT(DISTINCT list_id) FROM dead_lists"),
        1
    );
    let before = buckets(&store, 4);

    store.prune_generations_except_latest(1).unwrap();
    assert_eq!(
        held(),
        first,
        "the list outlives the generation that wrote it"
    );
    assert_eq!(buckets(&store, 4), before);
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM generation_dead_symbols WHERE generation_id = 4"
        ),
        first.0
    );

    // A list and the runs nothing names any more go with the generation.
    let other = commit(&store, &tree(2, 1, 1));
    store.prune_generations_except_latest(1).unwrap();
    assert_eq!(
        rows(&conn, "SELECT DISTINCT list_id FROM dead_reports"),
        [format!("Integer({other})")]
    );
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM attribution_chunks WHERE valid_to IS NOT NULL"
        ),
        0
    );
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM dead_labels WHERE id NOT IN (
                 SELECT exemption_reason_id FROM dead_reports WHERE exemption_reason_id IS NOT NULL
                 UNION SELECT evidence_path_id FROM dead_reports WHERE evidence_path_id IS NOT NULL
                 UNION SELECT test_reachability_id FROM dead_reports
                        WHERE test_reachability_id IS NOT NULL)"
        ),
        0
    );
    let _ = fs::remove_dir_all(&dir);
}

/// A pinned baseline keeps its own runs and not those of the builds since, which
/// would otherwise add up for as long as it is pinned.
#[test]
fn a_pinned_baseline_does_not_hold_the_runs_of_pruned_generations() {
    let dir = scratch("pinned");
    let db = dir.join("store.sqlite");
    let store = Store::open(&db).unwrap();
    let conn = Connection::open(&db).unwrap();
    let base = commit(&store, &tree(6, 3, 4));
    conn.execute(
        "UPDATE generations SET head_sha = 'base' WHERE id = ?1",
        params![base],
    )
    .unwrap();
    let pinned = buckets(&store, base);
    for methods in 7..17 {
        let latest = commit(&store, &tree(methods, 3, 4));
        store.prune_generations_keeping(1, &["base"]).unwrap();
        assert_eq!(buckets(&store, base), pinned);
        assert!(!buckets(&store, latest).is_empty());
        assert_eq!(
            count(
                &conn,
                "SELECT COUNT(*) FROM attribution_chunks c WHERE NOT EXISTS (
                     SELECT 1 FROM generations g WHERE g.id >= c.valid_from
                        AND (c.valid_to IS NULL OR g.id < c.valid_to))"
            ),
            0,
            "runs no retained generation can see, after generation {latest}"
        );
    }
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM generations"), 2);
    let _ = fs::remove_dir_all(&dir);
}

/// Every generation of a chain of edits answers as a cold store of its tree.
#[test]
fn each_edit_in_a_chain_reads_back_as_a_cold_build_of_its_tree() {
    let dir = scratch("chain");
    let db = dir.join("store.sqlite");
    let store = Store::open(&db).unwrap();
    let trees = [
        tree(6, 3, 4),
        tree(6, 3, 5),
        tree(6, 2, 5),
        tree(300, 2, 5),
        tree(299, 2, 5),
        tree(299, 2, 2),
        tree(6, 3, 4),
    ];
    let generations: Vec<u32> = trees.iter().map(|tree| commit(&store, tree)).collect();
    let conn = Connection::open(&db).unwrap();
    for (at, (tree, generation)) in trees.iter().zip(&generations).enumerate() {
        let path = dir.join(format!("cold-{at}.sqlite"));
        let cold = Store::open(&path).unwrap();
        let cold_generation = commit(&cold, tree);
        let expected = buckets(&cold, cold_generation);
        assert_eq!(buckets(&store, *generation), expected, "tree {at}");
        let keys: Vec<ScopedBucketKey> = expected.keys().cloned().collect();
        assert_eq!(
            store
                .scoped_attribution_buckets(*generation, &keys)
                .unwrap(),
            Some(expected),
            "tree {at}, by key"
        );
        let dead = |conn: &Connection, generation: u32| {
            rows(
                conn,
                &format!(
                    "SELECT ordinal, file_path, symbol_name, confidence, is_exempt,
                            exemption_reason, evidence_sites, evidence_path, evidence_byte,
                            test_reachability, test_caller_count
                       FROM generation_dead_symbols WHERE generation_id = {generation}
                      ORDER BY ordinal"
                ),
            )
        };
        assert_eq!(
            dead(&conn, *generation),
            dead(&Connection::open(&path).unwrap(), cold_generation),
            "tree {at}, dead rows"
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

/// A reader compares the text of each view it declares with the store's, and
/// refuses the store on any difference. The floor keeps a v47 reader out of the
/// stores this build writes, but a v48 store that an earlier build stamped with a
/// floor of 30 admits it until a writer opens that store again. So no view schema
/// 47 declared may change, and `generation_dead_symbols` answers as the table did.
#[test]
fn no_view_of_schema_47_changed_its_text() {
    let conn = Connection::open_in_memory().unwrap();
    for batch in devmap_store::schema::FRESH_SCHEMA_BATCHES {
        conn.execute_batch(batch).unwrap();
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut names = Vec::new();
    let mut stmt = conn
        .prepare("SELECT name, sql FROM sqlite_schema WHERE type = 'view' ORDER BY name")
        .unwrap();
    let mut rows = stmt.query([]).unwrap();
    while let Some(row) = rows.next().unwrap() {
        let name: String = row.get(0).unwrap();
        if matches!(
            name.as_str(),
            "generation_dead_symbols" | "generation_god_nodes"
        ) {
            continue;
        }
        let sql: String = row.get(1).unwrap();
        for word in [name.as_str()].into_iter().chain(sql.split_whitespace()) {
            for byte in word.bytes().chain([0]) {
                hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        names.push(name);
    }
    assert_eq!(names.len(), VIEWS_OF_SCHEMA_47, "{names:?}");
    assert_eq!(
        hash, DIGEST_OF_SCHEMA_47_VIEWS,
        "a view readers compare has other text: they would refuse this store"
    );
}

/// Taken from a store a schema 47 binary wrote, by the loop above.
const VIEWS_OF_SCHEMA_47: usize = 13;
const DIGEST_OF_SCHEMA_47_VIEWS: u64 = 0xfc89_c17f_0958_c0e6;

const UPGRADE_DB: &str = "DEVMAP_V48_UPGRADE_DB";

/// The child of the interrupted-upgrade test: a process, so that a kill leaves
/// SQLite's recovery and not Rust's destructors.
#[test]
#[ignore = "child process for the interrupted-upgrade test in this file"]
fn upgrading_process() {
    if let Some(db) = std::env::var_os(UPGRADE_DB) {
        drop(Store::open(Path::new(&db)).unwrap());
    }
}

/// A v47 store whose upgrade writes megabytes.
fn large_v47_store(db: &Path) -> Answers {
    {
        let store = Store::open(db).unwrap();
        commit(&store, &tree(400, 12, 3000));
    }
    let before = answers(db);
    reduce_to_v47(db);
    before
}

#[test]
fn an_upgrade_killed_halfway_leaves_the_v47_store_whole() {
    let dir = scratch("killed");
    let original = dir.join("v47.sqlite");
    let before = large_v47_store(&original);
    let mut halfway = 0;
    // An upgrade can finish before the kill arrives; that attempt shows nothing.
    for attempt in 0..60 {
        if halfway == 3 {
            break;
        }
        let db = dir.join(format!("store-{attempt}.sqlite"));
        let log = dir.join(format!("store-{attempt}.sqlite-wal"));
        fs::copy(&original, &db).unwrap();
        let logged = || fs::metadata(&log).map_or(0, |meta| meta.len());
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "upgrading_process", "--ignored"])
            .env(UPGRADE_DB, &db)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while logged() < 64 * 1024 && child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "the upgrade wrote nothing");
            std::thread::sleep(Duration::from_micros(50));
        }
        let _ = child.kill();
        child.wait().unwrap();
        if logged() == 0 || version(&db) != 47 {
            continue;
        }
        halfway += 1;
        let conn = Connection::open(&db).unwrap();
        assert!(
            count(
                &conn,
                "SELECT COUNT(*) FROM generation_scoped_attribution_buckets"
            ) > 0
        );
        drop(conn);
        assert_eq!(answers(&db), before, "the next open finishes the upgrade");
        assert_eq!(version(&db), CURRENT_SCHEMA_VERSION);
        let bytes = |path: &Path| fs::metadata(path).unwrap().len();
        let (now, was) = (bytes(&db), bytes(&original));
        assert!(now < was, "the upgraded store takes {now} bytes, not {was}");
    }
    assert_eq!(halfway, 3, "no kill landed while the upgrade was writing");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn concurrent_openers_of_a_v47_store_all_open_the_same_v48_store() {
    let dir = scratch("race");
    let original = dir.join("v47.sqlite");
    {
        let store = Store::open(&original).unwrap();
        commit(&store, &tree(40, 4, 60));
    }
    let before = answers(&original);
    reduce_to_v47(&original);
    for round in 0..20 {
        let db = dir.join(format!("store-{round}.sqlite"));
        fs::copy(&original, &db).unwrap();
        let start = Arc::new(Barrier::new(8));
        let openers: Vec<_> = (0..8)
            .map(|_| {
                let (db, start) = (db.clone(), Arc::clone(&start));
                std::thread::spawn(move || {
                    start.wait();
                    Store::open(&db)
                        .map(drop)
                        .map_err(|error| error.to_string())
                })
            })
            .collect();
        for opener in openers {
            assert_eq!(opener.join().unwrap(), Ok(()), "round {round}");
        }
        assert_eq!(answers(&db), before, "round {round}");
    }
    let _ = fs::remove_dir_all(&dir);
}

/// A generation whose rows did not decode at v47 was answered from the ledger,
/// and still is; the others keep theirs.
#[test]
fn a_generation_with_an_unreadable_bucket_migrates_without_buckets() {
    let dir = scratch("unreadable");
    let db = dir.join("store.sqlite");
    {
        let store = Store::open(&db).unwrap();
        commit(&store, &tree(6, 3, 4));
        commit(&store, &tree(7, 3, 4));
    }
    let second = answers(&db).buckets.remove(1).1;
    reduce_to_v47(&db);
    Connection::open(&db)
        .unwrap()
        .execute(
            "UPDATE generation_scoped_attribution_buckets SET sites_json = '[{'
              WHERE generation_id = 1 AND scope_kind = 'file'",
            [],
        )
        .unwrap();
    let store = Store::open(&db).unwrap();
    assert!(store.scoped_attribution_index(1).unwrap().is_none());
    assert_eq!(buckets(&store, 2), second);
    let _ = fs::remove_dir_all(&dir);
}

/// Schema 50 omits `dead_symbols` from `generations.analysis_json` for every
/// generation (including the latest), hydrates `latest_analysis().dead_symbols`
/// in ordinal order from `generation_dead_symbols`, handles empty dead-symbol
/// generations, preserves legacy inline `dead_symbols` when present, and strips
/// existing schema 49 rows on upgrade.
#[test]
fn v50_omits_dead_symbols_from_analysis_json_and_hydrates_latest_analysis_with_parity() {
    let dir = scratch("v50-dead-parity");
    let db = dir.join("store.sqlite");
    let store = Store::open(&db).unwrap();

    // 1. Fresh schema 50 build with dead symbols: `analysis_json` must omit
    //    `$.dead_symbols` even for the latest generation.
    let files = tree(6, 3, 5);
    let mut resolver = Resolver::new();
    resolver.index_extractions(&files);
    let resolution = resolver.resolve_all(&files).unwrap();
    let original_analysis = analyze(&files, &resolution);
    assert!(
        !original_analysis.dead_symbols.is_empty(),
        "fixture must produce dead symbols"
    );
    let gen_id = store
        .save_generation(&files, &resolution, &original_analysis)
        .unwrap();

    let conn = Connection::open(&db).unwrap();
    let dead_type: Option<String> = conn
        .query_row(
            "SELECT json_type(analysis_json, '$.dead_symbols') FROM generations WHERE id = ?1",
            params![gen_id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        dead_type.is_none(),
        "latest generation analysis_json must omit $.dead_symbols, got {dead_type:?}"
    );

    // 2. `latest_analysis().dead_symbols` preserves original analyzer ordinal
    //    order and matches `latest_dead_symbols()` as a multiset.
    let hydrated = store.latest_analysis().unwrap().unwrap();
    assert_eq!(
        hydrated.dead_symbols.len(),
        original_analysis.dead_symbols.len()
    );
    let key = |d: &devmap_analyze::DeadSymbolReport| {
        (
            d.file_path.clone(),
            d.symbol_name.clone(),
            (d.confidence * 1000.0).round() as i64,
            d.is_exempt,
            d.exemption_reason.clone(),
            d.evidence
                .as_ref()
                .map(|e| (e.sites, e.first_path.clone(), e.first_byte)),
            d.test_reachability.map(|r| r.as_str().to_string()),
            d.test_caller_count,
        )
    };
    let original_order: Vec<_> = original_analysis.dead_symbols.iter().map(key).collect();
    let hydrated_order: Vec<_> = hydrated.dead_symbols.iter().map(key).collect();
    assert_eq!(
        hydrated_order, original_order,
        "hydrated dead_symbols must preserve original analyzer ordinal order"
    );

    let mut from_analysis = hydrated_order.clone();
    let mut from_table: Vec<_> = store
        .latest_dead_symbols()
        .unwrap()
        .iter()
        .map(key)
        .collect();
    from_analysis.sort();
    from_table.sort();
    assert_eq!(
        from_analysis, from_table,
        "latest_analysis().dead_symbols must match latest_dead_symbols()"
    );

    // 3. Schema 49 store with inline `dead_symbols` upgrades to schema 50,
    //    reclaiming `$.dead_symbols` while preserving `latest_analysis()`.
    let v49_db = dir.join("v49.sqlite");
    fs::copy(&db, &v49_db).unwrap();
    {
        let v49_conn = Connection::open(&v49_db).unwrap();
        let inline_json = serde_json::to_string(&original_analysis.dead_symbols).unwrap();
        v49_conn
            .execute(
                "UPDATE generations SET analysis_json = json_set(analysis_json, '$.dead_symbols', json(?1))",
                params![inline_json],
            )
            .unwrap();
        v49_conn
            .execute_batch(
                "UPDATE reader_compat SET min_reader_schema = 48;
                 PRAGMA user_version = 49;",
            )
            .unwrap();
    }
    {
        let upgraded = Store::open(&v49_db).unwrap();
        assert_eq!(version(&v49_db), CURRENT_SCHEMA_VERSION);
        let v49_conn = Connection::open(&v49_db).unwrap();
        let after_type: Option<String> = v49_conn
            .query_row(
                "SELECT json_type(analysis_json, '$.dead_symbols') FROM generations WHERE id = ?1",
                params![gen_id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            after_type.is_none(),
            "migrate_to_v50 must strip $.dead_symbols from latest generation"
        );
        let floor: i32 = v49_conn
            .query_row("SELECT min_reader_schema FROM reader_compat", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(floor, 50);
        let upgraded_order: Vec<_> = upgraded
            .latest_analysis()
            .unwrap()
            .unwrap()
            .dead_symbols
            .iter()
            .map(key)
            .collect();
        assert_eq!(upgraded_order, original_order);
    }

    // 4. Legacy inline `dead_symbols` in `analysis_json` is preserved when present.
    {
        let legacy_db = dir.join("legacy-inline.sqlite");
        fs::copy(&db, &legacy_db).unwrap();
        let legacy_conn = Connection::open(&legacy_db).unwrap();
        let inline_one = vec![original_analysis.dead_symbols[0].clone()];
        let inline_json = serde_json::to_string(&inline_one).unwrap();
        legacy_conn
            .execute(
                "UPDATE generations SET analysis_json = json_set(analysis_json, '$.dead_symbols', json(?1))
                  WHERE id = ?2",
                params![inline_json, gen_id],
            )
            .unwrap();
        drop(legacy_conn);
        let ro = Store::open_read_only(&legacy_db).unwrap();
        let read_back = ro.latest_analysis().unwrap().unwrap();
        assert_eq!(read_back.dead_symbols.len(), 1);
        assert_eq!(key(&read_back.dead_symbols[0]), original_order[0]);
    }

    // 5. Zero-dead-symbol generation (no `dead_lists` row) hydrates an empty Vec.
    let empty_gen = commit(&store, &[]);
    assert_eq!(
        count(
            &conn,
            &format!("SELECT COUNT(*) FROM dead_lists WHERE generation_id = {empty_gen}")
        ),
        0
    );
    let empty_analysis = store.latest_analysis().unwrap().unwrap();
    assert!(empty_analysis.dead_symbols.is_empty());

    let _ = fs::remove_dir_all(&dir);
}
