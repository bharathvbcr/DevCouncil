//! End-to-end CLI tests for `--strict` exit gating on `devmap breaking-check`
//! and `devmap diff-check`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

struct ScratchRepo {
    root: PathBuf,
    db: PathBuf,
}

impl ScratchRepo {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock must be after epoch")
            .as_nanos();
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "devmap-strict-check-{tag}-{}-{stamp}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create temp root");
        let db = root.join(".devcouncil/index.sqlite");
        fs::create_dir_all(db.parent().unwrap()).expect("create db dir");

        git(&root, &["init"]);
        git(&root, &["config", "user.email", "test@example.com"]);
        git(&root, &["config", "user.name", "Test User"]);
        git(&root, &["config", "commit.gpgsign", "false"]);
        fs::write(root.join(".gitignore"), ".devcouncil/\n").expect("write .gitignore");

        Self { root, db }
    }

    fn commit(&self, msg: &str) -> String {
        git(&self.root, &["add", "-A"]);
        git(&self.root, &["commit", "-m", msg]);
        git(&self.root, &["rev-parse", "HEAD"]).trim().to_string()
    }

    fn build(&self) {
        let out = self.run_devmap(&["--json", "build", self.root.to_str().unwrap()]);
        assert!(
            out.status.success(),
            "devmap build failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn run_devmap(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_devmap"))
            .current_dir(&self.root)
            .env("DEVMAP_AUTOSPAWN", "0")
            .args(["--progress", "never", "--db"])
            .arg(&self.db)
            .args(args)
            .output()
            .unwrap_or_else(|err| panic!("devmap {args:?} failed to launch: {err}"))
    }
}

impl Drop for ScratchRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn git(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap_or_else(|err| panic!("git {args:?} failed to launch: {err}"));
    assert!(
        out.status.success(),
        "git {args:?} failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn parse_single_json(stdout: &[u8]) -> Value {
    let text = std::str::from_utf8(stdout).expect("stdout must be valid utf-8");
    let non_empty_lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(
        non_empty_lines.len(),
        1,
        "expected exactly one JSON report on stdout, got {} line(s):\n{text}",
        non_empty_lines.len()
    );
    serde_json::from_str(non_empty_lines[0])
        .unwrap_or_else(|err| panic!("stdout is not valid JSON: {err}\nstdout={text}"))
}

#[test]
fn breaking_check_strict_gates_blocking_and_degraded_runs() {
    let repo = ScratchRepo::new("breaking-check");
    fs::create_dir_all(repo.root.join("pkg")).unwrap();

    // Commit 1 (base): lib.py defines compute(a, b) and caller.py calls it.
    fs::write(
        repo.root.join("pkg/lib.py"),
        "def compute(a, b):\n    return a + b\n",
    )
    .unwrap();
    fs::write(
        repo.root.join("pkg/caller.py"),
        "from pkg.lib import compute\n\ndef run():\n    return compute(1, 2)\n",
    )
    .unwrap();
    let base_sha = repo.commit("initial");
    repo.build();

    // Commit 2 (clean): body-only change does not break callers.
    fs::write(
        repo.root.join("pkg/lib.py"),
        "def compute(a, b):\n    # safe internal refactor\n    total = a + b\n    return total\n",
    )
    .unwrap();
    let clean_sha = repo.commit("clean body change");

    // Clean diff passes under --strict in both JSON and human modes.
    let clean_json_out = repo.run_devmap(&[
        "--json",
        "breaking-check",
        "--base",
        &base_sha,
        "--head",
        &clean_sha,
        "--strict",
        "--no-cache",
    ]);
    assert!(
        clean_json_out.status.success(),
        "clean diff should exit 0 under --strict --json:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&clean_json_out.stdout),
        String::from_utf8_lossy(&clean_json_out.stderr)
    );
    let clean_report = parse_single_json(&clean_json_out.stdout);
    assert_eq!(clean_report["verdict"], "pass", "report: {clean_report}");
    assert_eq!(clean_report["blocking_count"], 0);
    assert!(
        clean_report["repository"].is_object(),
        "expected repository envelope on clean breaking-check --json: {clean_report}"
    );
    assert!(
        clean_report["repository"]["root"].is_string(),
        "expected repository.root on clean breaking-check --json: {clean_report}"
    );

    let clean_human_out = repo.run_devmap(&[
        "breaking-check",
        "--base",
        &base_sha,
        "--head",
        &clean_sha,
        "--strict",
        "--no-cache",
    ]);
    assert!(
        clean_human_out.status.success(),
        "clean diff should exit 0 under --strict human mode:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&clean_human_out.stdout),
        String::from_utf8_lossy(&clean_human_out.stderr)
    );

    // Commit 3 (blocking): remove `compute` without updating caller.py.
    fs::write(
        repo.root.join("pkg/lib.py"),
        "def compute_v2(a, b, c):\n    return a + b + c\n",
    )
    .unwrap();
    let breaking_sha = repo.commit("remove compute");

    // Without --strict, blocking diff still exits 0.
    let non_strict_out = repo.run_devmap(&[
        "--json",
        "breaking-check",
        "--base",
        &base_sha,
        "--head",
        &breaking_sha,
        "--no-cache",
    ]);
    assert!(
        non_strict_out.status.success(),
        "without --strict, breaking-check must exit 0:\nstderr={}",
        String::from_utf8_lossy(&non_strict_out.stderr)
    );
    let non_strict_report = parse_single_json(&non_strict_out.stdout);
    assert_eq!(
        non_strict_report["verdict"], "blocking",
        "expected blocking verdict: {non_strict_report}"
    );
    assert!(
        non_strict_report["blocking_count"].as_u64().unwrap_or(0) >= 1,
        "expected blocking_count >= 1: {non_strict_report}"
    );

    // With --strict --json: exits 1, exactly one valid JSON report on stdout, error on stderr.
    let strict_json_out = repo.run_devmap(&[
        "--json",
        "breaking-check",
        "--base",
        &base_sha,
        "--head",
        &breaking_sha,
        "--strict",
        "--no-cache",
    ]);
    assert_eq!(
        strict_json_out.status.code(),
        Some(1),
        "expected exit code 1 under --strict --json:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&strict_json_out.stdout),
        String::from_utf8_lossy(&strict_json_out.stderr)
    );
    let strict_report = parse_single_json(&strict_json_out.stdout);
    assert_eq!(strict_report["verdict"], "blocking");
    assert!(
        strict_report["repository"].is_object(),
        "expected repository envelope on strict breaking-check --json: {strict_report}"
    );
    assert!(
        strict_report["repository"]["root"].is_string(),
        "expected repository.root on strict breaking-check --json: {strict_report}"
    );
    let stderr_text = String::from_utf8_lossy(&strict_json_out.stderr);
    assert!(
        stderr_text.contains("breaking-check failed") && stderr_text.contains("blocking"),
        "expected gate error on stderr, got: {stderr_text}"
    );

    // With --strict (human mode): exits 1 and prints gate error.
    let strict_human_out = repo.run_devmap(&[
        "breaking-check",
        "--base",
        &base_sha,
        "--head",
        &breaking_sha,
        "--strict",
        "--no-cache",
    ]);
    assert_eq!(
        strict_human_out.status.code(),
        Some(1),
        "expected exit code 1 under --strict human mode:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&strict_human_out.stdout),
        String::from_utf8_lossy(&strict_human_out.stderr)
    );
    let human_output = format!(
        "{}\n{}",
        String::from_utf8_lossy(&strict_human_out.stdout),
        String::from_utf8_lossy(&strict_human_out.stderr),
    );
    assert!(
        human_output.contains("breaking-check failed"),
        "expected gate error in human mode output, got: {human_output}"
    );

    // Degraded run (unresolvable base rev): exits 0 without --strict, exits 1 with --strict.
    let degraded_ok = repo.run_devmap(&[
        "--json",
        "breaking-check",
        "--base",
        "nonexistent-rev-xyz",
        "--head",
        &clean_sha,
        "--no-cache",
    ]);
    assert!(
        degraded_ok.status.success(),
        "degraded run without --strict must exit 0:\nstderr={}",
        String::from_utf8_lossy(&degraded_ok.stderr)
    );
    let degraded_report = parse_single_json(&degraded_ok.stdout);
    assert_eq!(degraded_report["verdict"], "degraded");

    let degraded_strict_json = repo.run_devmap(&[
        "--json",
        "breaking-check",
        "--base",
        "nonexistent-rev-xyz",
        "--head",
        &clean_sha,
        "--strict",
        "--no-cache",
    ]);
    assert_eq!(
        degraded_strict_json.status.code(),
        Some(1),
        "degraded run with --strict --json must exit 1:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&degraded_strict_json.stdout),
        String::from_utf8_lossy(&degraded_strict_json.stderr)
    );
    let degraded_strict_report = parse_single_json(&degraded_strict_json.stdout);
    assert_eq!(degraded_strict_report["verdict"], "degraded");
    assert!(
        degraded_strict_report["repository"].is_object(),
        "expected repository envelope on degraded strict breaking-check --json: {degraded_strict_report}"
    );
    let deg_stderr = String::from_utf8_lossy(&degraded_strict_json.stderr);
    assert!(
        deg_stderr.contains("breaking-check failed") && deg_stderr.contains("degraded"),
        "expected degraded gate error on stderr, got: {deg_stderr}"
    );

    let degraded_strict_human = repo.run_devmap(&[
        "breaking-check",
        "--base",
        "nonexistent-rev-xyz",
        "--head",
        &clean_sha,
        "--strict",
        "--no-cache",
    ]);
    assert_eq!(
        degraded_strict_human.status.code(),
        Some(1),
        "degraded run with --strict human mode must exit 1:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&degraded_strict_human.stdout),
        String::from_utf8_lossy(&degraded_strict_human.stderr)
    );
}

#[test]
fn diff_check_strict_gates_findings_and_degraded_runs() {
    let repo = ScratchRepo::new("diff-check");
    fs::create_dir_all(repo.root.join("pkg")).unwrap();

    // Commit 1 (base): lib.py defines compute(a, b) and caller.py calls it.
    fs::write(
        repo.root.join("pkg/lib.py"),
        "def compute(a, b):\n    return a + b\n",
    )
    .unwrap();
    fs::write(
        repo.root.join("pkg/caller.py"),
        "from pkg.lib import compute\n\ndef run():\n    return compute(1, 2)\n",
    )
    .unwrap();
    let base_sha = repo.commit("initial");
    repo.build();

    // Commit 2 (clean): body-only change does not break callers.
    fs::write(
        repo.root.join("pkg/lib.py"),
        "def compute(a, b):\n    # safe internal refactor\n    return a + b\n",
    )
    .unwrap();
    let clean_sha = repo.commit("clean body change");

    // Clean diff passes under --strict in both JSON and human modes.
    let clean_json_out = repo.run_devmap(&[
        "--json",
        "diff-check",
        "--since",
        &base_sha,
        "--head",
        &clean_sha,
        "--strict",
    ]);
    assert!(
        clean_json_out.status.success(),
        "clean diff-check should exit 0 under --strict --json:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&clean_json_out.stdout),
        String::from_utf8_lossy(&clean_json_out.stderr)
    );
    let clean_report = parse_single_json(&clean_json_out.stdout);
    assert_eq!(clean_report["complete"], Value::Bool(true));
    assert_eq!(clean_report["findings"].as_array().map(Vec::len), Some(0));
    assert_eq!(clean_report["degraded"].as_array().map(Vec::len), Some(0));

    let clean_human_out = repo.run_devmap(&[
        "diff-check",
        "--since",
        &base_sha,
        "--head",
        &clean_sha,
        "--strict",
    ]);
    assert!(
        clean_human_out.status.success(),
        "clean diff-check should exit 0 under --strict human mode:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&clean_human_out.stdout),
        String::from_utf8_lossy(&clean_human_out.stderr)
    );

    // Commit 3 (blocking): remove `compute` without updating caller.py.
    fs::write(
        repo.root.join("pkg/lib.py"),
        "def compute_v2(a, b, c):\n    return a + b + c\n",
    )
    .unwrap();
    let breaking_sha = repo.commit("remove compute");

    // Without --strict, failing diff still exits 0.
    let non_strict_out = repo.run_devmap(&[
        "--json",
        "diff-check",
        "--since",
        &base_sha,
        "--head",
        &breaking_sha,
    ]);
    assert!(
        non_strict_out.status.success(),
        "without --strict, diff-check must exit 0:\nstderr={}",
        String::from_utf8_lossy(&non_strict_out.stderr)
    );
    let non_strict_report = parse_single_json(&non_strict_out.stdout);
    assert!(
        !non_strict_report["findings"]
            .as_array()
            .unwrap_or(&Vec::new())
            .is_empty(),
        "expected breaking findings: {non_strict_report}"
    );

    // With --strict --json: exits 1, exactly one valid JSON report on stdout, error on stderr.
    let strict_json_out = repo.run_devmap(&[
        "--json",
        "diff-check",
        "--since",
        &base_sha,
        "--head",
        &breaking_sha,
        "--strict",
    ]);
    assert_eq!(
        strict_json_out.status.code(),
        Some(1),
        "expected exit code 1 under --strict --json:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&strict_json_out.stdout),
        String::from_utf8_lossy(&strict_json_out.stderr)
    );
    let strict_report = parse_single_json(&strict_json_out.stdout);
    assert!(!strict_report["findings"]
        .as_array()
        .unwrap_or(&Vec::new())
        .is_empty());
    let stderr_text = String::from_utf8_lossy(&strict_json_out.stderr);
    assert!(
        stderr_text.contains("diff-check failed"),
        "expected gate error on stderr, got: {stderr_text}"
    );

    // With --strict (human mode): exits 1 and prints gate error.
    let strict_human_out = repo.run_devmap(&[
        "diff-check",
        "--since",
        &base_sha,
        "--head",
        &breaking_sha,
        "--strict",
    ]);
    assert_eq!(
        strict_human_out.status.code(),
        Some(1),
        "expected exit code 1 under --strict human mode:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&strict_human_out.stdout),
        String::from_utf8_lossy(&strict_human_out.stderr)
    );
    let human_output = format!(
        "{}\n{}",
        String::from_utf8_lossy(&strict_human_out.stdout),
        String::from_utf8_lossy(&strict_human_out.stderr),
    );
    assert!(
        human_output.contains("diff-check failed"),
        "expected gate error in human mode output, got: {human_output}"
    );

    // Degraded run: modify a file that was never indexed in the store
    // (store is indexed at base_sha, neither added_sha nor modified_sha).
    fs::write(
        repo.root.join("pkg/unindexed.py"),
        "def helper():\n    return 1\n",
    )
    .unwrap();
    let added_sha = repo.commit("add unindexed file");
    fs::write(
        repo.root.join("pkg/unindexed.py"),
        "def helper():\n    return 2\n",
    )
    .unwrap();
    let modified_sha = repo.commit("modify unindexed file");

    let degraded_ok = repo.run_devmap(&[
        "--json",
        "diff-check",
        "--since",
        &added_sha,
        "--head",
        &modified_sha,
    ]);
    assert!(
        degraded_ok.status.success(),
        "degraded diff-check without --strict must exit 0:\nstderr={}",
        String::from_utf8_lossy(&degraded_ok.stderr)
    );
    let degraded_report = parse_single_json(&degraded_ok.stdout);
    assert_eq!(degraded_report["complete"], Value::Bool(false));
    assert!(
        !degraded_report["degraded"]
            .as_array()
            .unwrap_or(&Vec::new())
            .is_empty(),
        "expected degraded reason for unindexed file: {degraded_report}"
    );

    let degraded_strict_json = repo.run_devmap(&[
        "--json",
        "diff-check",
        "--since",
        &added_sha,
        "--head",
        &modified_sha,
        "--strict",
    ]);
    assert_eq!(
        degraded_strict_json.status.code(),
        Some(1),
        "degraded diff-check with --strict --json must exit 1:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&degraded_strict_json.stdout),
        String::from_utf8_lossy(&degraded_strict_json.stderr)
    );
    let degraded_strict_report = parse_single_json(&degraded_strict_json.stdout);
    assert_eq!(degraded_strict_report["complete"], Value::Bool(false));
    let deg_stderr = String::from_utf8_lossy(&degraded_strict_json.stderr);
    assert!(
        deg_stderr.contains("diff-check failed") && deg_stderr.contains("complete=false"),
        "expected degraded gate error on stderr, got: {deg_stderr}"
    );

    let degraded_strict_human = repo.run_devmap(&[
        "diff-check",
        "--since",
        &added_sha,
        "--head",
        &modified_sha,
        "--strict",
    ]);
    assert_eq!(
        degraded_strict_human.status.code(),
        Some(1),
        "degraded diff-check with --strict human mode must exit 1:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&degraded_strict_human.stdout),
        String::from_utf8_lossy(&degraded_strict_human.stderr)
    );
}

fn write(repo: &ScratchRepo, rel: &str, content: &str) {
    let path = repo.root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn json_report(repo: &ScratchRepo, args: &[&str]) -> Value {
    let mut all = vec!["--json"];
    all.extend(args);
    let out = repo.run_devmap(&all);
    assert!(
        out.status.success(),
        "devmap {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    parse_single_json(&out.stdout)
}

/// Linked worktrees share one verdict cache, and an index built from edits that
/// were never committed has the commit and the generation number of a clean one.
#[test]
fn a_verdict_over_uncommitted_edits_is_not_served_to_another_worktree() {
    let repo = ScratchRepo::new("shared-cache");
    let caller = "from lib import compute\n\ndef run():\n    return compute(1)\n";
    write(&repo, "lib.py", "def compute(a):\n    return a\n");
    write(&repo, "caller.py", caller);
    let base = repo.commit("base");
    write(&repo, "lib.py", "def compute(a, b):\n    return a + b\n");
    repo.commit("head");
    let trees: Vec<ScratchRepo> = ["edited", "clean"]
        .into_iter()
        .map(|name| {
            let root = repo.root.with_extension(name);
            git(
                &repo.root,
                &["worktree", "add", "--detach", root.to_str().unwrap()],
            );
            let db = root.join(".devcouncil/index.sqlite");
            fs::create_dir_all(db.parent().unwrap()).unwrap();
            ScratchRepo { root, db }
        })
        .collect();
    // The edit is undone after the build, so only the index still holds it.
    write(&trees[0], "caller.py", "def run():\n    return 1\n");
    trees[0].build();
    write(&trees[0], "caller.py", caller);
    trees[1].build();
    let check = |tree| json_report(tree, &["breaking-check", "--base", &base]);
    let edited = check(&trees[0]);
    assert_eq!(edited["verdict"], "pass", "{edited}");
    let clean = check(&trees[1]);
    assert_eq!(clean["verdict"], "blocking", "{clean}");
    let again = check(&trees[1]);
    assert_eq!(again["cache_stats"]["range_cache_hit"], true, "{again}");
}

/// Which routes a range touches is asked by the text `VERB path`, and the first
/// route that text matches names the consumers. A wildcard route declared first
/// therefore lends its client to `/api/me`. The route check reads the worktree
/// too, so a cached verdict does not answer for an edited client.
#[test]
fn breaking_check_reads_the_clients_of_a_route_and_never_a_stale_verdict() {
    let repo = ScratchRepo::new("breaking-routes");
    let client = |url: &str, read: &str| {
        format!(
            "async function load() {{\n  const res = await fetch('{url}');\n  \
             const data = await res.json();\n  return {read};\n}}\n"
        )
    };
    write(
        &repo,
        "app.py",
        "from flask import Flask\napp = Flask(__name__)\n\
         @app.route('/<a>/<b>/<c>')\ndef page(a, b, c):\n    return {'html': 1}\n\
         @app.route('/api/me')\ndef me():\n    return {'name': 1}\n",
    );
    write(&repo, "web.ts", &client("/api/me", "data.name"));
    write(&repo, "page.ts", &client("/x/y/z", "data.html"));
    let base = repo.commit("base");
    write(&repo, "page.ts", &client("/x/y/z", "data.html + 1"));
    repo.commit("only the wildcard's client changes");
    repo.build();
    let check = || json_report(&repo, &["breaking-check", "--base", &base]);
    let report = check();
    assert_eq!(report["verdict"], "pass", "{report}");
    let report = check();
    assert_eq!(report["cache_stats"]["range_cache_hit"], true, "{report}");

    // The commits and the index stay the same; a file the check reads does not.
    write(&repo, "web.ts", &client("/api/me", "data.age"));
    let report = check();
    assert_eq!(report["verdict"], "blocking", "{report}");
    let route = &report["route_contracts"][0];
    assert_eq!(route["route"], "/api/me", "{report}");
    assert_eq!(route["missing_in_handler"], serde_json::json!(["age"]));
}

fn flask_app(body: &str) -> String {
    format!(
        "from flask import Flask\napp = Flask(__name__)\n\
         @app.route('/api/me')\ndef me():\n    return {body}\n"
    )
}

/// Reads one key of `/api/me`, and calls a URL that is not written out, as most
/// projects do somewhere.
fn web_client(key: &str) -> String {
    format!(
        "async function load(url) {{\n  const res = await fetch('/api/me');\n  \
         const data = await res.json();\n  await fetch(url);\n  return data.{key};\n}}\n"
    )
}

/// A handler that stops returning a key breaks the clients that read it, and in
/// the change that does it only the handler is edited.
#[test]
fn a_change_of_only_the_handler_is_checked_against_its_clients() {
    let repo = ScratchRepo::new("handler-in-doubt");
    let verdict = |base: &str| {
        let report = json_report(&repo, &["breaking-check", "--base", base]);
        let codes = report["degraded"].as_array().unwrap().iter();
        let codes: Vec<String> = codes.map(|d| d["code"].as_str().unwrap().into()).collect();
        (report["verdict"].as_str().unwrap().to_string(), codes)
    };
    let pass = ("pass".to_string(), vec![]);
    let unproven = ("degraded".to_string(), vec!["route_shape_unproven".into()]);
    write(
        &repo,
        "app.py",
        &flask_app("{'name': 1, 'age': 2, 'note': 3}"),
    );
    write(&repo, "web.ts", &web_client("age"));
    write(&repo, "other.ts", "export const n = 1;\n");
    repo.commit("base");
    write(&repo, "app.py", &flask_app("{'name': 1, 'age': 2}"));
    repo.commit("no client reads the note");
    repo.build();
    assert_eq!(verdict("HEAD~1"), pass);

    write(&repo, "app.py", &flask_app("{'name': 1}"));
    repo.commit("a client reads the age");
    // The index still holds the handler as it was, and then as it is.
    assert_eq!(verdict("HEAD~1").0, "degraded");
    repo.build();
    assert_eq!(verdict("HEAD~1"), unproven);
    assert_eq!(verdict("HEAD~1"), unproven);

    write(
        &repo,
        "app.py",
        &format!("# a note\n{}", flask_app("{'name': 1}")),
    );
    repo.commit("an edit that takes nothing away");
    repo.build();
    assert_eq!(verdict("HEAD~1"), pass);

    write(&repo, "app.py", &flask_app("{'name': 1, 'years': 2}"));
    write(&repo, "web.ts", &web_client("years"));
    repo.commit("the key and its client are renamed together");
    repo.build();
    assert_eq!(verdict("HEAD~2"), pass);

    // An indexed file that is now too large to search may hold a client. That
    // matters to a handler that lost something, and to no other change.
    let large = format!("//{}\n", " ".repeat(1 << 20));
    write(&repo, "app.py", &flask_app("{'name': 1}"));
    write(&repo, "web.ts", &web_client("name"));
    repo.commit("the handler loses a key that no client reads");
    repo.build();
    assert_eq!(verdict("HEAD~1"), pass);
    write(&repo, "other.ts", &large);
    let cut = ("degraded".to_string(), vec!["route_scan_incomplete".into()]);
    assert_eq!([verdict("HEAD~1"), verdict("HEAD~1")], [cut.clone(), cut]);
}

/// The scan reads 5,000 files at most. By name, the client comes after them, and
/// the index holds the call.
#[test]
fn a_client_or_handler_past_the_file_limit_is_still_compared() {
    let repo = ScratchRepo::new("many-files-indexed");
    for n in 0..5_000 {
        write(&repo, &format!("b/{n:04}.py"), "");
    }
    write(&repo, "service.py", &flask_app("{'name': 1, 'age': 2}"));
    write(&repo, "web.ts", &web_client("age"));
    repo.commit("base");
    write(&repo, "service.py", &flask_app("{'name': 1}"));
    repo.commit("a client reads the age");
    repo.build();
    let check = || json_report(&repo, &["breaking-check", "--base", "HEAD~1"]);
    let report = check();
    let reasons = report["degraded"].as_array().unwrap();
    assert_eq!(reasons.len(), 1, "{report}");
    assert_eq!(reasons[0]["code"], "route_shape_unproven", "{report}");
    write(&repo, "web.ts", &web_client("size"));
    repo.commit("the client reads a key that was never there");
    repo.build();
    let report = check();
    assert_eq!(report["verdict"], "blocking", "{report}");
    assert_eq!(report["degraded"], serde_json::json!([]), "{report}");
    assert_eq!(report["route_contracts"][0]["handler_file"], "service.py");
}

/// `web.ts` reads a field that the handler never returned. A change answers for
/// what it does: an edit around the field passes, one more client of it blocks.
#[test]
fn a_field_that_was_already_missing_does_not_block() {
    let repo = ScratchRepo::new("already-missing");
    let verdict = |what: &str| {
        repo.commit(what);
        repo.build();
        let report = json_report(&repo, &["breaking-check", "--base", "HEAD~1"]);
        assert_eq!(
            report["degraded"],
            serde_json::json!([]),
            "{what}: {report}"
        );
        report["verdict"].as_str().unwrap().to_string()
    };
    write(&repo, "app.py", &flask_app("{'name': 1}"));
    write(&repo, "web.ts", &web_client("age"));
    write(&repo, "list.ts", &web_client("name"));
    repo.commit("base");
    write(&repo, "app.py", &flask_app("{'name': 1, 'note': 3}"));
    assert_eq!(verdict("the handler"), "pass");
    write(&repo, "list.ts", &web_client("name + 1"));
    assert_eq!(verdict("a client that reads another field"), "pass");
    write(&repo, "web.ts", &web_client("age + 1"));
    assert_eq!(verdict("the client that reads it"), "pass");
    write(&repo, "app.py", &flask_app("{'name': 1}"));
    write(&repo, "web.ts", &web_client("age + 2"));
    assert_eq!(verdict("that client and the handler"), "pass");
    fs::remove_file(repo.root.join("web.ts")).unwrap();
    write(&repo, "ui/web.ts", &web_client("age"));
    assert_eq!(verdict("a move of that client"), "pass");
    write(&repo, "more.ts", &web_client("age"));
    assert_eq!(verdict("a new client that reads it"), "blocking");
}

/// Builds `base` and then `head` over it, and says what breaking-check finds:
/// the verdict and the codes. A file without text is deleted.
fn verdict_of(tag: &str, base: &[(&str, &str)], head: &[(&str, &str)]) -> String {
    let repo = ScratchRepo::new(tag);
    for (what, files) in [("base", base), ("head", head)] {
        for (path, text) in files {
            if text.is_empty() {
                fs::remove_file(repo.root.join(path)).unwrap();
            } else {
                write(&repo, path, text);
            }
        }
        repo.commit(what);
    }
    repo.build();
    let report = json_report(&repo, &["breaking-check", "--base", "HEAD~1"]);
    let codes = report["degraded"].as_array().unwrap().iter();
    let codes = codes.map(|reason| reason["code"].as_str().unwrap());
    let verdict = report["verdict"].as_str().unwrap();
    Vec::from_iter([verdict].into_iter().chain(codes)).join(" ")
}

const UNPROVEN: &str = "degraded route_shape_unproven";

/// The handlers stay as they are and the route is given to another one. What the
/// earlier one returned and the present one does not is in doubt.
#[test]
fn an_express_route_that_names_another_handler_is_compared_with_the_earlier_one() {
    let handlers = "export function getMe() {\n  return { name: 1, age: 2 };\n}\n\
                    export function getAll() {\n  return { id: 0, name: 1, age: 2 };\n}\n\
                    export function getMeV2() {\n  return { name: 1 };\n}\n";
    let app = |import: &str, handler: &str| {
        format!(
            "import express from 'express';\n{import}\nconst app = express();\n\
             app.get('/api/me', {handler});\n"
        )
    };
    let here = |handler: &str| app(handlers, handler);
    let there = |handler: &str| app("import { getMe, getAll, getMeV2 } from './h';", handler);
    let (age, size) = (web_client("age"), web_client("size"));
    let check = |tag: &str, base: &str, head: &str, client: &str| {
        let base = [("s.ts", base), ("h.ts", handlers), ("web.ts", client)];
        verdict_of(tag, &base, &[("s.ts", head)])
    };
    for (n, file) in [&here as &dyn Fn(&str) -> String, &there]
        .into_iter()
        .enumerate()
    {
        let to = |what: &str, handler: &str, client: &str| {
            let tag = format!("express-{what}-{n}");
            check(&tag, &file("getMe"), &file(handler), client)
        };
        assert_eq!(to("lost", "getMeV2", &age), UNPROVEN, "{n}");
        assert_eq!(to("kept", "getAll", &age), "pass", "{n}");
        assert_eq!(to("never", "getMeV2", &size), "pass", "{n}");
        assert_eq!(to("wrapped", "wrap(getMe)", &age), "pass", "{n}");
        assert_eq!(to("other", "wrap(getMeV2)", &age), UNPROVEN, "{n}");
        assert_eq!(to("same", "auth, getMe", &size), "pass", "{n}");
    }
    let inline = here("(req, res) => res.json({ name: 1, age: 2 })");
    assert_eq!(check("express-in", &here("getMe"), &inline, &age), "pass");
    let out = check("express-out", &inline, &here("getMeV2"), &age);
    assert_eq!(out, UNPROVEN);

    // The name stays, and comes from another module.
    let v2 = "export function getMe() {\n  return { name: 1 };\n}\n";
    let from = |module: &str| app(&format!("import {{ getMe }} from '{module}';"), "getMe");
    let (old, new) = (from("./h"), from("./v2"));
    for (client, found) in [(&age, UNPROVEN), (&size, "pass")] {
        let base = [("h.ts", handlers), ("v2.ts", v2), ("web.ts", client)];
        let base = [&base[..], &[("s.ts", &old)]].concat();
        assert_eq!(
            verdict_of("express-module", &base, &[("s.ts", &new)]),
            found
        );
    }
}

/// Another file declares a function of the same name, which says nothing about this
/// route. `zip` is only there and was never in the response.
#[test]
fn an_express_handler_is_looked_up_in_the_module_that_it_is_imported_from() {
    let handlers = "export function getMe() {\n  return { name: 1, age: 2 };\n}\n\
                    export function getMeV2() {\n  return { name: 1 };\n}\n";
    let other = "export function getMe() {\n  return { zip: 1 };\n}\n";
    let v2 = handlers.replace(", age: 2", "");
    let app = |import: &str, handler: &str| {
        format!(
            "import express from 'express';\n{import}\nconst app = express();\n\
             app.get('/api/me', {handler});\n"
        )
    };
    let check = |tag: &str, key: &str, base: &str, head: &str, moved: bool| {
        let client = web_client(key);
        let base = [
            ("s.ts", base),
            ("h.ts", handlers),
            ("v2.ts", &v2),
            ("svc/h.ts", other),
            (
                "d.ts",
                "export default (q, s) => s.json({ name: 1, age: 2 });\n",
            ),
            ("web.ts", &client),
        ];
        let moves = [("s.ts", head), ("h.ts", ""), ("x/h.ts", handlers)];
        verdict_of(tag, &base, &moves[..if moved { 3 } else { 1 }])
    };
    let named = app("import { getMe } from './h';", "getMe");
    let whole = |module: &str, name: &str| {
        let import = format!("import * as h from '{module}';");
        app(&import, &format!("h.{name}"))
    };
    let from_h = whole("./h", "getMe");
    let default = |name: &str| app(&format!("import {name} from './d';"), name);
    let inline = |name: &str| {
        let function = format!("function {name}(q, s) {{ s.json({{ name: 1, age: 2 }}); }}");
        app("", &function)
    };

    // The handler stays the same.
    for key in ["age", "zip"] {
        let same = |tag: &str, base: &str, head: &str| {
            assert_eq!(check(tag, key, base, head, false), "pass", "{tag} {key}");
        };
        let extension = app("import { getMe } from './h.js';", "getMe");
        same("extension", &named, &extension);
        same("namespace", &named, &from_h);
        same("default", &default("a"), &default("b"));
        same("function", &inline("a"), &inline("b"));
        let moved = app("import { getMe } from './x/h';", "getMe");
        assert_eq!(check("moved", key, &named, &moved, true), "pass", "{key}");
    }
    // It does not.
    for (tag, head) in [
        ("member", whole("./h", "getMeV2")),
        ("module", whole("./v2", "getMe")),
    ] {
        assert_eq!(check(tag, "age", &from_h, &head, false), UNPROVEN, "{tag}");
        assert_eq!(check(tag, "zip", &from_h, &head, false), "pass", "{tag}");
    }
}

/// A client that reads the fields of the body off a response of axios is held to
/// them, and one that asks the response itself reads no field.
#[test]
fn the_fields_of_an_axios_body_are_compared_and_the_names_of_the_response_are_not() {
    let client = |read: &str| {
        format!(
            "import axios from 'axios';\nexport async function load() {{\n  \
             const res = await axios.get('/api/me');\n  {read}\n}}\n"
        )
    };
    let whole = flask_app("{'name': 1, 'age': 2}");
    let less = flask_app("{'name': 1}");
    let check = |tag: &str, from: &str, to: &str, handler: [&str; 2]| {
        let (from, to) = (client(from), client(to));
        let base = [("app.py", handler[0]), ("web.ts", from.as_str())];
        let head = [("app.py", handler[1]), ("web.ts", to.as_str())];
        let head = Vec::from_iter(head.into_iter().zip(base).filter(|(new, old)| new != old));
        let head = Vec::from_iter(head.into_iter().map(|(new, _)| new));
        verdict_of(&format!("axios-{tag}"), &base, &head)
    };
    let name = "return res.data.name;";
    for (n, age) in [
        "return res.data.age;",
        "const { age } = unwrap(res);\n  return age;",
        "const user = res.data;\n  user.age = Number(user.age);\n  return user;",
    ]
    .into_iter()
    .enumerate()
    {
        let starts = check(&format!("starts-{n}"), name, age, [&less, &less]);
        assert_eq!(starts, "blocking", "{age}");
        let lost = check(&format!("lost-{n}"), age, age, [&whole, &less]);
        assert_eq!(lost, UNPROVEN, "{age}");
    }
    let asks = "if (res.status !== 200) throw res.statusText;\n  return res.data.name;";
    assert_eq!(check("asks", name, asks, [&less, &less]), "pass");
}

/// The earlier handler is in the repository, and the file with the route does not
/// name the file that declares it. It is found all the same: a field that neither
/// handler returned is no loss, and one that a changed client goes on reading is.
#[test]
fn an_earlier_handler_is_found_where_its_name_leads() {
    let app = |setup: &str, handler: &str| {
        format!(
            "import express from 'express';\n{setup}\nconst app = express();\n\
             app.get('/api/me', {handler});\n"
        )
    };
    let me = "export function getMe() {\n  return { name: 1, age: 2 };\n}\n";
    let v2 = "export function getMeV2() {\n  return { name: 1 };\n}\n";
    let class = "export class Users {\n  getMe() {\n    return { name: 1, age: 2 };\n  }\n\
                 \x20 getMeV2() {\n    return { name: 1 };\n  }\n}\n";
    // Another function of the name, which is not meant by any of these.
    let namesake = "export function getMe() {\n  return { zip: 1 };\n}\n\
                    export class Teams {\n  getMe() {\n    return { zip: 1 };\n  }\n}\n";
    let two = |module: &str| format!("import {{ getMe, getMeV2 }} from '{module}';");
    let urls = |name: &str| {
        format!(
            "from django.urls import path\nfrom app import views\n\
             urlpatterns = [path('api/me', views.{name})]\n"
        )
    };
    let go = |import: &str, handler: &str| {
        format!(
            "package main\n\nimport (\n\t\"github.com/gin-gonic/gin\"\n{import})\n\n\
             func main() {{\n\tr := gin.Default()\n\tr.GET(\"/api/me\", {handler})\n}}\n"
        )
    };
    let gin = "import \"github.com/gin-gonic/gin\"\n";
    let go_me = |package: &str| {
        format!(
            "package {package}\n\n{gin}\nfunc GetMe(c *gin.Context) {{\n\
             \tc.JSON(200, gin.H{{\"name\": 1, \"age\": 2}})\n}}\n"
        )
    };
    let go_v2 = |package: &str| {
        go_me(package)
            .replace("GetMe", "GetMeV2")
            .replace(", \"age\": 2", "")
    };
    let py = "def me(request):\n    return {'name': 1, 'age': 2}\n";
    let py_v2 = "def me_v2(request):\n    return {'name': 1}\n";
    let users = "\t\"example.com/shop/api/users\"\n";
    let new = |import: &str| format!("{import}\nconst users = new Users();");
    type Files<'a> = Vec<(&'a str, String)>;
    let cases: Vec<(&str, &str, [String; 2], Files)> = vec![
        (
            "names",
            "s.ts",
            [app(&two("./handlers"), "getMe"), app(&two("./handlers"), "getMeV2")],
            vec![
                ("handlers/index.ts", "export { load as getMe } from './me';\nimport { getMeV2 } from './v2';\nexport { getMeV2 };\n".into()),
                ("handlers/me.ts", me.replace("getMe", "load")),
                ("handlers/v2.ts", v2.into()),
            ],
        ),
        (
            "stars",
            "s.ts",
            [app(&two("./handlers"), "getMe"), app(&two("./handlers"), "getMeV2")],
            vec![
                ("handlers/index.ts", "export * from './all';\n".into()),
                ("handlers/all.ts", "export * from './v2';\nexport * from './me';\nexport * from './index';\n".into()),
                ("handlers/me.ts", me.into()),
                ("handlers/v2.ts", v2.into()),
            ],
        ),
        (
            "default",
            "s.ts",
            [app("import show from './handlers';", "show"), app(&two("./handlers/v2"), "getMeV2")],
            vec![
                ("handlers/index.ts", "export { default } from './me';\n".into()),
                ("handlers/me.ts", format!("{}export default getMe;\n", me.replace("export ", ""))),
                ("handlers/v2.ts", v2.into()),
            ],
        ),
        (
            "object",
            "s.ts",
            [app(&new("import { Users } from './users';"), "users.getMe"), app(&new("import { Users } from './users';"), "users.getMeV2")],
            vec![("users.ts", class.into())],
        ),
        (
            "object-index",
            "s.ts",
            [app(&new("import { Users } from './users';"), "users.getMe"), app(&new("import { Users } from './users';"), "users.getMeV2")],
            vec![("users/index.ts", "export * from './users';\n".into()), ("users/users.ts", class.into())],
        ),
        (
            "object-here",
            "s.ts",
            [app(&new(&format!("{class}{namesake}")), "users.getMe"), app(&new(&format!("{class}{namesake}")), "users.getMeV2")],
            vec![],
        ),
        (
            "init",
            "app/urls.py",
            [urls("me"), urls("me_v2")],
            vec![
                ("app/views/__init__.py", "from .me import *\nfrom .v2 import me_v2\n".into()),
                ("app/views/me.py", py.into()),
                ("app/views/v2.py", py_v2.into()),
                ("other/me.py", "def me(request):\n    return {'zip': 1}\n".into()),
            ],
        ),
        (
            "go",
            "api/main.go",
            [go(users, "users.GetMe"), go(users, "users.GetMeV2")],
            vec![
                ("go.mod", "// the shop\nmodule example.com/shop // v1\n\ngo 1.27\n".into()),
                ("api/users/me.go", go_me("users")),
                ("api/users/v2.go", go_v2("users")),
                ("teams/me.go", go_me("teams").replace("name", "zip")),
            ],
        ),
        (
            "go-same",
            "api/main.go",
            [go("", "GetMe"), go("", "GetMeV2")],
            vec![
                ("go.mod", "module example.com/shop\n".into()),
                ("api/me.go", go_me("main")),
                ("api/v2.go", go_v2("main")),
                ("teams/me.go", go_me("teams").replace("name", "zip")),
            ],
        ),
    ];
    for (tag, file, [from, to], files) in &cases {
        let check = |key: &str, changes: bool| {
            let client = web_client(key);
            let mut base = vec![(*file, from.as_str()), ("web.ts", client.as_str())];
            base.push(("svc/other.ts", namesake));
            base.extend(files.iter().map(|(path, text)| (*path, text.as_str())));
            let edited = format!("// Edited.\n{client}");
            let head = [(*file, to.as_str()), ("web.ts", edited.as_str())];
            let name = format!("leads-{tag}-{key}-{changes}");
            verdict_of(&name, &base, &head[..if changes { 2 } else { 1 }])
        };
        let found = [
            check("age", false),
            check("age", true),
            check("size", false),
            check("size", true),
        ];
        // Gin is given what to answer and returns nothing, so there no loss is proven.
        let goes_on = if tag.starts_with("go") {
            UNPROVEN
        } else {
            "blocking"
        };
        assert_eq!(found, [UNPROVEN, goes_on, "pass", "pass"], "{tag}");
    }
}

/// The package of the import is not the folder of its name in the repository.
#[test]
fn a_go_package_of_another_module_is_not_found_here() {
    let app = |import: &str, handler: &str| {
        format!(
            "package main\n\nimport (\n\t\"github.com/gin-gonic/gin\"\n\t\"{import}\"\n)\n\n\
             func main() {{\n\tr := gin.Default()\n\tr.GET(\"/api/me\", {handler})\n}}\n"
        )
    };
    let handler = |package: &str, name: &str, fields: &str| {
        format!(
            "package {package}\n\nimport \"github.com/gin-gonic/gin\"\n\n\
             func {name}(c *gin.Context) {{\n\tc.JSON(200, gin.H{{{fields}}})\n}}\n"
        )
    };
    let (from, to) = (
        app("example.com/other/users", "users.GetMe"),
        app("example.com/shop/v2", "v2.GetMeV2"),
    );
    let (me, v2) = (
        handler("users", "GetMe", "\"name\": 1, \"zip\": 1"),
        handler("v2", "GetMeV2", "\"name\": 1"),
    );
    let client = web_client("zip");
    let edited = format!("// Edited.\n{client}");
    let base = [
        ("go.mod", "module example.com/shop\n"),
        ("main.go", from.as_str()),
        ("users/me.go", me.as_str()),
        ("v2/me.go", v2.as_str()),
        ("web.ts", client.as_str()),
    ];
    let head = [("main.go", to.as_str()), ("web.ts", edited.as_str())];
    assert_eq!(verdict_of("leads-other-go", &base, &head), UNPROVEN);
}

/// The earlier handler is in a package that is not in the repository. The one
/// function of its name here is another one: what that wrote out is a guess, which
/// can withhold the verdict and never blocks.
#[test]
fn a_namesake_of_a_handler_that_was_not_found_does_not_block() {
    let app = |handler: &str, module: &str| {
        format!(
            "import express from 'express';\nimport {{ {handler} }} from '{module}';\n\
             const app = express();\napp.get('/api/me', {handler});\n"
        )
    };
    let (from, to) = (app("getMe", "accounts-pkg"), app("getMeV2", "./h"));
    let base = [
        ("s.ts", from.as_str()),
        (
            "h.ts",
            "export function getMeV2() {\n  return { name: 1 };\n}\n",
        ),
        (
            "svc/other.ts",
            "export function getMe() {\n  return { name: 1, zip: 1 };\n}\n",
        ),
        ("web.ts", &web_client("zip")),
    ];
    let client = web_client("zip + 1");
    let head = [("s.ts", to.as_str()), ("web.ts", &client)];
    assert_eq!(verdict_of("namesake", &base, &head), UNPROVEN);
}

/// As above, for a decorator that moves.
#[test]
fn a_flask_route_that_moves_to_another_handler_is_compared_with_the_earlier_one() {
    let app = "from flask import Flask\napp = Flask(__name__)\n";
    let handler = |bound: bool, name: &str, body: &str| {
        let route = if bound { "@app.route('/api/me')\n" } else { "" };
        format!("{route}def {name}():\n    return {body}\n")
    };
    let me = |bound: bool| handler(bound, "me", "{'name': 1, 'age': 2}");
    let v2 = |bound: bool| handler(bound, "me_v2", "{'name': 1}");
    let all = |bound: bool| handler(bound, "everyone", "{'age': 2, 'name': 1}");
    let file = |handlers: &[String]| format!("{app}{}", handlers.concat());
    let (age, size) = (web_client("age"), web_client("size"));

    // In one file: a switch, and a route that loses one of its two handlers.
    for (tag, base, head) in [
        ("switch", [me(true), v2(false)], [me(false), v2(true)]),
        ("one-of-two", [me(true), v2(true)], [me(false), v2(true)]),
    ] {
        let (base, head) = (file(&base), file(&head));
        for (client, found) in [(&age, UNPROVEN), (&size, "pass")] {
            let base = [("s.py", base.as_str()), ("web.ts", client)];
            assert_eq!(verdict_of(tag, &base, &[("s.py", &head)]), found, "{tag}");
        }
        // A client that goes on reading what the earlier handler wrote out breaks.
        let base = [("s.py", base.as_str()), ("web.ts", &age)];
        let client = web_client("age + 1");
        let head = [("s.py", head.as_str()), ("web.ts", &client)];
        assert_eq!(verdict_of(tag, &base, &head), "blocking", "{tag}");
    }
    let base = file(&[me(true), all(false)]);
    let base = [("s.py", base.as_str()), ("web.ts", &age)];
    let head = file(&[me(false), all(true)]);
    assert_eq!(verdict_of("kept", &base, &[("s.py", &head)]), "pass");

    // To a handler in another file.
    let (from, to) = (file(&[me(true)]), file(&[me(false)]));
    let other = |bound: bool| file(&[v2(bound)]);
    for (client, found) in [(&age, UNPROVEN), (&size, "pass")] {
        let base = [
            ("s.py", from.as_str()),
            ("t.py", &other(false)),
            ("web.ts", client),
        ];
        let head = [("s.py", to.as_str()), ("t.py", &other(true))];
        assert_eq!(verdict_of("across", &base, &head), found);
    }

    // Two services have the path. An edit of one says nothing about the other.
    let one = file(&[me(true), all(false)]);
    let base = [
        ("s.py", one.as_str()),
        ("t.py", &other(true)),
        ("web.ts", &age),
    ];
    let head = file(&[me(false), all(true)]);
    assert_eq!(verdict_of("two", &base, &[("s.py", &head)]), "pass");
}

/// `b.ts` starts to read a field that was missing all along. `a.ts` stops reading
/// it and still calls the route, so a part of it may have moved to `b.ts`.
#[test]
fn a_new_reader_is_not_hidden_by_a_client_that_stops_reading() {
    let (missing, name) = (flask_app("{'name': 1}"), web_client("name"));
    let age = web_client("age");
    let base = [("app.py", missing.as_str()), ("a.ts", &age)];
    let stops = [("a.ts", name.as_str()), ("b.ts", &age)];
    assert_eq!(verdict_of("stops", &base, &stops), UNPROVEN);
    // It no longer calls the route, or is gone.
    let moved = [("a.ts", "export const n = 1;\n"), ("b.ts", &age)];
    assert_eq!(verdict_of("moved", &base, &moved), "pass");
    assert_eq!(
        verdict_of("deleted", &base, &[("a.ts", ""), ("b.ts", &age)]),
        "pass"
    );
    // More start to read it than can have moved.
    let two = [&stops[..], &[("c.ts", &age)]].concat();
    assert_eq!(verdict_of("two-start", &base, &two), "blocking");
    // The field was there before, so a client that moved breaks as well.
    let aged = flask_app("{'name': 1, 'age': 2}");
    let base = [("app.py", aged.as_str()), ("a.ts", &age)];
    let head = [&stops[..], &[("app.py", &missing)]].concat();
    assert_eq!(verdict_of("both", &base, &head), "blocking");
}

/// The change takes a key out of the response and leaves the client that reads
/// it as it was. That is no proven break, and never a pass.
#[test]
fn a_response_key_removed_without_touching_its_client_gives_no_verdict() {
    let repo = ScratchRepo::new("handler-only");
    let handler = |keys: &str| {
        format!(
            "from flask import Flask\napp = Flask(__name__)\n\
             @app.route('/api/me')\ndef me():\n    return {{{keys}}}\n"
        )
    };
    write(&repo, "app.py", &handler("'name': 1, 'age': 2"));
    write(
        &repo,
        "web.ts",
        "async function load() {\n  const res = await fetch('/api/me');\n  \
         const data = await res.json();\n  return data.age;\n}\n",
    );
    let base = repo.commit("base");
    write(&repo, "app.py", &handler("'name': 1"));
    repo.commit("drop a key");
    repo.build();
    let report = json_report(&repo, &["breaking-check", "--base", &base]);
    assert_eq!(report["verdict"], "degraded", "{report}");
    assert_eq!(report["route_contracts"], serde_json::json!([]), "{report}");
    let reason = &report["degraded"][0];
    assert_eq!(reason["code"], "route_shape_unproven", "{report}");
    let message = reason["message"].as_str().unwrap();
    assert!(message.ends_with(": ANY /api/me: age"), "{message}");
}

/// The scan reads 5,000 files at most. By name, the changed client and its
/// handler come after them.
#[test]
fn a_changed_client_past_the_file_limit_is_compared_and_one_left_out_is_named() {
    let repo = ScratchRepo::new("many-files");
    let client = |key: &str| {
        format!(
            "async function load(url) {{\n  const res = await fetch('/api/me');\n  \
             const data = await res.json();\n  await fetch(url);\n  return data.{key};\n}}\n"
        )
    };
    for n in 0..5_000 {
        write(&repo, &format!("b/{n:04}.py"), "");
    }
    write(
        &repo,
        "service.py",
        "from flask import Flask\napp = Flask(__name__)\n\
         @app.route('/api/me')\ndef me():\n    return {'name': 1}\n",
    );
    write(&repo, "web.ts", &client("name"));
    write(&repo, "app.ts", &client("name"));
    let base = repo.commit("base");
    write(&repo, "web.ts", &client("name + 1"));
    write(&repo, "app.ts", &client("name + 1"));
    repo.commit("the clients change");
    repo.build();
    let check = || json_report(&repo, &["breaking-check", "--base", &base]);
    // The call whose URL is not written out does not take the answer away.
    let report = check();
    assert_eq!(report["verdict"], "pass", "{report}");
    write(&repo, "web.ts", &client("age"));
    let report = check();
    assert_eq!(report["verdict"], "blocking", "{report}");
    assert_eq!(report["degraded"], serde_json::json!([]), "{report}");

    // The other client is too large to search. The break that was found stands,
    // and without it there is no verdict, on the second run as on the first.
    let large = format!("{}//{}\n", client("age"), " ".repeat(1 << 20));
    write(&repo, "app.ts", &large);
    let report = check();
    assert_eq!(report["verdict"], "blocking", "{report}");
    assert_eq!(report["degraded"][0]["code"], "route_scan_incomplete");
    write(&repo, "web.ts", &client("name"));
    for report in [check(), check()] {
        assert_eq!(report["verdict"], "degraded", "{report}");
        assert_eq!(report["degraded"][0]["code"], "route_scan_incomplete");
        assert_eq!(report["cache_stats"]["range_cache_hit"], false, "{report}");
    }
}

/// Git names neither a file edited in a nested repository nor an ignored one,
/// and names a large asset only after reading it. The files the index holds are
/// compared instead, and an edited tree replaces the verdict of the last one.
#[test]
fn a_cached_route_verdict_is_checked_against_the_indexed_files_not_git() {
    let repo = ScratchRepo::new("nested-client");
    let client = |read: &str| {
        format!(
            "async function load() {{\n  const res = await fetch('/api/me');\n  \
             const data = await res.json();\n  return {read};\n}}\n"
        )
    };
    let app = "from flask import Flask\napp = Flask(__name__)\n\
               @app.route('/api/me')\ndef me():\n    return {'name': 1}\n";
    write(&repo, "app.py", app);
    write(&repo, "web.ts", &client("data.name"));
    let base = repo.commit("base");
    write(&repo, "web.ts", &client("data.name + 1"));
    repo.commit("client");
    fs::create_dir_all(repo.root.join("nest")).unwrap();
    git(&repo.root.join("nest"), &["init"]);
    let ignored = repo.root.with_extension("ignored");
    fs::write(&ignored, "mine.ts\n").unwrap();
    let ignored_arg = ignored.to_str().unwrap();
    git(&repo.root, &["config", "core.excludesFile", ignored_arg]);
    let others = vec!["nest/other.ts", "mine.ts", "new/other.ts"];
    // Git does not name the target of this link, and neither does the index.
    #[cfg(unix)]
    let others = {
        fs::create_dir_all(repo.root.join("gen")).unwrap();
        write(&repo, "gen/.gitignore", "*\n");
        std::os::unix::fs::symlink("gen/client.ts", repo.root.join("link.ts")).unwrap();
        [others, vec!["gen/client.ts"]].concat()
    };
    for other in &others {
        write(&repo, other, &client("data.name"));
    }
    repo.build();
    let check = || {
        let report = json_report(&repo, &["breaking-check", "--base", &base]);
        let cached = report["cache_stats"]["range_cache_hit"] == true;
        (report["verdict"].as_str().unwrap().to_string(), cached)
    };
    let pass = |cached| ("pass".to_string(), cached);
    assert_eq!(check(), pass(false));
    // `git status` fails on this index, and the check does not run it.
    let index = fs::read(repo.root.join(".git/index")).unwrap();
    write(&repo, ".git/index", "no index");
    assert_eq!(check(), pass(true));
    fs::write(repo.root.join(".git/index"), index).unwrap();
    for other in others {
        write(&repo, other, &client("data.age"));
        assert_eq!(check(), ("blocking".to_string(), false), "{other}");
        assert_eq!(check(), ("blocking".to_string(), true), "{other}");
        write(&repo, other, &client("data.name"));
        assert_eq!(check(), pass(false), "{other}");
    }
    let rows: i64 = rusqlite::Connection::open(&repo.db)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM breaking_range_verdict_cache",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 1);
    fs::remove_file(ignored).unwrap();
}

/// The files and the generation number stay the same when another version of
/// devmap builds the index, but the calls it finds in them need not.
#[test]
fn a_cached_verdict_is_not_served_for_an_index_of_another_extractor() {
    let repo = ScratchRepo::new("extractor");
    write(&repo, "app.py", "def f():\n    return 1\n");
    let base = repo.commit("base");
    write(&repo, "app.py", "def f():\n    return 2\n");
    repo.commit("head");
    repo.build();
    let cached = || {
        let report = json_report(&repo, &["breaking-check", "--base", &base]);
        assert_eq!(report["verdict"], "pass", "{report}");
        report["cache_stats"]["range_cache_hit"] == true
    };
    assert_eq!([cached(), cached()], [false, true]);
    let sql = "UPDATE file_payloads SET analyzer_version = '0.0.1:extract-v1'";
    let store = rusqlite::Connection::open(&repo.db).unwrap();
    assert_eq!(store.execute(sql, []).unwrap(), 1);
    drop(store);
    assert_eq!([cached(), cached()], [false, true]);
}

#[test]
fn degraded_store_produces_matching_honesty_across_breaking_check_diff_check_and_slice_pr() {
    let repo = ScratchRepo::new("degraded-honesty-parity");
    // Include a pattern-recovered COBOL file and an unrepairable syntax error so
    // `devmap build` genuinely records corpus parse gaps on the store.
    write(&repo, "pkg/lib.py", "def ok():\n    return 1\n");
    write(
        &repo,
        "pkg/broken.py",
        "def broken(\n    x = [\n    return\n)))}}}\n",
    );
    write(
        &repo,
        "pkg/legacy.cob",
        "       IDENTIFICATION DIVISION.\n       PROGRAM-ID. LEGACY.\n",
    );
    let _base = repo.commit("base");

    // Body-only change to clean file pkg/lib.py over HEAD~1..HEAD.
    write(&repo, "pkg/lib.py", "def ok():\n    return 2\n");
    let _head = repo.commit("body change");
    repo.build();

    let breaking = json_report(&repo, &["breaking-check", "--base", "HEAD~1"]);
    let diff = json_report(&repo, &["diff-check", "--since", "HEAD~1"]);
    let slice = json_report(&repo, &["slice-pr", "--since", "HEAD~1"]);

    assert_eq!(
        breaking["verdict"],
        Value::String("degraded".to_string()),
        "breaking-check must degrade on a store with parse gaps: {breaking}"
    );
    assert!(
        !breaking["degraded"]
            .as_array()
            .unwrap_or(&Vec::new())
            .is_empty(),
        "breaking-check must populate degraded on a degraded store: {breaking}"
    );
    assert!(
        breaking["walk_incomplete"].as_str().is_some(),
        "breaking-check must populate walk_incomplete: {breaking}"
    );

    assert_eq!(
        diff["complete"],
        Value::Bool(false),
        "diff-check must return complete=false on a degraded store: {diff}"
    );
    assert!(
        !diff["degraded"]
            .as_array()
            .unwrap_or(&Vec::new())
            .is_empty(),
        "diff-check must populate degraded on a degraded store: {diff}"
    );
    assert!(
        diff["walk_incomplete"].as_str().is_some(),
        "diff-check must populate walk_incomplete: {diff}"
    );

    // Corpus-gap caveats must match across breaking-check, diff-check, and slice-pr.
    assert_eq!(
        breaking["honesty"]["caveats"], diff["honesty"]["caveats"],
        "breaking-check and diff-check must emit identical honesty caveats:\nbreaking={breaking}\ndiff={diff}"
    );
    assert_eq!(
        breaking["honesty"]["caveats"][0], slice["honesty"]["caveats"][0],
        "breaking-check and slice-pr must emit identical store corpus-gap caveat:\nbreaking={breaking}\nslice={slice}"
    );

    // Both commands must fail closed with exit code 1 under --strict.
    let breaking_strict =
        repo.run_devmap(&["--json", "breaking-check", "--base", "HEAD~1", "--strict"]);
    assert_eq!(
        breaking_strict.status.code(),
        Some(1),
        "breaking-check --strict must exit 1 on degraded store:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&breaking_strict.stdout),
        String::from_utf8_lossy(&breaking_strict.stderr)
    );

    let diff_strict = repo.run_devmap(&["--json", "diff-check", "--since", "HEAD~1", "--strict"]);
    assert_eq!(
        diff_strict.status.code(),
        Some(1),
        "diff-check --strict must exit 1 on degraded store:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&diff_strict.stdout),
        String::from_utf8_lossy(&diff_strict.stderr)
    );
}
