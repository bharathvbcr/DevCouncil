use smq::bisect::{evaluate_or_bisect, EvalVerdict};
use smq::git::{create_speculative_merge, QuarantinedWorktree};
use smq::runner::{ExecutionBackend, HybridRunner, TestRequest, TestRunner};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .env("GIT_AUTHOR_NAME", "tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .args(args)
        .output()
        .expect("git command should run");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_repo_with_branch() -> (TempDir, String) {
    let dir = TempDir::new().unwrap();
    git(dir.path(), &["init", "-b", "main"]);
    fs::write(dir.path().join("base.txt"), "base\n").unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-m", "initial"]);

    git(dir.path(), &["checkout", "-b", "pr-1"]);
    fs::write(dir.path().join("feature.txt"), "ok\n").unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-m", "add feature"]);
    git(dir.path(), &["checkout", "main"]);

    (dir, "pr-1".to_string())
}

fn write_executable_script(dir: &Path, name: &str, body: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    let mut perms = fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).unwrap();
    path
}

#[test]
fn bisect_isolates_single_culprit_and_recovers_healthy_targets() {
    let targets: Vec<String> = vec!["pr-1", "pr-2", "pr-3", "pr-4"]
        .into_iter()
        .map(String::from)
        .collect();

    let res = evaluate_or_bisect(&targets, |subset| {
        if subset.iter().any(|t| t == "pr-3") {
            Ok(EvalVerdict::Fail {
                reason: "unit test failed on pr-3".to_string(),
            })
        } else {
            Ok(EvalVerdict::Pass)
        }
    })
    .unwrap();

    assert!(res.bisected);
    assert_eq!(res.passing, vec!["pr-1", "pr-2", "pr-4"]);
    assert_eq!(res.culprits.len(), 1);
    assert_eq!(res.culprits[0].target, "pr-3");
    assert!(res.deferred.is_empty());
}

#[test]
fn bisect_handles_multiple_culprits_and_interaction_failure() {
    // Multiple culprits: pr-1 and pr-4 fail individually.
    let targets: Vec<String> = vec!["pr-1", "pr-2", "pr-3", "pr-4"]
        .into_iter()
        .map(String::from)
        .collect();
    let multi = evaluate_or_bisect(&targets, |subset| {
        if subset.iter().any(|t| t == "pr-1" || t == "pr-4") {
            Ok(EvalVerdict::Fail {
                reason: "broken".to_string(),
            })
        } else {
            Ok(EvalVerdict::Pass)
        }
    })
    .unwrap();
    assert_eq!(multi.passing, vec!["pr-2", "pr-3"]);
    let culprit_names: Vec<&str> = multi.culprits.iter().map(|c| c.target.as_str()).collect();
    assert_eq!(culprit_names, vec!["pr-1", "pr-4"]);

    // Interaction failure: pr-a and pr-b each pass alone, fail together.
    let pair = vec!["pr-a".to_string(), "pr-b".to_string()];
    let inter = evaluate_or_bisect(&pair, |subset| {
        if subset.len() == 2 {
            Ok(EvalVerdict::Fail {
                reason: "semantic interaction failure".to_string(),
            })
        } else {
            Ok(EvalVerdict::Pass)
        }
    })
    .unwrap();
    assert!(inter.bisected);
    assert_eq!(inter.passing, vec!["pr-a"]);
    assert!(inter.culprits.is_empty());
    assert_eq!(inter.deferred, vec!["pr-b"]);
}

#[test]
fn forge_runner_streams_git_bundle_on_stdin_and_waits() {
    let (repo, branch) = init_repo_with_branch();
    let wt = QuarantinedWorktree::create(repo.path(), "main").unwrap();
    let merged = create_speculative_merge(&wt, "main", &[branch]).unwrap();

    let bin_dir = TempDir::new().unwrap();
    let capture_bundle = bin_dir.path().join("captured.bundle");
    let capture_args = bin_dir.path().join("captured.args");

    // Fake `forge-sched` script that verifies `--priority land --bundle`, saves stdin bundle,
    // outputs a job ID on `submit`, and exits 0 on `wait`.
    let script = format!(
        r#"#!/bin/sh
set -eu
cmd="$1"
shift
if [ "$cmd" = "submit" ]; then
    printf '%s\n' "$@" > "{args_path}"
    cat > "{bundle_path}"
    echo "job-test-42"
    exit 0
elif [ "$cmd" = "wait" ]; then
    echo "tests passed on forge for $1"
    exit 0
fi
exit 2
"#,
        args_path = capture_args.display(),
        bundle_path = capture_bundle.display()
    );
    let fake_forge = write_executable_script(bin_dir.path(), "forge-sched", &script);

    let runner = HybridRunner::new(&fake_forge, false);
    let affected = vec!["tests/foo.rs".to_string()];
    let req = TestRequest {
        repo_name: "DevCouncil",
        head_sha: &merged.head_sha,
        affected_tests: &affected,
        test_cmd: "echo running {tests}",
        secrets: &[],
    };

    let outcome = runner.run_tests(&wt, &req).unwrap();
    assert!(outcome.passed);
    assert_eq!(outcome.backend, ExecutionBackend::Forge);
    assert!(outcome.fallback_reason.is_none());

    let recorded_args = fs::read_to_string(&capture_args).unwrap();
    assert!(recorded_args.contains("--priority\nland\n"));
    assert!(recorded_args.contains("--bundle\n"));
    assert!(recorded_args.contains(&merged.head_sha));

    let bundle_bytes = fs::read(&capture_bundle).unwrap();
    assert!(
        bundle_bytes.starts_with(b"# v2 git bundle")
            || bundle_bytes.starts_with(b"# v3 git bundle")
    );
}

#[test]
fn forge_unavailable_exit_69_falls_back_to_local_execution() {
    let (repo, branch) = init_repo_with_branch();
    let wt = QuarantinedWorktree::create(repo.path(), "main").unwrap();
    let merged = create_speculative_merge(&wt, "main", &[branch]).unwrap();

    let bin_dir = TempDir::new().unwrap();
    let offline_script = r#"#!/bin/sh
echo "scheduler status is 45s old: the daemon is not running" >&2
exit 69
"#;
    let fake_forge = write_executable_script(bin_dir.path(), "forge-sched", offline_script);

    let runner = HybridRunner::new(&fake_forge, false);
    let affected = vec!["tests/bar.rs".to_string()];
    let req = TestRequest {
        repo_name: "DevCouncil",
        head_sha: &merged.head_sha,
        affected_tests: &affected,
        test_cmd: "test -f feature.txt && echo local-ok:$SMQ_AFFECTED_TESTS",
        secrets: &[],
    };

    let outcome = runner.run_tests(&wt, &req).unwrap();
    assert!(outcome.passed);
    assert_eq!(outcome.backend, ExecutionBackend::Local);
    assert!(outcome
        .fallback_reason
        .as_deref()
        .unwrap_or("")
        .contains("exit Some(69)"));
    assert!(outcome.output_summary.contains("local-ok:tests/bar.rs"));
}
