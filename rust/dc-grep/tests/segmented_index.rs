mod support;

use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::{Duration, SystemTime};

struct Repo(PathBuf);

impl Repo {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "dcgrep-seg-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create repo");
        Self(dir)
    }

    fn write(&self, rel: &str, contents: impl AsRef<[u8]>) {
        let path = self.0.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(path, contents).expect("write fixture");
    }

    fn call(&self, command: &str, mut request: Value) -> (bool, Value) {
        request["root"] = json!(self.0);
        let (ok, stdout) = support::run(
            command,
            request.to_string().as_bytes(),
            Duration::from_secs(60),
        );
        let reply = serde_json::from_slice(&stdout).unwrap_or_else(|err| {
            panic!(
                "expected JSON from dcgrep {command}, got {:?}: {err}",
                String::from_utf8_lossy(&stdout)
            )
        });
        (ok, reply)
    }

    #[track_caller]
    fn index(&self) -> Value {
        let (ok, reply) = self.call("index", json!({}));
        assert!(ok, "index must succeed: {reply}");
        reply
    }

    #[track_caller]
    fn compact(&self) -> Value {
        let (ok, reply) = self.call("compact", json!({}));
        assert!(ok, "compact must succeed: {reply}");
        reply
    }

    #[track_caller]
    fn rank(&self, query: &str) -> Value {
        let (ok, reply) = self.call("rank", json!({ "query": query }));
        assert!(ok, "rank must succeed: {reply}");
        reply
    }

    fn manifest(&self) -> Value {
        let path = self.0.join(".devcouncil/dcgrep/manifest.json");
        serde_json::from_str(&fs::read_to_string(&path).expect("read manifest.json"))
            .expect("parse manifest.json")
    }

    fn segments_dir(&self) -> PathBuf {
        self.0.join(".devcouncil/dcgrep/segments")
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Criterion 1: Repositories with > 50,000 files index cleanly without hitting
/// any legacy global 50,000-file truncation ceiling.
#[test]
fn indexes_more_than_50000_files_with_complete_true() {
    let repo = Repo::new("scale-50k");
    // 50,050 files spread across 50 subdirectories (1,001 files each) to keep
    // directory entry lookups fast on any filesystem.
    let total = 50_050usize;
    for dir_idx in 0..50usize {
        let subdir = repo.0.join(format!("d{dir_idx:02}"));
        fs::create_dir_all(&subdir).unwrap();
        for file_idx in 0..1_001usize {
            let n = dir_idx * 1_001 + file_idx;
            let content = if n == 50_049 {
                "fn finalmonolithsentinel() {}\n"
            } else if n == 0 {
                "fn firstmonolithsentinel() {}\n"
            } else {
                "fn common_stub() {}\n"
            };
            fs::write(subdir.join(format!("f{file_idx:04}.rs")), content).unwrap();
        }
    }

    let built = repo.index();
    assert_eq!(built["files_seen"], total, "{built}");
    assert_eq!(built["files_indexed"], total, "{built}");
    assert_eq!(built["lexical_files"], total, "{built}");
    assert_eq!(built["traversal_complete"], true, "{built}");
    assert_eq!(built["limit_reason"], Value::Null, "{built}");
    assert_eq!(built["lexical_limit_reason"], Value::Null, "{built}");

    let ranked_last = repo.rank("finalmonolithsentinel");
    assert_eq!(ranked_last["complete"], true, "{ranked_last}");
    assert_eq!(ranked_last["files_indexed"], total, "{ranked_last}");
    assert_eq!(ranked_last["count"], 1, "{ranked_last}");
    assert_eq!(
        ranked_last["files"][0]["path"], "d49/f1000.rs",
        "{ranked_last}"
    );
}

/// Criterion 2: Modifying a small subset of files writes an append-only delta
/// segment without rewriting the base segment, while concurrent `dcgrep rank`
/// readers observe zero busy/lock-contention errors.
#[test]
fn delta_indexing_preserves_base_segment_and_never_blocks_concurrent_readers() {
    let repo = Repo::new("delta-concurrent");
    for i in 0..100 {
        let extra = if i == 99 { " deletedninety();" } else { "" };
        repo.write(
            &format!("src/mod_{i:03}.rs"),
            format!("pub fn handler_{i}() {{ process_request({i});{extra} }}\n"),
        );
    }
    let first = repo.index();
    assert_eq!(first["segments"], 1, "{first}");

    let manifest_before = repo.manifest();
    let base_id = manifest_before["segments"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let base_lex = repo.segments_dir().join(&base_id).join("lexical.bin");
    let base_mtime_before: SystemTime = fs::metadata(&base_lex).unwrap().modified().unwrap();

    // Spawn concurrent readers hammering `dcgrep rank` while delta builds run.
    let stop = Arc::new(AtomicBool::new(false));
    let reader_ok = Arc::new(AtomicUsize::new(0));
    let reader_err = Arc::new(AtomicUsize::new(0));
    let root_path = repo.0.clone();

    let mut handles = Vec::new();
    for _ in 0..4 {
        let stop = Arc::clone(&stop);
        let ok_count = Arc::clone(&reader_ok);
        let err_count = Arc::clone(&reader_err);
        let root = root_path.clone();
        handles.push(std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let req = json!({ "root": root, "query": "process_request handler" });
                let (ok, stdout) =
                    support::run("rank", req.to_string().as_bytes(), Duration::from_secs(15));
                if ok {
                    ok_count.fetch_add(1, Ordering::Relaxed);
                } else {
                    eprintln!(
                        "concurrent rank failed: {}",
                        String::from_utf8_lossy(&stdout)
                    );
                    err_count.fetch_add(1, Ordering::Relaxed);
                }
            }
        }));
    }

    // Modify 10 files, delete 2, add 2, and run delta indexing.
    for i in 0..10 {
        repo.write(
            &format!("src/mod_{i:03}.rs"),
            format!("pub fn handler_{i}() {{ delta_updated_request({i}); }}\n"),
        );
    }
    fs::remove_file(repo.0.join("src/mod_098.rs")).unwrap();
    fs::remove_file(repo.0.join("src/mod_099.rs")).unwrap();
    repo.write(
        "src/added_a.rs",
        "pub fn added_alpha() { process_request(1); }\n",
    );
    repo.write(
        "src/added_b.rs",
        "pub fn added_beta() { process_request(2); }\n",
    );

    let delta = repo.index();
    assert_eq!(delta["segments"], 2, "{delta}");
    assert_eq!(delta["files_indexed"], 100, "{delta}");
    assert_eq!(delta["lexical_files"], 100, "{delta}");

    // Ensure readers ran at least a few iterations during/after the delta build.
    std::thread::sleep(Duration::from_millis(50));
    stop.store(true, Ordering::Relaxed);
    for h in handles {
        h.join().unwrap();
    }

    assert_eq!(
        reader_err.load(Ordering::Relaxed),
        0,
        "concurrent readers must observe zero busy/lock errors"
    );
    assert!(
        reader_ok.load(Ordering::Relaxed) > 0,
        "expected concurrent readers to execute queries"
    );

    // Base segment must still be first in manifest and untouched on disk.
    let manifest_after = repo.manifest();
    assert_eq!(manifest_after["segments"][0]["id"], base_id);
    let base_mtime_after = fs::metadata(&base_lex).unwrap().modified().unwrap();
    assert_eq!(
        base_mtime_before, base_mtime_after,
        "base segment must not be rewritten during delta indexing"
    );

    // Delta segment carries tombstones for modified (10) + deleted (2) = 12 paths.
    let delta_tombstones = manifest_after["segments"][1]["tombstones"]
        .as_array()
        .unwrap();
    assert_eq!(delta_tombstones.len(), 12, "{manifest_after}");

    // Deleted files must not appear in ranked results.
    let deleted_q = repo.rank("deletedninety");
    assert_eq!(deleted_q["count"], 0, "{deleted_q}");
}

/// Criterion 3: Multi-segment BM25 scoring with tombstones matches both a
/// compacted single-segment index and a fresh full rebuild within floating-point
/// tolerance.
#[test]
fn multi_segment_bm25_scores_match_compacted_and_fresh_single_segment() {
    let repo = Repo::new("bm25-parity");
    let words = [
        "parser", "router", "socket", "buffer", "cache", "schema", "metric",
    ];
    for i in 0..35 {
        let mut body = String::new();
        for (slot, word) in words.iter().enumerate() {
            let count = (i * 5 + slot * 3) % 9;
            for _ in 0..count {
                body.push_str(word);
                body.push(' ');
            }
            body.push('\n');
        }
        repo.write(&format!("pkg/f{i:02}.rs"), body);
    }
    repo.index();

    // Delta 1: modify 5 files and delete 3.
    for i in 0..5 {
        repo.write(
            &format!("pkg/f{i:02}.rs"),
            "parser parser router socket schema schema schema\n",
        );
    }
    for i in 30..33 {
        fs::remove_file(repo.0.join(format!("pkg/f{i:02}.rs"))).unwrap();
    }
    repo.index();

    // Delta 2: modify 2 of the already-modified files again and add 3 new files.
    repo.write("pkg/f00.rs", "router cache cache metric\n");
    repo.write("pkg/f01.rs", "parser socket buffer buffer buffer\n");
    repo.write("pkg/new_a.rs", "parser router schema\n");
    repo.write("pkg/new_b.rs", "socket buffer metric metric\n");
    repo.write("pkg/new_c.rs", "cache schema router parser\n");
    let multi_built = repo.index();
    assert_eq!(multi_built["segments"], 3, "{multi_built}");

    let queries = [
        "parser router schema",
        "socket buffer metric",
        "cache router",
        "parser",
    ];
    let multi_results: Vec<Vec<(String, f64)>> = queries
        .iter()
        .map(|q| extract_scores(&repo.rank(q)))
        .collect();

    // Compact into a single segment and compare.
    let compacted = repo.compact();
    assert_eq!(compacted["segments_before"], 3, "{compacted}");
    assert_eq!(compacted["segments_after"], 1, "{compacted}");
    assert!(
        compacted["tombstones_purged"].as_u64().unwrap() > 0,
        "{compacted}"
    );

    for (q, expected) in queries.iter().zip(&multi_results) {
        let got = extract_scores(&repo.rank(q));
        assert_scores_match(q, "multi vs compacted", expected, &got);
    }

    // Fresh rebuild from scratch and compare.
    fs::remove_dir_all(repo.0.join(".devcouncil/dcgrep")).unwrap();
    let fresh = repo.index();
    assert_eq!(fresh["segments"], 1, "{fresh}");

    for (q, expected) in queries.iter().zip(&multi_results) {
        let got = extract_scores(&repo.rank(q));
        assert_scores_match(q, "multi vs fresh", expected, &got);
    }
}

fn extract_scores(reply: &Value) -> Vec<(String, f64)> {
    reply["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["path"].as_str().unwrap().to_string(),
                f["score"].as_f64().unwrap(),
            )
        })
        .collect()
}

fn assert_scores_match(query: &str, label: &str, left: &[(String, f64)], right: &[(String, f64)]) {
    assert_eq!(
        left.len(),
        right.len(),
        "{label} ({query}): hit count mismatch\nleft={left:?}\nright={right:?}"
    );
    for (idx, ((lp, ls), (rp, rs))) in left.iter().zip(right.iter()).enumerate() {
        assert_eq!(
            lp, rp,
            "{label} ({query}): rank {idx} path mismatch\nleft={left:?}\nright={right:?}"
        );
        assert!(
            (ls - rs).abs() <= 1e-5,
            "{label} ({query}): rank {idx} ({lp}) score mismatch: {ls} vs {rs}"
        );
    }
}

/// Criterion 4: Compaction defers reclaiming an unreferenced segment while a
/// reader holds a shared lease on `segment.lock`, and reclaims it once released;
/// auto-compaction triggers once delta segments exceed the threshold.
#[test]
fn compaction_respects_reader_leases_and_auto_compacts_past_threshold() {
    let repo = Repo::new("compact-leases");
    repo.write("a.rs", "fn alpha() { shared_term(); }\n");
    repo.write("b.rs", "fn beta() { shared_term(); }\n");
    repo.index();

    let old_id = repo.manifest()["segments"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let old_seg_dir = repo.segments_dir().join(&old_id);

    // Create a delta segment.
    repo.write("a.rs", "fn alpha_v2() { shared_term(); }\n");
    let delta = repo.index();
    assert_eq!(delta["segments"], 2, "{delta}");

    // Hold a shared reader lease on the old segment's `segment.lock`.
    let lease = fs::File::open(old_seg_dir.join("segment.lock")).expect("open segment.lock");
    lease.lock_shared().expect("acquire shared reader lease");

    // Compact while the lease is held: manifest advances to 1 new segment, but
    // the leased old segment directory must NOT be deleted yet.
    let compacted = repo.compact();
    assert_eq!(compacted["segments_before"], 2, "{compacted}");
    assert_eq!(compacted["segments_after"], 1, "{compacted}");
    assert!(
        old_seg_dir.exists(),
        "GC must not delete a segment while a reader holds a shared lease"
    );

    // Release the lease and trigger GC via another index/compact pass.
    drop(lease);
    repo.write("c.rs", "fn gamma() { shared_term(); }\n");
    repo.index();
    assert!(
        !old_seg_dir.exists(),
        "unreferenced segment should be reclaimed once reader lease is released"
    );

    // Auto-compaction: push past COMPACTION_SEGMENT_THRESHOLD (8) delta builds
    // and verify the manifest automatically compacts down.
    for round in 0..9 {
        repo.write(
            "b.rs",
            format!("fn beta_round_{round}() {{ shared_term(); }}\n"),
        );
        repo.index();
    }
    let final_manifest = repo.manifest();
    let seg_count = final_manifest["segments"].as_array().unwrap().len();
    assert!(
        seg_count <= 8,
        "auto-compaction should keep live segments <= 8, got {seg_count}: {final_manifest}"
    );
}

/// Criterion 5: Bounded streaming fallback scans newly created and stale files
/// on demand with exact provenance, and mixed-vocabulary manifests are refused.
#[test]
fn streaming_fallback_surfaces_new_and_stale_files_and_refuses_mixed_vocab() {
    let repo = Repo::new("streaming-fallback");
    repo.write("indexed.rs", "fn baseline_engine() { common_token(); }\n");
    repo.write("editable.rs", "fn editable_old() { common_token(); }\n");
    repo.index();

    // Add a brand-new unindexed file and edit an indexed file without re-indexing.
    repo.write(
        "brand_new.rs",
        "fn brand_new_feature() { zephyrfalcon(); common_token(); }\n",
    );
    repo.write(
        "editable.rs",
        "fn editable_new() { cobaltsparrow(); common_token(); }\n",
    );

    let r_new = repo.rank("zephyrfalcon");
    assert_eq!(r_new["count"], 1, "{r_new}");
    assert_eq!(r_new["files"][0]["path"], "brand_new.rs", "{r_new}");
    assert_eq!(r_new["files"][0]["fallback"], true, "{r_new}");
    assert!(
        r_new["fallback_files_scanned"].as_u64().unwrap_or(0) >= 1,
        "{r_new}"
    );
    assert_eq!(r_new["fallback_hits"], 1, "{r_new}");

    let r_stale = repo.rank("cobaltsparrow");
    assert_eq!(r_stale["count"], 1, "{r_stale}");
    assert_eq!(r_stale["files"][0]["path"], "editable.rs", "{r_stale}");
    assert_eq!(r_stale["files"][0]["fallback"], true, "{r_stale}");
    assert_eq!(r_stale["files"][0]["stale"], true, "{r_stale}");
    assert_eq!(r_stale["fallback_hits"], 1, "{r_stale}");

    // Strict vocabulary homogeneity: tamper manifest so a segment disagrees
    // with the manifest vocabulary, and verify `dcgrep rank` refuses it.
    let manifest_path = repo.0.join(".devcouncil/dcgrep/manifest.json");
    let mut manifest: Value =
        serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
    manifest["segments"][0]["vocabulary"] = json!("wordpiece-30522");
    fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();

    let (ok, err_reply) = repo.call("rank", json!({ "query": "common_token" }));
    assert!(
        !ok,
        "mixed-vocabulary manifest must be refused: {err_reply}"
    );
    let msg = err_reply["error"].as_str().unwrap_or("");
    assert!(
        msg.contains("vocabulary") || msg.contains("rebuild"),
        "expected actionable vocabulary error, got: {msg}"
    );
}

/// Criterion 6: Windowed tokenization indexes UTF-8 files exceeding 2 MiB or
/// 20,000 terms with explicit `windowed` provenance metadata.
#[test]
fn windowed_tokenization_indexes_oversized_and_high_term_utf8_files() {
    let repo = Repo::new("windowed-utf8");
    repo.write("small.rs", "fn small_anchor() {}\n");

    // > 2 MiB UTF-8 file with a unique sentinel at the very end.
    let mut big = "paddingword ".repeat(200_000); // ~2.4 MiB
    big.push_str("\ntailwindowsentinel\n");
    repo.write("oversized.txt", &big);

    // > 20,000 distinct terms with a unique sentinel past the 20k boundary.
    let mut many = String::new();
    for n in 0..22_000u32 {
        let word: String = (0..6)
            .map(|digit| (b'a' + ((n / 26u32.pow(digit)) % 26) as u8) as char)
            .collect();
        many.push_str(&word);
        many.push(' ');
    }
    many.push_str("pastcapsentinel\n");
    repo.write("many_terms.txt", &many);

    let built = repo.index();
    assert_eq!(built["lexical_unindexed"], 0, "{built}");
    assert_eq!(built["lexical_windowed_files"], 2, "{built}");
    assert_eq!(built["lexical_files"], 3, "{built}");

    let r_big = repo.rank("tailwindowsentinel");
    assert_eq!(r_big["complete"], true, "{r_big}");
    assert_eq!(r_big["count"], 1, "{r_big}");
    assert_eq!(r_big["files"][0]["path"], "oversized.txt", "{r_big}");
    assert_eq!(r_big["files"][0]["windowed"], true, "{r_big}");
    assert_eq!(r_big["windowed_files"], 2, "{r_big}");

    let r_many = repo.rank("pastcapsentinel");
    assert_eq!(r_many["complete"], true, "{r_many}");
    assert_eq!(r_many["count"], 1, "{r_many}");
    assert_eq!(r_many["files"][0]["path"], "many_terms.txt", "{r_many}");
    assert_eq!(r_many["files"][0]["windowed"], true, "{r_many}");

    // Ensure non-UTF-8 oversized binary is still excluded cleanly.
    let mut png = vec![0x89, b'P', b'N', b'G', 0, 0, 0];
    png.resize(3 * 1024 * 1024, 0x7f);
    repo.write("image.png", png);
    let rebuilt = repo.index();
    assert_eq!(rebuilt["lexical_unindexed"], 0, "{rebuilt}");
    assert_eq!(rebuilt["lexical_windowed_files"], 2, "{rebuilt}");
    assert!(Path::new(&repo.0.join(".devcouncil/dcgrep/manifest.json")).exists());
}
