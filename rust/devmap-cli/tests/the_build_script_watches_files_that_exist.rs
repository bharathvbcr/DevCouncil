//! Cargo re-runs a build script on every build when a path it watches does not
//! exist. `build.rs` watched `<repo>/.git/HEAD`, and in a linked worktree `.git`
//! is a file, so every build of `devmap` there re-ran the script and relinked
//! the binary with new bytes. The Go test helper keeps one copy per distinct
//! binary, so one worktree collected 34 copies (9 GB) in a day.
//!
//! These tests run the build script's own path lookup (included by path)
//! against real repositories.

use super::testdir;
use super::the_build_script_bounds_its_git_reads::{build_git, fake_git};
use std::collections::BTreeSet;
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
    // `HEAD`, the index and the branch tip.
    assert_eq!(paths.len(), 3, "{paths:?}");
    assert!(paths.iter().all(|path| path.is_file()), "{paths:?}");
}

/// A linked worktree on `branch`, in a repository that keeps no logs.
fn linked_without_logs(root: &Path, branch: &str) -> PathBuf {
    let repo = repo_with_one_commit(root);
    git(&repo, &["config", "core.logAllRefUpdates", "false"]);
    let linked = root.join("linked");
    let at = linked.to_str().unwrap();
    git(&repo, &["worktree", "add", "-q", "-b", branch, at]);
    fs::remove_dir_all(repo.join(".git/logs")).unwrap();
    let _ = fs::remove_dir_all(repo.join(".git/worktrees/linked/logs"));
    linked
}

/// What cargo compares: whether each path is there, and its time. A directory
/// counts by its own time here; cargo also looks at what is inside.
fn stamps(paths: &[PathBuf]) -> Vec<Option<std::time::SystemTime>> {
    paths
        .iter()
        .map(|path| fs::metadata(path).ok().map(|m| m.modified().unwrap()))
        .collect()
}

/// Without a log, only the branch tip shows an amend or a soft reset, and the
/// tip is in a file of its own or packed with the others.
#[test]
fn a_moved_commit_changes_a_watched_file_without_a_head_log() {
    for (tag, branch, pack) in [
        ("loose", "side", false),
        ("packed", "side", true),
        ("nested", "topic/side", true),
    ] {
        let temp = testdir::create(&format!("build-watch-tip-{tag}"));
        let linked = linked_without_logs(&temp, branch);
        git(&linked, &["commit", "-q", "--allow-empty", "-m", "two"]);
        for args in [
            &["commit", "-q", "--amend", "--allow-empty", "-m", "three"][..],
            &["reset", "-q", "--soft", "HEAD~1"][..],
        ] {
            if pack {
                git(&linked, &["pack-refs", "--all", "--prune"]);
            }
            let paths = watched(&linked);
            assert!(paths.iter().all(|path| path.exists()), "{tag}: {paths:?}");
            // `HEAD` and the index are left out: a commit may rewrite the index
            // with nothing new in it, which is not to be relied on.
            let before = stamps(&paths[2..]);
            // Longer than the coarsest clock a file time comes from.
            std::thread::sleep(Duration::from_millis(20));
            git(&linked, args);
            assert_ne!(
                before,
                stamps(&paths[2..]),
                "{tag}: git {args:?} changed none of {paths:?}"
            );
        }
    }
}

/// A detached `HEAD` holds the commit, so nothing else is needed. When the tip
/// cannot be found, one missing path makes cargo run the script on every build.
#[test]
fn a_tip_that_is_not_in_a_file_is_read_again_on_every_build() {
    let temp = testdir::create("build-watch-no-tip");
    let linked = linked_without_logs(&temp, "side");
    git(&linked, &["checkout", "-q", "--detach"]);
    let paths = watched(&linked);
    assert_eq!(paths.len(), 2, "{paths:?}");
    assert!(paths.iter().all(|path| path.is_file()), "{paths:?}");

    // What a reftable repository looks like: `HEAD` is a stub and `refs/heads`
    // is a file, for the main checkout and its worktrees alike.
    let admin = temp.join("repo/.git");
    fs::write(
        admin.join("worktrees/linked/HEAD"),
        "ref: refs/heads/.invalid\n",
    )
    .unwrap();
    fs::remove_dir_all(admin.join("refs/heads")).unwrap();
    fs::write(admin.join("refs/heads"), "this repository uses reftable\n").unwrap();
    for body in [
        // Attached: git names the branch from its own storage.
        "case \"$*\" in *symbolic-ref*) echo refs/heads/side;; *) exec git \"$@\";; esac",
        // Detached.
        "case \"$*\" in *symbolic-ref*) exit 1;; *) exec git \"$@\";; esac",
    ] {
        let (dir, reftable) = fake_git("reftable", body);
        let paths = build_git::watched_git_files(reftable.as_os_str(), &linked, BOUND);
        let _ = fs::remove_dir_all(dir);
        assert!(
            paths.iter().any(|path| !path.exists()),
            "the id would go stale: {paths:?}"
        );
    }
}

/// A git older than 2.31 prints `--path-format` back instead of obeying it.
#[test]
fn a_git_without_path_format_still_names_the_files_of_a_linked_worktree() {
    let temp = testdir::create("build-watch-old-git");
    let repo = repo_with_one_commit(&temp);
    let linked = temp.join("linked");
    git(&repo, &["worktree", "add", "-q", linked.to_str().unwrap()]);
    let (dir, old) = fake_git(
        "old",
        "for arg do shift\n\
         case $arg in --path-format=*) echo \"$arg\";; *) set -- \"$@\" \"$arg\";; esac\n\
         done\nexec git \"$@\"",
    );
    let paths = build_git::watched_git_files(old.as_os_str(), &linked, BOUND);
    let _ = fs::remove_dir_all(dir);
    assert_eq!(paths, watched(&linked));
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

/// The crates linked into `devmap`: this one and, in turn, the path
/// dependencies of each. Development dependencies are not linked.
fn linked_crates(workspace: &Path) -> BTreeSet<PathBuf> {
    let mut found = BTreeSet::new();
    let mut todo = vec![workspace.join("devmap-cli")];
    while let Some(krate) = todo.pop() {
        let krate = krate.canonicalize().unwrap();
        if !found.insert(krate.clone()) {
            continue;
        }
        let manifest = fs::read_to_string(krate.join("Cargo.toml")).unwrap();
        let mut section = "";
        for line in manifest.lines() {
            if line.starts_with('[') {
                section = line;
            } else if section.ends_with("dependencies]") && !section.contains("dev-") {
                if let Some((_, rest)) = line.split_once("path = \"") {
                    todo.push(krate.join(rest.split('"').next().unwrap()));
                }
            }
        }
    }
    found
}

fn rust_files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, found);
        } else if path.extension() == Some(OsStr::new("rs")) {
            found.push(path);
        }
    }
}

/// The files `source` embeds outside `#[cfg(test)]` items, as written.
///
/// It relies on rustfmt's layout, which CI enforces: an item ends at a line with
/// its own indent that closes it. An item it fails to recognise as a test is
/// reported, never missed.
fn embedded(source: &str) -> Vec<String> {
    let mut production = String::new();
    let mut lines = source.lines();
    while let Some(line) = lines.next() {
        let text = line.trim_start();
        let indent = &line[..line.len() - text.len()];
        if text == "#[cfg(test)]" || text.starts_with("#[cfg(all(test, ") {
            for skipped in lines.by_ref() {
                let Some(rest) = skipped.strip_prefix(indent) else {
                    continue;
                };
                let closes = rest.starts_with(['}', ')', ']']);
                let one_line = !rest.starts_with([' ', '#', '/']) && rest.ends_with([';', '}']);
                if closes || one_line {
                    break;
                }
            }
        } else if !text.starts_with("//") {
            production.push_str(line);
            production.push('\n');
        }
    }
    let mut found = Vec::new();
    for name in ["include_str!(", "include_bytes!(", "include!("] {
        for (at, _) in production.match_indices(name) {
            let argument = production[at + name.len()..].trim_start();
            // Anything but a plain literal cannot be checked from here.
            let path = argument
                .strip_prefix('"')
                .and_then(|rest| rest.split('"').next())
                .unwrap_or_else(|| panic!("cannot tell what {name}{argument:.60} embeds"));
            found.push(path.to_string());
        }
    }
    found
}

#[test]
fn embedded_files_are_found_outside_test_items_only() {
    let source = "\
#[cfg(test)]
include!(\"scratch.rs\");
/// `include_str!` in a comment.
const A: &str = include_str!(\"a.md\");
#[cfg(all(test, unix))]
mod tests {
    const B: &str = include_str!(\"b.md\");
}
fn f() {
    #[cfg(test)]
    let c = include_str!(\"c.md\");
    g(include_bytes!(
        \"d.png\"
    ));
}
";
    assert_eq!(embedded(source), ["a.md", "d.png"]);
}

/// An embedded file is part of the binary. When it is not watched, an edit to it
/// changes `devmap` and leaves the build id of the clean commit in place.
#[test]
fn every_file_embedded_in_devmap_is_watched() {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .canonicalize()
        .unwrap();
    let watched: Vec<PathBuf> = build_git::watched_sources(&workspace)
        .unwrap()
        .iter()
        .map(|path| path.canonicalize().unwrap())
        .collect();
    let mut outside = 0;
    for krate in linked_crates(&workspace) {
        let mut files = Vec::new();
        rust_files(&krate.join("src"), &mut files);
        files.extend(Some(krate.join("build.rs")).filter(|path| path.is_file()));
        for file in files {
            for path in embedded(&fs::read_to_string(&file).unwrap()) {
                // A real one that is missing would not compile, so this is
                // Rust source inside a test's string.
                let Ok(target) = file.parent().unwrap().join(&path).canonicalize() else {
                    continue;
                };
                outside += usize::from(!target.starts_with(&workspace));
                assert!(
                    watched.iter().any(|root| target.starts_with(root)),
                    "{} embeds {}, which build.rs does not watch",
                    file.display(),
                    target.display()
                );
            }
        }
    }
    assert!(outside > 0, "the scan found none of the files it is for");
}

/// A source archive may lack a file, and watching a missing one would run the
/// script on every build.
#[test]
fn an_embedded_file_that_is_absent_is_not_watched() {
    let temp = testdir::create("build-watch-absent");
    let workspace = temp.join("rust");
    fs::create_dir_all(&workspace).unwrap();
    fs::write(workspace.join("Cargo.toml"), "[workspace]\n").unwrap();
    assert_eq!(
        build_git::watched_sources(&workspace).unwrap(),
        [workspace.join("Cargo.toml")]
    );
}
