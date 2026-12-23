//! End-to-end and library acceptance tests for:
//! 1. Lock-free slot swap concurrency (zero Busy errors under continuous reads + rebuilds)
//! 2. Incremental rebuilds (10,000-file corpus, reuse verification, exact ranking parity)
//! 3. Bounded live fallback scoring & provenance (missing, stale, new, truncated, budget cap)
//! 4. Strict vocabulary isolation (`wordpiece-30522` never runs `code-v1` fallback)
//! 5. Configurable enterprise monorepo budgets and >64 MiB cache ceiling propagation
//! 6. Configurable per-file caps (>2 MiB files and >20,000 distinct terms)

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread;

use dc_grep::{IndexRequest, RankedRequest, Request, build_index, ranked_search, search};
use serde_json::{Value, json};

mod support;

struct Repo(PathBuf);

impl Repo {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "dcgrep-ac-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).expect("fresh fixture");
        Self(root)
    }

    fn write(&self, path: &str, contents: &str) {
        let full = self.0.join(path);
        fs::create_dir_all(full.parent().unwrap()).expect("fixture parent");
        fs::write(full, contents).expect("fixture file");
    }

    fn remove(&self, path: &str) {
        fs::remove_file(self.0.join(path)).expect("remove fixture file");
    }

    fn call(&self, command: &str, mut request: Value) -> (bool, Value) {
        request["root"] = json!(self.0);
        let (ok, stdout) =
            support::run(command, request.to_string().as_bytes(), support::CALL_BOUND);
        let reply: Value = serde_json::from_slice(&stdout).expect("one JSON reply");
        (ok, reply)
    }

    fn index_with_encoding(&self, encoding: &str) -> (bool, Value) {
        let path = self.0.with_extension("jsonl");
        fs::write(&path, encoding).expect("encoding fixture");
        let reply = self.call("index", json!({ "sparse": path }));
        let _ = fs::remove_file(&path);
        reply
    }

    fn paths(reply: &Value) -> Vec<String> {
        reply["files"]
            .as_array()
            .expect("files array")
            .iter()
            .map(|f| f["path"].as_str().expect("path").to_string())
            .collect()
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn concurrent_readers_never_see_busy_during_repeated_slot_swapping_builds() {
    let repo = Repo::new("concurrent");
    for i in 0..80 {
        repo.write(
            &format!("src/mod_{:03}.rs", i),
            &format!(
                "pub fn handler_{i}() -> &'static str {{\n    \"parse json response token_{i}\"\n}}\n"
            ),
        );
    }

    let root = repo.0.clone();
    build_index(&IndexRequest {
        root: root.clone(),
        ..Default::default()
    })
    .expect("initial build");

    let stop = Arc::new(AtomicBool::new(false));
    let total_reads = Arc::new(AtomicUsize::new(0));
    let errors = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::new();
    for t in 0..4 {
        let root = root.clone();
        let stop = Arc::clone(&stop);
        let total_reads = Arc::clone(&total_reads);
        let errors = Arc::clone(&errors);
        handles.push(thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let query = if t % 2 == 0 {
                    "parse json response"
                } else {
                    "handler_42 token_42"
                };
                match ranked_search(&RankedRequest {
                    root: root.clone(),
                    query: query.into(),
                    path: String::new(),
                    max_results: 10,
                    fallback_max_files: 0,
                    fallback_max_duration_ms: 0,
                }) {
                    Ok(resp) => {
                        assert!(
                            !resp.files.is_empty(),
                            "concurrent rank must return results"
                        );
                        total_reads.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) => {
                        eprintln!("unexpected concurrent read error: {e:?}");
                        errors.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }));
    }

    // Repeatedly rebuild, flipping between slot-a and slot-b while readers are active.
    for round in 0..12 {
        repo.write(
            "src/mod_000.rs",
            &format!(
                "pub fn handler_0() -> &'static str {{\n    \"parse json response round_{round}\"\n}}\n"
            ),
        );
        build_index(&IndexRequest {
            root: root.clone(),
            ..Default::default()
        })
        .expect("concurrent rebuild must succeed");
    }

    stop.store(true, Ordering::Relaxed);
    for h in handles {
        h.join().expect("reader thread");
    }

    assert_eq!(
        errors.load(Ordering::Relaxed),
        0,
        "readers must observe zero OpenFault::Busy or other errors during rebuilds"
    );
    assert!(
        total_reads.load(Ordering::Relaxed) >= 40,
        "readers should have completed many concurrent queries"
    );
}

#[test]
fn incremental_rebuild_on_10000_files_reuses_unchanged_and_matches_clean_rebuild() {
    let repo = Repo::new("incr-10k");
    for dir in 0..100 {
        for file in 0..100 {
            let idx = dir * 100 + file;
            repo.write(
                &format!("pkg_{dir:02}/f_{file:02}.rs"),
                &format!(
                    "pub fn work_{idx}(input: &str) -> usize {{\n    // shared_kernel_token bucket_{dir}\n    input.len() + {idx}\n}}\n"
                ),
            );
        }
    }

    let root = repo.0.clone();
    let initial = build_index(&IndexRequest {
        root: root.clone(),
        ..Default::default()
    })
    .expect("initial 10k build");
    assert_eq!(initial.files_indexed, 10_000);
    assert_eq!(initial.files_reused, 0);

    // Edit 5 files, delete 1 file, add 1 new file.
    for i in 0..5 {
        repo.write(
            &format!("pkg_00/f_{i:02}.rs"),
            &format!(
                "pub fn edited_{i}() {{\n    // incremental_edited_needle shared_kernel_token\n}}\n"
            ),
        );
    }
    repo.remove("pkg_99/f_99.rs");
    repo.write(
        "pkg_99/brand_new.rs",
        "pub fn brand_new_entry() {\n    // incremental_added_needle shared_kernel_token\n}\n",
    );

    let incremental = build_index(&IndexRequest {
        root: root.clone(),
        ..Default::default()
    })
    .expect("incremental 10k build");
    assert_eq!(incremental.files_indexed, 10_000);
    assert_eq!(
        incremental.files_reused, 9_994,
        "unchanged 9,994 of 10,000 files should be reused"
    );

    let queries = [
        "incremental_edited_needle",
        "incremental_added_needle",
        "work_5050 bucket_50",
        "work_9999",
        "shared_kernel_token bucket_00",
    ];
    let incr_ranks: Vec<_> = queries
        .iter()
        .map(|q| {
            ranked_search(&RankedRequest {
                root: root.clone(),
                query: (*q).into(),
                path: String::new(),
                max_results: 20,
                fallback_max_files: 0,
                fallback_max_duration_ms: 0,
            })
            .expect("incremental rank")
        })
        .collect();
    let exact_req: Request = serde_json::from_value(json!({
        "root": root,
        "pattern": "incremental_edited_needle",
    }))
    .expect("exact request");
    let incr_exact = search(&exact_req).expect("incremental exact search");

    // Wipe the cache and perform a clean rebuild to verify exact parity.
    fs::remove_dir_all(root.join(".devcouncil/dcgrep")).expect("wipe cache");
    let clean = build_index(&IndexRequest {
        root: root.clone(),
        ..Default::default()
    })
    .expect("clean 10k build");
    assert_eq!(clean.files_indexed, 10_000);
    assert_eq!(clean.files_reused, 0);

    for (q, incr) in queries.iter().zip(incr_ranks.iter()) {
        let clean_resp = ranked_search(&RankedRequest {
            root: root.clone(),
            query: (*q).into(),
            path: String::new(),
            max_results: 20,
            fallback_max_files: 0,
            fallback_max_duration_ms: 0,
        })
        .expect("clean rank");

        let incr_pairs: Vec<(&str, f32)> = incr
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.score))
            .collect();
        let clean_pairs: Vec<(&str, f32)> = clean_resp
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.score))
            .collect();
        assert_eq!(
            incr_pairs.len(),
            clean_pairs.len(),
            "query `{q}` result count mismatch"
        );
        for ((ip, is), (cp, cs)) in incr_pairs.iter().zip(clean_pairs.iter()) {
            assert_eq!(ip, cp, "query `{q}` path order mismatch");
            assert!(
                (is - cs).abs() <= 1e-6,
                "query `{q}` score mismatch for {ip}: incr={is} vs clean={cs}"
            );
        }
    }

    let clean_exact = search(&exact_req).expect("clean exact search");
    assert_eq!(incr_exact.matches.len(), clean_exact.matches.len());
    assert_eq!(incr_exact.matches.len(), 5);
}

#[test]
fn live_fallback_scores_missing_stale_new_and_truncated_files_with_provenance() {
    // (a) Missing index: live-only fallback + bounded fallback_max_files
    let no_index = Repo::new("fallback-missing");
    for i in 0..10 {
        no_index.write(
            &format!("src/file_{i:02}.rs"),
            &format!("fn f_{i}() {{ let alpha_omega_needle = {i}; }}\n"),
        );
    }

    let (ok, full_live) = no_index.call("rank", json!({ "query": "alpha_omega_needle" }));
    assert!(ok, "live fallback rank must succeed: {full_live}");
    assert!(full_live["fallback_used"].as_bool().unwrap_or(false));
    assert_eq!(full_live["fallback_files_scored"].as_u64().unwrap_or(0), 10);
    assert_eq!(full_live["stale_files_rescored"].as_u64().unwrap_or(0), 0);
    assert!(!full_live["fallback_truncated"].as_bool().unwrap_or(false));
    assert_eq!(Repo::paths(&full_live).len(), 10);

    let (ok, bounded_live) = no_index.call(
        "rank",
        json!({ "query": "alpha_omega_needle", "fallback_max_files": 3 }),
    );
    assert!(ok, "bounded live fallback must succeed: {bounded_live}");
    assert!(bounded_live["fallback_used"].as_bool().unwrap_or(false));
    assert_eq!(
        bounded_live["fallback_files_scored"].as_u64().unwrap_or(0),
        3
    );
    assert!(
        bounded_live["fallback_truncated"]
            .as_bool()
            .unwrap_or(false)
    );

    // (b) Indexed repo with stale edit + newly created file
    let repo = Repo::new("fallback-stale-new");
    repo.write("src/a.rs", "fn a() { let baseline = 1; }\n");
    repo.write("src/b.rs", "fn b() { let baseline = 2; }\n");
    let (ok, _) = repo.call("index", json!({}));
    assert!(ok);

    // Edit src/a.rs and create src/c.rs after indexing.
    repo.write(
        "src/a.rs",
        "fn a() { let fallback_probe_token = 1; fallback_probe_token(); }\n",
    );
    repo.write("src/c.rs", "fn c() { let fallback_probe_token = 2; }\n");

    let (ok, reply) = repo.call("rank", json!({ "query": "fallback_probe_token" }));
    assert!(ok, "rank with stale + new must succeed: {reply}");
    let paths = Repo::paths(&reply);
    assert!(
        paths.contains(&"src/a.rs".to_string()),
        "edited stale file must be rescored and found: {reply}"
    );
    assert!(
        paths.contains(&"src/c.rs".to_string()),
        "newly created unindexed file must be found: {reply}"
    );
    assert_eq!(reply["fallback_used"], true);
    assert!(
        reply["stale_files_rescored"].as_u64().unwrap_or(0) >= 1,
        "stale file rescore count must be reported: {reply}"
    );
    assert!(
        reply["fallback_files_scored"].as_u64().unwrap_or(0) >= 1,
        "new file fallback count must be reported: {reply}"
    );

    // (c) Truncated index (`max_files: 3` on a 10-file repo)
    let partial = Repo::new("fallback-partial");
    for i in 0..10 {
        let extra = if i == 9 { "zephyrneedle" } else { "baseline" };
        partial.write(
            &format!("src/item_{i:02}.rs"),
            &format!("fn item_{i}() {{ let {extra} = 1; let shared_partial = 1; }}\n"),
        );
    }
    let (ok, idx) = partial.call("index", json!({ "max_files": 3 }));
    assert!(ok, "partial index build must succeed: {idx}");
    assert_eq!(idx["traversal_complete"], false);

    let (ok, rank_partial) = partial.call("rank", json!({ "query": "zephyrneedle" }));
    assert!(ok, "rank over partial index must succeed: {rank_partial}");
    assert_eq!(rank_partial["complete"], false);
    assert_eq!(rank_partial["fallback_used"], true);
    assert!(rank_partial["fallback_files_scored"].as_u64().unwrap_or(0) >= 1);
    assert_eq!(Repo::paths(&rank_partial), vec!["src/item_09.rs"]);
}

#[test]
fn wordpiece_30522_index_never_runs_code_v1_live_fallback() {
    const VOCAB: &[&str] = &[
        "[UNK]", "parse", "json", "server", "route", "handler", "##json", "gamma",
    ];
    const QUERY_WEIGHTS: &[f32] = &[0.0, 2.0, 3.0, 1.0, 1.0, 1.0, 2.5, 1.0];

    let repo = Repo::new("wordpiece-isolation");
    repo.write("src/alpha.rs", "fn alpha() { let x = 1; }\n");
    repo.write("src/beta.rs", "fn beta() { let y = 2; }\n");

    let header = json!({
        "schema": 1,
        "model": "fixture-encoder",
        "vocabulary": "wordpiece-30522",
        "vocab": VOCAB,
        "query_weights": QUERY_WEIGHTS,
        "parity": [
            {"text": "parse", "ids": [1]},
            {"text": "json", "ids": [2]},
            {"text": "parseJson", "ids": [1, 6]},
            {"text": "nothingatall", "ids": [0]},
        ],
    });
    let doc_a = json!({ "path": "src/alpha.rs", "total_terms": 10, "terms": [[1, 0.9]] });
    let doc_b = json!({ "path": "src/beta.rs", "total_terms": 10, "terms": [[2, 0.8]] });
    let encoding = format!("{header}\n{doc_a}\n{doc_b}\n");

    let (ok, idx) = repo.index_with_encoding(&encoding);
    assert!(ok, "wordpiece index must build: {idx}");

    // Modify an indexed file and add a new unindexed file with matching text.
    repo.write(
        "src/alpha.rs",
        "fn parse_json() { json parse json parse }\n",
    );
    repo.write(
        "src/new_unindexed.rs",
        "fn parse_json() { json parse json parse }\n",
    );

    let (ok, reply) = repo.call("rank", json!({ "query": "parse json" }));
    assert!(ok, "wordpiece rank must succeed: {reply}");
    assert_eq!(reply["vocabulary"], "wordpiece-30522");
    assert!(!reply["fallback_used"].as_bool().unwrap_or(false));
    assert_eq!(reply["fallback_files_scored"].as_u64().unwrap_or(0), 0);
    assert_eq!(reply["stale_files_rescored"].as_u64().unwrap_or(0), 0);
    assert!(!reply["fallback_truncated"].as_bool().unwrap_or(false));
    assert!(
        !Repo::paths(&reply).contains(&"src/new_unindexed.rs".to_string()),
        "wordpiece-30522 must NEVER score unindexed files via code-v1 live fallback: {reply}"
    );
}

#[test]
fn enterprise_budgets_and_cache_ceiling_propagation_work_and_enforce_hard_ceilings() {
    let repo = Repo::new("enterprise-budgets");
    repo.write("src/lib.rs", "pub fn enterprise_budget_sentinel() {}\n");

    // Accept enterprise budgets above old defaults (50k files, 128 MiB input, 64 MiB cache).
    let (ok, reply) = repo.call(
        "index",
        json!({
            "max_files": 100_000,
            "max_input_bytes": 512 * 1024 * 1024u64,
            "max_duration_secs": 600,
            "max_cache_file_bytes": 256 * 1024 * 1024u64,
            "max_file_bytes": 8 * 1024 * 1024u64,
            "max_terms_per_document": 50_000,
        }),
    );
    assert!(
        ok,
        "enterprise budgets within hard ceilings must succeed: {reply}"
    );
    assert_eq!(reply["files_indexed"], 1);

    // Verify manifest.json persisted the configured max_cache_file_bytes > 64 MiB.
    let manifest: Value = serde_json::from_str(
        &fs::read_to_string(repo.0.join(".devcouncil/dcgrep/manifest.json"))
            .expect("manifest.json"),
    )
    .expect("valid manifest.json");
    assert_eq!(manifest["max_cache_file_bytes"], 256 * 1024 * 1024u64);

    // Rank must open the slot using the persisted >64 MiB ceiling.
    let (ok, ranked) = repo.call("rank", json!({ "query": "enterprise_budget_sentinel" }));
    assert!(ok, "rank must open slot with >64 MiB ceiling: {ranked}");
    assert_eq!(Repo::paths(&ranked), vec!["src/lib.rs"]);

    // Reject values exceeding hard safety ceilings.
    let (ok, over_files) = repo.call("index", json!({ "max_files": 2_000_000 }));
    assert!(!ok);
    assert!(
        over_files["error"]
            .as_str()
            .unwrap_or("")
            .contains("max_files"),
        "expected max_files error: {over_files}"
    );

    let (ok, over_cache) = repo.call(
        "index",
        json!({ "max_cache_file_bytes": 2u64 * 1024 * 1024 * 1024 }),
    );
    assert!(!ok);
    assert!(
        over_cache["error"]
            .as_str()
            .unwrap_or("")
            .contains("max_cache_file_bytes"),
        "expected max_cache_file_bytes error: {over_cache}"
    );
}

#[test]
fn per_file_caps_exclude_by_default_and_index_when_raised() {
    let repo = Repo::new("per-file-caps");

    // 1. Oversized text file (~2.2 MiB > default 2 MiB, low term count)
    let mut big_text = String::with_capacity(2_300_000);
    big_text.push_str("pub fn oversized_monorepo_sentinel() {}\n");
    for _ in 0..23_000 {
        big_text.push_str("// --------------------------------------------------------------------------------------------------\n");
    }
    assert!(big_text.len() > 2 * 1024 * 1024);
    repo.write("src/oversized.rs", &big_text);

    // 2. Dense file (> default 20,000 terms, < 30,000 terms)
    let mut dense = String::with_capacity(300_000);
    for i in 0..22_000usize {
        let a = (b'a' + ((i / (26 * 26 * 26)) % 26) as u8) as char;
        let b = (b'a' + ((i / (26 * 26)) % 26) as u8) as char;
        let c = (b'a' + ((i / 26) % 26) as u8) as char;
        let d = (b'a' + (i % 26) as u8) as char;
        dense.push_str(&format!("tok{a}{b}{c}{d} "));
        if i % 20 == 19 {
            dense.push('\n');
        }
    }
    dense.push_str("densetermtail\n");
    repo.write("src/dense.rs", &dense);

    // Normal baseline file
    repo.write("src/normal.rs", "pub fn normal_file_token() {}\n");

    // Default build: oversized (>2 MiB) and dense (>20,000 terms) files are
    // admitted via windowed tokenization with explicit `windowed` provenance.
    let (ok, default_idx) = repo.call("index", json!({}));
    assert!(ok, "default index must succeed: {default_idx}");
    assert_eq!(
        default_idx["lexical_windowed_files"].as_u64(),
        Some(2),
        "oversized and dense files must be indexed via windowed tokenization by default: {default_idx}"
    );

    // Raised caps: both files fit within single-window bounds and are indexed
    // without windowed provenance.
    let (ok, raised_idx) = repo.call(
        "index",
        json!({
            "max_file_bytes": 4 * 1024 * 1024,
            "max_terms_per_document": 30_000,
        }),
    );
    assert!(ok, "raised-cap index must succeed: {raised_idx}");
    let raised_classes = raised_idx["lexical_unindexed_by_class"].as_object();
    assert!(
        raised_classes.map(|m| m.is_empty()).unwrap_or(true),
        "no files should remain unindexed once caps are raised: {raised_idx}"
    );
    assert_eq!(
        raised_idx["lexical_windowed_files"].as_u64().unwrap_or(0),
        0,
        "raised caps should index both files in a single window: {raised_idx}"
    );

    let (ok, big_rank) = repo.call("rank", json!({ "query": "oversized_monorepo_sentinel" }));
    assert!(ok, "rank oversized: {big_rank}");
    assert_eq!(Repo::paths(&big_rank), vec!["src/oversized.rs"]);
    assert!(!big_rank["fallback_used"].as_bool().unwrap_or(false));

    let (ok, dense_rank) = repo.call("rank", json!({ "query": "densetermtail" }));
    assert!(ok, "rank dense: {dense_rank}");
    assert_eq!(Repo::paths(&dense_rank), vec!["src/dense.rs"]);
    assert!(!dense_rank["fallback_used"].as_bool().unwrap_or(false));
}

/// DevMap ranks from inside the process that has the store open, and opening and
/// closing a store's files drops that process's SQLite locks. No ignore rule may
/// put the state directory back into the walk.
#[test]
fn an_ignore_file_cannot_admit_the_devmap_state_directory() {
    for (file, rules) in [
        (".gitignore", "*\n!*.*\n!*/\n"),
        (".gitignore", "!.devmap/\n"),
        (".ignore", "!.*\n"),
    ] {
        let repo = Repo::new("devmap-state");
        fs::create_dir_all(repo.0.join(".git")).expect("fixture git directory");
        repo.write(file, rules);
        repo.write("src/a.rs", "zebrafinch\n");
        repo.write(".devmap/codeintel/devmap.sqlite", "zebrafinch\n");
        repo.write(".devmap/codeintel/devmap.sqlite-shm", "zebrafinch\n");
        let paths = live_paths(&repo, "zebrafinch");
        assert_eq!(paths, ["src/a.rs"], "{file}: {rules:?}");
    }
}

/// The paths a ranking without an index returns, in order.
fn live_paths(repo: &Repo, query: &str) -> Vec<String> {
    let mut paths: Vec<String> = ranked_search(&RankedRequest {
        root: repo.0.clone(),
        query: query.into(),
        path: String::new(),
        max_results: 20,
        fallback_max_files: 0,
        fallback_max_duration_ms: 0,
    })
    .expect("live ranking")
    .files
    .into_iter()
    .map(|file| file.path)
    .collect();
    paths.sort();
    paths
}
