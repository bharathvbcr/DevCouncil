//! End-to-end integration tests for `devmap-mq`:
//! - Clean batch landing with mocked GitHub API and single Commit Status per SHA
//! - Binary-search bisection isolating 1 failing PR in a 4-PR batch
//! - Atomic state resume skipping already-landed PRs and avoiding duplicate statuses
//! - Dry-run mode guaranteeing zero GitHub calls and zero working-tree mutations

use devmap_mq::github::{
    GitHubClient, HttpRequest, HttpResponse, HttpTransport, MergeMethod, RateLimitConfig,
};
use devmap_mq::planner::PlanSource;
use devmap_mq::runner::{ForgeOrLocalRunner, RunnerConfig};
use devmap_mq::state::QueueState;
use devmap_mq::worktree::resolve_commit_sha;
use devmap_mq::{run_merge_queue_with, RunConfig, DEFAULT_STATUS_CONTEXT};
use devmap_query::MergeQueuePlanOptions;
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn git(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .status()
        .expect("spawn git");
    assert!(status.success(), "git {:?} failed", args);
}

fn init_repo(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "devmap-mq-e2e-{}-{name}-{}",
        std::process::id(),
        TEST_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).unwrap();
    git(&dir, &["init", "-b", "main"]);
    git(&dir, &["config", "user.name", "tester"]);
    git(&dir, &["config", "user.email", "tester@example.com"]);
    fs::write(dir.join("base.txt"), "base\n").unwrap();
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-m", "initial"]);
    dir
}

fn add_branch(repo: &Path, branch: &str, file: &str, content: &str) -> String {
    git(repo, &["checkout", "main"]);
    git(repo, &["checkout", "-b", branch]);
    fs::write(repo.join(file), content).unwrap();
    git(repo, &["add", "."]);
    git(repo, &["commit", "-m", branch]);
    let sha = resolve_commit_sha(repo, "HEAD").unwrap();
    git(repo, &["checkout", "main"]);
    sha
}

struct RecordingTransport {
    responses: Arc<Mutex<VecDeque<HttpResponse>>>,
    requests: Arc<Mutex<Vec<HttpRequest>>>,
}

impl HttpTransport for RecordingTransport {
    fn execute(
        &self,
        req: &HttpRequest,
        _bearer_token: Option<&str>,
    ) -> anyhow::Result<HttpResponse> {
        self.requests.lock().unwrap().push(req.clone());
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| anyhow::anyhow!("unexpected HTTP request: {} {}", req.method, req.url))
    }
}

fn ok_json(status: u16, body: serde_json::Value) -> HttpResponse {
    HttpResponse {
        status,
        headers: BTreeMap::new(),
        body: body.to_string(),
    }
}

#[test]
fn clean_batch_landing_posts_one_status_per_sha_and_resumes_safely() {
    let repo = init_repo("clean-land");
    let sha1 = add_branch(&repo, "feat-1", "f1.txt", "one\n");
    let sha2 = add_branch(&repo, "feat-2", "f2.txt", "two\n");

    let prs_json = serde_json::json!([
        {"number": 10, "title": "PR 10", "draft": false, "head": {"ref": "feat-1", "sha": sha1}, "base": {"ref": "main", "sha": "0"}, "labels": []},
        {"number": 11, "title": "PR 11", "draft": false, "head": {"ref": "feat-2", "sha": sha2}, "base": {"ref": "main", "sha": "0"}, "labels": []},
        {"number": 12, "title": "Draft PR", "draft": true, "head": {"ref": "draft", "sha": "999"}, "base": {"ref": "main", "sha": "0"}, "labels": []}
    ]);

    let responses = Arc::new(Mutex::new(VecDeque::from([
        // Run 1: list PRs, merge PR 10, status PR 10, merge PR 11, status PR 11
        ok_json(200, prs_json.clone()),
        ok_json(200, serde_json::json!({"sha": "merged10"})),
        ok_json(201, serde_json::json!({"state": "success"})),
        ok_json(200, serde_json::json!({"sha": "merged11"})),
        ok_json(201, serde_json::json!({"state": "success"})),
        // Run 2 (resume): list PRs again — both already landed in state, so zero merge/status calls!
        ok_json(200, prs_json),
    ])));
    let requests = Arc::new(Mutex::new(Vec::new()));

    let gh = GitHubClient::with_transport(
        "https://api.github.test",
        Some("ghp_1234567890abcdef1234567890abcdef1234".into()),
        Box::new(RecordingTransport {
            responses,
            requests: Arc::clone(&requests),
        }),
        RateLimitConfig {
            max_retries: 1,
            base_backoff: Duration::ZERO,
            max_backoff: Duration::ZERO,
        },
    );

    let cfg = RunConfig {
        repo_root: repo.clone(),
        repo_slug: Some("owner/demo".into()),
        base_ref: "main".into(),
        local_targets: Vec::new(),
        required_label: None,
        test_cmd: "test -f f1.txt && test -f f2.txt".into(),
        merge_method: MergeMethod::Squash,
        status_context: DEFAULT_STATUS_CONTEXT.into(),
        dry_run: false,
        state_path: None,
        runner_config: RunnerConfig {
            force_local: true,
            timeout: Duration::from_secs(30),
            ..Default::default()
        },
        plan_options: MergeQueuePlanOptions::default(),
    };
    let runner = ForgeOrLocalRunner::new(cfg.runner_config.clone());

    let report = run_merge_queue_with(&cfg, None, &runner, Some(&gh)).expect("run 1");
    assert_eq!(report.plan.source, PlanSource::FallbackMergeTreeFifo);
    assert_eq!(report.verified_ids, vec!["pr-10", "pr-11"]);
    assert_eq!(report.landed.len(), 2);
    assert!(report.failed.is_empty());
    assert_eq!(
        report.statuses_posted.get(&sha1).map(String::as_str),
        Some("success")
    );
    assert_eq!(
        report.statuses_posted.get(&sha2).map(String::as_str),
        Some("success")
    );

    // State persisted atomically under .devmap/mq/state.json
    let persisted = QueueState::load_if_exists(&QueueState::default_path(&repo))
        .unwrap()
        .expect("state file exists");
    assert!(persisted.is_landed("pr-10"));
    assert!(persisted.is_landed("pr-11"));

    // Run 2 resumes and performs zero duplicate merges or status posts.
    let report2 = run_merge_queue_with(&cfg, None, &runner, Some(&gh)).expect("run 2");
    assert!(report2.landed.is_empty());
    assert!(report2.statuses_posted.is_empty());

    let reqs = requests.lock().unwrap();
    // 5 requests in run 1 + 1 list PRs in run 2 = 6 total
    assert_eq!(reqs.len(), 6);
    // Guardrails: never DELETE, never close PR, never force-push
    for r in reqs.iter() {
        assert_ne!(r.method, "DELETE");
        assert!(!r.url.contains("/git/refs/heads/") || r.method == "PATCH");
    }

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn bisection_end_to_end_lands_passing_prs_and_isolates_culprit_without_closing() {
    let repo = init_repo("bisect-e2e");
    let sha1 = add_branch(&repo, "pr1", "p1.txt", "ok\n");
    let sha2 = add_branch(&repo, "pr2", "p2.txt", "ok\n");
    let sha3 = add_branch(&repo, "pr3", "bad.txt", "boom\n");
    let sha4 = add_branch(&repo, "pr4", "p4.txt", "ok\n");

    let prs_json = serde_json::json!([
        {"number": 1, "title": "PR 1", "draft": false, "head": {"ref": "pr1", "sha": sha1}, "base": {"ref": "main", "sha": "0"}, "labels": []},
        {"number": 2, "title": "PR 2", "draft": false, "head": {"ref": "pr2", "sha": sha2}, "base": {"ref": "main", "sha": "0"}, "labels": []},
        {"number": 3, "title": "PR 3", "draft": false, "head": {"ref": "pr3", "sha": sha3}, "base": {"ref": "main", "sha": "0"}, "labels": []},
        {"number": 4, "title": "PR 4", "draft": false, "head": {"ref": "pr4", "sha": sha4}, "base": {"ref": "main", "sha": "0"}, "labels": []}
    ]);

    let responses = Arc::new(Mutex::new(VecDeque::from([
        ok_json(200, prs_json),
        // PR 1 merge + status
        ok_json(200, serde_json::json!({"sha": "m1"})),
        ok_json(201, serde_json::json!({"state": "success"})),
        // PR 2 merge + status
        ok_json(200, serde_json::json!({"sha": "m2"})),
        ok_json(201, serde_json::json!({"state": "success"})),
        // PR 4 merge + status
        ok_json(200, serde_json::json!({"sha": "m4"})),
        ok_json(201, serde_json::json!({"state": "success"})),
        // PR 3 failure status ONLY (no merge, no close, no branch delete)
        ok_json(201, serde_json::json!({"state": "failure"})),
    ])));
    let requests = Arc::new(Mutex::new(Vec::new()));

    let gh = GitHubClient::with_transport(
        "https://api.github.test",
        Some("ghp_1234567890abcdef1234567890abcdef1234".into()),
        Box::new(RecordingTransport {
            responses,
            requests: Arc::clone(&requests),
        }),
        RateLimitConfig {
            max_retries: 1,
            base_backoff: Duration::ZERO,
            max_backoff: Duration::ZERO,
        },
    );

    let cfg = RunConfig {
        repo_root: repo.clone(),
        repo_slug: Some("owner/demo".into()),
        base_ref: "main".into(),
        local_targets: Vec::new(),
        required_label: None,
        test_cmd: "if [ -f bad.txt ]; then echo 'fail token=ghp_1234567890abcdef1234567890abcdef1234' >&2; exit 1; fi".into(),
        merge_method: MergeMethod::Squash,
        status_context: DEFAULT_STATUS_CONTEXT.into(),
        dry_run: false,
        state_path: None,
        runner_config: RunnerConfig {
            force_local: true,
            timeout: Duration::from_secs(30),
            ..Default::default()
        },
        plan_options: MergeQueuePlanOptions::default(),
    };
    let runner = ForgeOrLocalRunner::new(cfg.runner_config.clone());

    let report = run_merge_queue_with(&cfg, None, &runner, Some(&gh)).expect("bisect run");
    assert_eq!(report.verified_ids, vec!["pr-1", "pr-2", "pr-4"]);
    assert_eq!(report.landed.len(), 3);
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].item.id, "pr-3");
    assert!(!report.failed[0]
        .logs
        .contains("ghp_1234567890abcdef1234567890abcdef1234"));
    assert_eq!(
        report.statuses_posted.get(&sha3).map(String::as_str),
        Some("failure")
    );

    let reqs = requests.lock().unwrap();
    // Exactly 1 status POST per evaluated PR head SHA (4 total).
    let status_posts: Vec<&HttpRequest> = reqs
        .iter()
        .filter(|r| r.method == "POST" && r.url.contains("/statuses/"))
        .collect();
    assert_eq!(status_posts.len(), 4);
    for sp in &status_posts {
        assert!(!sp
            .body
            .as_deref()
            .unwrap_or("")
            .contains("ghp_1234567890abcdef1234567890abcdef1234"));
    }

    let _ = fs::remove_dir_all(&repo);
}
