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
    // Store schema v40 persists edge_rows.access_mode while preserving the
    // v30 reader floor and extraction payload format.
    assert_eq!(CURRENT_SCHEMA_VERSION, 40);
    assert_eq!(MIN_READER_SCHEMA_VERSION, 30);
    assert_eq!(EXTRACTION_SCHEMA_VERSION, "123");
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
        access_mode: None,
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
        access_mode: None,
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
        access_mode: None,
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
fn persisted_access_mode_scales_past_64_files_without_hydration_truncation() {
    use devmap_query::{AccessMode as QueryAccessMode, Request};

    let dir = TestDir::new("persisted-over-64");
    let db = dir.path().join("devmap.sqlite");
    let store = Store::open(&db).unwrap();

    let state_ext = extract_file("src/state.rs", "pub struct State { pub count: i32 }\n");
    let mut extractions = vec![state_ext];
    let mut edges = Vec::new();

    // 70 distinct source files (> DEFAULT_HYDRATION_FILE_BUDGET = 64):
    // 25 Read, 25 Write, 20 ReadWrite.
    for i in 0..70usize {
        let file = format!("src/f{i:02}.rs");
        let sym = format!("{file}::fn_{i:02}");
        let ext = extract_file(&file, &format!("pub fn fn_{i:02}() {{}}\n"));
        extractions.push(ext);

        let mode = if i < 25 {
            QueryAccessMode::Read
        } else if i < 50 {
            QueryAccessMode::Write
        } else {
            QueryAccessMode::ReadWrite
        };
        let mut edge = make_ref_edge(&file, "src/state.rs", &sym, "src/state.rs::State.count");
        edge.access_mode = Some(mode);
        edges.push(edge);
    }

    // Add a Calls edge to verify non-reference edges store NULL and are never misclassified.
    let call_edge = ResolvedEdge::resolved(
        "src/f00.rs".to_string(),
        "src/state.rs".to_string(),
        "src/f00.rs::fn_00".to_string(),
        "src/state.rs::State.count".to_string(),
        EdgeKind::Calls,
        Arc::new(Resolution::SameFile {
            target_symbol: "src/state.rs::State.count".to_string(),
            target_file: "src/state.rs".to_string(),
        }),
        None,
    );
    edges.push(call_edge);

    let analysis = AnalysisSummary {
        total_edges: edges.len(),
        ..Default::default()
    };
    let resolution = ResolutionResult {
        edges,
        unresolved: Vec::new(),
        receiver_types: std::collections::BTreeMap::new(),
        reexport_chains: std::collections::BTreeMap::new(),
    };
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();

    // Verify edge_rows.access_mode values directly in SQLite.
    let conn = rusqlite::Connection::open(&db).unwrap();
    let count_for = |val: Option<&str>| -> i64 {
        match val {
            Some(v) => conn
                .query_row(
                    "SELECT COUNT(*) FROM edge_rows WHERE access_mode = ?1",
                    [v],
                    |r| r.get(0),
                )
                .unwrap(),
            None => conn
                .query_row(
                    "SELECT COUNT(*) FROM edge_rows WHERE access_mode IS NULL",
                    [],
                    |r| r.get(0),
                )
                .unwrap(),
        }
    };
    assert_eq!(count_for(Some("read")), 25);
    assert_eq!(count_for(Some("write")), 25);
    assert_eq!(count_for(Some("read_write")), 20);
    assert_eq!(count_for(None), 1);

    let engine = StoreQueryEngine::new(&store);

    // field_accessors reads persisted access_mode with 0 files hydrated and no truncation.
    let rev = engine
        .field_accessors("src/state.rs::State.count", AccessQueryOptions::default())
        .unwrap();
    assert_eq!(rev.edges.len(), 70);
    assert_eq!(rev.hydrated_files, 0);
    assert!(!rev.truncated);
    assert_eq!(rev.unrecorded_sites, 0);

    // impact_at_rung with access_modes=[Write] classifies all 70 files without truncation.
    let impact_resp = engine
        .impact_at_rung(
            Request {
                query: "src/state.rs::State.count".to_string(),
                token_budget: 200_000,
                min_confidence: 0.0,
                max_depth: 2,
            },
            None,
            Some(&[QueryAccessMode::Write]),
        )
        .unwrap();
    assert_eq!(impact_resp.items.len(), 25);
    assert!(impact_resp
        .items
        .iter()
        .all(|e| e.access_mode == Some(QueryAccessMode::Write)));
    let acct = impact_resp
        .access_accounting
        .as_ref()
        .expect("access_accounting");
    assert_eq!(acct.read, 25);
    assert_eq!(acct.write, 25);
    assert_eq!(acct.read_write, 20);
    assert_eq!(acct.unrecorded, 0);
    assert!(!acct.truncated);
    assert!(impact_resp.walk_incomplete.is_none());

    // neighbors_at_rung classifies all 70 files without hydration truncation.
    let nbr_resps = engine
        .neighbors_at_rung(
            &["src/state.rs::State.count".to_string()],
            200_000,
            0.0,
            1,
            None,
            Some(&[QueryAccessMode::ReadWrite]),
        )
        .unwrap();
    assert_eq!(nbr_resps.len(), 1);
    let nbr_callers = &nbr_resps[0].callers;
    assert_eq!(nbr_callers.items.len(), 20);
    let nbr_acct = nbr_callers
        .access_accounting
        .as_ref()
        .expect("neighbors access_accounting");
    assert_eq!(nbr_acct.read, 25);
    assert_eq!(nbr_acct.write, 25);
    assert_eq!(nbr_acct.read_write, 20);
    assert!(!nbr_acct.truncated);

    // dependencies_at_rung with access_modes=[Write] returns persisted write edge.
    let deps_resp = engine
        .dependencies_at_rung(
            Request {
                query: "src/f30.rs".to_string(),
                token_budget: 200_000,
                min_confidence: 0.0,
                max_depth: 1,
            },
            None,
            Some(&[QueryAccessMode::Write]),
        )
        .unwrap();
    assert_eq!(deps_resp.items.len(), 1);
    assert_eq!(deps_resp.items[0].access_mode, Some(QueryAccessMode::Write));
    assert!(!deps_resp.access_accounting.as_ref().unwrap().truncated);
}

#[test]
fn legacy_null_access_mode_rows_hydrate_on_demand_and_report_unrecorded_otherwise() {
    use devmap_query::{AccessMode as QueryAccessMode, Request};

    let dir = TestDir::new("legacy-null-fallback");
    let db = dir.path().join("devmap.sqlite");
    let store = Store::open(&db).unwrap();

    let state_ext = extract_file("src/state.rs", "pub struct State { pub count: i32 }\n");
    let mut hydrated_ext = extract_file("src/writer.rs", "pub fn mutate() {}\n");
    hydrated_ext.references = vec![make_ref(
        "count",
        "src/writer.rs::mutate",
        Some("state"),
        Some(AccessMode::Write),
        1,
    )];
    let mut legacy_ext = extract_file("src/legacy.rs", "pub fn old_site() {}\n");
    legacy_ext.references = vec![make_ref(
        "count",
        "src/legacy.rs::old_site",
        Some("state"),
        None,
        1,
    )];

    let edges = vec![
        make_ref_edge(
            "src/writer.rs",
            "src/state.rs",
            "src/writer.rs::mutate",
            "src/state.rs::State.count",
        ),
        make_ref_edge(
            "src/legacy.rs",
            "src/state.rs",
            "src/legacy.rs::old_site",
            "src/state.rs::State.count",
        ),
    ];
    let analysis = AnalysisSummary {
        total_edges: edges.len(),
        ..Default::default()
    };
    let resolution = ResolutionResult {
        edges,
        unresolved: Vec::new(),
        receiver_types: std::collections::BTreeMap::new(),
        reexport_chains: std::collections::BTreeMap::new(),
    };
    store
        .save_generation(
            &[state_ext, hydrated_ext, legacy_ext],
            &resolution,
            &analysis,
        )
        .unwrap();

    // Simulate a legacy migrated store: NULL access_mode and no v2 snapshot.
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute("UPDATE edge_rows SET access_mode = NULL", [])
            .unwrap();
        conn.execute("DELETE FROM generation_edge_snapshots", [])
            .unwrap();
    }

    let reopened = Store::open(&db).unwrap();
    let engine = StoreQueryEngine::new(&reopened);

    let resp = engine
        .impact_at_rung(
            Request {
                query: "src/state.rs::State.count".to_string(),
                token_budget: 20_000,
                min_confidence: 0.0,
                max_depth: 1,
            },
            None,
            Some(&[QueryAccessMode::Write, QueryAccessMode::Unrecorded]),
        )
        .unwrap();
    let acct = resp.access_accounting.as_ref().expect("access_accounting");
    assert_eq!(
        acct.read, 0,
        "unrecorded legacy site must never become read"
    );
    assert_eq!(acct.write, 1, "writer.rs must hydrate from extraction_json");
    assert_eq!(acct.unrecorded, 1, "legacy.rs must stay unrecorded");
    assert!(resp.walk_incomplete.is_some());
}

#[test]
fn omitting_access_modes_preserves_byte_compatible_json_without_access_fields() {
    use devmap_query::{AccessMode as QueryAccessMode, Request};

    let dir = TestDir::new("omit-access-modes");
    let db = dir.path().join("devmap.sqlite");
    let store = Store::open(&db).unwrap();

    let state_ext = extract_file("src/state.rs", "pub struct State { pub count: i32 }\n");
    let writer_ext = extract_file("src/writer.rs", "pub fn mutate() {}\n");
    let mut edge = make_ref_edge(
        "src/writer.rs",
        "src/state.rs",
        "src/writer.rs::mutate",
        "src/state.rs::State.count",
    );
    edge.access_mode = Some(QueryAccessMode::Write);

    let analysis = AnalysisSummary {
        total_edges: 1,
        ..Default::default()
    };
    let resolution = ResolutionResult {
        edges: vec![edge],
        unresolved: Vec::new(),
        receiver_types: std::collections::BTreeMap::new(),
        reexport_chains: std::collections::BTreeMap::new(),
    };
    store
        .save_generation(&[state_ext, writer_ext], &resolution, &analysis)
        .unwrap();

    let engine = StoreQueryEngine::new(&store);
    let impact_resp = engine
        .impact_at_rung(
            Request {
                query: "src/state.rs::State.count".to_string(),
                token_budget: 20_000,
                min_confidence: 0.0,
                max_depth: 1,
            },
            None,
            None,
        )
        .unwrap();
    assert!(impact_resp.access_accounting.is_none());
    assert_eq!(impact_resp.items.len(), 1);
    assert!(impact_resp.items[0].access_mode.is_none());
    let json = serde_json::to_value(&impact_resp).unwrap();
    assert!(json.get("access_accounting").is_none());
    assert!(json["items"][0].get("access_mode").is_none());

    let deps_resp = engine
        .dependencies_at_rung(
            Request {
                query: "src/writer.rs".to_string(),
                token_budget: 20_000,
                min_confidence: 0.0,
                max_depth: 1,
            },
            None,
            None,
        )
        .unwrap();
    assert!(deps_resp.access_accounting.is_none());
    assert_eq!(deps_resp.items.len(), 1);
    assert!(deps_resp.items[0].access_mode.is_none());
    let deps_json = serde_json::to_value(&deps_resp).unwrap();
    assert!(deps_json.get("access_accounting").is_none());
    assert!(deps_json["items"][0].get("access_mode").is_none());

    let nbr_resps = engine
        .neighbors_at_rung(
            &["src/state.rs::State.count".to_string()],
            20_000,
            0.0,
            1,
            None,
            None,
        )
        .unwrap();
    assert_eq!(nbr_resps.len(), 1);
    let nbr_callers = &nbr_resps[0].callers;
    assert!(nbr_callers.access_accounting.is_none());
    assert_eq!(nbr_callers.items.len(), 1);
    assert!(nbr_callers.items[0].access_mode.is_none());
    let nbr_json = serde_json::to_value(nbr_callers).unwrap();
    assert!(nbr_json.get("access_accounting").is_none());
    assert!(nbr_json["items"][0].get("access_mode").is_none());
}

#[test]
fn persisted_delta_edge_access_mode_avoids_delta_hydration() {
    let dir = TestDir::new("persisted-delta-access");
    let repo_root = dir.path().join("repo");
    fs::create_dir_all(repo_root.join("src")).unwrap();
    fs::write(
        repo_root.join("src/state.rs"),
        "pub struct State { pub count: i32 }\n",
    )
    .unwrap();
    fs::write(
        repo_root.join("src/dirty.rs"),
        "pub fn mutate() -> i32 { 1 }\n",
    )
    .unwrap();

    let git = |args: &[&str]| {
        let status = Command::new("git")
            .current_dir(&repo_root)
            .args(args)
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?} failed");
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);
    let head_sha = String::from_utf8(
        Command::new("git")
            .current_dir(&repo_root)
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("git rev-parse")
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();

    let base_db = store_path(&repo_root);
    fs::create_dir_all(base_db.parent().unwrap()).unwrap();
    let base_store = Store::open(&base_db).unwrap();
    let state_ext = extract_file("src/state.rs", "pub struct State { pub count: i32 }\n");
    let dirty_ext = extract_file("src/dirty.rs", "pub fn mutate() -> i32 { 1 }\n");
    let mut base_edge = make_ref_edge(
        "src/dirty.rs",
        "src/state.rs",
        "src/dirty.rs::mutate",
        "src/state.rs::State.count",
    );
    base_edge.access_mode = Some(devmap_query::AccessMode::Read);
    let analysis = AnalysisSummary {
        total_edges: 1,
        ..Default::default()
    };
    let resolution = ResolutionResult {
        edges: vec![base_edge],
        unresolved: Vec::new(),
        receiver_types: std::collections::BTreeMap::new(),
        reexport_chains: std::collections::BTreeMap::new(),
    };
    let opts = GenerationWriteOpts {
        repo_root: Some(
            fs::canonicalize(&repo_root)
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        ),
        ..Default::default()
    };
    base_store
        .save_generation_with_metadata(
            &[state_ext, dirty_ext],
            &resolution,
            &analysis,
            opts,
            &head_sha,
        )
        .unwrap();
    drop(base_store);

    publish_base_snapshot(&repo_root).unwrap();
    let lane_root = dir.path().join("lane");
    git(&[
        "worktree",
        "add",
        "-q",
        lane_root.to_str().unwrap(),
        &head_sha,
    ]);
    provision_stacked_worktree(&repo_root, &lane_root).unwrap();

    // Write a dirty delta edge with persisted access_mode = "write" and NO references in delta_ext.
    let delta_ext = extract_file("src/dirty.rs", "pub fn mutate() {}\n");
    let delta_edge = DeltaEdgeRecord {
        path: "src/dirty.rs".to_string(),
        source_symbol: "src/dirty.rs::mutate".to_string(),
        target_symbol: "src/state.rs::State.count".to_string(),
        edge_kind: "References".to_string(),
        confidence: 100,
        access_mode: Some("write".to_string()),
    };
    let delta = DeltaStore::open(stack_delta_path(&lane_root)).unwrap();
    delta
        .upsert_extracted_file(
            "src/dirty.rs",
            "dirty-hash-2",
            &delta_ext,
            &[delta_edge],
            1234,
        )
        .unwrap();
    drop(delta);

    let stacked = StackedStore::open(&lane_root).unwrap();
    let engine = StoreQueryEngine::new(stacked.base_store()).with_stacked(Some(&stacked));
    let fwd = engine
        .symbol_accesses("src/dirty.rs::mutate", AccessQueryOptions::default())
        .unwrap();
    assert_eq!(fwd.edges.len(), 1);
    assert_eq!(fwd.edges[0].access_mode, Some(AccessMode::Write));
    assert_eq!(
        fwd.hydrated_files, 0,
        "persisted delta_edges.access_mode must not trigger extraction_json hydration"
    );
}
