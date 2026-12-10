use devmap_extract::model::{ExtractionEngine, FileLiveness, ParseOutcome, SymbolKind};
use devmap_extract::subprocess::{git, run_bounded, Bounds, GIT_HEAD_DEADLINE};
use devmap_extract::{extract_file, scan_tree};
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

fn tmp_dir(label: &str) -> std::path::PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-{label}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn makefile_targets_including_hyphenated_names_extract_as_fallback_functions() {
    let source = "\
.PHONY: bench-crossover lint test
SHELL := /bin/bash
FOO = a:b

define HELP
not_a_target:
\techo skip
endef

bench-crossover: build
\tcargo bench --bench crossover

lint test:
\t./scripts/check.sh
";
    let ext = extract_file("Makefile", source);
    assert_eq!(ext.language, "makefile");
    assert!(
        matches!(
            ext.engine,
            ExtractionEngine::RegexFallback {
                ref requested_language
            } if requested_language == "makefile"
        ),
        "unexpected engine: {:?}",
        ext.engine
    );
    assert!(
        matches!(ext.parse_outcome, ParseOutcome::Fallback { .. }),
        "unexpected outcome: {:?}",
        ext.parse_outcome
    );
    assert!(!ext.is_parse_failure());
    assert!(matches!(ext.file_liveness(), FileLiveness::NotCode { .. }));

    let fn_names: Vec<&str> = ext
        .symbols
        .iter()
        .filter(|s| s.kind == SymbolKind::Function)
        .map(|s| s.name.as_str())
        .collect();
    assert_eq!(fn_names, vec!["bench-crossover", "lint", "test"]);
    assert!(ext.symbols.iter().any(|s| s.kind == SymbolKind::File));
}

#[test]
fn empty_or_variable_only_makefile_is_not_a_parse_failure() {
    let ext = extract_file("mk/vars.mk", "CC := clang\nCFLAGS = -O2\n");
    assert_eq!(ext.language, "makefile");
    assert!(!ext.is_parse_failure());
    assert!(matches!(ext.parse_outcome, ParseOutcome::Fallback { .. }));
    assert_eq!(ext.symbols.len(), 1);
    assert_eq!(ext.symbols[0].kind, SymbolKind::File);
}

#[test]
fn github_workflow_jobs_extract_while_ordinary_yaml_stays_not_applicable() {
    let workflow_src = "\
name: CI
on: [push]
jobs:
  walkthrough:
    name: Walkthrough Suite
    runs-on: ubuntu-latest
    steps:
      - name: Run inline script
        run: |
          echo \"jobs:\"
          not_a_job:
            runs-on: ubuntu-latest
  release:
    needs: walkthrough
    runs-on: ubuntu-latest
    steps:
      - run: echo ok
";
    let wf = extract_file(".github/workflows/ci.yml", workflow_src);
    assert_eq!(wf.language, "yaml");
    assert!(
        matches!(
            wf.engine,
            ExtractionEngine::RegexFallback {
                ref requested_language
            } if requested_language == "yaml"
        ),
        "unexpected engine: {:?}",
        wf.engine
    );
    assert!(matches!(wf.parse_outcome, ParseOutcome::Fallback { .. }));
    assert!(!wf.is_parse_failure());
    assert!(matches!(wf.file_liveness(), FileLiveness::NotCode { .. }));

    let jobs: Vec<(&str, Option<&str>)> = wf
        .symbols
        .iter()
        .filter(|s| s.kind == SymbolKind::Function)
        .map(|s| (s.name.as_str(), s.signature.as_deref()))
        .collect();
    assert_eq!(
        jobs,
        vec![
            ("walkthrough", Some("job walkthrough: Walkthrough Suite")),
            ("release", Some("job release")),
        ]
    );

    let ordinary_src = "\
jobs:
  not_a_workflow_job:
    runs-on: ubuntu-latest
function ghost() {}
";
    let conf = extract_file("conf.yaml", ordinary_src);
    assert_eq!(conf.language, "yaml");
    assert!(
        matches!(
            conf.engine,
            ExtractionEngine::NotApplicable { ref language } if language == "yaml"
        ),
        "ordinary yaml must stay NotApplicable: {:?}",
        conf.engine
    );
    assert!(!conf.is_parse_failure());
    assert_eq!(conf.symbols.len(), 1);
    assert_eq!(conf.symbols[0].kind, SymbolKind::File);
}

fn run_git<const N: usize>(root: &std::path::Path, args: [&str; N]) {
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

/// PathPolicy (owner ruling 2026-11-29): a root dot-directory that is not VCS
/// or devmap state is indexed like any other directory. Committed
/// `.github/dependabot.yml` is discovered beside the workflow and the Makefile;
/// an untracked `.github` file is admitted too, since PathPolicy has no
/// untracked rule for `.github`; an untracked tooling directory (`.cache`) is
/// excluded by policy, and a state directory (`.devcouncil`) never enters.
/// `CODEOWNERS` is no source language, so it is refused as non-source in
/// `.github/` and at the root alike: the dot-directory is not the reason.
#[test]
fn scan_tree_indexes_makefile_workflows_and_dot_github_files_but_not_tooling_or_state_dirs() {
    let dir = tmp_dir("buildfiles-scan");
    run_git(&dir, ["init", "-q"]);
    run_git(&dir, ["config", "user.email", "test@example.com"]);
    run_git(&dir, ["config", "user.name", "Test"]);
    fs::create_dir_all(dir.join(".github/workflows")).unwrap();
    fs::write(dir.join("Makefile"), "build:\n\techo build\n").unwrap();
    fs::write(
        dir.join(".github/workflows/ci.yml"),
        "jobs:\n  ci:\n    runs-on: ubuntu-latest\n",
    )
    .unwrap();
    fs::write(
        dir.join(".github/dependabot.yml"),
        "version: 2\nupdates: []\n",
    )
    .unwrap();
    fs::write(dir.join(".github/CODEOWNERS"), "* @owner\n").unwrap();
    fs::write(dir.join("CODEOWNERS"), "* @owner\n").unwrap();
    fs::write(dir.join("conf.yaml"), "key: value\n").unwrap();
    run_git(
        &dir,
        [
            "add",
            "Makefile",
            "conf.yaml",
            "CODEOWNERS",
            ".github/workflows/ci.yml",
            ".github/dependabot.yml",
            ".github/CODEOWNERS",
        ],
    );
    run_git(&dir, ["commit", "-q", "-m", "tracked"]);
    // Untracked, after the commit.
    fs::write(dir.join(".github/labeler.yml"), "docs: []\n").unwrap();
    fs::create_dir_all(dir.join(".cache")).unwrap();
    fs::write(dir.join(".cache/tool.yml"), "cached: true\n").unwrap();
    fs::create_dir_all(dir.join(".devcouncil")).unwrap();
    fs::write(dir.join(".devcouncil/state.yml"), "state: 1\n").unwrap();

    let tree = scan_tree(&dir).unwrap();
    let paths: Vec<&str> = tree.sources.iter().map(|(path, _)| path.as_str()).collect();
    for admitted in [
        "Makefile",
        "conf.yaml",
        ".github/workflows/ci.yml",
        ".github/dependabot.yml",
        ".github/labeler.yml",
    ] {
        assert!(
            paths.contains(&admitted),
            "{admitted} must be indexed: {paths:?}"
        );
    }
    for refused in [
        ".github/CODEOWNERS",
        "CODEOWNERS",
        ".cache/tool.yml",
        ".devcouncil/state.yml",
    ] {
        assert!(
            !paths.contains(&refused),
            "{refused} must not be indexed: {paths:?}"
        );
    }
    assert!(!paths.iter().any(|p| p.starts_with(".git/")), "{paths:?}");

    let skipped: Vec<(String, String)> = tree
        .report
        .skipped_paths
        .iter()
        .map(|(path, why)| (path.clone(), why.to_string()))
        .collect();
    let reason = |path: &str| {
        skipped
            .iter()
            .find(|(p, _)| p == path)
            .map(|(_, why)| why.clone())
    };
    assert_eq!(
        reason(".github/CODEOWNERS"),
        reason("CODEOWNERS"),
        "CODEOWNERS is refused for one reason in .github/ and at the root: {skipped:?}"
    );
    assert!(
        reason(".github/CODEOWNERS").is_some_and(|why| why.contains("not an indexable source")),
        "{skipped:?}"
    );
    assert!(
        skipped
            .iter()
            .any(|(p, why)| p.starts_with(".cache") && why.contains("excluded by policy")),
        "untracked .cache/ is excluded by policy: {skipped:?}"
    );

    let _ = fs::remove_dir_all(&dir);
}
