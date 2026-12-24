//! A freshness walk may skip re-reading a file whose `stat` identity has not
//! moved since a build hashed it (`<db>.source-identities`). These tests hold
//! that shortcut to the answer the full hash gives.
//!
//! Every mutation is checked twice: against what the change is, and against the
//! same binary with the sidecar taken away, which hashes every byte. A cache
//! keyed on size and `mtime` fails here at the restored-`mtime` rewrite.
#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::fs::{self, File, FileTimes};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::Value;

struct Repo {
    dir: PathBuf,
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

const SOURCES: [&str; 5] = [
    "src/a.py",
    "src/b.py",
    "src/c.py",
    "lib/d.py",
    "lib/deep/e.py",
];

impl Repo {
    /// Five sources old enough to be settled, indexed by one build.
    fn indexed(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "devmap-stat-cache-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let repo = Self { dir };
        for source in SOURCES {
            repo.write(source, &format!("def f():\n    return '{source}'\n"));
        }
        fs::create_dir_all(repo.root().join(".git")).unwrap();
        fs::write(repo.root().join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        settle();
        repo.build(&[]);
        assert!(repo.sidecar().is_file(), "the build records identities");
        repo
    }

    fn root(&self) -> PathBuf {
        self.dir.join("repo")
    }

    fn db(&self) -> PathBuf {
        self.dir.join("state/devmap.sqlite")
    }

    fn sidecar(&self) -> PathBuf {
        self.dir.join("state/devmap.sqlite.source-identities")
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.root().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn run(&self, args: &[&str]) -> Value {
        fs::create_dir_all(self.dir.join("state")).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
            .arg("--root")
            .arg(self.root())
            .arg("--db")
            .arg(self.db())
            .args(["--no-daemon", "--json"])
            .args(args)
            .env("DEVMAP_CLI_FRESHNESS_BUDGET_MS", "60000")
            .env_remove("DEVMAP_INDEX_EXCLUDES")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "devmap {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    /// `(files scanned, files whose bytes were read)` by a build.
    fn build(&self, flags: &[&str]) -> (u64, u64) {
        let root = self.root();
        let mut args = vec!["build", root.to_str().unwrap()];
        args.extend(flags);
        let scan = self.run(&args)["file_progress"]["scan"].clone();
        let completed = scan["completed"].as_u64().unwrap();
        (completed, completed - scan["cache_hits"].as_u64().unwrap())
    }

    fn fresh(&self) -> Option<bool> {
        self.run(&["status"])["source_freshness"]["fresh"].as_bool()
    }

    /// The verdict with the sidecar in place, checked against the full hash.
    fn verdict(&self, change: &str) -> Option<bool> {
        let with = self.fresh();
        let aside = self.dir.join("state/aside");
        fs::rename(self.sidecar(), &aside).unwrap();
        let without = self.fresh();
        assert!(!self.sidecar().exists(), "a read command wrote the sidecar");
        fs::rename(&aside, self.sidecar()).unwrap();
        assert_eq!(with, without, "{change}: the sidecar changed the answer");
        with
    }
}

/// Past the margin inside which a timestamp proves nothing.
fn settle() {
    std::thread::sleep(Duration::from_millis(2_300));
}

/// Same length, same `mtime`, different bytes.
fn rewrite_keeping_size_and_mtime(path: &Path) {
    let before = fs::metadata(path).unwrap();
    let text = fs::read_to_string(path).unwrap();
    let edited = text.replace("return", "yield ");
    assert_ne!(text, edited);
    fs::write(path, edited).unwrap();
    let file = File::options().write(true).open(path).unwrap();
    file.set_times(FileTimes::new().set_modified(before.modified().unwrap()))
        .unwrap();
    let after = fs::metadata(path).unwrap();
    assert_eq!(before.len(), after.len());
    assert_eq!(before.modified().unwrap(), after.modified().unwrap());
}

#[test]
fn an_unchanged_tree_reads_no_file_and_one_edit_reads_one() {
    let repo = Repo::indexed("counts");
    let files = SOURCES.len() as u64;
    assert_eq!(repo.build(&[]), (files, 0));
    assert_eq!(repo.verdict("nothing"), Some(true));

    repo.write("src/b.py", "def f():\n    return 'edited'\n");
    assert_eq!(repo.verdict("an edit"), Some(false));
    assert_eq!(repo.build(&[]), (files, 1));
    // Too recent to be trusted: read again, until a build finds it settled.
    assert_eq!(repo.build(&[]), (files, 1));
    settle();
    assert_eq!(repo.build(&[]), (files, 1));
    assert_eq!(repo.build(&[]), (files, 0));
    assert_eq!(repo.verdict("a settled edit"), Some(true));

    // `--full` takes nothing on trust.
    assert_eq!(repo.build(&["--full"]), (files, files));
    assert_eq!(repo.build(&[]), (files, 0));
}

/// The control for every "still right" above: a query really does answer from
/// the recording, so a recording with one false hash changes its answer, and
/// only until the file it is about moves.
#[test]
fn a_query_answers_from_the_recording() {
    let repo = Repo::indexed("forged");
    let root = repo.root();
    let mut scan = devmap_extract::scan_tree_hashes_and_manifests(&root)
        .unwrap()
        .hashes;
    scan.hashes[0].1 ^= 1;
    let forged = root.join(&scan.hashes[0].0);
    let store = devmap_store::Store::open_existing(repo.db())
        .unwrap()
        .unwrap();
    let generation = store.latest_generation_id().unwrap().unwrap();
    let (path, bytes) = store
        .source_identities_record(&root, &scan, None)
        .unwrap()
        .for_generation(generation);
    drop(store);
    assert_eq!(path, repo.sidecar().canonicalize().unwrap());
    fs::write(&path, bytes).unwrap();
    assert_eq!(repo.fresh(), Some(false), "the forged hash was believed");

    let text = fs::read(&forged).unwrap();
    fs::write(&forged, text).unwrap();
    assert_eq!(repo.fresh(), Some(true), "a moved identity is read again");
}

#[test]
fn a_rewrite_that_restores_size_and_mtime_is_seen() {
    let repo = Repo::indexed("restored-mtime");
    rewrite_keeping_size_and_mtime(&repo.root().join("src/a.py"));
    assert_eq!(repo.verdict("mtime restored in place"), Some(false));
    assert_eq!(repo.build(&[]), (SOURCES.len() as u64, 1));

    // The same through a replacement: a new inode with the old size and mtime.
    settle();
    repo.build(&[]);
    let target = repo.root().join("src/c.py");
    let staged = repo.root().join("src/staged");
    let modified = fs::metadata(&target).unwrap().modified().unwrap();
    let text = fs::read_to_string(&target)
        .unwrap()
        .replace("return", "yield ");
    fs::write(&staged, text).unwrap();
    File::options()
        .write(true)
        .open(&staged)
        .unwrap()
        .set_times(FileTimes::new().set_modified(modified))
        .unwrap();
    fs::rename(&staged, &target).unwrap();
    assert_eq!(repo.verdict("replaced by rename"), Some(false));
}

#[test]
fn every_way_a_tree_can_move_is_seen_as_the_full_hash_sees_it() {
    let repo = Repo::indexed("moves");
    let root = repo.root();
    let at = |path: &str| root.join(path);

    repo.write("src/new.py", "def g():\n    return 1\n");
    assert_eq!(repo.verdict("a new file"), Some(false));
    fs::remove_file(at("src/new.py")).unwrap();
    assert_eq!(repo.verdict("and gone again"), Some(true));

    fs::rename(at("src/b.py"), at("src/moved.py")).unwrap();
    assert_eq!(repo.verdict("a rename"), Some(false));
    fs::rename(at("src/moved.py"), at("src/b.py")).unwrap();
    assert_eq!(repo.verdict("renamed back"), Some(true));

    // Two files trade places: every identity and hash is still in the tree.
    fs::rename(at("src/a.py"), at("src/held")).unwrap();
    fs::rename(at("src/b.py"), at("src/a.py")).unwrap();
    fs::rename(at("src/held"), at("src/b.py")).unwrap();
    assert_eq!(repo.verdict("a swap"), Some(false));
    fs::rename(at("src/a.py"), at("src/held")).unwrap();
    fs::rename(at("src/b.py"), at("src/a.py")).unwrap();
    fs::rename(at("src/held"), at("src/b.py")).unwrap();
    assert_eq!(repo.verdict("swapped back"), Some(true));

    fs::write(at(".gitignore"), "lib/deep/\n").unwrap();
    assert_eq!(repo.verdict("newly ignored"), Some(false));
    repo.build(&[]);
    assert_eq!(repo.verdict("ignored and rebuilt"), Some(true));
    fs::remove_file(at(".gitignore")).unwrap();
    assert_eq!(repo.verdict("no longer ignored"), Some(false));
    repo.build(&[]);

    let text = fs::read_to_string(at("lib/d.py")).unwrap();
    fs::remove_file(at("lib/d.py")).unwrap();
    assert_eq!(repo.verdict("a deletion"), Some(false));
    fs::write(at("lib/d.py"), text).unwrap();
    assert_eq!(repo.verdict("the same bytes in a new file"), Some(true));
}

#[cfg(unix)]
#[test]
fn a_mode_change_that_hides_a_file_is_seen() {
    use std::os::unix::fs::PermissionsExt;
    let repo = Repo::indexed("modes");
    let path = repo.root().join("src/a.py");
    let set = |mode| fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
    set(0o755);
    assert_eq!(repo.verdict("still readable"), Some(true));
    set(0o000);
    if File::open(&path).is_ok() {
        return; // Root reads it whatever its mode says.
    }
    assert_eq!(repo.verdict("unreadable"), Some(false));
    set(0o644);
    assert_eq!(repo.verdict("readable again"), Some(true));
}

/// The target is not a source itself, so only the link can report the edit.
#[cfg(unix)]
#[test]
fn a_symlinked_source_is_read_every_time() {
    use std::os::unix::fs::symlink;
    let repo = Repo::indexed("links");
    let root = repo.root();
    repo.write("data/one.txt", "def g():\n    return 1\n");
    repo.write("data/two.txt", "def g():\n    return 2\n");
    symlink("../data/one.txt", root.join("src/link.py")).unwrap();
    settle();
    let files = SOURCES.len() as u64 + 1;
    assert_eq!(repo.build(&[]), (files, 1));
    assert_eq!(repo.build(&[]), (files, 1), "a link is never on record");
    assert_eq!(repo.verdict("a link"), Some(true));

    rewrite_keeping_size_and_mtime(&root.join("data/one.txt"));
    assert_eq!(repo.verdict("its target rewritten"), Some(false));
    repo.build(&[]);

    fs::remove_file(root.join("src/link.py")).unwrap();
    symlink("../data/two.txt", root.join("src/link.py")).unwrap();
    assert_eq!(repo.verdict("retargeted"), Some(false));
    repo.build(&[]);

    // A regular file on record becomes a link to other bytes.
    fs::remove_file(root.join("src/a.py")).unwrap();
    symlink("../data/two.txt", root.join("src/a.py")).unwrap();
    assert_eq!(repo.verdict("a file turned link"), Some(false));
}

#[test]
fn a_damaged_or_foreign_sidecar_costs_a_read_and_never_an_answer() {
    let repo = Repo::indexed("damage");
    let files = SOURCES.len() as u64;
    let good = fs::read(repo.sidecar()).unwrap();
    let mut flipped = good.clone();
    flipped[good.len() / 2] ^= 1;
    let half = good[..good.len() / 2].to_vec();
    for (what, bytes) in [
        ("empty", Vec::new()),
        ("cut short", half),
        ("altered", flipped),
        ("not ours", b"SQLite format 3\0".to_vec()),
    ] {
        fs::write(repo.sidecar(), &bytes).unwrap();
        assert_eq!(repo.fresh(), Some(true), "{what}");
        assert_eq!(
            fs::read(repo.sidecar()).unwrap(),
            bytes,
            "{what}: read-only"
        );
        assert_eq!(repo.build(&[]), (files, files), "{what}");
        assert_eq!(repo.build(&[]), (files, 0), "{what}: repaired");
    }

    // Another checkout's recording, of the same paths at the same generation.
    let other = Repo::indexed("damage-other");
    fs::copy(other.sidecar(), repo.sidecar()).unwrap();
    assert_eq!(repo.build(&[]), (files, files));

    // Missing, with a changed file: the answer is still the full hash's.
    fs::remove_file(repo.sidecar()).unwrap();
    rewrite_keeping_size_and_mtime(&repo.root().join("src/a.py"));
    assert_eq!(repo.fresh(), Some(false));
}

#[test]
fn a_change_of_path_rules_ends_the_recording() {
    let repo = Repo::indexed("rules");
    let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .arg("--root")
        .arg(repo.root())
        .arg("--db")
        .arg(repo.db())
        .args(["--no-daemon", "--json", "status"])
        .env("DEVMAP_INDEX_EXCLUDES", "lib/deep")
        .output()
        .unwrap();
    let status: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(status["source_freshness"]["fresh"].as_bool(), Some(false));
}

/// Paths and hashes of a private tree, and written like its other sidecars.
#[cfg(unix)]
#[test]
fn the_sidecar_is_private_and_a_no_op_build_leaves_it_alone() {
    use std::os::unix::fs::MetadataExt;
    let repo = Repo::indexed("private");
    let before = fs::metadata(repo.sidecar()).unwrap();
    assert_eq!(before.mode() & 0o777, 0o600);
    repo.build(&[]);
    let after = fs::metadata(repo.sidecar()).unwrap();
    assert_eq!(
        (before.ino(), before.mtime_nsec()),
        (after.ino(), after.mtime_nsec())
    );
    let left: Vec<_> = fs::read_dir(repo.dir.join("state"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.contains("source-identities"))
        .collect();
    assert_eq!(left, ["devmap.sqlite.source-identities"]);
}
