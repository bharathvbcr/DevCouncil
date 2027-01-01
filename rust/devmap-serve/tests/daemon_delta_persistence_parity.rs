//! Integration and parity tests for daemon SQLite delta state persistence and
//! cold-cache hydration in `devmap-serve`.
//!
//! Verifies:
//! 1. `delta_file_state` and `resolver-snapshot.bin.zst` survive daemon watcher
//!    drains and IPC builds (both unmutated edits, mutated edits below
//!    `DELTA_RESOLVER_PATCH_COMPACT_THRESHOLD`, and compaction at threshold).
//! 2. Cold-cache daemon misses (new `Daemon` instance with empty warm cache)
//!    hydrate from SQLite delta state (`delta_resolution: true`, `files_resolved`
//!    only covering changed/invalidated files) and populate `WarmWorkspaceEntry`.
//! 3. 100% query parity across full build, post-daemon CLI-style delta build,
//!    and cold-cache daemon IPC build for:
//!    - `generation_nodes`
//!    - `edge_rows`
//!    - `unresolved_rows`
//!    - `generation_dead_symbols`
//!    - `latest_architecture()`
//!    - precomputed intel (`precomputed_god_nodes`, `precomputed_file_coupling_for_paths`)

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_resolve::ResolutionLimits;
use devmap_serve::{Daemon, DaemonBuildRequest};
use devmap_store::reuse_cache::check_delta_state_eligible;
use devmap_store::{Store, DELTA_RESOLVER_PATCH_COMPACT_THRESHOLD};
use rusqlite::Connection;

fn tmp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-daemon-delta-persist-{label}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn copy_dir_all(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let file_type = entry.file_type().unwrap();
        let dst_path = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_all(&entry.path(), &dst_path);
        } else {
            fs::copy(entry.path(), dst_path).unwrap();
        }
    }
}

struct Workspace {
    dir: PathBuf,
    root: PathBuf,
    db: PathBuf,
}

impl Workspace {
    fn new(label: &str) -> Self {
        let dir = tmp_dir(label);
        let root = dir.join("repo");
        fs::create_dir_all(&root).unwrap();
        Self {
            db: dir.join("devmap.sqlite"),
            root,
            dir,
        }
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn daemon(&self) -> Daemon {
        Daemon::new(Store::open(&self.db).unwrap(), self.root.clone())
    }

    fn store(&self) -> Store {
        Store::open(&self.db).unwrap()
    }

    fn enqueue(&self, rel: &str) {
        self.store()
            .enqueue_pending_paths(&[self.root.join(rel).to_string_lossy().into_owned()])
            .unwrap();
    }

    fn seed_multilang(&self) {
        self.write(
            "ts/lib.ts",
            "export function compute(x: number): number {\n  return x + 1;\n}\n",
        );
        self.write(
            "ts/app.ts",
            "import { compute } from './lib';\nexport function run(): number {\n  return compute(41);\n}\n",
        );
        self.write(
            "rs/helper.rs",
            "pub fn double(v: i32) -> i32 {\n    v * 2\n}\n",
        );
        self.write(
            "rs/main.rs",
            "mod helper;\npub fn entry() -> i32 {\n    helper::double(21)\n}\n",
        );
        self.write("py/lib.py", "def helper(x):\n    return x + 1\n");
        self.write(
            "py/app.py",
            "from py.lib import helper\n\ndef main():\n    return helper(10)\n",
        );
        self.write("py/unused.py", "def orphan_fn():\n    return 99\n");
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ParitySnapshot {
    nodes: Vec<String>,
    edges: Vec<String>,
    unresolved: Vec<String>,
    dead: Vec<String>,
    architecture: String,
    god_nodes: String,
    file_coupling: String,
}

fn query_rows(conn: &Connection, sql: &str) -> Vec<String> {
    let mut stmt = conn.prepare(sql).unwrap();
    let col_count = stmt.column_count();
    stmt.query_map([], |row| {
        let mut cols = Vec::with_capacity(col_count);
        for i in 0..col_count {
            let val = row.get_ref(i)?;
            let rendered = match val {
                rusqlite::types::ValueRef::Null => String::new(),
                rusqlite::types::ValueRef::Integer(n) => n.to_string(),
                rusqlite::types::ValueRef::Real(f) => format!("{f:.6}"),
                rusqlite::types::ValueRef::Text(b) => String::from_utf8_lossy(b).into_owned(),
                rusqlite::types::ValueRef::Blob(b) => format!("blob:{}", b.len()),
            };
            cols.push(rendered);
        }
        Ok(cols.join("\t"))
    })
    .unwrap()
    .map(|r| r.unwrap())
    .collect()
}

/// Capture the exact query dumps matching `benchmarks/devmap_graph_parity.sh`
/// plus architecture and precomputed intel.
fn capture_parity_snapshot(db_path: &Path) -> ParitySnapshot {
    let conn = Connection::open(db_path).unwrap();
    let nodes = query_rows(
        &conn,
        "SELECT p.path, n.qualified_name, n.kind, n.span_start, n.span_end, n.is_exported, n.name
           FROM generation_nodes n
           JOIN paths p ON p.id = n.file_id
          WHERE n.generation_id = (SELECT MAX(id) FROM generations)
          ORDER BY p.path, n.qualified_name, n.kind, n.span_start, n.span_end, n.name, n.is_exported",
    );
    let edges = query_rows(
        &conn,
        "SELECT ps.path, e.source_symbol, pt.path, e.target_symbol, e.edge_kind,
                ifnull(e.resolution, ''), printf('%.6f', e.confidence), ifnull(e.candidate_total, '')
           FROM edge_rows e
           JOIN paths ps ON ps.id = e.source_file_id
           JOIN paths pt ON pt.id = e.target_file_id
          WHERE e.valid_to IS NULL
          ORDER BY ps.path, e.source_symbol, pt.path, e.target_symbol, e.edge_kind,
                   ifnull(e.resolution, ''), e.confidence, ifnull(e.candidate_total, '')",
    );
    let unresolved = query_rows(
        &conn,
        "SELECT p.path, u.source_symbol, u.callee_name, ifnull(u.receiver, ''), r.text, c.text
           FROM unresolved_rows u
           JOIN paths p ON p.id = u.source_file_id
           JOIN unresolved_texts r ON r.id = u.reason_id
           JOIN unresolved_texts c ON c.id = u.classification_id
          WHERE u.valid_to IS NULL
          ORDER BY p.path, u.source_symbol, u.callee_name, ifnull(u.receiver, ''), r.text, c.text",
    );
    let dead = query_rows(
        &conn,
        "SELECT d.file_path, d.symbol_name, printf('%.4f', d.confidence),
                d.is_exempt, ifnull(d.exemption_reason, ''),
                ifnull(d.evidence_sites, ''), ifnull(d.evidence_path, ''), ifnull(d.evidence_byte, '')
           FROM generation_dead_symbols d
          WHERE d.generation_id = (SELECT MAX(id) FROM generations)
          ORDER BY d.file_path, d.symbol_name, printf('%.4f', d.confidence), d.is_exempt,
                   ifnull(d.exemption_reason, ''), ifnull(d.evidence_sites, ''),
                   ifnull(d.evidence_path, ''), ifnull(d.evidence_byte, '')",
    );

    let store = Store::open(db_path).unwrap();
    let mut arch = store.latest_architecture().unwrap().unwrap();
    arch.generation_id = 0;
    let architecture = serde_json::to_string(&arch).unwrap();

    let (gen_id, _, _) = store.latest_generation_files().unwrap().unwrap();
    let god_nodes = serde_json::to_string(
        &store
            .precomputed_god_nodes(gen_id, None, None, true)
            .unwrap(),
    )
    .unwrap();
    let indexed_paths = store.latest_indexed_file_paths().unwrap();
    let path_refs: Vec<&str> = indexed_paths.iter().map(String::as_str).collect();
    let file_coupling = serde_json::to_string(
        &store
            .precomputed_file_coupling_for_paths(gen_id, &path_refs)
            .unwrap(),
    )
    .unwrap();

    ParitySnapshot {
        nodes,
        edges,
        unresolved,
        dead,
        architecture,
        god_nodes,
        file_coupling,
    }
}

fn assert_parity(actual_db: &Path, expected_db: &Path, label: &str) {
    let actual = capture_parity_snapshot(actual_db);
    let expected = capture_parity_snapshot(expected_db);
    assert_eq!(
        actual.nodes, expected.nodes,
        "[{label}] generation_nodes mismatch"
    );
    assert_eq!(actual.edges, expected.edges, "[{label}] edge_rows mismatch");
    assert_eq!(
        actual.unresolved, expected.unresolved,
        "[{label}] unresolved_rows mismatch"
    );
    assert_eq!(
        actual.dead, expected.dead,
        "[{label}] generation_dead_symbols mismatch"
    );
    assert_eq!(
        actual.architecture, expected.architecture,
        "[{label}] architecture mismatch"
    );
    assert_eq!(
        actual.god_nodes, expected.god_nodes,
        "[{label}] precomputed god_nodes mismatch"
    );
    assert_eq!(
        actual.file_coupling, expected.file_coupling,
        "[{label}] precomputed file_coupling mismatch"
    );
}

#[test]
fn delta_file_state_survives_daemon_drain_and_ipc_build_with_cold_hydration_and_parity() {
    let ws = Workspace::new("survival-parity");
    ws.seed_multilang();
    let expected_files = 7usize;
    let limits = ResolutionLimits::default();

    // 1. Initial full daemon build must populate delta_file_state and resolver-snapshot.bin.zst.
    let daemon = ws.daemon();
    let init = daemon
        .run_incremental_build(DaemonBuildRequest { full: true })
        .unwrap();
    assert_eq!(init["files_indexed"].as_u64(), Some(expected_files as u64));

    let store = ws.store();
    let sidecar_path = store.resolver_snapshot_sidecar_path().unwrap();
    assert!(
        sidecar_path.is_file(),
        "initial daemon build must write resolver-snapshot.bin.zst sidecar"
    );
    assert_eq!(
        store.delta_file_state_count().unwrap(),
        expected_files,
        "initial daemon build must populate delta_file_state for all indexed files"
    );
    assert!(
        check_delta_state_eligible(&store, &limits).is_ok(),
        "SQLite delta state must be eligible after initial daemon build: {:?}",
        check_delta_state_eligible(&store, &limits)
    );

    // 2. Warm watcher drain on a body-local edit (resolver_mutated == false) must preserve
    //    delta_file_state and resolver-snapshot.bin.zst without appending a patch row.
    ws.write("py/lib.py", "def helper(x):\n    return x + 2\n");
    ws.enqueue("py/lib.py");
    assert_eq!(daemon.drain_pending_batch().unwrap(), 1);
    assert!(
        sidecar_path.is_file(),
        "resolver-snapshot.bin.zst must survive warm watcher drain"
    );
    assert_eq!(
        store.delta_file_state_count().unwrap(),
        expected_files,
        "delta_file_state must retain all {expected_files} rows after warm watcher drain"
    );
    assert_eq!(
        store.delta_resolver_patch_count().unwrap(),
        0,
        "unmutated body-local edit must not append a resolver patch row"
    );
    assert!(
        check_delta_state_eligible(&store, &limits).is_ok(),
        "SQLite delta state must remain eligible after warm watcher drain: {:?}",
        check_delta_state_eligible(&store, &limits)
    );

    // 3. Warm IPC build on a signature/export-mutating edit (resolver_mutated == true) must
    //    append a compact DeltaResolverPatchPersist row below threshold.
    ws.write(
        "ts/lib.ts",
        "export function compute(x: number): number {\n  return x + 10;\n}\nexport function extra(y: number): number {\n  return y * 2;\n}\n",
    );
    let warm_ipc = daemon
        .run_incremental_build(DaemonBuildRequest { full: false })
        .unwrap();
    assert_eq!(warm_ipc["warm_cache_hit"], serde_json::json!(true));
    assert_eq!(warm_ipc["delta_resolution"], serde_json::json!(true));
    assert_eq!(store.delta_file_state_count().unwrap(), expected_files);
    assert_eq!(
        store.delta_resolver_patch_count().unwrap(),
        1,
        "mutated warm IPC build below threshold must append one resolver patch row"
    );
    assert!(
        check_delta_state_eligible(&store, &limits).is_ok(),
        "SQLite delta state must remain eligible after patched warm IPC build: {:?}",
        check_delta_state_eligible(&store, &limits)
    );

    // 4. Cold-cache daemon IPC build (fresh Daemon instance with empty warm cache) must hydrate
    //    from SQLite delta state, resolve only changed/invalidated files, and populate warm cache.
    drop(daemon);
    ws.write("py/lib.py", "def helper(x):\n    return x + 3\n");
    let cold_daemon = ws.daemon();
    let cold_ipc = cold_daemon
        .run_incremental_build(DaemonBuildRequest { full: false })
        .unwrap();
    assert_eq!(cold_ipc["warm_cache_hit"], serde_json::json!(false));
    assert_eq!(
        cold_ipc["delta_resolution"],
        serde_json::json!(true),
        "cold-cache daemon IPC build must hydrate from SQLite delta state: {cold_ipc}"
    );
    assert!(
        cold_ipc["files_resolved"].as_u64().unwrap() < expected_files as u64,
        "cold-cache daemon IPC build must resolve only changed/invalidated files, got {cold_ipc}"
    );
    assert_eq!(
        cold_daemon.warm_cache().stats().entries,
        1,
        "cold-cache delta hydration must populate WarmWorkspaceEntry"
    );
    assert_eq!(store.delta_file_state_count().unwrap(), expected_files);
    assert!(check_delta_state_eligible(&store, &limits).is_ok());

    // 5. Cold-cache daemon watcher drain (another fresh Daemon instance) must also hydrate
    //    from SQLite delta state and keep delta state eligible.
    drop(cold_daemon);
    ws.write(
        "rs/helper.rs",
        "pub fn double(v: i32) -> i32 {\n    v * 3\n}\n",
    );
    ws.enqueue("rs/helper.rs");
    let cold_watcher = ws.daemon();
    assert_eq!(cold_watcher.drain_pending_batch().unwrap(), 1);
    assert_eq!(
        cold_watcher.warm_cache().stats().delta_resolutions,
        1,
        "cold-cache watcher drain must hydrate via SQLite delta resolution"
    );
    assert_eq!(store.delta_file_state_count().unwrap(), expected_files);
    assert!(check_delta_state_eligible(&store, &limits).is_ok());

    // 6. Full query parity against a fresh cold full build of the exact same tree.
    let ref_ws = Workspace::new("cold-ref");
    copy_dir_all(&ws.root, &ref_ws.root);
    ref_ws
        .daemon()
        .run_incremental_build(DaemonBuildRequest { full: true })
        .unwrap();
    assert_parity(&ws.db, &ref_ws.db, "cold-daemon-hydrated-vs-full");
}

#[test]
fn daemon_compacts_resolver_sidecar_at_patch_threshold() {
    let ws = Workspace::new("compact-threshold");
    ws.seed_multilang();
    let daemon = ws.daemon();
    daemon
        .run_incremental_build(DaemonBuildRequest { full: true })
        .unwrap();

    let store = ws.store();
    let limits = ResolutionLimits::default();
    assert_eq!(store.delta_resolver_patch_count().unwrap(), 0);

    for step in 1..=DELTA_RESOLVER_PATCH_COMPACT_THRESHOLD {
        ws.write(
            "ts/lib.ts",
            &format!(
                "export function compute(x: number): number {{\n  return x + {step};\n}}\nexport function sym_{step}(): number {{ return {step}; }}\n"
            ),
        );
        let res = daemon
            .run_incremental_build(DaemonBuildRequest { full: false })
            .unwrap();
        assert_eq!(res["delta_resolution"], serde_json::json!(true));
        let patches = store.delta_resolver_patch_count().unwrap();
        if step < DELTA_RESOLVER_PATCH_COMPACT_THRESHOLD {
            assert_eq!(patches, step, "step {step} should accumulate patch row");
        } else {
            assert_eq!(
                patches, 0,
                "reaching DELTA_RESOLVER_PATCH_COMPACT_THRESHOLD ({DELTA_RESOLVER_PATCH_COMPACT_THRESHOLD}) must compact sidecar and clear patch rows"
            );
        }
        assert!(check_delta_state_eligible(&store, &limits).is_ok());
    }

    // Verify cold hydration works after compaction and matches full build.
    drop(daemon);
    ws.write("py/lib.py", "def helper(x):\n    return x + 42\n");
    let cold = ws.daemon();
    let res = cold
        .run_incremental_build(DaemonBuildRequest { full: false })
        .unwrap();
    assert_eq!(res["delta_resolution"], serde_json::json!(true));

    let ref_ws = Workspace::new("compact-ref");
    copy_dir_all(&ws.root, &ref_ws.root);
    ref_ws
        .daemon()
        .run_incremental_build(DaemonBuildRequest { full: true })
        .unwrap();
    assert_parity(&ws.db, &ref_ws.db, "post-compaction-cold-hydration");
}

#[test]
fn warm_delta_recovers_missing_base_delta_metadata_by_compacting_sidecar() {
    let ws = Workspace::new("missing-base-meta");
    ws.seed_multilang();
    let expected_files = 7usize;
    let daemon = ws.daemon();
    daemon
        .run_incremental_build(DaemonBuildRequest { full: true })
        .unwrap();

    // Simulate missing base delta metadata while the warm entry is still resident in memory.
    {
        let conn = Connection::open(&ws.db).unwrap();
        conn.execute("DELETE FROM delta_resolution_meta", [])
            .unwrap();
        conn.execute("DELETE FROM delta_file_state", []).unwrap();
    }
    let store = ws.store();
    assert_eq!(store.delta_file_state_count().unwrap(), 0);

    // Next warm delta edit must detect missing base metadata, compact the sidecar,
    // and full-replace delta_file_state for all indexed files.
    ws.write("py/lib.py", "def helper(x):\n    return x + 7\n");
    let res = daemon
        .run_incremental_build(DaemonBuildRequest { full: false })
        .unwrap();
    assert_eq!(res["warm_cache_hit"], serde_json::json!(true));
    assert_eq!(res["delta_resolution"], serde_json::json!(true));
    assert_eq!(
        store.delta_file_state_count().unwrap(),
        expected_files,
        "warm delta must rebuild full delta_file_state when base metadata was missing"
    );
    assert!(
        check_delta_state_eligible(&store, &ResolutionLimits::default()).is_ok(),
        "SQLite delta state must be eligible after base-metadata recovery"
    );
}
