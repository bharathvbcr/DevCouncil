//! Unit tests for file-partitioned `ResolutionStateSnapshot`, its O(affected)
//! bucket helpers, reverse-target index, byte accounting, binary round-trip,
//! and inert-value rewrite inside `Resolver::resolve_delta_with_limits`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use devmap_extract::model::EdgeKind;

use super::{ResolutionBudgetUsage, ResolutionStateSnapshot, Resolver};
use crate::model::{
    Resolution, ResolvedEdge, UnresolvedClass, UnresolvedKind, UnresolvedReference,
};

type EdgeKey<'a> = (&'a str, &'a str, &'a str, &'a str, EdgeKind);
type UnresKey<'a> = (&'a str, &'a str, &'a str);

fn edge_key(e: &ResolvedEdge) -> EdgeKey<'_> {
    (
        e.source_file.as_str(),
        e.target_file.as_str(),
        e.source_symbol.as_str(),
        e.target_symbol.as_str(),
        e.edge_kind,
    )
}

fn edge_keys(edges: &[ResolvedEdge]) -> Vec<EdgeKey<'_>> {
    edges.iter().map(edge_key).collect()
}

fn unres_keys(rows: &[UnresolvedReference]) -> Vec<UnresKey<'_>> {
    rows.iter()
        .map(|r| {
            (
                r.source_file.as_str(),
                r.source_symbol.as_str(),
                r.callee_name.as_str(),
            )
        })
        .collect()
}

fn test_edge(
    source_file: &str,
    target_file: &str,
    source_symbol: &str,
    target_symbol: &str,
    edge_kind: EdgeKind,
    details: Option<&str>,
) -> ResolvedEdge {
    ResolvedEdge::resolved(
        source_file.to_string(),
        target_file.to_string(),
        source_symbol.to_string(),
        target_symbol.to_string(),
        edge_kind,
        Arc::new(Resolution::Structural {
            target_symbol: target_symbol.to_string(),
            target_file: target_file.to_string(),
        }),
        details.map(str::to_string),
    )
}

fn test_unresolved(
    source_file: &str,
    source_symbol: &str,
    callee_name: &str,
    receiver: Option<&str>,
) -> UnresolvedReference {
    UnresolvedReference {
        source_file: source_file.to_string(),
        source_symbol: source_symbol.to_string(),
        callee_name: callee_name.to_string(),
        kind: UnresolvedKind::Call,
        resolution: Arc::new(Resolution::Unresolved {
            reason: "test".to_string(),
        }),
        class: UnresolvedClass::Builtin,
        receiver: receiver.map(str::to_string),
        site: None,
    }
}

fn empty_snapshot() -> ResolutionStateSnapshot {
    ResolutionStateSnapshot::from_full_resolve(
        &[],
        Vec::new(),
        Vec::new(),
        BTreeMap::new(),
        ResolutionBudgetUsage::default(),
    )
}

fn expected_alloc_block(bytes: usize) -> usize {
    if bytes == 0 {
        0
    } else {
        bytes.saturating_add(8).div_ceil(16).saturating_mul(16)
    }
}

fn expected_edges_slice_bytes(edges: &Vec<ResolvedEdge>) -> usize {
    let vec_bytes = expected_alloc_block(
        edges
            .capacity()
            .saturating_mul(std::mem::size_of::<ResolvedEdge>()),
    );
    edges.iter().fold(vec_bytes, |sum, edge| {
        sum.saturating_add(expected_alloc_block(edge.source_file.len()))
            .saturating_add(expected_alloc_block(edge.target_file.len()))
            .saturating_add(expected_alloc_block(edge.source_symbol.len()))
            .saturating_add(expected_alloc_block(edge.target_symbol.len()))
            .saturating_add(
                edge.details
                    .as_ref()
                    .map_or(0, |d| expected_alloc_block(d.len())),
            )
    })
}

fn expected_unresolved_bucket_bytes(file: &str, rows: &Vec<UnresolvedReference>) -> usize {
    let vec_bytes = expected_alloc_block(
        rows.capacity()
            .saturating_mul(std::mem::size_of::<UnresolvedReference>()),
    );
    let base = expected_alloc_block(file.len()).saturating_add(vec_bytes);
    rows.iter().fold(base, |sum, row| {
        sum.saturating_add(expected_alloc_block(row.source_file.len()))
            .saturating_add(expected_alloc_block(row.source_symbol.len()))
            .saturating_add(expected_alloc_block(row.callee_name.len()))
            .saturating_add(
                row.receiver
                    .as_ref()
                    .map_or(0, |r| expected_alloc_block(r.len())),
            )
    })
}

fn expected_index_deps_bucket_bytes(file: &str, deps: &Vec<u64>) -> usize {
    expected_alloc_block(file.len()).saturating_add(expected_alloc_block(
        deps.capacity().saturating_mul(std::mem::size_of::<u64>()),
    ))
}

#[test]
fn from_full_resolve_partitions_buckets_reverse_index_and_cached_bytes() {
    let self_edge = test_edge("a.ts", "a.ts", "a.ts::f", "a.ts::g", EdgeKind::Calls, None);
    let cross_edge = test_edge(
        "a.ts",
        "b.ts",
        "a.ts::f",
        "b.ts::h",
        EdgeKind::Calls,
        Some("cross"),
    );
    let seam_edge = test_edge(
        "a.ts",
        "api.rs",
        "a.ts::fetch",
        "api.rs::handle",
        EdgeKind::WiredTo,
        Some("http"),
    );
    let unresolved = test_unresolved("a.ts", "a.ts::f", "missing", Some("obj"));
    let mut deps = BTreeMap::new();
    deps.insert("a.ts".to_string(), vec![11u64, 22u64]);

    let mut snap = ResolutionStateSnapshot::from_full_resolve(
        &[],
        vec![self_edge.clone(), cross_edge.clone(), seam_edge.clone()],
        vec![unresolved.clone()],
        deps,
        ResolutionBudgetUsage::default(),
    );

    // Non-seam edges go into edges_by_file; WiredTo goes exclusively into seam_edges.
    assert_eq!(snap.edges_by_file.len(), 1);
    assert_eq!(
        edge_keys(&snap.edges_by_file["a.ts"]),
        vec![edge_key(&self_edge), edge_key(&cross_edge)]
    );
    assert_eq!(edge_keys(&snap.seam_edges), vec![edge_key(&seam_edge)]);
    assert_eq!(
        unres_keys(&snap.unresolved_by_file["a.ts"]),
        vec![("a.ts", "a.ts::f", "missing")]
    );
    assert_eq!(snap.file_index_deps["a.ts"], vec![11, 22]);

    // Reverse index tracks cross-file targets only (self-file edges excluded).
    assert_eq!(
        snap.incoming_sources_by_target.get("b.ts"),
        Some(&BTreeSet::from(["a.ts".to_string()]))
    );
    assert!(
        !snap.incoming_sources_by_target.contains_key("a.ts"),
        "self-file edges must not be entered in incoming_sources_by_target"
    );

    // Exact cached_bucket_bytes verification across all four categories.
    let expected = expected_alloc_block("a.ts".len())
        + expected_edges_slice_bytes(&snap.edges_by_file["a.ts"])
        + expected_edges_slice_bytes(&snap.seam_edges)
        + expected_unresolved_bucket_bytes("a.ts", &snap.unresolved_by_file["a.ts"])
        + expected_index_deps_bucket_bytes("a.ts", &snap.file_index_deps["a.ts"]);
    assert!(expected > 1);
    assert_eq!(snap.cached_bucket_bytes(), expected);

    // Clearing derived state and calling rebuild_derived_indexes restores everything identically.
    snap.incoming_sources_by_target.clear();
    snap.rebuild_derived_indexes();
    assert_eq!(
        snap.incoming_sources_by_target.get("b.ts"),
        Some(&BTreeSet::from(["a.ts".to_string()]))
    );
    assert!(!snap.incoming_sources_by_target.contains_key("a.ts"));
    assert_eq!(snap.cached_bucket_bytes(), expected);
}

#[test]
fn cached_bucket_bytes_isolated_per_estimator_and_zero_block() {
    // 1. Edge bucket only (also exercises alloc_block(0) via details: None).
    let mut snap_edges = empty_snapshot();
    let e = test_edge("a.ts", "b.ts", "a.ts::f", "b.ts::g", EdgeKind::Calls, None);
    snap_edges.replace_file_edges("a.ts".to_string(), vec![e]);
    let expected_edge_bytes = expected_alloc_block("a.ts".len())
        + expected_edges_slice_bytes(&snap_edges.edges_by_file["a.ts"]);
    assert!(expected_edge_bytes > 1);
    assert_eq!(snap_edges.cached_bucket_bytes(), expected_edge_bytes);

    // 2. Seam edges only.
    let mut snap_seams = empty_snapshot();
    let seam = test_edge(
        "a.ts",
        "api.rs",
        "a.ts::req",
        "api.rs::ep",
        EdgeKind::WiredTo,
        Some("seam"),
    );
    snap_seams.replace_seam_edges(vec![seam]);
    let expected_seam_bytes = expected_edges_slice_bytes(&snap_seams.seam_edges);
    assert!(expected_seam_bytes > 1);
    assert_eq!(snap_seams.cached_bucket_bytes(), expected_seam_bytes);

    // 3. Unresolved bucket only.
    let mut snap_unres = empty_snapshot();
    let row = test_unresolved("a.ts", "a.ts::f", "unknown", Some("recv"));
    snap_unres.replace_file_unresolved("a.ts".to_string(), vec![row]);
    let expected_unres_bytes =
        expected_unresolved_bucket_bytes("a.ts", &snap_unres.unresolved_by_file["a.ts"]);
    assert!(expected_unres_bytes > 1);
    assert_eq!(snap_unres.cached_bucket_bytes(), expected_unres_bytes);

    // 4. Index deps bucket only.
    let mut snap_deps = empty_snapshot();
    snap_deps.replace_file_index_deps("a.ts".to_string(), vec![1, 2, 3]);
    let expected_deps_bytes =
        expected_index_deps_bucket_bytes("a.ts", &snap_deps.file_index_deps["a.ts"]);
    assert!(expected_deps_bytes > 1);
    assert_eq!(snap_deps.cached_bucket_bytes(), expected_deps_bytes);

    // 5. Empty snapshot has 0 bytes (exercises alloc_block(0) == 0).
    let empty = empty_snapshot();
    assert_eq!(empty.cached_bucket_bytes(), 0);
}

#[test]
fn bucket_mutators_update_buckets_reverse_index_and_bytes_incrementally() {
    let mut snap = empty_snapshot();

    // Insert edges for a.ts: both self-edge (a -> a) and cross-file edge (a -> b).
    let e_self = test_edge("a.ts", "a.ts", "a.ts::f", "a.ts::g", EdgeKind::Calls, None);
    let e_ab = test_edge("a.ts", "b.ts", "a.ts::f", "b.ts::h", EdgeKind::Calls, None);
    snap.replace_file_edges("a.ts".to_string(), vec![e_self.clone(), e_ab]);
    assert_eq!(
        snap.incoming_sources_by_target.get("b.ts"),
        Some(&BTreeSet::from(["a.ts".to_string()]))
    );
    assert!(!snap.incoming_sources_by_target.contains_key("a.ts"));

    // Replace a.ts edges with (a -> a) and (a -> c): b.ts must be unlinked, c.ts linked, a.ts excluded.
    let e_ac = test_edge("a.ts", "c.ts", "a.ts::f", "c.ts::k", EdgeKind::Calls, None);
    snap.replace_file_edges("a.ts".to_string(), vec![e_self, e_ac]);
    assert!(!snap.incoming_sources_by_target.contains_key("b.ts"));
    assert_eq!(
        snap.incoming_sources_by_target.get("c.ts"),
        Some(&BTreeSet::from(["a.ts".to_string()]))
    );
    assert!(!snap.incoming_sources_by_target.contains_key("a.ts"));

    // Add unresolved, index deps, and seam edges for a.ts.
    let row = test_unresolved("a.ts", "a.ts::f", "foo", None);
    snap.replace_file_unresolved("a.ts".to_string(), vec![row]);
    assert_eq!(
        unres_keys(&snap.unresolved_by_file["a.ts"]),
        vec![("a.ts", "a.ts::f", "foo")]
    );

    snap.replace_file_index_deps("a.ts".to_string(), vec![7, 8]);
    assert_eq!(snap.file_index_deps["a.ts"], vec![7, 8]);

    let seam = test_edge(
        "a.ts",
        "x.rs",
        "a.ts::s",
        "x.rs::s",
        EdgeKind::WiredTo,
        None,
    );
    snap.replace_seam_edges(vec![seam.clone()]);
    assert_eq!(edge_keys(&snap.seam_edges), vec![edge_key(&seam)]);

    let incremental_bytes = snap.cached_bucket_bytes();
    snap.rebuild_derived_indexes();
    assert_eq!(incremental_bytes, snap.cached_bucket_bytes());

    // remove_file removes a.ts from all per-file maps, unlinks c.ts, and updates bytes.
    snap.remove_file("a.ts");
    assert!(!snap.edges_by_file.contains_key("a.ts"));
    assert!(!snap.unresolved_by_file.contains_key("a.ts"));
    assert!(!snap.file_index_deps.contains_key("a.ts"));
    assert!(!snap.incoming_sources_by_target.contains_key("c.ts"));
    let after_remove_bytes = snap.cached_bucket_bytes();
    assert!(after_remove_bytes < incremental_bytes);
    snap.rebuild_derived_indexes();
    assert_eq!(after_remove_bytes, snap.cached_bucket_bytes());
}

#[test]
fn scoped_incident_and_import_queries_return_exact_edge_sets() {
    // Files: a.ts (affected), b.ts (unaffected), c.ts (unaffected), d.ts (affected).
    let e_a_to_b = test_edge("a.ts", "b.ts", "a.ts::f", "b.ts::g", EdgeKind::Calls, None);
    let e_a_to_d = test_edge("a.ts", "d.ts", "a.ts::f", "d.ts::k", EdgeKind::Calls, None);
    let e_b_to_a = test_edge(
        "b.ts",
        "a.ts",
        "b.ts::g",
        "a.ts::f",
        EdgeKind::Imports,
        None,
    );
    let e_b_to_b = test_edge(
        "b.ts",
        "b.ts",
        "b.ts::g",
        "b.ts::g",
        EdgeKind::Imports,
        None,
    );
    let e_b_to_c_import = test_edge(
        "b.ts",
        "c.ts",
        "b.ts::g",
        "c.ts::h",
        EdgeKind::Imports,
        None,
    );
    let e_b_to_c_call = test_edge("b.ts", "c.ts", "b.ts::g", "c.ts::h", EdgeKind::Calls, None);

    // Seam edges: one outgoing from affected, one incoming to affected, one unrelated.
    let seam_from_a = test_edge(
        "a.ts",
        "c.ts",
        "a.ts::s",
        "c.ts::s",
        EdgeKind::WiredTo,
        None,
    );
    let seam_to_a = test_edge(
        "c.ts",
        "a.ts",
        "c.ts::t",
        "a.ts::t",
        EdgeKind::WiredTo,
        None,
    );
    let seam_unrelated = test_edge(
        "b.ts",
        "c.ts",
        "b.ts::u",
        "c.ts::u",
        EdgeKind::WiredTo,
        None,
    );

    let unres_a = test_unresolved("a.ts", "a.ts::f", "miss_a", None);
    let unres_b = test_unresolved("b.ts", "b.ts::g", "miss_b", None);

    let snap = ResolutionStateSnapshot::from_full_resolve(
        &[],
        vec![
            e_a_to_b.clone(),
            e_a_to_d.clone(),
            e_b_to_a.clone(),
            e_b_to_b.clone(),
            e_b_to_c_import.clone(),
            e_b_to_c_call.clone(),
            seam_from_a.clone(),
            seam_to_a.clone(),
            seam_unrelated.clone(),
        ],
        vec![unres_a, unres_b],
        BTreeMap::new(),
        ResolutionBudgetUsage::default(),
    );

    let affected = BTreeSet::from(["a.ts".to_string(), "d.ts".to_string()]);

    // scoped_edges_for: non-seam edges with source_file in affected + all seam_edges.
    let scoped = snap.scoped_edges_for(&affected);
    let scoped_k = edge_keys(&scoped);
    assert_eq!(scoped_k.len(), 5);
    assert!(scoped_k.contains(&edge_key(&e_a_to_b)));
    assert!(scoped_k.contains(&edge_key(&e_a_to_d)));
    assert!(scoped_k.contains(&edge_key(&seam_from_a)));
    assert!(scoped_k.contains(&edge_key(&seam_to_a)));
    assert!(scoped_k.contains(&edge_key(&seam_unrelated)));
    assert!(!scoped_k.contains(&edge_key(&e_b_to_c_call)));

    // scoped_unresolved_for: only rows with source_file in affected.
    let scoped_unres = snap.scoped_unresolved_for(&affected);
    assert_eq!(
        unres_keys(&scoped_unres),
        vec![("a.ts", "a.ts::f", "miss_a")]
    );

    // incident_edges_for: outgoing from affected (a->b, a->d), incoming from external (b->a),
    // and seam edges touching affected on either side (seam_from_a, seam_to_a). No duplicates!
    let incident = snap.incident_edges_for(&affected);
    let incident_k = edge_keys(&incident);
    assert_eq!(incident_k.len(), 5);
    assert!(incident_k.contains(&edge_key(&e_a_to_b)));
    assert!(incident_k.contains(&edge_key(&e_a_to_d)));
    assert!(incident_k.contains(&edge_key(&e_b_to_a)));
    assert!(incident_k.contains(&edge_key(&seam_from_a)));
    assert!(incident_k.contains(&edge_key(&seam_to_a)));
    assert!(!incident_k.contains(&edge_key(&seam_unrelated)));
    assert!(!incident_k.contains(&edge_key(&e_b_to_c_call)));
    assert!(!incident_k.contains(&edge_key(&e_b_to_c_import)));

    // incident_and_import_edges_for: adds ONLY non-incident cross-file Imports (b->c import),
    // excluding self-file imports (b->b), non-import cross-file calls (b->c call), and
    // already-incident imports (b->a, which must appear exactly once).
    let incident_plus_imports = snap.incident_and_import_edges_for(&affected);
    let plus_k = edge_keys(&incident_plus_imports);
    assert_eq!(plus_k.len(), 6);
    assert!(plus_k.contains(&edge_key(&e_b_to_c_import)));
    assert!(!plus_k.contains(&edge_key(&e_b_to_b)));
    assert!(!plus_k.contains(&edge_key(&e_b_to_c_call)));
    assert_eq!(
        plus_k.iter().filter(|k| **k == edge_key(&e_b_to_a)).count(),
        1
    );
}

#[test]
fn encode_borrowed_from_bytes_and_result_roundtrips_preserve_partitions() {
    let e_non_seam = test_edge("a.ts", "b.ts", "a.ts::f", "b.ts::g", EdgeKind::Calls, None);
    let e_seam = test_edge(
        "a.ts",
        "api.rs",
        "a.ts::req",
        "api.rs::ep",
        EdgeKind::WiredTo,
        None,
    );
    let unres = test_unresolved("a.ts", "a.ts::f", "missing", None);
    let mut deps = BTreeMap::new();
    deps.insert("a.ts".to_string(), vec![42u64]);

    let bytes = ResolutionStateSnapshot::encode_borrowed(
        &[],
        &[e_non_seam.clone(), e_seam.clone()],
        std::slice::from_ref(&unres),
        &deps,
        ResolutionBudgetUsage::default(),
    )
    .expect("encode_borrowed");
    assert!(bytes.len() > 8);

    let mut decoded = ResolutionStateSnapshot::from_bytes(&bytes).expect("from_bytes");
    assert_eq!(
        edge_keys(&decoded.edges_by_file["a.ts"]),
        vec![edge_key(&e_non_seam)]
    );
    assert_eq!(edge_keys(&decoded.seam_edges), vec![edge_key(&e_seam)]);
    assert_eq!(
        unres_keys(&decoded.unresolved_by_file["a.ts"]),
        vec![("a.ts", "a.ts::f", "missing")]
    );
    assert_eq!(decoded.file_index_deps["a.ts"], vec![42u64]);
    assert_eq!(
        decoded.incoming_sources_by_target.get("b.ts"),
        Some(&BTreeSet::from(["a.ts".to_string()]))
    );
    let orig_bytes = decoded.cached_bucket_bytes();
    assert!(orig_bytes > 1);

    // take_resolution_result -> restore_from_resolution_result round-trip.
    let taken = decoded.take_resolution_result();
    let taken_k = edge_keys(&taken.edges);
    assert_eq!(taken_k.len(), 2);
    assert!(taken_k.contains(&edge_key(&e_non_seam)));
    assert!(taken_k.contains(&edge_key(&e_seam)));
    assert_eq!(
        unres_keys(&taken.unresolved),
        vec![("a.ts", "a.ts::f", "missing")]
    );
    assert!(decoded.edges_by_file.is_empty());
    assert!(decoded.seam_edges.is_empty());

    decoded.restore_from_resolution_result(taken);
    assert_eq!(
        edge_keys(&decoded.edges_by_file["a.ts"]),
        vec![edge_key(&e_non_seam)]
    );
    assert_eq!(edge_keys(&decoded.seam_edges), vec![edge_key(&e_seam)]);
    assert_eq!(
        unres_keys(&decoded.unresolved_by_file["a.ts"]),
        vec![("a.ts", "a.ts::f", "missing")]
    );
    assert_eq!(
        decoded.incoming_sources_by_target.get("b.ts"),
        Some(&BTreeSet::from(["a.ts".to_string()]))
    );
    let expected_restored = expected_alloc_block("a.ts".len())
        + expected_edges_slice_bytes(&decoded.edges_by_file["a.ts"])
        + expected_edges_slice_bytes(&decoded.seam_edges)
        + expected_unresolved_bucket_bytes("a.ts", &decoded.unresolved_by_file["a.ts"])
        + expected_index_deps_bucket_bytes("a.ts", &decoded.file_index_deps["a.ts"]);
    assert_eq!(decoded.cached_bucket_bytes(), expected_restored);

    // into_resolution_result preserves both edges and unresolved rows.
    let resolver = Resolver::new();
    let result = decoded.into_resolution_result(&resolver);
    let res_k = edge_keys(&result.edges);
    assert_eq!(res_k.len(), 2);
    assert!(res_k.contains(&edge_key(&e_non_seam)));
    assert!(res_k.contains(&edge_key(&e_seam)));
    assert_eq!(
        unres_keys(&result.unresolved),
        vec![("a.ts", "a.ts::f", "missing")]
    );
}

#[test]
#[cfg(feature = "parse")]
fn resolve_delta_with_limits_rewrites_only_calls_to_inert_values() {
    use devmap_extract::extract_file;

    use super::ResolutionLimits;

    let lib = extract_file(
        "lib.ts",
        "export const INERT_CONST = 42;\nexport function realFn() { return 1; }\n",
    );
    let caller_v1 = extract_file(
        "caller.ts",
        "import { INERT_CONST, realFn } from './lib';\nexport function run() { return realFn(); }\n",
    );
    let extractions_v1 = vec![lib.clone(), caller_v1];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions_v1);
    let initial_reuse = resolver
        .resolve_all_with_limits_reusing(
            &extractions_v1,
            ResolutionLimits::default(),
            Default::default(),
        )
        .expect("initial resolve");
    let mut state = ResolutionStateSnapshot::from_full_resolve(
        &extractions_v1,
        initial_reuse.result.edges,
        initial_reuse.result.unresolved,
        initial_reuse.file_index_deps,
        initial_reuse.budget,
    );

    // Delta-resolve an edited caller.ts that still calls both INERT_CONST and realFn.
    let caller_v2 = extract_file(
        "caller.ts",
        "import { INERT_CONST, realFn } from './lib';\nexport function run() {\n  INERT_CONST();\n  return realFn() + 1;\n}\n",
    );
    resolver
        .resolve_delta_with_limits(
            &[caller_v2],
            &[],
            &[],
            &mut state,
            ResolutionLimits::default(),
        )
        .expect("delta resolve");

    let caller_edges = &state.edges_by_file["caller.ts"];
    // Call to INERT_CONST must be rewritten from Calls -> References.
    assert!(
        caller_edges.iter().any(|e| {
            e.source_symbol == "caller.ts::run"
                && e.target_symbol == "lib.ts::INERT_CONST"
                && e.edge_kind == EdgeKind::References
        }),
        "Call to inert value must be rewritten to References; edges: {caller_edges:?}"
    );
    assert!(
        !caller_edges.iter().any(|e| {
            e.source_symbol == "caller.ts::run"
                && e.target_symbol == "lib.ts::INERT_CONST"
                && e.edge_kind == EdgeKind::Calls
        }),
        "Call to inert value must not remain Calls"
    );
    // Call to realFn (not inert) must remain Calls.
    assert!(
        caller_edges.iter().any(|e| {
            e.source_symbol == "caller.ts::run"
                && e.target_symbol == "lib.ts::realFn"
                && e.edge_kind == EdgeKind::Calls
        }),
        "Call to real callable function must remain Calls; edges: {caller_edges:?}"
    );
    // Import edge to lib.ts must remain Imports (not rewritten to References).
    assert!(
        caller_edges
            .iter()
            .any(|e| e.target_file == "lib.ts" && e.edge_kind == EdgeKind::Imports),
        "Import edge must remain Imports; edges: {caller_edges:?}"
    );
}
