use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use devmap_analyze::AnalysisSummary;
use devmap_extract::cache::EXTRACTION_SCHEMA_VERSION;
use devmap_extract::extract_file;
use devmap_extract::model::{AccessMode, EdgeKind, ExtractedReference, ReferenceKind, Span};
use devmap_extract::paths::{stack_delta_path, store_path};
use devmap_query::{
    hydrate_reference_edge, provision_stacked_worktree, publish_base_snapshot, AccessDirection,
    AccessQueryOptions, StackedStore, StoreQueryEngine, UNRECORDED_ACCESS_LABEL,
};
use devmap_resolve::model::{Resolution, ResolutionResult, ResolvedEdge};
use devmap_store::delta::{DeltaEdgeRecord, DeltaStore};
use devmap_store::schema::{CURRENT_SCHEMA_VERSION, MIN_READER_SCHEMA_VERSION};
use devmap_store::{GenerationWriteOpts, Store, StoredEdge};

struct TestDir(PathBuf);

impl TestDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("devmap-{prefix}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn dummy_span(line: usize) -> Span {
    Span {
        start_byte: line * 10,
        end_byte: line * 10 + 5,
    }
}

fn make_ref(
    name: &str,
    enclosing: &str,
    receiver: Option<&str>,
    access_mode: Option<AccessMode>,
    line: usize,
) -> ExtractedReference {
    ExtractedReference {
        name: name.to_string(),
        kind: ReferenceKind::Name,
        span: dummy_span(line),
        enclosing_symbol: Some(enclosing.to_string()),
        assigned_to: None,
        receiver_expr: receiver.map(str::to_string),
        access_mode,
    }
}

fn make_ref_edge(
    source_file: &str,
    target_file: &str,
    source_symbol: &str,
    target_symbol: &str,
) -> ResolvedEdge {
    ResolvedEdge::resolved(
        source_file.to_string(),
        target_file.to_string(),
        source_symbol.to_string(),
        target_symbol.to_string(),
        EdgeKind::References,
        Arc::new(Resolution::SameFile {
            target_symbol: target_symbol.to_string(),
            target_file: target_file.to_string(),
        }),
        None,
    )
}

#[test]
fn schema_constants_remain_unchanged() {
    // Hydration reads access_mode out of extraction payloads, so it moves no
    // store schema; the pins track the numbers this tree carries.
    assert_eq!(CURRENT_SCHEMA_VERSION, 45);
    assert_eq!(MIN_READER_SCHEMA_VERSION, 30);
    assert_eq!(EXTRACTION_SCHEMA_VERSION, "152");
}

#[test]
fn hydrator_aggregates_read_and_write_on_same_field_to_read_write() {
    let mut ext = extract_file("src/worker.rs", "");
    ext.references = vec![
        make_ref(
            "count",
            "src/worker.rs::update",
            Some("state"),
            Some(AccessMode::Read),
            10,
        ),
        make_ref(
            "count",
            "src/worker.rs::update",
            Some("state"),
            Some(AccessMode::Write),
            12,
        ),
    ];

    let edge = StoredEdge {
        source_file: "src/worker.rs".to_string(),
        target_file: "src/state.rs".to_string(),
        source_symbol: "src/worker.rs::update".to_string(),
        target_symbol: "src/state.rs::State.count".to_string(),
        edge_kind: "References".to_string(),
        confidence: 1.0,
        resolution: Some("SameFile".to_string()),
    };

    assert_eq!(
        hydrate_reference_edge(&edge, &ext),
        Some(AccessMode::ReadWrite),
        "a read and a write to the same field in one function must aggregate to ReadWrite"
    );
}

#[test]
fn hydrator_treats_pre_feature_and_ambiguous_matches_as_unrecorded_never_read() {
    let edge = StoredEdge {
        source_file: "src/worker.rs".to_string(),
        target_file: "src/state.rs".to_string(),
        source_symbol: "src/worker.rs::update".to_string(),
        target_symbol: "src/state.rs::State.count".to_string(),
        edge_kind: "References".to_string(),
        confidence: 1.0,
        resolution: Some("SameFile".to_string()),
    };

    // Pre-feature payload: access_mode is None.
    let mut legacy_ext = extract_file("src/worker.rs", "");
    legacy_ext.references = vec![make_ref(
        "count",
        "src/worker.rs::update",
        Some("state"),
        None,
        5,
    )];
    assert_eq!(
        hydrate_reference_edge(&edge, &legacy_ext),
        None,
        "pre-feature payload must hydrate to None (unrecorded), never Read"
    );

    // Ambiguous match: two distinct untyped receivers (`a.count` and `b.count`).
    let mut ambiguous_ext = extract_file("src/worker.rs", "");
    ambiguous_ext.references = vec![
        make_ref(
            "count",
            "src/worker.rs::update",
            Some("a"),
            Some(AccessMode::Read),
            5,
        ),
        make_ref(
            "count",
            "src/worker.rs::update",
            Some("b"),
            Some(AccessMode::Write),
            6,
        ),
    ];
    assert_eq!(
        hydrate_reference_edge(&edge, &ambiguous_ext),
        None,
        "ambiguous multi-receiver match must hydrate to None (unrecorded), never Read"
    );

    // Disambiguated via scoped Type annotations (`a: State`, `b: Other`).
    ambiguous_ext.references.push(ExtractedReference {
        name: "State".to_string(),
        kind: ReferenceKind::Type,
        span: dummy_span(1),
        enclosing_symbol: Some("src/worker.rs::update".to_string()),
        assigned_to: Some("a".to_string()),
        receiver_expr: None,
        access_mode: None,
    });
    ambiguous_ext.references.push(ExtractedReference {
        name: "Other".to_string(),
        kind: ReferenceKind::Type,
        span: dummy_span(2),
        enclosing_symbol: Some("src/worker.rs::update".to_string()),
        assigned_to: Some("b".to_string()),
        receiver_expr: None,
        access_mode: None,
    });
    assert_eq!(
        hydrate_reference_edge(&edge, &ambiguous_ext),
        Some(AccessMode::Read),
        "typed receivers disambiguate `a: State` from `b: Other`"
    );
}

#[test]
fn forward_and_reverse_queries_hydrate_from_store_and_enforce_budget() {
    let dir = TestDir::new("access-store");
    let db_path = dir.path().join("devmap.sqlite");
    let store = Store::open(&db_path).unwrap();

    // Source file 1: function `process` reads `a`, writes `b`, reads+writes `c`,
    // and has an unrecorded access to `d`.
    let mut ext1 = extract_file("src/f1.rs", "");
    ext1.references = vec![
        make_ref(
            "a",
            "src/f1.rs::process",
            Some("s"),
            Some(AccessMode::Read),
            1,
        ),
        make_ref(
            "b",
            "src/f1.rs::process",
            Some("s"),
            Some(AccessMode::Write),
            2,
        ),
        make_ref(
            "c",
            "src/f1.rs::process",
            Some("s"),
            Some(AccessMode::Read),
            3,
        ),
        make_ref(
            "c",
            "src/f1.rs::process",
            Some("s"),
            Some(AccessMode::Write),
            4,
        ),
        make_ref("d", "src/f1.rs::process", Some("s"), None, 5),
    ];

    // Source files 2, 3, 4: also access `State.b` so we can test reverse queries
    // and hydration file budget truncation.
    let mut ext2 = extract_file("src/f2.rs", "");
    ext2.references = vec![make_ref(
        "b",
        "src/f2.rs::reader",
        Some("s"),
        Some(AccessMode::Read),
        1,
    )];

    let mut ext3 = extract_file("src/f3.rs", "");
    ext3.references = vec![make_ref(
        "b",
        "src/f3.rs::mutator",
        Some("s"),
        Some(AccessMode::ReadWrite),
        1,
    )];

    let mut ext4 = extract_file("src/f4.rs", "");
    ext4.references = vec![make_ref(
        "b",
        "src/f4.rs::writer2",
        Some("s"),
        Some(AccessMode::Write),
        1,
    )];

    let resolution = ResolutionResult {
        edges: vec![
            make_ref_edge(
                "src/f1.rs",
                "src/state.rs",
                "src/f1.rs::process",
                "src/state.rs::State.a",
            ),
            make_ref_edge(
                "src/f1.rs",
                "src/state.rs",
                "src/f1.rs::process",
                "src/state.rs::State.b",
            ),
            make_ref_edge(
                "src/f1.rs",
                "src/state.rs",
                "src/f1.rs::process",
                "src/state.rs::State.c",
            ),
            make_ref_edge(
                "src/f1.rs",
                "src/state.rs",
                "src/f1.rs::process",
                "src/state.rs::State.d",
            ),
            make_ref_edge(
                "src/f2.rs",
                "src/state.rs",
                "src/f2.rs::reader",
                "src/state.rs::State.b",
            ),
            make_ref_edge(
                "src/f3.rs",
                "src/state.rs",
                "src/f3.rs::mutator",
                "src/state.rs::State.b",
            ),
            make_ref_edge(
                "src/f4.rs",
                "src/state.rs",
                "src/f4.rs::writer2",
                "src/state.rs::State.b",
            ),
        ],
        unresolved: Vec::new(),
        receiver_types: Default::default(),
        reexport_chains: Default::default(),
    };

    let analysis = AnalysisSummary {
        total_files: 4,
        total_edges: resolution.edges.len(),
        ..Default::default()
    };
    store
        .save_generation(&[ext1, ext2, ext3, ext4], &resolution, &analysis)
        .unwrap();

    let engine = StoreQueryEngine::new(&store);

    // 1. Forward query: `src/f1.rs::process`
    let fwd = engine
        .symbol_accesses("src/f1.rs::process", AccessQueryOptions::default())
        .unwrap();
    assert_eq!(fwd.direction, AccessDirection::Forward);
    assert_eq!(fwd.hydrated_files, 1, "source file loaded once");
    assert!(!fwd.truncated);
    assert_eq!(fwd.truncated_files, 0);
    assert_eq!(fwd.unrecorded_sites, 1);
    assert_eq!(fwd.edges.len(), 4);

    let mode_of = |target: &str| {
        fwd.edges
            .iter()
            .find(|e| e.target_symbol == target)
            .map(|e| (e.access_mode, e.access_label.as_str()))
    };
    assert_eq!(
        mode_of("src/state.rs::State.a"),
        Some((Some(AccessMode::Read), "read"))
    );
    assert_eq!(
        mode_of("src/state.rs::State.b"),
        Some((Some(AccessMode::Write), "write"))
    );
    assert_eq!(
        mode_of("src/state.rs::State.c"),
        Some((Some(AccessMode::ReadWrite), "read_write"))
    );
    assert_eq!(
        mode_of("src/state.rs::State.d"),
        Some((None, UNRECORDED_ACCESS_LABEL))
    );

    // 2. Reverse query (unbounded): all accessors of `src/state.rs::State.b`
    let rev_all = engine
        .field_accessors("src/state.rs::State.b", AccessQueryOptions::default())
        .unwrap();
    assert_eq!(rev_all.direction, AccessDirection::Reverse);
    assert_eq!(rev_all.hydrated_files, 4);
    assert!(!rev_all.truncated);
    assert_eq!(rev_all.truncated_files, 0);
    assert_eq!(rev_all.unrecorded_sites, 0);
    assert_eq!(rev_all.edges.len(), 4);

    // 3. Reverse query hitting hydration file budget (`max_hydrated_files = 2`):
    //    unhydrated files must be counted in `truncated_files` and emitted as
    //    `unrecorded` rather than silently omitted.
    let rev_capped = engine
        .field_accessors(
            "src/state.rs::State.b",
            AccessQueryOptions {
                max_hydrated_files: 2,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(rev_capped.hydrated_files, 2);
    assert_eq!(rev_capped.truncated_files, 2);
    assert!(rev_capped.truncated);
    assert_eq!(rev_capped.unrecorded_sites, 2);
    assert_eq!(
        rev_capped.edges.len(),
        4,
        "truncated sites must still be returned as unrecorded, not silently dropped"
    );
    assert_eq!(rev_capped.edges[0].access_mode, Some(AccessMode::Write));
    assert_eq!(rev_capped.edges[1].access_mode, Some(AccessMode::Read));
    assert_eq!(rev_capped.edges[2].access_mode, None);
    assert_eq!(rev_capped.edges[2].access_label, UNRECORDED_ACCESS_LABEL);
    assert_eq!(rev_capped.edges[3].access_mode, None);
    assert_eq!(rev_capped.edges[3].access_label, UNRECORDED_ACCESS_LABEL);
}

fn git(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[test]
fn stacked_store_hydrates_dirty_files_from_delta_and_clean_files_from_base() {
    let tmp = TestDir::new("access-stacked");
    let donor_root = tmp.path().join("donor");
    let lane_root = tmp.path().join("lane");
    fs::create_dir_all(&donor_root).unwrap();

    git(&donor_root, &["init", "-q"]);
    git(&donor_root, &["config", "user.email", "test@example.com"]);
    git(&donor_root, &["config", "user.name", "Test"]);

    fs::create_dir_all(donor_root.join("src")).unwrap();
    fs::write(donor_root.join("src/clean.rs"), "pub fn inspect() {}\n").unwrap();
    fs::write(donor_root.join("src/dirty.rs"), "pub fn mutate() {}\n").unwrap();
    git(&donor_root, &["add", "-A"]);
    git(&donor_root, &["commit", "-q", "-m", "init"]);
    let head_sha = git(&donor_root, &["rev-parse", "HEAD"]);

    // Build donor base store: in base.sqlite, BOTH `src/clean.rs` and
    // `src/dirty.rs` only READ `src/state.rs::State.count`.
    let base_clean = {
        let mut ext = extract_file("src/clean.rs", "pub fn inspect() {}\n");
        ext.references = vec![make_ref(
            "count",
            "src/clean.rs::inspect",
            Some("state"),
            Some(AccessMode::Read),
            1,
        )];
        ext
    };
    let base_dirty = {
        let mut ext = extract_file("src/dirty.rs", "pub fn mutate() {}\n");
        ext.references = vec![make_ref(
            "count",
            "src/dirty.rs::mutate",
            Some("state"),
            Some(AccessMode::Read),
            1,
        )];
        ext
    };
    let base_res = ResolutionResult {
        edges: vec![
            make_ref_edge(
                "src/clean.rs",
                "src/state.rs",
                "src/clean.rs::inspect",
                "src/state.rs::State.count",
            ),
            make_ref_edge(
                "src/dirty.rs",
                "src/state.rs",
                "src/dirty.rs::mutate",
                "src/state.rs::State.count",
            ),
        ],
        unresolved: Vec::new(),
        receiver_types: Default::default(),
        reexport_chains: Default::default(),
    };

    let donor_db = store_path(&donor_root);
    fs::create_dir_all(donor_db.parent().unwrap()).unwrap();
    let donor_store = Store::open(&donor_db).unwrap();
    let base_analysis = AnalysisSummary {
        total_files: 2,
        total_edges: base_res.edges.len(),
        ..Default::default()
    };
    let opts = GenerationWriteOpts {
        repo_root: Some(
            donor_root
                .canonicalize()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        ),
        ..Default::default()
    };
    donor_store
        .save_generation_with_metadata(
            &[base_clean, base_dirty],
            &base_res,
            &base_analysis,
            opts,
            &head_sha,
        )
        .unwrap();

    // Publish base snapshot and provision stacked worktree lane.
    let (_base_dir, _manifest) = publish_base_snapshot(&donor_root).unwrap();
    git(
        &donor_root,
        &[
            "worktree",
            "add",
            "-q",
            lane_root.to_str().unwrap(),
            &head_sha,
        ],
    );
    provision_stacked_worktree(&donor_root, &lane_root).unwrap();

    // Write a dirty delta for `src/dirty.rs` in `delta.sqlite` where `mutate`
    // now WRITES `State.count` (overriding base.sqlite's Read).
    let mut delta_ext = extract_file("src/dirty.rs", "pub fn mutate() { /* edited */ }\n");
    delta_ext.references = vec![make_ref(
        "count",
        "src/dirty.rs::mutate",
        Some("state"),
        Some(AccessMode::Write),
        1,
    )];
    let delta_edge = DeltaEdgeRecord {
        path: "src/dirty.rs".to_string(),
        source_symbol: "src/dirty.rs::mutate".to_string(),
        target_symbol: "src/state.rs::State.count".to_string(),
        edge_kind: "References".to_string(),
        confidence: 100,
    };
    let delta = DeltaStore::open(stack_delta_path(&lane_root)).unwrap();
    delta
        .upsert_extracted_file(
            "src/dirty.rs",
            "dirty-hash-1",
            &delta_ext,
            &[delta_edge],
            1234,
        )
        .unwrap();
    drop(delta);

    let stacked = StackedStore::open(&lane_root).unwrap();
    let engine = StoreQueryEngine::new(stacked.base_store()).with_stacked(Some(&stacked));

    // Forward query on dirty file must read delta_files.extraction_json -> Write.
    let dirty_fwd = engine
        .symbol_accesses("src/dirty.rs::mutate", AccessQueryOptions::default())
        .unwrap();
    assert_eq!(dirty_fwd.edges.len(), 1);
    assert_eq!(dirty_fwd.edges[0].access_mode, Some(AccessMode::Write));
    assert_eq!(dirty_fwd.edges[0].access_label, "write");

    // Forward query on clean file must read base.sqlite file_payloads -> Read.
    let clean_fwd = engine
        .symbol_accesses("src/clean.rs::inspect", AccessQueryOptions::default())
        .unwrap();
    assert_eq!(clean_fwd.edges.len(), 1);
    assert_eq!(clean_fwd.edges[0].access_mode, Some(AccessMode::Read));
    assert_eq!(clean_fwd.edges[0].access_label, "read");

    // Reverse query on `State.count` combines base + delta with proper precedence.
    let rev = engine
        .field_accessors("src/state.rs::State.count", AccessQueryOptions::default())
        .unwrap();
    assert_eq!(rev.edges.len(), 2);
    assert_eq!(rev.hydrated_files, 2);
    assert!(!rev.truncated);
    assert_eq!(rev.unrecorded_sites, 0);

    let by_src = |sym: &str| {
        rev.edges
            .iter()
            .find(|e| e.source_symbol == sym)
            .map(|e| e.access_mode)
    };
    assert_eq!(
        by_src("src/clean.rs::inspect"),
        Some(Some(AccessMode::Read))
    );
    assert_eq!(
        by_src("src/dirty.rs::mutate"),
        Some(Some(AccessMode::Write))
    );
}

#[test]
fn graph_queries_hydrate_read_write_read_write_and_skip_when_unfiltered() {
    use devmap_query::Request;
    use devmap_resolve::model::AccessMode as ResolvedAccessMode;

    let store = Store::open_in_memory().unwrap();

    // `src/worker.rs::process` reads `State.a`, writes `State.b`, reads+writes `State.c`,
    // has an unrecorded ref to `State.d`, and calls `src/helper.rs::assist`.
    let mut worker_ext = extract_file("src/worker.rs", "");
    worker_ext.references = vec![
        make_ref(
            "a",
            "src/worker.rs::process",
            Some("s"),
            Some(AccessMode::Read),
            1,
        ),
        make_ref(
            "b",
            "src/worker.rs::process",
            Some("s"),
            Some(AccessMode::Write),
            2,
        ),
        make_ref(
            "c",
            "src/worker.rs::process",
            Some("s"),
            Some(AccessMode::Read),
            3,
        ),
        make_ref(
            "c",
            "src/worker.rs::process",
            Some("s"),
            Some(AccessMode::Write),
            4,
        ),
        make_ref("d", "src/worker.rs::process", Some("s"), None, 5),
    ];

    // `src/reader.rs::inspect` reads `State.b`.
    let mut reader_ext = extract_file("src/reader.rs", "");
    reader_ext.references = vec![make_ref(
        "b",
        "src/reader.rs::inspect",
        Some("s"),
        Some(AccessMode::Read),
        1,
    )];

    // `src/mutator.rs::bump` read-writes `State.b`.
    let mut mutator_ext = extract_file("src/mutator.rs", "");
    mutator_ext.references = vec![make_ref(
        "b",
        "src/mutator.rs::bump",
        Some("s"),
        Some(AccessMode::ReadWrite),
        1,
    )];

    // `src/legacy.rs::old_touch` has a pre-feature reference to `State.b` (access_mode = None).
    let mut legacy_ext = extract_file("src/legacy.rs", "");
    legacy_ext.references = vec![make_ref(
        "b",
        "src/legacy.rs::old_touch",
        Some("s"),
        None,
        1,
    )];

    let call_edge = ResolvedEdge::resolved(
        "src/worker.rs".to_string(),
        "src/helper.rs".to_string(),
        "src/worker.rs::process".to_string(),
        "src/helper.rs::assist".to_string(),
        EdgeKind::Calls,
        Arc::new(Resolution::SameFile {
            target_symbol: "src/helper.rs::assist".to_string(),
            target_file: "src/helper.rs".to_string(),
        }),
        None,
    );

    let resolution = ResolutionResult {
        edges: vec![
            make_ref_edge(
                "src/worker.rs",
                "src/state.rs",
                "src/worker.rs::process",
                "src/state.rs::State.a",
            ),
            make_ref_edge(
                "src/worker.rs",
                "src/state.rs",
                "src/worker.rs::process",
                "src/state.rs::State.b",
            ),
            make_ref_edge(
                "src/worker.rs",
                "src/state.rs",
                "src/worker.rs::process",
                "src/state.rs::State.c",
            ),
            make_ref_edge(
                "src/worker.rs",
                "src/state.rs",
                "src/worker.rs::process",
                "src/state.rs::State.d",
            ),
            call_edge,
            make_ref_edge(
                "src/reader.rs",
                "src/state.rs",
                "src/reader.rs::inspect",
                "src/state.rs::State.b",
            ),
            make_ref_edge(
                "src/mutator.rs",
                "src/state.rs",
                "src/mutator.rs::bump",
                "src/state.rs::State.b",
            ),
            make_ref_edge(
                "src/legacy.rs",
                "src/state.rs",
                "src/legacy.rs::old_touch",
                "src/state.rs::State.b",
            ),
        ],
        unresolved: Vec::new(),
        receiver_types: Default::default(),
        reexport_chains: Default::default(),
    };
    let analysis = AnalysisSummary {
        total_files: 4,
        total_edges: resolution.edges.len(),
        ..Default::default()
    };
    store
        .save_generation(
            &[worker_ext, reader_ext, mutator_ext, legacy_ext],
            &resolution,
            &analysis,
        )
        .unwrap();

    let engine = StoreQueryEngine::new(&store);
    let calls_before_unfiltered = store.latest_extraction_for_path_calls();

    // 1. Omitting access_modes performs ZERO extraction decodes and emits no access_accounting/access_mode.
    let plain_file_deps = engine
        .dependencies_at_rung(
            Request {
                query: "src/worker.rs".to_string(),
                token_budget: 4_000,
                min_confidence: 0.0,
                max_depth: 1,
            },
            None,
            None,
        )
        .unwrap();
    let plain_sym_deps = engine
        .dependencies_at_rung(
            Request {
                query: "src/worker.rs::process".to_string(),
                token_budget: 4_000,
                min_confidence: 0.0,
                max_depth: 1,
            },
            None,
            None,
        )
        .unwrap();
    let plain_impact = engine
        .impact_at_rung(
            Request {
                query: "src/state.rs::State.b".to_string(),
                token_budget: 4_000,
                min_confidence: 0.0,
                max_depth: 1,
            },
            None,
            None,
        )
        .unwrap();
    let plain_neighbors = engine
        .neighbors_at_rung(
            &["src/state.rs::State.b".to_string()],
            4_000,
            0.0,
            1,
            None,
            None,
        )
        .unwrap();
    assert_eq!(
        store.latest_extraction_for_path_calls(),
        calls_before_unfiltered,
        "unfiltered queries must perform zero extraction payload decodes"
    );
    for val in [
        serde_json::to_value(&plain_file_deps).unwrap(),
        serde_json::to_value(&plain_sym_deps).unwrap(),
        serde_json::to_value(&plain_impact).unwrap(),
        serde_json::to_value(&plain_neighbors[0].callers).unwrap(),
    ] {
        assert!(val.get("access_accounting").is_none());
        for item in val["items"].as_array().unwrap() {
            assert!(item.get("access_mode").is_none());
        }
    }

    // 2. File-level dependencies_at_rung hydrates read, write, read_write, and keeps unrecorded separate.
    let file_writes = engine
        .dependencies_at_rung(
            Request {
                query: "src/worker.rs".to_string(),
                token_budget: 4_000,
                min_confidence: 0.0,
                max_depth: 1,
            },
            None,
            Some(&[ResolvedAccessMode::Write, ResolvedAccessMode::ReadWrite]),
        )
        .unwrap();
    assert_eq!(file_writes.items.len(), 2);
    assert!(file_writes.items.iter().any(|e| {
        e.target_symbol == "src/state.rs::State.b"
            && e.access_mode == Some(ResolvedAccessMode::Write)
    }));
    assert!(file_writes.items.iter().any(|e| {
        e.target_symbol == "src/state.rs::State.c"
            && e.access_mode == Some(ResolvedAccessMode::ReadWrite)
    }));
    let file_acc = file_writes.access_accounting.as_ref().unwrap();
    assert_eq!(file_acc.read, 1);
    assert_eq!(file_acc.write, 1);
    assert_eq!(file_acc.read_write, 1);
    assert_eq!(file_acc.unrecorded, 1);
    assert_eq!(file_acc.filtered_out, 3); // read + unrecorded + Calls
    assert!(file_writes
        .walk_incomplete
        .as_deref()
        .is_some_and(|w| w.contains("unrecorded")));

    // 3. symbol_dependencies hydrates read, write, read_write, and keeps unrecorded out of read filter.
    let sym_reads = engine
        .dependencies_at_rung(
            Request {
                query: "src/worker.rs::process".to_string(),
                token_budget: 4_000,
                min_confidence: 0.0,
                max_depth: 1,
            },
            None,
            Some(&[ResolvedAccessMode::Read]),
        )
        .unwrap();
    assert_eq!(sym_reads.items.len(), 1);
    assert_eq!(sym_reads.items[0].target_symbol, "src/state.rs::State.a");
    assert_eq!(
        sym_reads.items[0].access_mode,
        Some(ResolvedAccessMode::Read)
    );
    let sym_acc = sym_reads.access_accounting.as_ref().unwrap();
    assert_eq!(sym_acc.read, 1);
    assert_eq!(sym_acc.write, 1);
    assert_eq!(sym_acc.read_write, 1);
    assert_eq!(sym_acc.unrecorded, 1);
    assert!(sym_reads
        .walk_incomplete
        .as_deref()
        .is_some_and(|w| w.contains("unrecorded")));

    // 4. impact_at_rung hydrates inbound read, write, read_write, and keeps legacy payload unrecorded.
    let impact_writes = engine
        .impact_at_rung(
            Request {
                query: "src/state.rs::State.b".to_string(),
                token_budget: 4_000,
                min_confidence: 0.0,
                max_depth: 1,
            },
            None,
            Some(&[ResolvedAccessMode::Write, ResolvedAccessMode::ReadWrite]),
        )
        .unwrap();
    assert_eq!(impact_writes.items.len(), 2);
    assert!(impact_writes.items.iter().any(|e| {
        e.source_symbol == "src/worker.rs::process"
            && e.access_mode == Some(ResolvedAccessMode::Write)
    }));
    assert!(impact_writes.items.iter().any(|e| {
        e.source_symbol == "src/mutator.rs::bump"
            && e.access_mode == Some(ResolvedAccessMode::ReadWrite)
    }));
    let impact_acc = impact_writes.access_accounting.as_ref().unwrap();
    assert_eq!(impact_acc.read, 1);
    assert_eq!(impact_acc.write, 1);
    assert_eq!(impact_acc.read_write, 1);
    assert_eq!(impact_acc.unrecorded, 1);
    assert!(!impact_acc.truncated);
    assert!(impact_writes
        .walk_incomplete
        .as_deref()
        .is_some_and(|w| w.contains("unrecorded")));

    // 5. neighbors_at_rung hydrates both callers and callees.
    let neighbors = engine
        .neighbors_at_rung(
            &["src/worker.rs::process".to_string()],
            4_000,
            0.0,
            1,
            None,
            Some(&[ResolvedAccessMode::ReadWrite]),
        )
        .unwrap();
    assert_eq!(neighbors.len(), 1);
    assert_eq!(neighbors[0].callees.items.len(), 1);
    assert_eq!(
        neighbors[0].callees.items[0].target_symbol,
        "src/state.rs::State.c"
    );
    assert_eq!(
        neighbors[0].callees.items[0].access_mode,
        Some(ResolvedAccessMode::ReadWrite)
    );
    let callee_acc = neighbors[0].callees.access_accounting.as_ref().unwrap();
    assert_eq!(callee_acc.read, 1);
    assert_eq!(callee_acc.write, 1);
    assert_eq!(callee_acc.read_write, 1);
    assert_eq!(callee_acc.unrecorded, 1);
}

#[test]
fn graph_queries_exceeding_hydration_file_budget_mark_truncated_and_unrecorded() {
    use devmap_query::{Cancel, Request, DEFAULT_HYDRATION_FILE_BUDGET};
    use devmap_resolve::model::AccessMode as ResolvedAccessMode;

    let total_files = DEFAULT_HYDRATION_FILE_BUDGET + 2;
    let store = Store::open_in_memory().unwrap();
    let mut extractions = Vec::with_capacity(total_files);
    let mut edges = Vec::with_capacity(total_files);

    for i in 0..total_files {
        let path = format!("src/f_{i:03}.rs");
        let sym = format!("{path}::writer_{i:03}");
        let mut ext = extract_file(&path, "");
        ext.references = vec![make_ref(
            "count",
            &sym,
            Some("s"),
            Some(AccessMode::Write),
            1,
        )];
        extractions.push(ext);
        edges.push(make_ref_edge(
            &path,
            "src/state.rs",
            &sym,
            "src/state.rs::State.count",
        ));
    }

    let resolution = ResolutionResult {
        edges,
        unresolved: Vec::new(),
        receiver_types: Default::default(),
        reexport_chains: Default::default(),
    };
    let analysis = AnalysisSummary {
        total_files,
        total_edges: total_files,
        ..Default::default()
    };
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();

    let engine = StoreQueryEngine::new(&store);
    let calls_before = store.latest_extraction_for_path_calls();
    let resp = engine
        .impact_at_rung(
            Request {
                query: "src/state.rs::State.count".to_string(),
                token_budget: 20_000,
                min_confidence: 0.0,
                max_depth: 1,
            },
            None,
            Some(&[ResolvedAccessMode::Write]),
        )
        .unwrap();
    let decodes = store.latest_extraction_for_path_calls() - calls_before;
    assert_eq!(
        decodes as usize, DEFAULT_HYDRATION_FILE_BUDGET,
        "hydration must stop loading payloads after DEFAULT_HYDRATION_FILE_BUDGET files"
    );
    let acc = resp.access_accounting.as_ref().unwrap();
    assert!(
        acc.truncated,
        "exceeding hydration budget must set truncated"
    );
    assert_eq!(acc.write, DEFAULT_HYDRATION_FILE_BUDGET);
    assert_eq!(acc.unrecorded, 2);
    assert_eq!(resp.items.len(), DEFAULT_HYDRATION_FILE_BUDGET);
    assert!(
        resp.walk_incomplete
            .as_deref()
            .is_some_and(|w| w.contains("hydration budget") && w.contains("unrecorded")),
        "walk_incomplete must mention both budget truncation and unrecorded sites: {:?}",
        resp.walk_incomplete
    );

    // Cancellation is respected during hydration.
    let cancel = Cancel::new();
    cancel.cancel();
    let cancelled_engine = StoreQueryEngine::new(&store).with_cancel(cancel);
    let err = cancelled_engine
        .impact_at_rung(
            Request {
                query: "src/state.rs::State.count".to_string(),
                token_budget: 20_000,
                min_confidence: 0.0,
                max_depth: 1,
            },
            None,
            Some(&[ResolvedAccessMode::Write]),
        )
        .expect_err("tripped cancel token must abort query");
    assert!(
        err.downcast_ref::<devmap_query::QueryCancelled>().is_some(),
        "expected QueryCancelled, got: {err:?}"
    );
}

/// A write through the class name beside a read through an instance is a read
/// and a write of one field. Reporting only the half whose receiver spells the
/// owner would hide the other from the filter that asked for it.
#[test]
fn a_class_access_beside_an_instance_access_is_combined_or_unrecorded() {
    let edge = StoredEdge {
        source_file: "src/worker.py".to_string(),
        target_file: "src/counter.py".to_string(),
        source_symbol: "src/worker.py::f".to_string(),
        target_symbol: "src/counter.py::Counter.count".to_string(),
        edge_kind: "References".to_string(),
        confidence: 1.0,
        resolution: Some("SameFile".to_string()),
    };
    let annotation = |variable: &str, type_name: &str| ExtractedReference {
        name: type_name.to_string(),
        kind: ReferenceKind::Type,
        span: dummy_span(3),
        enclosing_symbol: Some("src/worker.py::f".to_string()),
        assigned_to: Some(variable.to_string()),
        receiver_expr: None,
        access_mode: None,
    };
    let mut ext = extract_file("src/worker.py", "");
    ext.references = vec![
        make_ref(
            "count",
            "src/worker.py::f",
            Some("Counter"),
            Some(AccessMode::Write),
            4,
        ),
        make_ref(
            "count",
            "src/worker.py::f",
            Some("c"),
            Some(AccessMode::Read),
            5,
        ),
    ];
    assert_eq!(
        hydrate_reference_edge(&edge, &ext),
        None,
        "`c` could be a Counter, so `write` alone is not the whole answer"
    );

    ext.references.push(annotation("c", "Counter"));
    assert_eq!(
        hydrate_reference_edge(&edge, &ext),
        Some(AccessMode::ReadWrite)
    );

    ext.references.pop();
    ext.references.push(annotation("c", "Other"));
    assert_eq!(
        hydrate_reference_edge(&edge, &ext),
        Some(AccessMode::Write),
        "a receiver of a different known type is not an access to Counter"
    );
}

/// A walk that names more files than the budget holds spends it on the nearest
/// ones: the direct writers are what an `access_modes` impact is asked for.
#[test]
fn a_spent_hydration_budget_goes_to_the_nearest_files_first() {
    use devmap_query::{Request, DEFAULT_HYDRATION_FILE_BUDGET};
    use devmap_resolve::model::AccessMode as ResolvedAccessMode;

    let near = "src/z_near.rs";
    let touch = "src/z_near.rs::touch";
    let count = "src/state.rs::State.count";
    let mut extractions = Vec::new();
    let mut edges = Vec::new();
    for i in 0..DEFAULT_HYDRATION_FILE_BUDGET + 2 {
        let path = format!("src/a_far_{i:03}.rs");
        let symbol = format!("{path}::f");
        let mut ext = extract_file(&path, "");
        ext.references = vec![make_ref("touch", &symbol, None, Some(AccessMode::Read), 1)];
        extractions.push(ext);
        edges.push(make_ref_edge(&path, near, &symbol, touch));
    }
    let mut ext = extract_file(near, "");
    ext.references = vec![make_ref(
        "count",
        touch,
        Some("s"),
        Some(AccessMode::Write),
        1,
    )];
    extractions.push(ext);
    edges.push(make_ref_edge(near, "src/state.rs", touch, count));

    let resolution = ResolutionResult {
        edges,
        unresolved: Vec::new(),
        receiver_types: Default::default(),
        reexport_chains: Default::default(),
    };
    let analysis = AnalysisSummary {
        total_files: extractions.len(),
        total_edges: resolution.edges.len(),
        ..Default::default()
    };
    let store = Store::open_in_memory().unwrap();
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();
    let response = StoreQueryEngine::new(&store)
        .impact_at_rung(
            Request {
                query: count.to_string(),
                token_budget: 20_000,
                min_confidence: 0.0,
                max_depth: 2,
            },
            None,
            Some(&[ResolvedAccessMode::Write]),
        )
        .unwrap();
    assert!(response.access_accounting.as_ref().unwrap().truncated);
    assert_eq!(response.items.len(), 1, "{:?}", response.access_accounting);
    assert_eq!(response.items[0].source_symbol, touch);
}

/// The graph queries on a worktree lane read a dirty file's modes from the
/// lane's own extraction, not from the base snapshot it was edited away from.
#[test]
fn stacked_graph_queries_filter_a_dirty_file_by_its_edited_access() {
    use devmap_query::Request;
    use devmap_resolve::model::AccessMode as ResolvedAccessMode;

    let tmp = TestDir::new("access-stacked-graph");
    let donor_root = tmp.path().join("donor");
    let lane_root = tmp.path().join("lane");
    let state = "class State:\n    count = 0\n";
    let reads = "from state import State\n\ndef touch():\n    return State.count\n";
    let writes = "from state import State\n\ndef touch():\n    State.count = 1\n";
    let sources = [
        ("state.py", state),
        ("clean.py", reads),
        ("dirty.py", reads),
    ];
    fs::create_dir_all(&donor_root).unwrap();
    git(&donor_root, &["init", "-q"]);
    git(&donor_root, &["config", "user.email", "test@example.com"]);
    git(&donor_root, &["config", "user.name", "Test"]);
    for (path, source) in sources {
        fs::write(donor_root.join(path), source).unwrap();
    }
    git(&donor_root, &["add", "-A"]);
    git(&donor_root, &["commit", "-q", "-m", "init"]);
    let head_sha = git(&donor_root, &["rev-parse", "HEAD"]);

    let extractions: Vec<_> = sources
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let donor_db = store_path(&donor_root);
    fs::create_dir_all(donor_db.parent().unwrap()).unwrap();
    let opts = GenerationWriteOpts {
        repo_root: Some(
            donor_root
                .canonicalize()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        ),
        ..Default::default()
    };
    Store::open(&donor_db)
        .unwrap()
        .save_generation_with_metadata(&extractions, &resolution, &analysis, opts, &head_sha)
        .unwrap();
    publish_base_snapshot(&donor_root).unwrap();
    git(
        &donor_root,
        &[
            "worktree",
            "add",
            "-q",
            lane_root.to_str().unwrap(),
            &head_sha,
        ],
    );
    provision_stacked_worktree(&donor_root, &lane_root).unwrap();

    fs::write(lane_root.join("dirty.py"), writes).unwrap();
    DeltaStore::open(stack_delta_path(&lane_root))
        .unwrap()
        .upsert_extracted_file(
            "dirty.py",
            "dirty-hash",
            &extract_file("dirty.py", writes),
            &[],
            1234,
        )
        .unwrap();

    let stacked = StackedStore::open(&lane_root).unwrap();
    let engine = StoreQueryEngine::new(stacked.base_store()).with_stacked(Some(&stacked));
    let accessors = |mode: ResolvedAccessMode| -> Vec<String> {
        engine
            .impact_at_rung(
                Request {
                    query: "state.py::State.count".to_string(),
                    token_budget: 4_000,
                    min_confidence: 0.0,
                    max_depth: 1,
                },
                None,
                Some(&[mode]),
            )
            .unwrap()
            .items
            .into_iter()
            .map(|edge| edge.source_symbol)
            .collect()
    };
    assert_eq!(accessors(ResolvedAccessMode::Write), ["dirty.py::touch"]);
    assert_eq!(accessors(ResolvedAccessMode::Read), ["clean.py::touch"]);
}

/// Enough readers to spend the walk's budget must not hide the one writer, and
/// putting it back must move it between the counts rather than count it twice.
#[test]
fn a_writer_hidden_by_the_token_budget_is_listed_and_counted_once() {
    use devmap_query::access_report::{
        build_access_report_hydrated, build_writers_report_hydrated,
    };
    use devmap_query::Request;

    const READERS: usize = 6;
    let store = Store::open_in_memory().unwrap();
    let mut extractions = Vec::new();
    let mut edges = Vec::new();
    // Every reader sorts ahead of the writer, so a two-edge budget holds readers.
    let mut accessor = |path: &str, name: &str, target: &str, mode: Option<AccessMode>| {
        let symbol = format!("{path}::{name}");
        let mut ext = extract_file(path, "");
        ext.references = vec![make_ref("count", &symbol, Some("s"), mode, 1)];
        extractions.push(ext);
        edges.push(make_ref_edge(
            path,
            target.split("::").next().unwrap(),
            &symbol,
            target,
        ));
    };
    for i in 0..READERS {
        let path = format!("src/a_{i}.rs");
        accessor(
            &path,
            "peek",
            "src/state.rs::State.count",
            Some(AccessMode::Read),
        );
    }
    accessor("src/y.rs", "legacy", "src/state.rs::State.count", None);
    accessor(
        "src/z.rs",
        "bump",
        "src/state.rs::State.count",
        Some(AccessMode::Write),
    );
    // The same spelling on another type: its writer writes nothing here.
    accessor(
        "src/other_writer.rs",
        "bump_other",
        "src/other.rs::State.count",
        Some(AccessMode::Write),
    );
    let total_edges = edges.len();
    store
        .save_generation(
            &extractions,
            &ResolutionResult {
                edges,
                unresolved: Vec::new(),
                receiver_types: Default::default(),
                reexport_chains: Default::default(),
            },
            &AnalysisSummary {
                total_files: extractions.len(),
                total_edges,
                ..Default::default()
            },
        )
        .unwrap();

    let engine = StoreQueryEngine::new(&store);
    let target = "src/state.rs::State.count";
    let request = |token_budget| Request {
        query: target.to_string(),
        token_budget,
        min_confidence: 0.0,
        max_depth: 2,
    };
    let load = |path: &str| engine.latest_extraction_for_path(path);
    let budgeted = engine.impact(request(50)).unwrap();
    assert_eq!((budgeted.shown, budgeted.hidden), (2, 6), "{budgeted:?}");
    assert!(
        budgeted
            .items
            .iter()
            .all(|e| e.source_symbol != "src/z.rs::bump"),
        "the fixture must hide the writer: {budgeted:?}"
    );

    let resp = engine.impact_with_direct_accesses(request(50)).unwrap();
    assert_eq!(resp.total, budgeted.total);
    // The access nothing records stays hidden: it was not classified.
    assert_eq!((resp.shown, resp.hidden), (7, 1), "{resp:?}");
    assert_eq!(resp.items.len(), 7);
    assert!(resp.truncated);
    assert_eq!(resp.honesty.omitted_by_depth.get(&1), Some(&1), "{resp:?}");

    let writers = build_writers_report_hydrated(&resp, None, target, 50, load).unwrap();
    let named: Vec<_> = writers.writers.iter().map(|w| w.symbol.as_str()).collect();
    assert_eq!(named, ["src/z.rs::bump"]);
    assert_eq!((writers.writer_count, writers.total), (1, 1));
    assert!(
        writers
            .walk_incomplete
            .as_deref()
            .is_some_and(|why| why.contains("(1 hidden edge(s) were not inspected for writes)")),
        "{:?}",
        writers.walk_incomplete
    );

    let access = build_access_report_hydrated(&resp, None, target, 50, load).unwrap();
    assert_eq!((access.read_count, access.write_count), (READERS, 1));
    assert_eq!((access.shown, access.hidden, access.total), (7, 1, 8));

    // A walk the budget held is answered as `impact` answers it.
    let whole = engine.impact(request(2_000)).unwrap();
    let same = engine.impact_with_direct_accesses(request(2_000)).unwrap();
    assert_eq!(
        serde_json::to_value(&whole.items).unwrap(),
        serde_json::to_value(&same.items).unwrap()
    );
    assert_eq!(whole.hidden, 0);
}

/// Every hidden edge put back leaves nothing uninspected, and says so.
#[test]
fn a_walk_whose_hidden_edges_were_all_direct_accesses_ends_complete() {
    use devmap_query::Request;

    let store = Store::open_in_memory().unwrap();
    let mut extractions = Vec::new();
    let mut edges = Vec::new();
    for i in 0..4 {
        let path = format!("src/a_{i}.rs");
        let symbol = format!("{path}::bump");
        let mut ext = extract_file(&path, "");
        ext.references = vec![make_ref(
            "count",
            &symbol,
            Some("s"),
            Some(AccessMode::Write),
            1,
        )];
        extractions.push(ext);
        edges.push(make_ref_edge(
            &path,
            "src/state.rs",
            &symbol,
            "src/state.rs::State.count",
        ));
    }
    store
        .save_generation(
            &extractions,
            &ResolutionResult {
                edges,
                unresolved: Vec::new(),
                receiver_types: Default::default(),
                reexport_chains: Default::default(),
            },
            &AnalysisSummary {
                total_files: 4,
                total_edges: 4,
                ..Default::default()
            },
        )
        .unwrap();
    let resp = StoreQueryEngine::new(&store)
        .impact_with_direct_accesses(Request {
            query: "src/state.rs::State.count".to_string(),
            token_budget: 25,
            min_confidence: 0.0,
            max_depth: 1,
        })
        .unwrap();
    assert_eq!((resp.shown, resp.hidden, resp.total), (4, 0, 4), "{resp:?}");
    assert!(!resp.truncated, "{resp:?}");
    assert!(resp.honesty.omitted_by_depth.is_empty(), "{resp:?}");
}
