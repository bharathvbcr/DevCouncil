//! `devmap status` says whether an index was built in the checkout it is in.
//!
//! DevCouncil's write gate widens what an agent may write by the subsystems this
//! index declares, and an imported index vouches for itself: its rows and the
//! hashes that match them to the tree come from the same file. So the store has to
//! say that its index was made elsewhere, on every route that places one, and go on
//! saying it until the index is made again from this checkout's files.
//!
//! Each route starts from an index that claims to have been built here, because
//! that is what a forged one says.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde_json::{json, Value};

const KEY: &str = "MDEyMzQ1Njc4OTAxMjM0NTY3ODkwMTIzNDU2Nzg5MDE=";

struct Fixture {
    base: PathBuf,
}

impl Fixture {
    /// `main`, its linked worktrees `lane` and `sibling`, and `clone`, another
    /// repository with the same files.
    fn new() -> Self {
        let base = crate::testdir::create("origin").canonicalize().unwrap();
        let fx = Self { base };
        for repo in ["main", "clone"] {
            let root = fx.base.join(repo);
            fs::create_dir_all(root.join("src")).unwrap();
            fs::write(
                root.join("src/a.py"),
                "def alpha():\n    return beta()\n\n\ndef beta():\n    return 1\n",
            )
            .unwrap();
            fs::write(
                root.join("src/b.py"),
                "from a import alpha\n\n\ndef gamma():\n    return alpha()\n",
            )
            .unwrap();
            git(&root, &["init", "-q"]);
            git(&root, &["add", "."]);
            git(&root, &["commit", "-qm", "fixture"]);
        }
        for lane in ["lane", "sibling"] {
            git(
                &fx.at("main"),
                &["worktree", "add", "-q", "--detach", &format!("../{lane}")],
            );
        }
        fx
    }

    fn at(&self, name: &str) -> PathBuf {
        self.base.join(name).canonicalize().unwrap()
    }

    fn command(&self, root: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_devmap"));
        command
            .arg("--root")
            .arg(root)
            .args(args)
            .current_dir(&self.base)
            .env_remove("DEVMAP_HOME")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GITPULSE_RELAY_URL")
            .env_remove("GITPULSE_RELAY_TOKEN")
            .env_remove("DEVMAP_CACHE_SIGNING_KEY")
            .env("DEVMAP_CACHE_ENCRYPTION_KEY", KEY)
            .env("DEVMAP_AUTOSPAWN", "0")
            .env("TOKIO_WORKER_THREADS", "2")
            .env("RAYON_NUM_THREADS", "2");
        command
    }

    fn run(&self, root: &Path, args: &[&str]) -> Output {
        let out = self.command(root, args).output().unwrap();
        assert!(out.status.success(), "devmap {args:?}: {}", stderr(&out));
        out
    }

    fn origin(&self, root: &Path) -> Value {
        let out = self.run(root, &["status", "--json", "--summary", "--no-daemon"]);
        let status: Value = serde_json::from_slice(&out.stdout).unwrap();
        status["index_origin"].clone()
    }

    fn kind(&self, root: &Path) -> String {
        self.origin(root)["kind"]
            .as_str()
            .unwrap_or("nothing")
            .to_string()
    }

    /// An archive of `clone`'s index, which was built there and says so.
    fn archive(&self) -> PathBuf {
        let clone = self.at("clone");
        self.run(&clone, &["build", "--manifest"]);
        let archive = self.base.join("index.dmc2");
        self.run(&clone, &["cache", "pack", "--out", text(&archive)]);
        archive
    }

    fn unpack(&self, root: &Path, archive: &Path) {
        self.run(
            root,
            &[
                "cache",
                "unpack",
                "--allow-foreign-repo",
                "--in",
                text(archive),
            ],
        );
    }
}

fn text(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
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
            "-c",
            "core.autocrlf=false",
        ])
        .args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        // An encrypted archive opens only in a repository with the same first commit,
        // so `main` and `clone` must not commit in different seconds.
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", stderr(&out));
}

fn store(root: &Path) -> PathBuf {
    root.join(".devmap/codeintel/devmap.sqlite")
}

/// What a staged store left beside the store of `root`.
fn staging(root: &Path) -> Vec<String> {
    fs::read_dir(store(root).parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.contains(".seed-"))
        .collect()
}

fn edit(root: &Path) {
    let path = root.join("src/a.py");
    let mut source = fs::read_to_string(&path).unwrap();
    source.push_str("\n\ndef delta():\n    return alpha()\n");
    fs::write(path, source).unwrap();
}

/// The exported graph and repo map without what two builds of one tree may differ
/// in: the generation's number and the time.
fn exports(root: &Path) -> Vec<Value> {
    fn mask(value: &mut Value) {
        match value {
            Value::Object(map) => {
                for name in ["generation_id", "generated_at", "head_sha"] {
                    map.remove(name);
                }
                map.values_mut().for_each(mask);
            }
            Value::Array(items) => items.iter_mut().for_each(mask),
            _ => {}
        }
    }
    [".devmap/graph/code_graph.json", ".devmap/repo_map.json"]
        .iter()
        .map(|name| {
            let mut doc: Value =
                serde_json::from_slice(&fs::read(root.join(name)).unwrap()).unwrap();
            mask(&mut doc);
            doc
        })
        .collect()
}

#[test]
fn an_index_built_here_says_so_and_keeps_saying_it() {
    let fx = Fixture::new();
    let main = fx.at("main");
    fx.run(&main, &["build", "--manifest"]);
    assert_eq!(
        fx.origin(&main),
        json!({"kind": "built", "repo_root": text(&main), "donor": null})
    );
    edit(&main);
    fx.run(&main, &["build"]);
    assert_eq!(fx.kind(&main), "built", "after an incremental build");
    fx.run(&main, &["build", "--full"]);
    assert_eq!(fx.kind(&main), "built", "after a full build");
    fx.run(&main, &["repair", "--fts"]);
    assert_eq!(fx.kind(&main), "built", "after a repair");
}

#[test]
fn an_unpacked_index_was_imported_until_it_is_built_again() {
    let fx = Fixture::new();
    let main = fx.at("main");
    let archive = fx.archive();
    fx.run(&main, &["build", "--manifest"]);
    fx.unpack(&main, &archive);
    assert_eq!(
        fx.origin(&main),
        json!({"kind": "imported", "repo_root": text(&main), "donor": null})
    );
    // None of these reads every file again.
    fx.run(&main, &["build", "--manifest"]);
    assert_eq!(
        fx.kind(&main),
        "imported",
        "after a build that changed nothing"
    );
    edit(&main);
    fx.run(&main, &["build", "--manifest"]);
    assert_eq!(fx.kind(&main), "imported", "after an incremental build");
    fx.run(&main, &["build", "--manifest", "--verify-rows"]);
    assert_eq!(fx.kind(&main), "imported", "after --verify-rows");
    fx.run(&main, &["repair", "--fts"]);
    assert_eq!(fx.kind(&main), "imported", "after a repair");

    fx.run(&main, &["build", "--manifest", "--full"]);
    assert_eq!(fx.kind(&main), "built", "after a full build");
}

#[test]
fn an_index_over_no_store_is_imported_too() {
    let fx = Fixture::new();
    let main = fx.at("main");
    let archive = fx.archive();
    fx.unpack(&main, &archive);
    assert_eq!(fx.kind(&main), "imported");
}

#[test]
fn a_plaintext_archive_is_imported_too() {
    let fx = Fixture::new();
    let (main, clone) = (fx.at("main"), fx.at("clone"));
    fx.run(&clone, &["build"]);
    let archive = fx.base.join("index.tar.gz");
    let plain = |root: &Path, args: &[&str]| {
        let out = fx
            .command(root, args)
            .env_remove("DEVMAP_CACHE_ENCRYPTION_KEY")
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
    };
    let out = text(&archive);
    plain(
        &clone,
        &["cache", "pack", "--allow-plaintext", "--out", out],
    );
    plain(
        &main,
        &[
            "cache",
            "unpack",
            "--allow-plaintext",
            "--allow-foreign-repo",
            "--in",
            out,
        ],
    );
    assert_eq!(fx.kind(&main), "imported");
}

/// What a full build of an imported index must not do is keep any of it. The
/// digests that let a build reuse a stored row are stored beside the row, so rows
/// changed under honest digests are what tells a rebuild from a relabelling.
#[test]
fn a_full_build_keeps_nothing_of_an_imported_index() {
    let fx = Fixture::new();
    let main = fx.at("main");
    let archive = fx.archive();
    fx.unpack(&main, &archive);
    let forged = Connection::open(store(&main)).unwrap();
    forged
        .execute_batch(
            "UPDATE symbol_texts SET text = replace(text, 'beta', 'forged');
             UPDATE file_payloads SET extraction_json =
                 (SELECT extraction_json FROM file_payloads ORDER BY payload_id LIMIT 1);",
        )
        .unwrap();
    drop(forged);

    fx.run(&main, &["build", "--manifest", "--full"]);
    assert_eq!(
        staging(&main),
        [""; 0],
        "the staged store left files behind"
    );
    let rebuilt = Connection::open(store(&main)).unwrap();
    let left: i64 = rebuilt
        .query_row(
            "SELECT count(*) FROM symbol_texts WHERE text LIKE '%forged%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(left, 0, "rows of the imported index are in the rebuilt one");
    drop(rebuilt);

    // The next incremental build reads the payloads the full one stored.
    edit(&main);
    fx.run(&main, &["build", "--manifest"]);
    let sibling = fx.at("sibling");
    edit(&sibling);
    fx.run(&sibling, &["build", "--manifest"]);
    let (after, cold) = (exports(&main), exports(&sibling));
    assert_eq!(after[0]["nodes"], cold[0]["nodes"]);
    assert_eq!(after[0]["edges"], cold[0]["edges"]);
    assert_eq!(after[1]["subsystems"], cold[1]["subsystems"]);
}

/// Windows cannot rename a new store over one that another process has open. The
/// build says so before it does the work, and leaves the old store as it was.
#[cfg(windows)]
#[test]
fn a_full_build_does_not_start_while_the_store_it_replaces_is_open() {
    let fx = Fixture::new();
    let main = fx.at("main");
    let archive = fx.archive();
    fx.unpack(&main, &archive);
    let reader = Connection::open(store(&main)).unwrap();
    let generation = |held: &Connection| -> i64 {
        held.query_row("SELECT max(id) FROM generations", [], |row| row.get(0))
            .unwrap()
    };
    let before = generation(&reader);

    let refused = fx
        .command(&main, &["build", "--manifest", "--full"])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    let said = stderr(&refused);
    assert!(said.contains("another process has it open"), "{said}");
    assert_eq!(generation(&reader), before);
    assert_eq!(fx.kind(&main), "imported");
    assert_eq!(staging(&main), [""; 0]);

    drop(reader);
    fx.run(&main, &["build", "--manifest", "--full"]);
    assert_eq!(fx.kind(&main), "built");
}

/// Resolved edges come with an archive or a seed as well, in directories beside the
/// store that a later build reads.
#[test]
fn a_full_build_keeps_no_reuse_cache_of_an_imported_index() {
    use devmap_store::reuse_cache::{delta_reuse_dir, lsp_reuse_dir, reuse_dir};
    let fx = Fixture::new();
    let main = fx.at("main");
    let caches = [
        reuse_dir(&main),
        delta_reuse_dir(&main),
        lsp_reuse_dir(&main),
    ];
    let plant = || {
        for dir in &caches {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("generation.json"), "{}").unwrap();
        }
    };
    let archive = fx.archive();
    fx.unpack(&main, &archive);
    plant();
    fx.run(&main, &["build", "--full"]);
    for dir in &caches {
        assert!(!dir.exists(), "{}", dir.display());
    }

    // An index built here keeps the caches its own builds made.
    plant();
    fx.run(&main, &["build", "--full"]);
    for dir in &caches {
        assert!(dir.exists(), "{}", dir.display());
    }
}

#[test]
fn a_path_queued_during_the_full_build_is_still_queued_after_it() {
    let fx = Fixture::new();
    let main = fx.at("main");
    let archive = fx.archive();
    fx.unpack(&main, &archive);
    let queued = Connection::open(store(&main)).unwrap();
    // A revision ahead of any the build can have read when it began, as a hook
    // that fires during the build would write.
    queued
        .execute_batch(
            "UPDATE pending_state SET revision = revision + 100;
             INSERT INTO pending_paths (path, queued_at, attempts, revision)
             VALUES ('src/b.py', 0, 0, (SELECT revision + 100 FROM pending_state));",
        )
        .unwrap();
    drop(queued);
    fx.run(&main, &["build", "--full"]);
    assert_eq!(fx.kind(&main), "built");
    let after = Connection::open(store(&main)).unwrap();
    let paths: Vec<String> = after
        .prepare("SELECT path FROM pending_paths")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(paths, ["src/b.py"]);
}

#[test]
fn a_seed_from_a_sibling_checkout_is_imported() {
    let fx = Fixture::new();
    let (lane, sibling) = (fx.at("lane"), fx.at("sibling"));
    fx.run(&sibling, &["build"]);
    fx.run(&lane, &["seed", "--from", text(&sibling)]);
    assert_eq!(fx.kind(&lane), "imported");
}

/// Also when the lane's tree differs and the seed goes on to build it.
#[test]
fn a_seed_built_further_is_still_imported() {
    let fx = Fixture::new();
    let (lane, sibling) = (fx.at("lane"), fx.at("sibling"));
    fx.run(&sibling, &["build"]);
    edit(&lane);
    fx.run(&lane, &["seed", "--from", text(&sibling)]);
    assert_eq!(fx.kind(&lane), "imported");
}

/// The everyday case: the session hook runs `build --seed-from <main>` in a new
/// worktree. The main checkout's index is no more in the agent's reach than its
/// own, so the lane says where its index began and its reader decides.
#[test]
fn a_worktree_seeded_from_a_main_checkout_built_there_names_it() {
    for command in ["seed", "build"] {
        let fx = Fixture::new();
        let (main, lane) = (fx.at("main"), fx.at("lane"));
        fx.run(&main, &["build", "--manifest"]);
        edit(&lane);
        match command {
            "seed" => fx.run(&lane, &["seed"]),
            _ => fx.run(&lane, &["build", "--repo-map", "--seed-from", text(&main)]),
        };
        let seeded = json!({
            "kind": "seeded", "repo_root": text(&lane), "donor": text(&store(&main)),
        });
        assert_eq!(fx.origin(&lane), seeded, "{command}");
        edit(&lane);
        fx.run(&lane, &["build"]);
        assert_eq!(fx.origin(&lane), seeded, "{command}, then a build");
        fx.run(&lane, &["build", "--full"]);
        assert_eq!(fx.kind(&lane), "built", "{command}, then a full build");
    }
}

#[test]
fn a_worktree_seeded_from_an_imported_main_checkout_is_imported() {
    for command in ["seed", "build"] {
        let fx = Fixture::new();
        let (main, lane) = (fx.at("main"), fx.at("lane"));
        let archive = fx.archive();
        fx.unpack(&main, &archive);
        match command {
            "seed" => fx.run(&lane, &["seed"]),
            _ => fx.run(&lane, &["build", "--repo-map", "--seed-from", text(&main)]),
        };
        assert_eq!(fx.kind(&lane), "imported", "{command}");
    }
}

/// The index in the main checkout's place can be one built from another tree.
#[test]
fn a_main_checkouts_index_of_another_tree_is_not_its_own() {
    let fx = Fixture::new();
    let (main, clone, lane) = (fx.at("main"), fx.at("clone"), fx.at("lane"));
    let db = store(&main);
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    fx.run(&clone, &["--db", text(&db), "build"]);
    fx.run(&lane, &["seed"]);
    assert_eq!(fx.kind(&lane), "imported");
}

#[test]
fn a_stacked_lane_given_its_own_store_is_imported() {
    let fx = Fixture::new();
    let (main, lane) = (fx.at("main"), fx.at("lane"));
    fx.run(&main, &["build"]);
    fx.run(&lane, &["seed", "--stacked"]);
    let lease = lane.join(".devmap/codeintel/stack_lease.json");
    let mut doc: Value = serde_json::from_slice(&fs::read(&lease).unwrap()).unwrap();
    doc["rebases_after_dirty_files"] = json!(0);
    fs::write(&lease, serde_json::to_vec(&doc).unwrap()).unwrap();
    edit(&lane);
    fx.run(&lane, &["seed", "--sync-delta"]);
    assert!(store(&lane).is_file(), "the lane was not given a store");
    assert_eq!(fx.kind(&lane), "imported");
}

/// A store from before the record exists says nothing, which is not "built".
#[test]
fn a_store_without_a_record_does_not_claim_one() {
    let fx = Fixture::new();
    let main = fx.at("main");
    fx.run(&main, &["build"]);
    let old = Connection::open(store(&main)).unwrap();
    old.execute_batch("DROP TABLE IF EXISTS index_origin")
        .unwrap();
    drop(old);
    assert_eq!(fx.kind(&main), "unrecorded");
    edit(&main);
    fx.run(&main, &["build"]);
    assert_eq!(fx.kind(&main), "unrecorded", "after an incremental build");
    fx.run(&main, &["build", "--full"]);
    assert_eq!(fx.kind(&main), "built", "after a full build");
}

/// A devmap that rebinds a store and does not know the record leaves one that
/// names another checkout. So does moving the repository.
#[test]
fn a_record_that_names_another_checkout_does_not_count() {
    let fx = Fixture::new();
    fx.run(&fx.at("clone"), &["build"]);
    fs::rename(fx.base.join("clone"), fx.base.join("moved")).unwrap();
    let moved = fx.at("moved");
    fx.run(&moved, &["build"]);
    assert_eq!(fx.kind(&moved), "imported");
    fx.run(&moved, &["build", "--full"]);
    assert_eq!(fx.kind(&moved), "built");
}

/// An archive also carries resolved edges for the build after it, in directories of
/// the checkout and not of the store. Unpacked into another store, they must not
/// reach the checkout's own.
#[test]
fn a_store_elsewhere_brings_no_reuse_cache_into_the_checkout() {
    let fx = Fixture::new();
    let (main, lane, sibling) = (fx.at("main"), fx.at("lane"), fx.at("sibling"));
    let reuse = "resolution-reuse-999";
    let plant = |root: &Path| {
        let dir = root.join(".devmap").join(reuse);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("generation.json"), "{}").unwrap();
    };
    fx.run(&sibling, &["build"]);
    plant(&sibling);
    fx.run(&main, &["build"]);
    fx.run(&lane, &["build"]);

    let elsewhere = fx.base.join("elsewhere/devmap.sqlite");
    fx.run(
        &lane,
        &["--db", text(&elsewhere), "seed", "--from", text(&sibling)],
    );
    assert!(elsewhere.is_file());
    assert!(!lane.join(".devmap").join(reuse).exists(), "by seed");
    assert_eq!(fx.kind(&lane), "built");

    let archive = fx.base.join("sibling.dmc2");
    let packed = devmap_store::reuse_cache::reuse_dir(&sibling);
    fs::create_dir_all(&packed).unwrap();
    fs::write(packed.join("generation.json"), "{}").unwrap();
    fx.run(
        &sibling,
        &[
            "cache",
            "pack",
            "--include-literals",
            "--out",
            text(&archive),
        ],
    );
    let elsewhere = fx.base.join("elsewhere2/devmap.sqlite");
    fx.run(
        &main,
        &[
            "--db",
            text(&elsewhere),
            "cache",
            "unpack",
            "--allow-foreign-repo",
            "--in",
            text(&archive),
        ],
    );
    assert!(elsewhere.is_file());
    let brought = devmap_store::reuse_cache::reuse_dir(&main);
    assert!(!brought.exists(), "by unpack: {}", brought.display());
    assert_eq!(fx.kind(&main), "built");
}

/// A relay on loopback that keeps what is pushed to it.
fn relay() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let kept: Arc<Mutex<BTreeMap<String, Vec<u8>>>> = Arc::default();
    let own = base.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (kept, own) = (Arc::clone(&kept), own.clone());
            std::thread::spawn(move || answer(stream, &own, &kept));
        }
    });
    base
}

fn answer(mut stream: TcpStream, base: &str, kept: &Mutex<BTreeMap<String, Vec<u8>>>) {
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    let (head, body) = loop {
        let n = stream.read(&mut buf).unwrap_or(0);
        raw.extend_from_slice(&buf[..n]);
        if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&raw[..at]).into_owned();
            let length = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .map_or(0, |(_, value)| value.trim().parse::<usize>().unwrap());
            if raw.len() >= at + 4 + length {
                break (head, raw[at + 4..at + 4 + length].to_vec());
            }
        }
        if n == 0 {
            return;
        }
    };
    let mut words = head.split_whitespace();
    let (method, path) = (words.next().unwrap(), words.next().unwrap());
    let (path, _) = path.split_once('?').unwrap_or((path, ""));
    let mut kept = kept.lock().unwrap();
    let reply = match (method, path) {
        ("POST", "/v1/devmap-cache/presign") => {
            let ask: Value = serde_json::from_slice(&body).unwrap();
            let digest = ask["digest"].as_str().unwrap();
            let upload = ask["action"] == "upload";
            Some(
                serde_json::to_vec(&json!({
                    "url": format!("{base}/r2/{digest}"),
                    "method": if upload { "PUT" } else { "GET" },
                    "key": digest, "expires_at": "2099-01-01T00:00:00Z",
                    "digest": digest, "headers": {},
                }))
                .unwrap(),
            )
        }
        ("PUT", "/v1/devmap-cache/latest") => {
            let mut doc: Value = serde_json::from_slice(&body).unwrap();
            doc["updated_at"] = json!("2026-01-01T00:00:00Z");
            let doc = serde_json::to_vec(&doc).unwrap();
            kept.insert(path.to_string(), doc.clone());
            Some(doc)
        }
        ("PUT", _) => {
            kept.insert(path.to_string(), body);
            Some(Vec::new())
        }
        _ => kept.get(path).cloned(),
    };
    let status = if reply.is_some() {
        "200 OK"
    } else {
        "404 Not Found"
    };
    let reply = reply.unwrap_or_default();
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        reply.len()
    );
    let _ = stream.write_all(&reply);
}

/// A relay that holds `clone`'s index under the name `main` asks for.
fn stocked_relay(fx: &Fixture) -> String {
    let base = relay();
    let (main, clone) = (fx.at("main"), fx.at("clone"));
    for root in [&main, &clone] {
        git(
            root,
            &["remote", "add", "origin", "https://example.invalid/r.git"],
        );
    }
    fx.run(&clone, &["build", "--manifest"]);
    let out = fx
        .command(&clone, &["cache", "push"])
        .env("GITPULSE_RELAY_URL", &base)
        .env("GITPULSE_RELAY_TOKEN", "relay-token")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    base
}

#[test]
fn a_pulled_index_was_imported() {
    let fx = Fixture::new();
    let main = fx.at("main");
    let base = stocked_relay(&fx);
    fx.run(&main, &["build", "--manifest"]);
    let out = fx
        .command(&main, &["cache", "pull"])
        .env("GITPULSE_RELAY_URL", &base)
        .env("GITPULSE_RELAY_TOKEN", "relay-token")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(fx.kind(&main), "imported");
}

/// The daemon pulls by itself when it starts with a relay's address, token and key.
///
/// On Windows that pull cannot take effect: a file that is open cannot be replaced, and
/// the daemon has the store open. There it has to say so, and the store stays the one
/// that was built here.
#[test]
fn an_index_the_daemon_pulled_was_imported() {
    let fx = Fixture::new();
    let main = fx.at("main");
    let base = stocked_relay(&fx);
    fx.run(&main, &["build", "--manifest"]);
    assert_eq!(fx.kind(&main), "built");
    let log = fx.base.join("daemon.log");
    let mut daemon = fx
        .command(&main, &["serve"])
        .env("GITPULSE_RELAY_URL", &base)
        .env("GITPULSE_RELAY_TOKEN", "relay-token")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let said = || String::from_utf8_lossy(&std::fs::read(&log).unwrap()).into_owned();
    let refused = || said().contains("background devmap cache pull failed");
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut kind = fx.kind(&main);
    while kind == "built" && !refused() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
        kind = fx.kind(&main);
    }
    let _ = daemon.kill();
    let _ = daemon.wait();
    let said = said();
    if cfg!(windows) {
        assert_eq!(kind, "built", "{said}");
        assert!(
            said.contains("failed to atomically replace"),
            "the daemon does not say why the pull failed: {said}"
        );
    } else {
        assert_eq!(kind, "imported", "{said}");
    }
}
