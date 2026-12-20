//! Parity tests for bounded chunked streaming Stage 2 resolution.
//!
//! Verifies that `Resolver::resolve_all_streaming_with_limits_reusing` followed
//! by dropping `Resolver` and calling `StreamedResolutionSummary::finalize`:
//! 1. Produces bit-for-bit identical edges, unresolved references,
//!    `receiver_types`, `reexport_chains`, and `budget_gaps()` to
//!    `Resolver::resolve_all_with_limits` across normal multi-language,
//!    degraded-budget (`LimitPolicy::Degrade`), and cross-language seam
//!    (`EdgeKind::WiredTo`) corpora.
//! 2. Enforces bounded in-memory chunk sizes (`max_chunk_files <= chunk_size`,
//!    `chunks_processed > 1`) across chunk sizes 1, 2, 3, and 128.
//! 3. Cleanly invokes `ResolutionChunkSink::reset_for_retry()` on
//!    `LimitPolicy::Degrade` serial retries so partial chunk data never leaks
//!    into the finalized graph.

use std::collections::BTreeMap;

use devmap_extract::model::{EdgeKind, Extraction};
use devmap_extract::{extract_file, ContractArtifact, ProjectManifests, WorkspaceBinary};
use devmap_resolve::model::{ResolutionResult, ResolvedEdge, UnresolvedReference};
use devmap_resolve::resolver::{
    ChunkFileOutput, ResolutionChunkSink, StreamedResolutionError, DEFAULT_RESOLUTION_CHUNK_SIZE,
};
use devmap_resolve::{LimitPolicy, ResolutionLimits, Resolver};

struct RecordingChunkSink {
    max_chunk_seen: usize,
    chunk_calls: usize,
    reset_calls: usize,
    edges: Vec<ResolvedEdge>,
    unresolved: Vec<UnresolvedReference>,
}

impl RecordingChunkSink {
    fn new() -> Self {
        Self {
            max_chunk_seen: 0,
            chunk_calls: 0,
            reset_calls: 0,
            edges: Vec::new(),
            unresolved: Vec::new(),
        }
    }
}

impl ResolutionChunkSink for RecordingChunkSink {
    fn reset_for_retry(&mut self) -> Result<(), String> {
        self.reset_calls += 1;
        self.chunk_calls = 0;
        self.max_chunk_seen = 0;
        self.edges.clear();
        self.unresolved.clear();
        Ok(())
    }

    fn accept_chunk(&mut self, chunk: Vec<ChunkFileOutput<'_>>) -> Result<(), String> {
        self.chunk_calls += 1;
        self.max_chunk_seen = self.max_chunk_seen.max(chunk.len());
        for file in chunk {
            self.edges.extend(file.edges);
            self.unresolved.extend(file.unresolved);
        }
        Ok(())
    }
}

fn assert_resolution_bit_identical(
    label: &str,
    expected: &ResolutionResult,
    actual: &ResolutionResult,
) {
    assert_eq!(
        serde_json::to_string(&expected.edges).unwrap(),
        serde_json::to_string(&actual.edges).unwrap(),
        "{label}: edges diverged"
    );
    assert_eq!(
        serde_json::to_string(&expected.unresolved).unwrap(),
        serde_json::to_string(&actual.unresolved).unwrap(),
        "{label}: unresolved references diverged"
    );
    assert_eq!(
        expected.receiver_types, actual.receiver_types,
        "{label}: receiver_types diverged"
    );
    assert_eq!(
        expected.reexport_chains, actual.reexport_chains,
        "{label}: reexport_chains diverged"
    );
    assert_eq!(
        format!("{:?}", expected.budget_gaps()),
        format!("{:?}", actual.budget_gaps()),
        "{label}: budget_gaps diverged"
    );
}

fn multi_language_corpus() -> (Vec<Extraction>, ProjectManifests) {
    let extractions = vec![
        extract_file(
            "src/lib.rs",
            r#"
pub const MAX_ITEMS: usize = 64;
pub fn helper(n: usize) -> usize { n + 1 }
pub fn entry() -> usize {
    let _ = MAX_ITEMS;
    helper(MAX_ITEMS)
}
"#,
        ),
        extract_file(
            "src/main.rs",
            r#"
use crate::helper;
fn main() {
    let _ = helper(1);
    let _ = missing_symbol();
}
"#,
        ),
        extract_file(
            "pkg/alpha/a.go",
            r#"package alpha
func Compute(x int) int { return x * 2 }
"#,
        ),
        extract_file(
            "pkg/alpha/b.go",
            r#"package alpha
func Run() int {
    return Compute(21)
}
"#,
        ),
        extract_file(
            "web/api.ts",
            r#"
export const API_CONTRACT = "devmap.v1.contract";
export function fetchItems(): number {
    return 42;
}
"#,
        ),
        extract_file(
            "web/app.ts",
            r#"
import { fetchItems, API_CONTRACT } from "./api";
export function render(): number {
    const _tag = API_CONTRACT;
    return fetchItems();
}
"#,
        ),
        extract_file(
            "scripts/worker.py",
            r#"
LIMIT = 10
def process():
    return LIMIT
"#,
        ),
    ];

    let manifests = ProjectManifests {
        contracts: vec![ContractArtifact {
            path: "protocols/devmap/v1.json".into(),
            ids: vec!["devmap.v1.contract".into()],
        }],
        ..ProjectManifests::default()
    };

    (extractions, manifests)
}

#[test]
fn chunked_streaming_matches_non_chunked_across_chunk_sizes_and_drops_resolver_before_finalize() {
    let (extractions, manifests) = multi_language_corpus();
    let limits = ResolutionLimits::default();

    let mut baseline_resolver = Resolver::new();
    baseline_resolver.index_project_manifests(&manifests);
    baseline_resolver.index_extractions(&extractions);
    let baseline = baseline_resolver
        .resolve_all_with_limits(&extractions, limits)
        .expect("baseline resolution succeeds");
    drop(baseline_resolver);

    for chunk_size in [1usize, 2, 3, DEFAULT_RESOLUTION_CHUNK_SIZE] {
        let mut resolver = Resolver::new();
        resolver.index_project_manifests(&manifests);
        resolver.index_extractions(&extractions);

        let mut sink = RecordingChunkSink::new();
        let empty_reused = BTreeMap::new();
        let summary = resolver
            .resolve_all_streaming_with_limits_reusing(
                &extractions,
                limits,
                &empty_reused,
                chunk_size,
                &mut sink,
            )
            .expect("chunked streaming resolution succeeds");

        // Drop Resolver BEFORE finalizing the streamed edges/unresolved arrays.
        drop(resolver);

        assert!(
            summary.max_chunk_files <= chunk_size,
            "chunk_size={chunk_size}: max_chunk_files {} exceeded bound",
            summary.max_chunk_files
        );
        assert!(
            sink.max_chunk_seen <= chunk_size,
            "chunk_size={chunk_size}: sink saw {} files > bound",
            sink.max_chunk_seen
        );
        if chunk_size < extractions.len() {
            assert!(
                summary.chunks_processed > 1,
                "chunk_size={chunk_size}: expected multiple bounded chunks"
            );
        }
        assert_eq!(summary.files_resolved, extractions.len());
        assert_eq!(sink.reset_calls, 0);

        let actual = summary.finalize(sink.edges, sink.unresolved);
        assert_resolution_bit_identical(
            &format!("normal chunk_size={chunk_size}"),
            &baseline,
            &actual,
        );
    }
}

#[test]
fn chunked_streaming_degrade_retry_resets_sink_and_matches_non_chunked_deterministically() {
    // Construct a dense duplicate-name corpus that exceeds a tight candidate_visits
    // budget, triggering `LimitPolicy::Degrade` serial retry.
    let mut extractions = Vec::new();
    for i in 0..16 {
        extractions.push(extract_file(
            &format!("src/def_{i:02}.py"),
            &format!(
                "def shared_fn():\n    return {i}\ndef caller_{i}():\n    return shared_fn()\n"
            ),
        ));
    }
    for i in 0..8 {
        extractions.push(extract_file(
            &format!("src/use_{i:02}.py"),
            &format!("def invoke_{i}():\n    return shared_fn()\n"),
        ));
    }

    let tight_limits = ResolutionLimits {
        candidate_visits: 5,
        degraded_candidates: 2,
        on_exceed: LimitPolicy::Degrade,
        ..ResolutionLimits::default()
    };

    let mut baseline_resolver = Resolver::new();
    baseline_resolver.index_extractions(&extractions);
    let baseline = baseline_resolver
        .resolve_all_with_limits(&extractions, tight_limits)
        .expect("baseline degraded resolution succeeds");
    assert!(
        !baseline.budget_gaps().is_empty(),
        "test fixture must trigger a resolution budget gap"
    );
    drop(baseline_resolver);

    for chunk_size in [1usize, 3, 7, DEFAULT_RESOLUTION_CHUNK_SIZE] {
        let mut resolver = Resolver::new();
        resolver.index_extractions(&extractions);

        let mut sink = RecordingChunkSink::new();
        let empty_reused = BTreeMap::new();
        let summary = resolver
            .resolve_all_streaming_with_limits_reusing(
                &extractions,
                tight_limits,
                &empty_reused,
                chunk_size,
                &mut sink,
            )
            .expect("degraded streaming resolution succeeds");
        drop(resolver);

        assert_eq!(
            sink.reset_calls, 1,
            "chunk_size={chunk_size}: expected exactly one reset_for_retry on degrade"
        );
        assert!(summary.has_budget_gaps, "summary must report budget gaps");
        assert!(summary.max_chunk_files <= chunk_size);

        let actual = summary.finalize(sink.edges, sink.unresolved);
        assert_resolution_bit_identical(
            &format!("degrade chunk_size={chunk_size}"),
            &baseline,
            &actual,
        );
    }

    // Under LimitPolicy::Refuse, the limit error propagates cleanly without retry.
    let refuse_limits = ResolutionLimits {
        candidate_visits: 5,
        degraded_candidates: 2,
        on_exceed: LimitPolicy::Refuse,
        ..ResolutionLimits::default()
    };
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let mut sink = RecordingChunkSink::new();
    let empty_reused = BTreeMap::new();
    let err = resolver
        .resolve_all_streaming_with_limits_reusing(
            &extractions,
            refuse_limits,
            &empty_reused,
            3,
            &mut sink,
        )
        .err()
        .expect("refuse policy must return limit error");
    assert!(
        matches!(err, StreamedResolutionError::Limit(_)),
        "expected Limit error, got {err:?}"
    );
    assert_eq!(sink.reset_calls, 0);
}

#[test]
fn chunked_streaming_preserves_cross_language_seam_edges_after_dropping_resolver() {
    let extractions = vec![
        extract_file(
            "backend/runner/run.go",
            r#"package runner
import "os/exec"
func Spawn() {
    _ = exec.Command("devmap", "build")
}
"#,
        ),
        extract_file("rust/devmap-cli/src/main.rs", "fn main() {}\n"),
        extract_file(
            "backend/api/server.go",
            r#"package api
import "net/http"
func Register(mux *http.ServeMux) {
    mux.HandleFunc("/api/health", handleHealth)
}
func handleHealth(w http.ResponseWriter, r *http.Request) {}
"#,
        ),
        extract_file(
            "web/client.ts",
            r#"
export async function checkHealth() {
    return fetch("/api/health");
}
"#,
        ),
    ];

    let manifests = ProjectManifests {
        workspace_binaries: vec![WorkspaceBinary {
            name: "devmap".into(),
            root_file: "rust/devmap-cli/src/main.rs".into(),
            ecosystem: "cargo".into(),
        }],
        ..ProjectManifests::default()
    };

    let mut baseline_resolver = Resolver::new();
    baseline_resolver.index_project_manifests(&manifests);
    baseline_resolver.index_extractions(&extractions);
    let baseline = baseline_resolver
        .resolve_all(&extractions)
        .expect("baseline seam resolution succeeds");
    assert!(
        baseline
            .edges
            .iter()
            .any(|e| e.edge_kind == EdgeKind::WiredTo),
        "seam fixture must emit at least one WiredTo edge"
    );
    drop(baseline_resolver);

    let mut resolver = Resolver::new();
    resolver.index_project_manifests(&manifests);
    resolver.index_extractions(&extractions);

    let mut sink = RecordingChunkSink::new();
    let empty_reused = BTreeMap::new();
    let summary = resolver
        .resolve_all_streaming_with_limits_reusing(
            &extractions,
            ResolutionLimits::default(),
            &empty_reused,
            1,
            &mut sink,
        )
        .expect("streamed seam resolution succeeds");
    drop(resolver);

    assert_eq!(summary.chunks_processed, extractions.len());
    assert_eq!(summary.max_chunk_files, 1);

    let actual = summary.finalize(sink.edges, sink.unresolved);
    assert_resolution_bit_identical("cross_language_seams chunk_size=1", &baseline, &actual);
}
