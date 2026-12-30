//! Safe-only GitHub REST API client with token redaction and rate-limit backoff.
//!
//! Security & safety guardrails:
//! - Only supports:
//!   1. `GET /repos/{owner}/{repo}/pulls` (list open non-draft PRs)
//!   2. `PUT /repos/{owner}/{repo}/pulls/{pull_number}/merge` (squash landing with optimistic `sha`)
//!   3. `PATCH /repos/{owner}/{repo}/git/refs/heads/{base}` (fast-forward landing with `force: false`)
//!   4. `POST /repos/{owner}/{repo}/statuses/{sha}` (single consolidated Commit Status per PR head SHA)
//! - NEVER implements or invokes force-push (`force: true`), PR close, or branch delete endpoints.
//! - Reads tokens exclusively from environment (`SMQ_GITHUB_TOKEN` or `GITHUB_TOKEN`), never CLI flags.
//! - Enforces HTTPS for `api_base` except `http://127.0.0.1` / `http://localhost` for local tests.
//! - Redacts tokens from all error messages.

use crate::redact::redact_text;
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Default GitHub REST API base URL.
pub const DEFAULT_GITHUB_API_BASE: &str = "https://api.github.com";
/// Default Commit Status context published by `smq`.
pub const DEFAULT_STATUS_CONTEXT: &str = "smq/merge-queue";
/// GitHub Commit Status description hard limit (140 characters).
const MAX_STATUS_DESCRIPTION_CHARS: usize = 140;

/// Supported landing merge methods (never force-push).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MergeMethod {
    Squash,
    FastForward,
}

/// Commit status state accepted by GitHub's Commit Statuses API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitStatusState {
    Pending,
    Success,
    Failure,
    Error,
}

impl CommitStatusState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Success => "success",
            Self::Failure => "failure",
            Self::Error => "error",
        }
    }
}

/// A ready pull request polled from GitHub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequest {
    pub number: u64,
    pub title: String,
    pub head_ref: String,
    pub head_sha: String,
    pub base_ref: String,
    pub draft: bool,
    pub labels: Vec<String>,
}

/// Response from landing a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeResult {
    pub merged: bool,
    pub sha: Option<String>,
    pub message: String,
}

/// GitHub REST API client configuration.
#[derive(Debug, Clone)]
pub struct GitHubClient {
    api_base: String,
    token: String,
    max_retries: usize,
    base_backoff: Duration,
    max_retry_wait: Duration,
    agent: ureq::Agent,
}

impl GitHubClient {
    /// Creates a new `GitHubClient` validating the API base URL scheme.
    pub fn new(api_base: impl Into<String>, token: impl Into<String>) -> Result<Self> {
        let api_base = api_base.into().trim_end_matches('/').to_string();
        let token = token.into();
        if token.trim().is_empty() {
            bail!("GitHub token is empty; set SMQ_GITHUB_TOKEN or GITHUB_TOKEN");
        }
        validate_api_base(&api_base)?;

        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(30))
            .timeout_write(Duration::from_secs(15))
            .build();

        Ok(Self {
            api_base,
            token,
            max_retries: 4,
            base_backoff: Duration::from_millis(250),
            max_retry_wait: Duration::from_secs(60),
            agent,
        })
    }

    /// Creates a `GitHubClient` reading the token from `SMQ_GITHUB_TOKEN` or `GITHUB_TOKEN`.
    pub fn from_env(api_base: impl Into<String>) -> Result<Self> {
        let token = std::env::var("SMQ_GITHUB_TOKEN")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("GITHUB_TOKEN")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "missing GitHub token: set SMQ_GITHUB_TOKEN or GITHUB_TOKEN in the environment"
                )
            })?;
        Self::new(api_base, token)
    }

    pub fn with_retry_config(
        mut self,
        max_retries: usize,
        base_backoff: Duration,
        max_retry_wait: Duration,
    ) -> Self {
        self.max_retries = max_retries;
        self.base_backoff = base_backoff;
        self.max_retry_wait = max_retry_wait;
        self
    }

    /// Returns the raw token slice solely for passing to `redact_text` in callers.
    pub fn token_for_redaction(&self) -> &str {
        &self.token
    }

    /// Polls open, non-draft pull requests targeting `base_ref`.
    pub fn list_ready_prs(
        &self,
        repo: &str,
        base_ref: &str,
        required_label: Option<&str>,
    ) -> Result<Vec<PullRequest>> {
        let (owner, name) = split_owner_repo(repo)?;
        let url = format!(
            "{}/repos/{owner}/{name}/pulls?state=open&base={}&per_page=100",
            self.api_base,
            url_encode_component(base_ref)
        );

        let body = self.send_with_retry("GET", &url, None)?;
        let raw_prs: Vec<RawPullRequest> = serde_json::from_str(&body).map_err(|e| {
            anyhow::anyhow!(
                "failed to parse GitHub pulls response: {}",
                self.redact(&e.to_string())
            )
        })?;

        let mut ready = Vec::new();
        for pr in raw_prs {
            if pr.draft {
                continue;
            }
            let labels: Vec<String> = pr.labels.into_iter().map(|l| l.name).collect();
            if let Some(req_label) = required_label {
                if !labels.iter().any(|l| l == req_label) {
                    continue;
                }
            }
            ready.push(PullRequest {
                number: pr.number,
                title: pr.title,
                head_ref: pr.head.ref_name,
                head_sha: pr.head.sha,
                base_ref: pr.base.ref_name,
                draft: pr.draft,
                labels,
            });
        }
        Ok(ready)
    }

    /// Lands a pull request via GitHub squash merge with optimistic `sha` locking.
    pub fn merge_pr_squash(
        &self,
        repo: &str,
        pull_number: u64,
        expected_head_sha: &str,
        commit_title: Option<&str>,
    ) -> Result<MergeResult> {
        let (owner, name) = split_owner_repo(repo)?;
        let url = format!(
            "{}/repos/{owner}/{name}/pulls/{pull_number}/merge",
            self.api_base
        );

        let mut payload = serde_json::json!({
            "sha": expected_head_sha,
            "merge_method": "squash",
        });
        if let Some(title) = commit_title {
            payload["commit_title"] = serde_json::Value::String(title.to_string());
        }

        let body = self.send_with_retry("PUT", &url, Some(&payload))?;
        let parsed: RawMergeResponse = serde_json::from_str(&body).map_err(|e| {
            anyhow::anyhow!(
                "failed to parse GitHub merge response: {}",
                self.redact(&e.to_string())
            )
        })?;

        Ok(MergeResult {
            merged: parsed.merged,
            sha: parsed.sha,
            message: parsed.message.unwrap_or_default(),
        })
    }

    /// Fast-forwards `heads/{base_branch}` to `target_sha` with `force: false` ALWAYS hardcoded.
    pub fn fast_forward_base(
        &self,
        repo: &str,
        base_branch: &str,
        target_sha: &str,
    ) -> Result<MergeResult> {
        let (owner, name) = split_owner_repo(repo)?;
        let url = format!(
            "{}/repos/{owner}/{name}/git/refs/heads/{}",
            self.api_base,
            url_encode_component(base_branch)
        );

        // Guardrail: `force` is unconditionally `false`. Force-pushing is never permitted.
        let payload = serde_json::json!({
            "sha": target_sha,
            "force": false,
        });

        let body = self.send_with_retry("PATCH", &url, Some(&payload))?;
        let val: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
        let new_sha = val
            .get("object")
            .and_then(|o| o.get("sha"))
            .and_then(|s| s.as_str())
            .map(str::to_string)
            .or_else(|| Some(target_sha.to_string()));

        Ok(MergeResult {
            merged: true,
            sha: new_sha,
            message: format!("fast-forwarded {base_branch} to {target_sha}"),
        })
    }

    /// Publishes one consolidated Commit Status for `head_sha`.
    pub fn post_commit_status(
        &self,
        repo: &str,
        head_sha: &str,
        state: CommitStatusState,
        context: &str,
        description: &str,
        target_url: Option<&str>,
    ) -> Result<()> {
        let (owner, name) = split_owner_repo(repo)?;
        let url = format!("{}/repos/{owner}/{name}/statuses/{head_sha}", self.api_base);

        let clean_desc = truncate_chars(&self.redact(description), MAX_STATUS_DESCRIPTION_CHARS);
        let mut payload = serde_json::json!({
            "state": state.as_str(),
            "context": context,
            "description": clean_desc,
        });
        if let Some(turl) = target_url {
            payload["target_url"] = serde_json::Value::String(turl.to_string());
        }

        let _ = self.send_with_retry("POST", &url, Some(&payload))?;
        Ok(())
    }

    fn send_with_retry(
        &self,
        method: &str,
        url: &str,
        json_body: Option<&serde_json::Value>,
    ) -> Result<String> {
        let mut attempt = 0usize;
        loop {
            let req = self
                .agent
                .request(method, url)
                .set("Accept", "application/vnd.github+json")
                .set("Authorization", &format!("Bearer {}", self.token))
                .set("User-Agent", "smq-cli/0.1")
                .set("X-GitHub-Api-Version", "2022-11-28");

            let resp_res = match json_body {
                Some(body) => {
                    let encoded = serde_json::to_string(body)?;
                    req.set("Content-Type", "application/json")
                        .send_string(&encoded)
                }
                None => req.call(),
            };

            match resp_res {
                Ok(resp) => {
                    let text = resp.into_string().map_err(|e| {
                        anyhow::anyhow!(
                            "failed reading GitHub response body: {}",
                            self.redact(&e.to_string())
                        )
                    })?;
                    return Ok(text);
                }
                Err(ureq::Error::Status(status, resp)) => {
                    let retry_after = resp.header("retry-after").map(str::to_string);
                    let remaining = resp.header("x-ratelimit-remaining").map(str::to_string);
                    let reset = resp.header("x-ratelimit-reset").map(str::to_string);
                    let err_body = resp.into_string().unwrap_or_default();

                    let is_rate_limited = status == 429
                        || (status == 403
                            && (remaining.as_deref() == Some("0") || retry_after.is_some()));
                    let is_transient = matches!(status, 500 | 502 | 503 | 504);

                    if (is_rate_limited || is_transient) && attempt < self.max_retries {
                        let wait =
                            self.compute_backoff(attempt, retry_after.as_deref(), reset.as_deref());
                        std::thread::sleep(wait);
                        attempt += 1;
                        continue;
                    }

                    bail!(
                        "GitHub API {method} failed with HTTP {status}: {}",
                        self.redact(&truncate_chars(&err_body, 300))
                    );
                }
                Err(ureq::Error::Transport(err)) => {
                    if attempt < self.max_retries {
                        let wait = self.compute_backoff(attempt, None, None);
                        std::thread::sleep(wait);
                        attempt += 1;
                        continue;
                    }
                    bail!(
                        "GitHub API {method} transport error: {}",
                        self.redact(&err.to_string())
                    );
                }
            }
        }
    }

    fn compute_backoff(
        &self,
        attempt: usize,
        retry_after: Option<&str>,
        rate_limit_reset: Option<&str>,
    ) -> Duration {
        if let Some(secs) = retry_after.and_then(|s| s.trim().parse::<u64>().ok()) {
            return Duration::from_secs(secs).min(self.max_retry_wait);
        }
        if let Some(reset_epoch) = rate_limit_reset.and_then(|s| s.trim().parse::<u64>().ok()) {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            if reset_epoch > now {
                return Duration::from_secs(reset_epoch - now).min(self.max_retry_wait);
            }
            return Duration::from_millis(0);
        }
        let mult = 1u32.checked_shl(attempt.min(10) as u32).unwrap_or(1024);
        self.base_backoff
            .saturating_mul(mult)
            .min(self.max_retry_wait)
    }

    fn redact(&self, s: &str) -> String {
        redact_text(s, &[&self.token])
    }
}

pub fn split_owner_repo(repo: &str) -> Result<(&str, &str)> {
    let mut parts = repo.split('/');
    let owner = parts.next().unwrap_or("");
    let name = parts.next().unwrap_or("");
    if owner.is_empty() || name.is_empty() || parts.next().is_some() {
        bail!("invalid repository '{repo}': expected 'owner/repo'");
    }
    Ok((owner, name))
}

fn validate_api_base(api_base: &str) -> Result<()> {
    if api_base.starts_with("https://")
        || api_base.starts_with("http://127.0.0.1")
        || api_base.starts_with("http://localhost")
    {
        return Ok(());
    }
    bail!(
        "refusing insecure GitHub API base URL '{api_base}': HTTPS is required (except localhost/127.0.0.1 for tests)"
    );
}

fn url_encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

#[derive(Debug, Deserialize)]
struct RawPullRequest {
    number: u64,
    title: String,
    #[serde(default)]
    draft: bool,
    head: RawGitRef,
    base: RawGitRef,
    #[serde(default)]
    labels: Vec<RawLabel>,
}

#[derive(Debug, Deserialize)]
struct RawGitRef {
    #[serde(rename = "ref")]
    ref_name: String,
    sha: String,
}

#[derive(Debug, Deserialize)]
struct RawLabel {
    name: String,
}

#[derive(Debug, Deserialize)]
struct RawMergeResponse {
    #[serde(default)]
    merged: bool,
    sha: Option<String>,
    message: Option<String>,
}
