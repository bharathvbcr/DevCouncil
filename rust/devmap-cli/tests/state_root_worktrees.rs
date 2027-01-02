//! End-to-end tests for `DEVMAP_STATE_ROOT`:
//!
//! 1. Concurrent linked worktrees under one `DEVMAP_STATE_ROOT` build and query
//!    independently without triggering `live_owner_refusal`.
//! 2. `devmap build --seed-from <main>` succeeds for a linked worktree when
//!    `DEVMAP_STATE_ROOT` is set, and still refuses with a clear error when
//!    flat `DEVMAP_HOME` is set.
//! 3. `devmap doctor` and `devmap paths` emit clear diagnostics for relative or
//!    empty `DEVMAP_STATE_ROOT` and fall back to in-repo state resolution.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .expect("git spawn");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn devmap_cmd(root: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_devmap"));
    cmd.arg("--root")
        .arg(root)
        .args(args)
        .env_remove("DEVMAP_HOME")
        .env_remove("DEVMAP_STATE_ROOT")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("DEVMAP_AUTOSPAWN", "0")
        .env("TOKIO_WORKER_THREADS", "2")
        .env("RAYON_NUM_THREADS", "2");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().expect("devmap spawn")
}

fn setup_repo_with_worktrees(tag: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let base = crate::testdir::create(tag).canonicalize().unwrap();
    let main = base.join("main");
    fs::create_dir_all(main.join("src")).unwrap();
    fs::write(
        main.join("src/a.py"),
        "def alpha():\n    return beta()\n\n\ndef beta():\n    return 1\n",
    )
    .unwrap();
    git(&main, &["init", "-q"]);
    git(&main, &["add", "."]);
    git(&main, &["commit", "-qm", "initial"]);
    git(&main, &["worktree", "add", "-q", "--detach", "../wt1"]);
    git(&main, &["worktree", "add", "-q", "--detach", "../wt2"]);
    let wt1 = base.join("wt1").canonicalize().unwrap();
    let wt2 = base.join("wt2").canonicalize().unwrap();
    let state_root = base.join("external-state-vol");
    fs::create_dir_all(&state_root).unwrap();
    (main.canonicalize().unwrap(), wt1, wt2, state_root)
}

#[test]
fn concurrent_linked_worktrees_build_and_query_under_state_root() {
    let (_main, wt1, wt2, state_root) = setup_repo_with_worktrees("state_root_concurrent");
    let state_root_str = state_root.to_string_lossy().into_owned();

    // Give each worktree a distinct symbol so queries prove isolation.
    fs::write(
        wt1.join("src/wt1_only.py"),
        "def only_in_wt1():\n    return 1\n",
    )
    .unwrap();
    fs::write(
        wt2.join("src/wt2_only.py"),
        "def only_in_wt2():\n    return 2\n",
    )
    .unwrap();

    // Build both worktrees concurrently under the same DEVMAP_STATE_ROOT.
    let (out1, out2) = std::thread::scope(|s| {
        let sr1 = state_root_str.as_str();
        let sr2 = state_root_str.as_str();
        let t1 = s.spawn(|| devmap_cmd(&wt1, &["build"], &[("DEVMAP_STATE_ROOT", sr1)]));
        let t2 = s.spawn(|| devmap_cmd(&wt2, &["build"], &[("DEVMAP_STATE_ROOT", sr2)]));
        (t1.join().unwrap(), t2.join().unwrap())
    });

    assert!(
        out1.status.success(),
        "wt1 build failed: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    assert!(
        out2.status.success(),
        "wt2 build failed: {}",
        String::from_utf8_lossy(&out2.stderr)
    );

    // Neither worktree should have created an in-repo .devmap directory.
    assert!(!wt1.join(".devmap").exists());
    assert!(!wt2.join(".devmap").exists());

    // Both worktrees query cleanly and see their own isolated symbols.
    let q1 = devmap_cmd(
        &wt1,
        &["--json", "search", "only_in_wt1"],
        &[("DEVMAP_STATE_ROOT", &state_root_str)],
    );
    assert!(
        q1.status.success(),
        "wt1 search failed: {}",
        String::from_utf8_lossy(&q1.stderr)
    );
    let q1_stdout = String::from_utf8_lossy(&q1.stdout);
    assert!(q1_stdout.contains("only_in_wt1"), "{q1_stdout}");

    let q2 = devmap_cmd(
        &wt2,
        &["--json", "search", "only_in_wt2"],
        &[("DEVMAP_STATE_ROOT", &state_root_str)],
    );
    assert!(
        q2.status.success(),
        "wt2 search failed: {}",
        String::from_utf8_lossy(&q2.stderr)
    );
    let q2_stdout = String::from_utf8_lossy(&q2.stdout);
    assert!(q2_stdout.contains("only_in_wt2"), "{q2_stdout}");
}

#[test]
fn build_seed_from_succeeds_under_state_root_and_refuses_under_flat_devmap_home() {
    let (main, wt1, wt2, state_root) = setup_repo_with_worktrees("state_root_seed_from");
    let state_root_str = state_root.to_string_lossy().into_owned();
    let main_str = main.to_string_lossy().into_owned();

    // Build main under DEVMAP_STATE_ROOT.
    let main_build = devmap_cmd(
        &main,
        &["build", "--manifest"],
        &[("DEVMAP_STATE_ROOT", &state_root_str)],
    );
    assert!(
        main_build.status.success(),
        "main build failed: {}",
        String::from_utf8_lossy(&main_build.stderr)
    );

    // Seed wt1 from main under DEVMAP_STATE_ROOT: must succeed!
    let seed_ok = devmap_cmd(
        &wt1,
        &["build", "--seed-from", &main_str],
        &[("DEVMAP_STATE_ROOT", &state_root_str)],
    );
    assert!(
        seed_ok.status.success(),
        "wt1 --seed-from under DEVMAP_STATE_ROOT failed: {}",
        String::from_utf8_lossy(&seed_ok.stderr)
    );

    // Flat DEVMAP_HOME still refuses --seed-from with a clear error.
    let flat_home = state_root.join("flat-shared");
    fs::create_dir_all(&flat_home).unwrap();
    let flat_home_str = flat_home.to_string_lossy().into_owned();
    let seed_refused = devmap_cmd(
        &wt2,
        &["build", "--seed-from", &main_str],
        &[("DEVMAP_HOME", &flat_home_str)],
    );
    assert!(
        !seed_refused.status.success(),
        "wt2 --seed-from under flat DEVMAP_HOME must fail closed"
    );
    let err = String::from_utf8_lossy(&seed_refused.stderr);
    assert!(
        err.contains("same store") && err.contains("DEVMAP_HOME"),
        "expected clear refusal naming shared DEVMAP_HOME store, got: {err}"
    );
}

#[test]
fn doctor_and_paths_diagnose_relative_and_empty_state_root_and_fall_back() {
    let base = crate::testdir::create("state_root_diag")
        .canonicalize()
        .unwrap();
    let repo = base.join("repo");
    fs::create_dir_all(repo.join(".devcouncil")).unwrap();
    git(&repo, &["init", "-q"]);
    let expected_fallback = repo.join(".devcouncil").canonicalize().unwrap();

    for (label, value) in [("relative", "relative/state/root"), ("empty", "")] {
        // `devmap paths --json`
        let paths_out = devmap_cmd(&repo, &["--json", "paths"], &[("DEVMAP_STATE_ROOT", value)]);
        assert!(
            paths_out.status.success(),
            "{label} paths failed: {}",
            String::from_utf8_lossy(&paths_out.stderr)
        );
        let paths_json: Value = serde_json::from_slice(&paths_out.stdout).unwrap();
        assert_eq!(
            PathBuf::from(paths_json["state_dir"].as_str().unwrap()),
            expected_fallback,
            "{label}: paths should fall back to .devcouncil"
        );
        let warn = paths_json["state_root_warning"]
            .as_str()
            .unwrap_or_else(|| {
                panic!("{label}: expected state_root_warning in paths: {paths_json}")
            });
        assert!(warn.contains("DEVMAP_STATE_ROOT"), "{label}: {warn}");

        // `devmap paths` text mode also prints the warning.
        let paths_text = devmap_cmd(&repo, &["paths"], &[("DEVMAP_STATE_ROOT", value)]);
        assert!(paths_text.status.success());
        let text_stdout = String::from_utf8_lossy(&paths_text.stdout);
        assert!(
            text_stdout.contains("warning:") && text_stdout.contains("DEVMAP_STATE_ROOT"),
            "{label}: expected text warning in devmap paths: {text_stdout}"
        );

        // `devmap doctor --json`
        let doctor_out = devmap_cmd(
            &repo,
            &["--json", "doctor"],
            &[("DEVMAP_STATE_ROOT", value)],
        );
        assert!(
            doctor_out.status.success(),
            "{label} doctor failed: {}",
            String::from_utf8_lossy(&doctor_out.stderr)
        );
        let doctor_json: Value = serde_json::from_slice(&doctor_out.stdout).unwrap();
        let doc_warn = doctor_json["state_root_warning"]
            .as_str()
            .unwrap_or_else(|| {
                panic!("{label}: expected state_root_warning in doctor: {doctor_json}")
            });
        assert!(
            doc_warn.contains("DEVMAP_STATE_ROOT"),
            "{label}: {doc_warn}"
        );
        let has_diag = doctor_json["diagnostics"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|d| d["code"] == "state_root");
        assert!(
            has_diag,
            "{label}: expected state_root diagnostic in doctor report: {}",
            doctor_json["diagnostics"]
        );
    }

    // Valid absolute DEVMAP_STATE_ROOT produces no warning.
    let abs_root = base.join("valid-state-root");
    let abs_root_str = abs_root.to_string_lossy().into_owned();
    let ok_out = devmap_cmd(
        &repo,
        &["--json", "paths"],
        &[("DEVMAP_STATE_ROOT", &abs_root_str)],
    );
    assert!(ok_out.status.success());
    let ok_json: Value = serde_json::from_slice(&ok_out.stdout).unwrap();
    assert!(
        ok_json["state_root_warning"].is_null(),
        "valid absolute DEVMAP_STATE_ROOT must not warn: {ok_json}"
    );
    assert!(
        PathBuf::from(ok_json["state_dir"].as_str().unwrap()).starts_with(&abs_root),
        "state_dir must be scoped under DEVMAP_STATE_ROOT: {ok_json}"
    );
}
