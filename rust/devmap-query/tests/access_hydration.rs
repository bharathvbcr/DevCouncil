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
    assert_eq!(EXTRACTION_SCHEMA_VERSION, "143");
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

    // Shared hydrated report entry points (`access_report` & `writers_report`)
    // must classify dirty delta writes and clean base reads via AST hydration
    // and emit `source_freshness` and `unresolved_namesakes`.
    let access = engine
        .access_report("src/state.rs::State.count", 2, 2000, 50)
        .unwrap();
    assert_eq!(access.read_count, 1, "expected 1 clean base read");
    assert_eq!(access.write_count, 1, "expected 1 dirty delta write");
    assert_eq!(access.writer_count, 1, "expected 1 unique writer");
    assert_eq!(access.unrecorded_sites, 0);
    assert_eq!(access.reads[0].access_kind, "read");
    assert_eq!(access.writes[0].access_kind, "write");
    let access_json = access.to_json();
    assert!(access_json.get("source_freshness").is_some());
    assert!(access_json.get("unresolved_namesakes").is_some());

    let writers = engine
        .writers_report("src/state.rs::State.count", 2, 2000, 50)
        .unwrap();
    assert_eq!(writers.writer_count, 1);
    assert_eq!(writers.shown, 1);
    assert_eq!(writers.total, 1);
    assert_eq!(writers.hidden, 0);
    assert_eq!(writers.unrecorded_sites, 0);
    assert_eq!(writers.writers[0].symbol, "src/dirty.rs::mutate");
    assert_eq!(writers.writers[0].access_kind, "write");
    let writers_json = writers.to_json();
    assert!(writers_json.get("source_freshness").is_some());
    assert!(writers_json.get("unresolved_namesakes").is_some());
}
