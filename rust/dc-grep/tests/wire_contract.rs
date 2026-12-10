//! Strict wire-contract tests against the live `dcgrep` binary.
//!
//! Every response shape is decoded through a `#[serde(deny_unknown_fields)]`
//! mirror so any newly added field on `health`, `search`, `files`, `index`, or
//! `rank` fails this test until every client across DevCouncil and Waylode is
//! updated to model it.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct StrictHealthLimits {
    max_results: usize,
    max_list_results: usize,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct StrictHealthCapabilities {
    fixed_strings: bool,
    include_hidden: bool,
    preserve_whitespace: bool,
    include_oversized: bool,
    include_symlinks: bool,
    precompose_unicode: bool,
    include_devcouncil: bool,
    ignore_dot_ignore: bool,
    include_git_tracked: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct StrictHealthReply {
    ok: bool,
    id: String,
    component: String,
    version: String,
    searcher: String,
    schema_version: u32,
    engine: String,
    index_engine: String,
    ranked_engines: Vec<String>,
    ranked_vocabularies: Vec<String>,
    limits: StrictHealthLimits,
    capabilities: StrictHealthCapabilities,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct StrictHit {
    path: String,
    line_number: u64,
    line: String,
    #[serde(default)]
    line_truncated: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct StrictSkipped {
    too_large: u64,
    binary: u64,
    unreadable: u64,
    unrepresentable_name: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct StrictSearchIndex {
    status: String,
    reason: Option<String>,
    files_indexed: usize,
    files_filtered: u64,
    files_stale: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct StrictSearchReply {
    ok: bool,
    schema_version: u32,
    pattern: String,
    count: usize,
    matches: Vec<StrictHit>,
    #[serde(default)]
    truncated: bool,
    #[serde(default)]
    limit: Option<usize>,
    files_searched: u64,
    #[serde(default)]
    files_pruned: u64,
    index: StrictSearchIndex,
    skipped: StrictSkipped,
    ignore_rules_applied: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct StrictListReply {
    ok: bool,
    schema_version: u32,
    count: usize,
    paths: Vec<String>,
    #[serde(default)]
    truncated: bool,
    #[serde(default)]
    limit: Option<usize>,
    skipped: StrictSkipped,
    ignore_rules_applied: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct StrictLeftOut {
    count: usize,
    sample: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct StrictIndexReply {
    ok: bool,
    schema_version: u32,
    engine: String,
    files_seen: usize,
    files_indexed: usize,
    files_unindexed: usize,
    walk_errors: usize,
    traversal_complete: bool,
    limit_reason: Option<String>,
    input_bytes: u64,
    postings: usize,
    cache_warning: Option<String>,
    lexical_files: usize,
    lexical_postings: usize,
    lexical_unindexed: usize,
    #[serde(default)]
    lexical_unindexed_by_class: BTreeMap<String, StrictLeftOut>,
    lexical_limit_reason: Option<String>,
    lexical_vocabulary: String,
    #[serde(default)]
    lexical_model: Option<String>,
    #[serde(default)]
    lexical_unmatched: usize,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct StrictRankedHit {
    path: String,
    score: f32,
    terms_present: usize,
    #[serde(default)]
    stale: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct StrictRankedReply {
    ok: bool,
    schema_version: u32,
    query: String,
    count: usize,
    files: Vec<StrictRankedHit>,
    #[serde(default)]
    truncated: bool,
    #[serde(default)]
    limit: Option<usize>,
    vocabulary: String,
    files_indexed: usize,
    files_seen: usize,
    complete: bool,
    lexical_limit_reason: Option<String>,
    walk_errors: usize,
    lexical_unindexed: usize,
    index_postings: usize,
    terms_unknown: usize,
    terms_total: usize,
    #[serde(default)]
    terms_dropped: usize,
    stale_files: usize,
}

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "dcgrep-wire-contract-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn write(&self, rel: &str, body: &str) {
        let path = self.0.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, body).unwrap();
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run_dcgrep(subcommand: &str, stdin_json: Option<&str>) -> String {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_dcgrep"));
    cmd.arg(subcommand)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if stdin_json.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd.spawn().expect("spawn dcgrep");
    if let Some(body) = stdin_json {
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(body.as_bytes())
            .unwrap();
    }
    let output = child.wait_with_output().expect("wait for dcgrep");
    assert!(
        output.status.success(),
        "dcgrep {subcommand} failed: status={:?} stdout={} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("utf-8 stdout")
}

fn inject_unknown_field(raw: &str) -> String {
    let mut val: serde_json::Value = serde_json::from_str(raw).unwrap();
    val.as_object_mut()
        .unwrap()
        .insert("unmodeled_wire_field".to_string(), serde_json::json!(true));
    serde_json::to_string(&val).unwrap()
}

#[test]
fn live_binary_responses_strictly_match_wire_contract_and_reject_unknown_fields() {
    let scratch = ScratchDir::new("roundtrip");
    scratch.write("src/alpha.rs", "fn needle_alpha() { /* alpha */ }\n");
    scratch.write("src/beta.rs", "fn needle_beta() { /* beta */ }\n");
    scratch.write("src/gamma.rs", "fn needle_gamma() { /* gamma */ }\n");
    let root = serde_json::to_string(&scratch.0).unwrap();

    // 1. health
    let health_raw = run_dcgrep("health", None);
    let health: StrictHealthReply =
        serde_json::from_str(&health_raw).expect("strict health decode");
    assert!(health.ok);
    assert_eq!(health.schema_version, dc_grep::SCHEMA_VERSION);
    assert_eq!(health.searcher, dc_grep::IDENTITY);
    assert!(
        serde_json::from_str::<StrictHealthReply>(&inject_unknown_field(&health_raw)).is_err(),
        "strict health decoder must reject unknown fields"
    );

    // 2. index
    let index_req = format!(r#"{{"root":{root}}}"#);
    let index_raw = run_dcgrep("index", Some(&index_req));
    let index: StrictIndexReply = serde_json::from_str(&index_raw).expect("strict index decode");
    assert!(index.ok);
    assert_eq!(index.schema_version, dc_grep::SCHEMA_VERSION);
    assert!(index.files_indexed >= 3);
    assert!(
        serde_json::from_str::<StrictIndexReply>(&inject_unknown_field(&index_raw)).is_err(),
        "strict index decoder must reject unknown fields"
    );

    // 3. search (truncated and non-truncated)
    for max_results in [0usize, 1usize] {
        let search_req =
            format!(r#"{{"pattern":"needle_","root":{root},"max_results":{max_results}}}"#);
        let search_raw = run_dcgrep("search", Some(&search_req));
        let search: StrictSearchReply =
            serde_json::from_str(&search_raw).expect("strict search decode");
        assert!(search.ok);
        assert_eq!(search.schema_version, dc_grep::SCHEMA_VERSION);
        assert_eq!(search.count, search.matches.len());
        assert!(
            serde_json::from_str::<StrictSearchReply>(&inject_unknown_field(&search_raw)).is_err(),
            "strict search decoder must reject unknown fields"
        );
    }

    // 4. files (truncated and non-truncated)
    for max_results in [0usize, 1usize] {
        let list_req = format!(r#"{{"root":{root},"max_results":{max_results}}}"#);
        let list_raw = run_dcgrep("files", Some(&list_req));
        let list: StrictListReply = serde_json::from_str(&list_raw).expect("strict files decode");
        assert!(list.ok);
        assert_eq!(list.schema_version, dc_grep::SCHEMA_VERSION);
        assert_eq!(list.count, list.paths.len());
        assert!(
            serde_json::from_str::<StrictListReply>(&inject_unknown_field(&list_raw)).is_err(),
            "strict files decoder must reject unknown fields"
        );
    }

    // 5. rank (truncated and non-truncated)
    for max_results in [0usize, 1usize] {
        let rank_req =
            format!(r#"{{"query":"needle alpha beta","root":{root},"max_results":{max_results}}}"#);
        let rank_raw = run_dcgrep("rank", Some(&rank_req));
        let rank: StrictRankedReply = serde_json::from_str(&rank_raw).expect("strict rank decode");
        assert!(rank.ok);
        assert_eq!(rank.schema_version, dc_grep::SCHEMA_VERSION);
        assert_eq!(rank.count, rank.files.len());
        assert!(
            serde_json::from_str::<StrictRankedReply>(&inject_unknown_field(&rank_raw)).is_err(),
            "strict rank decoder must reject unknown fields"
        );
    }
}
