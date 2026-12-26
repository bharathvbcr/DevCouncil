//! Parity and streaming-contract test for Stage 2–4 sidecar streaming on the
//! active `PayloadStagingDb` + `InterningResolutionChunkSink` staged pipeline.
//!
//! Verifies:
//! 1. `CURRENT_SCHEMA_VERSION == 48` and `MIN_READER_SCHEMA_VERSION == 30` are preserved.
//! 2. `PayloadStagingDb`, `Extraction::into_index_projection`,
//!    `Extraction::into_liveness_projection`,
//!    `InterningResolutionChunkSink::with_sidecar(Stage2SidecarWriter::new(true))`,
//!    `encode_resolver_snapshot_zst_to_temp_file`,
//!    `analyze_with_packages_streaming` (using `PayloadStagingDb::lookup_call_site_bytes_batch`),
//!    and `save_generation_staged_with_policy` with populated `GenerationSidecars`
//!    produce identical CLI results (`snapshots`, `explore`, `impact`, `ask`,
//!    `dead`, `status`) and SQLite graph/ledger/attribution/summary/delta tables
//!    compared to the non-streaming in-memory path.
//! 3. All temporary sidecars live in `std::env::temp_dir()` and are automatically
//!    unlinked on `Drop` (zero orphan files).
//! 4. End-to-end `devmap build --full --json` executes
//!    `ScopedAttributionStreamBuilder`, `GenerationSummarySnapshotBuilder`,
//!    `stage_delta_resolver_sidecar`, and `StreamedDeltaFileState` without falling
//!    back to `GenerationSidecars::default()`, populates `delta_resolution_meta`,
//!    and `delta_file_state` with its dependencies, and enables `delta_index_used`
//!    on a subsequent 1-file edit.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use devmap_resolve::interned::{InternedResolutionResult, InterningResolutionChunkSink};
use devmap_resolve::resolver::{SeamIndexState, DEFAULT_RESOLUTION_CHUNK_SIZE};
use devmap_resolve::{ResolutionLimits, Resolver};
use devmap_store::payload_stage::PayloadStagingDb;
use devmap_store::reuse_cache::Stage2SidecarWriter;
use devmap_store::{
    encode_resolver_snapshot_zst_to_temp_file, encode_seam_state_zst, serialize_delta_limits_json,
    serialize_delta_usage_json, DeltaGenerationPersist, GenerationSidecars, GenerationWriteOpts,
    Store,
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
        // The answers are compared whole, `fresh` included, and the default
        // 30 ms walk is cancelled on a busy host in one of the two runs.
        .env("DEVMAP_CLI_FRESHNESS_BUDGET_MS", "60000")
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

fn query_table_counts(db: &Path) -> BTreeMap<&'static str, i64> {
    let conn = Connection::open(db).expect("open sqlite db for parity check");
    let mut counts = BTreeMap::new();
    for table in [
        "payload_nodes",
        "edge_rows",
        "unresolved_rows",
        "attribution_chunks",
        "generation_summary_snapshots",
    ] {
        let count: i64 = conn
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap_or_else(|e| panic!("count {table} failed: {e}"));
        counts.insert(table, count);
    }
    counts
}

fn query_deps_blobs(db: &Path) -> Vec<(String, Vec<u8>)> {
    let conn = Connection::open(db).expect("open db");
    let mut stmt = conn
        .prepare(
            "SELECT p.path, d.deps_blob FROM delta_file_state d
               JOIN paths p ON p.id = d.file_id ORDER BY p.path",
        )
        .expect("prepare deps");
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .expect("query deps");
    rows.collect::<Result<_, _>>().expect("read deps")
}

fn query_scoped_attribution_rows(db: &Path) -> Vec<(i64, String, String, i64, Vec<u8>)> {
    let conn = Connection::open(db).expect("open sqlite db for attribution check");
    let mut stmt = conn
        .prepare(
            "SELECT scope_kind, scope_id, first_callee, bucket_count, buckets
             FROM attribution_chunks
             ORDER BY scope_kind, scope_id, first_callee",
        )
        .expect("prepare attribution query");
    stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, Vec<u8>>(4)?,
        ))
    })
    .expect("query attribution rows")
    .map(|r| r.expect("read attribution row"))
    .collect()
}

fn query_summary_snapshot_blobs(db: &Path) -> Vec<(i64, Vec<u8>)> {
    let conn = Connection::open(db).expect("open sqlite db for summary snapshot check");
    let mut stmt = conn
        .prepare(
            "SELECT format_version, snapshot_blob
             FROM generation_summary_snapshots
             ORDER BY format_version",
        )
        .expect("prepare summary snapshot query");
    stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))
        .expect("query summary snapshot rows")
        .map(|r| r.expect("read summary snapshot row"))
        .collect()
}

#[test]
fn streaming_sidecars_and_staged_pipeline_match_in_memory_and_leave_no_orphans() {
    assert_eq!(devmap_store::CURRENT_SCHEMA_VERSION, 48);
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
    let canonical_repo = repo.canonicalize().unwrap().to_string_lossy().into_owned();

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
                repo_root: Some(canonical_repo.clone()),
                architecture: Some(mem_arch),
                ..Default::default()
            },
            "0000000000000000000000000000000000000000",
            None,
            None,
        )
        .expect("save mem generation");
    drop(mem_store);

    // --- Path B: Active staged Stage 1–4 pipeline with streaming sidecars ---
    let mut staging_db =
        PayloadStagingDb::create_in_dir(&std::env::temp_dir()).expect("create PayloadStagingDb");
    let staging_db_path = staging_db.path().to_path_buf();
    assert!(staging_db_path.exists());
    assert!(staging_db_path.starts_with(std::env::temp_dir()));

    let mut index_projections = Vec::with_capacity(in_mem_extractions.len());
    for batch in in_mem_extractions.chunks(2) {
        staging_db.stage_batch(batch).expect("stage batch");
        for ext in batch {
            index_projections.push(ext.clone().into_index_projection());
        }
    }

    let mut stream_resolver = Resolver::new();
    stream_resolver.index_project_manifests(&manifests);
    stream_resolver.index_extractions(&index_projections);

    let seam_state = SeamIndexState::from_extractions(&index_projections);
    let liveness_projections: Vec<_> = index_projections
        .into_iter()
        .map(|ext| ext.into_liveness_projection())
        .collect();

    // A build killed mid-stream leaves its files; the next one clears them, and
    // leaves alone those of a process still running.
    let mut finished = Command::new(devmap_bin())
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("spawn a process that ends");
    let dead_pid = finished.id();
    finished.wait().expect("reap it");
    let orphans = [
        ".devmap-stage2-unresolved",
        ".devmap-stage2-delta-state",
        ".devmap-resolver-snapshot",
    ]
    .map(|prefix| {
        dir.path()
            .join(format!("{prefix}.{dead_pid}.1.bin.zst.tmp"))
    });
    for orphan in &orphans {
        std::fs::write(orphan, b"left behind").expect("plant orphan");
    }
    let running = dir.path().join(format!(
        ".devmap-stage2-unresolved.{}.999999.bin.zst.tmp",
        std::process::id()
    ));
    std::fs::write(&running, b"in use").expect("plant live file");

    let sidecar_writer =
        Stage2SidecarWriter::new(dir.path(), true).expect("init Stage2SidecarWriter");
    for orphan in &orphans {
        assert!(!orphan.exists(), "{} was not swept", orphan.display());
    }
    assert!(running.exists(), "a running build's file was swept");
    let mut chunk_sink = InterningResolutionChunkSink::with_sidecar(sidecar_writer);
    let empty_reused = BTreeMap::new();
    let summary = stream_resolver
        .resolve_all_streaming_from_chunks_with_limits_reusing(
            staging_db.len(),
            &seam_state,
            limits,
            &empty_reused,
            2,
            |start, count| {
                staging_db
                    .load_extractions_range(start, count)
                    .map_err(|err| err.to_string())
            },
            &mut chunk_sink,
        )
        .expect("streaming resolve");

    let snap_file = Arc::new(
        encode_resolver_snapshot_zst_to_temp_file(&stream_resolver, dir.path())
            .expect("spill snapshot"),
    );
    let snap_path = snap_file.path().to_path_buf();
    assert!(snap_path.exists());
    assert_eq!(snap_path.parent(), Some(dir.path()));
    drop(stream_resolver);

    let usage = summary.budget;
    let (interner, pool, raw_edges, sidecar_writer) = chunk_sink.into_parts_with_sidecar();
    let interned_res = InternedResolutionResult::finalize_from_streamed(
        summary,
        interner,
        pool,
        raw_edges,
        Vec::new(),
    );
    let (unresolved_sidecar, delta_file_state) =
        sidecar_writer.finish().expect("finish sidecar writer");
    let unresolved_sidecar = Arc::new(unresolved_sidecar);
    let unresolved_path = unresolved_sidecar
        .path()
        .expect("fixture has unresolved rows, so unresolved sidecar file must exist")
        .to_path_buf();
    assert!(unresolved_path.exists());
    assert_eq!(unresolved_path.parent(), Some(dir.path()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in [&unresolved_path, &snap_path] {
            let mode = std::fs::metadata(path).expect("stat").permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{}", path.display());
        }
    }

    let delta_file_state = Arc::new(delta_file_state.expect("streamed delta_file_state"));
    let delta_state_path = delta_file_state.path().to_path_buf();
    assert!(delta_state_path.exists());
    assert_eq!(delta_state_path.parent(), Some(dir.path()));

    assert!(
        interned_res.unresolved.is_empty(),
        "streaming path must not materialize full UnresolvedReference Vec in RAM"
    );

    let delta_persist = DeltaGenerationPersist {
        resolver_snapshot_blob: None,
        resolver_patch: None,
        seam_state_blob: encode_seam_state_zst(&seam_state).expect("encode seam"),
        limits_json: serialize_delta_limits_json(&limits).expect("limits json"),
        usage_json: serialize_delta_usage_json(usage).expect("usage json"),
        affected_file_deps: BTreeMap::new(),
        full_replace_file_state: true,
    };

    let site_lookup =
        |queries: &[(&str, &str, &str)]| staging_db.lookup_call_site_bytes_batch(queries);
    let stream_analysis = devmap_analyze::analyze_with_packages_streaming(
        &liveness_projections,
        &interned_res,
        unresolved_sidecar.analysis_summary(),
        Some(&site_lookup),
        devmap_analyze::DiscoveryCoverage::default(),
        None,
        None,
    );
    let stream_arch = devmap_store::architecture::derive_generation_architecture_view(
        0,
        &liveness_projections,
        &interned_res,
        &stream_analysis,
    );

    let stream_db = dir.path().join("stream.sqlite");
    let stream_store = Store::open(&stream_db).expect("open stream store");
    let (_gen_id, _timings) = stream_store
        .save_generation_staged_with_policy(
            &liveness_projections,
            &interned_res,
            &stream_analysis,
            GenerationWriteOpts {
                repo_root: Some(canonical_repo),
                architecture: Some(stream_arch),
                delta_state: Some(delta_persist),
                ..Default::default()
            },
            GenerationSidecars {
                resolver_snapshot_file: Some(snap_file),
                streamed_delta_file_state: Some(delta_file_state),
                streamed_unresolved: Some(unresolved_sidecar),
            },
            "0000000000000000000000000000000000000000",
            None,
            None,
            &staging_db,
        )
        .expect("save stream generation");

    let fast_path = stream_store
        .last_persist_stats()
        .expect("persist fast path stats");
    assert!(
        fast_path.streamed_attribution_and_summary,
        "Stage 4 must use ScopedAttributionStreamBuilder + GenerationSummarySnapshotBuilder"
    );
    assert!(
        fast_path.streamed_resolver_snapshot_sidecar,
        "Stage 4 must stage resolver snapshot via temp-file sidecar"
    );
    assert!(
        fast_path.streamed_delta_file_state,
        "Stage 4 must stream delta_file_state from temp sidecar"
    );
    assert!(
        stream_store.delta_dependency_count().expect("dependencies") > 0,
        "streamed delta state must record what each file depends on"
    );
    drop(stream_store);
    drop(staging_db);

    // All temporary sidecars must be unlinked automatically on Drop.
    assert!(
        !staging_db_path.exists(),
        "Stage 1 PayloadStagingDb temp file leaked: {}",
        staging_db_path.display()
    );
    assert!(
        !snap_path.exists(),
        "resolver snapshot temp file leaked: {}",
        snap_path.display()
    );
    assert!(
        !unresolved_path.exists(),
        "unresolved temp sidecar leaked: {}",
        unresolved_path.display()
    );
    assert!(
        !delta_state_path.exists(),
        "delta_file_state temp sidecar leaked: {}",
        delta_state_path.display()
    );

    // Verify SQLite table parity between in-memory baseline and streamed staged build.
    assert_eq!(
        query_table_counts(&mem_db),
        query_table_counts(&stream_db),
        "SQLite table counts must match between in-memory and streamed staged builds"
    );
    assert_eq!(
        query_scoped_attribution_rows(&mem_db),
        query_scoped_attribution_rows(&stream_db),
        "attribution_chunks must match byte-for-byte"
    );
    assert_eq!(
        query_summary_snapshot_blobs(&mem_db),
        query_summary_snapshot_blobs(&stream_db),
        "generation_summary_snapshots must match byte-for-byte"
    );

    // The streamed dependency column is dictionary-coded, not left raw. The byte
    // after the magic counts the dictionary entries a file's list uses.
    let deps = query_deps_blobs(&stream_db);
    for (path, blob) in &deps {
        assert!(
            blob.is_empty() || blob.starts_with(b"DMDP"),
            "{path}: raw deps_blob stored"
        );
    }
    assert!(
        deps.iter()
            .any(|(_, blob)| blob.get(4).is_some_and(|&n| n > 0)),
        "no file used the shared dictionary"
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

    // --- End-to-end CLI `build --full` followed by 1-file incremental `build` ---
    let cli_db = dir.path().join("cli.sqlite");
    let full_out = Command::new(devmap_bin())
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
        full_json["persist_fast_path"]["streamed_attribution_and_summary"].as_bool(),
        Some(true),
        "CLI `devmap build --full` must execute streamed attribution and summary builders"
    );
    assert_eq!(
        full_json["persist_fast_path"]["streamed_resolver_snapshot_sidecar"].as_bool(),
        Some(true),
        "CLI `devmap build --full` must stage resolver snapshot via temp-file sidecar"
    );
    assert_eq!(
        full_json["persist_fast_path"]["streamed_delta_file_state"].as_bool(),
        Some(true),
        "CLI `devmap build --full` must stream delta_file_state via temp-file sidecar"
    );

    // Verify CLI build SQLite parity with in-memory baseline.
    assert_eq!(
        query_table_counts(&mem_db),
        query_table_counts(&cli_db),
        "CLI build SQLite table counts must match in-memory baseline"
    );
    assert_eq!(
        query_scoped_attribution_rows(&mem_db),
        query_scoped_attribution_rows(&cli_db),
        "CLI build attribution_chunks must match in-memory baseline"
    );

    // Verify delta_resolution_meta and delta_file_state, with its dependencies, were populated.
    {
        let conn = Connection::open(&cli_db).expect("open cli db");
        let meta_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM delta_resolution_meta", [], |r| {
                r.get(0)
            })
            .expect("count delta_resolution_meta");
        let file_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM delta_file_state", [], |r| r.get(0))
            .expect("count delta_file_state");
        let dependencies = Store::open(&cli_db)
            .expect("open cli store")
            .delta_dependency_count()
            .expect("dependencies");
        assert_eq!(meta_rows, 1, "delta_resolution_meta must be persisted");
        assert_eq!(
            file_rows,
            in_mem_extractions.len() as i64,
            "delta_file_state must contain every indexed file"
        );
        assert!(
            dependencies > 0,
            "streamed delta_file_state must record what each file depends on"
        );
    }

    // Mutate one file and verify incremental delta build succeeds via delta_index_used.
    std::fs::write(
        repo.join("src/helper.rs"),
        r#"
pub fn compute(v: i32) -> i32 {
    let doubled = v * 2;
    let _ = unknown_receiver.ping(doubled);
    doubled + 2
}

pub fn unused_exported_helper() -> i32 {
    42
}
"#,
    )
    .expect("edit helper.rs");
    let inc_out = Command::new(devmap_bin())
        .args(["--db", cli_db.to_str().unwrap(), "--json", "build"])
        .arg(&repo)
        .output()
        .expect("run incremental build");
    assert!(
        inc_out.status.success(),
        "incremental build failed: {}",
        String::from_utf8_lossy(&inc_out.stderr)
    );
    let inc_json: serde_json::Value =
        serde_json::from_slice(&inc_out.stdout).expect("parse inc build json");
    assert_eq!(
        inc_json["delta_index_used"].as_bool(),
        Some(true),
        "incremental build after streamed cold build must reuse delta state"
    );

    // Ensure DEFAULT_RESOLUTION_CHUNK_SIZE stays bounded and reasonable.
    const {
        assert!(DEFAULT_RESOLUTION_CHUNK_SIZE <= 512);
    }
}
