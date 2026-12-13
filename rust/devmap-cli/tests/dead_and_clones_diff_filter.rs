//! End-to-end CLI tests for `devmap dead` and `devmap clones` unified diff
//! (`--since`, `--delta-only`) and filter (`--path`, `--language`,
//! `--min-confidence`) contracts over a real git repository.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use serde_json::Value;

static SEQUENCE: AtomicU32 = AtomicU32::new(0);

fn temp_root(label: &str) -> PathBuf {
    let seq = SEQUENCE.fetch_add(1, Ordering::SeqCst);
    let root = std::env::temp_dir().join(format!(
        "devmap-dead-clones-diff-{label}-{}-{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("temp root");
    root
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Ada")
        .env("GIT_AUTHOR_EMAIL", "ada@example.com")
        .env("GIT_COMMITTER_NAME", "Ada")
        .env("GIT_COMMITTER_EMAIL", "ada@example.com")
        .output()
        .unwrap_or_else(|e| panic!("git {args:?}: {e}"));
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn devmap(repo: &Path, args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .args(args)
        .arg("--root")
        .arg(repo)
        .output()
        .expect("devmap runs");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

const SHARED_CLONE: &str = "\
def compute(rows, rate):
    total = 0
    for row in rows:
        if row.active:
            total += row.amount * rate
        else:
            total -= row.penalty
    return total
";

const EXISTING_CLONE: &str = "\
def stable_calc(pairs):
    result = {}
    idx = 0
    while idx < len(pairs):
        k, v = pairs[idx]
        if k not in result:
            result[k] = [v]
        else:
            result[k].append(v)
        idx += 1
    return result
";

const NEW_CLONE: &str = "\
def fold_values(items, offset):
    acc = 1
    for item in items:
        if item.enabled:
            acc = acc * item.factor + offset
        else:
            acc = acc - item.drain
    return acc
";

fn setup_repo(label: &str) -> (PathBuf, String, String) {
    let repo = temp_root(label);
    git(&repo, &["init", "--initial-branch=main"]);
    git(&repo, &["config", "user.name", "Ada"]);
    git(&repo, &["config", "user.email", "ada@example.com"]);

    for dir in ["legacy", "shared", "existing", "feat"] {
        std::fs::create_dir_all(repo.join(dir)).unwrap();
    }

    // Commit 1 (base): legacy dead function + two clone groups (shared, existing).
    std::fs::write(
        repo.join("legacy/old.rs"),
        "fn legacy_dead() -> i32 {\n    1\n}\n",
    )
    .unwrap();
    std::fs::write(repo.join("shared/a.py"), SHARED_CLONE).unwrap();
    std::fs::write(repo.join("shared/b.py"), SHARED_CLONE).unwrap();
    std::fs::write(repo.join("existing/x.py"), EXISTING_CLONE).unwrap();
    std::fs::write(repo.join("existing/y.py"), EXISTING_CLONE).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-m", "base", "--no-gpg-sign"]);
    let base_sha = git(&repo, &["rev-parse", "HEAD"]);

    // Commit 2 (head):
    // - new dead Rust & Go functions under feat/
    // - 3rd copy of SHARED_CLONE in feat/c.py (expanded)
    // - brand new clone pair in feat/d1.py + feat/d2.py (new)
    std::fs::write(
        repo.join("feat/new_rs.rs"),
        "fn feat_unused_rs() -> i32 {\n    2\n}\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("feat/new_go.go"),
        "package feat\n\nfunc featUnusedGo() int {\n\treturn 3\n}\n",
    )
    .unwrap();
    std::fs::write(repo.join("feat/c.py"), SHARED_CLONE).unwrap();
    std::fs::write(repo.join("feat/d1.py"), NEW_CLONE).unwrap();
    std::fs::write(repo.join("feat/d2.py"), NEW_CLONE).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-m", "feature", "--no-gpg-sign"]);
    let head_sha = git(&repo, &["rev-parse", "HEAD"]);

    let (ok, out, err) = devmap(&repo, &["build", "--full"]);
    assert!(ok, "build failed: {out}{err}");
    (repo, base_sha, head_sha)
}

#[test]
fn dead_and_clones_cli_enforce_diff_and_filter_contract() {
    let (repo, base_sha, head_sha) = setup_repo("e2e");

    // 1. `devmap dead --since <base> --min-confidence 0.5 --json`
    let (ok, out, err) = devmap(
        &repo,
        &[
            "dead",
            "--since",
            &base_sha,
            "--min-confidence",
            "0.5",
            "--json",
        ],
    );
    assert!(ok, "dead --since failed: {out}{err}");
    let dead_json: Value = serde_json::from_str(&out).expect("valid json");
    let items = dead_json["items"].as_array().expect("items array");
    assert!(
        !items.is_empty(),
        "expected dead items in feat/: {dead_json}"
    );
    assert!(
        items
            .iter()
            .all(|item| item["file_path"].as_str().unwrap().starts_with("feat/")),
        "legacy dead leaked into --since answer: {dead_json}"
    );
    assert_eq!(dead_json["scope"]["since"], base_sha);
    assert_eq!(dead_json["scope"]["until"], head_sha);
    assert_eq!(dead_json["scope"]["min_confidence"], 0.5);

    // 2. `devmap dead --path feat --language rust --json`
    let (ok, out, err) = devmap(
        &repo,
        &["dead", "--path", "feat", "--language", "rust", "--json"],
    );
    assert!(ok, "dead --path --language failed: {out}{err}");
    let dead_rs: Value = serde_json::from_str(&out).expect("valid json");
    let rs_items = dead_rs["items"].as_array().expect("items array");
    assert!(!rs_items.is_empty(), "expected rust dead items: {dead_rs}");
    assert!(
        rs_items
            .iter()
            .all(|item| item["file_path"].as_str().unwrap().ends_with(".rs")),
        "non-rust file leaked: {dead_rs}"
    );
    assert_eq!(dead_rs["scope"]["paths"], serde_json::json!(["feat"]));
    assert_eq!(dead_rs["scope"]["languages"], serde_json::json!(["rust"]));

    // 3. `devmap clones --since <base> --delta-only --json`
    let (ok, out, err) = devmap(
        &repo,
        &["clones", "--since", &base_sha, "--delta-only", "--json"],
    );
    assert!(ok, "clones --since --delta-only failed: {out}{err}");
    let clones_json: Value = serde_json::from_str(&out).expect("valid json");
    let groups = clones_json["groups"]["items"]
        .as_array()
        .expect("groups.items array");
    assert_eq!(
        groups.len(),
        2,
        "expected exactly 1 new + 1 expanded group: {clones_json}"
    );

    let expanded = groups
        .iter()
        .find(|g| g["delta"] == "expanded")
        .expect("expanded group missing");
    let expanded_files: HashSet<&str> = expanded["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["file_path"].as_str().unwrap())
        .collect();
    assert_eq!(
        expanded_files,
        HashSet::from(["shared/a.py", "shared/b.py", "feat/c.py"]),
        "expanded group must list full-corpus members including untouched files"
    );

    let new_group = groups
        .iter()
        .find(|g| g["delta"] == "new")
        .expect("new group missing");
    let new_files: HashSet<&str> = new_group["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["file_path"].as_str().unwrap())
        .collect();
    assert_eq!(new_files, HashSet::from(["feat/d1.py", "feat/d2.py"]));

    assert_eq!(clones_json["scope"]["since"], base_sha);
    assert_eq!(clones_json["scope"]["until"], head_sha);
    assert_eq!(clones_json["scope"]["delta_only"], true);

    // 4. Refusal checks: --delta-only without --since, and dash-prefixed --since.
    let (ok, _out, err) = devmap(&repo, &["clones", "--delta-only", "--json"]);
    assert!(!ok, "--delta-only without --since must fail");
    assert!(
        err.contains("delta-only") || err.contains("delta_only"),
        "{err}"
    );

    let (ok, _out, err) = devmap(&repo, &["dead", "--since=-bad", "--json"]);
    assert!(!ok, "dash-prefixed --since must fail");
    assert!(err.contains("begins with '-'"), "{err}");

    let _ = std::fs::remove_dir_all(&repo);
}
