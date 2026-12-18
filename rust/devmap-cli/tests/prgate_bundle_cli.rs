//! End-to-end CLI tests for `devmap prgate-bundle`.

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
            "devmap-prgate-bundle-{tag}-{}-{stamp}-{seq}",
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
fn prgate_bundle_emits_all_seven_stages_under_single_generation() {
    let repo = ScratchRepo::new("full");
    fs::create_dir_all(repo.root.join("pkg")).unwrap();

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
    fs::write(repo.root.join("README.md"), "# initial\n").unwrap();
    let base_sha = repo.commit("base");

    fs::write(
        repo.root.join("pkg/lib.py"),
        "def compute(a, b, c):\n    return a + b + c\n",
    )
    .unwrap();
    fs::write(repo.root.join("README.md"), "# updated\n").unwrap();
    let head_sha = repo.commit("change compute signature");

    repo.build();

    let out = repo.run_devmap(&[
        "--json",
        "prgate-bundle",
        "--since",
        &base_sha,
        "--head",
        &head_sha,
        "--changed-file",
        "pkg/lib.py",
        "--changed-file",
        "README.md",
        "--changed-file",
        "pkg/lib.py",
        "--path",
        "pkg/lib.py",
        "--access-provenance",
    ]);
    assert!(
        out.status.success(),
        "prgate-bundle failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let bundle = parse_single_json(&out.stdout);
    assert_eq!(bundle["schema"], "dc.prgate_bundle/v1");
    assert!(
        bundle["generation_id"].as_i64().unwrap_or(0) > 0,
        "expected positive pinned generation_id: {bundle}"
    );
    assert!(bundle["blast"].is_object(), "blast missing: {bundle}");
    assert!(bundle["blast_error"].is_null());
    assert!(
        bundle["diff_check"].is_object(),
        "diff_check missing: {bundle}"
    );
    assert!(bundle["diff_check_error"].is_null());
    assert!(
        bundle["breaking_check"].is_object(),
        "breaking_check missing: {bundle}"
    );
    assert!(bundle["breaking_check_error"].is_null());
    assert!(
        bundle["diagnostics"].is_object(),
        "diagnostics missing: {bundle}"
    );
    assert!(bundle["diagnostics_error"].is_null());
    assert!(
        bundle["shape_check"].is_object(),
        "shape_check missing: {bundle}"
    );
    assert!(bundle["shape_check_error"].is_null());

    // Previews should include pkg/lib.py once and skip README.md.
    let previews = bundle["previews"]
        .as_array()
        .expect("previews must be an array");
    assert_eq!(
        previews.len(),
        1,
        "expected 1 deduped preview: {previews:?}"
    );
    assert_eq!(previews[0]["path"], "pkg/lib.py");
    assert!(
        previews[0]["report"].is_object(),
        "preview report missing: {:?}",
        previews[0]
    );
    assert!(previews[0]["error"].is_null());
    assert_eq!(previews[0]["skipped"], false);

    // Access provenance should run over the blast seeds.
    let access = bundle["access_provenance"]
        .as_object()
        .expect("access_provenance must be an object");
    assert_eq!(access["probed"], true);
    assert_eq!(access["available"], true);
    assert!(
        access["seeds_checked"].as_u64().unwrap_or(0) >= 1,
        "expected at least one blast seed checked in access_provenance: {access:?}"
    );
}

#[test]
fn prgate_bundle_isolates_access_and_preview_timeouts_and_file_size_caps() {
    let repo = ScratchRepo::new("isolation");
    fs::create_dir_all(repo.root.join("pkg")).unwrap();

    fs::write(
        repo.root.join("pkg/lib.py"),
        "def helper(x):\n    return x + 1\n",
    )
    .unwrap();
    let base_sha = repo.commit("base");

    fs::write(
        repo.root.join("pkg/lib.py"),
        "def helper(x):\n    return x + 2\n",
    )
    .unwrap();
    let head_sha = repo.commit("edit helper");

    repo.build();

    // Zero access timeout isolates access degradation without breaking core stages,
    // and an 8-byte preview cap isolates the preview failure to that file only.
    let out = repo.run_devmap(&[
        "--json",
        "prgate-bundle",
        "--since",
        &base_sha,
        "--head",
        &head_sha,
        "--changed-file",
        "pkg/lib.py",
        "--access-provenance",
        "--access-timeout-ms",
        "0",
        "--preview-max-file-bytes",
        "8",
    ]);
    assert!(
        out.status.success(),
        "prgate-bundle with tight caps failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let bundle = parse_single_json(&out.stdout);
    assert_eq!(bundle["schema"], "dc.prgate_bundle/v1");
    assert!(bundle["blast"].is_object());
    assert!(bundle["blast_error"].is_null());
    assert!(bundle["diff_check"].is_object());
    assert!(bundle["breaking_check"].is_object());
    assert!(bundle["diagnostics"].is_object());
    assert!(bundle["shape_check"].is_object());

    // Access provenance must record truncated_walks > 0 and never claim readonly_seeds.
    let access = bundle["access_provenance"]
        .as_object()
        .expect("access_provenance object");
    assert_eq!(access["probed"], true);
    assert_eq!(access["available"], true);
    assert_eq!(access["seeds_checked"], 0);
    assert_eq!(access["readonly_seeds"], 0);
    assert!(
        access["truncated_walks"].as_u64().unwrap_or(0) >= 1,
        "expected truncated_walks >= 1 on timeout: {access:?}"
    );

    // Preview must fail closed on the 8-byte cap without aborting the bundle.
    let previews = bundle["previews"].as_array().expect("previews array");
    assert_eq!(previews.len(), 1);
    assert!(previews[0]["report"].is_null());
    assert_eq!(previews[0]["skipped"], false);
    assert!(
        previews[0]["error"]
            .as_str()
            .is_some_and(|s| s.contains("exceeded") && s.contains("byte limit")),
        "expected byte-limit error: {:?}",
        previews[0]
    );
}
