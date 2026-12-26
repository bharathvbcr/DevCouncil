//! `testsupport/scratch.rs`, the guard the workspace's tests keep their
//! temporary folders in: a test that panics leaves nothing, and the folders of
//! a killed test process are removed by the next one, while those of a live
//! process stay.
//!
//! The cases run this binary again as real child processes, each with a private
//! temporary folder, so a panic is libtest's and a kill is the kernel's.

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

include!("../../testsupport/scratch.rs");
use testdir::TestDir;

/// Set for the child processes below; without it their test bodies do nothing.
const CHILD: &str = "DC_PROC_TEST_FOLDER_CHILD";

fn child(test: &str, temp: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", test, "--ignored", "--nocapture"])
        .env(CHILD, "1")
        .env_remove(testdir::KEEP_ENV)
        // Unix reads TMPDIR, Windows TMP and then TEMP.
        .envs(["TMPDIR", "TMP", "TEMP"].map(|name| (name, temp)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
#[ignore = "a child process of the tests below"]
fn child_panics_with_folders() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    let held = testdir::create("held");
    let guard = TestDir::new("guard");
    fs::write(held.join("a"), "a").unwrap();
    fs::write(guard.path().join("b"), "b").unwrap();
    println!("made {} {}", held.is_dir(), guard.path().is_dir());
    panic!("the test fails here");
}

#[test]
#[ignore = "a child process of the tests below"]
fn child_holds_a_folder() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    let dir = testdir::create("held");
    fs::write(dir.join("a"), "a").unwrap();
    println!("\nholding {}", dir.display());
    // Until the parent closes the pipe or kills this process.
    let _ = std::io::stdin().read_to_end(&mut Vec::new());
}

/// A child holding a folder, killed and reaped if the test that started it panics.
struct Holder {
    child: Child,
    folder: PathBuf,
}

impl Holder {
    fn start(temp: &Path) -> Holder {
        let mut child = child("child_holds_a_folder", temp).spawn().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let folder = lines
            .find_map(|line| Some(PathBuf::from(line.unwrap().strip_prefix("holding ")?)))
            .expect("the child names its folder");
        // Keep draining: the child prints its summary when it ends.
        std::thread::spawn(move || lines.for_each(drop));
        assert!(folder.join("a").is_file());
        Holder { child, folder }
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn a_panicking_test_leaves_nothing() {
    // One test thread runs the test on libtest's main thread, which ends with
    // the process instead of with the test.
    for threads in ["2", "1"] {
        let temp = TestDir::new("panic");
        let out = child("child_panics_with_folders", temp.path())
            .args(["--test-threads", threads])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("made true true"), "{stdout}");
        assert_eq!(
            out.status.code(),
            Some(101),
            "the child must fail: {stdout}"
        );
        assert_eq!(names(temp.path()), [""; 0], "with {threads} test thread(s)");
    }
}

#[test]
fn the_next_process_removes_a_killed_ones_folder_and_keeps_a_live_ones() {
    let temp = TestDir::new("kill");
    let mut dead = Holder::start(temp.path());
    let mut live = Holder::start(temp.path());

    dead.child.kill().unwrap();
    dead.child.wait().unwrap();
    assert!(
        dead.folder.join("a").is_file(),
        "no drop runs in a killed process, so the folder must still be there"
    );

    // An ordinary test process: its first folder sweeps.
    drop(Holder::start(temp.path()));
    assert!(!dead.folder.exists(), "the killed process's folder is left");
    assert!(
        live.folder.join("a").is_file(),
        "the live process lost its folder"
    );

    // The live one ends by itself and takes its folder along. What the third
    // process left (it was killed too) goes with the next sweep.
    drop(live.child.stdin.take());
    assert!(live.child.wait().unwrap().success());
    assert!(!live.folder.exists());
    testdir::sweep(temp.path());
    assert_eq!(names(temp.path()), [""; 0]);
}

/// The lock file of a run, unlocked as a dead process leaves it, and its folder.
fn plant_run(temp: &Path, run: &str) -> (PathBuf, PathBuf) {
    let lock = temp.join(format!("{run}.lock"));
    File::create(&lock).unwrap();
    let folder = temp.join(run);
    fs::create_dir_all(folder.join("case-0")).unwrap();
    fs::write(folder.join("case-0/file"), "x").unwrap();
    (folder, lock)
}

#[test]
fn the_lock_decides_and_not_the_pid() {
    let temp = TestDir::new("pid");
    // A dead run whose pid now belongs to a live process: this one.
    let (reused, _) = plant_run(
        temp.path(),
        &format!("devmap-test-{}-0000000a", std::process::id()),
    );
    // A live run whose pid no process has.
    let (held, lock) = plant_run(temp.path(), "devmap-test-4294967295-0000000b");
    let owner = File::open(&lock).unwrap();
    owner.try_lock().unwrap();

    assert_eq!(testdir::sweep(temp.path()), 1);
    assert!(!reused.exists());
    assert!(held.join("case-0/file").is_file());

    // Closing the file is not enough here: a process another test is starting
    // holds a copy of the open file for a moment, and the lock with it.
    owner.unlock().unwrap();
    assert_eq!(testdir::sweep(temp.path()), 1);
    assert_eq!(names(temp.path()), [""; 0]);
}

#[test]
fn the_sweep_leaves_every_other_name_alone() {
    let temp = TestDir::new("names");
    let others = [
        "devmap-seed-123-456",
        "devmap-test-ws-a",
        "devmap-test-123-0000000a",
        "unrelated",
    ];
    for name in others {
        fs::create_dir(temp.path().join(name)).unwrap();
    }
    for name in [
        "devmap-seed-123-456.lock",
        "devmap-test-ws-a.lock",
        "devmap-test-12x-0000000a.lock",
        "devmap-test-123-a.lock",
    ] {
        File::create(temp.path().join(name)).unwrap();
    }
    let before = names(temp.path());
    assert_eq!(testdir::sweep(temp.path()), 0);
    assert_eq!(names(temp.path()), before);
}

#[test]
fn one_sweep_is_bounded_and_the_rest_waits() {
    let temp = TestDir::new("bound");
    for number in 0..70 {
        plant_run(temp.path(), &format!("devmap-test-1-{number:08x}"));
    }
    let first = testdir::sweep(temp.path());
    assert!((1..=64).contains(&first), "{first}");
    assert!(names(temp.path()).len() >= 12);
    for _ in 0..70 {
        testdir::sweep(temp.path());
    }
    assert_eq!(names(temp.path()), [""; 0]);
}

#[cfg(unix)]
#[test]
fn removal_follows_no_symlink_and_opens_read_only_folders() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let temp = TestDir::new("links");
    let outside = TestDir::new("outside");
    let sealed = outside.path().join("sealed");
    fs::create_dir(&sealed).unwrap();
    fs::write(sealed.join("keep"), "keep").unwrap();
    fs::set_permissions(&sealed, fs::Permissions::from_mode(0o500)).unwrap();

    // Links inside a dead run, next to a folder that cannot be emptied as it is.
    let (dead, _) = plant_run(temp.path(), "devmap-test-1-0000000a");
    symlink(outside.path(), dead.join("case-1")).unwrap();
    symlink(&sealed, dead.join("case-0/link")).unwrap();
    fs::set_permissions(dead.join("case-0"), fs::Permissions::from_mode(0o500)).unwrap();

    // A link where a run folder should be, and one where a lock should be.
    File::create(temp.path().join("devmap-test-1-0000000b.lock")).unwrap();
    symlink(outside.path(), temp.path().join("devmap-test-1-0000000b")).unwrap();
    let (untouched, lock) = plant_run(temp.path(), "devmap-test-1-0000000c");
    fs::remove_file(&lock).unwrap();
    symlink(sealed.join("keep"), &lock).unwrap();

    assert_eq!(testdir::sweep(temp.path()), 1);
    assert!(!dead.exists());
    assert!(untouched.join("case-0/file").is_file());
    assert!(temp.path().join("devmap-test-1-0000000b").is_symlink());
    assert_eq!(fs::read(sealed.join("keep")).unwrap(), b"keep");
    let mode = fs::metadata(&sealed).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o500, "a mode was changed through a link");
}
