//! Criterion 1 tests for `PathPolicy`: tracked directories under exclusion
//! names (such as `src/build/x.rs`) and tracked root dot-directories (such as
//! `.github/scripts/check.py`) must be indexed, while untracked `build/` is
//! excluded.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use devmap_extract::collect_sources_with_report;
use devmap_extract::subprocess::{git, run_bounded, Bounds, GIT_HEAD_DEADLINE};

fn scratch_git_repo(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "devmap-path-policy-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    run_git(&root, ["init", "-q"]);
    run_git(&root, ["config", "user.email", "test@example.com"]);
    run_git(&root, ["config", "user.name", "Test"]);
    root.canonicalize().unwrap()
}

fn run_git<const N: usize>(root: &Path, args: [&str; N]) {
    let mut cmd = git(root, args).expect("build git command");
    let captured = run_bounded(
        &mut cmd,
        Bounds {
            deadline: GIT_HEAD_DEADLINE,
            stdout_cap: 64 * 1024,
            stderr_cap: 64 * 1024,
        },
    )
    .expect("run git");
    assert!(
        captured.status.success(),
        "git {args:?} failed: {}",
        captured.stderr_trimmed()
    );
}

fn write(root: &Path, relative: &str, contents: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
}

#[test]
fn tracked_build_dir_and_root_dot_dir_are_indexed_while_untracked_build_is_excluded() {
    let root = scratch_git_repo("tracked-build");
    write(&root, "src/main.rs", "fn main() {}\n");
    write(&root, "src/build/x.rs", "pub fn tracked_helper() {}\n");
    write(
        &root,
        ".github/scripts/check.py",
        "def check():\n    return 1\n",
    );
    run_git(
        &root,
        [
            "add",
            "src/main.rs",
            "src/build/x.rs",
            ".github/scripts/check.py",
        ],
    );
    run_git(&root, ["commit", "-q", "-m", "initial"]);

    // Untracked build directory must still be excluded by policy.
    write(&root, "build/gen.rs", "pub fn generated() {}\n");

    let (sources, report) = collect_sources_with_report(&root).expect("discovery runs");
    let paths: BTreeSet<String> = sources.into_iter().map(|(path, _)| path).collect();

    assert!(
        paths.contains("src/main.rs"),
        "ordinary tracked source must be indexed: {paths:?}"
    );
    assert!(
        paths.contains("src/build/x.rs"),
        "tracked file under src/build/ must be indexed: {paths:?}"
    );
    assert!(
        paths.contains(".github/scripts/check.py"),
        "tracked file under root dot-dir .github/ must not be excluded by a blanket dot rule: {paths:?}"
    );
    assert!(
        !paths.contains("build/gen.rs"),
        "untracked build/ must be excluded by policy: {paths:?}"
    );
    let excluded: Vec<(String, String)> = report
        .excluded_by_policy()
        .map(|(path, rule)| (path.clone(), rule.to_string()))
        .collect();
    assert!(
        excluded
            .iter()
            .any(|(path, rule)| path == "build" && rule.contains("build")),
        "untracked build/ must be recorded as ExcludedByPolicy in DiscoveryReport: {excluded:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn non_git_repo_excludes_build_dir_and_state_dot_dirs_with_policy_reasons() {
    let root = std::env::temp_dir().join(format!(
        "devmap-path-policy-nongit-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    write(&root, "src/lib.rs", "pub fn ok() {}\n");
    write(&root, "build/gen.rs", "pub fn generated() {}\n");
    write(&root, ".devcouncil/scratch.rs", "pub fn state() {}\n");
    write(&root, ".github/check.py", "def check():\n    return 1\n");

    let (sources, report) = collect_sources_with_report(&root).expect("discovery runs");
    let paths: BTreeSet<String> = sources.into_iter().map(|(path, _)| path).collect();
    assert!(paths.contains("src/lib.rs"), "{paths:?}");
    assert!(
        paths.contains(".github/check.py"),
        "non-VCS/non-state root dot-dirs like .github/ are not excluded: {paths:?}"
    );
    assert!(!paths.contains("build/gen.rs"), "{paths:?}");
    assert!(!paths.contains(".devcouncil/scratch.rs"), "{paths:?}");

    let excluded: Vec<(String, String)> = report
        .excluded_by_policy()
        .map(|(path, rule)| (path.clone(), rule.to_string()))
        .collect();
    assert!(
        excluded.iter().any(|(path, _)| path == "build"),
        "non-git build/ must be recorded as ExcludedByPolicy: {excluded:?}"
    );
    assert!(
        report.skipped_paths.iter().any(|(path, reason)| {
            path == ".devcouncil"
                && matches!(
                    reason,
                    devmap_extract::model::DiscoverySkipReason::NonSource
                )
        }),
        ".devcouncil state dir must be skipped as NonSource: {:?}",
        report.skipped_paths
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn path_policy_env_excludes_and_rule_set_stamp_reflect_configuration() {
    let default_policy = devmap_extract::PathPolicy::with_env_excludes(Vec::new());
    let custom_policy = devmap_extract::PathPolicy::with_env_excludes(vec![
        "vendor/generated/".to_string(),
        "proto_out".to_string(),
    ]);
    assert_ne!(
        default_policy.rule_set_stamp(),
        custom_policy.rule_set_stamp(),
        "rule_set_stamp must change when DEVMAP_INDEX_EXCLUDES changes"
    );
    assert_eq!(
        custom_policy.evaluate("vendor/generated/foo.rs"),
        devmap_extract::PathVerdict::ExcludedByPolicy {
            rule: "env_exclude:vendor/generated".to_string()
        }
    );
    assert_eq!(
        custom_policy.evaluate("proto_out/api.go"),
        devmap_extract::PathVerdict::ExcludedByPolicy {
            rule: "env_exclude:proto_out".to_string()
        }
    );
    assert_eq!(
        custom_policy.evaluate("src/main.rs"),
        devmap_extract::PathVerdict::Indexable
    );
}

#[test]
fn canonical_is_test_path_does_not_match_test_substring_inside_identifiers() {
    assert!(devmap_extract::is_test_path("tests/unit_helper.rs"));
    assert!(devmap_extract::is_test_path("src/testing/mod.rs"));
    assert!(devmap_extract::is_test_path("src/foo_test.go"));
    assert!(devmap_extract::is_test_path("src/test_foo.py"));
    assert!(devmap_extract::is_test_path("src/App.test.tsx"));
    assert!(!devmap_extract::is_test_path("src/contest_utils.rs"));
    assert!(!devmap_extract::is_test_path("src/attest_service.rs"));
    assert!(!devmap_extract::is_test_path("src/latest_state.py"));
    assert!(!devmap_extract::is_test_path("src/testimony.rs"));
}
