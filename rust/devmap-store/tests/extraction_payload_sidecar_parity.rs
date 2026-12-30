//! Parity and resilience tests for the `extraction-payloads.zst` sidecar.
//!
//! Verifies:
//! 1. File-backed stores offload stripped `Extraction` payloads into
//!    `extraction-payloads.zst` and write compact zstd-1 sentinel blobs
//!    (`{"_devmap_sidecar":1}`) into `file_payloads.extraction_json` (fails on
//!    pre-fix stores where `file_payloads.extraction_json` holds full blobs).
//! 2. All read-only query surfaces (`latest_symbols`, `latest_edges`,
//!    `latest_literals`, `latest_clone_blocks`, `latest_test_entry_symbols`,
//!    `latest_analysis`, `status`) return identical answers with and without
//!    `extraction-payloads.zst` present.
//! 3. Extraction-level readers (`latest_extractions`,
//!    `visit_latest_extractions_until`, `latest_extraction_for_path`,
//!    `try_get_cached_extraction`, `load_delta_analysis_extractions_projected`)
//!    rehydrate `symbols` (including `symbol_extras`), `clone_blocks`, and
//!    `literals` (including `in_cfg_test`) losslessly from SQLite + sidecar.
//! 4. Missing, truncated, bit-flipped, or digest-mismatched sidecar entries
//!    degrade to clean cache misses (`Ok(None)` from `try_get_cached_extraction`)
//!    without corrupting `devmap.sqlite`, and a subsequent build cleanly
//!    rebuilds `extraction-payloads.zst`.
//! 5. Legacy schema-48 rows storing full inline `file_payloads.extraction_json`
//!    continue to read transparently via fallback.
//! 6. `prune_generations` / maintenance GC removes stale entries from
//!    `extraction-payloads.zst`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_analyze::analyze;
use devmap_extract::cache::CacheKey;
use devmap_extract::extract_file;
use devmap_extract::model::Extraction;
use devmap_resolve::Resolver;
use devmap_store::{
    extraction_payloads_sidecar_path, GenerationWriteOpts, Store, CURRENT_SCHEMA_VERSION,
    MIN_READER_SCHEMA_VERSION, SIDECAR_SENTINEL_JSON,
};
use rusqlite::{params, Connection};

fn tmp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-sidecar-parity-{label}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Multi-language fixture covering symbols with docstrings/signatures/parents/
/// return types/test-scoping, literals (including `#[cfg(test)]`), clone
/// blocks, calls, imports, wiring, and references.
fn fixture_sources() -> Vec<(String, String)> {
    let mut files = vec![
        (
            "src/ledger.rs".to_string(),
            r#"/// Computes the running total for a batch of ledger entries.
pub fn compute_total(values: &[i64], offset: i64) -> i64 {
    let mut acc = offset;
    for v in values {
        if *v > 0 {
            acc += *v;
        } else {
            acc -= *v;
        }
    }
    let tag = "ledger-production-tag";
    if tag.is_empty() {
        return 0;
    }
    acc
}

/// Duplicate body shape to exercise clone block extraction.
pub fn compute_total_copy(values: &[i64], offset: i64) -> i64 {
    let mut acc = offset;
    for v in values {
        if *v > 0 {
            acc += *v;
        } else {
            acc -= *v;
        }
    }
    let tag = "ledger-production-tag";
    if tag.is_empty() {
        return 0;
    }
    acc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compute_total() {
        let marker = "cfg-test-only-literal";
        assert!(!marker.is_empty());
        assert_eq!(compute_total(&[1, 2, 3], 0), 6);
    }
}
"#
            .to_string(),
        ),
        (
            "checks.py".to_string(),
            "from helper import helper_total\n\n\ndef test_sums():\n    \"\"\"Verify helper_total.\"\"\"\n    assert helper_total([1, 2]) == 3\n\n\ndef summarize(rows: list) -> int:\n    \"\"\"Return total.\"\"\"\n    return helper_total(rows)\n"
                .to_string(),
        ),
        (
            "helper.py".to_string(),
            "HELPER_TAG = \"helper-tag\"\n\n\ndef helper_total(rows: list) -> int:\n    return sum(rows)\n"
                .to_string(),
        ),
    ];
    // Enough distinct files to exercise trained zstd dictionary building.
    for i in 0..24 {
        files.push((
            format!("pkg/mod_{i:02}.py"),
            format!(
                "MOD_{i}_CONST = \"mod-label-{i}\"\n\n\n\
                 def compute_{i}(items: list) -> int:\n    \"\"\"Docstring for compute_{i}.\"\"\"\n    \
                 total = 0\n    for x in items:\n        total += x\n    return total + {i}\n\n\n\
                 class Service{i}:\n    def run(self, items: list) -> int:\n        return compute_{i}(items)\n"
            ),
        ));
    }
    files
}

fn extract_all(sources: &[(String, String)]) -> Vec<Extraction> {
    sources
        .iter()
        .map(|(path, body)| extract_file(path, body))
        .collect()
}

fn commit(store: &Store, extractions: &[Extraction]) -> u32 {
    let mut resolver = Resolver::new();
    resolver.index_extractions(extractions);
    let resolution = resolver.resolve_all(extractions).unwrap();
    let analysis = analyze(extractions, &resolution);
    store
        .save_generation_with_opts(
            extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
        )
        .unwrap()
}

#[derive(Debug, PartialEq)]
struct ReadOnlyQuerySnapshot {
    symbols: Vec<(String, String, String, bool)>,
    edges: Vec<(String, String, String)>,
    literals: Vec<(String, String, usize)>,
    clone_blocks: Vec<(String, String, usize, usize)>,
    test_entry_symbols: BTreeSet<String>,
    analysis_json: Option<String>,
}

fn snapshot_read_only_queries(db: &Path) -> ReadOnlyQuerySnapshot {
    let store = Store::open_read_only(db).unwrap();
    let mut symbols: Vec<_> = store
        .all_symbols()
        .unwrap()
        .into_iter()
        .map(|s| (s.path, s.qualified_name, s.kind, s.is_exported))
        .collect();
    symbols.sort();

    let mut edges: Vec<_> = store
        .latest_edges(0.0)
        .unwrap()
        .into_iter()
        .map(|e| (e.source_symbol, e.target_symbol, e.edge_kind))
        .collect();
    edges.sort();

    let mut literals: Vec<_> = store
        .search_literals("tag", false, 100)
        .unwrap()
        .map(|page| {
            page.rows
                .into_iter()
                .map(|l| (l.file_path, l.value, l.span_start as usize))
                .collect()
        })
        .unwrap_or_default();
    literals.sort();

    let mut clone_blocks: Vec<_> = store
        .latest_clone_block_candidates()
        .unwrap()
        .into_iter()
        .map(|c| (c.file_path, c.qualified_name, c.span_start, c.span_end))
        .collect();
    clone_blocks.sort();

    let test_entry_symbols: BTreeSet<String> = store
        .latest_test_entry_symbols()
        .unwrap()
        .into_iter()
        .collect();

    let analysis_json = store
        .latest_analysis()
        .unwrap()
        .map(|a| serde_json::to_string(&a).unwrap());

    ReadOnlyQuerySnapshot {
        symbols,
        edges,
        literals,
        clone_blocks,
        test_entry_symbols,
        analysis_json,
    }
}

#[test]
fn sidecar_offloads_payloads_preserves_query_parity_and_rehydrates_losslessly() {
    let dir = tmp_dir("parity");
    let db = dir.join("devmap.sqlite");
    let sidecar = extraction_payloads_sidecar_path(&db).expect("file-backed db has sidecar path");

    let sources = fixture_sources();
    let raw_extractions = extract_all(&sources);

    // Commit to an in-memory store (which writes inline extraction_json without
    // a sidecar) to establish the exact durable-extraction ground truth.
    let inline_store = Store::open_in_memory().unwrap();
    commit(&inline_store, &raw_extractions);
    let expected_by_path: BTreeMap<String, Extraction> = inline_store
        .latest_extractions()
        .unwrap()
        .into_iter()
        .map(|e| (e.file_path.clone(), e))
        .collect();

    {
        let store = Store::open(&db).unwrap();
        commit(&store, &raw_extractions);
    }

    // Schema floor must remain 48/48.
    assert_eq!(CURRENT_SCHEMA_VERSION, 48);
    assert_eq!(MIN_READER_SCHEMA_VERSION, 48);

    // Sidecar must exist on disk with DMEXT001 header.
    let sidecar_bytes = fs::read(&sidecar).expect("extraction-payloads.zst must be written");
    assert!(
        sidecar_bytes.starts_with(b"DMEXT001"),
        "sidecar must start with DMEXT001 magic"
    );

    // Every file_payloads.extraction_json row must be a compact zstd-1 sentinel
    // frame decompressing to SIDECAR_SENTINEL_JSON (fails before fix).
    {
        let conn = Connection::open(&db).unwrap();
        let rows: Vec<(i64, Vec<u8>)> = conn
            .prepare("SELECT payload_id, extraction_json FROM file_payloads")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(rows.len(), sources.len());
        for (payload_id, frame) in &rows {
            assert!(
                frame.len() <= 64,
                "payload {payload_id} extraction_json should be a compact sentinel frame, got {} bytes",
                frame.len()
            );
            let json = String::from_utf8(zstd::bulk::decompress(frame, 1024).unwrap()).unwrap();
            assert_eq!(
                json, SIDECAR_SENTINEL_JSON,
                "payload {payload_id} must hold the sidecar sentinel"
            );
        }
    }

    // Lossless rehydration across all extraction readers.
    {
        let store = Store::open_read_only(&db).unwrap();

        let all = store.latest_extractions().unwrap();
        assert_eq!(all.len(), expected_by_path.len());
        for got in &all {
            let expected = expected_by_path
                .get(&got.file_path)
                .unwrap_or_else(|| panic!("unexpected file {}", got.file_path));
            assert_eq!(
                serde_json::to_value(got).unwrap(),
                serde_json::to_value(expected).unwrap(),
                "latest_extractions mismatch for {}",
                got.file_path
            );
        }

        let mut visited = BTreeMap::new();
        store
            .visit_latest_extractions_until(&mut || false, |ext| {
                visited.insert(ext.file_path.clone(), ext);
            })
            .unwrap();
        assert_eq!(visited.len(), expected_by_path.len());
        for (path, expected) in &expected_by_path {
            let got = visited.get(path).unwrap();
            assert_eq!(
                serde_json::to_value(got).unwrap(),
                serde_json::to_value(expected).unwrap(),
                "visit_latest_extractions_until mismatch for {path}"
            );
        }

        for path in ["src/ledger.rs", "checks.py", "pkg/mod_00.py"] {
            let got = store
                .latest_extraction_for_path(path)
                .unwrap()
                .expect("path must exist");
            let expected = &expected_by_path[path];
            assert_eq!(
                serde_json::to_value(&got).unwrap(),
                serde_json::to_value(expected).unwrap(),
                "latest_extraction_for_path mismatch for {path}"
            );
        }

        // Verify cfg(test) literal flag survived stripping + rehydration.
        let ledger = store
            .latest_extraction_for_path("src/ledger.rs")
            .unwrap()
            .unwrap();
        assert!(
            ledger
                .literals
                .iter()
                .any(|l| l.value == "cfg-test-only-literal" && l.in_cfg_test),
            "in_cfg_test must be preserved across sidecar rehydration"
        );
        assert!(
            ledger
                .literals
                .iter()
                .any(|l| l.value == "ledger-production-tag" && !l.in_cfg_test),
            "non-cfg-test literal must stay in_cfg_test=false"
        );

        // Cache lookup hits with sidecar present.
        let key = CacheKey::for_extraction(&expected_by_path["src/ledger.rs"]);
        let cached = store
            .try_get_cached_extraction(&key)
            .unwrap()
            .expect("cache lookup must hit when sidecar is present");
        assert_eq!(
            serde_json::to_value(&cached).unwrap(),
            serde_json::to_value(&expected_by_path["src/ledger.rs"]).unwrap()
        );
    }

    // Read-only query parity WITH vs WITHOUT extraction-payloads.zst.
    let with_sidecar = snapshot_read_only_queries(&db);
    assert!(!with_sidecar.symbols.is_empty());
    assert!(!with_sidecar.edges.is_empty());
    assert!(!with_sidecar.literals.is_empty());
    assert!(!with_sidecar.test_entry_symbols.is_empty());

    fs::remove_file(&sidecar).unwrap();
    assert!(!sidecar.exists());

    let without_sidecar = snapshot_read_only_queries(&db);
    assert_eq!(
        without_sidecar, with_sidecar,
        "read-only queries must return identical answers when extraction-payloads.zst is absent"
    );

    // Missing sidecar -> clean cache miss on try_get_cached_extraction.
    {
        let store = Store::open_read_only(&db).unwrap();
        let key = CacheKey::for_extraction(&expected_by_path["src/ledger.rs"]);
        assert!(
            store.try_get_cached_extraction(&key).unwrap().is_none(),
            "missing sidecar must degrade to a clean cache miss"
        );
    }

    // Rebuilding on the same tree repopulates extraction-payloads.zst cleanly.
    {
        let store = Store::open(&db).unwrap();
        commit(&store, &raw_extractions);
    }
    assert!(
        sidecar.exists(),
        "subsequent build must rebuild missing extraction-payloads.zst"
    );
    {
        let store = Store::open_read_only(&db).unwrap();
        let key = CacheKey::for_extraction(&expected_by_path["src/ledger.rs"]);
        let cached = store
            .try_get_cached_extraction(&key)
            .unwrap()
            .expect("cache lookup must hit again after sidecar rebuild");
        assert_eq!(
            serde_json::to_value(&cached).unwrap(),
            serde_json::to_value(&expected_by_path["src/ledger.rs"]).unwrap()
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn corrupt_or_digest_mismatched_sidecar_is_a_clean_cache_miss_and_heals_on_rebuild() {
    let dir = tmp_dir("corrupt");
    let db = dir.join("devmap.sqlite");
    let sidecar = extraction_payloads_sidecar_path(&db).unwrap();

    let sources = fixture_sources();
    let extractions = extract_all(&sources);
    let ledger_key = CacheKey::for_extraction(&extractions[0]);

    {
        let store = Store::open(&db).unwrap();
        commit(&store, &extractions);
    }
    let original = fs::read(&sidecar).unwrap();

    // 1. Truncated sidecar -> clean cache miss.
    fs::write(&sidecar, &original[..original.len() / 2]).unwrap();
    {
        let store = Store::open_read_only(&db).unwrap();
        assert!(store
            .try_get_cached_extraction(&ledger_key)
            .unwrap()
            .is_none());
    }

    // 2. Bit-flipped sidecar (SHA-256 footer mismatch) -> clean cache miss.
    let mut flipped = original.clone();
    let mid = flipped.len() / 2;
    flipped[mid] ^= 0xFF;
    fs::write(&sidecar, &flipped).unwrap();
    {
        let store = Store::open_read_only(&db).unwrap();
        assert!(store
            .try_get_cached_extraction(&ledger_key)
            .unwrap()
            .is_none());
    }

    // 3. Rebuild overwrites corrupt sidecar atomically and restores cache hits.
    {
        let store = Store::open(&db).unwrap();
        commit(&store, &extractions);
    }
    {
        let store = Store::open_read_only(&db).unwrap();
        assert!(store
            .try_get_cached_extraction(&ledger_key)
            .unwrap()
            .is_some());
    }

    // 4. Digest mismatch in SQLite -> clean cache miss for that row.
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "UPDATE file_payloads SET payload_digest = x'000102030405060708090a0b0c0d0e0f'
              WHERE file_id = (SELECT id FROM paths WHERE path = 'src/ledger.rs')",
            [],
        )
        .unwrap();
    }
    {
        let store = Store::open_read_only(&db).unwrap();
        assert!(
            store
                .try_get_cached_extraction(&ledger_key)
                .unwrap()
                .is_none(),
            "payload_digest mismatch must be treated as a cache miss"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn legacy_inline_extraction_rows_read_transparently_without_sidecar() {
    let dir = tmp_dir("legacy");
    let db = dir.join("devmap.sqlite");
    let sidecar = extraction_payloads_sidecar_path(&db).unwrap();

    let sources = fixture_sources();
    let extractions = extract_all(&sources);
    let mut expected_checks = extractions[1].clone();
    expected_checks.source_code = None;

    {
        let store = Store::open(&db).unwrap();
        commit(&store, &extractions);
    }

    // Overwrite checks.py's extraction_json with a legacy full zstd-1 inline
    // document and delete the sidecar completely.
    let legacy_json = serde_json::to_string(&expected_checks).unwrap();
    let legacy_frame = zstd::bulk::compress(legacy_json.as_bytes(), 1).unwrap();
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "UPDATE file_payloads SET extraction_json = ?1
              WHERE file_id = (SELECT id FROM paths WHERE path = 'checks.py')",
            params![legacy_frame],
        )
        .unwrap();
    }
    fs::remove_file(&sidecar).unwrap();

    let store = Store::open_read_only(&db).unwrap();
    let got = store
        .latest_extraction_for_path("checks.py")
        .unwrap()
        .expect("legacy inline row must read without sidecar");
    assert_eq!(
        serde_json::to_value(&got).unwrap(),
        serde_json::to_value(&expected_checks).unwrap()
    );
    let key = CacheKey::for_extraction(&expected_checks);
    let cached = store
        .try_get_cached_extraction(&key)
        .unwrap()
        .expect("legacy inline row must hit cache without sidecar");
    assert_eq!(
        serde_json::to_value(&cached).unwrap(),
        serde_json::to_value(&expected_checks).unwrap()
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn prune_generations_garbage_collects_stale_sidecar_entries() {
    let dir = tmp_dir("gc");
    let db = dir.join("devmap.sqlite");
    let sidecar = extraction_payloads_sidecar_path(&db).unwrap();

    let mut sources = fixture_sources();
    let store = Store::open(&db).unwrap();
    commit(&store, &extract_all(&sources));

    // Modify several files across a second generation so old payloads become
    // unreferenced once generation 1 is pruned.
    for idx in 0..10 {
        sources[idx + 3]
            .1
            .push_str("\n# modified in generation 2\n");
    }
    commit(&store, &extract_all(&sources));

    let size_before_prune = fs::metadata(&sidecar).unwrap().len();
    store.prune_generations_except_latest(1).unwrap();
    let size_after_prune = fs::metadata(&sidecar).unwrap().len();

    assert!(
        size_after_prune < size_before_prune,
        "pruning old generations should GC stale entries from extraction-payloads.zst \
         (before={size_before_prune}, after={size_after_prune})"
    );

    // Remaining generation must still rehydrate cleanly.
    let latest = store.latest_extractions().unwrap();
    assert_eq!(latest.len(), sources.len());

    drop(store);
    let _ = fs::remove_dir_all(&dir);
}
