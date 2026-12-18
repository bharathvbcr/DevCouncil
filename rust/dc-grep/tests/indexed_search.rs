use std::fs;
use std::fs::TryLockError;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

mod support;

/// How long a `dcgrep` call may take while the cache lock is held against it.
///
/// Not a speed limit. The writer-contention test below holds the lock across
/// the call and releases it only after the call returns, so an implementation
/// that waited for the lock would be waiting for something that never
/// arrives: the choice is between returning in milliseconds and never
/// returning at all. Measured worst case for both calls together, on a machine
/// with all 18 cores saturated, was 28ms — so this is roughly a thousandfold
/// margin over the fast branch, and still finite over the hung one.
const UNBLOCKED: Duration = Duration::from_secs(30);

/// How long the fixture will wait to take a lock that is held by nobody.
///
/// An flock belongs to the open file description, so any process that holds
/// one and then spawns a child leaks a duplicate into it until it execs — and
/// this process spawns `dcgrep` children from eight threads throughout. The
/// product side of this is `WRITER_LOCK_SETTLES` in `index.rs`, which is what
/// keeps `dcgrep index` from reporting a phantom lock as "busy". This constant
/// covers the half `build_index` cannot: the fixture taking the lock itself.
const LOCK_SETTLES: Duration = Duration::from_secs(5);

struct Repo(PathBuf);

impl Repo {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "dcgrep-index-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).expect("fresh fixture");
        Self(root)
    }

    fn write(&self, path: &str, contents: impl AsRef<[u8]>) {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn call(&self, command: &str, request: Value) -> (bool, Value) {
        self.call_within(command, request, support::CALL_BOUND)
    }

    /// `call`, but refusing to wait past `within`.
    ///
    /// A test that asserts a call did not block cannot do it after the fact: a
    /// check placed below an unbounded wait only runs once that wait has
    /// already returned, which is the one case it does not need to check. The
    /// bound has to sit on the wait itself, and that is what turns "hangs the
    /// suite" into "fails this test, with a reason".
    fn call_within(&self, command: &str, mut request: Value, within: Duration) -> (bool, Value) {
        request["root"] = json!(self.0);
        let (ok, stdout) = support::run(command, request.to_string().as_bytes(), within);
        let reply = serde_json::from_slice(&stdout).expect("one JSON reply");
        (ok, reply)
    }

    // `track_caller` on both helpers because every test reaches the searcher
    // and the indexer through them: without it each of the ~40 call sites
    // reports the same two lines in here, and a failure says which assertion
    // broke but not which call broke it.
    #[track_caller]
    fn index(&self) -> Value {
        let (ok, reply) = self.call("index", json!({}));
        assert!(ok, "index command must succeed: {reply}");
        assert_eq!(reply["engine"], "tgrep-core");
        reply
    }

    #[track_caller]
    fn search(&self, pattern: &str) -> Value {
        let (ok, reply) = self.call("search", json!({"pattern": pattern}));
        assert!(ok, "search must succeed: {reply}");
        reply
    }

    fn slot(&self) -> PathBuf {
        let cache = self.0.join(".devcouncil/dcgrep");
        let manifest: Value =
            serde_json::from_slice(&fs::read(cache.join("manifest.json")).unwrap()).unwrap();
        let segs = manifest["segments"].as_array().unwrap();
        cache
            .join("segments")
            .join(segs.last().unwrap()["id"].as_str().unwrap())
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).expect("remove fixture");
    }
}

#[test]
fn indexed_search_filters_unchanged_files_without_changing_matches() {
    let repo = Repo::new();
    repo.write("hit.rs", b"fn needle() {}\n");
    for n in 0..24 {
        repo.write(&format!("miss{n}.rs"), b"fn unrelated() {}\n");
    }
    let before = repo.search("needle");
    assert_eq!(before["files_searched"], 25);
    let built = repo.index();
    assert_eq!(built["files_indexed"], 25);
    let after = repo.search("needle");
    assert_eq!(after["matches"], before["matches"]);
    #[cfg(unix)]
    {
        assert_eq!(after["index"]["status"], "used");
        assert_eq!(after["index"]["files_filtered"], 24);
        assert_eq!(after["files_searched"], 1);
    }
}

#[test]
fn edits_new_files_deletions_and_ignore_changes_remain_visible() {
    let repo = Repo::new();
    repo.write("old.rs", "no match\n");
    repo.write("gone.rs", "needle\n");
    repo.write(".gitignore", "ignored.rs\n");
    repo.write("ignored.rs", "needle\n");
    repo.index();
    repo.write("old.rs", "needle\n");
    repo.write("new.rs", "needle\n");
    fs::remove_file(repo.0.join("gone.rs")).unwrap();
    repo.write(".gitignore", "new.rs\n");
    let result = repo.search("needle");
    assert_eq!(result["count"], 2, "{result}");
    let mut paths: Vec<_> = result["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["path"].as_str().unwrap())
        .collect();
    paths.sort();
    assert_eq!(paths, ["ignored.rs", "old.rs"]);
}

#[test]
fn regexes_and_non_utf8_files_keep_live_search_semantics() {
    let repo = Repo::new();
    repo.write("text.rs", "foo bar Straße Kelvin Äpple\n");
    repo.write("bytes.txt", b"foo\xffbar\n");
    repo.write("binary.dat", b"foo\0bar\n");
    let patterns = [
        "foo|bar",
        "foo.*bar",
        "[fb]",
        ".*",
        "(?i)kelvin",
        "(?-u:foo\\xFFbar)",
        "Straße",
        "foo?",
        "(?:foo|missing)",
        "\\bbar\\b",
    ];
    let before: Vec<_> = patterns.iter().map(|p| repo.search(p)).collect();
    repo.index();
    for (pattern, expected) in patterns.iter().zip(before) {
        let actual = repo.search(pattern);
        assert_eq!(
            actual["matches"], expected["matches"],
            "{pattern}: {actual}"
        );
        assert_eq!(
            actual["skipped"], expected["skipped"],
            "{pattern}: {actual}"
        );
    }
    let (ok, invalid) = repo.call("search", json!({"pattern":"["}));
    assert!(!ok);
    assert_eq!(invalid["ok"], false);
}

#[cfg(unix)]
#[test]
fn restoring_mtime_does_not_hide_a_same_size_edit() {
    let repo = Repo::new();
    repo.write("edit.rs", "absent\n");
    let path = repo.0.join("edit.rs");
    let mtime = fs::metadata(&path).unwrap().modified().unwrap();
    repo.index();
    repo.write("edit.rs", "needle\n");
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    let result = repo.search("needle");
    assert_eq!(result["count"], 1, "{result}");
    assert_eq!(result["index"]["files_stale"], 1);
}

#[test]
fn capped_index_covers_only_its_sample_and_searches_every_other_file() {
    let repo = Repo::new();
    for n in 0..10 {
        repo.write(&format!("file{n}.rs"), "needle\n");
    }
    let (ok, built) = repo.call("index", json!({"max_files":2}));
    assert!(ok, "{built}");
    assert_eq!(built["files_indexed"], 2);
    assert_eq!(built["traversal_complete"], false);
    assert_eq!(built["limit_reason"], "files");
    assert!(built["files_seen"].as_u64().unwrap() > 2);
    assert_eq!(repo.search("needle")["count"], 10);
    // Budgets above 50,000 are accepted up to the hard safety ceiling (1,000,000).
    let (ok, built_big) = repo.call("index", json!({"max_files":50_001}));
    assert!(ok, "{built_big}");
    assert_eq!(built_big["files_indexed"], 10);
    assert_eq!(built_big["traversal_complete"], true);
    let (ok, error) = repo.call("index", json!({"max_files":1_000_001}));
    assert!(!ok);
    assert!(error["error"].as_str().unwrap().contains("ceiling"));
}

#[test]
fn corrupt_or_missing_index_files_fall_back_and_rebuild_recovers() {
    let repo = Repo::new();
    repo.write("hit.rs", "needle\n");
    repo.write("miss.rs", "other\n");
    for name in [
        "index.bin",
        "lookup.bin",
        "files.bin",
        "filestamps.json",
        "meta.json",
    ] {
        repo.index();
        fs::write(repo.slot().join(name), b"broken").unwrap();
        let result = repo.search("needle");
        assert_eq!(result["count"], 1, "{name}: {result}");
        assert_eq!(result["index"]["status"], "scan");
        assert!(result["index"]["reason"].as_str().unwrap().len() > 5);
    }
    repo.index();
    fs::remove_file(repo.slot().join("files.bin")).unwrap();
    assert_eq!(repo.search("needle")["count"], 1);
    repo.index();
    #[cfg(unix)]
    assert_eq!(repo.search("needle")["index"]["files_filtered"], 1);
}

#[test]
fn writer_contention_falls_back_without_blocking_or_publishing() {
    let repo = Repo::new();
    repo.write("hit.rs", "needle\n");
    repo.index();
    let build_lock = fs::File::options()
        .read(true)
        .write(true)
        .open(repo.0.join(".devcouncil/dcgrep/writer.lock"))
        .unwrap();
    let acquired = Instant::now() + LOCK_SETTLES;
    loop {
        match build_lock.try_lock() {
            Ok(()) => break,
            Err(TryLockError::Error(err)) => {
                panic!("the fixture's writer lock is unusable: {err}")
            }
            Err(TryLockError::WouldBlock) => {
                assert!(
                    Instant::now() < acquired,
                    "the fixture could not take writer.lock"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
    // Holding `writer.lock` blocks concurrent `index` builds without blocking
    // `search` from reading published segments.
    let (searched, result) = repo.call_within("search", json!({"pattern": "needle"}), UNBLOCKED);
    assert!(searched, "search must succeed: {result}");
    assert_eq!(result["count"], 1);
    #[cfg(unix)]
    assert_eq!(result["index"]["status"], "used");
    let (ok, failure) = repo.call_within("index", json!({}), UNBLOCKED);
    assert!(!ok);
    assert!(failure["error"].as_str().unwrap().contains("busy"));
    drop(build_lock);

    // Holding an active segment's lock exclusively forces `search` to fall back
    // to live scan without blocking.
    let manifest: Value =
        serde_json::from_slice(&fs::read(repo.0.join(".devcouncil/dcgrep/manifest.json")).unwrap())
            .unwrap();
    let active_seg = manifest["segments"][0]["id"].as_str().unwrap();
    let seg_lock = fs::File::options()
        .read(true)
        .write(true)
        .open(repo.0.join(format!(
            ".devcouncil/dcgrep/segments/{active_seg}/segment.lock"
        )))
        .unwrap();
    let acquired = Instant::now() + LOCK_SETTLES;
    loop {
        match seg_lock.try_lock() {
            Ok(()) => break,
            Err(TryLockError::Error(err)) => {
                panic!("the fixture's segment lock is unusable: {err}")
            }
            Err(TryLockError::WouldBlock) => {
                assert!(
                    Instant::now() < acquired,
                    "the fixture could not take the active segment lock"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
    let (searched, result) = repo.call_within("search", json!({"pattern": "needle"}), UNBLOCKED);
    assert!(searched, "search must succeed: {result}");
    assert_eq!(result["count"], 1);
    assert_eq!(result["index"]["status"], "scan");
    drop(seg_lock);
    // Plain `index()` on purpose. Absorbing the phantom lock is the
    // product's job now (`WRITER_LOCK_SETTLES`), so this asserts the
    // contract instead of working around it: if that retry ever regresses,
    // this line fails with the refusal rather than hiding it.
    repo.index();
}

#[test]
fn repeated_builds_recycle_two_slots_and_preserve_search() {
    let repo = Repo::new();
    for n in 0..5 {
        repo.write("hit.rs", format!("needle{n}\n"));
        repo.index();
        assert_eq!(repo.search(&format!("needle{n}"))["count"], 1);
    }
    // Cache directory holds only manifest.json, writer.lock, and segments/.
    let entries: Vec<_> = fs::read_dir(repo.0.join(".devcouncil/dcgrep"))
        .unwrap()
        .collect();
    assert_eq!(
        entries.len(),
        3,
        "only manifest.json, writer.lock, and segments/"
    );
}

#[test]
fn empty_index_and_encoding_fallbacks_preserve_live_results() {
    let repo = Repo::new();
    assert_eq!(repo.index()["files_indexed"], 0);
    assert_eq!(repo.search("needle")["count"], 0);
    repo.write("utf8.txt", b"\xef\xbb\xbfneedle\n");
    repo.write("utf16.txt", b"\xff\xfen\0e\0e\0d\0l\0e\0\n\0");
    repo.write("bytes.txt", b"needle\xff\n");
    repo.write("binary.txt", b"needle\0\n");
    let before = repo.search("needle");
    assert_eq!(repo.index()["files_indexed"], 0);
    let after = repo.search("needle");
    assert_eq!(before["matches"], after["matches"]);
    assert_eq!(before["skipped"], after["skipped"]);
}

#[test]
fn subdirectory_case_insensitive_and_include_ignored_requests_keep_their_scope() {
    let repo = Repo::new();
    repo.write("src/main.rs", "NEEDLE\nneedle\n");
    repo.write("other.rs", "needle\n");
    repo.write(".gitignore", "ignored.rs\n");
    repo.write("ignored.rs", "needle\n");
    let requests = [
        json!({"pattern":"needle", "path":"src"}),
        json!({"pattern":"needle", "include_ignored":true}),
        json!({"pattern":"needle", "case_insensitive":true}),
        json!({"pattern":"needle", "max_results":1}),
    ];
    let before: Vec<_> = requests
        .iter()
        .map(|r| repo.call("search", r.clone()).1)
        .collect();
    repo.index();
    for (request, before) in requests.into_iter().zip(before) {
        let (ok, after) = repo.call("search", request.clone());
        assert!(ok, "{after}");
        assert_eq!(before["matches"], after["matches"], "{request}");
        assert_eq!(before["truncated"], after["truncated"], "{request}");
    }
}

#[cfg(unix)]
#[test]
fn cache_and_source_symlinks_cannot_redirect_indexing() {
    use std::os::unix::fs::symlink;
    let outside = Repo::new();
    outside.write("private.rs", "needle\n");
    let repo = Repo::new();
    repo.write("safe.rs", "other\n");
    symlink(outside.0.join("private.rs"), repo.0.join("link.rs")).unwrap();
    assert_eq!(repo.index()["files_indexed"], 1);
    fs::remove_file(repo.0.join("safe.rs")).unwrap();
    symlink(outside.0.join("private.rs"), repo.0.join("safe.rs")).unwrap();
    assert_eq!(repo.search("needle")["count"], 0);

    let redirected = Repo::new();
    symlink(&outside.0, redirected.0.join(".devcouncil")).unwrap();
    let (ok, reply) = redirected.call("index", json!({}));
    assert!(!ok, "{reply}");
    assert!(!outside.0.join("dcgrep").exists());
}

#[test]
fn rebuilding_repairs_a_corrupt_pointer_instead_of_requiring_manual_cleanup() {
    let repo = Repo::new();
    repo.write("hit.rs", "needle\n");
    repo.index();
    repo.write(".devcouncil/dcgrep/manifest.json", "broken");
    let fallback = repo.search("needle");
    assert_eq!(fallback["count"], 1);
    assert_eq!(fallback["index"]["status"], "scan");
    let rebuilt = repo.index();
    assert!(
        rebuilt["cache_warning"]
            .as_str()
            .unwrap()
            .contains("manifest")
    );
    assert_eq!(repo.search("needle")["count"], 1);
}

#[test]
fn indexed_search_supports_fixed_strings_and_include_hidden() {
    let repo = Repo::new();
    repo.write("src/lib.rs", "fn hit() { let _ = \"needle (a+)+\"; }\n");
    repo.write("src/miss.rs", "fn other() {}\n");
    repo.write("src/ws.txt", "   \n");
    repo.write(".github/ci.yml", "run: needle (a+)+\n");
    repo.index();

    // Literal search with metacharacters uses trigram index and still inspects hidden files.
    let (ok, res) = repo.call(
        "search",
        json!({
            "pattern": "needle (a+)+",
            "fixed_strings": true,
            "include_hidden": true,
        }),
    );
    assert!(ok, "{res}");
    #[cfg(unix)]
    assert_eq!(res["index"]["status"], "used");
    let mut paths: Vec<&str> = res["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["path"].as_str().unwrap())
        .collect();
    paths.sort();
    assert_eq!(paths, vec![".github/ci.yml", "src/lib.rs"]);

    // 3-space literal has one trigram and uses the trigram index.
    let (ok, ws3) = repo.call(
        "search",
        json!({
            "pattern": "   ",
            "fixed_strings": true,
        }),
    );
    assert!(ok, "{ws3}");
    #[cfg(unix)]
    assert_eq!(ws3["index"]["status"], "used");
    assert_eq!(ws3["matches"][0]["path"], "src/ws.txt");

    // 2-space literal is shorter than one trigram and falls back to live scan.
    let (ok, ws2) = repo.call(
        "search",
        json!({
            "pattern": "  ",
            "fixed_strings": true,
        }),
    );
    assert!(ok, "{ws2}");
    #[cfg(unix)]
    assert_eq!(ws2["index"]["status"], "scan");
    assert_eq!(ws2["matches"][0]["path"], "src/ws.txt");

    // Health advertises the explorer capabilities under schema_version 1.
    let (ok, health) = support::run("health", b"", support::CALL_BOUND);
    assert!(ok);
    let health: Value = serde_json::from_slice(&health).expect("health JSON");
    assert_eq!(health["schema_version"], 1);
    for cap in [
        "fixed_strings",
        "include_hidden",
        "preserve_whitespace",
        "include_oversized",
        "include_symlinks",
        "precompose_unicode",
        "include_devcouncil",
        "ignore_dot_ignore",
        "include_git_tracked",
    ] {
        assert_eq!(
            health["capabilities"][cap], true,
            "missing cap {cap}: {health}"
        );
    }
}
