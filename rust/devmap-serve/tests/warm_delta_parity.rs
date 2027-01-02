//! Byte-for-byte cold-build parity tests for thin warm state + in-place delta
//! resolution in `devmap-serve`.
//!
//! Covers both `Daemon::run_incremental_build` and `Daemon::drain_pending_batch`
//! across:
//! - body-local edits
//! - line-moving edits across TypeScript, Rust, Python, and Go
//! - re-export edits affecting unedited consumers
//! - Go incomplete directory transitions (adding/removing an unindexed `.go` file)
//! - file deletions
//!
//! Asserts that line-moving edits stay on the warm delta resolution + scoped
//! incremental analysis path without decoding the full extraction corpus from
//! SQLite, while matching a fresh cold build byte-for-byte on edges, analysis,
//! architecture, god nodes, file coupling, and symbol sizes.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_serve::{Daemon, DaemonBuildRequest};
use devmap_store::Store;

fn tmp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-warm-delta-parity-{label}-{}-{stamp}-{seq}",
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

struct ParityWorkspace {
    dir: PathBuf,
    root: PathBuf,
    db: PathBuf,
}

impl ParityWorkspace {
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

    fn remove(&self, rel: &str) {
        fs::remove_file(self.root.join(rel)).unwrap();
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

    /// Copy the current repository tree to a fresh directory and run a cold
    /// full build, then assert byte-for-byte parity between `self`'s store and
    /// the cold store across edges, analysis, architecture, god nodes, file
    /// coupling, and symbol sizes.
    fn assert_cold_parity(&self, label: &str) {
        let cold_dir = tmp_dir(&format!("cold-{label}"));
        let cold_root = cold_dir.join("repo");
        copy_dir_all(&self.root, &cold_root);
        let cold_db = cold_dir.join("devmap.sqlite");
        let cold_daemon = Daemon::new(Store::open(&cold_db).unwrap(), cold_root.clone());
        cold_daemon
            .run_incremental_build(DaemonBuildRequest { full: true })
            .unwrap();

        let warm_store = self.store();
        let cold_store = Store::open(&cold_db).unwrap();

        let mut warm_edges = warm_store.latest_edges_for_test().unwrap();
        let mut cold_edges = cold_store.latest_edges_for_test().unwrap();
        warm_edges.sort();
        cold_edges.sort();
        assert_eq!(
            warm_edges, cold_edges,
            "[{label}] warm edges must match cold build"
        );
        assert_eq!(
            serde_json::to_string(&warm_store.latest_analysis().unwrap()).unwrap(),
            serde_json::to_string(&cold_store.latest_analysis().unwrap()).unwrap(),
            "[{label}] warm analysis JSON must match cold build"
        );

        let mut warm_arch = warm_store.latest_architecture().unwrap().unwrap();
        let mut cold_arch = cold_store.latest_architecture().unwrap().unwrap();
        warm_arch.generation_id = 0;
        cold_arch.generation_id = 0;
        assert_eq!(
            serde_json::to_string(&warm_arch).unwrap(),
            serde_json::to_string(&cold_arch).unwrap(),
            "[{label}] warm architecture JSON must match cold build"
        );

        let (warm_gen, _, _) = warm_store.latest_generation_files().unwrap().unwrap();
        let (cold_gen, _, _) = cold_store.latest_generation_files().unwrap().unwrap();
        let warm_gods = warm_store
            .precomputed_god_nodes(warm_gen, None, None, true)
            .unwrap();
        let cold_gods = cold_store
            .precomputed_god_nodes(cold_gen, None, None, true)
            .unwrap();
        assert_eq!(
            serde_json::to_string(&warm_gods).unwrap(),
            serde_json::to_string(&cold_gods).unwrap(),
            "[{label}] warm god nodes must match cold build"
        );

        let indexed_paths = warm_store.latest_indexed_file_paths().unwrap();
        let path_refs: Vec<&str> = indexed_paths.iter().map(String::as_str).collect();
        let warm_coupling = warm_store
            .precomputed_file_coupling_for_paths(warm_gen, &path_refs)
            .unwrap();
        let cold_coupling = cold_store
            .precomputed_file_coupling_for_paths(cold_gen, &path_refs)
            .unwrap();
        assert_eq!(
            serde_json::to_string(&warm_coupling).unwrap(),
            serde_json::to_string(&cold_coupling).unwrap(),
            "[{label}] warm file coupling must match cold build"
        );

        let (mut warm_sizes, warm_omitted) = warm_store.latest_symbol_sizes().unwrap();
        let (mut cold_sizes, cold_omitted) = cold_store.latest_symbol_sizes().unwrap();
        warm_sizes.sort_by(|a, b| {
            a.file_path
                .cmp(&b.file_path)
                .then_with(|| a.qualified_name.cmp(&b.qualified_name))
        });
        cold_sizes.sort_by(|a, b| {
            a.file_path
                .cmp(&b.file_path)
                .then_with(|| a.qualified_name.cmp(&b.qualified_name))
        });
        assert_eq!(warm_omitted, cold_omitted);
        assert_eq!(
            format!("{warm_sizes:?}"),
            format!("{cold_sizes:?}"),
            "[{label}] warm symbol sizes must match cold build"
        );

        let _ = fs::remove_dir_all(&cold_dir);
    }
}

impl Drop for ParityWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn warm_delta_parity_body_local_and_line_moving_edits_across_languages() {
    let ws = ParityWorkspace::new("multilang");

    // TypeScript
    ws.write(
        "ts/lib.ts",
        "export function compute(x: number): number {\n  return x + 1;\n}\n",
    );
    ws.write(
        "ts/app.ts",
        "import { compute } from './lib';\nexport function run(): number {\n  return compute(41);\n}\n",
    );

    // Rust
    ws.write(
        "rs/helper.rs",
        "pub fn double(v: i32) -> i32 {\n    v * 2\n}\n",
    );
    ws.write(
        "rs/main.rs",
        "mod helper;\npub fn entry() -> i32 {\n    helper::double(21)\n}\n",
    );

    // Python
    ws.write("py/lib.py", "def helper(x):\n    return x + 1\n");
    ws.write(
        "py/app.py",
        "from py.lib import helper\n\ndef main():\n    return helper(10)\n",
    );

    // Go
    ws.write("go.mod", "module example.com/demo\n\ngo 1.22\n");
    ws.write(
        "pkg/helper.go",
        "package pkg\n\nfunc Helper(x int) int {\n\treturn x + 1\n}\n",
    );
    ws.write(
        "pkg/main.go",
        "package pkg\n\nfunc Entry() int {\n\treturn Helper(5)\n}\n",
    );

    let daemon = ws.daemon();
    let cold = daemon
        .run_incremental_build(DaemonBuildRequest { full: true })
        .unwrap();
    assert_eq!(cold["warm_cache_hit"], serde_json::json!(false));
    assert_eq!(cold["delta_resolution"], serde_json::json!(false));

    // 1. Body-local edit in Python.
    let decoded_before = daemon.store().latest_extractions_rows_decoded();
    let lookup_before = daemon.store().latest_extraction_for_path_calls();
    ws.write("py/lib.py", "def helper(x):\n    return x + 2\n");
    let body_res = daemon
        .run_incremental_build(DaemonBuildRequest { full: false })
        .unwrap();
    assert_eq!(body_res["warm_cache_hit"], serde_json::json!(true));
    assert_eq!(body_res["delta_resolution"], serde_json::json!(true));
    assert_eq!(body_res["incremental_analysis"], serde_json::json!(true));
    assert_eq!(
        daemon.store().latest_extractions_rows_decoded(),
        decoded_before,
        "warm delta body-local edit must not decode full extraction corpus"
    );
    assert!(
        daemon.store().latest_extraction_for_path_calls() > lookup_before,
        "warm delta path must lazily load prior changed extraction by path"
    );
    let stage = |name: &str| {
        let stages = body_res["timings"]["stages"].as_array().unwrap();
        let stage = stages.iter().find(|s| s["stage"] == name).unwrap();
        stage["seconds"].as_f64().unwrap()
    };
    assert!(stage("resolving") > 0.0, "{body_res}");
    assert!(stage("analyzing") > 0.0, "{body_res}");
    ws.assert_cold_parity("body-local-py");

    // 2. Line-moving edits across TypeScript, Rust, Python, and Go.
    let line_moving_cases: [(&str, &str, &str); 4] = [
        (
            "line-move-ts",
            "ts/lib.ts",
            "// line 1\n// line 2\n// line 3\n// line 4\nexport function compute(x: number): number {\n  return x + 1;\n}\n",
        ),
        (
            "line-move-rs",
            "rs/helper.rs",
            "// line 1\n// line 2\n// line 3\n// line 4\npub fn double(v: i32) -> i32 {\n    v * 2\n}\n",
        ),
        (
            "line-move-py",
            "py/lib.py",
            "# line 1\n# line 2\n# line 3\n# line 4\ndef helper(x):\n    return x + 2\n",
        ),
        (
            "line-move-go",
            "pkg/helper.go",
            "// line 1\n// line 2\n// line 3\n// line 4\npackage pkg\n\nfunc Helper(x int) int {\n\treturn x + 1\n}\n",
        ),
    ];

    for (label, rel_path, new_content) in line_moving_cases {
        let decoded_before = daemon.store().latest_extractions_rows_decoded();
        let delta_before = daemon.warm_cache().stats().delta_resolutions;
        ws.write(rel_path, new_content);
        let res = daemon
            .run_incremental_build(DaemonBuildRequest { full: false })
            .unwrap();
        assert_eq!(
            res["warm_cache_hit"],
            serde_json::json!(true),
            "[{label}] expected warm cache hit"
        );
        assert_eq!(
            res["delta_resolution"],
            serde_json::json!(true),
            "[{label}] line-moving edit must use warm delta resolution"
        );
        assert_eq!(
            res["incremental_analysis"],
            serde_json::json!(true),
            "[{label}] line-moving edit must use scoped incremental analysis"
        );
        assert_eq!(
            daemon.warm_cache().stats().delta_resolutions,
            delta_before + 1,
            "[{label}] delta_resolutions counter must increment"
        );
        assert_eq!(
            daemon.store().latest_extractions_rows_decoded(),
            decoded_before,
            "[{label}] line-moving edit must not decode full extraction corpus"
        );
        ws.assert_cold_parity(label);
    }
}

#[test]
fn warm_delta_parity_reexport_edit() {
    let ws = ParityWorkspace::new("reexport");
    ws.write(
        "leaf_a.ts",
        "export function target(): number { return 1; }\n",
    );
    ws.write(
        "leaf_b.ts",
        "export function target(): number { return 2; }\n",
    );
    ws.write("barrel.ts", "export { target } from './leaf_a';\n");
    ws.write(
        "consumer.ts",
        "import { target } from './barrel';\nexport function useIt(): number { return target(); }\n",
    );

    let daemon = ws.daemon();
    daemon
        .run_incremental_build(DaemonBuildRequest { full: true })
        .unwrap();

    // Repoint barrel re-export from leaf_a to leaf_b without touching consumer.ts.
    ws.write("barrel.ts", "export { target } from './leaf_b';\n");
    let res = daemon
        .run_incremental_build(DaemonBuildRequest { full: false })
        .unwrap();
    assert_eq!(res["warm_cache_hit"], serde_json::json!(true));
    // Verify consumer.ts now points at leaf_b.ts rather than leaf_a.ts.
    let edges = ws.store().latest_edges(0.0).unwrap();
    assert!(
        edges
            .iter()
            .any(|e| e.source_file == "consumer.ts" && e.target_file == "leaf_b.ts"),
        "re-export edit must retarget unedited consumer.ts to leaf_b.ts"
    );
    assert!(
        !edges
            .iter()
            .any(|e| e.source_file == "consumer.ts" && e.target_file == "leaf_a.ts"),
        "re-export edit must drop stale edge to leaf_a.ts"
    );
    ws.assert_cold_parity("reexport-edit");
}

#[test]
fn warm_delta_parity_go_incomplete_dir_change() {
    let ws = ParityWorkspace::new("go-incomplete");
    // Create a `.git` marker so `.gitignore` is honored by discovery.
    fs::create_dir_all(ws.root.join(".git")).unwrap();
    ws.write(".gitignore", "pkg/ignored_gen.go\n");
    ws.write("go.mod", "module example.com/incomplete\n\ngo 1.22\n");
    ws.write(
        "pkg/a.go",
        "package pkg\n\nfunc Alpha() int {\n\treturn 1\n}\n",
    );
    ws.write(
        "pkg/b.go",
        "package pkg\n\nfunc Beta() int {\n\treturn Alpha()\n}\n",
    );

    let daemon = ws.daemon();
    daemon
        .run_incremental_build(DaemonBuildRequest { full: true })
        .unwrap();

    // Add an ignored (unindexed) .go file in pkg/ so go_dirs_incomplete changes.
    ws.write(
        "pkg/ignored_gen.go",
        "package pkg\n\nfunc Hidden() int {\n\treturn 99\n}\n",
    );
    ws.write(
        "pkg/a.go",
        "package pkg\n\nfunc Alpha() int {\n\treturn Hidden()\n}\n",
    );
    let add_res = daemon
        .run_incremental_build(DaemonBuildRequest { full: false })
        .unwrap();
    assert_eq!(
        add_res["delta_resolution"],
        serde_json::json!(false),
        "Go incomplete dir change must fall back cleanly"
    );
    ws.assert_cold_parity("go-incomplete-added");

    // Remove the ignored .go file so pkg/ becomes complete again.
    ws.remove("pkg/ignored_gen.go");
    ws.write(
        "pkg/a.go",
        "package pkg\n\nfunc Alpha() int {\n\treturn 2\n}\n",
    );
    let rem_res = daemon
        .run_incremental_build(DaemonBuildRequest { full: false })
        .unwrap();
    assert_eq!(
        rem_res["delta_resolution"],
        serde_json::json!(false),
        "Go incomplete dir removal must fall back cleanly"
    );
    ws.assert_cold_parity("go-incomplete-removed");
}

#[test]
fn warm_delta_parity_file_deletion() {
    let ws = ParityWorkspace::new("deletion");
    ws.write("a.py", "def a():\n    return 1\n");
    ws.write("b.py", "from a import a\n\ndef b():\n    return a()\n");
    ws.write("c.py", "def c():\n    return 3\n");

    let daemon = ws.daemon();
    daemon
        .run_incremental_build(DaemonBuildRequest { full: true })
        .unwrap();

    ws.remove("c.py");
    let res = daemon
        .run_incremental_build(DaemonBuildRequest { full: false })
        .unwrap();
    assert_eq!(
        res["delta_resolution"],
        serde_json::json!(false),
        "file deletion must fall back cleanly"
    );
    assert_eq!(res["incremental_analysis"], serde_json::json!(false));
    ws.assert_cold_parity("file-deletion");
}

#[test]
fn warm_delta_parity_drain_pending_batch_line_moving_and_deletion() {
    let ws = ParityWorkspace::new("drain-batch");
    ws.write("lib.py", "def helper():\n    return 1\n");
    ws.write(
        "app.py",
        "from lib import helper\n\ndef main():\n    return helper()\n",
    );
    ws.write("extra.py", "def extra():\n    return 42\n");

    let daemon = ws.daemon();
    // Initial cold build via run_incremental_build populates warm cache.
    daemon
        .run_incremental_build(DaemonBuildRequest { full: true })
        .unwrap();

    // Queue a line-moving edit via watcher drain_pending_batch.
    ws.write(
        "lib.py",
        "# shifted 1\n# shifted 2\n# shifted 3\ndef helper():\n    return 2\n",
    );
    ws.enqueue("lib.py");
    let delta_before = daemon.warm_cache().stats().delta_resolutions;
    let inc_before = daemon.warm_cache().stats().incremental_analyses;
    let drained = daemon.drain_pending_batch().unwrap();
    assert!(drained > 0);
    assert_eq!(
        daemon.warm_cache().stats().delta_resolutions,
        delta_before + 1,
        "drain_pending_batch line-moving edit must use warm delta resolution"
    );
    assert_eq!(
        daemon.warm_cache().stats().incremental_analyses,
        inc_before + 1,
        "drain_pending_batch line-moving edit must use scoped incremental analysis"
    );
    ws.assert_cold_parity("drain-line-move");

    // Queue a deletion via watcher drain_pending_batch.
    ws.remove("extra.py");
    ws.enqueue("extra.py");
    let drained_del = daemon.drain_pending_batch().unwrap();
    assert!(drained_del > 0);
    ws.assert_cold_parity("drain-deletion");
}

/// `lib.py`, its importer and a warm daemon that has built both.
fn warm_two_file_daemon(label: &str) -> (ParityWorkspace, Daemon) {
    let ws = ParityWorkspace::new(label);
    ws.write("lib.py", "def helper():\n    return 1\n");
    ws.write(
        "app.py",
        "from lib import helper\n\ndef main():\n    return helper()\n",
    );
    let daemon = ws.daemon();
    daemon
        .run_incremental_build(DaemonBuildRequest { full: true })
        .unwrap();
    (ws, daemon)
}

/// An editor's temporary file is gone before its event is drained. The store
/// never held it, so there is nothing to resolve and no generation to write.
#[test]
fn drain_of_a_missing_never_indexed_path_keeps_the_generation() {
    let (ws, daemon) = warm_two_file_daemon("drain-missing");
    let generation = ws.store().latest_generation_id().unwrap();
    for missing in ["scratch.py", "scratch.py", "4913"] {
        ws.enqueue(missing);
        assert_eq!(daemon.drain_pending_batch().unwrap(), 1);
        assert_eq!(
            ws.store().latest_generation_id().unwrap(),
            generation,
            "[{missing}] must not write a generation"
        );
        let stats = daemon.warm_cache().stats();
        assert_eq!(stats.full_fallbacks, 0, "[{missing}]");
        assert_eq!(stats.entries, 1, "[{missing}] warm state must be kept");
    }
    ws.assert_cold_parity("drain-missing");
}

/// The usual shape of an atomic save: the edited file and its temporary.
#[test]
fn drain_of_an_edit_beside_a_missing_path_stays_on_the_delta_path() {
    let (ws, daemon) = warm_two_file_daemon("drain-edit-missing");
    let before = daemon.warm_cache().stats();
    ws.write("lib.py", "def helper():\n    return 2\n");
    ws.enqueue("lib.py");
    ws.enqueue("lib.py.tmp");
    assert_eq!(daemon.drain_pending_batch().unwrap(), 2);
    let after = daemon.warm_cache().stats();
    assert_eq!(after.delta_resolutions, before.delta_resolutions + 1);
    assert_eq!(after.full_fallbacks, before.full_fallbacks);
    ws.assert_cold_parity("drain-edit-missing");
}

/// A new over-limit file changes the inventory and no row: one generation
/// records it, with every indexed file kept, and touching it again writes none.
#[test]
fn drain_of_an_over_limit_file_records_it_once_and_keeps_every_file() {
    let (ws, daemon) = warm_two_file_daemon("drain-over-limit");
    let store = ws.store();
    let before = store.latest_generation_id().unwrap();
    let files = store.latest_indexed_file_paths().unwrap();
    let size = usize::try_from(devmap_extract::MAX_SOURCE_BYTES).unwrap() + 1;
    ws.write("big.py", &"#".repeat(size));

    ws.enqueue("big.py");
    assert_eq!(daemon.drain_pending_batch().unwrap(), 1);
    let recorded = store.latest_generation_id().unwrap();
    assert_ne!(recorded, before, "the new inventory row needs a generation");
    let assert_recorded = || {
        assert_eq!(store.latest_indexed_file_paths().unwrap(), files);
        let over_limit = store.latest_discovery_inventory().unwrap().over_limit;
        let paths: Vec<&str> = over_limit.iter().map(|row| row.path.as_str()).collect();
        assert_eq!(paths, ["big.py"]);
    };
    assert_recorded();
    ws.assert_cold_parity("drain-over-limit");

    ws.enqueue("big.py");
    assert_eq!(daemon.drain_pending_batch().unwrap(), 1);
    assert_eq!(store.latest_generation_id().unwrap(), recorded);
    assert_recorded();
}

/// A Go file the index never held still decides an answer: while it is in the
/// package directory, "the one method of this name" is not proven. Its removal
/// changes no row and no inventory, and must still resolve again.
fn removed_unindexed_go_file_resolves_again(label: &str, restart: bool) {
    let ws = ParityWorkspace::new(label);
    fs::create_dir_all(ws.root.join(".git")).unwrap();
    ws.write(".gitignore", "api/hidden.go\n");
    ws.write("go.mod", "module example.com/hidden\n\ngo 1.22\n");
    ws.write(
        "api/job.go",
        "package api\n\ntype Job struct{}\n\nfunc (j *Job) recordEvent(e int) {}\n",
    );
    ws.write(
        "api/handler.go",
        "package api\n\nfunc Cancel(id string) {\n\tif job, ok := lookupJob(id); ok {\n\t\tjob.recordEvent(7)\n\t}\n}\n",
    );
    ws.write("api/hidden.go", "package api\n");
    let mut daemon = ws.daemon();
    daemon
        .run_incremental_build(DaemonBuildRequest { full: true })
        .unwrap();
    let edges = ws.store().latest_edges_for_test().unwrap().len();
    if restart {
        daemon = ws.daemon();
    }

    ws.remove("api/hidden.go");
    ws.enqueue("api/hidden.go");
    assert_eq!(daemon.drain_pending_batch().unwrap(), 1);
    assert!(
        ws.store().latest_edges_for_test().unwrap().len() > edges,
        "[{label}] the complete package proves the call"
    );
    ws.assert_cold_parity(label);

    // Settled: the same event again has nothing left to say.
    let generation = ws.store().latest_generation_id().unwrap();
    ws.enqueue("api/hidden.go");
    assert_eq!(daemon.drain_pending_batch().unwrap(), 1);
    assert_eq!(ws.store().latest_generation_id().unwrap(), generation);
}

#[test]
fn drain_of_a_removed_unindexed_go_file_resolves_again() {
    removed_unindexed_go_file_resolves_again("drain-go-hidden", false);
}

/// The same with no warm state to compare the directories against.
#[test]
fn cold_drain_of_a_removed_unindexed_go_file_resolves_again() {
    removed_unindexed_go_file_resolves_again("drain-go-hidden-cold", true);
}

/// One batch with an edit, a new over-limit file and a missing path, then the
/// over-limit file shrunk to a source: every step agrees with a cold build.
#[test]
fn drain_of_an_edit_beside_an_over_limit_file_matches_a_cold_build() {
    let (ws, daemon) = warm_two_file_daemon("drain-mixed");
    let size = usize::try_from(devmap_extract::MAX_SOURCE_BYTES).unwrap() + 1;
    ws.write("big.py", &"#".repeat(size));
    ws.write("lib.py", "\ndef helper():\n    return 2\n");
    for path in ["big.py", "lib.py", "gone.py"] {
        ws.enqueue(path);
    }
    assert_eq!(daemon.drain_pending_batch().unwrap(), 3);
    let over_limit = ws.store().latest_discovery_inventory().unwrap().over_limit;
    assert_eq!(over_limit.len(), 1);
    ws.assert_cold_parity("drain-mixed");

    ws.write(
        "big.py",
        "from lib import helper\n\ndef big():\n    return helper()\n",
    );
    ws.enqueue("big.py");
    ws.enqueue("gone.py");
    assert_eq!(daemon.drain_pending_batch().unwrap(), 2);
    let over_limit = ws.store().latest_discovery_inventory().unwrap().over_limit;
    assert!(over_limit.is_empty());
    ws.assert_cold_parity("drain-mixed-shrunk");

    ws.write("big.py", &"#".repeat(size));
    ws.enqueue("big.py");
    assert_eq!(daemon.drain_pending_batch().unwrap(), 1);
    assert_eq!(ws.store().latest_indexed_file_paths().unwrap().len(), 2);
    ws.assert_cold_parity("drain-mixed-grown");
}

fn strip_volatile_json(val: &mut serde_json::Value) {
    match val {
        serde_json::Value::Object(map) => {
            map.remove("generation_id");
            map.remove("timings");
            if let Some(serde_json::Value::Object(repo)) = map.get_mut("repository") {
                repo.remove("store");
            }
            for v in map.values_mut() {
                strip_volatile_json(v);
            }
        }
        serde_json::Value::Array(arr) => {
            for v in arr.iter_mut() {
                strip_volatile_json(v);
            }
        }
        _ => {}
    }
}

fn canonical_json<T: serde::Serialize>(value: &T) -> serde_json::Value {
    let mut val = serde_json::to_value(value).unwrap();
    strip_volatile_json(&mut val);
    val
}

fn call_mcp_tools(
    db_path: &Path,
    store: Store,
    calls: &[(&str, serde_json::Value)],
) -> Vec<(String, serde_json::Value)> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut input = String::new();
        for (idx, (tool_name, args)) in calls.iter().enumerate() {
            let req = serde_json::json!({
                "jsonrpc": "2.0",
                "id": idx + 1,
                "method": "tools/call",
                "params": {
                    "name": tool_name,
                    "arguments": args,
                }
            });
            input.push_str(&serde_json::to_string(&req).unwrap());
            input.push('\n');
        }
        let slot = std::sync::Arc::new(devmap_serve::StoreSlot::ready(
            db_path.to_path_buf(),
            std::sync::Arc::new(store),
        ));
        let reader = tokio::io::BufReader::new(std::io::Cursor::new(input.into_bytes()));
        let (server_out, mut client_out) = tokio::io::duplex(256 * 1024);
        let serve_task = tokio::spawn(async move {
            devmap_serve::mcp::serve_streams(slot, reader, server_out)
                .await
                .unwrap();
        });
        let mut output: Vec<u8> = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut client_out, &mut output)
            .await
            .unwrap();
        serve_task.await.unwrap();
        let text = String::from_utf8(output).unwrap();
        let mut by_id: std::collections::BTreeMap<u64, serde_json::Value> =
            std::collections::BTreeMap::new();
        for line in text.lines() {
            let val: serde_json::Value = serde_json::from_str(line).unwrap();
            let id = val["id"].as_u64().expect("json-rpc response id");
            let mut sc = val["result"]["structuredContent"].clone();
            strip_volatile_json(&mut sc);
            by_id.insert(id, sc);
        }
        calls
            .iter()
            .enumerate()
            .map(|(idx, (tool_name, _))| {
                let sc = by_id
                    .remove(&((idx + 1) as u64))
                    .expect("missing MCP response for id");
                ((*tool_name).to_string(), sc)
            })
            .collect()
    })
}

/// Regression test for file-partitioned warm resolution state, O(affected)
/// warm-state byte accounting, and scoped daemon persistence on both
/// `run_incremental_build` and `drain_pending_batch`.
///
/// Fails before the fix because:
/// 1. `daemon.rs` omitted `set_trust_affected_resolution_scope(true)` and
///    `set_scoped_resolution_slice(true)`, leaving `scoped_digests == false`.
/// 2. `WarmWorkspaceCache::retain` always ran synchronous full-heap `measure()`,
///    incrementing `full_measures` on every warm delta edit.
#[test]
fn warm_delta_scoped_persist_o_affected_measure_and_full_query_parity() {
    let ws = ParityWorkspace::new("scoped-persist-query-parity");

    ws.write(
        "src/math.ts",
        "export function add(a: number, b: number): number {\n  return a + b;\n}\n\nexport function unusedHelper(): number {\n  return 99;\n}\n",
    );
    ws.write(
        "src/service.ts",
        "import { add } from './math';\nexport function computeTotal(x: number): number {\n  return add(x, 10);\n}\n",
    );
    ws.write(
        "src/app.ts",
        "import { computeTotal } from './service';\nexport function main(): number {\n  return computeTotal(5);\n}\n",
    );

    let daemon = ws.daemon();
    let cold = daemon
        .run_incremental_build(DaemonBuildRequest { full: true })
        .unwrap();
    assert_eq!(cold["warm_cache_hit"], serde_json::json!(false));
    let stats_after_cold = daemon.warm_cache().stats();
    assert_eq!(
        stats_after_cold.full_measures, 1,
        "initial cold build must run one full heap measurement"
    );

    // 1. Line-moving edit via `run_incremental_build`: must use scoped
    //    persistence digests and O(affected) size update (zero full_measures).
    ws.write(
        "src/math.ts",
        "// shifted 1\n// shifted 2\nexport function add(a: number, b: number): number {\n  return a + b;\n}\n\nexport function unusedHelper(): number {\n  return 99;\n}\n",
    );
    let inc = daemon
        .run_incremental_build(DaemonBuildRequest { full: false })
        .unwrap();
    assert_eq!(inc["warm_cache_hit"], serde_json::json!(true));
    assert_eq!(inc["delta_resolution"], serde_json::json!(true));
    assert_eq!(inc["incremental_analysis"], serde_json::json!(true));
    let persist_stats = daemon
        .store()
        .last_persist_stats()
        .expect("persist stats recorded");
    assert!(
        persist_stats.scoped_digests,
        "run_incremental_build warm delta must use scoped_digests fast path: {persist_stats:?}"
    );
    let stats_after_inc = daemon.warm_cache().stats();
    assert_eq!(
        stats_after_inc.full_measures, stats_after_cold.full_measures,
        "warm delta edit must not run full-heap serde measurement"
    );
    assert_eq!(
        stats_after_inc.incremental_size_updates,
        stats_after_cold.incremental_size_updates + 1,
        "warm delta edit must record an O(affected) incremental size update"
    );

    // 2. Line-moving edit via `drain_pending_batch`: must also use scoped
    //    persistence digests and O(affected) size update.
    ws.write(
        "src/math.ts",
        "// shifted 1\n// shifted 2\n// shifted 3\nexport function add(a: number, b: number): number {\n  return a + b;\n}\n\nexport function unusedHelper(): number {\n  return 99;\n}\n",
    );
    ws.enqueue("src/math.ts");
    assert!(daemon.drain_pending_batch().unwrap() > 0);
    let drain_persist_stats = daemon
        .store()
        .last_persist_stats()
        .expect("drain persist stats recorded");
    assert!(
        drain_persist_stats.scoped_digests,
        "drain_pending_batch warm delta must use scoped_digests fast path: {drain_persist_stats:?}"
    );
    let stats_after_drain = daemon.warm_cache().stats();
    assert_eq!(
        stats_after_drain.full_measures, stats_after_inc.full_measures,
        "drain_pending_batch warm delta must not run full-heap serde measurement"
    );
    assert_eq!(
        stats_after_drain.incremental_size_updates,
        stats_after_inc.incremental_size_updates + 1,
        "drain_pending_batch warm delta must record an O(affected) incremental size update"
    );

    // 3. Byte-for-byte store parity + graph/analysis/architecture/MCP query parity
    //    against a fresh cold build.
    ws.assert_cold_parity("scoped-persist-query-parity");

    let cold_dir = tmp_dir("cold-query-parity");
    let cold_root = cold_dir.join("repo");
    copy_dir_all(&ws.root, &cold_root);
    let cold_db = cold_dir.join("devmap.sqlite");
    let cold_daemon = Daemon::new(Store::open(&cold_db).unwrap(), cold_root.clone());
    cold_daemon
        .run_incremental_build(DaemonBuildRequest { full: true })
        .unwrap();

    // Direct StoreQueryEngine parity (explore, impact, dead_symbols).
    let warm_store = ws.store();
    let cold_store = Store::open(&cold_db).unwrap();
    let warm_engine = devmap_query::StoreQueryEngine::new(&warm_store);
    let cold_engine = devmap_query::StoreQueryEngine::new(&cold_store);
    let req_str = |q: &str| devmap_query::Request {
        query: q.to_string(),
        token_budget: 100_000,
        min_confidence: 0.0,
        max_depth: 5,
    };

    let warm_explore = warm_engine.explore("add", 10, 100_000, 0.0, 5).unwrap();
    let cold_explore = cold_engine.explore("add", 10, 100_000, 0.0, 5).unwrap();
    assert_eq!(
        canonical_json(&warm_explore),
        canonical_json(&cold_explore),
        "explore query must match cold build"
    );

    let warm_impact = warm_engine.impact(req_str("add")).unwrap();
    let cold_impact = cold_engine.impact(req_str("add")).unwrap();
    assert_eq!(
        canonical_json(&warm_impact),
        canonical_json(&cold_impact),
        "impact query must match cold build"
    );

    let warm_dead = warm_engine.dead_symbols(100_000).unwrap();
    let cold_dead = cold_engine.dead_symbols(100_000).unwrap();
    assert_eq!(
        canonical_json(&warm_dead),
        canonical_json(&cold_dead),
        "dead_symbols query must match cold build"
    );

    // MCP tool parity across graph, analysis, and architecture tools.
    let mcp_calls = [
        ("devmap_explore", serde_json::json!({ "symbol": "add" })),
        ("devmap_impact", serde_json::json!({ "symbol": "add" })),
        ("devmap_dead_symbols", serde_json::json!({})),
        ("devmap_architecture", serde_json::json!({})),
    ];
    let warm_mcp = call_mcp_tools(&ws.db, ws.store(), &mcp_calls);
    let cold_mcp = call_mcp_tools(&cold_db, Store::open(&cold_db).unwrap(), &mcp_calls);
    for ((tool, warm_ans), (_, cold_ans)) in warm_mcp.iter().zip(cold_mcp.iter()) {
        assert_eq!(
            warm_ans, cold_ans,
            "MCP tool {tool} response must match cold build"
        );
    }

    let _ = fs::remove_dir_all(&cold_dir);
}
