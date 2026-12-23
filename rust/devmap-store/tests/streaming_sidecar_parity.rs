//! End-to-end parity test for disk-backed Stage 2 chunked streaming sidecars.
//!
//! Exercises `DiskResolutionChunkSink`, dropping `Resolver` before reading back
//! streamed edges/unresolved arrays, persisting `Store` generations, verifying
//! bit-for-bit identical store query results against non-chunked resolution
//! across normal and `LimitPolicy::Degrade` builds, verifying zero leftover
//! temporary sidecar files, and verifying `inc2` delta sidecar compatibility.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use devmap_analyze::analyze;
use devmap_extract::{extract_file, Extraction, ProjectManifests, WorkspaceBinary};
use devmap_resolve::resolver::StreamedResolutionError;
use devmap_resolve::{LimitPolicy, ResolutionLimits, Resolver};
use devmap_store::reuse_cache::{
    check_delta_sidecars_eligible, delta_reuse_dir, finalize_delta_sidecars,
    load_resolution_edges_snapshot, load_resolution_meta_snapshot, load_resolver_snapshot,
    persist_analysis_extractions_snapshot, persist_resolution_edges_snapshot_borrowed,
    persist_resolution_meta_snapshot_borrowed, persist_resolution_reuse_prewritten,
    persist_resolver_snapshot, read_prior_reuse_digests, unbind_reuse_cache,
    DiskResolutionChunkSink,
};
use devmap_store::{Store, MIN_READER_SCHEMA_VERSION};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "devmap-{prefix}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn assert_no_temp_stage2_sidecars(repo: &Path) {
    let dir = delta_reuse_dir(repo);
    if !dir.exists() {
        return;
    }
    for entry in std::fs::read_dir(&dir).expect("read delta_reuse_dir") {
        let name = entry.expect("dir entry").file_name();
        let name = name.to_string_lossy();
        assert!(
            !name.starts_with(".stage2-"),
            "leftover temporary stage 2 sidecar found: {name}"
        );
    }
}

fn query_snapshot(store: &Store) -> String {
    let gen = store
        .latest_generation_id()
        .unwrap()
        .expect("has generation");
    let counts = store.latest_generation_counts(gen).unwrap();
    let (_, paths) = store.latest_generation_paths().unwrap().expect("has paths");
    let edges = store
        .edges_for_generation(gen, 0.0)
        .unwrap()
        .expect("has edges");
    let file_edges: Vec<_> = paths
        .iter()
        .map(|p| (p.clone(), store.file_edges(p, 0.0).unwrap()))
        .collect();
    let names = vec!["unknown_fn".to_string()];
    let unresolved_unknown = store.unresolved_sites_naming(gen, &names, 100).unwrap();
    format!(
        "counts={counts:?}\npaths={paths:?}\nedges={edges:?}\nfile_edges={file_edges:?}\nunresolved={unresolved_unknown:?}"
    )
}

fn build_fixture_corpus() -> (Vec<Extraction>, ProjectManifests) {
    let extractions = vec![
        extract_file(
            "src/math.rs",
            r#"
pub const SCALE: i32 = 10;
pub fn double(x: i32) -> i32 { x * 2 }
pub fn scaled(x: i32) -> i32 { double(x) + SCALE }
"#,
        ),
        extract_file(
            "src/main.rs",
            r#"
use crate::scaled;
fn main() {
    let _ = scaled(5);
    let _ = unknown_fn();
}
"#,
        ),
        extract_file(
            "cmd/runner.go",
            r#"package runner
import "os/exec"
func Run() {
    _ = exec.Command("devmap", "status")
}
"#,
        ),
        extract_file(
            "cmd/helper.go",
            r#"package runner
func Kickoff() {
    Run()
}
"#,
        ),
        extract_file("rust/devmap-cli/src/main.rs", "fn main() {}\n"),
    ];
    let manifests = ProjectManifests {
        workspace_binaries: vec![WorkspaceBinary {
            name: "devmap".into(),
            root_file: "rust/devmap-cli/src/main.rs".into(),
            ecosystem: "cargo".into(),
        }],
        ..ProjectManifests::default()
    };
    (extractions, manifests)
}

#[test]
fn disk_streamed_cold_build_matches_non_chunked_queries_and_preserves_inc2_sidecars() {
    assert_eq!(MIN_READER_SCHEMA_VERSION, 47);

    let (extractions, manifests) = build_fixture_corpus();
    let limits = ResolutionLimits::default();

    // 1. Baseline non-chunked cold build into baseline store.
    let baseline_dir = TempDirGuard::new("stream-baseline");
    let baseline_store = Store::open(baseline_dir.path().join("devmap.sqlite")).unwrap();
    let mut base_resolver = Resolver::new();
    base_resolver.index_project_manifests(&manifests);
    base_resolver.index_extractions(&extractions);
    let base_res = base_resolver
        .resolve_all_with_limits(&extractions, limits)
        .unwrap();
    drop(base_resolver);
    let base_analysis = analyze(&extractions, &base_res);
    baseline_store
        .save_generation(&extractions, &base_res, &base_analysis)
        .unwrap();

    // 2. Disk-streamed chunked cold build (chunk_size = 2) dropping Resolver
    //    before reading back streamed edges/unresolved arrays.
    let streamed_dir = TempDirGuard::new("stream-disk");
    let repo = streamed_dir.path();
    let streamed_store = Store::open(repo.join("devmap.sqlite")).unwrap();

    let mut resolver = Resolver::new();
    resolver.index_project_manifests(&manifests);
    resolver.index_extractions(&extractions);

    let prior_digests = read_prior_reuse_digests(repo);
    let _ = unbind_reuse_cache(repo);
    let mut sink = DiskResolutionChunkSink::new(repo, true, false).unwrap();
    let empty_reused = BTreeMap::new();
    let summary = resolver
        .resolve_all_streaming_with_limits_reusing(
            &extractions,
            limits,
            &empty_reused,
            2,
            &mut sink,
        )
        .unwrap();
    assert!(summary.chunks_processed > 1);
    assert!(summary.max_chunk_files <= 2);
    assert!(!summary.has_budget_gaps);

    let mut sidecars = sink.finish().unwrap();

    // Persist Resolver snapshot and DROP Resolver BEFORE reading streamed edges.
    persist_resolver_snapshot(repo, &resolver).unwrap();
    drop(resolver);

    let file_index_deps = sidecars.read_file_index_deps().unwrap();
    persist_resolution_meta_snapshot_borrowed(repo, &extractions, &file_index_deps, summary.budget)
        .unwrap();
    drop(file_index_deps);

    let total_edges = summary.total_edges_streamed;
    let total_unresolved = summary.total_unresolved_streamed;
    let usage = summary.budget;
    let (raw_edges, raw_unresolved, reuse_meta) = sidecars
        .read_edges_and_unresolved(total_edges, total_unresolved)
        .unwrap();
    assert_no_temp_stage2_sidecars(repo);

    let resolution = summary.finalize(raw_edges, raw_unresolved);
    persist_resolution_edges_snapshot_borrowed(repo, &resolution.edges, &resolution.unresolved)
        .unwrap();

    let analysis = analyze(&extractions, &resolution);
    let gen_id = streamed_store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();

    persist_analysis_extractions_snapshot(repo, &extractions).unwrap();
    persist_resolution_reuse_prewritten(
        repo,
        &streamed_store,
        gen_id,
        &extractions,
        &prior_digests,
        &reuse_meta.written_digests,
        reuse_meta.reuse_blob_error.as_deref(),
        true,
        &limits,
        usage,
    )
    .unwrap();
    finalize_delta_sidecars(repo, &streamed_store, gen_id).unwrap();

    // 3. Bit-for-bit query parity against baseline store.
    assert_eq!(
        query_snapshot(&baseline_store),
        query_snapshot(&streamed_store),
        "streamed cold build store queries must match non-chunked baseline bit-for-bit"
    );

    // 4. Verify inc2 delta sidecars are eligible and readable.
    check_delta_sidecars_eligible(repo, &streamed_store, &limits)
        .expect("inc2 delta sidecars must remain eligible after streamed cold build");
    let reloaded_resolver = load_resolver_snapshot(repo, &manifests).unwrap();
    let reloaded_meta = load_resolution_meta_snapshot(repo).unwrap();
    let reloaded_edges = load_resolution_edges_snapshot(repo).unwrap();
    assert_eq!(reloaded_resolver.indexed_file_count(), extractions.len());
    assert_eq!(reloaded_meta.file_index_deps.len(), extractions.len());
    assert_eq!(reloaded_edges.edges.len(), resolution.edges.len());
    assert_eq!(reloaded_edges.unresolved.len(), resolution.unresolved.len());
    assert_no_temp_stage2_sidecars(repo);
}

#[test]
fn disk_streamed_degrade_retry_truncates_temp_sidecars_cleanly_and_matches_baseline() {
    let mut extractions = Vec::new();
    for i in 0..14 {
        extractions.push(extract_file(
            &format!("src/def_{i:02}.py"),
            &format!("def dup():\n    return {i}\n"),
        ));
    }
    for i in 0..6 {
        extractions.push(extract_file(
            &format!("src/use_{i:02}.py"),
            &format!("def f_{i}():\n    return dup()\n"),
        ));
    }
    let limits = ResolutionLimits {
        candidate_visits: 5,
        degraded_candidates: 2,
        on_exceed: LimitPolicy::Degrade,
        ..ResolutionLimits::default()
    };

    let mut base_resolver = Resolver::new();
    base_resolver.index_extractions(&extractions);
    let base_res = base_resolver
        .resolve_all_with_limits(&extractions, limits)
        .unwrap();
    drop(base_resolver);
    assert!(!base_res.budget_gaps().is_empty());

    let repo_dir = TempDirGuard::new("stream-degrade");
    let repo = repo_dir.path();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);

    let mut sink = DiskResolutionChunkSink::new(repo, true, false).unwrap();
    let empty_reused = BTreeMap::new();
    let summary = resolver
        .resolve_all_streaming_with_limits_reusing(
            &extractions,
            limits,
            &empty_reused,
            3,
            &mut sink,
        )
        .unwrap();
    drop(resolver);

    let sidecars = sink.finish().unwrap();
    let (raw_edges, raw_unresolved, reuse_meta) = sidecars
        .read_edges_and_unresolved(
            summary.total_edges_streamed,
            summary.total_unresolved_streamed,
        )
        .unwrap();
    assert_eq!(reuse_meta.reset_count, 1);
    assert_no_temp_stage2_sidecars(repo);

    let actual = summary.finalize(raw_edges, raw_unresolved);
    assert_eq!(
        serde_json::to_string(&base_res.edges).unwrap(),
        serde_json::to_string(&actual.edges).unwrap(),
    );
    assert_eq!(
        serde_json::to_string(&base_res.unresolved).unwrap(),
        serde_json::to_string(&actual.unresolved).unwrap(),
    );

    // Also verify LimitPolicy::Refuse cleans up temp sidecars via Drop.
    let refuse_limits = ResolutionLimits {
        candidate_visits: 5,
        degraded_candidates: 2,
        on_exceed: LimitPolicy::Refuse,
        ..ResolutionLimits::default()
    };
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    {
        let mut sink = DiskResolutionChunkSink::new(repo, false, false).unwrap();
        let err = resolver
            .resolve_all_streaming_with_limits_reusing(
                &extractions,
                refuse_limits,
                &empty_reused,
                3,
                &mut sink,
            )
            .err()
            .expect("refuse must error");
        assert!(matches!(err, StreamedResolutionError::Limit(_)));
    }
    assert_no_temp_stage2_sidecars(repo);
}
