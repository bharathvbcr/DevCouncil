//! `Store::latest_symbols_for_file`: one file's symbols from one generation.
//!
//! GitPulse's code-intel panel lists the symbols of the file a diff touches and
//! compares the generation's `head_sha` with the commit it is showing. These
//! pin the contract that comparison relies on: the rows and the SHA come from
//! the same generation, an empty store is `None` rather than an empty page, an
//! unindexed path is an empty page rather than an error, and a corrupt span is
//! refused the way every other symbol reader refuses it.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_analyze::analyze;
use devmap_extract::{extract_file, Extraction};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

fn tmp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-symbols-for-file-{label}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn save(store: &Store, extractions: &[Extraction], head_sha: &str) -> u32 {
    let mut resolver = Resolver::new();
    resolver.index_extractions(extractions);
    let resolution = resolver.resolve_all(extractions).unwrap();
    let analysis = analyze(extractions, &resolution);
    store
        .save_generation_with_metadata(
            extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
            head_sha,
        )
        .unwrap()
}

fn corpus(lib_source: &str) -> Vec<Extraction> {
    vec![
        extract_file("src/lib.py", lib_source),
        extract_file("src/other.py", "def elsewhere():\n    return 0\n"),
    ]
}

#[test]
fn an_empty_store_has_no_page_rather_than_an_empty_one() {
    let store = Store::open_in_memory().unwrap();
    assert!(
        store
            .latest_symbols_for_file("src/lib.py")
            .unwrap()
            .is_none(),
        "no generation means no map, which is not the same as a file with no symbols"
    );
}

#[test]
fn rows_are_the_files_own_symbols_in_source_order_with_their_generation() {
    let store = Store::open_in_memory().unwrap();
    let generation = save(
        &store,
        &corpus("def second():\n    return 2\n\ndef first():\n    return 1\n"),
        "abc123",
    );

    let page = store
        .latest_symbols_for_file("src/lib.py")
        .unwrap()
        .expect("a generation exists");
    assert_eq!(page.generation, generation);
    assert_eq!(page.head_sha, "abc123");

    let names: Vec<&str> = page.rows.iter().map(|row| row.name.as_str()).collect();
    assert!(
        names.contains(&"second") && names.contains(&"first"),
        "both declarations must be listed: {names:?}"
    );
    assert!(
        !names.contains(&"elsewhere"),
        "another file's symbol leaked into the page: {names:?}"
    );
    assert!(
        page.rows.iter().all(|row| row.path == "src/lib.py"),
        "every row must belong to the requested file: {:?}",
        page.rows
    );
    assert!(
        page.rows
            .windows(2)
            .all(|pair| pair[0].span_start <= pair[1].span_start),
        "rows must be in source order: {:?}",
        page.rows
    );
    assert!(
        page.rows.iter().all(|row| row.span_end > row.span_start),
        "spans must be real: {:?}",
        page.rows
    );

    // The same rows every other symbol reader returns for this file.
    let mut from_all: Vec<_> = store
        .all_symbols()
        .unwrap()
        .into_iter()
        .filter(|row| row.path == "src/lib.py")
        .collect();
    let mut from_page = page.rows.clone();
    from_all.sort_by(|a, b| a.qualified_name.cmp(&b.qualified_name));
    from_page.sort_by(|a, b| a.qualified_name.cmp(&b.qualified_name));
    assert_eq!(from_page, from_all);
}

#[test]
fn an_unindexed_path_is_an_empty_page_not_a_missing_map() {
    let store = Store::open_in_memory().unwrap();
    let generation = save(&store, &corpus("def a():\n    return 1\n"), "abc123");

    let page = store
        .latest_symbols_for_file("src/never_indexed.py")
        .unwrap()
        .expect("the generation exists even though this path is not in it");
    assert_eq!(page.generation, generation);
    assert_eq!(page.head_sha, "abc123");
    assert!(page.rows.is_empty(), "{:?}", page.rows);
}

#[test]
fn the_page_describes_the_latest_generation_only() {
    let store = Store::open_in_memory().unwrap();
    save(&store, &corpus("def old_name():\n    return 1\n"), "first");
    let latest = save(&store, &corpus("def new_name():\n    return 1\n"), "second");

    let page = store
        .latest_symbols_for_file("src/lib.py")
        .unwrap()
        .expect("a generation exists");
    assert_eq!(page.generation, latest);
    assert_eq!(
        page.head_sha, "second",
        "the SHA must name the generation the rows came from"
    );
    let names: Vec<&str> = page.rows.iter().map(|row| row.name.as_str()).collect();
    assert!(names.contains(&"new_name"), "{names:?}");
    assert!(
        !names.contains(&"old_name"),
        "a superseded generation's symbol was returned: {names:?}"
    );
}

/// Same policy as S-11 in `store_hardening.rs`: a negative stored span is
/// refused, never clamped to 0 and published as real.
#[test]
fn a_corrupt_span_is_refused_rather_than_published_as_zero() {
    let dir = tmp_dir("corrupt-span");
    let db_path = dir.join("index.sqlite");
    let store = Store::open(&db_path).unwrap();
    save(&store, &corpus("def a():\n    return 1\n"), "abc123");
    assert!(!store
        .latest_symbols_for_file("src/lib.py")
        .unwrap()
        .expect("a generation exists")
        .rows
        .is_empty());

    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute("UPDATE payload_nodes SET span_start = -5", [])
            .unwrap();
    }

    assert!(
        store.latest_symbols_for_file("src/lib.py").is_err(),
        "a corrupt span must fail the read"
    );
    assert!(
        store.latest_symbols_for_files(&["src/lib.py"]).is_err(),
        "a corrupt span must fail the batched read too"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn latest_symbols_for_files_matches_single_file_for_empty_missing_and_duplicate_inputs() {
    let empty_store = Store::open_in_memory().unwrap();
    let empty_slice: &[&str] = &[];
    assert!(
        empty_store
            .latest_symbols_for_files(empty_slice)
            .unwrap()
            .is_none(),
        "empty store with empty input must return None"
    );
    assert!(
        empty_store
            .latest_symbols_for_files(&["src/lib.py"])
            .unwrap()
            .is_none(),
        "empty store with non-empty input must return None"
    );

    let store = Store::open_in_memory().unwrap();
    let generation = save(
        &store,
        &corpus("def second():\n    return 2\n\ndef first():\n    return 1\n"),
        "abc123",
    );

    // Empty input slice on populated store -> Some with empty map.
    let empty_page = store
        .latest_symbols_for_files(empty_slice)
        .unwrap()
        .expect("generation exists");
    assert_eq!(empty_page.generation, generation);
    assert_eq!(empty_page.head_sha, "abc123");
    assert!(empty_page.rows_by_path.is_empty());

    // Missing path only -> Some with empty map.
    let missing_page = store
        .latest_symbols_for_files(&["src/never_indexed.py"])
        .unwrap()
        .expect("generation exists");
    assert_eq!(missing_page.generation, generation);
    assert_eq!(missing_page.head_sha, "abc123");
    assert!(missing_page.rows_by_path.is_empty());

    // Duplicate + mixed existing and missing paths -> exact parity with latest_symbols_for_file.
    let requested = [
        "src/lib.py",
        "src/never_indexed.py",
        "src/other.py",
        "src/lib.py",
        "src/other.py",
    ];
    let batched = store
        .latest_symbols_for_files(&requested)
        .unwrap()
        .expect("generation exists");
    assert_eq!(batched.generation, generation);
    assert_eq!(batched.head_sha, "abc123");

    for path in ["src/lib.py", "src/other.py", "src/never_indexed.py"] {
        let single = store
            .latest_symbols_for_file(path)
            .unwrap()
            .expect("generation exists");
        assert_eq!(batched.generation, single.generation);
        assert_eq!(batched.head_sha, single.head_sha);
        let got = batched
            .rows_by_path
            .get(path)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        assert_eq!(
            got,
            single.rows.as_slice(),
            "batched rows must match single-file rows for {path}"
        );
    }
}

#[test]
fn latest_symbols_for_files_chunks_above_512_paths_with_exact_parity() {
    let store = Store::open_in_memory().unwrap();
    let count = 1_100usize;
    let mut extractions = Vec::with_capacity(count);
    let mut paths = Vec::with_capacity(count + 20);
    for i in 0..count {
        let path = format!("src/mod_{i:04}.py");
        let src =
            format!("def sym_b_{i}():\n    return {i}\n\ndef sym_a_{i}():\n    return {i} + 1\n");
        extractions.push(extract_file(&path, &src));
        paths.push(path);
    }
    // Include duplicates and unindexed paths to exercise deduplication across chunks.
    for i in 0..10 {
        paths.push(format!("src/mod_{i:04}.py"));
        paths.push(format!("src/missing_{i:04}.py"));
    }

    let generation = save(&store, &extractions, "chunksha1100");
    let (res, stmt_count) =
        devmap_store::db::count_sql_statements(|| store.latest_symbols_for_files(&paths));
    let batched = res.unwrap().expect("generation exists");
    assert_eq!(batched.generation, generation);
    assert_eq!(batched.head_sha, "chunksha1100");
    assert_eq!(batched.rows_by_path.len(), count);

    // 1,110 unique paths = 3 chunks of <= 512.
    // Statements: BEGIN + latest_generation + head_sha + 3 chunk SELECTs + ROLLBACK = 7.
    assert!(
        stmt_count <= 10,
        "expected chunked SQLite statement count (<= 10 for 3 chunks), got {stmt_count}"
    );

    // Spot-check across all 3 chunk boundaries (start, 511/512, 1023/1024, end, missing).
    for idx in [0, 1, 511, 512, 513, 1023, 1024, 1099] {
        let path = format!("src/mod_{idx:04}.py");
        let single = store
            .latest_symbols_for_file(&path)
            .unwrap()
            .expect("generation exists");
        let got = batched
            .rows_by_path
            .get(&path)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        assert_eq!(
            got,
            single.rows.as_slice(),
            "chunked parity mismatch for {path}"
        );
    }
    assert!(!batched.rows_by_path.contains_key("src/missing_0000.py"));
}

#[test]
fn latest_symbols_for_files_matches_single_file_loop_across_edge_cases_and_large_batches() {
    // 1. Empty store -> None even for empty or non-empty path slices.
    let empty_store = Store::open_in_memory().unwrap();
    assert!(empty_store
        .latest_symbols_for_files(&[] as &[&str])
        .unwrap()
        .is_none());
    assert!(empty_store
        .latest_symbols_for_files(&["src/lib.py"])
        .unwrap()
        .is_none());

    // 2. Populated store with >512 indexed files to exercise multi-chunk IN (...) batching.
    let store = Store::open_in_memory().unwrap();
    let total_indexed = Store::MAX_CALLER_BATCH + 75;
    let mut extractions = Vec::with_capacity(total_indexed);
    let mut indexed_paths = Vec::with_capacity(total_indexed);
    for i in 0..total_indexed {
        let rel = format!("src/mod_{i:04}.py");
        let src = format!("def fn_b_{i}():\n    return {i}\n\ndef fn_a_{i}():\n    return 0\n");
        extractions.push(extract_file(&rel, &src));
        indexed_paths.push(rel);
    }
    let generation = save(&store, &extractions, "batch_sha_1");

    // Empty slice on populated store returns Some with generation/head_sha and empty map.
    let empty_page = store
        .latest_symbols_for_files(&[] as &[&str])
        .unwrap()
        .expect("generation exists");
    assert_eq!(empty_page.generation, generation);
    assert_eq!(empty_page.head_sha, "batch_sha_1");
    assert!(empty_page.rows_by_path.is_empty());

    // Build a query slice containing all >512 indexed paths, missing paths, and duplicates
    // (including duplicates that would straddle the 512-path chunk boundary).
    let mut query_owned: Vec<String> = Vec::with_capacity(total_indexed + 10);
    query_owned.push(indexed_paths[0].clone());
    query_owned.push("src/missing_before.py".to_string());
    query_owned.extend(indexed_paths.iter().cloned());
    query_owned.push(indexed_paths[0].clone());
    query_owned.push(indexed_paths[Store::MAX_CALLER_BATCH - 1].clone());
    query_owned.push(indexed_paths[Store::MAX_CALLER_BATCH].clone());
    query_owned.push("src/missing_after.py".to_string());

    let query_refs: Vec<&str> = query_owned.iter().map(String::as_str).collect();
    let batch_page = store
        .latest_symbols_for_files(&query_refs)
        .unwrap()
        .expect("generation exists");
    assert_eq!(batch_page.generation, generation);
    assert_eq!(batch_page.head_sha, "batch_sha_1");

    // Verify exact symbol-for-symbol parity (including order) with latest_symbols_for_file
    // for every indexed path and every missing path.
    for path in indexed_paths
        .iter()
        .map(String::as_str)
        .chain(["src/missing_before.py", "src/missing_after.py"])
    {
        let single = store
            .latest_symbols_for_file(path)
            .unwrap()
            .expect("generation exists");
        assert_eq!(single.generation, batch_page.generation);
        assert_eq!(single.head_sha, batch_page.head_sha);
        let batched = batch_page
            .rows_by_path
            .get(path)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        assert_eq!(
            batched,
            single.rows.as_slice(),
            "batched symbols differed from single-file symbols for {path}"
        );
    }
    assert!(
        !batch_page
            .rows_by_path
            .contains_key("src/missing_before.py")
            && !batch_page.rows_by_path.contains_key("src/missing_after.py"),
        "missing paths should not appear as keys in rows_by_path"
    );
}

// `Store::symbols_for_file_by_content_hash`: a merge resolver holds the merge
// base's text after the latest generation has moved on, and reads that
// version's symbols from the payload a retained generation still references.

const BASE_SOURCE: &str = "def base_only():\n    return 1\n";
const HEAD_SOURCE: &str = "def head_only():\n    return 2\n";

fn names(rows: &[devmap_store::StoredSymbol]) -> Vec<&str> {
    rows.iter().map(|row| row.name.as_str()).collect()
}

/// The declarations of one version: `only` is present and `absent` is not.
/// Extraction also emits a file-level symbol, so this checks membership
/// rather than the whole list.
fn assert_version(rows: &[devmap_store::StoredSymbol], only: &str, absent: &str) {
    let names = names(rows);
    assert!(names.contains(&only), "{only} missing: {names:?}");
    assert!(
        !names.contains(&absent),
        "{absent} leaked from another version: {names:?}"
    );
}

#[test]
fn a_superseded_version_is_found_by_its_content_hash() {
    let store = Store::open_in_memory().unwrap();
    let base = corpus(BASE_SOURCE);
    let base_hash = base[0].content_hash;
    save(&store, &base, "base");
    let head = corpus(HEAD_SOURCE);
    let head_hash = head[0].content_hash;
    assert_ne!(base_hash, head_hash);
    save(&store, &head, "head");

    let latest = store
        .latest_symbols_for_file("src/lib.py")
        .unwrap()
        .expect("a generation exists");
    assert_version(&latest.rows, "head_only", "base_only");

    let base_rows = store
        .symbols_for_file_by_content_hash("src/lib.py", base_hash)
        .unwrap()
        .expect("the base payload is still retained");
    assert_version(&base_rows, "base_only", "head_only");
    assert!(
        base_rows
            .iter()
            .all(|row| row.path == "src/lib.py" && row.content_hash == base_hash),
        "{base_rows:?}"
    );
    assert!(
        base_rows.iter().all(|row| row.span_end > row.span_start),
        "{base_rows:?}"
    );

    // The current hash answers with exactly the latest generation's rows.
    let head_rows = store
        .symbols_for_file_by_content_hash("src/lib.py", head_hash)
        .unwrap()
        .expect("the head payload is retained");
    assert_eq!(head_rows, latest.rows);
}

#[test]
fn an_unknown_hash_path_or_store_is_a_miss_not_an_empty_list() {
    let empty = Store::open_in_memory().unwrap();
    assert_eq!(
        empty
            .symbols_for_file_by_content_hash("src/lib.py", 1)
            .unwrap(),
        None
    );

    let store = Store::open_in_memory().unwrap();
    let base = corpus(BASE_SOURCE);
    let base_hash = base[0].content_hash;
    save(&store, &base, "base");
    assert_eq!(
        store
            .symbols_for_file_by_content_hash("src/lib.py", base_hash.wrapping_add(1))
            .unwrap(),
        None,
        "a hash this path never had must be a miss"
    );
    assert_eq!(
        store
            .symbols_for_file_by_content_hash("src/never_indexed.py", base_hash)
            .unwrap(),
        None,
        "a path the store never indexed must be a miss"
    );
}

#[test]
fn the_same_content_under_another_path_does_not_answer() {
    let store = Store::open_in_memory().unwrap();
    let extractions = vec![
        extract_file("src/lib.py", BASE_SOURCE),
        extract_file("src/copy.py", BASE_SOURCE),
    ];
    let hash = extractions[0].content_hash;
    assert_eq!(
        hash, extractions[1].content_hash,
        "identical text, one hash"
    );
    save(&store, &extractions, "base");

    let rows = store
        .symbols_for_file_by_content_hash("src/lib.py", hash)
        .unwrap()
        .expect("payload retained");
    assert!(
        rows.iter().all(|row| row.path == "src/lib.py"),
        "another path's payload leaked into the answer: {rows:?}"
    );
    assert!(names(&rows).contains(&"base_only"), "{rows:?}");
    assert_eq!(
        rows.iter().filter(|row| row.name == "base_only").count(),
        1,
        "one declaration, not one per path holding the same text: {rows:?}"
    );
}

#[test]
fn a_payload_pruned_past_retention_is_a_miss() {
    let store = Store::open_in_memory().unwrap();
    let base = corpus(BASE_SOURCE);
    let base_hash = base[0].content_hash;
    save(&store, &base, "base");
    save(&store, &corpus(HEAD_SOURCE), "head");
    assert!(store
        .symbols_for_file_by_content_hash("src/lib.py", base_hash)
        .unwrap()
        .is_some());

    store.prune_generations_except_latest(1).unwrap();
    assert_eq!(
        store
            .symbols_for_file_by_content_hash("src/lib.py", base_hash)
            .unwrap(),
        None,
        "no retained generation references the base payload any more"
    );
}

/// Same policy as `a_corrupt_span_is_refused_rather_than_published_as_zero`.
#[test]
fn a_corrupt_span_is_refused_by_the_content_hash_read() {
    let dir = tmp_dir("corrupt-span-by-hash");
    let db_path = dir.join("index.sqlite");
    let store = Store::open(&db_path).unwrap();
    let base = corpus(BASE_SOURCE);
    let base_hash = base[0].content_hash;
    save(&store, &base, "base");
    assert!(store
        .symbols_for_file_by_content_hash("src/lib.py", base_hash)
        .unwrap()
        .is_some());

    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute("UPDATE payload_nodes SET span_start = -5", [])
            .unwrap();
    }

    assert!(
        store
            .symbols_for_file_by_content_hash("src/lib.py", base_hash)
            .is_err(),
        "a corrupt span must fail the read"
    );
    let _ = fs::remove_dir_all(&dir);
}
