//! Schema v47, third part: what a generation used to copy whole is stored once.
//!
//! Dead lists on `dead_reports`, clone blocks on `clone_block_sites`,
//! attribution buckets on `attribution_chunks`, and the dead list in the newest
//! analysis document only. As for the rest of v47, each test states what the
//! store now holds and that every reader still gets what the writer was given.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_analyze::model::{AnalysisDisclosure, AnalysisSummary};
use devmap_analyze::{analyze, TestReachability};
use devmap_extract::model::Extraction;
use devmap_extract::{extract_file, PackageBoundary, PackageManifestSet};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, ScopedAttributionBucket, ScopedBucketKey, Store};
use rusqlite::{params, Connection};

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

/// Two files with dead code, unattributed calls and compound blocks. `tag`
/// names one method, one dead function and one unattributed call, so two
/// generations with different tags share part of every relation.
fn sources(tag: &str) -> Vec<Extraction> {
    let body = "    total = 0\n    for item in items:\n        if item > 3 and item < 90:\n            total = total + item * 2\n        else:\n            total = total - item\n    return total\n";
    vec![
        extract_file(
            "packages/alpha/core.py",
            &format!(
                "class A:\n    def ping(self):\n        return 1\n    def pong_{tag}(self):\n        return 1\n\
                 class B:\n    def ping(self):\n        return 2\n    def pong_{tag}(self):\n        return 2\n\
                 def sum_up(items):\n{body}\ndef dead_{tag}():\n    return 5\n"
            ),
        ),
        extract_file(
            "packages/alpha/caller.py",
            &format!(
                "def call_it(x):\n    x.pong_{tag}()\n    return x.ping()\n\ndef add_up(items):\n{body}"
            ),
        ),
    ]
}

fn save(store: &Store, tag: &str) -> (u32, AnalysisSummary, Vec<Extraction>) {
    let extractions = sources(tag);
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let mut analysis = analyze(&extractions, &resolution);
    assert!(analysis.dead_symbols.len() > 1, "the fixture has dead code");
    // Every nullable column of a dead row, on one row.
    let dead = &mut analysis.dead_symbols[0];
    dead.exemption_reason = Some(format!("because {tag}"));
    dead.test_reachability = Some(TestReachability::TestedOnly);
    dead.test_caller_count = Some(3);
    dead.evidence = Some(devmap_analyze::model::DeadEvidence {
        sites: 2,
        first_path: Some("packages/alpha/caller.py".to_string()),
        first_byte: Some(17),
        first_line: None,
    });
    let opts = GenerationWriteOpts {
        package_manifests: Some(PackageManifestSet::from_packages(vec![PackageBoundary {
            package_id: "alpha".to_string(),
            name: "alpha".to_string(),
            ecosystem: "python".to_string(),
            root_dir: "packages/alpha".to_string(),
            manifest_path: "packages/alpha/pyproject.toml".to_string(),
            is_root: false,
            member_prefixes: vec!["packages/alpha".to_string()],
            dependencies: Vec::new(),
        }])),
        ..Default::default()
    };
    let generation = store
        .save_generation_with_opts(&extractions, &resolution, &analysis, opts)
        .unwrap();
    (generation, analysis, extractions)
}

fn count(db: &Path, sql: &str) -> i64 {
    Connection::open(db)
        .unwrap()
        .query_row(sql, [], |row| row.get(0))
        .unwrap()
}

/// Every row of `sql`, each value in SQLite's own literal form.
fn rows(db: &Path, sql: &str) -> Vec<Vec<rusqlite::types::Value>> {
    let conn = Connection::open(db).unwrap();
    let mut stmt = conn.prepare(sql).unwrap();
    let width = stmt.column_count();
    let found = stmt
        .query_map([], |row| (0..width).map(|i| row.get(i)).collect())
        .unwrap();
    found.collect::<Result<_, _>>().unwrap()
}

const DEAD_VIEW: &str = "SELECT generation_id, ordinal, file_path, symbol_name, confidence,
        is_exempt, exemption_reason, evidence_sites, evidence_path, evidence_byte,
        test_reachability, test_caller_count
   FROM generation_dead_symbols ORDER BY generation_id, ordinal";
const BLOCK_VIEW: &str = "SELECT * FROM payload_clone_blocks ORDER BY payload_id, ord_in_file";

fn buckets(store: &Store, generation: u32) -> BTreeMap<ScopedBucketKey, ScopedAttributionBucket> {
    store
        .scoped_attribution_index(generation)
        .unwrap()
        .expect("the generation has buckets")
        .iter()
        .map(|(key, bucket)| (key.clone(), bucket.clone()))
        .collect()
}

#[test]
fn the_views_hand_back_the_rows_the_writer_was_given() {
    let dir = tmp_dir("v47-copies");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();
    let (_, analysis, extractions) = save(&store, "a");

    let conn = Connection::open(&db).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT file_path, symbol_name, is_exempt, exemption_reason, evidence_sites,
                    evidence_path, evidence_byte, test_reachability, test_caller_count
               FROM generation_dead_symbols ORDER BY ordinal",
        )
        .unwrap();
    let mut stored = stmt.query([]).unwrap();
    for dead in &analysis.dead_symbols {
        let row = stored.next().unwrap().expect("one row per dead symbol");
        let evidence = dead.evidence.as_ref();
        assert_eq!(row.get::<_, String>(0).unwrap(), dead.file_path);
        assert_eq!(row.get::<_, String>(1).unwrap(), dead.symbol_name);
        assert_eq!(row.get::<_, bool>(2).unwrap(), dead.is_exempt);
        assert_eq!(
            row.get::<_, Option<String>>(3).unwrap(),
            dead.exemption_reason
        );
        assert_eq!(
            row.get::<_, Option<u32>>(4).unwrap(),
            evidence.map(|e| e.sites)
        );
        assert_eq!(
            row.get::<_, Option<String>>(5).unwrap(),
            evidence.and_then(|e| e.first_path.clone())
        );
        assert_eq!(
            row.get::<_, Option<u32>>(6).unwrap(),
            evidence.and_then(|e| e.first_byte)
        );
        assert_eq!(
            row.get::<_, Option<String>>(7).unwrap().as_deref(),
            dead.test_reachability.map(|r| r.as_str())
        );
        assert_eq!(
            row.get::<_, Option<u32>>(8).unwrap(),
            dead.test_caller_count
        );
    }
    assert!(stored.next().unwrap().is_none());

    let blocks: Vec<_> = extractions.iter().flat_map(|e| &e.clone_blocks).collect();
    assert!(!blocks.is_empty(), "the fixture has compound blocks");
    let read = store.latest_clone_block_candidates().unwrap();
    assert_eq!(read.len(), blocks.len());
    for (read, block) in read.iter().zip(&blocks) {
        assert_eq!(read.symbol_name, block.owner_name);
        assert_eq!(read.qualified_name, block.owner_qualified_name);
        assert_eq!(read.block_kind.as_deref(), Some(block.block_kind.as_str()));
        assert_eq!(
            (read.exact, read.structural),
            (block.exact, block.structural)
        );
        assert_eq!(read.nodes, block.nodes);
        assert_eq!(read.sketch, block.sketch);
        assert_eq!(
            (read.span_start, read.span_end),
            (block.span.start_byte, block.span.end_byte)
        );
    }
    // The view a v37..v46 reader selects from says the same.
    let viewed: Vec<(String, String, String)> = conn
        .prepare(
            "SELECT owner_name, owner_qualified_name, block_kind
               FROM payload_clone_blocks ORDER BY payload_id, ord_in_file",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let wanted: Vec<_> = blocks
        .iter()
        .map(|b| {
            (
                b.owner_name.clone(),
                b.owner_qualified_name.clone(),
                b.block_kind.clone(),
            )
        })
        .collect();
    assert_eq!(viewed, wanted);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_generation_that_changes_nothing_adds_no_bucket_and_no_document_copy() {
    let dir = tmp_dir("v47-copies-same");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();
    let (first, ..) = save(&store, "a");
    let runs = count(&db, "SELECT COUNT(*) FROM attribution_chunks");
    assert!(runs > 0);
    let wanted = buckets(&store, first);
    let (second, analysis, _) = save(&store, "a");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM attribution_chunks"), runs);
    assert_eq!(buckets(&store, second), wanted);
    let reopened = Store::open_read_only(&db).unwrap();
    assert_eq!(buckets(&reopened, first), wanted);

    // The newest document is the whole summary; the one before gave up its list,
    // and does not pass for a summary with no dead code.
    let latest = store.latest_analysis().unwrap().unwrap();
    assert_eq!(
        serde_json::to_value(&latest.dead_symbols).unwrap(),
        serde_json::to_value(&analysis.dead_symbols).unwrap()
    );
    let superseded: String = Connection::open(&db)
        .unwrap()
        .query_row(
            "SELECT analysis_json FROM generations WHERE id = ?1",
            [first],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!superseded.contains("dead_symbols"));
    assert!(serde_json::from_str::<AnalysisSummary>(&superseded).is_err());
    assert!(serde_json::from_str::<AnalysisDisclosure>(&superseded).is_ok());

    // An edit is read back at both generations.
    let (third, ..) = save(&store, "b");
    assert_ne!(buckets(&store, third), wanted);
    let reopened = Store::open_read_only(&db).unwrap();
    assert_eq!(buckets(&reopened, second), wanted);
    let _ = fs::remove_dir_all(&dir);
}

/// A field added to `AnalysisDisclosure` and not to the stored extract would
/// read as "not recorded" for every search.
#[test]
fn the_stored_disclosure_reads_as_the_document_does() {
    let dir = tmp_dir("v47-disclosure");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();
    let mut extractions = sources("a");
    // A file whose parse failed, so the status and its causes are not defaults.
    extractions.push(extract_file("packages/alpha/bad.py", "def (:\n"));
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let mut analysis = analyze(&extractions, &resolution);
    if analysis.partial_causes.is_none() {
        analysis.partial_causes = Some(devmap_analyze::model::PartialCauses {
            parse_failed: 1,
            ..Default::default()
        });
    }
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();
    let conn = Connection::open(&db).unwrap();
    let (document, disclosure, clusters, stored_clusters, unwired, stored_unwired): (
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
    ) = conn
        .query_row(
            "SELECT g.analysis_json, m.disclosure_json,
                    json_extract(g.analysis_json, '$.dead_clusters'), m.dead_clusters_json,
                    json_extract(g.analysis_json, '$.unwired'), m.unwired_json
               FROM generations g JOIN generation_analysis_meta m ON m.generation_id = g.id",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .unwrap();
    let from_document: AnalysisDisclosure = serde_json::from_str(&document).unwrap();
    let from_extract: AnalysisDisclosure = serde_json::from_str(&disclosure).unwrap();
    assert!(from_document.partial_causes.is_some());
    assert!(from_document.unresolved_calls.is_some());
    assert_eq!(format!("{from_extract:?}"), format!("{from_document:?}"));
    let value = |json: &str| serde_json::from_str::<serde_json::Value>(json).unwrap();
    assert_eq!(value(&stored_clusters), value(&clusters));
    assert_eq!(
        stored_unwired.as_deref().map(value),
        unwired.as_deref().map(value)
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_v45_store_migrates_and_reads_the_same() {
    let dir = tmp_dir("v47-copies-migrate");
    let db = dir.join("devmap.sqlite");
    let mut wanted = BTreeMap::new();
    {
        let store = Store::open(&db).unwrap();
        for tag in ["a", "b", "b"] {
            let (generation, ..) = save(&store, tag);
            wanted.insert(generation, buckets(&store, generation));
        }
    }
    let (dead, blocks) = (rows(&db, DEAD_VIEW), rows(&db, BLOCK_VIEW));
    assert!(dead.len() > 3 && !blocks.is_empty());
    let summary = |db: &Path| {
        let store = Store::open_read_only(db).unwrap();
        serde_json::to_value(store.latest_analysis().unwrap().unwrap()).unwrap()
    };
    let latest = summary(&db);

    // Back to what a v45 binary wrote: text on every row, a JSON bucket row per
    // generation, and a dead list in the older documents too.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        conn.execute_batch(v27_shape::REDUCE_V47_TO_V46).unwrap();
        for (generation, buckets) in &wanted {
            for (key, bucket) in buckets {
                conn.execute(
                    "INSERT INTO generation_scoped_attribution_buckets VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        generation,
                        key.scope_kind.as_str(),
                        key.scope_id,
                        key.callee_name,
                        serde_json::to_string(&bucket.sites).unwrap(),
                        bucket.overflow_count
                    ],
                )
                .unwrap();
            }
        }
        conn.execute_batch(
            "UPDATE generations SET analysis_json = json_set(analysis_json, '$.dead_symbols',
                 json((SELECT json_extract(l.analysis_json, '$.dead_symbols') FROM generations l
                   WHERE l.id = (SELECT MAX(id) FROM generations))));
             ALTER TABLE generation_analysis_meta DROP COLUMN disclosure_json;
             ALTER TABLE generation_analysis_meta DROP COLUMN dead_clusters_json;
             ALTER TABLE generation_analysis_meta DROP COLUMN unwired_json;
             PRAGMA user_version = 45;",
        )
        .unwrap();
        let tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name IN
                     ('attribution_chunks', 'dead_reports', 'dead_lists', 'dead_labels',
                      'clone_block_sites', 'clone_block_kinds')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tables, 0);
    }
    assert_eq!(rows(&db, DEAD_VIEW), dead);

    let store = Store::open(&db).expect("a v45 store must migrate and open");
    assert_eq!(count(&db, "PRAGMA user_version"), 47);
    assert_eq!(rows(&db, DEAD_VIEW), dead);
    assert_eq!(rows(&db, BLOCK_VIEW), blocks);
    for (generation, buckets_then) in &wanted {
        assert_eq!(&buckets(&store, *generation), buckets_then);
    }
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM generation_scoped_attribution_buckets"
        ),
        0
    );
    // The store walked the v46 rung on its way here, which keeps the buckets
    // as sets behind a view of the old name. v47 holds them as runs: the two
    // set tables are gone and the old name is an empty table again.
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM sqlite_master
              WHERE name IN ('attribution_bucket_rows', 'generation_attribution_sets')"
        ),
        0
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM sqlite_master
              WHERE name = 'generation_scoped_attribution_buckets' AND type = 'table'"
        ),
        1
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM generations
              WHERE json_type(analysis_json, '$.dead_symbols') IS NOT NULL"
        ),
        1,
        "only the newest document keeps its dead list"
    );
    assert_eq!(summary(&db), latest);
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM pragma_foreign_key_check"),
        0
    );
    // The migrated runs are the ones a build writes: the next one keeps them.
    let runs = count(&db, "SELECT COUNT(*) FROM attribution_chunks");
    save(&store, "b");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM attribution_chunks"), runs);
    let _ = fs::remove_dir_all(&dir);
}

/// A store that stopped at v46 keeps its buckets as sets: one copy of the rows,
/// and a row per generation naming the set it reads. v47 has to follow that
/// indirection, or a generation that carried its set forward migrates with no
/// buckets at all.
#[test]
fn a_v46_store_whose_generations_share_a_bucket_set_migrates_and_reads_the_same() {
    let dir = tmp_dir("v47-copies-from-v46");
    let db = dir.join("devmap.sqlite");
    let mut wanted = BTreeMap::new();
    {
        let store = Store::open(&db).unwrap();
        for tag in ["a", "b", "b"] {
            let (generation, ..) = save(&store, tag);
            wanted.insert(generation, buckets(&store, generation));
        }
    }
    let generations: Vec<u32> = wanted.keys().copied().collect();
    let (writer, reader) = (generations[1], generations[2]);
    assert!(!wanted[&writer].is_empty());
    assert_eq!(
        wanted[&writer], wanted[&reader],
        "fixture precondition: the last build changed no bucket"
    );
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        conn.execute_batch(v27_shape::REDUCE_V47_TO_V46).unwrap();
        for (generation, buckets) in &wanted {
            for (key, bucket) in buckets {
                conn.execute(
                    "INSERT INTO generation_scoped_attribution_buckets VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        generation,
                        key.scope_kind.as_str(),
                        key.scope_id,
                        key.callee_name,
                        serde_json::to_string(&bucket.sites).unwrap(),
                        bucket.overflow_count
                    ],
                )
                .unwrap();
            }
        }
        // The v46 rung as that binary ran it, then what its next unchanged
        // build did: name the previous generation's set.
        conn.execute_batch(devmap_store::schema::MIGRATION_V45_TO_V46)
            .unwrap();
        conn.execute(
            "DELETE FROM attribution_bucket_rows WHERE set_id = ?1",
            [reader],
        )
        .unwrap();
        conn.execute(
            "UPDATE generation_attribution_sets SET set_id = ?1 WHERE generation_id = ?2",
            [writer, reader],
        )
        .unwrap();
        conn.execute_batch(
            "UPDATE generations SET analysis_json = json_set(analysis_json, '$.dead_symbols',
                 json((SELECT json_extract(l.analysis_json, '$.dead_symbols') FROM generations l
                   WHERE l.id = (SELECT MAX(id) FROM generations))));
             ALTER TABLE generation_analysis_meta DROP COLUMN disclosure_json;
             ALTER TABLE generation_analysis_meta DROP COLUMN dead_clusters_json;
             ALTER TABLE generation_analysis_meta DROP COLUMN unwired_json;
             PRAGMA user_version = 46;",
        )
        .unwrap();
        let view: String = conn
            .query_row(
                "SELECT type FROM sqlite_master WHERE name = 'generation_scoped_attribution_buckets'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(view, "view");
    }

    let store = Store::open(&db).expect("a v46 store must migrate and open");
    assert_eq!(count(&db, "PRAGMA user_version"), 47);
    for (generation, buckets_then) in &wanted {
        assert_eq!(&buckets(&store, *generation), buckets_then);
    }
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM sqlite_master
              WHERE name IN ('attribution_bucket_rows', 'generation_attribution_sets')"
        ),
        0
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM sqlite_master
              WHERE name = 'generation_scoped_attribution_buckets' AND type = 'table'"
        ),
        1
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM generation_scoped_attribution_buckets"
        ),
        0
    );
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM pragma_foreign_key_check"),
        0
    );
    // A second open walks no rung and leaves the runs where they are.
    drop(store);
    let runs = count(&db, "SELECT COUNT(*) FROM attribution_chunks");
    let store = Store::open(&db).unwrap();
    assert_eq!(count(&db, "SELECT COUNT(*) FROM attribution_chunks"), runs);
    save(&store, "b");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM attribution_chunks"), runs);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_prune_takes_what_no_retained_generation_reads_and_nothing_else() {
    let dir = tmp_dir("v47-copies-prune");
    let db = dir.join("devmap.sqlite");
    let store = Store::open(&db).unwrap();
    let mut last = 0;
    for tag in ["a", "b", "c"] {
        last = save(&store, tag).0;
    }
    let wanted = buckets(&store, last);
    store.prune_generations_except_latest(1).unwrap();
    let reopened = Store::open_read_only(&db).unwrap();
    assert_eq!(buckets(&reopened, last), wanted);
    for orphans in [
        "SELECT COUNT(*) FROM attribution_chunks WHERE valid_to IS NOT NULL",
        "SELECT COUNT(*) FROM dead_lists WHERE generation_id NOT IN (SELECT id FROM generations)",
        "SELECT COUNT(*) FROM dead_reports WHERE list_id NOT IN (SELECT list_id FROM dead_lists)",
        "SELECT COUNT(*) FROM dead_labels WHERE text LIKE 'because%' AND text <> 'because c'",
        "SELECT COUNT(*) FROM clone_block_sites
          WHERE payload_id NOT IN (SELECT payload_id FROM file_payloads)",
        "SELECT COUNT(*) FROM pragma_foreign_key_check",
    ] {
        assert_eq!(count(&db, orphans), 0, "{orphans}");
    }
    assert!(count(&db, "SELECT COUNT(*) FROM dead_reports") > 0);
    assert!(count(&db, "SELECT COUNT(*) FROM clone_block_sites") > 0);
    let _ = fs::remove_dir_all(&dir);
}
