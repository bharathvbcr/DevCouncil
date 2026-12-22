//! Parity and streaming-contract test for Stage 1–4 sidecar streaming and early
//! `Extraction` field shedding.
//!
//! Verifies:
//! 1. `CURRENT_SCHEMA_VERSION == 45` and `MIN_READER_SCHEMA_VERSION == 30` are preserved.
//! 2. `SpilledExtractionPayloadsBuilder`, `shed_stage1_streamed_fields`,
//!    `Resolver::index_extractions_streaming`, `DiskResolutionChunkSink::new_streaming`,
//!    `Resolver::resolve_all_streaming_with_loader`, `encode_resolver_snapshot_zst_to_temp_file`,
//!    `read_edges_only_and_split_sidecars`, `shed_post_resolution_fields`,
//!    `analyze_with_packages_streaming`, and streamed Stage 4 persistence produce
//!    identical `snapshots`, `explore`, `impact`, `ask`, `dead`, and `status`
//!    results compared to the non-streaming in-memory path.
//! 3. All temporary sidecars live in `std::env::temp_dir()` and are automatically
//!    unlinked on `Drop` (zero orphan files).
//! 4. End-to-end `devmap build --full` populates `delta_resolution_meta` and
//!    `delta_file_state` so a subsequent 1-file edit takes the `delta_index_used`
//!    fast path.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use devmap_resolve::resolver::{SeamIndexState, DEFAULT_RESOLUTION_CHUNK_SIZE};
use devmap_resolve::{ResolutionLimits, Resolver};
use devmap_store::reuse_cache::{DiskResolutionChunkSink, SpilledExtractionPayloadsBuilder};
use devmap_store::{
    encode_resolver_snapshot_zst_to_temp_file, encode_seam_state_zst, serialize_delta_limits_json,
    serialize_delta_usage_json, DeltaGenerationPersist, GenerationWriteOpts, Store,
};
use rusqlite::Connection;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TestTempDir(PathBuf);

impl TestTempDir {
    fn new(prefix: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("devmap_{prefix}_{}_{seq}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn devmap_bin() -> &'static str {
    env!("CARGO_BIN_EXE_devmap")
}

fn write_fixture_repo(repo: &Path) {
    std::fs::create_dir_all(repo.join("src")).expect("mkdir src");
    std::fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"stream_parity\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("write Cargo.toml");
    std::fs::write(
        repo.join("src/lib.rs"),
        r#"
pub mod helper;

pub fn entry(x: i32) -> i32 {
    let msg = "stream-parity-literal";
    let _ = msg.len();
    helper::compute(x)
}

fn unused_local_helper() -> i32 {
    let tag = "dead-literal";
    let _ = tag.len();
    missing_external_call()
}
"#,
    )
    .expect("write src/lib.rs");
    std::fs::write(
        repo.join("src/helper.rs"),
        r#"
pub fn compute(v: i32) -> i32 {
    let doubled = v * 2;
    let _ = unknown_receiver.ping(doubled);
    doubled + 1
}

pub fn unused_exported_helper() -> i32 {
    42
}
"#,
    )
    .expect("write src/helper.rs");
    std::fs::write(
        repo.join("src/app.ts"),
        r#"
export function formatLabel(name: string): string {
    console.log("ts-literal", name);
    return helperLabel(name);
}

function helperLabel(name: string): string {
    return name.trim();
}

function deadTsHelper(): number {
    return nonexistentGlobal();
}
"#,
    )
    .expect("write src/app.ts");
}

fn run_cli_json(db: &Path, args: &[&str]) -> serde_json::Value {
    let out = Command::new(devmap_bin())
        .args(["--db", db.to_str().unwrap(), "--json"])
        .args(args)
        .output()
        .expect("run devmap cli");
    assert!(
        out.status.success(),
        "devmap {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("parse devmap json output")
}

fn normalize_volatile(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(map) => {
            for key in [
                "db_path",
                "db_bytes",
                "db_size_bytes",
                "built_at",
                "build_ms",
                "last_build_ms",
                "elapsed_ms",
                "wal_bytes",
                "store_bytes",
                "verified_age_ms",
                "store",
                "created_at",
            ] {
                map.remove(key);
            }
            for child in map.values_mut() {
                normalize_volatile(child);
            }
        }
        serde_json::Value::Array(arr) => {
            for child in arr {
                normalize_volatile(child);
            }
        }
        _ => {}
    }
}

#[test]
fn streaming_sidecars_and_early_shedding_match_in_memory_and_leave_no_orphans() {
    assert_eq!(devmap_store::CURRENT_SCHEMA_VERSION, 45);
    assert_eq!(devmap_store::MIN_READER_SCHEMA_VERSION, 30);

    let dir = TestTempDir::new("stream_sidecars_parity");
    let repo = dir.path().join("repo");
    write_fixture_repo(&repo);

    let scanned = devmap_extract::scan_tree(&repo).expect("scan fixture");
    let refs: Vec<devmap_extract::FileRef<'_>> = scanned
        .sources
        .iter()
        .map(|(p, s)| devmap_extract::FileRef {
            path: p.as_str(),
            source: s.as_str(),
        })
        .collect();
    let (in_mem_extractions, _) = devmap_extract::extract_all_with_budgets(
        &refs,
        None,
        devmap_extract::ParseBudgets::default(),
        None,
    );
    assert!(in_mem_extractions.len() >= 3);

    let limits = ResolutionLimits::default();
    let manifests = devmap_extract::collect_project_manifests(&repo).expect("collect manifests");

    // --- Path A: In-memory baseline ---
    let mut mem_resolver = Resolver::new();
    mem_resolver.index_project_manifests(&manifests);
    mem_resolver.index_extractions(&in_mem_extractions);
    let mem_res = mem_resolver
        .resolve_all_with_limits(&in_mem_extractions, limits)
        .expect("in-memory resolve");
    let mem_analysis = devmap_analyze::analyze_with_packages(
        &in_mem_extractions,
        &mem_res,
        devmap_analyze::DiscoveryCoverage::default(),
        None,
    );
    let mem_arch = devmap_store::architecture::derive_generation_architecture(
        0,
        &in_mem_extractions,
        &mem_res,
        &mem_analysis,
    );
    let mem_db = dir.path().join("mem.sqlite");
    let mem_store = Store::open(&mem_db).expect("open mem store");
    mem_store
        .save_generation_timed_with_policy(
            &in_mem_extractions,
            &mem_res,
            &mem_analysis,
            GenerationWriteOpts {
                repo_root: Some(repo.canonicalize().unwrap().to_string_lossy().into_owned()),
                architecture: Some(mem_arch),
                ..Default::default()
            },
            "0000000000000000000000000000000000000000",
            None,
            None,
        )
        .expect("save mem generation");
    drop(mem_store);

    // --- Path B: Full Stage 1–4 streaming + early field shedding ---
    let mut builder =
        SpilledExtractionPayloadsBuilder::new(in_mem_extractions.len()).expect("stage1 builder");
    builder
        .push_chunk(&in_mem_extractions)
        .expect("push stage1 chunk");
    let spilled = Arc::new(builder.finish().expect("finish stage1 sidecar"));
    let stage1_sidecar_path = spilled.path().to_path_buf();
    let stage1_resolve_path = spilled.resolve_path().to_path_buf();
    assert!(stage1_sidecar_path.exists());
    assert!(stage1_sidecar_path.starts_with(std::env::temp_dir()));
    assert!(stage1_resolve_path.exists());
    assert!(stage1_resolve_path.starts_with(std::env::temp_dir()));

    let mut slim_extractions = in_mem_extractions.clone();
    for ext in &mut slim_extractions {
        ext.shed_stage1_streamed_fields();
        assert_eq!(ext.calls.capacity(), 0, "calls must be shed in Stage 1");
        assert_eq!(
            ext.literals.capacity(),
            0,
            "literals must be shed in Stage 1"
        );
        assert_eq!(
            ext.clone_blocks.capacity(),
            0,
            "clone_blocks must be shed in Stage 1"
        );
        assert_eq!(
            ext.local_bindings.capacity(),
            0,
            "local_bindings must be shed in Stage 1"
        );
        assert!(ext.source_code.is_none(), "source_code must be shed");
    }

    let mut stream_resolver = Resolver::new();
    stream_resolver.index_project_manifests(&manifests);
    stream_resolver
        .index_extractions_streaming(&slim_extractions, 2, |range| {
            spilled.load_extractions_chunk(range)
        })
        .expect("streaming index");

    let mut sink =
        DiskResolutionChunkSink::new_streaming(&repo, false, false, true).expect("init chunk sink");
    let empty_reused = BTreeMap::new();
    let summary = stream_resolver
        .resolve_all_streaming_with_loader(
            &slim_extractions,
            limits,
            &empty_reused,
            2,
            |range| spilled.load_extractions_chunk(range),
            &mut sink,
        )
        .expect("streaming resolve");
    let sidecars = sink.finish().expect("finish chunk sink");
    let snap_file = Arc::new(
        encode_resolver_snapshot_zst_to_temp_file(&stream_resolver).expect("spill snapshot"),
    );
    let snap_path = snap_file.path().to_path_buf();
    assert!(snap_path.exists());
    assert!(snap_path.starts_with(std::env::temp_dir()));
    drop(stream_resolver);

    let seam_state = SeamIndexState::from_extractions(&slim_extractions);
    let delta_persist = DeltaGenerationPersist {
        resolver_snapshot_blob: None,
        resolver_patch: None,
        seam_state_blob: encode_seam_state_zst(&seam_state).expect("encode seam"),
        limits_json: serialize_delta_limits_json(&limits).expect("limits json"),
        usage_json: serialize_delta_usage_json(summary.budget).expect("usage json"),
        affected_file_deps: BTreeMap::new(),
        full_replace_file_state: true,
    };

    let (raw_edges, unresolved_sidecar, delta_file_state, _) = sidecars
        .read_edges_only_and_split_sidecars(summary.total_edges_streamed)
        .expect("split sidecars");
    let unresolved_sidecar = Arc::new(unresolved_sidecar);
    let delta_file_state = Arc::new(delta_file_state.expect("streamed delta_file_state"));
    let delta_state_path = delta_file_state.path().to_path_buf();
    assert!(delta_state_path.exists());
    assert!(delta_state_path.starts_with(std::env::temp_dir()));

    for ext in &mut slim_extractions {
        ext.shed_post_resolution_fields();
        assert_eq!(ext.calls.capacity(), 0);
        assert_eq!(ext.literals.capacity(), 0);
    }

    let stream_res = summary.finalize(raw_edges, Vec::new());
    assert!(
        stream_res.unresolved.is_empty(),
        "streaming path must not materialize full UnresolvedReference Vec in RAM"
    );

    let site_lookup =
        |queries: &[(&str, &str, &str)]| spilled.lookup_call_site_bytes_batch(queries);
    let stream_analysis = devmap_analyze::analyze_with_packages_streaming(
        &slim_extractions,
        &stream_res,
        unresolved_sidecar.analysis_summary(),
        Some(&site_lookup),
        devmap_analyze::DiscoveryCoverage::default(),
        None,
    );
    let stream_arch = devmap_store::architecture::derive_generation_architecture(
        0,
        &slim_extractions,
        &stream_res,
        &stream_analysis,
    );

    let stream_db = dir.path().join("stream.sqlite");
    let stream_store = Store::open(&stream_db).expect("open stream store");
    stream_store
        .save_generation_timed_with_policy_and_sidecars(
            &slim_extractions,
            &stream_res,
            &stream_analysis,
            GenerationWriteOpts {
                repo_root: Some(repo.canonicalize().unwrap().to_string_lossy().into_owned()),
                architecture: Some(stream_arch),
                delta_state: Some(delta_persist),
                ..Default::default()
            },
            devmap_store::GenerationSidecars {
                resolver_snapshot_file: Some(snap_file),
                streamed_delta_file_state: Some(delta_file_state),
                streamed_extraction_payloads: Some(spilled),
                streamed_unresolved: Some(unresolved_sidecar),
            },
            "0000000000000000000000000000000000000000",
            None,
            None,
        )
        .expect("save stream generation");
    assert!(
        stream_store.delta_bucket_deps_count().expect("bucket rows") > 0,
        "streamed delta state must populate the invalidation index"
    );
    drop(stream_store);

    // All temporary sidecars must be unlinked automatically on Drop.
    assert!(
        !stage1_sidecar_path.exists(),
        "Stage 1 payload sidecar leaked: {}",
        stage1_sidecar_path.display()
    );
    assert!(
        !stage1_resolve_path.exists(),
        "Stage 1 resolve sidecar leaked: {}",
        stage1_resolve_path.display()
    );
    assert!(
        !snap_path.exists(),
        "resolver snapshot temp file leaked: {}",
        snap_path.display()
    );
    assert!(
        !delta_state_path.exists(),
        "delta_file_state temp sidecar leaked: {}",
        delta_state_path.display()
    );

    // Verify full CLI read parity across snapshots, explore, impact, ask, dead, status.
    for cmd in [
        vec!["snapshots"],
        vec!["explore", "entry"],
        vec!["impact", "compute"],
        vec!["ask", "entry"],
        vec!["dead"],
        vec!["status"],
    ] {
        let mut a = run_cli_json(&mem_db, &cmd);
        let mut b = run_cli_json(&stream_db, &cmd);
        normalize_volatile(&mut a);
        normalize_volatile(&mut b);
        assert_eq!(a, b, "CLI parity mismatch for `devmap {}`", cmd.join(" "));
    }

    // --- End-to-end CLI `build --full` followed by 1-file incremental `build` and delta compaction ---
    let cli_db = dir.path().join("cli.sqlite");
    let cli_tmpdir = dir.path().join("cli-tmp");
    std::fs::create_dir_all(&cli_tmpdir).expect("create isolated cli tmpdir");
    let full_out = Command::new(devmap_bin())
        .env("TMPDIR", &cli_tmpdir)
        .env("TEMP", &cli_tmpdir)
        .env("TMP", &cli_tmpdir)
        .args([
            "--db",
            cli_db.to_str().unwrap(),
            "--json",
            "build",
            "--full",
        ])
        .arg(&repo)
        .output()
        .expect("run cli build --full");
    assert!(
        full_out.status.success(),
        "cli build --full failed: {}",
        String::from_utf8_lossy(&full_out.stderr)
    );
    let full_json: serde_json::Value =
        serde_json::from_slice(&full_out.stdout).expect("parse full build json");
    assert_eq!(
        full_json["files_indexed"].as_u64(),
        Some(in_mem_extractions.len() as u64)
    );
    assert!(
        full_json["unresolved_calls"].as_u64().unwrap_or(0) > 0,
        "fixture should have unresolved calls"
    );
    assert_eq!(
        full_json["persist_fast_path"]["resolver_snapshot_rewritten"].as_bool(),
        Some(true),
        "cold build --full must persist resolver snapshot via temp sidecar"
    );

    // Every RAII temporary sidecar created during Stage 1–4 must be cleaned up on exit.
    let leaked_tmp: Vec<_> = std::fs::read_dir(&cli_tmpdir)
        .expect("read isolated tmpdir")
        .filter_map(|entry| entry.ok().map(|e| e.file_name()))
        .collect();
    assert!(
        leaked_tmp.is_empty(),
        "cold CLI build leaked temporary sidecar files in TMPDIR: {leaked_tmp:?}"
    );

    // Verify full CLI read parity between production `devmap build --full` and in-memory reference.
    for cmd in [
        vec!["snapshots"],
        vec!["explore", "entry"],
        vec!["impact", "compute"],
        vec!["ask", "entry"],
        vec!["dead"],
        vec!["status"],
    ] {
        let mut a = run_cli_json(&mem_db, &cmd);
        let mut b = run_cli_json(&cli_db, &cmd);
        normalize_volatile(&mut a);
        normalize_volatile(&mut b);
        if cmd == ["status"] {
            // `mem_db` was saved directly with a synthetic head_sha and `None` policy;
            // normalize those three CLI-invocation metadata fields while keeping every
            // graph, ledger, and resolution-rate field strictly equal.
            for doc in [&mut a, &mut b] {
                if let Some(obj) = doc.as_object_mut() {
                    obj.remove("head_sha");
                    obj.remove("policy_rule_set");
                    obj.remove("policy_stamp_current");
                }
            }
        }
        assert_eq!(
            a,
            b,
            "production CLI `build --full` parity mismatch for `devmap {}`",
            cmd.join(" ")
        );
    }

    // Verify direct SQLite table parity across symbols, edges, unresolved rows,
    // attribution buckets, summary snapshots, and delta metadata.
    {
        let mem_conn = Connection::open(&mem_db).expect("open mem db");
        let cli_conn = Connection::open(&cli_db).expect("open cli db");

        let count_rows = |conn: &Connection, sql: &str| -> i64 {
            conn.query_row(sql, [], |r| r.get(0)).expect(sql)
        };
        assert_eq!(
            count_rows(&cli_conn, "SELECT COUNT(*) FROM payload_nodes"),
            count_rows(&mem_conn, "SELECT COUNT(*) FROM payload_nodes"),
            "payload_nodes count mismatch"
        );
        assert_eq!(
            count_rows(&cli_conn, "SELECT COUNT(*) FROM edge_rows"),
            count_rows(&mem_conn, "SELECT COUNT(*) FROM edge_rows"),
            "edge_rows count mismatch"
        );
        assert_eq!(
            count_rows(&cli_conn, "SELECT COUNT(*) FROM unresolved_rows"),
            count_rows(&mem_conn, "SELECT COUNT(*) FROM unresolved_rows"),
            "unresolved_rows count mismatch"
        );

        let load_buckets = |conn: &Connection| -> Vec<(String, String, String, String, i64)> {
            let mut stmt = conn
                .prepare(
                    "SELECT scope_kind, scope_id, callee_name, sites_json, overflow_count
                       FROM generation_scoped_attribution_buckets
                      ORDER BY scope_kind, scope_id, callee_name",
                )
                .expect("prepare attribution buckets");
            stmt.query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .expect("query attribution buckets")
            .map(|r| r.expect("row"))
            .collect()
        };
        assert_eq!(
            load_buckets(&cli_conn),
            load_buckets(&mem_conn),
            "generation_scoped_attribution_buckets must match between CLI streaming build and in-memory reference"
        );

        let load_snapshot = |conn: &Connection| -> (i64, Vec<u8>) {
            conn.query_row(
                "SELECT format_version, snapshot_blob FROM generation_summary_snapshots ORDER BY generation_id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("query generation_summary_snapshots")
        };
        assert_eq!(
            load_snapshot(&cli_conn),
            load_snapshot(&mem_conn),
            "generation_summary_snapshots must match between CLI streaming build and in-memory reference"
        );

        let meta_rows = count_rows(&cli_conn, "SELECT COUNT(*) FROM delta_resolution_meta");
        let file_rows = count_rows(&cli_conn, "SELECT COUNT(*) FROM delta_file_state");
        let bucket_rows = count_rows(&cli_conn, "SELECT COUNT(*) FROM delta_bucket_deps");
        let inline_blob_len: i64 = cli_conn
            .query_row(
                "SELECT LENGTH(resolver_snapshot_blob) FROM delta_resolution_meta WHERE singleton = 1",
                [],
                |r| r.get(0),
            )
            .expect("check inline snapshot blob length");
        assert_eq!(meta_rows, 1, "delta_resolution_meta must be persisted");
        assert_eq!(
            file_rows,
            in_mem_extractions.len() as i64,
            "delta_file_state must contain every indexed file"
        );
        assert!(
            bucket_rows > 0,
            "delta_bucket_deps must be populated via streamed_delta_file_state"
        );
        assert_eq!(
            inline_blob_len, 0,
            "resolver snapshot must live in the digest-bound sidecar, not inline in SQLite"
        );
        let snapshot_sidecar = cli_db.parent().unwrap().join("resolver-snapshot.bin.zst");
        assert!(
            snapshot_sidecar.exists() && std::fs::metadata(&snapshot_sidecar).unwrap().len() > 0,
            "digest-bound resolver-snapshot.bin.zst sidecar must exist and be non-empty"
        );
    }

    // Mutate one file across DELTA_RESOLVER_PATCH_COMPACT_THRESHOLD edits to verify both
    // incremental delta reuse and delta snapshot compaction via encode_resolver_snapshot_zst_to_temp_file.
    let compact_threshold = devmap_store::DELTA_RESOLVER_PATCH_COMPACT_THRESHOLD;
    for step in 1..=compact_threshold {
        std::fs::write(
            repo.join("src/helper.rs"),
            format!(
                r#"
pub fn compute(v: i32) -> i32 {{
    let doubled = v * 2;
    let _ = unknown_receiver.ping(doubled);
    doubled + {step}
}}

fn local_compaction_helper_{step}() -> i32 {{
    {step}
}}

pub fn unused_exported_helper() -> i32 {{
    let _ = local_compaction_helper_{step}();
    42
}}
"#
            ),
        )
        .expect("edit helper.rs");
        let inc_out = Command::new(devmap_bin())
            .env("TMPDIR", &cli_tmpdir)
            .env("TEMP", &cli_tmpdir)
            .env("TMP", &cli_tmpdir)
            .args(["--db", cli_db.to_str().unwrap(), "--json", "build"])
            .arg(&repo)
            .output()
            .expect("run incremental build");
        let inc_stderr = String::from_utf8_lossy(&inc_out.stderr);
        assert!(
            inc_out.status.success(),
            "incremental build step {step} failed: {inc_stderr}"
        );
        let inc_json: serde_json::Value =
            serde_json::from_slice(&inc_out.stdout).expect("parse inc build json");
        assert_eq!(
            inc_json["delta_index_used"].as_bool(),
            Some(true),
            "incremental build step {step} after streamed cold build must reuse delta state (stderr: {inc_stderr})"
        );
        let expected_rewritten = step == compact_threshold;
        assert_eq!(
            inc_json["persist_fast_path"]["resolver_snapshot_rewritten"].as_bool(),
            Some(expected_rewritten),
            "step {step}/{compact_threshold} resolver_snapshot_rewritten mismatch (stderr: {inc_stderr})"
        );
    }

    let leaked_after_compact: Vec<_> = std::fs::read_dir(&cli_tmpdir)
        .expect("read isolated tmpdir after compaction")
        .filter_map(|entry| entry.ok().map(|e| e.file_name()))
        .collect();
    assert!(
        leaked_after_compact.is_empty(),
        "delta compaction leaked temporary sidecar files in TMPDIR: {leaked_after_compact:?}"
    );

    // Ensure DEFAULT_RESOLUTION_CHUNK_SIZE stays bounded and reasonable.
    const {
        assert!(DEFAULT_RESOLUTION_CHUNK_SIZE <= 512);
    }
}
