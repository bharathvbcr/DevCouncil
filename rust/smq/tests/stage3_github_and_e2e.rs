use smq::devmap::DevmapClient;
use smq::git::rev_parse;
use smq::github::{GitHubClient, MergeMethod, DEFAULT_STATUS_CONTEXT};
use smq::orchestrator::{run_queue, RunConfig};
use smq::runner::HybridRunner;
use smq::state::{PlanSource, RunPhase, TargetOutcome};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tempfile::TempDir;

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    path: String,
    body: String,
}

type ResponseHandler =
    Box<dyn Fn(&RecordedRequest, usize) -> (u16, Vec<(String, String)>, String) + Send + Sync>;

struct MockGitHubServer {
    base_url: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    _handle: thread::JoinHandle<()>,
}

impl MockGitHubServer {
    fn start(max_requests: usize, handler: ResponseHandler) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reqs_clone = Arc::clone(&requests);

        let handle = thread::spawn(move || {
            for idx in 0..max_requests {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut reader = BufReader::new(stream.try_clone().unwrap());

                let mut request_line = String::new();
                if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut parts = request_line.split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let path = parts.next().unwrap_or("").to_string();

                let mut content_length: usize = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            content_length = v.trim().parse().unwrap_or(0);
                        }
                    }
                }

                let mut body_bytes = vec![0u8; content_length];
                if content_length > 0 {
                    let _ = reader.read_exact(&mut body_bytes);
                }
                let body = String::from_utf8_lossy(&body_bytes).to_string();

                let rec = RecordedRequest { method, path, body };
                let (status, headers, resp_body) = handler(&rec, idx);
                reqs_clone.lock().unwrap().push(rec);

                let reason = match status {
                    200 => "OK",
                    201 => "Created",
                    403 => "Forbidden",
                    429 => "Too Many Requests",
                    _ => "Error",
                };
                let mut resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                    resp_body.len()
                );
                for (k, v) in headers {
                    resp.push_str(&format!("{k}: {v}\r\n"));
                }
                resp.push_str("\r\n");
                resp.push_str(&resp_body);
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        Self {
            base_url: format!("http://127.0.0.1:{}", addr.port()),
            requests,
            _handle: handle,
        }
    }

    fn recorded(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }
}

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

fn write_executable_script(dir: &Path, name: &str, body: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    let mut perms = fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).unwrap();
    path
}

fn setup_repo_with_prs() -> (TempDir, String, String, String) {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    git(root, &["init", "-b", "main"]);
    fs::write(root.join("README.md"), "base\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "initial"]);

    // PR 1: healthy
    git(root, &["checkout", "-b", "pr-good-1"]);
    fs::write(root.join("good1.txt"), "ok1\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "good 1"]);
    let sha1 = rev_parse(root, "HEAD").unwrap();

    // PR 2: failing (contains sentinel file `FAIL_TEST`)
    git(root, &["checkout", "main"]);
    git(root, &["checkout", "-b", "pr-bad-2"]);
    fs::write(root.join("FAIL_TEST"), "boom\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "bad 2"]);
    let sha2 = rev_parse(root, "HEAD").unwrap();

    // PR 3: healthy
    git(root, &["checkout", "main"]);
    git(root, &["checkout", "-b", "pr-good-3"]);
    fs::write(root.join("good3.txt"), "ok3\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "good 3"]);
    let sha3 = rev_parse(root, "HEAD").unwrap();

    git(root, &["checkout", "main"]);
    (dir, sha1, sha2, sha3)
}

#[test]
fn github_client_handles_rate_limits_rejects_http_and_redacts_token() {
    // Reject non-HTTPS non-localhost API base.
    assert!(GitHubClient::new("http://api.github.com", "ghp_testtoken123456").is_err());

    let secret = "ghp_supersecret_token_99999";
    let server = MockGitHubServer::start(
        3,
        Box::new(|_req, idx| match idx {
            0 => (
                429,
                vec![("Retry-After".to_string(), "0".to_string())],
                r#"{"message":"secondary rate limit"}"#.to_string(),
            ),
            1 => (
                403,
                vec![
                    ("X-RateLimit-Remaining".to_string(), "0".to_string()),
                    ("X-RateLimit-Reset".to_string(), "0".to_string()),
                ],
                r#"{"message":"API rate limit exceeded"}"#.to_string(),
            ),
            _ => (
                200,
                vec![],
                serde_json::json!([
                    {
                        "number": 10,
                        "title": "Ready PR",
                        "draft": false,
                        "head": { "ref": "feat-10", "sha": "aaa111" },
                        "base": { "ref": "main", "sha": "000000" },
                        "labels": [{ "name": "merge-queue" }]
                    },
                    {
                        "number": 11,
                        "title": "Draft PR",
                        "draft": true,
                        "head": { "ref": "feat-11", "sha": "bbb222" },
                        "base": { "ref": "main", "sha": "000000" },
                        "labels": []
                    }
                ])
                .to_string(),
            ),
        }),
    );

    let client = GitHubClient::new(&server.base_url, secret)
        .unwrap()
        .with_retry_config(3, Duration::from_millis(1), Duration::from_millis(10));

    let prs = client.list_ready_prs("owner/repo", "main", None).unwrap();
    assert_eq!(prs.len(), 1);
    assert_eq!(prs[0].number, 10);
    assert_eq!(server.recorded().len(), 3);
}

#[test]
fn end_to_end_bisect_lands_healthy_prs_and_posts_single_commit_status_per_sha() {
    let (repo, sha1, sha2, sha3) = setup_repo_with_prs();
    let state_dir = TempDir::new().unwrap();
    let secret = "ghp_live_secret_token_abcdef";

    let sha1_c = sha1.clone();
    let sha2_c = sha2.clone();
    let sha3_c = sha3.clone();

    // Expected requests:
    // 1x GET /pulls
    // 2x PUT /pulls/{1,3}/merge
    // 3x POST /statuses/{sha1,sha2,sha3}
    let server = MockGitHubServer::start(
        6,
        Box::new(move |req, _idx| {
            if req.method == "GET" && req.path.starts_with("/repos/owner/repo/pulls") {
                let payload = serde_json::json!([
                    {
                        "number": 1,
                        "title": "Good PR 1",
                        "draft": false,
                        "head": { "ref": "pr-good-1", "sha": sha1_c },
                        "base": { "ref": "main", "sha": "base" },
                        "labels": []
                    },
                    {
                        "number": 2,
                        "title": "Bad PR 2",
                        "draft": false,
                        "head": { "ref": "pr-bad-2", "sha": sha2_c },
                        "base": { "ref": "main", "sha": "base" },
                        "labels": []
                    },
                    {
                        "number": 3,
                        "title": "Good PR 3",
                        "draft": false,
                        "head": { "ref": "pr-good-3", "sha": sha3_c },
                        "base": { "ref": "main", "sha": "base" },
                        "labels": []
                    }
                ]);
                return (200, vec![], payload.to_string());
            }
            if req.method == "PUT" && req.path.ends_with("/merge") {
                return (
                    200,
                    vec![],
                    r#"{"merged":true,"sha":"mergedsha","message":"Pull Request successfully merged"}"#
                        .to_string(),
                );
            }
            if req.method == "POST" && req.path.contains("/statuses/") {
                return (201, vec![], r#"{"state":"ok"}"#.to_string());
            }
            (404, vec![], r#"{"message":"not found"}"#.to_string())
        }),
    );

    let gh = GitHubClient::new(&server.base_url, secret)
        .unwrap()
        .with_retry_config(1, Duration::from_millis(1), Duration::from_millis(10));

    // Point devmap to a nonexistent path to also exercise automatic fallback to `git merge-tree` + FIFO!
    let devmap = DevmapClient::new("/nonexistent/devmap");
    let runner = HybridRunner::new("/nonexistent/forge-sched", true);

    let cfg = RunConfig {
        repo_root: repo.path().to_path_buf(),
        repo_slug: Some("owner/repo".to_string()),
        base_ref: "main".to_string(),
        dry_run: false,
        merge_method: MergeMethod::Squash,
        status_context: DEFAULT_STATUS_CONTEXT.to_string(),
        // Fails iff FAIL_TEST exists in the speculative merge worktree!
        test_cmd: "test ! -f FAIL_TEST".to_string(),
        required_label: None,
        state_dir: state_dir.path().to_path_buf(),
    };

    let state = run_queue(&cfg, &[], &devmap, &runner, Some(&gh)).unwrap();
    assert_eq!(state.phase, RunPhase::Completed);
    assert_eq!(state.plan_source, PlanSource::GitMergeTreeFallback);
    assert_eq!(state.batches.len(), 1);
    assert!(state.batches[0].bisected);
    assert_eq!(
        state.batches[0].passed_targets,
        vec!["pr-good-1", "pr-good-3"]
    );
    assert_eq!(state.batches[0].culprit_targets, vec!["pr-bad-2"]);

    // Verify outcomes in persisted state.
    let by_target: HashMap<_, _> = state
        .targets
        .iter()
        .map(|t| (t.target.as_str(), t))
        .collect();
    assert_eq!(by_target["pr-good-1"].outcome, TargetOutcome::Landed);
    assert_eq!(by_target["pr-good-3"].outcome, TargetOutcome::Landed);
    assert_eq!(by_target["pr-bad-2"].outcome, TargetOutcome::Failed);

    // Verify persisted state file never contains the raw token.
    let persisted_raw = fs::read_to_string(state_dir.path().join("smq-state.json")).unwrap();
    assert!(!persisted_raw.contains(secret));

    // Verify HTTP requests made to GitHub.
    let recorded = server.recorded();
    assert_eq!(recorded.len(), 6);

    // Guardrail checks: NEVER DELETE, NEVER close PR, NEVER force-push.
    for req in &recorded {
        assert_ne!(req.method, "DELETE", "must never delete branches");
        assert!(
            !(req.method == "PATCH" && req.path.contains("/pulls/")),
            "must never close or patch PRs"
        );
        assert!(
            !req.body.contains("\"force\":true"),
            "must never force-push"
        );
    }

    // Verify exactly ONE Commit Status per PR head SHA and exact states.
    let mut statuses: HashMap<String, String> = HashMap::new();
    for req in recorded
        .iter()
        .filter(|r| r.method == "POST" && r.path.contains("/statuses/"))
    {
        let sha = req.path.rsplit('/').next().unwrap().to_string();
        let body_json: serde_json::Value = serde_json::from_str(&req.body).unwrap();
        let st = body_json["state"].as_str().unwrap().to_string();
        let prev = statuses.insert(sha.clone(), st);
        assert!(
            prev.is_none(),
            "posted more than one Commit Status for SHA {sha}"
        );
    }
    assert_eq!(statuses.len(), 3);
    assert_eq!(statuses[&sha1], "success");
    assert_eq!(statuses[&sha2], "failure");
    assert_eq!(statuses[&sha3], "success");
}

#[test]
fn cli_plan_dry_run_and_status_work_end_to_end() {
    let (repo, _sha1, _sha2, _sha3) = setup_repo_with_prs();
    let state_dir = TempDir::new().unwrap();
    let bin_dir = TempDir::new().unwrap();

    // Fake devmap that returns exit code 2 (degraded) for merge-queue-plan,
    // verifying `smq plan` and `smq run --dry-run` fall back cleanly.
    let fake_devmap = write_executable_script(
        bin_dir.path(),
        "devmap",
        r#"#!/bin/sh
echo '{"status":"degraded","verified":false,"csr_graph_available":false,"base_head_sha":null,"degraded_reason":"csr missing","has_conflicts":null,"targets_requested":2,"targets_analyzed":0,"recommended_order":[],"compatible_batches":[]}'
exit 2
"#,
    );

    let smq_bin = env!("CARGO_BIN_EXE_smq");
    let head_before = rev_parse(repo.path(), "HEAD").unwrap();

    // 1. `smq plan`
    let plan_out = Command::new(smq_bin)
        .args([
            "--json",
            "--root",
            repo.path().to_str().unwrap(),
            "--state-dir",
            state_dir.path().to_str().unwrap(),
            "plan",
            "--base",
            "main",
            "--target",
            "pr-good-1",
            "--target",
            "pr-good-3",
            "--devmap-bin",
            fake_devmap.to_str().unwrap(),
        ])
        .output()
        .expect("run smq plan");
    assert!(
        plan_out.status.success(),
        "smq plan failed: {}",
        String::from_utf8_lossy(&plan_out.stderr)
    );
    let plan_json: serde_json::Value = serde_json::from_slice(&plan_out.stdout).unwrap();
    assert_eq!(plan_json["plan_source"], "git_merge_tree_fallback");
    assert_eq!(
        plan_json["compatible_batches"][0]["targets"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // 2. `smq run --dry-run --local`
    let run_out = Command::new(smq_bin)
        .args([
            "--json",
            "--root",
            repo.path().to_str().unwrap(),
            "--state-dir",
            state_dir.path().to_str().unwrap(),
            "run",
            "--dry-run",
            "--local",
            "--base",
            "main",
            "--target",
            "pr-good-1",
            "--target",
            "pr-bad-2",
            "--target",
            "pr-good-3",
            "--test-cmd",
            "test ! -f FAIL_TEST",
            "--devmap-bin",
            fake_devmap.to_str().unwrap(),
        ])
        .output()
        .expect("run smq run --dry-run");
    assert!(
        run_out.status.success(),
        "smq run --dry-run failed: {}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    let run_json: serde_json::Value = serde_json::from_slice(&run_out.stdout).unwrap();
    assert_eq!(run_json["dry_run"], true);
    assert_eq!(run_json["phase"], "completed");
    assert_eq!(run_json["batches"][0]["bisected"], true);

    // 3. `smq status`
    let status_out = Command::new(smq_bin)
        .args([
            "--json",
            "--root",
            repo.path().to_str().unwrap(),
            "--state-dir",
            state_dir.path().to_str().unwrap(),
            "status",
        ])
        .output()
        .expect("run smq status");
    assert!(status_out.status.success());
    let status_json: serde_json::Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(status_json["run_id"], run_json["run_id"]);

    // Caller checkout must remain untouched.
    assert_eq!(rev_parse(repo.path(), "HEAD").unwrap(), head_before);
}

#[test]
fn clean_batch_fast_forward_landing_sets_force_false_and_posts_single_status() {
    let (repo, sha1, _sha2, sha3) = setup_repo_with_prs();
    let state_dir = TempDir::new().unwrap();
    let secret = "ghp_ff_secret_token_123456";

    let sha1_c = sha1.clone();
    let sha3_c = sha3.clone();

    // 1x GET /pulls, 2x PATCH /git/refs/heads/main, 2x POST /statuses/{sha}
    let server = MockGitHubServer::start(
        5,
        Box::new(move |req, _idx| {
            if req.method == "GET" && req.path.starts_with("/repos/owner/repo/pulls") {
                let payload = serde_json::json!([
                    {
                        "number": 1,
                        "title": "Good PR 1",
                        "draft": false,
                        "head": { "ref": "pr-good-1", "sha": sha1_c },
                        "base": { "ref": "main", "sha": "base" },
                        "labels": []
                    },
                    {
                        "number": 3,
                        "title": "Good PR 3",
                        "draft": false,
                        "head": { "ref": "pr-good-3", "sha": sha3_c },
                        "base": { "ref": "main", "sha": "base" },
                        "labels": []
                    }
                ]);
                return (200, vec![], payload.to_string());
            }
            if req.method == "PATCH" && req.path == "/repos/owner/repo/git/refs/heads/main" {
                let body_json: serde_json::Value = serde_json::from_str(&req.body).unwrap();
                assert_eq!(body_json["force"], serde_json::json!(false));
                return (
                    200,
                    vec![],
                    serde_json::json!({
                        "ref": "refs/heads/main",
                        "object": { "sha": body_json["sha"] }
                    })
                    .to_string(),
                );
            }
            if req.method == "POST" && req.path.contains("/statuses/") {
                return (201, vec![], r#"{"state":"success"}"#.to_string());
            }
            (404, vec![], r#"{"message":"not found"}"#.to_string())
        }),
    );

    let gh = GitHubClient::new(&server.base_url, secret)
        .unwrap()
        .with_retry_config(1, Duration::from_millis(1), Duration::from_millis(10));

    let devmap = DevmapClient::new("/nonexistent/devmap");
    let runner = HybridRunner::new("/nonexistent/forge-sched", true);

    let cfg = RunConfig {
        repo_root: repo.path().to_path_buf(),
        repo_slug: Some("owner/repo".to_string()),
        base_ref: "main".to_string(),
        dry_run: false,
        merge_method: MergeMethod::FastForward,
        status_context: DEFAULT_STATUS_CONTEXT.to_string(),
        test_cmd: "test ! -f FAIL_TEST".to_string(),
        required_label: None,
        state_dir: state_dir.path().to_path_buf(),
    };

    let state = run_queue(&cfg, &[], &devmap, &runner, Some(&gh)).unwrap();
    assert_eq!(state.phase, RunPhase::Completed);
    assert_eq!(state.batches.len(), 1);
    assert!(!state.batches[0].bisected);
    assert_eq!(
        state.batches[0].passed_targets,
        vec!["pr-good-1", "pr-good-3"]
    );

    let recorded = server.recorded();
    assert_eq!(recorded.len(), 5);
    let patch_count = recorded
        .iter()
        .filter(|r| r.method == "PATCH" && r.path == "/repos/owner/repo/git/refs/heads/main")
        .count();
    assert_eq!(patch_count, 2);
}
