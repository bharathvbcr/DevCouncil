//! Cargo re-runs a build script on every build when a path it watches does not
//! exist. `build.rs` watched `<repo>/.git/HEAD`, and in a linked worktree `.git`
//! is a file, so every build of `devmap` there re-ran the script and relinked
//! the binary with new bytes. The Go test helper keeps one copy per distinct
//! binary, so one worktree collected 34 copies (9 GB) in a day.
//!
//! These tests run the build script's own path lookup (included by path)
//! against real repositories.

use super::testdir;
use super::the_build_script_bounds_its_git_reads::build_git;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const BOUND: Duration = Duration::from_secs(30);

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn repo_with_one_commit(root: &Path) -> PathBuf {
    let repo = root.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    fs::write(repo.join("a.txt"), "a").unwrap();
    git(&repo, &["add", "a.txt"]);
    git(&repo, &["commit", "-q", "-m", "one"]);
    repo
}

fn watched(repo: &Path) -> Vec<PathBuf> {
    build_git::watched_git_files(OsStr::new("git"), repo, BOUND)
}

fn contents(paths: &[PathBuf]) -> Vec<Vec<u8>> {
    paths.iter().map(|p| fs::read(p).unwrap()).collect()
}

#[test]
fn every_watched_git_file_exists_in_a_checkout_and_in_a_linked_worktree() {
    let temp = testdir::create("build-watch-exists");
    let repo = repo_with_one_commit(&temp);
    let linked = temp.join("linked");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "side",
            linked.to_str().unwrap(),
        ],
    );
    assert!(linked.join(".git").is_file(), "not a linked worktree");

    for dir in [&repo, &linked] {
        let paths = watched(dir);
        assert!(!paths.is_empty(), "nothing is watched in {}", dir.display());
        for path in paths {
            assert!(
                path.is_file(),
                "{} is watched in {} and does not exist, so cargo would re-run \
                 the build script on every build",
                path.display(),
                dir.display()
            );
        }
    }
}

/// The build id names the commit, so every way the commit can move has to
/// change a watched file. `reset --soft` leaves the index and `HEAD` alone.
#[test]
fn a_moved_commit_changes_a_watched_file_in_a_linked_worktree() {
    let temp = testdir::create("build-watch-moves");
    let repo = repo_with_one_commit(&temp);
    let linked = temp.join("linked");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "side",
            linked.to_str().unwrap(),
        ],
    );
    for args in [
        &["commit", "-q", "--allow-empty", "-m", "two"][..],
        &["reset", "-q", "--soft", "HEAD~1"][..],
    ] {
        let paths = watched(&linked);
        let before = contents(&paths);
        git(&linked, args);
        assert_ne!(
            before,
            contents(&paths),
            "git {args:?} changed no watched file"
        );
    }
}

/// A git that does not answer must not leave the build id unwatched: the paths
/// returned are missing outside an ordinary checkout, so the next build retries.
#[test]
fn a_git_that_cannot_answer_falls_back_to_the_checkout_paths() {
    let temp = testdir::create("build-watch-fallback");
    let missing = temp.join("no-such-git");
    assert_eq!(
        build_git::watched_git_files(missing.as_os_str(), &temp, BOUND),
        [temp.join(".git/HEAD"), temp.join(".git/index")]
    );
}

#[test]
fn a_repository_without_a_head_log_does_not_watch_one() {
    let temp = testdir::create("build-watch-nolog");
    let repo = repo_with_one_commit(&temp);
    fs::remove_file(repo.join(".git/logs/HEAD")).unwrap();
    let paths = watched(&repo);
    assert_eq!(paths.len(), 2, "{paths:?}");
    assert!(paths.iter().all(|path| path.is_file()), "{paths:?}");
}

#[test]
fn the_sources_of_every_workspace_crate_are_watched_and_no_build_output_is() {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let paths = build_git::watched_sources(&workspace).unwrap();
    for wanted in [
        "Cargo.lock",
        "devmap-cli/src",
        "devmap-cli/build.rs",
        "devmap-store/src",
        "devmap-extract/src",
    ] {
        assert!(
            paths.contains(&workspace.join(wanted)),
            "{wanted} is not watched"
        );
    }
    for path in &paths {
        assert!(path.exists(), "{} does not exist", path.display());
        let inside = path.strip_prefix(&workspace).unwrap();
        assert!(
            !inside.starts_with("target"),
            "{} is build output",
            path.display()
        );
    }
}
