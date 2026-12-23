//! `devmap build --seed-from <main>` starts a linked worktree's store from its
//! main checkout's and then builds incrementally.
//!
//! What has to hold, and what each test breaks if it does not:
//!
//! * the seeded store answers the same graph as a cold build of the same tree
//!   (only the generation number differs), is its own inode, and names the
//!   worktree as its owner, not the main checkout;
//! * only the worktree's registered main checkout is an accepted source, and a
//!   refused one leaves the worktree with no store, so the next build is cold
//!   and holds nothing of the refused repository;
//! * a source whose WAL holds committed pages is read through SQLite, so the
//!   seed carries them;
//! * the seed also carries the main checkout's manifest artifacts, and the
//!   seeding build rewrites them for the worktree even without `--manifest`
//!   (the hook's form), so the manifest writer patches clones of the main
//!   checkout's files instead of laying fresh ones down.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use rusqlite::Connection;
use serde_json::Value;

struct Fixture {
    base: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!(
            "devmap-seed-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&base).unwrap();
        let base = base.canonicalize().unwrap();
        let fixture = Self { base };
        let main = fixture.main();
        fs::create_dir_all(main.join("src")).unwrap();
        fs::write(
            main.join("src/a.py"),
            "def alpha():\n    return beta()\n\n\ndef beta():\n    return 1\n",
        )
        .unwrap();
        fs::write(
            main.join("src/b.py"),
            "from a import alpha\n\n\ndef gamma():\n    return alpha()\n",
        )
        .unwrap();
        git(&main, &["init", "-q"]);
        git(&main, &["add", "."]);
        git(&main, &["commit", "-qm", "fixture"]);
        for lane in ["lane", "cold", "sibling"] {
            git(
                &main,
                &["worktree", "add", "-q", "--detach", &format!("../{lane}")],
            );
        }
        // An unrelated repository with its own symbol and its own store.
        let other = fixture.base.join("other");
        fs::create_dir_all(other.join("src")).unwrap();
        fs::write(
            other.join("src/o.py"),
            "def unrelated_marker():\n    return 0\n",
        )
        .unwrap();
        git(&other, &["init", "-q"]);
        git(&other, &["add", "."]);
        git(&other, &["commit", "-qm", "other"]);
        fixture
    }

    fn main(&self) -> PathBuf {
        self.base.join("main")
    }

    fn at(&self, name: &str) -> PathBuf {
        self.base.join(name).canonicalize().unwrap()
    }

    fn devmap(&self, root: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_devmap"))
            .arg("--root")
            .arg(root)
            .args(args)
            .current_dir(&self.base)
            .env_remove("DEVMAP_HOME")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env("DEVMAP_AUTOSPAWN", "0")
            .env("TOKIO_WORKER_THREADS", "2")
            .env("RAYON_NUM_THREADS", "2")
            .output()
            .unwrap()
    }

    fn build_main(&self) {
        let out = self.devmap(&self.main(), &["build", "--manifest"]);
        assert!(out.status.success(), "{}", stderr(&out));
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgSign=false",
            "-c",
            "core.hooksPath=",
            "-c",
            "init.templateDir=",
            // Git for Windows checks a worktree out with CRLF under its
            // default autocrlf=true, so the lane's bytes would differ from the
            // donor's and the seed would see a diverged tree it was not given.
            "-c",
            "core.autocrlf=false",
        ])
        .args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", stderr(&out));
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn store(root: &Path) -> PathBuf {
    root.join(".devmap/codeintel/devmap.sqlite")
}

/// The manifest's code graph with the one field a cold and a seeded build
/// legitimately disagree on, the generation they ended on, removed.
fn graph(root: &Path) -> Value {
    let text = fs::read_to_string(root.join(".devmap/graph/code_graph.json")).unwrap();
    let mut graph: Value = serde_json::from_str(&text).unwrap();
    graph["meta"]["devmap_rust"]
        .as_object_mut()
        .expect("meta.devmap_rust")
        .remove("generation_id")
        .expect("a generation id to mask");
    graph
}

fn scalar<T: rusqlite::types::FromSql>(root: &Path, sql: &str) -> T {
    Connection::open(store(root))
        .unwrap()
        .query_row(sql, [], |row| row.get(0))
        .unwrap()
}

/// The same uncommitted edit in two worktrees of one commit, so the seeded
/// build has real incremental work and the cold build has the same tree.
fn edit(root: &Path) {
    let a = root.join("src/a.py");
    let mut text = fs::read_to_string(&a).unwrap();
    text.push_str("\n\ndef delta():\n    return alpha()\n");
    fs::write(a, text).unwrap();
}

const VERBOSE: [&str; 3] = ["--progress", "always", "--verbose"];

fn seeded_build(fx: &Fixture, root: &Path, from: &Path) -> Output {
    let mut args = VERBOSE.to_vec();
    args.extend(["build", "--manifest", "--seed-from", from.to_str().unwrap()]);
    fx.devmap(root, &args)
}

#[test]
fn a_seeded_store_is_the_graph_of_a_cold_build_owned_by_its_worktree() {
    let fx = Fixture::new();
    fx.build_main();
    let (lane, cold) = (fx.at("lane"), fx.at("cold"));
    edit(&lane);
    edit(&cold);

    let out = seeded_build(&fx, &lane, &fx.main());
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("by clone") || stderr(&out).contains("by copy"),
        "the seed was not taken: {}",
        stderr(&out)
    );
    let cold_out = fx.devmap(&cold, &["build", "--manifest"]);
    assert!(cold_out.status.success(), "{}", stderr(&cold_out));

    assert_eq!(
        graph(&lane),
        graph(&cold),
        "the seeded graph differs from a cold build's"
    );
    // The seed carried the main checkout's generation, so the incremental
    // build is the second one; a cold build is the first.
    assert_eq!(scalar::<i64>(&lane, "SELECT max(id) FROM generations"), 2);
    assert_eq!(scalar::<i64>(&cold, "SELECT max(id) FROM generations"), 1);

    let lane_text = lane.to_str().unwrap();
    assert_eq!(
        scalar::<String>(
            &lane,
            "SELECT repo_root FROM pending_state WHERE singleton = 1"
        ),
        lane_text
    );
    assert_eq!(
        scalar::<i64>(
            &lane,
            &format!("SELECT count(*) FROM generations WHERE repo_root IS NOT '{lane_text}'")
        ),
        0,
        "a generation still names another worktree"
    );
    // The main checkout's store was only read.
    let main_text = fx.at("main");
    assert_eq!(
        scalar::<String>(
            &main_text,
            "SELECT repo_root FROM pending_state WHERE singleton = 1"
        ),
        main_text.to_str().unwrap()
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(fs::metadata(store(&lane)).unwrap().nlink(), 1);
    }
    let leftovers: Vec<_> = fs::read_dir(store(&lane).parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".seed-"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "staging files left behind: {leftovers:?}"
    );

    // The seeded store is an ordinary store: the next build is a no-op.
    let again = fx.devmap(&lane, &["build"]);
    assert!(again.status.success(), "{}", stderr(&again));
}

/// A body-only edit of `src/a.py`, the same in every worktree it is applied to.
fn edit_body(root: &Path, value: u32) {
    fs::write(
        root.join("src/a.py"),
        format!("def alpha():\n    return beta()\n\n\ndef beta():\n    return {value}\n"),
    )
    .unwrap();
}

fn build_json(fx: &Fixture, root: &Path, args: &[&str]) -> Value {
    let mut all = vec!["--json"];
    all.extend(args);
    let out = fx.devmap(root, &all);
    assert!(out.status.success(), "{}", stderr(&out));
    serde_json::from_slice(&out.stdout).expect("build --json emitted valid JSON")
}

/// The seed carries the donor's `resolver-state.sqlite`, and the seeded store
/// names it by token and generation, so the lane's first edit resolves only
/// what it affects instead of every file. So does the edit after it.
#[test]
fn a_seeded_store_builds_its_first_edit_from_the_donors_resolver_state() {
    let fx = Fixture::new();
    fx.build_main();
    let (main, lane, cold) = (fx.at("main"), fx.at("lane"), fx.at("cold"));
    let state = |root: &Path| root.join(".devmap/codeintel/resolver-state.sqlite");
    assert!(
        state(&main).is_file(),
        "the donor build wrote no resolver state"
    );
    let token = |root: &Path| -> (String, i64) {
        Connection::open(state(root))
            .unwrap()
            .query_row(
                "SELECT token, generation_id FROM resolver_meta WHERE singleton = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    };
    let donor_token = token(&main);

    edit_body(&lane, 2);
    edit_body(&cold, 2);
    let seeded = build_json(
        &fx,
        &lane,
        &["build", "--manifest", "--seed-from", main.to_str().unwrap()],
    );
    assert_eq!(
        seeded["delta_index_used"].as_bool(),
        Some(true),
        "the first build over a seed must start from the donor's resolver state: {seeded}"
    );
    assert_eq!(seeded["files_resolved"].as_u64(), Some(1), "{seeded}");
    let cold_out = fx.devmap(&cold, &["build", "--manifest"]);
    assert!(cold_out.status.success(), "{}", stderr(&cold_out));
    assert_eq!(
        graph(&lane),
        graph(&cold),
        "the seeded graph differs from a cold build's"
    );

    // The lane's state is its own file: the donor's is as it was.
    assert_eq!(token(&main), donor_token, "seeding wrote the donor's state");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_ne!(
            fs::metadata(state(&lane)).unwrap().ino(),
            fs::metadata(state(&main)).unwrap().ino(),
            "the lane patches the donor's resolver state in place"
        );
    }

    edit_body(&lane, 3);
    edit_body(&cold, 3);
    let second = build_json(&fx, &lane, &["build", "--manifest"]);
    assert_eq!(second["delta_index_used"].as_bool(), Some(true), "{second}");
    let cold_out = fx.devmap(&cold, &["build", "--manifest"]);
    assert!(cold_out.status.success(), "{}", stderr(&cold_out));
    assert_eq!(graph(&lane), graph(&cold));
}

/// A resolver state that is not the one the seeded store names is dropped at
/// placement, never read: the first build resolves every file and is correct.
#[test]
fn a_seed_beside_a_resolver_state_of_another_generation_drops_it() {
    let fx = Fixture::new();
    fx.build_main();
    let (main, lane, cold) = (fx.at("main"), fx.at("lane"), fx.at("cold"));
    // The donor's state is moved on a generation behind the store's back.
    let donor_state = main.join(".devmap/codeintel/resolver-state.sqlite");
    Connection::open(&donor_state)
        .unwrap()
        .execute(
            "UPDATE resolver_meta SET generation_id = generation_id + 1",
            [],
        )
        .unwrap();

    edit_body(&lane, 2);
    edit_body(&cold, 2);
    let seeded = build_json(
        &fx,
        &lane,
        &["build", "--manifest", "--seed-from", main.to_str().unwrap()],
    );
    assert_eq!(
        seeded["delta_index_used"].as_bool(),
        Some(false),
        "a resolver state the store does not name must not be built from: {seeded}"
    );
    let cold_out = fx.devmap(&cold, &["build", "--manifest"]);
    assert!(cold_out.status.success(), "{}", stderr(&cold_out));
    assert_eq!(graph(&lane), graph(&cold));
}

#[test]
fn only_the_registered_main_checkout_may_seed_a_worktree() {
    let fx = Fixture::new();
    fx.build_main();
    let other = fx.at("other");
    let built = fx.devmap(&other, &["build", "--manifest"]);
    assert!(built.status.success(), "{}", stderr(&built));
    let lane = fx.at("lane");

    // A forged gitlink: a directory whose `.git` names the lane's registration.
    let evil = fx.base.join("evil");
    fs::create_dir_all(&evil).unwrap();
    fs::write(
        evil.join(".git"),
        format!(
            "gitdir: {}\n",
            fx.main().join(".git/worktrees/lane").display()
        ),
    )
    .unwrap();
    let evil = evil.canonicalize().unwrap();

    let refusals: [(&Path, PathBuf); 4] = [
        (&lane, other.clone()),
        (&lane, fx.at("sibling")),
        (&lane, lane.clone()),
        (&evil, fx.at("main")),
    ];
    for (target, from) in &refusals {
        let out = seeded_build(&fx, target, from);
        assert!(
            !out.status.success(),
            "seeding {target:?} from {from:?} was accepted"
        );
        assert!(stderr(&out).contains("--seed-from"), "{}", stderr(&out));
        assert!(
            !target.join(".devmap").exists() && !target.join(".devcouncil").exists(),
            "a refused seed left state in {target:?}"
        );
    }

    // Nothing of the refused repository is in what the cold build makes.
    let cold = fx.devmap(&lane, &["build", "--manifest"]);
    assert!(cold.status.success(), "{}", stderr(&cold));
    let graph = fs::read_to_string(lane.join(".devmap/graph/code_graph.json")).unwrap();
    assert!(
        !graph.contains("unrelated_marker"),
        "the other repository's symbol was seeded"
    );
    assert!(graph.contains("alpha"));
    assert_eq!(scalar::<i64>(&lane, "SELECT max(id) FROM generations"), 1);
}

#[test]
fn a_source_with_a_live_wal_is_read_through_sqlite() {
    let fx = Fixture::new();
    fx.build_main();
    let (lane, cold) = (fx.at("lane"), fx.at("cold"));

    // A writer that never checkpoints: its commit lives only in the WAL, so a
    // copy of the database file alone would not contain it.
    let live = Connection::open(store(&fx.main())).unwrap();
    live.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    live.execute("UPDATE generations SET created_at = 1234567890", [])
        .unwrap();
    let wal = fx.main().join(".devmap/codeintel/devmap.sqlite-wal");
    assert!(
        fs::metadata(&wal).is_ok_and(|meta| meta.len() > 0),
        "the fixture failed to leave committed pages in the WAL"
    );

    let out = seeded_build(&fx, &lane, &fx.main());
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stderr(&out).contains("by backup"), "{}", stderr(&out));
    drop(live);

    assert_eq!(
        scalar::<String>(&lane, "PRAGMA integrity_check"),
        "ok",
        "the seeded store is damaged"
    );
    assert!(
        scalar::<i64>(
            &lane,
            "SELECT count(*) FROM generations WHERE created_at = 1234567890"
        ) >= 1,
        "the WAL's committed page did not reach the seed"
    );
    assert!(!lane.join(".devmap/codeintel/devmap.sqlite-shm").exists());
    let cold_out = fx.devmap(&cold, &["build", "--manifest"]);
    assert!(cold_out.status.success(), "{}", stderr(&cold_out));
    assert_eq!(graph(&lane), graph(&cold));
}

#[test]
fn a_seed_carries_the_manifest_artifacts_and_rewrites_them_for_the_worktree() {
    let fx = Fixture::new();
    fx.build_main();
    let (lane, cold) = (fx.at("lane"), fx.at("cold"));
    edit(&lane);
    edit(&cold);

    // The hook's form: `build --seed-from`, no `--manifest`.
    let main = fx.main();
    let mut args = VERBOSE.to_vec();
    args.extend(["build", "--seed-from", main.to_str().unwrap()]);
    let out = fx.devmap(&lane, &args);
    assert!(out.status.success(), "{}", stderr(&out));
    let said = stderr(&out);
    assert!(
        said.contains("code_graph.json by clone") || said.contains("code_graph.json by copy"),
        "the main checkout's code graph was not seeded: {said}"
    );
    assert!(
        lane.join(".devmap/repo_map.json").is_file(),
        "the repo map was not seeded"
    );

    // Rewritten for this worktree in the same build, not left describing the
    // main checkout: it is the graph a cold manifest build of the same tree
    // writes.
    let cold_out = fx.devmap(&cold, &["build", "--manifest"]);
    assert!(cold_out.status.success(), "{}", stderr(&cold_out));
    assert_eq!(
        graph(&lane),
        graph(&cold),
        "the seeded artifacts still describe the main checkout"
    );
    let leftovers: Vec<_> = fs::read_dir(lane.join(".devmap/graph"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".seed-"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "staging files left behind: {leftovers:?}"
    );
}

#[test]
fn devmap_seed_supports_sibling_checkouts_clones_reuse_cache_and_refuses_forgery() {
    let fx = Fixture::new();
    fx.build_main();
    let (lane, sibling, other) = (fx.at("lane"), fx.at("sibling"), fx.at("other"));
    assert!(fx.devmap(&other, &["build", "--manifest"]).status.success());

    // Forge a gitlink pointing at `lane`'s registration.
    let evil = fx.base.join("evil-seed");
    fs::create_dir_all(&evil).unwrap();
    fs::write(
        evil.join(".git"),
        format!(
            "gitdir: {}\n",
            fx.main().join(".git/worktrees/lane").display()
        ),
    )
    .unwrap();
    let evil = evil.canonicalize().unwrap();

    // Unrelated repo and forged gitlink must fail closed.
    assert!(!fx
        .devmap(
            &lane,
            &["--json", "seed", "--from", other.to_str().unwrap()]
        )
        .status
        .success());
    assert!(!fx
        .devmap(
            &evil,
            &["--json", "seed", "--from", fx.main().to_str().unwrap()]
        )
        .status
        .success());

    // Seed `sibling` from `main` (default), then seed `lane` from `sibling`!
    let sib_seed = fx.devmap(&sibling, &["--json", "seed"]);
    assert!(sib_seed.status.success(), "{}", stderr(&sib_seed));
    let lane_seed = fx.devmap(
        &lane,
        &["--json", "seed", "--from", sibling.to_str().unwrap()],
    );
    assert!(lane_seed.status.success(), "{}", stderr(&lane_seed));

    let status_out = fx.devmap(&lane, &["--json", "status"]);
    assert!(status_out.status.success(), "{}", stderr(&status_out));
    let st: Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(st["query_ready"], Value::Bool(true), "{st}");

    // Verify `resolution-reuse-*` was cloned if `main` wrote one (`F9`).
    let main_reuse: Vec<_> = fs::read_dir(fx.main().join(".devmap"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("resolution-reuse-")
        })
        .collect();
    if !main_reuse.is_empty() {
        let lane_reuse: Vec<_> = fs::read_dir(lane.join(".devmap"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("resolution-reuse-")
            })
            .collect();
        assert_eq!(lane_reuse.len(), main_reuse.len());
    }
}

#[test]
fn devmap_seed_stacked_eliminates_split_brain_in_paths_and_status_and_fails_closed_on_corruption() {
    let fx = Fixture::new();
    fx.build_main();
    let lane = fx.at("lane");
    edit(&lane);

    let seed_out = fx.devmap(&lane, &["--json", "seed", "--stacked"]);
    assert!(seed_out.status.success(), "{}", stderr(&seed_out));
    let seed_json: Value = serde_json::from_slice(&seed_out.stdout).unwrap();
    assert_eq!(seed_json["mode"], "stacked");
    assert_eq!(seed_json["synced_files"], 1);

    let paths_out = fx.devmap(&lane, &["--json", "paths"]);
    assert!(paths_out.status.success(), "{}", stderr(&paths_out));
    let paths_json: Value = serde_json::from_slice(&paths_out.stdout).unwrap();
    assert_eq!(paths_json["store_exists"], true);
    assert_eq!(paths_json["sqlite_store_exists"], false);
    assert_eq!(paths_json["stacked_exists"], true);

    let status_out = fx.devmap(&lane, &["--json", "status"]);
    assert!(status_out.status.success(), "{}", stderr(&status_out));
    let status_json: Value = serde_json::from_slice(&status_out.stdout).unwrap();
    // `query_ready` is derived from the schema relation, the generation and the
    // search index (`host_contract_fields`), never from `is_fresh`, so the base
    // stays queryable. `is_fresh` is the base's own verdict against the lane's
    // tree: the lane has an edit the base does not hold, so it is NOT fresh, and
    // `stacked.dirty_files` is what tells the reader a delta covers it.
    assert_eq!(status_json["query_ready"], true, "{status_json}");
    assert_eq!(status_json["is_fresh"], false, "{status_json}");
    assert_eq!(status_json["stacked"]["base_generation_id"], 1);
    assert_eq!(status_json["stacked"]["dirty_files"], 1);

    // Corrupt `stack_lease.json`: `status` must fail closed (`query_ready: false`)!
    let lease_file = lane.join(".devmap/codeintel/stack_lease.json");
    fs::write(&lease_file, "{corrupt").unwrap();
    let bad_status = fx.devmap(&lane, &["--json", "status"]);
    assert!(bad_status.status.success());
    let bad_json: Value = serde_json::from_slice(&bad_status.stdout).unwrap();
    assert_eq!(bad_json["query_ready"], false, "{bad_json}");
    assert!(
        bad_json["degraded_reason"]
            .as_str()
            .unwrap_or_default()
            .contains("stacked worktree store unreadable"),
        "{bad_json}"
    );
}

#[test]
fn standalone_seed_places_the_store_last_and_nothing_after_it_can_fail() {
    let fx = Fixture::new();
    fx.build_main();
    let lane = fx.at("lane");
    // A regular file where the code-graph artifact's directory must go: seeding
    // `.devmap/graph/code_graph.json` fails, after the store has been placed.
    let state = lane.join(".devmap");
    fs::create_dir_all(&state).unwrap();
    fs::write(state.join("graph"), "not a directory").unwrap();

    let out = fx.devmap(&lane, &["--json", "seed"]);
    assert!(
        out.status.success(),
        "an artifact that cannot be seeded must not fail a command that already placed the store; stderr: {}",
        stderr(&out)
    );
    assert!(
        stderr(&out).contains("derived artifacts were not seeded"),
        "the skipped artifacts must be named: {}",
        stderr(&out)
    );
    let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(payload["mode"], "cow");
    assert!(lane.join(".devmap/codeintel/devmap.sqlite").is_file());
    let leftovers: Vec<_> = fs::read_dir(lane.join(".devmap/codeintel"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".seed-"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "staged files left behind: {leftovers:?}"
    );
}

#[test]
fn standalone_seed_from_an_unreadable_donor_leaves_no_store() {
    let fx = Fixture::new();
    fx.build_main();
    let lane = fx.at("lane");
    let donor_db = fx.main().join(".devmap/codeintel/devmap.sqlite");
    fs::write(&donor_db, b"this is not a sqlite database").unwrap();

    let out = fx.devmap(&lane, &["--json", "seed"]);
    assert!(!out.status.success(), "a corrupt donor must fail the seed");
    assert!(
        !lane.join(".devmap/codeintel/devmap.sqlite").exists(),
        "a failed seed must leave no store in place"
    );
    let leftovers: Vec<_> = fs::read_dir(lane.join(".devmap/codeintel"))
        .map(|d| d.flatten().collect())
        .unwrap_or_default();
    assert!(
        leftovers
            .iter()
            .all(|e| !e.file_name().to_string_lossy().contains(".seed-")),
        "staged files left behind: {leftovers:?}"
    );
}

#[test]
fn stacked_seed_refuses_a_dirty_donor() {
    let fx = Fixture::new();
    fx.build_main();
    // Edit the donor's checkout and do NOT rebuild it: its index no longer
    // describes HEAD's tree, so a stacked base taken from it would serve the
    // uncommitted edit as the lane's own.
    edit(&fx.main());
    let lane = fx.at("lane");

    let out = fx.devmap(&lane, &["--json", "seed", "--stacked"]);
    assert!(
        !out.status.success(),
        "a stacked seed from a dirty donor must fail; stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let err = stderr(&out);
    assert!(
        err.contains("uncommitted") && err.contains(fx.main().to_str().unwrap()),
        "stderr must name the dirty donor: {err}"
    );
    assert!(
        !lane.join(".devmap/codeintel/stack_lease.json").exists(),
        "a refused seed must leave no lease behind"
    );
}

#[test]
fn seeded_build_writes_manifest_even_when_main_has_no_manifest_artifacts() {
    let fx = Fixture::new();
    // Build `main` WITHOUT `--manifest` (`F2` reproduction)!
    let build_only = fx.devmap(&fx.main(), &["build"]);
    assert!(build_only.status.success(), "{}", stderr(&build_only));
    assert!(!fx.main().join(".devmap/repo_map.json").exists());

    let lane = fx.at("lane");
    let main = fx.main();
    let out = fx.devmap(&lane, &["build", "--seed-from", main.to_str().unwrap()]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        lane.join(".devmap/repo_map.json").is_file(),
        "seeded worktree lacked repo_map.json when main omitted --manifest"
    );
    assert!(
        lane.join(".devmap/graph/code_graph.json").is_file(),
        "seeded worktree lacked code_graph.json when main omitted --manifest"
    );
}

#[test]
fn standalone_seed_builds_lane_edits_and_stamps_lane_head_before_atomic_placement() {
    let fx = Fixture::new();
    fx.build_main();
    let lane = fx.at("lane");

    // Advance `lane` with its own committed symbol so `lane` HEAD != `main` HEAD.
    fs::write(
        lane.join("src/a.py"),
        "def alpha():\n    return beta()\n\n\ndef beta():\n    return 1\n\n\ndef lane_committed_only():\n    return beta()\n",
    )
    .unwrap();
    git(&lane, &["add", "."]);
    git(&lane, &["commit", "-qm", "lane-diverged"]);
    let lane_head = String::from_utf8(
        Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&lane)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();

    // Run standalone `devmap seed` WITHOUT running `devmap build` afterwards (`F-g`).
    let seed_out = fx.devmap(&lane, &["--json", "seed"]);
    assert!(seed_out.status.success(), "{}", stderr(&seed_out));
    let seed_json: Value = serde_json::from_slice(&seed_out.stdout).unwrap();
    assert_eq!(seed_json["mode"], "cow");

    // Immediately queryable for `lane_committed_only`, fresh, and stamped with `lane`'s HEAD.
    let search_out = fx.devmap(&lane, &["--json", "search", "--", "lane_committed_only"]);
    assert!(search_out.status.success(), "{}", stderr(&search_out));
    let search_json: Value = serde_json::from_slice(&search_out.stdout).unwrap();
    assert_eq!(
        search_json["shown"], 1,
        "standalone seed must index lane's own edits before placement: {search_json}"
    );

    let status_out = fx.devmap(&lane, &["--json", "status"]);
    assert!(status_out.status.success(), "{}", stderr(&status_out));
    let status_json: Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(status_json["is_fresh"], true, "{status_json}");
    assert_eq!(status_json["query_ready"], true, "{status_json}");
    assert!(
        status_json["generation_id"].as_i64().unwrap_or(0) >= 2,
        "expected generation +1 for diverged lane: {status_json}"
    );

    let recorded_head: String = scalar(
        &lane,
        "SELECT head_sha FROM generations ORDER BY id DESC LIMIT 1",
    );
    assert_eq!(recorded_head, lane_head);
    assert!(
        lane.join(".devmap/codeintel/devmap.sqlite.csr").is_file(),
        "CSR sidecar must be materialized alongside placed store"
    );

    // Simulated build failure on staged store (`DROP TABLE nodes_fts_data` in donor + diverged
    // `sibling` tree) must fail before placement and leave zero store or staged files in `sibling`.
    let donor_db = fx.main().join(".devmap/codeintel/devmap.sqlite");
    {
        let conn = Connection::open(&donor_db).unwrap();
        conn.execute_batch("DROP TABLE nodes_fts_data;").unwrap();
    }
    let sibling = fx.at("sibling");
    edit(&sibling);
    let failed_seed = fx.devmap(&sibling, &["--json", "seed"]);
    assert!(
        !failed_seed.status.success(),
        "staged build failure must fail devmap seed; stdout: {}",
        String::from_utf8_lossy(&failed_seed.stdout)
    );
    assert!(
        !sibling.join(".devmap/codeintel/devmap.sqlite").exists(),
        "failed staged build must never place partial devmap.sqlite"
    );
    let leftovers: Vec<_> = fs::read_dir(sibling.join(".devmap/codeintel"))
        .map(|d| d.flatten().collect())
        .unwrap_or_default();
    assert!(
        leftovers
            .iter()
            .all(|e| !e.file_name().to_string_lossy().contains(".seed-")),
        "staged files left behind after build failure: {leftovers:?}"
    );
}

#[test]
fn seeded_build_and_standalone_seed_guard_csr_generation_dangling_symlinks_and_orphaned_wal() {
    let fx = Fixture::new();
    fx.build_main();
    let main = fx.main();
    // Materialize a donor CSR at generation 1 on `main`.
    {
        let donor_store = devmap_store::Store::open(main.join(".devmap/codeintel/devmap.sqlite"))
            .expect("open donor store");
        let csr_path = donor_store
            .write_latest_csr_sidecar()
            .expect("write donor csr")
            .expect("donor csr path");
        let reader = devmap_store::csr::CsrGraphReader::open_mmap(&csr_path).unwrap();
        assert_eq!(reader.generation() as i64, 1);
    }

    // 1. `devmap build --seed-from <main>` on a diverged lane builds generation >= 2:
    // its `.csr` sidecar MUST match the lane's new generation, NOT stale donor generation 1!
    let diverged = fx.at("lane");
    edit(&diverged);
    let build_out = fx.devmap(&diverged, &["build", "--seed-from", main.to_str().unwrap()]);
    assert!(build_out.status.success(), "{}", stderr(&build_out));
    let diverged_gen: i64 = scalar(
        &diverged,
        "SELECT id FROM generations ORDER BY id DESC LIMIT 1",
    );
    assert!(
        diverged_gen >= 2,
        "expected generation >= 2, got {diverged_gen}"
    );
    let diverged_csr = diverged.join(".devmap/codeintel/devmap.sqlite.csr");
    assert!(
        diverged_csr.is_file(),
        "diverged --seed-from build must write fresh CSR sidecar"
    );
    let csr_reader = devmap_store::csr::CsrGraphReader::open_mmap(&diverged_csr).unwrap();
    assert_eq!(
        csr_reader.generation() as i64,
        diverged_gen,
        "diverged --seed-from must not overwrite lane CSR with stale donor generation 1 CSR"
    );

    // 2. Re-running `devmap seed` on `diverged` (where valid `devmap.sqlite` + `.csr` exist)
    // must fail closed without clobbering either file's bytes!
    let db_bytes_before = fs::read(diverged.join(".devmap/codeintel/devmap.sqlite")).unwrap();
    let csr_bytes_before = fs::read(&diverged_csr).unwrap();
    let reseed_out = fx.devmap(&diverged, &["--json", "seed"]);
    assert!(
        !reseed_out.status.success(),
        "re-seeding over existing store must fail"
    );
    assert_eq!(
        fs::read(diverged.join(".devmap/codeintel/devmap.sqlite")).unwrap(),
        db_bytes_before,
        "refused seed must not clobber existing devmap.sqlite"
    );
    assert_eq!(
        fs::read(&diverged_csr).unwrap(),
        csr_bytes_before,
        "refused seed must not clobber existing devmap.sqlite.csr"
    );

    // 3. Dangling symlink at `target_db` must be refused without unlinking or replacing it!
    #[cfg(unix)]
    {
        let symlink_lane = fx.at("cold");
        let ci_dir = symlink_lane.join(".devmap/codeintel");
        fs::create_dir_all(&ci_dir).unwrap();
        let sym_db = ci_dir.join("devmap.sqlite");
        std::os::unix::fs::symlink(ci_dir.join("nonexistent-target.sqlite"), &sym_db).unwrap();
        let sym_out = fx.devmap(&symlink_lane, &["--json", "seed"]);
        assert!(
            !sym_out.status.success(),
            "dangling symlink at target_db must be refused"
        );
        assert!(
            fs::symlink_metadata(&sym_db)
                .unwrap()
                .file_type()
                .is_symlink(),
            "refused seed must leave existing symlink intact"
        );
    }

    // 4. Orphaned `-wal` / `-shm` files sitting in `.devmap/codeintel` (with no `devmap.sqlite`)
    // must be swept under the writer lock before `devmap seed` places `devmap.sqlite`,
    // and CSR sidecar write failures must surface as errors without placing a store!
    let orphan_lane = fx.at("sibling");
    let orphan_ci = orphan_lane.join(".devmap/codeintel");
    fs::create_dir_all(&orphan_ci).unwrap();
    fs::write(
        orphan_ci.join("devmap.sqlite-wal"),
        b"GARBAGE_ORPHAN_WAL_FRAMES",
    )
    .unwrap();
    fs::write(orphan_ci.join("devmap.sqlite-shm"), b"GARBAGE_ORPHAN_SHM").unwrap();

    // Block final CSR placement by placing a directory at `devmap.sqlite.csr`:
    // `devmap seed` must surface the error and NOT leave a partial `devmap.sqlite`!
    fs::create_dir_all(orphan_ci.join("devmap.sqlite.csr")).unwrap();
    let blocked_csr = fx.devmap(&orphan_lane, &["--json", "seed"]);
    assert!(
        !blocked_csr.status.success(),
        "CSR placement failure must fail devmap seed"
    );
    assert!(
        !orphan_ci.join("devmap.sqlite").exists(),
        "failed CSR placement must not leave devmap.sqlite behind"
    );
    fs::remove_dir_all(orphan_ci.join("devmap.sqlite.csr")).unwrap();

    // Re-plant orphaned WAL/SHM and verify clean `devmap seed` sweeps them and opens cleanly.
    fs::write(
        orphan_ci.join("devmap.sqlite-wal"),
        b"GARBAGE_ORPHAN_WAL_FRAMES",
    )
    .unwrap();
    fs::write(orphan_ci.join("devmap.sqlite-shm"), b"GARBAGE_ORPHAN_SHM").unwrap();
    let clean_seed = fx.devmap(&orphan_lane, &["--json", "seed"]);
    assert!(clean_seed.status.success(), "{}", stderr(&clean_seed));
    let search_clean = fx.devmap(&orphan_lane, &["--json", "search", "--", "alpha"]);
    assert!(search_clean.status.success(), "{}", stderr(&search_clean));
}

fn generation_rows(root: &Path) -> Vec<(i64, String, String)> {
    let conn = Connection::open(store(root)).unwrap();
    let mut stmt = conn
        .prepare("SELECT id, repo_root, head_sha FROM generations ORDER BY id")
        .unwrap();
    stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn head_of(dir: &Path) -> String {
    let out = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(dir)
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A `.csr` that outlived its store is another generation's graph. GitPulse maps
/// whichever sidecar sits beside the store and checks only the generation
/// number, so placing a store beside it without sweeping it is a silent wrong
/// answer. The donor here has no CSR (a plain `build` never writes one), which is
/// the usual case for a hook-driven `build --seed-from`. The seeded store brings a
/// fresh CSR of its own, so the stale file is replaced by one carrying the lane's
/// generation.
#[test]
fn a_stale_csr_beside_an_absent_store_is_replaced_by_a_fresh_one_when_the_donor_has_none() {
    let fx = Fixture::new();
    fx.build_main();
    let main = fx.main();
    assert!(
        !main.join(".devmap/codeintel/devmap.sqlite.csr").exists(),
        "fixture precondition: the donor has no CSR sidecar"
    );
    let lane = fx.at("lane");
    let ci = lane.join(".devmap/codeintel");
    fs::create_dir_all(&ci).unwrap();
    let stale = ci.join("devmap.sqlite.csr");
    fs::write(&stale, b"A-CSR-OF-ANOTHER-GENERATION").unwrap();

    let out = fx.devmap(&lane, &["build", "--seed-from", main.to_str().unwrap()]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(store(&lane).is_file(), "the seeded store was placed");
    // The seeded store brings a CSR of its own now (a donor without one gets a
    // fresh sidecar), so the stale file is replaced rather than left or absent.
    assert_ne!(
        fs::read(&stale).ok().as_deref(),
        Some(b"A-CSR-OF-ANOTHER-GENERATION".as_slice()),
        "a store was placed beside a sidecar it did not write"
    );
    assert_eq!(csr_generation(&stale), latest_generation(&lane));
}

/// The standalone seed of a lane whose tree equals the donor's but whose HEAD
/// does not (an empty commit). The graph is the donor's, so no generation is
/// written; only the stamp moves. Historical generations stay as the donor wrote
/// them (CoW-shared, `seed_rebind` binds the latest row), which a normalising
/// restamp would undo.
#[test]
fn a_standalone_seed_at_another_head_stamps_the_lane_head_and_leaves_history_untouched() {
    let fx = Fixture::new();
    fx.build_main();
    let main = fx.main();
    let full = fx.devmap(&main, &["build", "--full"]);
    assert!(full.status.success(), "{}", stderr(&full));
    let donor_rows = generation_rows(&main);
    assert!(
        donor_rows.len() >= 2,
        "fixture precondition: the donor holds a historical generation: {donor_rows:?}"
    );

    let lane = fx.at("lane");
    git(
        &lane,
        &["commit", "-q", "--allow-empty", "-m", "lane-moved"],
    );
    let lane_head = head_of(&lane);
    assert_ne!(lane_head, head_of(&main), "the fixture must move HEAD");

    let out = fx.devmap(&lane, &["--json", "seed"]);
    assert!(out.status.success(), "{}", stderr(&out));

    let rows = generation_rows(&lane);
    assert_eq!(
        rows.len(),
        donor_rows.len(),
        "a tree that matches the donor writes no generation"
    );
    let (latest, history) = rows.split_last().unwrap();
    assert_eq!(
        latest.2, lane_head,
        "the latest generation is stamped with the lane HEAD"
    );
    assert_eq!(
        latest.1,
        lane.to_str().unwrap(),
        "the latest generation is bound to the lane"
    );
    assert_eq!(
        history,
        &donor_rows[..donor_rows.len() - 1],
        "historical generations must stay byte-identical to the donor's"
    );
    let rebind: i64 = scalar(&lane, "SELECT count(*) FROM seed_rebind");
    assert_eq!(rebind, 1, "the seed rebind outlives the stamp");
}

/// A diverged standalone seed builds the lane's edits, so the donor's artifacts
/// no longer describe it. The lane must still not lack a manifest (spec F2), the
/// same as a seeded build.
#[test]
fn a_diverged_standalone_seed_writes_the_consumer_artifacts() {
    let fx = Fixture::new();
    fx.build_main();
    let lane = fx.at("lane");
    edit(&lane);

    let out = fx.devmap(&lane, &["--json", "seed"]);
    assert!(out.status.success(), "{}", stderr(&out));

    let paths_out = fx.devmap(&lane, &["--json", "paths"]);
    assert!(paths_out.status.success(), "{}", stderr(&paths_out));
    let paths: Value = serde_json::from_slice(&paths_out.stdout).unwrap();
    for key in ["repo_map", "code_graph"] {
        let path = PathBuf::from(
            paths[key]
                .as_str()
                .unwrap_or_else(|| panic!("{key}: {paths}")),
        );
        assert!(
            path.starts_with(&lane),
            "{key} resolves into the lane: {path:?}"
        );
        assert!(
            path.is_file(),
            "a diverged seed left the lane without {key}: {path:?}"
        );
    }
    let graph = graph(&lane);
    let text = graph.to_string();
    assert!(
        text.contains("delta"),
        "the lane's graph describes the lane's edit, not the donor's tree"
    );
}

/// The staged build takes its own writer lock (`<target>.seed-<pid>.writer.lock`).
/// A build that fails after taking it must not leave that file behind: each
/// failed seed would leave one more. The failure here is injected after the lock
/// exists: a directory where the lane's code graph goes, so extraction,
/// resolution and the lock all happen and the manifest write then fails.
#[test]
fn a_staged_build_that_fails_after_taking_its_lock_leaves_no_staged_file_or_lock() {
    let fx = Fixture::new();
    fx.build_main();
    let lane = fx.at("lane");
    edit(&lane);
    fs::create_dir_all(lane.join(".devmap/graph/code_graph.json")).unwrap();

    let out = fx.devmap(&lane, &["--json", "seed"]);
    assert!(
        !out.status.success(),
        "a staged build that cannot write its manifest must fail the seed"
    );
    assert!(
        stderr(&out).contains("managed file is not a regular file"),
        "the failure came from the manifest write, after the staged lock was taken: {}",
        stderr(&out)
    );
    assert!(
        !store(&lane).exists(),
        "a failed seed must not place a store"
    );
    let leftovers: Vec<String> = fs::read_dir(lane.join(".devmap/codeintel"))
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".seed-"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "staged files left behind after a failed staged build: {leftovers:?}"
    );
}

fn seed_leftovers(lane: &Path) -> Vec<String> {
    fs::read_dir(lane.join(".devmap/codeintel"))
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".seed-"))
        .collect()
}

/// A diverged standalone seed writes its manifest while the store is still at
/// the staged path, and the artifact stamp (`<db>.artifacts.json`) follows the
/// store it was written beside. It must end up beside the placed store, and
/// nothing may remain at the staged path.
#[test]
fn a_diverged_standalone_seed_places_its_artifact_stamp_beside_the_store() {
    let fx = Fixture::new();
    fx.build_main();
    let lane = fx.at("lane");
    edit(&lane);

    let out = fx.devmap(&lane, &["--json", "seed"]);
    assert!(out.status.success(), "{}", stderr(&out));

    assert_eq!(
        seed_leftovers(&lane),
        Vec::<String>::new(),
        "a successful seed left staged files behind"
    );
    assert!(
        lane.join(".devmap/codeintel/devmap.sqlite.artifacts.json")
            .is_file(),
        "the placed store has no artifact stamp, so the next manifest regenerates"
    );
}

/// The failure that follows the stamp: the build and its manifest succeed, then
/// placement fails (a directory at the lane's `.csr`). The staged stamp has to be
/// discarded with the rest of the staged set.
#[test]
fn a_seed_that_fails_at_placement_discards_the_staged_artifact_stamp() {
    let fx = Fixture::new();
    fx.build_main();
    let lane = fx.at("lane");
    edit(&lane);
    let ci = lane.join(".devmap/codeintel");
    fs::create_dir_all(ci.join("devmap.sqlite.csr")).unwrap();

    let out = fx.devmap(&lane, &["--json", "seed"]);
    assert!(
        !out.status.success(),
        "placement over a directory must fail the seed"
    );
    assert!(
        !store(&lane).exists(),
        "a failed seed must not place a store"
    );
    assert_eq!(
        seed_leftovers(&lane),
        Vec::<String>::new(),
        "staged files left behind after a failed placement"
    );
}

/// Every regular file under `dir`: relative path, length, mtime and bytes.
fn state_snapshot(
    dir: &Path,
) -> std::collections::BTreeMap<PathBuf, (u64, std::time::SystemTime, Vec<u8>)> {
    let mut out = std::collections::BTreeMap::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                pending.push(path);
            } else {
                let rel = path.strip_prefix(dir).unwrap().to_path_buf();
                out.insert(
                    rel,
                    (
                        meta.len(),
                        meta.modified().unwrap(),
                        fs::read(&path).unwrap(),
                    ),
                );
            }
        }
    }
    out
}

fn json_of(out: &Output) -> Value {
    assert!(out.status.success(), "{}", stderr(out));
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn stacked_cli_read_commands_merge_delta_without_writing_a_single_byte_and_refuse_legacy_pointer() {
    let fx = Fixture::new();
    fx.build_main();
    let lane = fx.at("lane");

    let seed_out = fx.devmap(&lane, &["--json", "seed", "--stacked"]);
    assert!(seed_out.status.success(), "{}", stderr(&seed_out));
    let state = lane.join(".devmap/codeintel");
    let delta_path = state.join("delta.sqlite");
    assert!(!delta_path.exists(), "a clean lane has no delta yet");

    // A caller of `beta` that only the delta holds, synced by the explicit write verb.
    fs::write(
        lane.join("src/a.py"),
        "def alpha():\n    return beta()\n\n\ndef beta():\n    return 1\n\n\ndef stacked_delta_fn():\n    return beta()\n",
    )
    .unwrap();
    let sync_out = fx.devmap(&lane, &["--json", "seed", "--sync-delta"]);
    assert!(sync_out.status.success(), "{}", stderr(&sync_out));
    assert!(delta_path.is_file());

    // An edit that is not synced: a read must not ingest it.
    fs::write(
        lane.join("src/c.py"),
        "def unsynced_after_delta():\n    return 2\n",
    )
    .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let before = state_snapshot(&state);

    let impact = json_of(&fx.devmap(&lane, &["--json", "impact", "--", "beta"]));
    let callers: Vec<&str> = impact["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["source_symbol"].as_str())
        .collect();
    assert!(
        callers.iter().any(|c| c.contains("stacked_delta_fn")),
        "impact over a synced lane must list the delta caller: {impact}"
    );
    let search = json_of(&fx.devmap(&lane, &["--json", "search", "--", "stacked_delta_fn"]));
    assert_eq!(search["shown"], 1, "{search}");
    let unsynced = json_of(&fx.devmap(&lane, &["--json", "search", "--", "unsynced_after_delta"]));
    assert_eq!(
        unsynced["shown"], 0,
        "a read must not sync an edit: {unsynced}"
    );
    json_of(&fx.devmap(&lane, &["--json", "explore", "--", "stacked_delta_fn"]));
    json_of(&fx.devmap(&lane, &["--json", "deps", "--", "src/a.py"]));

    let after = state_snapshot(&state);
    // Query telemetry (`sessions/live.jsonl`, `sessions/queried/`,
    // `sessions/unattributed.last`) is recorded beside a stacked lane's
    // `stack_lease.json` on purpose, as it is beside any store (PR #157). It
    // is the one write a read verb makes; the store, the delta and the lease
    // stay byte-for-byte unchanged.
    let telemetry = Path::new("sessions");
    let changed: Vec<&PathBuf> = before
        .keys()
        .chain(after.keys())
        .filter(|path| !path.starts_with(telemetry))
        .filter(|path| before.get(*path) != after.get(*path))
        .collect();
    assert!(
        changed.is_empty(),
        "CLI read commands changed a byte or an mtime under the lane's state dir: {changed:?}"
    );
    assert!(
        after.contains_key(&telemetry.join("live.jsonl")),
        "the stacked lane's reads must be on the session record: {:?}",
        after.keys().collect::<Vec<_>>()
    );
    assert!(!state.join("delta.sqlite-wal").exists());
    assert!(!state.join("delta.sqlite-shm").exists());

    // A retired pointer with no store and no lease is refused by name and nothing is created.
    let cold = fx.at("cold");
    let legacy_ref = cold.join(".devmap/codeintel/base_store_ref.json");
    fs::create_dir_all(legacy_ref.parent().unwrap()).unwrap();
    fs::write(
        &legacy_ref,
        serde_json::json!({"anchor_repo_root": fx.main()}).to_string(),
    )
    .unwrap();
    let legacy_search = fx.devmap(&cold, &["--json", "search", "--", "alpha"]);
    assert!(!legacy_search.status.success());
    assert!(
        stderr(&legacy_search).contains("seed --stacked --from"),
        "legacy refusal must name the replacement command: {}",
        stderr(&legacy_search)
    );
    assert!(!cold.join(".devmap/codeintel/stack_lease.json").exists());
    assert!(!cold.join(".devmap/codeintel/delta.sqlite").exists());
}

#[test]
fn a_lane_refuses_the_commands_that_read_the_whole_store_instead_of_answering_from_its_base() {
    let fx = Fixture::new();
    fx.build_main();
    let lane = fx.at("lane");
    let seed_out = fx.devmap(&lane, &["--json", "seed", "--stacked"]);
    assert!(seed_out.status.success(), "{}", stderr(&seed_out));

    for args in [
        &["--json", "export"][..],
        &["--json", "history"][..],
        &["--json", "snapshots"][..],
    ] {
        let out = fx.devmap(&lane, args);
        assert!(!out.status.success(), "{args:?} must refuse on a lane");
        let err = stderr(&out);
        assert!(
            err.contains("uses a stacked delta store") && err.contains("devmap build"),
            "{args:?} must say why and what to run: {err}"
        );
    }
}

/// The `dead` rows' symbol names.
fn dead_names(dead: &Value) -> Vec<String> {
    dead["items"]
        .as_array()
        .unwrap_or_else(|| panic!("a dead answer has an items list: {dead}"))
        .iter()
        .filter_map(|row| row["symbol_name"].as_str().map(str::to_owned))
        .collect()
}

/// Over a lane, `dead` is the base's list with the delta's edits applied. It
/// cannot see two things the delta does: a base symbol whose only caller the
/// delta deleted is dead and is not listed, and a symbol the delta adds with no
/// caller is dead and is not listed. Either the answer lists them or it says,
/// in the field the engine already uses for "the producer did not see
/// everything", that the delta may have made more symbols dead. A silent,
/// complete-looking list is the failure.
#[test]
fn dead_over_a_lane_never_silently_omits_what_the_delta_made_dead() {
    let fx = Fixture::new();
    let main = fx.main();
    // `gamma` runs as b.py's entry, so alpha's only caller is live in the
    // base. Under iterative dead peeling (#300) an uncalled `gamma` would make
    // alpha dead before the delta touched anything, and case (a) would prove
    // nothing about the delta.
    fs::write(
        main.join("src/b.py"),
        "from a import alpha\n\n\ndef gamma():\n    return alpha()\n\n\nif __name__ == \"__main__\":\n    gamma()\n",
    )
    .unwrap();
    git(&main, &["add", "."]);
    git(&main, &["commit", "-qm", "entry"]);
    git(
        &main,
        &["worktree", "add", "-q", "--detach", "../lane_entry"],
    );
    fx.build_main();
    let lane = fx.at("lane_entry");

    let base_dead = json_of(&fx.devmap(&fx.main(), &["--json", "dead"]));
    assert!(
        !dead_names(&base_dead).iter().any(|n| n.contains("alpha")),
        "the fixture's alpha has a caller in the base: {base_dead}"
    );

    let seed_out = fx.devmap(&lane, &["--json", "seed", "--stacked"]);
    assert!(seed_out.status.success(), "{}", stderr(&seed_out));
    // (a) b.py held the only caller of alpha; the lane deletes it.
    fs::remove_file(lane.join("src/b.py")).unwrap();
    // (b) a symbol the delta adds, with no caller.
    fs::write(
        lane.join("src/c.py"),
        "def orphan_added_by_the_delta():\n    return 3\n",
    )
    .unwrap();
    let sync_out = fx.devmap(&lane, &["--json", "seed", "--sync-delta"]);
    assert!(sync_out.status.success(), "{}", stderr(&sync_out));

    let dead = json_of(&fx.devmap(&lane, &["--json", "dead"]));
    let names = dead_names(&dead);
    let marked = dead["walk_incomplete"]
        .as_str()
        .is_some_and(|reason| reason.contains("delta"));
    for (case, name) in [
        ("the delta deleted the only caller", "alpha"),
        (
            "the delta added a symbol with no caller",
            "orphan_added_by_the_delta",
        ),
    ] {
        assert!(
            names.iter().any(|n| n.contains(name)) || marked,
            "{case}: `dead` over the lane neither lists {name} nor says the delta may have made \
             more symbols dead: {dead}"
        );
    }
}

/// The sentence `walk_incomplete` carries for an edit the delta has not
/// ingested. The MCP server says the same thing; both are one function.
const UNSYNCED: &str = "edited file(s) are not in the stacked delta yet";

/// A lane answers from a base plus a delta that a detached hook syncs. When the
/// hook lags, every rerouted CLI command must say which edited files its answer
/// does not cover, in `--json` and in the human output, and the commands that
/// do not go through the engine's freshness exit (`literals`, `doc-drift`,
/// `savings`) must also carry the delta's freshness stamp.
#[test]
fn every_rerouted_cli_command_names_the_edits_a_lane_answer_does_not_cover() {
    let fx = Fixture::new();
    fx.build_main();
    let lane = fx.at("lane");
    let seed_out = fx.devmap(&lane, &["--json", "seed", "--stacked"]);
    assert!(seed_out.status.success(), "{}", stderr(&seed_out));

    // One synced edit, so the lane has a delta, then one the hook has not synced.
    fs::write(
        lane.join("src/a.py"),
        "def alpha():\n    return beta()\n\n\ndef beta():\n    return 1\n\n\ndef synced_delta_fn():\n    return beta()\n",
    )
    .unwrap();
    let sync_out = fx.devmap(&lane, &["--json", "seed", "--sync-delta"]);
    assert!(sync_out.status.success(), "{}", stderr(&sync_out));
    fs::write(
        lane.join("src/c.py"),
        "def unsynced_after_delta():\n    return 'UNSYNCED_LITERAL'\n",
    )
    .unwrap();

    let commands: [&[&str]; 12] = [
        &["impact", "--", "beta"],
        &["literals", "--", "UNSYNCED_LITERAL"],
        &["doc-drift"],
        &["savings"],
        &["search", "--", "alpha"],
        &["explore", "--", "alpha"],
        &["deps", "--", "src/a.py"],
        &["dead"],
        &["clones"],
        &["neighbors", "--", "beta"],
        &["skeleton", "--", "src/a.py"],
        &["affected", "--", "beta"],
    ];
    for args in commands {
        let mut json_args = vec!["--json"];
        json_args.extend_from_slice(args);
        let answer = json_of(&fx.devmap(&lane, &json_args));
        let walk = answer["walk_incomplete"].as_str().unwrap_or_default();
        assert!(
            walk.contains(UNSYNCED) && walk.contains("src/c.py"),
            "`devmap {args:?}` over a lagging lane must say which edit it does not cover: {answer}"
        );

        let human = fx.devmap(&lane, args);
        assert!(human.status.success(), "{}", stderr(&human));
        let text = String::from_utf8_lossy(&human.stdout);
        assert!(
            text.contains(UNSYNCED) && text.contains("src/c.py"),
            "`devmap {args:?}` human output must print the same warning: {text}"
        );
    }

    for args in [
        &["literals", "--", "UNSYNCED_LITERAL"][..],
        &["doc-drift"],
        &["savings"],
    ] {
        let mut json_args = vec!["--json"];
        json_args.extend_from_slice(args);
        let answer = json_of(&fx.devmap(&lane, &json_args));
        assert!(
            answer["source_freshness"]["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("stacked delta")),
            "`devmap {args:?}` must carry the delta's freshness stamp: {answer}"
        );
    }

    // A plain (non-lane) store's answers are untouched.
    let plain = json_of(&fx.devmap(&fx.main(), &["--json", "impact", "--", "beta"]));
    assert!(
        plain["walk_incomplete"]
            .as_str()
            .is_none_or(|reason| !reason.contains("stacked")),
        "{plain}"
    );
}

/// `dead` over a lane must not list a base cycle whose file the delta deleted.
/// Since #298 a dirty lane recomputes the component scan over the merged
/// graph (base plus delta) instead of dropping it, so the answer carries a
/// recomputed cluster list without the deleted cycle, and no
/// `dead_clusters_incomplete` notice, because nothing was dropped.
#[test]
fn dead_over_a_lane_does_not_list_a_cycle_the_delta_deleted() {
    let fx = Fixture::new();
    let main = fx.main();
    fs::write(
        main.join("src/cyc.py"),
        "def cyc_one():\n    return cyc_two()\n\n\ndef cyc_two():\n    return cyc_three()\n\n\ndef cyc_three():\n    return cyc_one()\n",
    )
    .unwrap();
    git(&main, &["add", "."]);
    git(&main, &["commit", "-qm", "cycle"]);
    git(&main, &["worktree", "add", "-q", "--detach", "../lane2"]);
    fx.build_main();
    let base = json_of(&fx.devmap(&main, &["--json", "dead"]));
    assert!(
        base["dead_clusters"].to_string().contains("cyc_one"),
        "the fixture's cycle is an abandoned cluster in the base: {base}"
    );

    let lane = fx.at("lane2");
    let seeded = fx.devmap(&lane, &["--json", "seed", "--stacked"]);
    assert!(seeded.status.success(), "{}", stderr(&seeded));
    fs::remove_file(lane.join("src/cyc.py")).unwrap();
    let synced = fx.devmap(&lane, &["--json", "seed", "--sync-delta"]);
    assert!(synced.status.success(), "{}", stderr(&synced));

    let dead = json_of(&fx.devmap(&lane, &["--json", "dead"]));
    assert!(
        !dead.to_string().contains("cyc_one"),
        "the deleted cycle is still listed: {dead}"
    );
    assert!(
        dead["dead_clusters"].is_array(),
        "the component scan is recomputed over the merged graph, not dropped: {dead}"
    );
    assert!(
        dead.get("dead_clusters_incomplete")
            .is_none_or(Value::is_null),
        "a recomputed scan is complete, so it carries no dropped-scan notice: {dead}"
    );
}

// ---------------------------------------------------------------------------
// Attack round on port lane Y (P7). Tests named `atk_*`. A test whose doc says
// "FAILS = finding" fails on 0cbe4c6d by design; the others hold and are kept
// as regressions.
// ---------------------------------------------------------------------------

/// The CSR's stamped generation (u64 LE at byte 16 of the 80-byte header).
fn csr_generation(path: &Path) -> u64 {
    let bytes = fs::read(path).unwrap();
    u64::from_le_bytes(bytes[16..24].try_into().unwrap())
}

fn latest_generation(root: &Path) -> u64 {
    scalar::<i64>(root, "SELECT max(id) FROM generations") as u64
}

/// FAILS = finding (MEDIUM, pre-existing on 79468e96, propagated by the matching
/// branch). A donor store that was deleted and rebuilt keeps an orphan `.csr`
/// whose generation is AHEAD of the new store's. The matching-tree seed copies
/// it unconditionally, so the lane's store (generation 1) sits beside a CSR
/// stamped generation 3; GitPulse accepts that CSR the moment the lane reaches
/// generation 3, whatever graph it holds.
#[test]
fn atk_a_donor_csr_stamped_ahead_of_the_donor_store_is_not_copied_into_the_lane() {
    let fx = Fixture::new();
    fx.build_main();
    let donor_csr = fx.main().join(".devmap/codeintel/devmap.sqlite.csr");
    // A real CSR (from a seeded lane), restamped to generation 3.
    let cold = fx.at("cold");
    let out = fx.devmap(&cold, &["--json", "seed"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let mut bytes = fs::read(cold.join(".devmap/codeintel/devmap.sqlite.csr")).unwrap();
    bytes[16..24].copy_from_slice(&3u64.to_le_bytes());
    fs::write(&donor_csr, bytes).unwrap();
    assert_eq!(latest_generation(&fx.main()), 1);

    let lane = fx.at("lane");
    let out = fx.devmap(&lane, &["--json", "seed"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let lane_csr = lane.join(".devmap/codeintel/devmap.sqlite.csr");
    if lane_csr.is_file() {
        assert!(
            csr_generation(&lane_csr) <= latest_generation(&lane),
            "lane store is generation {} but its CSR is stamped generation {}",
            latest_generation(&lane),
            csr_generation(&lane_csr)
        );
    }
}

/// Two `devmap seed` processes at once on one lane: exactly one places, the
/// other is refused, nothing staged is left, the store is intact and its CSR
/// carries the store's generation.
#[test]
fn atk_two_concurrent_standalone_seeds_place_exactly_one_store() {
    for diverge in [false, true] {
        let fx = Fixture::new();
        fx.build_main();
        let lane = fx.at("lane");
        if diverge {
            edit(&lane);
        }
        let spawn = || {
            Command::new(env!("CARGO_BIN_EXE_devmap"))
                .arg("--root")
                .arg(&lane)
                .args(["--json", "seed"])
                .current_dir(&fx.base)
                .env_remove("DEVMAP_HOME")
                .env("DEVMAP_AUTOSPAWN", "0")
                .env("TOKIO_WORKER_THREADS", "2")
                .env("RAYON_NUM_THREADS", "2")
                .output()
        };
        let (a, b) = std::thread::scope(|s| {
            let a = s.spawn(spawn);
            let b = s.spawn(spawn);
            (a.join().unwrap().unwrap(), b.join().unwrap().unwrap())
        });
        let ok = [a.status.success(), b.status.success()];
        assert_eq!(
            ok.iter().filter(|x| **x).count(),
            1,
            "diverge={diverge}: exactly one seed must place; a: {} b: {}",
            stderr(&a),
            stderr(&b)
        );
        assert_eq!(
            seed_leftovers(&lane),
            Vec::<String>::new(),
            "diverge={diverge}"
        );
        let check: String = scalar(&lane, "PRAGMA integrity_check");
        assert_eq!(check, "ok");
        assert_eq!(
            csr_generation(&lane.join(".devmap/codeintel/devmap.sqlite.csr")),
            latest_generation(&lane)
        );
    }
}

/// A sidecar of every kind already sitting beside the absent final store is
/// swept, for the matching path and the diverged path, and none of them reaches
/// the placed store.
#[test]
fn atk_preplanted_sidecars_of_every_kind_never_reach_the_placed_store() {
    for diverge in [false, true] {
        let fx = Fixture::new();
        fx.build_main();
        let lane = fx.at("lane");
        if diverge {
            edit(&lane);
        }
        let ci = lane.join(".devmap/codeintel");
        fs::create_dir_all(&ci).unwrap();
        for (name, len) in [
            ("devmap.sqlite-wal", 4096usize),
            ("devmap.sqlite-shm", 32768),
            ("devmap.sqlite-journal", 512),
        ] {
            fs::write(ci.join(name), vec![0xA5u8; len]).unwrap();
        }
        fs::write(ci.join("devmap.sqlite.csr"), b"garbage").unwrap();
        fs::write(ci.join("devmap.sqlite.artifacts.json"), b"{\"garbage\":1}").unwrap();

        let out = fx.devmap(&lane, &["--json", "seed"]);
        assert!(out.status.success(), "diverge={diverge}: {}", stderr(&out));
        let check: String = scalar(&lane, "PRAGMA integrity_check");
        assert_eq!(check, "ok", "diverge={diverge}");
        assert_eq!(
            csr_generation(&ci.join("devmap.sqlite.csr")),
            latest_generation(&lane),
            "diverge={diverge}: the CSR beside the store is not the store's generation"
        );
        let stamp = ci.join("devmap.sqlite.artifacts.json");
        if stamp.exists() {
            assert_ne!(
                fs::read(&stamp).unwrap(),
                b"{\"garbage\":1}",
                "diverge={diverge}"
            );
        }
        assert_eq!(
            seed_leftovers(&lane),
            Vec::<String>::new(),
            "diverge={diverge}"
        );
    }
}

/// A symlink planted as the final `.csr` or `-wal` is unlinked, never followed:
/// the file it points at is untouched.
#[cfg(unix)]
#[test]
fn atk_a_symlinked_final_sidecar_is_unlinked_not_followed() {
    let fx = Fixture::new();
    fx.build_main();
    let lane = fx.at("lane");
    let ci = lane.join(".devmap/codeintel");
    fs::create_dir_all(&ci).unwrap();
    let victim = fx.base.join("victim");
    fs::write(&victim, "VICTIM").unwrap();
    std::os::unix::fs::symlink(&victim, ci.join("devmap.sqlite.csr")).unwrap();
    std::os::unix::fs::symlink(&victim, ci.join("devmap.sqlite-wal")).unwrap();
    let out = fx.devmap(&lane, &["--json", "seed"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(fs::read_to_string(&victim).unwrap(), "VICTIM");
}

/// Same tree, different HEAD, a donor with several generations: the seed keeps
/// history, and the next plain build normalises it with no orphaned
/// `seed_rebind` and no change of generation.
#[test]
fn atk_same_tree_other_head_then_a_plain_build_normalises_history() {
    let fx = Fixture::new();
    fx.build_main();
    let main = fx.main();
    fs::write(main.join("src/e1.py"), "def e1():\n    return 1\n").unwrap();
    git(&main, &["add", "src"]);
    git(&main, &["commit", "-qm", "e1"]);
    let out = fx.devmap(&main, &["build"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let lane = fx.at("lane");
    git(&lane, &["checkout", "-q", "--detach", &head_of(&main)]);
    git(&lane, &["commit", "-q", "--allow-empty", "-m", "empty"]);
    let out = fx.devmap(&lane, &["--json", "seed"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let rows = generation_rows(&lane);
    let last = rows.last().unwrap().0;
    assert_eq!(rows.last().unwrap().2, head_of(&lane));
    let out = fx.devmap(&lane, &["--json", "build"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let rows = generation_rows(&lane);
    assert_eq!(
        rows.last().unwrap().0,
        last,
        "a plain build must not add a generation"
    );
    let lane_root = lane.to_string_lossy().into_owned();
    assert!(
        rows.iter().all(|(_, root, _)| *root == lane_root),
        "history not normalised after the first build: {rows:?}"
    );
    let rebind: i64 = scalar(&lane, "SELECT count(*) FROM seed_rebind");
    assert_eq!(rebind, 0, "orphaned seed_rebind after a normalising build");
}

/// A seed of every kind of lane-tree difference is the graph a plain build of
/// that tree would produce: a build right after the seed has nothing to do.
#[cfg(unix)]
#[test]
fn atk_a_seeded_store_is_what_a_build_of_the_lane_tree_would_write() {
    type Setup = fn(&Path);
    let cases: [(&str, Setup); 8] = [
        ("ignored file", |l| {
            fs::write(l.join(".gitignore"), "*.log\n").unwrap();
            fs::write(l.join("junk.log"), "x").unwrap();
        }),
        ("untracked source", |l| {
            fs::write(l.join("src/zed.py"), "def zed():\n    return 9\n").unwrap();
        }),
        ("staged source", |l| {
            fs::write(l.join("src/zed.py"), "def zed():\n    return 9\n").unwrap();
            git(l, &["add", "src/zed.py"]);
        }),
        ("mode only", |l| {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(l.join("src/a.py"), fs::Permissions::from_mode(0o755)).unwrap();
        }),
        ("crlf rewrite", |l| {
            let t = fs::read_to_string(l.join("src/a.py")).unwrap();
            fs::write(l.join("src/a.py"), t.replace('\n', "\r\n")).unwrap();
        }),
        ("symlink added", |l| {
            std::os::unix::fs::symlink("a.py", l.join("src/link.py")).unwrap();
        }),
        ("case-only rename", |l| {
            git(l, &["mv", "src/b.py", "src/B.py"])
        }),
        ("nested repository", |l| {
            fs::create_dir_all(l.join("vendor/x")).unwrap();
            fs::write(l.join("vendor/x/v.py"), "def vx():\n    return 1\n").unwrap();
            git(&l.join("vendor/x"), &["init", "-q"]);
        }),
    ];
    for (name, setup) in cases {
        let fx = Fixture::new();
        fx.build_main();
        let lane = fx.at("lane");
        setup(&lane);
        let out = fx.devmap(&lane, &["--json", "seed"]);
        assert!(out.status.success(), "{name}: {}", stderr(&out));
        let before = fs::read(store(&lane)).map(|_| ()).is_ok();
        assert!(before, "{name}: no store placed");
        let gen_before: Option<i64> = Connection::open(store(&lane))
            .unwrap()
            .query_row("SELECT max(id) FROM generations", [], |r| r.get(0))
            .unwrap();
        let out = fx.devmap(&lane, &["--json", "build"]);
        assert!(out.status.success(), "{name}: {}", stderr(&out));
        let json: Value = serde_json::from_slice(&out.stdout).unwrap();
        let d = &json["file_progress"]["delta"];
        assert_eq!(
            (
                d["added"].as_i64(),
                d["changed"].as_i64(),
                d["removed"].as_i64()
            ),
            (Some(0), Some(0), Some(0)),
            "{name}: the seeded graph disagrees with the lane's tree: {d}"
        );
        let gen_after: Option<i64> = Connection::open(store(&lane))
            .unwrap()
            .query_row("SELECT max(id) FROM generations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            gen_before, gen_after,
            "{name}: a build after the seed wrote a generation"
        );
    }
}

/// FAILS = finding (LOW, pre-existing semantics of plain `build`). With the lane's
/// HEAD unreadable the matching-tree seed refuses, but the diverged seed places
/// a store whose latest generation is stamped `head_sha = "unavailable"`.
#[test]
fn atk_an_unreadable_head_refuses_a_diverged_seed_like_a_matching_one() {
    for diverge in [false, true] {
        let fx = Fixture::new();
        fx.build_main();
        let lane = fx.at("lane");
        if diverge {
            edit(&lane);
        }
        let gitdir = fs::read_to_string(lane.join(".git")).unwrap();
        let gitdir = PathBuf::from(gitdir.trim().trim_start_matches("gitdir: "));
        fs::write(gitdir.join("HEAD"), "garbage\n").unwrap();
        let out = fx.devmap(&lane, &["--json", "seed"]);
        assert!(
            !out.status.success(),
            "diverge={diverge}: a seed with an unreadable HEAD placed a store stamped {:?}",
            Connection::open(store(&lane))
                .and_then(|c| c.query_row(
                    "SELECT head_sha FROM generations ORDER BY id DESC LIMIT 1",
                    [],
                    |r| r.get::<_, String>(0)
                ))
                .ok()
        );
        assert!(!store(&lane).exists());
        assert_eq!(seed_leftovers(&lane), Vec::<String>::new());
    }
}

/// The `build --seed-from` site of the same rule as the standalone seed above: a
/// donor CSR stamped for a generation the donor's store does not have is not
/// carried into the lane, and the CSR the lane ends with is its own store's.
#[test]
fn a_seed_from_build_does_not_carry_a_donor_csr_stamped_for_another_generation() {
    let fx = Fixture::new();
    fx.build_main();
    let main = fx.main();
    let donor_csr = main.join(".devmap/codeintel/devmap.sqlite.csr");
    let cold = fx.at("cold");
    let out = fx.devmap(&cold, &["--json", "seed"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let mut bytes = fs::read(cold.join(".devmap/codeintel/devmap.sqlite.csr")).unwrap();
    bytes[16..24].copy_from_slice(&3u64.to_le_bytes());
    fs::write(&donor_csr, bytes).unwrap();
    assert_eq!(latest_generation(&main), 1);

    let lane = fx.at("lane");
    let out = fx.devmap(&lane, &["build", "--seed-from", main.to_str().unwrap()]);
    assert!(out.status.success(), "{}", stderr(&out));
    let lane_csr = lane.join(".devmap/codeintel/devmap.sqlite.csr");
    assert!(lane_csr.is_file(), "the lane keeps a CSR of its own store");
    assert_eq!(
        csr_generation(&lane_csr),
        latest_generation(&lane),
        "the lane's CSR must carry its store's generation, not the donor orphan's"
    );
}

/// The stamp the seed places is one the next `build --manifest` can use: that
/// build proves the artifacts current and serializes nothing. Existence of the
/// stamp file alone (above) does not show this.
#[test]
fn the_next_manifest_build_after_a_diverged_seed_skips_the_artifact_work() {
    let fx = Fixture::new();
    fx.build_main();
    let lane = fx.at("lane");
    edit(&lane);
    let out = fx.devmap(&lane, &["--json", "seed"]);
    assert!(out.status.success(), "{}", stderr(&out));

    let out = fx.devmap(&lane, &["--json", "build", "--manifest"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        json_of(&out)["manifest"]["artifacts_unchanged"],
        serde_json::json!(true),
        "the seeded stamp did not let the next manifest skip"
    );
}

/// Place a donor CSR that `kind` makes unusable, seed a lane from it by each
/// entry point, and return the lane for the caller's assertions.
#[cfg(unix)]
fn seed_lane_over_bad_donor_csr(kind: &str, standalone: bool) -> (Fixture, PathBuf, Output) {
    let fx = Fixture::new();
    fx.build_main();
    let main = fx.main();
    let donor_csr = main.join(".devmap/codeintel/devmap.sqlite.csr");
    match kind {
        "corrupt header" => fs::write(&donor_csr, b"not a csr header").unwrap(),
        "directory" => fs::create_dir_all(&donor_csr).unwrap(),
        "dangling symlink" => {
            std::os::unix::fs::symlink(main.join("no-such-csr"), &donor_csr).unwrap()
        }
        "missing" => {}
        other => panic!("unknown kind {other}"),
    }
    let lane = fx.at("lane");
    let out = if standalone {
        fx.devmap(&lane, &["--json", "seed"])
    } else {
        fx.devmap(&lane, &["build", "--seed-from", main.to_str().unwrap()])
    };
    (fx, lane, out)
}

/// A donor CSR whose header cannot be opened is not placed: the lane gets a
/// fresh CSR of its own store, and the fallback is said on stderr.
#[cfg(unix)]
#[test]
fn a_corrupt_donor_csr_is_replaced_by_a_fresh_one_and_the_fallback_is_reported() {
    for standalone in [true, false] {
        let (_fx, lane, out) = seed_lane_over_bad_donor_csr("corrupt header", standalone);
        assert!(out.status.success(), "{}", stderr(&out));
        let lane_csr = lane.join(".devmap/codeintel/devmap.sqlite.csr");
        assert_eq!(
            csr_generation(&lane_csr),
            latest_generation(&lane),
            "standalone={standalone}"
        );
        assert!(
            stderr(&out).contains("unreadable"),
            "standalone={standalone}: the fallback was silent: {}",
            stderr(&out)
        );
    }
}

/// A donor with no usable CSR (absent, a directory, a dangling symlink) still
/// leaves the lane with a CSR of its own store, by either entry point.
#[cfg(unix)]
#[test]
fn a_donor_without_a_regular_csr_file_gives_the_lane_a_fresh_one_by_either_entry_point() {
    for kind in ["missing", "directory", "dangling symlink"] {
        for standalone in [true, false] {
            let (_fx, lane, out) = seed_lane_over_bad_donor_csr(kind, standalone);
            assert!(
                out.status.success(),
                "{kind}/{standalone}: {}",
                stderr(&out)
            );
            let lane_csr = lane.join(".devmap/codeintel/devmap.sqlite.csr");
            assert!(
                fs::symlink_metadata(&lane_csr).is_ok_and(|m| m.is_file()),
                "{kind}/standalone={standalone}: no CSR was placed"
            );
            assert_eq!(
                csr_generation(&lane_csr),
                latest_generation(&lane),
                "{kind}/standalone={standalone}"
            );
        }
    }
}

/// A lane's lease claims a generation, a `HEAD` and a donor root. A lease whose
/// claim disagrees with the base it admitted is refused by every command that
/// opens the lane, naming the field, and `status` never reports the lease's
/// generation as the base's.
#[test]
fn a_lease_that_disagrees_with_its_base_is_refused_by_every_lane_command() {
    let fx = Fixture::new();
    fx.build_main();
    let lane = fx.at("lane");
    let seed_out = fx.devmap(&lane, &["--json", "seed", "--stacked"]);
    assert!(seed_out.status.success(), "{}", stderr(&seed_out));
    let lease_file = lane.join(".devmap/codeintel/stack_lease.json");
    let honest = fs::read(&lease_file).unwrap();
    let honest_json: Value = serde_json::from_slice(&honest).unwrap();
    let forged_generation = honest_json["generation_id"].as_u64().unwrap() + 41;

    let cases = [
        ("generation_id", serde_json::json!(forged_generation)),
        (
            "head_sha",
            serde_json::json!("0123456789abcdef0123456789abcdef01234567"),
        ),
        (
            "source_repo_root",
            serde_json::json!("/nonexistent/some/other/repo"),
        ),
        (
            "source_repo_root",
            serde_json::json!(lane.canonicalize().unwrap().to_string_lossy()),
        ),
    ];
    // Every (case, command) pair is tried and the failures reported together.
    let mut unguarded = Vec::new();
    for (field, forged) in cases {
        let mut tampered = honest_json.clone();
        tampered[field] = forged.clone();
        fs::write(&lease_file, serde_json::to_vec_pretty(&tampered).unwrap()).unwrap();

        for args in [
            &["--json", "impact", "alpha"][..],
            &["--json", "search", "--", "alpha"][..],
            &["--json", "seed", "--sync-delta"][..],
        ] {
            let out = fx.devmap(&lane, args);
            if out.status.success() {
                unguarded.push(format!("{field} = {forged}: `{args:?}` answered over a lease that disagrees with its base"));
            } else if !stderr(&out).contains(&format!("lease {field}")) {
                unguarded.push(format!(
                    "{field}: `{args:?}` did not name the field: {}",
                    stderr(&out)
                ));
            }
        }

        let status = fx.devmap(&lane, &["--json", "status"]);
        let st: Value = serde_json::from_slice(&status.stdout).unwrap();
        if st["query_ready"] != Value::Bool(false) {
            unguarded.push(format!(
                "{field} = {forged}: status stayed query_ready: {st}"
            ));
        }
        if !st["degraded_reason"]
            .as_str()
            .unwrap_or_default()
            .contains(&format!("lease {field}"))
        {
            unguarded.push(format!("{field}: status did not name the field: {st}"));
        }
        if st.get("stacked").is_some() {
            unguarded.push(format!(
                "{field}: status reported a lease generation the base does not hold: {st}"
            ));
        }
    }
    assert!(
        unguarded.is_empty(),
        "lease claims that were not refused: {unguarded:#?}"
    );
}

// ---------------------------------------------------------------------------
// ft-258f2788: the resolution-reuse binding names a generation row, so a seeded
// lane keeps the donor's reuse cache instead of resolving every file twice.
// ---------------------------------------------------------------------------

fn text_of(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// Twenty files that mention nothing else, in every checkout: an affected
/// closure that is half the tree or more is not narrowed, so two files cannot
/// show reuse. The same bytes in the donor and the lanes keep their trees equal.
fn add_fillers(fx: &Fixture) {
    for name in ["main", "lane", "cold"] {
        let src = fx.at(name).join("src");
        for index in 0..20 {
            fs::write(
                src.join(format!("filler_{index}.py")),
                format!("def filler_{index}():\n    return {index}\n"),
            )
            .unwrap();
        }
    }
}

fn build_text(fx: &Fixture, root: &Path) -> String {
    let out = fx.devmap(root, &["build", "--manifest"]);
    assert!(out.status.success(), "{}", stderr(&out));
    text_of(&out)
}

/// Edits only the body of `gamma` in `b.py`, leaving all non-body declarations
/// and imports unchanged so the affected closure is that one file and the
/// seeded reuse cache applies.
fn edit_b(root: &Path, rev: u32) {
    fs::write(
        root.join("src/b.py"),
        format!("from a import alpha\n\n\ndef gamma():\n    return alpha() + {rev}\n"),
    )
    .unwrap();
}

/// The seeded lane and a cold lane carry the same edits (`revs` of `b.py`);
/// their graphs agree.
fn assert_lane_equals_cold(fx: &Fixture, lane: &Path, revs: &[u32]) {
    let cold = fx.at("cold");
    for rev in revs {
        edit_b(&cold, *rev);
    }
    let out = fx.devmap(&cold, &["build", "--manifest"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(graph(lane), graph(&cold));
}

#[test]
fn a_seed_from_build_keeps_the_donors_reuse_cache_for_the_next_edit() {
    let fx = Fixture::new();
    add_fillers(&fx);
    fx.build_main();
    let lane = fx.at("lane");
    edit_b(&lane, 1);
    let seeded = text_of(&seeded_build(&fx, &lane, &fx.main()));
    assert!(
        seeded.contains("Resolved 1 of 22 files"),
        "the seed build reuses the donor's cache; output was:\n{seeded}"
    );
    edit_b(&lane, 2);
    let next = build_text(&fx, &lane);
    assert!(
        next.contains("Resolved 1 of 22 files"),
        "the next edit reuses the cache the seed build left; output was:\n{next}"
    );
    assert_lane_equals_cold(&fx, &lane, &[1, 2]);
}

#[test]
fn a_diverged_devmap_seed_keeps_the_donors_reuse_cache_for_the_next_edit() {
    let fx = Fixture::new();
    add_fillers(&fx);
    fx.build_main();
    let lane = fx.at("lane");
    edit_b(&lane, 1);
    let out = fx.devmap(&lane, &["--json", "seed"]);
    assert!(out.status.success(), "{}", stderr(&out));
    edit_b(&lane, 2);
    let next = build_text(&fx, &lane);
    assert!(
        next.contains("Resolved 1 of 22 files"),
        "the edit after a diverged seed reuses the cache; output was:\n{next}"
    );
    assert_lane_equals_cold(&fx, &lane, &[1, 2]);
}

#[test]
fn a_matching_devmap_seed_copies_a_binding_that_is_still_valid() {
    let fx = Fixture::new();
    add_fillers(&fx);
    fx.build_main();
    let lane = fx.at("lane");
    let out = fx.devmap(&lane, &["--json", "seed"]);
    assert!(out.status.success(), "{}", stderr(&out));
    edit_b(&lane, 1);
    let next = build_text(&fx, &lane);
    assert!(
        next.contains("Resolved 1 of 22 files"),
        "the first edit after a matching seed reuses the copied cache; output was:\n{next}"
    );
    edit_b(&lane, 2);
    build_text(&fx, &lane);
    assert_lane_equals_cold(&fx, &lane, &[1, 2]);
}

/// A drain after seeding does not leave the copied binding in charge: the
/// copied binding names the donor's generation, the drain commits a newer one
/// and, since the daemon shares the reuse cache (PR #124), rebinds the cache to
/// the generation it committed. The next edit then reuses what the drain
/// resolved, and the graph is still a cold build's: `c.py`, unchanged since
/// the seed, binds the `late` the drain added.
#[test]
fn a_drain_after_seeding_unbinds_the_copied_cache() {
    const USER: &str = "from a import late\n\n\ndef user():\n    return late()\n";
    let fx = Fixture::new();
    add_fillers(&fx);
    let lane = fx.at("lane");
    for root in [fx.main(), lane.clone()] {
        fs::write(root.join("src/c.py"), USER).unwrap();
    }
    let build_out = fx.devmap(&fx.main(), &["build", ".", "--lsp"]);
    assert!(build_out.status.success(), "{}", stderr(&build_out));
    let out = fx.devmap(&lane, &["--json", "seed"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let binding = devmap_extract::paths::state_dir(&lane)
        .join(devmap_resolve::resolver::resolution_reuse_dir_name())
        .join("generation.json");
    let bound_generation = |what: &str| -> u64 {
        let text = fs::read_to_string(&binding)
            .unwrap_or_else(|error| panic!("{what}: {}: {error}", binding.display()));
        serde_json::from_str::<Value>(&text).unwrap()["generation_id"]
            .as_u64()
            .unwrap_or_else(|| panic!("{what}: the binding names no generation: {text}"))
    };
    let copied = bound_generation("the seed copies the donor's binding");

    let a = lane.join("src/a.py");
    let mut text = fs::read_to_string(&a).unwrap();
    text.push_str("\n\ndef late():\n    return 3\n");
    fs::write(&a, text).unwrap();
    let lane_store = devmap_store::Store::open(store(&lane)).unwrap();
    lane_store
        .enqueue_pending_paths(&[a.to_string_lossy().into_owned()])
        .unwrap();
    let daemon = devmap_serve::Daemon::new(lane_store, lane.clone());
    assert_eq!(daemon.drain_pending_batch().unwrap(), 1);
    drop(daemon);
    let drained: i64 = scalar(&lane, "SELECT MAX(id) FROM generations");
    let rebound = bound_generation("the drain rebinds the shared cache");
    assert_ne!(
        rebound, copied,
        "the copied binding still names the donor's generation after a drain"
    );
    assert_eq!(
        Some(rebound),
        u64::try_from(drained).ok(),
        "the drain binds the cache to the generation it committed"
    );

    edit_b(&lane, 1);
    let next = build_text(&fx, &lane);
    assert!(
        next.contains("Resolved 1 of 23 files"),
        "the edit after a drain reuses the cache the drain bound; output was:\n{next}"
    );
    let user_binds_late: i64 = scalar(
        &lane,
        "SELECT COUNT(*) FROM edge_rows
          WHERE valid_to IS NULL
            AND source_symbol LIKE 'src/c.py%'
            AND target_symbol LIKE '%::late'",
    );
    assert!(
        user_binds_late > 0,
        "the unchanged c.py binds the definition the drain added; output was:\n{next}"
    );
    let cold = fx.at("cold");
    fs::write(cold.join("src/c.py"), USER).unwrap();
    fs::write(cold.join("src/a.py"), fs::read_to_string(&a).unwrap()).unwrap();
    edit_b(&cold, 1);
    let out = fx.devmap(&cold, &["build", "--manifest"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(graph(&lane), graph(&cold));
}

#[test]
fn stacked_lane_supports_blast_suspects_routes_api_impact_and_shape_check() {
    let fx = Fixture::new();
    // Seed a base route and a client consumer on main before building.
    fs::write(
        fx.main().join("api.py"),
        "from flask import Flask\napp = Flask(__name__)\n\n@app.get('/items')\ndef list_items():\n    return {'id': 1}\n",
    )
    .unwrap();
    fs::write(
        fx.main().join("client.ts"),
        "export async function load() {\n  const res = await fetch('/items');\n  const data = await res.json();\n  return data.id;\n}\n",
    )
    .unwrap();
    git(&fx.main(), &["add", "api.py", "client.ts"]);
    git(&fx.main(), &["commit", "-qm", "add base route"]);
    let base_head = String::from_utf8(
        std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(fx.main())
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();

    fx.build_main();
    let lane = fx.at("lane");
    git(&lane, &["merge", "--ff-only", &base_head]);
    let seed_out = fx.devmap(&lane, &["--json", "seed", "--stacked"]);
    assert!(seed_out.status.success(), "{}", stderr(&seed_out));

    // Add a new route, a consumer, and a commit on the stacked branch.
    fs::write(
        lane.join("delta_api.py"),
        "from flask import Flask\napp = Flask(__name__)\n\n@app.post('/orders')\ndef create_order():\n    return {'order_id': 1}\n",
    )
    .unwrap();
    fs::write(
        lane.join("delta_client.ts"),
        "export async function submit() {\n  const res = await fetch('/orders', { method: 'POST' });\n  const body = await res.json();\n  return body.order_id;\n}\n",
    )
    .unwrap();
    fs::write(lane.join("src/a.py"), "def leaf():\n    return 42\n").unwrap();
    git(&lane, &["add", "."]);
    git(&lane, &["commit", "-qm", "stacked branch commit"]);
    let lane_head = String::from_utf8(
        std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&lane)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();

    let sync_out = fx.devmap(&lane, &["--json", "seed", "--sync-delta"]);
    assert!(sync_out.status.success(), "{}", stderr(&sync_out));

    // 1. `devmap blast --since <base_head> --json` succeeds and attributes the stacked commit.
    let blast_out = fx.devmap(&lane, &["--json", "blast", "--since", &base_head]);
    assert!(blast_out.status.success(), "{}", stderr(&blast_out));
    let blast_json: Value = serde_json::from_slice(&blast_out.stdout).unwrap();
    assert!(
        blast_json["seeds"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["qualified_name"] == "src/a.py::leaf"),
        "blast should attribute stacked branch commit to src/a.py::leaf: {blast_json}"
    );
    assert!(
        blast_json.get("source_freshness").is_some(),
        "stacked blast JSON must carry source_freshness: {blast_json}"
    );

    // 2. `devmap suspects` succeeds and blames the stacked branch commit.
    let suspects_out = fx.devmap(
        &lane,
        &["--json", "suspects", "leaf", "--since", &base_head],
    );
    assert!(suspects_out.status.success(), "{}", stderr(&suspects_out));
    let suspects_json: Value = serde_json::from_slice(&suspects_out.stdout).unwrap();
    assert!(
        suspects_json["suspects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["commit"] == lane_head),
        "suspects should blame stacked branch commit {lane_head}: {suspects_json}"
    );

    // 3. `devmap routes` includes the newly added stacked route.
    let routes_out = fx.devmap(&lane, &["--json", "routes"]);
    assert!(routes_out.status.success(), "{}", stderr(&routes_out));
    let routes_json: Value = serde_json::from_slice(&routes_out.stdout).unwrap();
    assert!(
        routes_json["routes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["path"] == "/orders"),
        "routes should include /orders from stacked delta: {routes_json}"
    );

    // 4. `devmap api-impact` finds the stacked route and its worktree consumer.
    let impact_out = fx.devmap(&lane, &["--json", "api-impact", "/orders"]);
    assert!(impact_out.status.success(), "{}", stderr(&impact_out));
    let impact_json: Value = serde_json::from_slice(&impact_out.stdout).unwrap();
    assert_eq!(impact_json["found"], Value::Bool(true), "{impact_json}");
    assert_eq!(
        impact_json["consumers"].as_array().map(Vec::len),
        Some(1),
        "{impact_json}"
    );

    // 5. `devmap shape-check` succeeds on the stacked lane.
    let shape_out = fx.devmap(&lane, &["--json", "shape-check"]);
    assert!(shape_out.status.success(), "{}", stderr(&shape_out));
    let shape_json: Value = serde_json::from_slice(&shape_out.stdout).unwrap();
    assert!(
        shape_json["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["route"] == "/orders"),
        "shape-check should include /orders from stacked delta: {shape_json}"
    );

    // Unsynced edit must emit `walk_incomplete` in JSON and `warning:` in text mode.
    fs::write(
        lane.join("unsynced_extra.py"),
        "def pending():\n    return 1\n",
    )
    .unwrap();
    let unsynced_json_out = fx.devmap(&lane, &["--json", "routes"]);
    assert!(
        unsynced_json_out.status.success(),
        "{}",
        stderr(&unsynced_json_out)
    );
    let unsynced_json: Value = serde_json::from_slice(&unsynced_json_out.stdout).unwrap();
    assert!(
        unsynced_json["walk_incomplete"]
            .as_str()
            .is_some_and(|w| w.contains("unsynced_extra.py")),
        "unsynced edit must emit walk_incomplete in JSON: {unsynced_json}"
    );

    let unsynced_text_out = fx.devmap(&lane, &["routes"]);
    assert!(
        unsynced_text_out.status.success(),
        "{}",
        stderr(&unsynced_text_out)
    );
    let unsynced_text = String::from_utf8_lossy(&unsynced_text_out.stdout);
    assert!(
        unsynced_text.contains("warning:") && unsynced_text.contains("unsynced_extra.py"),
        "unsynced edit must emit warning banner in text mode: {unsynced_text}"
    );
}
