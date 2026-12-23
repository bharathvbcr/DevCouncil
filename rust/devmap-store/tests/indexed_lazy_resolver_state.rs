//! Integration tests for the indexed lazy resolver store (`resolver-state.sqlite`)
//! and file-scoped additive seam state (`delta_seam_file_state`).
//!
//! Covers:
//! 1. Multi-language parity (Rust, TypeScript, Python, Go, and cross-language
//!    HTTP seams): lazy delta resolution produces the exact same `ResolvedEdge`,
//!    `UnresolvedReference`, `WiredTo` seam edges, and `delta_bucket_deps`
//!    invalidation set as a cold build.
//! 2. Regression bounds: a 1-file `inc2` build reads < 5 MiB from the indexed
//!    resolver store and keeps peak RSS < 250 MiB.
//! 3. Fail-closed fallbacks and v30 read-only compatibility: manifest changes,
//!    corrupted sidecar headers/tokens, and global surface mutations cleanly
//!    fall back to full `index_extractions`, while `MIN_READER_SCHEMA_VERSION`
//!    remains 30 and `Store::open_read_only` works without schema bumps.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use devmap_analyze::analyze;
use devmap_extract::{extract_file, Extraction, ProjectManifests};
use devmap_resolve::resolver::{DeltaIndexOutcome, Resolver, SeamIndexState};
use devmap_resolve::{ResolutionLimits, ResolutionResult};
use devmap_store::{
    resolver_state_sidecar_path, serialize_delta_limits_json, serialize_delta_usage_json,
    write_indexed_resolver_state_to_temp_file, DeltaGenerationPersist, GenerationWriteOpts, Store,
};

fn scratch_db(name: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-indexed-lazy-{name}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("devmap.sqlite")
}

fn normalized_edges(res: &ResolutionResult) -> BTreeSet<(String, String, String, String, String)> {
    res.edges
        .iter()
        .map(|e| {
            (
                e.source_file.clone(),
                e.source_symbol.clone(),
                e.target_file.clone(),
                e.target_symbol.clone(),
                format!("{:?}", e.edge_kind),
            )
        })
        .collect()
}

fn normalized_unresolved(res: &ResolutionResult) -> BTreeSet<(String, String, String, String)> {
    res.unresolved
        .iter()
        .map(|u| {
            (
                u.source_file.clone(),
                u.source_symbol.clone(),
                u.callee_name.clone(),
                format!("{:?}", u.kind),
            )
        })
        .collect()
}

fn read_vm_hwm_kib() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            let num = rest.split_whitespace().next()?;
            return num.parse::<u64>().ok();
        }
    }
    None
}

fn persist_cold(
    store: &Store,
    db: &std::path::Path,
    exts: &[Extraction],
    manifests: &ProjectManifests,
    limits: &ResolutionLimits,
) -> ResolutionResult {
    let mut resolver = Resolver::new();
    resolver.index_project_manifests(manifests);
    resolver.index_extractions(exts);
    let reuse = resolver
        .resolve_all_with_limits_reusing(exts, *limits, BTreeMap::new())
        .unwrap();
    let res = reuse.result;
    let usage = reuse.budget;
    let temp_state = write_indexed_resolver_state_to_temp_file(&resolver, Some(db)).unwrap();
    drop(resolver);
    let ana = analyze(exts, &res);
    let seam_state = SeamIndexState::from_extractions(exts);
    let seam_entries = seam_state
        .to_file_entries()
        .into_iter()
        .map(|(p, e)| (p, Some(e)))
        .collect();
    store
        .save_generation_with_opts(
            exts,
            &res,
            &ana,
            GenerationWriteOpts {
                architecture: Some(devmap_store::derive_generation_architecture(
                    0, exts, &res, &ana,
                )),
                delta_state: Some(DeltaGenerationPersist {
                    resolver_state_file: Some(std::sync::Arc::new(temp_state)),
                    resolver_exported_shards: None,
                    resolver_delta_patch: None,
                    seam_file_entries: seam_entries,
                    limits_json: serialize_delta_limits_json(limits).unwrap(),
                    usage_json: serialize_delta_usage_json(usage).unwrap(),
                    affected_file_deps: reuse.file_index_deps,
                    full_replace_file_state: true,
                }),
                ..Default::default()
            },
        )
        .unwrap();
    res
}

/// 1. Parity test across Rust, TypeScript, Python, Go, and cross-language HTTP seams.
#[test]
fn lazy_delta_matches_cold_across_rust_ts_python_go_and_seams() {
    let db = scratch_db("multilang-parity");
    let store = Store::open(&db).unwrap();
    let limits = ResolutionLimits::default();
    let manifests = ProjectManifests::default();

    let mut files: BTreeMap<String, String> = BTreeMap::from([
        (
            "src/util.rs".to_string(),
            "pub fn compute_tax(amount: i64) -> i64 {\n    amount * 2\n}\n".to_string(),
        ),
        (
            "src/lib.rs".to_string(),
            "mod util;\npub fn total(amount: i64) -> i64 {\n    util::compute_tax(amount) + 1\n}\n"
                .to_string(),
        ),
        (
            "web/api.ts".to_string(),
            "export async function fetchOrders(): Promise<Response> {\n  return fetch('/api/v1/orders');\n}\n"
                .to_string(),
        ),
        (
            "web/app.ts".to_string(),
            "import { fetchOrders } from './api';\nexport async function runApp() {\n  return fetchOrders();\n}\n"
                .to_string(),
        ),
        (
            "py/server.py".to_string(),
            "def register_routes(app):\n    @app.get('/api/v1/orders')\n    def list_orders():\n        return helper_orders()\n\ndef helper_orders():\n    return []\n"
                .to_string(),
        ),
        (
            "py/client.py".to_string(),
            "from server import helper_orders\n\ndef load_local():\n    return helper_orders()\n"
                .to_string(),
        ),
        (
            "go/pkg/math.go".to_string(),
            "package pkg\n\nfunc Double(x int) int {\n\treturn x * 2\n}\n".to_string(),
        ),
        (
            "go/pkg/use.go".to_string(),
            "package pkg\n\nfunc Quad(x int) int {\n\treturn Double(x + 1)\n}\n".to_string(),
        ),
    ]);

    let build_exts = |map: &BTreeMap<String, String>| -> Vec<Extraction> {
        map.iter().map(|(p, s)| extract_file(p, s)).collect()
    };

    let mut exts = build_exts(&files);
    let _cold_res = persist_cold(&store, &db, &exts, &manifests, &limits);
    store.check_delta_state_eligible(&limits).unwrap();

    // Sequence of single-file edits spanning Rust, TypeScript, Python, Go,
    // and cross-language HTTP seams.
    let edits: Vec<(&str, &str)> = vec![
        // Rust body + helper edit
        (
            "src/util.rs",
            "fn scale(v: i64) -> i64 { v * 3 }\npub fn compute_tax(amount: i64) -> i64 {\n    scale(amount)\n}\n",
        ),
        // TypeScript caller edit
        (
            "web/app.ts",
            "import { fetchOrders } from './api';\nexport async function runApp() {\n  const res = await fetchOrders();\n  return res;\n}\n",
        ),
        // Python helper edit
        (
            "py/client.py",
            "from server import helper_orders\n\ndef load_local():\n    items = helper_orders()\n    return len(items)\n",
        ),
        // Go function edit
        (
            "go/pkg/use.go",
            "package pkg\n\nfunc Quad(x int) int {\n\treturn Double(x + 2)\n}\n",
        ),
        // Cross-language HTTP seam edit: add /api/v1/health route in Python server
        (
            "py/server.py",
            "def register_routes(app):\n    @app.get('/api/v1/orders')\n    def list_orders():\n        return helper_orders()\n    @app.get('/api/v1/health')\n    def health():\n        return 'ok'\n\ndef helper_orders():\n    return []\n",
        ),
        // Cross-language HTTP seam edit: call /api/v1/health from TypeScript
        (
            "web/api.ts",
            "export async function fetchOrders(): Promise<Response> {\n  await fetch('/api/v1/health');\n  return fetch('/api/v1/orders');\n}\n",
        ),
    ];

    for (edit_path, new_src) in edits {
        let prev_ext = exts
            .iter()
            .find(|e| e.file_path == edit_path)
            .cloned()
            .unwrap();
        files.insert(edit_path.to_string(), new_src.to_string());
        let new_ext = extract_file(edit_path, new_src);
        let next_exts = build_exts(&files);

        // 1. Lazy delta resolution using `resolver-state.sqlite` + `delta_seam_file_state`.
        let mut lazy_resolver = store.load_delta_resolver(&manifests).unwrap();
        assert!(lazy_resolver.is_lazy());
        let outcome = lazy_resolver.update_extractions_delta(
            std::slice::from_ref(&new_ext),
            std::slice::from_ref(&prev_ext),
            &[],
        );
        let (mutated_buckets, resolver_mutated) = match outcome {
            DeltaIndexOutcome::Applied {
                mutated_buckets,
                resolver_mutated,
                ..
            } => (mutated_buckets, resolver_mutated),
            other => panic!("expected DeltaIndexOutcome::Applied for {edit_path}, got {other:?}"),
        };

        let changed_set = BTreeSet::from([edit_path.to_string()]);
        let (mut res_meta, invalidated_paths) = store
            .load_delta_resolution_meta(&mutated_buckets, &changed_set)
            .unwrap();

        let invalidated_set: BTreeSet<String> = invalidated_paths.iter().cloned().collect();
        let invalidated_exts: Vec<Extraction> = next_exts
            .iter()
            .filter(|e| invalidated_set.contains(&e.file_path))
            .cloned()
            .collect();
        let mut affected_set = changed_set.clone();
        affected_set.extend(invalidated_paths.iter().cloned());
        let affected_paths: Vec<String> = affected_set.iter().cloned().collect();

        let patch = lazy_resolver
            .compute_delta_resolution_patch(
                std::slice::from_ref(&new_ext),
                &invalidated_exts,
                &[],
                &mut res_meta,
                limits,
            )
            .unwrap();

        let shard_patch = if resolver_mutated {
            Some(lazy_resolver.take_dirty_shard_patch(true).unwrap())
        } else {
            None
        };
        drop(lazy_resolver);

        // Combine unchanged files' stored edges with the freshly resolved delta patch.
        let unchanged_paths: BTreeSet<String> = next_exts
            .iter()
            .map(|e| e.file_path.clone())
            .filter(|p| !affected_set.contains(p))
            .collect();
        let (unchanged_res, _prev_wired_to) = store
            .load_delta_resolution_edges_for_paths(&unchanged_paths)
            .unwrap();
        let mut combined_edges = unchanged_res.edges;
        combined_edges.extend(patch.new_edges.iter().cloned());
        let mut combined_unresolved = unchanged_res.unresolved;
        combined_unresolved.extend(patch.new_unresolved.iter().cloned());
        let lazy_res = ResolutionResult {
            edges: combined_edges,
            unresolved: combined_unresolved,
            receiver_types: patch.receiver_types,
            reexport_chains: patch.reexport_chains,
        };

        // Persist the delta update so subsequent iterations chain on top of it.
        let ana = analyze(&next_exts, &lazy_res);
        let affected_deps: BTreeMap<String, Vec<u64>> = affected_paths
            .iter()
            .filter_map(|p| {
                res_meta
                    .file_index_deps
                    .get(p)
                    .map(|d| (p.clone(), d.clone()))
            })
            .collect();
        let seam_updates = BTreeMap::from([(
            edit_path.to_string(),
            res_meta.seam_state.file_entry(edit_path),
        )]);
        store
            .save_generation_with_opts(
                &next_exts,
                &lazy_res,
                &ana,
                GenerationWriteOpts {
                    affected_paths: affected_paths.clone(),
                    architecture: Some(devmap_store::derive_generation_architecture(
                        0, &next_exts, &lazy_res, &ana,
                    )),
                    delta_state: Some(DeltaGenerationPersist {
                        resolver_state_file: None,
                        resolver_exported_shards: None,
                        resolver_delta_patch: shard_patch,
                        seam_file_entries: seam_updates,
                        limits_json: serialize_delta_limits_json(&limits).unwrap(),
                        usage_json: serialize_delta_usage_json(patch.usage).unwrap(),
                        affected_file_deps: affected_deps,
                        full_replace_file_state: false,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();

        // 2. Cold reference build on the exact same corpus.
        let mut cold_resolver = Resolver::new();
        cold_resolver.index_project_manifests(&manifests);
        cold_resolver.index_extractions(&next_exts);
        let cold_reuse = cold_resolver
            .resolve_all_with_limits_reusing(&next_exts, limits, BTreeMap::new())
            .unwrap();
        let cold_res = cold_reuse.result;

        // 3. Assert exact parity on ResolvedEdge (including WiredTo), UnresolvedReference,
        //    and delta_bucket_deps for the edited file.
        assert_eq!(
            normalized_edges(&lazy_res),
            normalized_edges(&cold_res),
            "ResolvedEdge + WiredTo parity mismatch after editing {edit_path}"
        );
        assert_eq!(
            normalized_unresolved(&lazy_res),
            normalized_unresolved(&cold_res),
            "UnresolvedReference parity mismatch after editing {edit_path}"
        );

        let cold_deps_for_edit: BTreeSet<u64> = cold_reuse
            .file_index_deps
            .get(edit_path)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .collect();
        let lazy_deps_for_edit: BTreeSet<u64> = res_meta
            .file_index_deps
            .get(edit_path)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .collect();
        assert_eq!(
            lazy_deps_for_edit, cold_deps_for_edit,
            "delta_bucket_deps parity mismatch after editing {edit_path}"
        );

        // Verify persisted SeamIndexState matches cold SeamIndexState.
        let (reloaded_meta, _) = store
            .load_delta_resolution_meta(&BTreeSet::new(), &BTreeSet::new())
            .unwrap();
        let cold_seam_entries = SeamIndexState::from_extractions(&next_exts).to_file_entries();
        assert_eq!(
            reloaded_meta.seam_state.to_file_entries(),
            cold_seam_entries,
            "delta_seam_file_state parity mismatch after editing {edit_path}"
        );

        exts = next_exts;
    }

    drop(store);
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

/// 2. Regression test: 1-file `inc2` reads < 5 MiB from `resolver-state.sqlite`
///    and allocates < 250 MiB peak RSS.
#[test]
fn single_file_inc2_reads_under_5mib_and_peak_rss_under_250mib() {
    let db = scratch_db("inc2-bytes-and-rss");
    let store = Store::open(&db).unwrap();
    let limits = ResolutionLimits::default();
    let manifests = ProjectManifests::default();

    // Generate a 240-file corpus across Python and TypeScript so the indexed
    // resolver sidecar has hundreds of independent file shards.
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    for i in 0..120usize {
        files.insert(
            format!("py/mod_{i:03}.py"),
            format!(
                "def helper_{i:03}(x):\n    return x + {i}\n\ndef work_{i:03}(x):\n    return helper_{i:03}(x) * 2\n"
            ),
        );
        files.insert(
            format!("ts/mod_{i:03}.ts"),
            format!(
                "export function calc_{i:03}(n: number): number {{ return n + {i}; }}\nexport function run_{i:03}(n: number): number {{ return calc_{i:03}(n) + 1; }}\n"
            ),
        );
    }

    let build_exts = |map: &BTreeMap<String, String>| -> Vec<Extraction> {
        map.iter().map(|(p, s)| extract_file(p, s)).collect()
    };

    // Cold build
    let mut exts = build_exts(&files);
    persist_cold(&store, &db, &exts, &manifests, &limits);
    let sidecar_path = resolver_state_sidecar_path(&db).unwrap();
    let sidecar_bytes = std::fs::metadata(&sidecar_path).unwrap().len();
    assert!(sidecar_bytes > 0, "resolver-state.sqlite must be non-empty");

    // inc1: edit 1 TypeScript file
    let inc1_path = "ts/mod_010.ts";
    let prev_inc1 = exts
        .iter()
        .find(|e| e.file_path == inc1_path)
        .cloned()
        .unwrap();
    let new_inc1_src =
        "export function calc_010(n: number): number { return n + 100; }\nexport function run_010(n: number): number { return calc_010(n) + 2; }\n";
    files.insert(inc1_path.to_string(), new_inc1_src.to_string());
    let new_inc1 = extract_file(inc1_path, new_inc1_src);
    let exts_inc1 = build_exts(&files);
    {
        let mut r = store.load_delta_resolver(&manifests).unwrap();
        let outcome = r.update_extractions_delta(
            std::slice::from_ref(&new_inc1),
            std::slice::from_ref(&prev_inc1),
            &[],
        );
        let (mutated_buckets, resolver_mutated) = match outcome {
            DeltaIndexOutcome::Applied {
                mutated_buckets,
                resolver_mutated,
                ..
            } => (mutated_buckets, resolver_mutated),
            other => panic!("expected Applied on inc1, got {other:?}"),
        };
        let changed_set = BTreeSet::from([inc1_path.to_string()]);
        let (mut res_meta, _) = store
            .load_delta_resolution_meta(&mutated_buckets, &changed_set)
            .unwrap();
        let patch = r
            .compute_delta_resolution_patch(
                std::slice::from_ref(&new_inc1),
                &[],
                &[],
                &mut res_meta,
                limits,
            )
            .unwrap();
        let shard_patch = if resolver_mutated {
            Some(r.take_dirty_shard_patch(true).unwrap())
        } else {
            None
        };
        drop(r);
        let res = ResolutionResult {
            edges: patch.new_edges,
            unresolved: patch.new_unresolved,
            receiver_types: patch.receiver_types,
            reexport_chains: patch.reexport_chains,
        };
        let ana = analyze(&exts_inc1, &res);
        store
            .save_generation_with_opts(
                &exts_inc1,
                &res,
                &ana,
                GenerationWriteOpts {
                    affected_paths: vec![inc1_path.to_string()],
                    architecture: Some(devmap_store::derive_generation_architecture(
                        0, &exts_inc1, &res, &ana,
                    )),
                    delta_state: Some(DeltaGenerationPersist {
                        resolver_state_file: None,
                        resolver_exported_shards: None,
                        resolver_delta_patch: shard_patch,
                        seam_file_entries: BTreeMap::from([(
                            inc1_path.to_string(),
                            res_meta.seam_state.file_entry(inc1_path),
                        )]),
                        limits_json: serialize_delta_limits_json(&limits).unwrap(),
                        usage_json: serialize_delta_usage_json(patch.usage).unwrap(),
                        affected_file_deps: BTreeMap::from([(
                            inc1_path.to_string(),
                            res_meta
                                .file_index_deps
                                .remove(inc1_path)
                                .unwrap_or_default(),
                        )]),
                        full_replace_file_state: false,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
    }
    exts = exts_inc1;

    // inc2: edit 1 Python file and assert bytes read < 5 MiB and RSS < 250 MiB.
    let inc2_path = "py/mod_042.py";
    let prev_inc2 = exts
        .iter()
        .find(|e| e.file_path == inc2_path)
        .cloned()
        .unwrap();
    let new_inc2_src =
        "def helper_042(x):\n    return x + 420\n\ndef work_042(x):\n    return helper_042(x) * 3\n";
    let new_inc2 = extract_file(inc2_path, new_inc2_src);

    let mut r = store.load_delta_resolver(&manifests).unwrap();
    assert!(r.is_lazy());
    let outcome = r.update_extractions_delta(
        std::slice::from_ref(&new_inc2),
        std::slice::from_ref(&prev_inc2),
        &[],
    );
    let mutated_buckets = match outcome {
        DeltaIndexOutcome::Applied {
            mutated_buckets, ..
        } => mutated_buckets,
        other => panic!("expected Applied on inc2, got {other:?}"),
    };
    let changed_set = BTreeSet::from([inc2_path.to_string()]);
    let (mut res_meta, _) = store
        .load_delta_resolution_meta(&mutated_buckets, &changed_set)
        .unwrap();
    r.compute_delta_resolution_patch(
        std::slice::from_ref(&new_inc2),
        &[],
        &[],
        &mut res_meta,
        limits,
    )
    .unwrap();
    let bytes_read = r.lazy_bytes_read();
    let _patch = r.take_dirty_shard_patch(true).unwrap();
    drop(r);

    const FIVE_MIB: u64 = 5 * 1024 * 1024;
    assert!(
        bytes_read < FIVE_MIB,
        "1-file inc2 must read < 5 MiB from resolver-state.sqlite, read {bytes_read} bytes"
    );
    assert!(
        bytes_read < sidecar_bytes,
        "1-file inc2 must read only a small subset of resolver-state.sqlite ({bytes_read} >= {sidecar_bytes})"
    );
    if let Some(vm_hwm_kib) = read_vm_hwm_kib() {
        const LIMIT_KIB: u64 = 250 * 1024;
        assert!(
            vm_hwm_kib < LIMIT_KIB,
            "1-file inc2 peak RSS must stay < 250 MiB, observed {:.2} MiB",
            vm_hwm_kib as f64 / 1024.0
        );
    }

    drop(store);
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

/// 3. Fallback and v30 read-only compatibility test.
#[test]
fn manifest_corruption_global_surface_fallback_and_v30_compat() {
    // `delta_seam_file_state` is additive and raised no floor. The floor is 47
    // for schema 47's own reasons (see `SCHEMA_READER_FLOORS`).
    assert_eq!(
        devmap_store::schema::MIN_READER_SCHEMA_VERSION,
        47,
        "additive delta_seam_file_state must not move MIN_READER_SCHEMA_VERSION"
    );

    let db = scratch_db("fallback-and-v30");
    let store = Store::open(&db).unwrap();
    let limits = ResolutionLimits::default();
    let manifests = ProjectManifests::default();

    let ext_a = extract_file("src/a.py", "def fa():\n    return 1\n");
    let ext_b = extract_file(
        "src/b.py",
        "from a import fa\n\ndef fb():\n    return fa()\n",
    );
    let exts = vec![ext_a.clone(), ext_b.clone()];
    persist_cold(&store, &db, &exts, &manifests, &limits);
    store.check_delta_state_eligible(&limits).unwrap();

    // (a) Manifest change triggers clean fallback error from load_delta_resolver.
    let mut changed_manifests = ProjectManifests::default();
    changed_manifests.go_modules.push(devmap_extract::GoModule {
        prefix: "example.com/changed".to_string(),
        dir: String::new(),
        replaces: Vec::new(),
    });
    let manifest_err = store
        .load_delta_resolver(&changed_manifests)
        .err()
        .expect("manifest change must fail delta resolver load and trigger fallback");
    assert!(
        manifest_err.contains("manifest"),
        "expected manifest mismatch error, got: {manifest_err}"
    );

    // (b) Corrupted sidecar header magic and token fail closed.
    let sidecar_path = resolver_state_sidecar_path(&db).unwrap();
    let original_magic: Vec<u8> = {
        let conn = rusqlite::Connection::open(&sidecar_path).unwrap();
        let m: Vec<u8> = conn
            .query_row(
                "SELECT magic FROM resolver_meta WHERE singleton = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "UPDATE resolver_meta SET magic = ?1 WHERE singleton = 1",
            rusqlite::params![b"BADMAGIC".as_slice()],
        )
        .unwrap();
        m
    };
    assert!(
        store.check_delta_state_eligible(&limits).is_err(),
        "corrupted sidecar magic must fail eligibility check"
    );
    {
        let conn = rusqlite::Connection::open(&sidecar_path).unwrap();
        conn.execute(
            "UPDATE resolver_meta SET magic = ?1, token = 'wrong-token' WHERE singleton = 1",
            rusqlite::params![original_magic.as_slice()],
        )
        .unwrap();
    }
    assert!(
        store.check_delta_state_eligible(&limits).is_err(),
        "mismatched sidecar token must fail eligibility check"
    );

    // Recover via full cold index_extractions rebuild.
    persist_cold(&store, &db, &exts, &manifests, &limits);
    store.check_delta_state_eligible(&limits).unwrap();

    // (c) Global surface mutation (e.g. adding a new file) triggers fallback on
    //     delta index update cleanly without panicking.
    let ext_c = extract_file("src/c.py", "def fc():\n    return 3\n");
    let mut lazy = store.load_delta_resolver(&manifests).unwrap();
    let outcome = lazy.update_extractions_delta(std::slice::from_ref(&ext_c), &[], &[]);
    assert!(
        matches!(outcome, DeltaIndexOutcome::FallbackRequired(_)),
        "adding a new file must trigger DeltaIndexOutcome::FallbackRequired, got {outcome:?}"
    );
    drop(lazy);

    // (d) read-only consumers remain unaffected.
    let ro = Store::open_read_only(&db).unwrap();
    let gen = ro.latest_generation_id().unwrap();
    assert!(gen.is_some());
    assert!(
        ro.generation_summary_snapshot(gen.unwrap())
            .unwrap()
            .is_some(),
        "a read-only consumer must read the generation summary cleanly"
    );
    drop(ro);

    drop(store);
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}
