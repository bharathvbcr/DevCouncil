//! `devmap seed --stacked` runs the bounded base-snapshot collection after it
//! provisions the lane (unless `--no-gc-bases`), reports it as `bases_gc`,
//! and never fails the seed because of it; `devmap seed --gc-bases` reports
//! the new counts.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

fn git(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(root)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn run_devmap(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_devmap"))
        .arg("--root")
        .arg(root)
        .args(args)
        .current_dir(root)
        .env_remove("DEVMAP_HOME")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("DEVMAP_AUTOSPAWN", "0")
        .env("TOKIO_WORKER_THREADS", "2")
        .env("RAYON_NUM_THREADS", "2")
        .output()
        .expect("run devmap")
}

fn run_json(root: &Path, args: &[&str]) -> Value {
    let out = run_devmap(root, args);
    assert!(
        out.status.success(),
        "devmap {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|err| panic!("devmap {args:?} did not emit valid JSON ({err}): {stdout}"))
}

fn scratch_dir(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "devmap-seed-bases-gc-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

/// Remove a scratch tree whose published bases are sealed read-only.
fn remove_scratch(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fn open_up(path: &Path) {
            let Ok(meta) = fs::symlink_metadata(path) else {
                return;
            };
            if meta.is_dir() {
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o755));
                for entry in fs::read_dir(path).into_iter().flatten().flatten() {
                    open_up(&entry.path());
                }
            }
        }
        open_up(dir);
    }
    let _ = fs::remove_dir_all(dir);
}

fn dead_pid() -> u32 {
    let mut child = Command::new("true").spawn().expect("spawn true");
    let pid = child.id();
    child.wait().unwrap();
    pid
}

fn common_git_dir(root: &Path) -> PathBuf {
    devmap_extract::paths::registered_common_git_dir(root).expect("registered checkout")
}

fn bases_entries(common: &Path) -> Vec<String> {
    let dir = common.join("devmap").join("bases").join("blobs");
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n != ".lock" && !n.starts_with(".stage-"))
        .collect();
    names.sort();
    names
}

#[test]
fn seed_stacked_collects_an_orphaned_donor_and_a_dead_stage_unless_told_not_to() {
    let base = scratch_dir("stacked");
    let main = base.join("main");
    fs::create_dir_all(main.join("src")).unwrap();
    fs::write(main.join("src/a.py"), "def alpha():\n    return 1\n").unwrap();
    git(&main, &["init", "-q"]);
    git(&main, &["add", "."]);
    git(&main, &["commit", "-qm", "initial"]);
    let main = main.canonicalize().unwrap();
    for name in ["donor", "lane-1", "lane-2", "lane-3"] {
        git(
            &main,
            &["worktree", "add", "-q", "--detach", &format!("../{name}")],
        );
    }
    let path = |name: &str| base.join(name).canonicalize().unwrap();
    let (donor, lane1, lane2, lane3) = (
        path("donor"),
        path("lane-1"),
        path("lane-2"),
        path("lane-3"),
    );
    let common = common_git_dir(&main);

    run_json(&main, &["--json", "build", ".", "--manifest", "--force"]);
    run_json(&donor, &["--json", "build", ".", "--manifest", "--force"]);
    let donor_seed = run_json(
        &lane1,
        &[
            "--json",
            "seed",
            "--stacked",
            "--from",
            donor.to_str().unwrap(),
        ],
    );
    assert_eq!(donor_seed["mode"], "stacked", "{donor_seed}");
    let donor_entries = bases_entries(&common);
    assert_eq!(donor_entries.len(), 1, "{donor_entries:?}");

    git(
        &main,
        &["worktree", "remove", "--force", donor.to_str().unwrap()],
    );
    let stage_name = format!(
        ".stage-gen-1-{}-{}-{}-{}",
        "e".repeat(12),
        "f".repeat(8),
        dead_pid(),
        1
    );
    let stage = common.join("devmap").join("bases").join(&stage_name);
    fs::create_dir_all(&stage).unwrap();

    // Opted out: nothing is collected and `bases_gc` says no pass ran.
    let kept = run_json(&lane2, &["--json", "seed", "--stacked", "--no-gc-bases"]);
    assert!(kept["bases_gc"].is_null(), "{kept}");
    assert!(stage.is_dir());
    assert!(bases_entries(&common).contains(&donor_entries[0]));

    // The default seed collects the dead stage, and in Format 3 retains
    // `donor`'s blob while `lane1` still holds a live lease on it.
    let seeded = run_json(&lane3, &["--json", "seed", "--stacked"]);
    let gc = &seeded["bases_gc"];
    assert_eq!(gc["removed_stale_stages"], 1, "{seeded}");
    assert_eq!(gc["deferred"], 0, "{seeded}");
    assert_eq!(gc["failures"], Value::Array(Vec::new()), "{seeded}");
    assert!(!stage.exists());

    // Every lane still opens: Format-3 lease-aware GC protected lane1's blob.
    for lane in [&lane1, &lane2, &lane3] {
        let status = run_devmap(lane, &["--json", "status"]);
        assert!(
            status.status.success(),
            "status of {} failed: {}",
            lane.display(),
            String::from_utf8_lossy(&status.stderr)
        );
    }

    // Once lane1 is removed, its lease expires and the orphaned donor blob is
    // collected on the next `--gc-bases` pass.
    git(
        &main,
        &["worktree", "remove", "--force", lane1.to_str().unwrap()],
    );
    let reclaim = run_json(&main, &["--json", "seed", "--gc-bases"]);
    assert_eq!(reclaim["removed_orphaned_donors"], 1, "{reclaim}");
    assert_eq!(reclaim["removed_expired_leases"], 1, "{reclaim}");
    let left = bases_entries(&common);
    assert_eq!(left.len(), 1, "{left:?}");
    assert_ne!(left[0], donor_entries[0]);

    // A follow-up pass has nothing left, and the text form names the counts.
    let explicit = run_json(&main, &["--json", "seed", "--gc-bases"]);
    assert_eq!(
        explicit["removed_generations"],
        Value::Array(Vec::new()),
        "{explicit}"
    );
    let text = run_devmap(&main, &["seed", "--gc-bases"]);
    assert!(text.status.success());
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(
        text.contains(
            "removed=0 retained=1 orphaned_donors=0 expired_leases=0 stale_stages=0 deferred=0"
        ),
        "{text}"
    );

    // Explicit `--bases-max-bytes` flag is accepted and never evicts the sole
    // live-donor base even when the budget is smaller than the entry.
    let tight = run_json(
        &main,
        &["--json", "seed", "--gc-bases", "--bases-max-bytes", "1"],
    );
    assert_eq!(
        tight["removed_generations"],
        Value::Array(Vec::new()),
        "{tight}"
    );
    assert_eq!(
        tight["retained_generations"].as_array().map(|a| a.len()),
        Some(1),
        "{tight}"
    );

    remove_scratch(&base);
}

#[test]
fn no_gc_bases_requires_stacked() {
    let base = scratch_dir("flag");
    let out = run_devmap(&base, &["seed", "--no-gc-bases"]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--stacked"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    remove_scratch(&base);
}
