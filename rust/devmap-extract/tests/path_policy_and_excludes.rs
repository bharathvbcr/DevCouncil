//! Criterion 1 tests for `PathPolicy`: tracked directories under exclusion
//! names (such as `src/build/x.rs`) and tracked root dot-directories (such as
//! `.github/scripts/check.py`) must be indexed, while untracked `build/` is
//! excluded.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use devmap_extract::subprocess::{git, run_bounded, Bounds, GIT_HEAD_DEADLINE};
use devmap_extract::{
    collect_project_manifests, collect_project_manifests_with_policy, collect_sources_with_report,
    PackageManifestSet, PathPolicy,
};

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

#[test]
fn manifest_discovery_matches_source_discovery_path_policy_exclusions() {
    let root = scratch_git_repo("manifest-policy-parity");

    // Real tracked packages that must be discovered.
    write(
        &root,
        "crates/real/Cargo.toml",
        "[package]\nname = \"real_crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(&root, "crates/real/src/lib.rs", "pub fn real() {}\n");
    write(
        &root,
        "src/build/Cargo.toml",
        "[package]\nname = \"tracked_build_crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(&root, "src/build/src/lib.rs", "pub fn tracked() {}\n");

    // dir:testdata (even when tracked in git, PathPolicy always excludes dir:testdata).
    write(
        &root,
        "rust/testdata/accuracy/swift_pkg/Package.swift",
        "// swift-tools-version:5.9\nimport PackageDescription\nlet package = Package(name: \"SwiftFixture\", targets: [.target(name: \"SwiftFixture\")])\n",
    );
    write(
        &root,
        "rust/testdata/accuracy/swift_pkg/Sources/SwiftFixture/App.swift",
        "struct App {}\n",
    );
    write(
        &root,
        "rust/testdata/accuracy/gradle_pkg/settings.gradle",
        "rootProject.name = 'fixture'\ninclude ':app'\n",
    );
    write(
        &root,
        "rust/testdata/accuracy/rust_pkg/Cargo.toml",
        "[package]\nname = \"testdata_crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &root,
        "rust/testdata/accuracy/rust_pkg/src/lib.rs",
        "pub fn fixture() {}\n",
    );

    // default_prefix: vendor/grammars (excluded even when tracked).
    write(
        &root,
        "vendor/grammars/tree-sitter-foo/Cargo.toml",
        "[package]\nname = \"grammar_crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &root,
        "vendor/grammars/tree-sitter-foo/src/lib.rs",
        "pub fn grammar() {}\n",
    );

    // Track the above files in git.
    run_git(
        &root,
        [
            "add",
            "crates/real/Cargo.toml",
            "crates/real/src/lib.rs",
            "src/build/Cargo.toml",
            "src/build/src/lib.rs",
            "rust/testdata/accuracy/swift_pkg/Package.swift",
            "rust/testdata/accuracy/swift_pkg/Sources/SwiftFixture/App.swift",
            "rust/testdata/accuracy/gradle_pkg/settings.gradle",
            "rust/testdata/accuracy/rust_pkg/Cargo.toml",
            "rust/testdata/accuracy/rust_pkg/src/lib.rs",
            "vendor/grammars/tree-sitter-foo/Cargo.toml",
            "vendor/grammars/tree-sitter-foo/src/lib.rs",
        ],
    );
    run_git(&root, ["commit", "-q", "-m", "initial"]);

    // Untracked excluded directory (`build/`).
    write(
        &root,
        "build/gen_crate/Cargo.toml",
        "[package]\nname = \"untracked_build_crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &root,
        "build/gen_crate/src/lib.rs",
        "pub fn generated() {}\n",
    );

    // Source discovery excludes testdata, vendor/grammars, and untracked build/.
    let (sources, report) = collect_sources_with_report(&root).expect("source discovery runs");
    let source_paths: BTreeSet<String> = sources.into_iter().map(|(path, _)| path).collect();
    assert!(source_paths.contains("crates/real/src/lib.rs"));
    assert!(source_paths.contains("src/build/src/lib.rs"));
    assert!(
        source_paths
            .iter()
            .all(|p| !p.contains("testdata") && !p.starts_with("vendor/grammars") && !p.starts_with("build/")),
        "source discovery must exclude testdata, vendor/grammars, and untracked build/: {source_paths:?}"
    );
    let excluded_dirs: BTreeSet<String> = report
        .excluded_by_policy()
        .map(|(path, _)| path.clone())
        .collect();
    assert!(
        excluded_dirs.contains("rust/testdata")
            && excluded_dirs.contains("vendor/grammars")
            && excluded_dirs.contains("build"),
        "source discovery must record excluded directories: {excluded_dirs:?}"
    );

    // Manifest discovery must have exact policy parity with source discovery.
    let manifests = collect_project_manifests(&root).expect("manifest discovery runs");
    let packages = PackageManifestSet::from_project_manifests(&manifests);
    let crate_dirs: BTreeSet<&str> = manifests
        .rust_crates
        .iter()
        .map(|krate| krate.dir.as_str())
        .collect();
    assert_eq!(
        crate_dirs,
        BTreeSet::from(["crates/real", "src/build"]),
        "manifest walk must include tracked real/build crates and exclude testdata, vendor/grammars, and untracked build/"
    );
    assert!(
        manifests.swift_targets.is_empty(),
        "excluded testdata swift fixture must not produce swift targets: {:?}",
        manifests.swift_targets
    );
    assert!(
        manifests.gradle_modules.is_empty(),
        "excluded testdata gradle fixture must not produce gradle modules: {:?}",
        manifests.gradle_modules
    );
    assert!(
        packages
            .packages
            .iter()
            .all(|pkg| !pkg.root_dir.contains("testdata")
                && !pkg.root_dir.starts_with("vendor/grammars")
                && !pkg.root_dir.starts_with("build")),
        "PackageManifestSet must not contain any policy-excluded packages: {:?}",
        packages.packages
    );
    // Manifest walk must not duplicate excluded_by_policy coverage gaps in refusals.
    assert!(
        manifests.refusals.iter().all(|(_, reason)| !matches!(
            reason,
            devmap_extract::model::DiscoverySkipReason::ExcludedByPolicy { .. }
        )),
        "manifest walk must not record duplicate ExcludedByPolicy gaps: {:?}",
        manifests.refusals
    );

    // Fixture-rooted walk: pointing collect_project_manifests directly at a testdata
    // fixture directory must NEVER prune walk_root itself.
    let swift_fixture_root = root.join("rust/testdata/accuracy/swift_pkg");
    let fixture_manifests =
        collect_project_manifests(&swift_fixture_root).expect("fixture-rooted manifest walk runs");
    assert!(
        !fixture_manifests.swift_targets.is_empty(),
        "fixture-rooted walk must still discover Package.swift targets"
    );

    let rust_fixture_root = root.join("rust/testdata/accuracy/rust_pkg");
    let rust_fixture_manifests =
        collect_project_manifests(&rust_fixture_root).expect("rust fixture-rooted walk runs");
    assert_eq!(
        rust_fixture_manifests.rust_crates.len(),
        1,
        "fixture-rooted walk must still discover Cargo.toml at walk_root"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn manifest_discovery_respects_env_exclude_prefixes_via_path_policy() {
    let root = scratch_git_repo("manifest-env-excludes");
    write(
        &root,
        "services/keep/go.mod",
        "module example.com/keep\n\ngo 1.22\n",
    );
    write(
        &root,
        "custom_out/generated/go.mod",
        "module example.com/generated\n\ngo 1.22\n",
    );
    write(
        &root,
        "custom_out/generated/Cargo.toml",
        "[package]\nname = \"env_excluded_crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );

    // Without custom env_excludes, both directories are discovered.
    let baseline = collect_project_manifests(&root).expect("baseline manifest walk");
    assert_eq!(baseline.go_modules.len(), 2);
    assert_eq!(baseline.rust_crates.len(), 1);

    // With custom env_excludes ("custom_out"), custom_out/ is pruned.
    let policy =
        PathPolicy::with_env_excludes(vec!["custom_out".to_string()]).with_root_tracking(&root);
    let filtered =
        collect_project_manifests_with_policy(&root, &policy).expect("policy-filtered walk");
    let module_prefixes: BTreeSet<&str> = filtered
        .go_modules
        .iter()
        .map(|m| m.prefix.as_str())
        .collect();
    assert_eq!(
        module_prefixes,
        BTreeSet::from(["example.com/keep"]),
        "env_exclude prefix must prune custom_out/go.mod"
    );
    assert!(
        filtered.rust_crates.is_empty(),
        "env_exclude prefix must prune custom_out/generated/Cargo.toml: {:?}",
        filtered.rust_crates
    );

    let _ = std::fs::remove_dir_all(&root);
}
