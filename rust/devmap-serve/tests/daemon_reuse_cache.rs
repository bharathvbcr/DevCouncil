//! Daemon resolution-reuse sharing tests.
//!
//! Pins that `Daemon::drain_pending_batch` shares the per-file resolution reuse
//! cache with `devmap-cli` via `devmap_store::reuse_cache`:
//!
//! 1. An initial drain writes per-file reuse blobs and binds `generation.json`
//!    to the newly committed generation.
//! 2. A subsequent drain after editing a single unrelated file reuses the
//!    cached blobs for unchanged files, updates `generation.json` to the new
//!    generation, and leaves the store with the exact same edges as a fresh
//!    cold drain.
//! 3. After a daemon drain, `devmap_store::reuse_cache::load_resolution_reuse`
//!    sees a bound cache ready for the next CLI build or daemon drain.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_resolve::{ResolutionLimits, Resolver};
use devmap_serve::Daemon;
use devmap_store::reuse_cache::{
    check_reuse_binding, load_resolution_reuse, reuse_binding_path, reuse_dir, ChangedFileState,
};
use devmap_store::Store;

fn tmp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-daemon-reuse-{label}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

struct Fixture {
    dir: PathBuf,
    root: PathBuf,
    db: PathBuf,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let dir = tmp_dir(label);
        let root = dir.join("repo");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("lib.py"), "def helper():\n    return 1\n").unwrap();
        fs::write(
            root.join("app.py"),
            "from lib import helper\n\n\ndef main():\n    return helper()\n",
        )
        .unwrap();
        fs::write(root.join("other.py"), "def g():\n    return 1\n").unwrap();
        fs::write(root.join("z.py"), "def z():\n    return 1\n").unwrap();
        Self {
            db: dir.join("devmap.sqlite"),
            root,
            dir,
        }
    }

    fn daemon(&self) -> Daemon {
        Daemon::new(Store::open(&self.db).unwrap(), self.root.clone())
    }

    fn store(&self) -> Store {
        Store::open(&self.db).unwrap()
    }

    fn enqueue(&self, file: &str) {
        self.store()
            .enqueue_pending_paths(&[self.root.join(file).to_string_lossy().into_owned()])
            .unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn daemon_drain_persists_and_reuses_resolution_cache_across_incremental_edits() {
    let fixture = Fixture::new("incremental");
    for file in ["lib.py", "app.py", "other.py", "z.py"] {
        fixture.enqueue(file);
    }
    assert_eq!(fixture.daemon().drain_pending_batch().unwrap(), 4);

    let store = fixture.store();
    let gen1 = store.latest_generation_id().unwrap().unwrap();
    let cache_dir = reuse_dir(&fixture.root);
    assert!(
        reuse_binding_path(&cache_dir).exists(),
        "initial daemon drain must bind generation.json in the reuse cache"
    );
    assert!(
        check_reuse_binding(&cache_dir, &store).is_ok(),
        "reuse cache must be bound to the committed generation after initial drain: {:?}",
        check_reuse_binding(&cache_dir, &store)
    );

    // Edit an unrelated file and drain again.
    fs::write(fixture.root.join("z.py"), "def z():\n    return 2\n").unwrap();
    fixture.enqueue("z.py");
    assert_eq!(fixture.daemon().drain_pending_batch().unwrap(), 1);

    let gen2 = store.latest_generation_id().unwrap().unwrap();
    assert!(gen2 > gen1, "second drain must commit a new generation");
    assert!(
        check_reuse_binding(&cache_dir, &store).is_ok(),
        "reuse cache must be rebound to the new generation after incremental drain: {:?}",
        check_reuse_binding(&cache_dir, &store)
    );

    // A subsequent CLI build / daemon drain loading the reuse cache when
    // `z.py` is affected must find the other 3 unchanged files warm in the cache.
    let extractions = store.latest_extractions().unwrap();
    // Cached blobs are also validated against the recorded resolver index
    // dependencies, so the check needs the indexes this tree builds.
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let change_state = ChangedFileState {
        changed: BTreeSet::from(["z.py".to_string()]),
        can_reuse: true,
        can_narrow_write: true,
    };
    let loaded = load_resolution_reuse(
        &fixture.root,
        &store,
        &resolver,
        &extractions,
        Some(&change_state),
        false,
        false,
        false,
        &ResolutionLimits::default(),
    )
    .unwrap();
    assert_eq!(
        loaded.files.len(),
        3,
        "all 3 unaffected files must be warm in the reuse cache after daemon drain, diagnostics: {:?}",
        loaded.diagnostics
    );
    assert!(
        loaded.diagnostics.is_empty(),
        "unexpected reuse diagnostics after daemon drain: {:?}",
        loaded.diagnostics
    );

    // Graph parity: compare against a fresh cold daemon drain of the exact same tree.
    let cold = Fixture::new("cold");
    fs::write(cold.root.join("z.py"), "def z():\n    return 2\n").unwrap();
    for file in ["lib.py", "app.py", "other.py", "z.py"] {
        cold.enqueue(file);
    }
    assert_eq!(cold.daemon().drain_pending_batch().unwrap(), 4);
    assert_eq!(
        store.latest_edges_for_test().unwrap(),
        cold.store().latest_edges_for_test().unwrap(),
        "incremental daemon drain with reuse must produce identical edges to a cold drain"
    );
}

#[test]
fn warm_daemon_reuses_workspace_state_and_incremental_analysis() {
    let fixture = Fixture::new("warm-inc");
    let daemon = fixture.daemon();

    // 1. Initial full build warms the workspace cache.
    let cold_json = daemon
        .run_incremental_build(devmap_serve::DaemonBuildRequest { full: true })
        .unwrap();
    assert_eq!(cold_json["warm_daemon"], serde_json::json!(true));
    assert_eq!(cold_json["warm_cache_hit"], serde_json::json!(false));
    assert_eq!(daemon.warm_cache().stats().entries, 1);

    // 2. Local edit on z.py hits the warm cache and runs incremental analysis.
    fs::write(
        fixture.root.join("z.py"),
        "def z():\n    return 2\n# warm edit\n",
    )
    .unwrap();
    let inc_json = daemon
        .run_incremental_build(devmap_serve::DaemonBuildRequest { full: false })
        .unwrap();
    assert_eq!(inc_json["warm_daemon"], serde_json::json!(true));
    assert_eq!(inc_json["warm_cache_hit"], serde_json::json!(true));
    assert_eq!(inc_json["incremental_analysis"], serde_json::json!(true));
    let stats = daemon.warm_cache().stats();
    assert!(stats.hits >= 1, "expected warm cache hit, stats={stats:?}");
    assert!(
        stats.incremental_analyses >= 1,
        "expected incremental analysis, stats={stats:?}"
    );

    // 3. Full parity with a fresh cold daemon on the identical tree.
    let cold_fixture = Fixture::new("warm-inc-cold");
    fs::write(
        cold_fixture.root.join("z.py"),
        "def z():\n    return 2\n# warm edit\n",
    )
    .unwrap();
    let cold_daemon = cold_fixture.daemon();
    cold_daemon
        .run_incremental_build(devmap_serve::DaemonBuildRequest { full: true })
        .unwrap();

    let warm_store = fixture.store();
    let cold_store = cold_fixture.store();
    assert_eq!(
        warm_store.latest_edges_for_test().unwrap(),
        cold_store.latest_edges_for_test().unwrap(),
        "warm incremental build edges must match cold build"
    );
    assert_eq!(
        serde_json::to_string(&warm_store.latest_analysis().unwrap()).unwrap(),
        serde_json::to_string(&cold_store.latest_analysis().unwrap()).unwrap(),
        "warm incremental build analysis must match cold build"
    );

    // 4. --full request inside warm daemon falls back cleanly to full analysis.
    let full_json = daemon
        .run_incremental_build(devmap_serve::DaemonBuildRequest { full: true })
        .unwrap();
    assert_eq!(full_json["incremental_analysis"], serde_json::json!(false));
    assert!(daemon.warm_cache().stats().full_fallbacks >= 1);

    // 5. Manifest change triggers full fallback cleanly.
    fs::write(
        fixture.root.join("pyproject.toml"),
        "[project]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        fixture.root.join("z.py"),
        "def z():\n    return 3\n# after manifest\n",
    )
    .unwrap();
    let manifest_json = daemon
        .run_incremental_build(devmap_serve::DaemonBuildRequest { full: false })
        .unwrap();
    assert_eq!(
        manifest_json["incremental_analysis"],
        serde_json::json!(false),
        "manifest change must fall back to full analysis"
    );
}

/// An edit can change what another file reaches and nothing in the edited file
/// itself. The warm analysis has to say what a cold one says of the new edges.
#[test]
fn a_warm_analysis_follows_the_files_that_were_resolved_again() {
    let write = |fixture: &Fixture, returned: &str| {
        for (name, source) in [
            (
                "models.ts",
                "export class Alpha {\n  run() { return 1; }\n}\n".to_string(),
            ),
            (
                "factory.ts",
                format!("import {{ Alpha }} from './models';\nexport function make(): {returned} {{\n  return new Alpha();\n}}\n"),
            ),
            (
                "caller.ts",
                "import { make } from './factory';\nexport function go() {\n  const x = make();\n  return x.run();\n}\n".to_string(),
            ),
        ] {
            fs::write(fixture.root.join(name), source).unwrap();
        }
    };
    let full = || devmap_serve::DaemonBuildRequest { full: true };
    // The rows come in no order, and a warm build writes them in another one.
    let said = |store: &Store| {
        let analysis = serde_json::to_value(store.latest_analysis().unwrap()).unwrap();
        let dead = analysis["dead_symbols"].as_array().unwrap();
        let mut said = [
            store.latest_edges_for_test().unwrap(),
            dead.iter().map(|symbol| symbol.to_string()).collect(),
            vec![analysis["resolution_rate"].to_string()],
        ];
        said.iter_mut()
            .for_each(|rows: &mut Vec<String>| rows.sort());
        said
    };
    // Every row counts as often as it is there.
    let only_in = |rows: &[String], others: &[String]| {
        let mut others = others.to_vec();
        let mut only = rows.to_vec();
        only.retain(|row| match others.iter().position(|other| other == row) {
            Some(at) => {
                others.swap_remove(at);
                false
            }
            None => true,
        });
        only
    };
    let mut wrong = Vec::new();
    for (before, after) in [("Alpha | string", "Alpha"), ("Alpha", "Alpha | string")] {
        for drained in [false, true] {
            let warm = Fixture::new("warm-reach");
            write(&warm, before);
            let daemon = warm.daemon();
            daemon.run_incremental_build(full()).unwrap();
            let first = said(&warm.store());

            write(&warm, after);
            if drained {
                warm.enqueue("factory.ts");
                assert_eq!(daemon.drain_pending_batch().unwrap(), 1);
            } else {
                daemon
                    .run_incremental_build(devmap_serve::DaemonBuildRequest { full: false })
                    .unwrap();
            }
            assert!(daemon.warm_cache().stats().hits >= 1, "premise: warm");

            let cold = Fixture::new("cold-reach");
            write(&cold, after);
            cold.daemon().run_incremental_build(full()).unwrap();
            let (warm, cold) = (said(&warm.store()), said(&cold.store()));
            assert_ne!(first[0], cold[0], "premise: the edges differ");
            assert_ne!(first[1], cold[1], "premise: the dead symbols differ");
            for (what, (warm, cold)) in ["edges", "dead symbols", "resolution rate"]
                .into_iter()
                .zip(warm.iter().zip(&cold))
            {
                if warm != cold {
                    wrong.push(format!(
                        "{what}, {before} to {after}, drained: {drained}: only warm {:?}, only cold {:?}",
                        only_in(warm, cold),
                        only_in(cold, warm)
                    ));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "stale after: {wrong:#?}");
}

#[test]
fn warm_daemon_enforces_memory_cap_and_idle_eviction() {
    // 1. Tight memory cap (1 byte) refuses retention and counts eviction.
    let capped = Fixture::new("warm-cap");
    let capped_daemon = capped.daemon().with_warm_state_memory_cap(1);
    capped_daemon
        .run_incremental_build(devmap_serve::DaemonBuildRequest { full: true })
        .unwrap();
    let cap_stats = capped_daemon.warm_cache().stats();
    assert_eq!(cap_stats.entries, 0, "oversized entry must not be retained");
    assert!(
        cap_stats.memory_cap_evictions >= 1,
        "expected memory_cap_evictions >= 1, got {cap_stats:?}"
    );

    // 2. Idle timeout evicts warm state once idle period elapses.
    let idle = Fixture::new("warm-idle");
    let idle_daemon = idle
        .daemon()
        .with_warm_state_idle_timeout(std::time::Duration::from_millis(25));
    idle_daemon
        .run_incremental_build(devmap_serve::DaemonBuildRequest { full: true })
        .unwrap();
    assert_eq!(idle_daemon.warm_cache().stats().entries, 1);
    std::thread::sleep(std::time::Duration::from_millis(40));
    let evicted = idle_daemon.warm_cache().evict_idle();
    assert_eq!(evicted, 1, "idle warm state must be evicted after timeout");
    assert_eq!(idle_daemon.warm_cache().stats().entries, 0);
    assert!(idle_daemon.warm_cache().stats().idle_evictions >= 1);
}

/// Everything a generation says about the graph, in a form two stores of the
/// same tree must agree on byte for byte.
fn graph(store: &Store) -> Vec<(&'static str, String)> {
    let generation = store.latest_generation_id().unwrap().unwrap();
    let paths: Vec<String> = store.latest_file_hashes().unwrap().into_keys().collect();
    let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
    let mut edges = store.latest_edges_for_test().unwrap();
    edges.sort();
    vec![
        ("edges", format!("{edges:#?}")),
        (
            "analysis",
            serde_json::to_string_pretty(&store.latest_analysis().unwrap()).unwrap(),
        ),
        (
            "god nodes",
            format!(
                "{:#?}",
                store
                    .precomputed_god_nodes(generation, None, None, true)
                    .unwrap()
            ),
        ),
        (
            "file coupling",
            format!(
                "{:#?}",
                store
                    .precomputed_file_coupling_for_paths(generation, &paths)
                    .unwrap()
            ),
        ),
    ]
}

/// Drain (or build) `before`, then an unrelated edit so that the warm entry is
/// the product of an incremental step, then `edits` one at a time, and compare
/// each step with a cold build of the same tree.
fn assert_warm_steps_equal_cold(label: &str, before: &[(&str, &str)], edits: &[(&str, &str)]) {
    for through_build in [false, true] {
        let warm = Fixture::new(label);
        let write = |fixture: &Fixture, files: &[(&str, &str)]| {
            for (path, text) in files {
                let path = fixture.root.join(path);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, text).unwrap();
            }
        };
        write(&warm, before);
        let daemon = warm.daemon();
        let mut tree: Vec<(&str, &str)> = before.to_vec();
        daemon
            .run_incremental_build(devmap_serve::DaemonBuildRequest { full: true })
            .unwrap();
        for (step, edit) in [("z.py", "def z():\n    return 5\n")]
            .iter()
            .chain(edits)
            .enumerate()
        {
            write(&warm, &[*edit]);
            tree.retain(|(path, _)| *path != edit.0);
            tree.push(*edit);
            if through_build {
                daemon
                    .run_incremental_build(devmap_serve::DaemonBuildRequest { full: false })
                    .unwrap();
            } else {
                warm.enqueue(edit.0);
                assert_eq!(daemon.drain_pending_batch().unwrap(), 1);
            }
            let cold = Fixture::new(label);
            write(&cold, &tree);
            cold.daemon()
                .run_incremental_build(devmap_serve::DaemonBuildRequest { full: true })
                .unwrap();
            for ((what, warm), (_, cold)) in graph(&warm.store()).iter().zip(graph(&cold.store())) {
                assert_eq!(
                    *warm, cold,
                    "{label}: {what} after step {step} ({}), through_build={through_build}",
                    edit.0
                );
            }
        }
        assert!(daemon.warm_cache().stats().hits as usize >= edits.len());
    }
}

const RUST_TYPES: &str = "pub struct A;\nimpl A { pub fn hit(&self) {} }\n\
                          pub struct B;\nimpl B { pub fn hit(&self) {} }\n";

/// The type of a field, or of what a container holds, is no symbol, import or
/// export of its file, and the calls it decides are in other files. The warm
/// daemon kept its old index across such an edit and stored `u1 -> A.hit`.
#[test]
fn a_warm_daemon_follows_a_changed_field_type_into_unedited_callers() {
    let user = "use crate::h::H;\npub fn u1(h: &H) { h.a.hit(); }\n\
                pub fn u2(h: &H) { h.l[0].hit(); }\n";
    assert_warm_steps_equal_cold(
        "warm-rs-field",
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"x\"\nversion = \"0.1.0\"\n",
            ),
            ("src/lib.rs", "pub mod t;\npub mod h;\npub mod u;\n"),
            ("src/t.rs", RUST_TYPES),
            (
                "src/h.rs",
                "use crate::t::*;\npub struct H { pub a: A, pub l: Vec<A> }\n",
            ),
            ("src/u.rs", user),
        ],
        &[
            (
                "src/h.rs",
                "use crate::t::*;\npub struct H { pub a: B, pub l: Vec<A> }\n",
            ),
            (
                "src/h.rs",
                "use crate::t::*;\npub struct H { pub a: B, pub l: Vec<B> }\n",
            ),
        ],
    );
    let ts_user = "import { H } from './h';\nexport function u1(h: H) { h.a.hit(); }\n";
    assert_warm_steps_equal_cold(
        "warm-ts-field",
        &[
            (
                "t.ts",
                "export class A { hit() {} }\nexport class B { hit() {} }\n",
            ),
            (
                "h.ts",
                "import { A, B } from './t';\nexport class H { a: A; }\n",
            ),
            ("u.ts", ts_user),
        ],
        &[(
            "h.ts",
            "import { A, B } from './t';\nexport class H { a: B; }\n",
        )],
    );
    let go_types = "package p\n\ntype A struct{}\n\nfunc (a A) Hit() {}\n\n\
                    type B struct{}\n\nfunc (b B) Hit() {}\n";
    assert_warm_steps_equal_cold(
        "warm-go-field",
        &[
            ("go.mod", "module ex.com/p\n\ngo 1.22\n"),
            ("t.go", go_types),
            ("h.go", "package p\n\ntype H struct{ F A }\n"),
            ("u.go", "package p\n\nfunc U1(h H) { h.F.Hit() }\n"),
        ],
        &[("h.go", "package p\n\ntype H struct{ F B }\n")],
    );
}

/// A macro that starts to declare a name changes how a glob importer of the
/// file reads that name.
#[test]
fn a_warm_daemon_follows_a_macro_that_starts_to_declare_a_name() {
    let lib = "#[macro_use]\nmod mac;\npub mod t;\npub mod g;\n";
    assert_warm_steps_equal_cold(
        "warm-rs-macro",
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"x\"\nversion = \"0.1.0\"\n",
            ),
            ("src/lib.rs", lib),
            (
                "src/mac.rs",
                "macro_rules! say { ($($t:tt)*) => { println!($($t)*) } }\n",
            ),
            ("src/t.rs", "pub fn other() {}\n"),
            (
                "src/g.rs",
                "use crate::t::*;\npub fn g1() { say!(\"x\"); loc(); }\nfn loc() {}\n",
            ),
        ],
        &[(
            "src/mac.rs",
            "macro_rules! say { ($($t:tt)*) => { fn loc() {} } }\n",
        )],
    );
}

/// A file can leave the index without being deleted, by growing past the size
/// limit, and come back; one can appear; and one can be indexed that has no code.
#[test]
fn a_warm_daemon_follows_files_into_and_out_of_the_index() {
    let grown = format!(
        "def thing():\n    return 1\n{}",
        "# filler filler filler filler filler\n".repeat(40_000)
    );
    assert_warm_steps_equal_cold(
        "warm-index-members",
        &[
            ("p/__init__.py", ""),
            ("p/a.py", "def thing():\n    return 1\n"),
            (
                "p/u.py",
                "from p.a import thing\n\ndef u1():\n    return thing()\n",
            ),
        ],
        &[
            ("p/a.py", &grown),
            ("p/a.py", "def thing():\n    return 2\n"),
            (
                "p/new.py",
                "from p.a import thing\n\ndef n1():\n    return thing()\n",
            ),
            ("p/new.py", ""),
            ("notes.md", "# Notes\n\nSee `p/a.py`.\n"),
            ("p/data.json", "{\"a\": 1}\n"),
            ("p/broken.py", "def (:\n  return\n"),
        ],
    );
}

/// Pointing a re-export at another module moves edges between two files nobody
/// edited. The warm daemon stored the new edges with the old god nodes and file
/// coupling, which both still credited `p/a.py`.
#[test]
fn a_warm_daemon_recounts_edges_that_moved_between_unedited_files() {
    assert_warm_steps_equal_cold(
        "warm-py-reexport",
        &[
            ("p/__init__.py", "from .a import thing\n"),
            ("p/a.py", "def thing():\n    return 1\n"),
            ("p/b.py", "def thing():\n    return 2\n"),
            (
                "p/u.py",
                "from p import thing\n\ndef u1():\n    return thing()\n",
            ),
        ],
        &[
            ("p/__init__.py", "from .b import thing\n"),
            ("p/__init__.py", "from .b import thing\nx = 1\n"),
            ("p/__init__.py", "from .a import thing\n"),
        ],
    );
}

/// Forty files declare `leaf`, so binding the one call to it charges the
/// budget for each of them.
const CHARGING: &str = "caller.py";

fn charging_files() -> Vec<(String, String)> {
    let mut files: Vec<(String, String)> = (0..40)
        .map(|i| (format!("p{i}.py"), "def leaf():\n    pass\n".to_string()))
        .collect();
    files.push((CHARGING.to_string(), "def run():\n    leaf()\n".to_string()));
    files
}

/// A build that takes files from an earlier one does not charge them, so the
/// warm entry must keep the sum: the next edit is measured against it.
#[test]
fn a_warm_entry_keeps_what_the_whole_tree_was_charged() {
    for through_build in [false, true] {
        let fixture = Fixture::new("charge");
        for (path, text) in charging_files() {
            fs::write(fixture.root.join(path), text).unwrap();
        }
        let daemon = fixture.daemon();
        let charged = || {
            let generation = fixture.store().latest_generation_id().unwrap().unwrap();
            let entry = daemon
                .warm_cache()
                .take_matching(&fixture.root, generation)
                .expect("warm entry");
            let usage = entry.resolution_state.usage;
            daemon.warm_cache().put(entry);
            [usage.visits, usage.retained_bytes, usage.evidence_bytes]
        };
        daemon
            .run_incremental_build(devmap_serve::DaemonBuildRequest { full: true })
            .unwrap();
        let whole = charged();
        assert!(whole[0] >= 40, "fixture: {whole:?}");

        for round in 2..4 {
            fs::write(
                fixture.root.join("z.py"),
                format!("def z():\n    return {round}\n"),
            )
            .unwrap();
            if through_build {
                daemon
                    .run_incremental_build(devmap_serve::DaemonBuildRequest { full: false })
                    .unwrap();
            } else {
                fixture.enqueue("z.py");
                assert_eq!(daemon.drain_pending_batch().unwrap(), 1);
            }
            let now = charged();
            assert!(
                now.iter().zip(whole).all(|(now, whole)| *now >= whole),
                "round {round}, through_build={through_build}: {now:?} after {whole:?}"
            );
        }
    }
}

/// A daemon that starts on an earlier build's blobs charges only what it resolves
/// again, so the first warm entry it keeps has to add what the blobs were charged.
#[test]
fn a_warm_entry_made_from_the_cache_on_disk_counts_the_whole_tree() {
    for through_build in [false, true] {
        let fixture = Fixture::new("charge-from-disk");
        for (path, text) in charging_files() {
            fs::write(fixture.root.join(path), text).unwrap();
        }
        let charged = |daemon: &Daemon| {
            let generation = fixture.store().latest_generation_id().unwrap().unwrap();
            daemon
                .warm_cache()
                .take_matching(&fixture.root, generation)
                .expect("warm entry")
                .resolution_state
                .usage
                .visits
        };
        let first = fixture.daemon();
        first
            .run_incremental_build(devmap_serve::DaemonBuildRequest { full: true })
            .unwrap();
        let whole = charged(&first);
        drop(first);
        assert!(whole >= 40, "fixture: {whole}");

        fs::write(fixture.root.join("z.py"), "def z():\n    return 2\n").unwrap();
        let second = fixture.daemon();
        if through_build {
            second
                .run_incremental_build(devmap_serve::DaemonBuildRequest { full: false })
                .unwrap();
        } else {
            fixture.enqueue("z.py");
            assert_eq!(second.drain_pending_batch().unwrap(), 1);
        }
        let now = charged(&second);
        assert!(
            now >= whole,
            "through_build={through_build}: {now} after {whole}"
        );
    }
}

/// A process that starts cold has only the receipt beside the blobs to say what
/// the tree was charged, so a build that reused files writes it as well.
#[test]
fn the_receipt_on_disk_counts_every_build_since_the_full_one() {
    for through_build in [false, true] {
        let fixture = Fixture::new("receipt");
        for (path, text) in charging_files() {
            fs::write(fixture.root.join(path), text).unwrap();
        }
        fixture
            .daemon()
            .run_incremental_build(devmap_serve::DaemonBuildRequest { full: true })
            .unwrap();
        let visits = || -> u64 {
            let bytes = fs::read(reuse_dir(&fixture.root).join("budget.json")).unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["usage"]["visits"]
                .as_u64()
                .unwrap()
        };
        let whole = visits();
        assert!(whole >= 40, "fixture: {whole}");

        for round in 1..4 {
            let added = format!("added{round}.py");
            fs::write(
                fixture.root.join(&added),
                format!("def run{round}():\n    leaf()\n"),
            )
            .unwrap();
            // Another process each time, so nothing is carried in memory.
            let daemon = fixture.daemon();
            if through_build {
                daemon
                    .run_incremental_build(devmap_serve::DaemonBuildRequest { full: false })
                    .unwrap();
            } else {
                fixture.enqueue(&added);
                assert_eq!(daemon.drain_pending_batch().unwrap(), 1);
            }
            let now = visits();
            assert!(
                now >= whole + 40 * round,
                "round {round}, through_build={through_build}: {now} after {whole}"
            );
        }
    }
}

/// A warm daemon keeps its index only while a cold one would build the same. A
/// Go file nobody indexes, appearing beside an edit, changes what a call in its
/// package may bind to though no indexed file's symbols or imports change.
#[test]
fn an_unindexed_go_file_beside_an_edit_is_answered_like_a_cold_index() {
    let start = [
        // Hidden from the index, so only the directory listing shows it.
        (".gitignore", "zz_*.go\n"),
        ("go.mod", "module example.com/x\n\ngo 1.27\n"),
        (
            "api/handler.go",
            "package api\n\nfunc Handle(id string) {\n\tif job, ok := lookup(id); ok {\n\t\tjob.record(7)\n\t}\n}\n",
        ),
        (
            "api/job.go",
            "package api\n\ntype Job struct {\n\tbuf []int\n}\n\nfunc (j *Job) record(e int) {\n\tj.buf = append(j.buf, e)\n}\n",
        ),
    ];
    let edit = [
        (
            "api/zz_gen.go",
            "package api\n\ntype Other struct{}\n\nfunc (Other) record(e int) {}\n",
        ),
        ("z.py", "def z():\n    return 2\n"),
    ];
    let write = |fixture: &Fixture, files: &[(&str, &str)]| {
        for (path, source) in files {
            let path = fixture.root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, source).unwrap();
        }
    };
    let repository = |label: &str| {
        let fixture = Fixture::new(label);
        // An ignore file counts only inside a repository.
        let git = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&fixture.root)
            .status()
            .expect("git init");
        assert!(git.success());
        write(&fixture, &start);
        fixture
    };
    let bound = |fixture: &Fixture| {
        fixture
            .store()
            .latest_edges_for_test()
            .unwrap()
            .iter()
            .any(|row| row.starts_with("api/handler.go::Handle>api/job.go::Job.record:"))
    };
    let edges = |fixture: &Fixture| {
        let mut rows = fixture.store().latest_edges_for_test().unwrap();
        rows.sort();
        rows
    };
    for drained in [false, true] {
        let warm = repository("go-warm");
        let daemon = warm.daemon();
        daemon
            .run_incremental_build(devmap_serve::DaemonBuildRequest { full: true })
            .unwrap();
        assert!(bound(&warm), "drained={drained}: fixture");

        write(&warm, &edit);
        if drained {
            warm.enqueue("z.py");
            assert_eq!(daemon.drain_pending_batch().unwrap(), 1);
        } else {
            let built = daemon
                .run_incremental_build(devmap_serve::DaemonBuildRequest { full: false })
                .unwrap();
            assert_eq!(built["warm_cache_hit"], serde_json::json!(true), "{built}");
        }
        assert!(daemon.warm_cache().stats().hits >= 1, "drained={drained}");

        let cold = repository("go-cold");
        write(&cold, &edit);
        cold.daemon()
            .run_incremental_build(devmap_serve::DaemonBuildRequest { full: true })
            .unwrap();
        assert_eq!(edges(&warm), edges(&cold), "drained={drained}");
        assert!(!bound(&warm), "drained={drained}: the edge is stale");
    }
}
