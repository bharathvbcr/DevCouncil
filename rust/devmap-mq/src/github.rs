//! GitHub REST API client for PR intake, squash/fast-forward landing, and
//! single consolidated Commit Status reporting.
//!
//! # Security properties
//! - Tokens are read from `GITHUB_TOKEN` or `GH_TOKEN` (never hardcoded).
//! - Production HTTP requests use `curl --config -` via `dc_proc::run_bounded_with_stdin`,
//!   passing the `Authorization: Bearer ...` header on stdin so the token never
//!   appears in process argv (`/proc/<pid>/cmdline`).
//! - All error and diagnostic messages pass through `dc-redact` (plus explicit
//!   token scrubbing).
//! - Guardrails: this client NEVER exposes force-push (`force: true`), PR close,
//!   or branch delete endpoints.

use crate::redact::redact_with_token;
use anyhow::{anyhow, bail, Context, Result};
use dc_proc::{run_bounded_with_stdin, Bounds};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::process::Command;
use std::thread;
use std::time::Duration;

const DEFAULT_API_BASE: &str = "https://api.github.com";
const HTTP_BOUNDS: Bounds = Bounds {
    deadline: Duration::from_secs(30),
    stdout_cap: 4 * 1024 * 1024,
    stderr_cap: 512 * 1024,
};

/// Merge strategy for landing verified pull requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MergeMethod {
    Squash,
    FastForward,
}

/// GitHub Commit Status state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitStatusState {
    Success,
    Failure,
    Error,
    Pending,
}

impl CommitStatusState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failure => "failure",
            Self::Error => "error",
            Self::Pending => "pending",
        }
    }
}

/// Minimal representation of a ready GitHub pull request returned by intake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestInfo {
    pub number: u64,
    pub title: String,
    pub draft: bool,
    pub head_ref: String,
    pub head_sha: String,
    pub base_ref: String,
    pub labels: Vec<String>,
}

/// Result of landing a single PR through the GitHub REST API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandResult {
    pub pr_number: u64,
    pub method: MergeMethod,
    pub merged_sha: String,
}

/// Low-level HTTP request passed to [`HttpTransport`].
#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: Option<String>,
}

/// Low-level HTTP response returned by [`HttpTransport`].
#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

/// Injectable HTTP transport so tests can verify exact requests, rate-limit
/// retries, and guardrail invariants without hitting the public internet.
pub trait HttpTransport: Send + Sync {
    fn execute(&self, req: &HttpRequest, bearer_token: Option<&str>) -> Result<HttpResponse>;
}

/// Production HTTP transport backed by `curl --config -` over `dc-proc`.
///
/// The bearer token is written exclusively to stdin (never argv), and response
/// headers are parsed from stdout alongside the HTTP status code.
#[derive(Debug, Default, Clone)]
pub struct CurlTransport {
    pub curl_bin: String,
}

impl CurlTransport {
    pub fn new() -> Self {
        Self {
            curl_bin: "curl".to_string(),
        }
    }
}

impl HttpTransport for CurlTransport {
    fn execute(&self, req: &HttpRequest, bearer_token: Option<&str>) -> Result<HttpResponse> {
        let mut config = String::new();
        config.push_str(&format!(
            "request = \"{}\"\n",
            escape_curl_value(&req.method)
        ));
        config.push_str(&format!("url = \"{}\"\n", escape_curl_value(&req.url)));
        config.push_str("silent\nshow-error\ninclude\n");
        for (k, v) in &req.headers {
            config.push_str(&format!(
                "header = \"{}: {}\"\n",
                escape_curl_value(k),
                escape_curl_value(v)
            ));
        }
        if let Some(token) = bearer_token {
            if !token.is_empty() {
                config.push_str(&format!(
                    "header = \"Authorization: Bearer {}\"\n",
                    escape_curl_value(token)
                ));
            }
        }
        if let Some(body) = &req.body {
            config.push_str(&format!("data-raw = \"{}\"\n", escape_curl_value(body)));
        }

        let mut cmd = Command::new(&self.curl_bin);
        cmd.args(["--config", "-"]);
        let out =
            run_bounded_with_stdin(&mut cmd, config.as_bytes(), HTTP_BOUNDS).map_err(|err| {
                anyhow!(
                    "GitHub HTTP request failed: {}",
                    redact_with_token(&err.to_string(), bearer_token)
                )
            })?;

        if !out.status.success() {
            bail!(
                "curl failed for {} {}: {}",
                req.method,
                req.url,
                redact_with_token(&out.stderr_trimmed(), bearer_token)
            );
        }

        parse_curl_http_response(&out.stdout_lossy())
            .map_err(|e| anyhow!("{}", redact_with_token(&e.to_string(), bearer_token)))
    }
}

fn escape_curl_value(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

/// Parse `curl -i` output (potentially containing a 100 Continue header block)
/// into status code, lowercase header map, and body.
fn parse_curl_http_response(raw: &str) -> Result<HttpResponse> {
    let mut rest = raw;
    loop {
        let sep_len;
        let split_pos = if let Some(pos) = rest.find("\r\n\r\n") {
            sep_len = 4;
            pos
        } else if let Some(pos) = rest.find("\n\n") {
            sep_len = 2;
            pos
        } else {
            bail!("malformed HTTP response: missing header terminator");
        };

        let header_block = &rest[..split_pos];
        let body_part = &rest[split_pos + sep_len..];

        let mut lines = header_block.lines();
        let status_line = lines
            .next()
            .ok_or_else(|| anyhow!("malformed HTTP response: empty status line"))?;
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .ok_or_else(|| anyhow!("malformed HTTP status line: {status_line}"))?
            .parse()
            .with_context(|| format!("invalid HTTP status code in '{status_line}'"))?;

        if status == 100 {
            rest = body_part;
            continue;
        }

        let mut headers = BTreeMap::new();
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
            }
        }

        return Ok(HttpResponse {
            status,
            headers,
            body: body_part.to_string(),
        });
    }
}

/// Rate-limit retry configuration for [`GitHubClient`].
#[derive(Debug, Clone)]
pub struct RateLimitConfig {
    pub max_retries: usize,
    pub base_backoff: Duration,
    pub max_backoff: Duration,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            max_retries: 3,
            base_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(30),
        }
    }
}

/// GitHub REST API client with bounded rate-limit backoff and strict safety guardrails.
pub struct GitHubClient {
    api_base: String,
    token: Option<String>,
    transport: Box<dyn HttpTransport>,
    rate_limit: RateLimitConfig,
}

impl GitHubClient {
    /// Construct a client reading the token from `GITHUB_TOKEN` or `GH_TOKEN`.
    pub fn from_env() -> Self {
        let token = std::env::var("GITHUB_TOKEN")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                std::env::var("GH_TOKEN")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            });
        Self {
            api_base: DEFAULT_API_BASE.to_string(),
            token,
            transport: Box::new(CurlTransport::new()),
            rate_limit: RateLimitConfig::default(),
        }
    }

    /// Construct a client with a custom transport, API base URL, token, and rate-limit config.
    pub fn with_transport(
        api_base: impl Into<String>,
        token: Option<String>,
        transport: Box<dyn HttpTransport>,
        rate_limit: RateLimitConfig,
    ) -> Self {
        Self {
            api_base: api_base.into().trim_end_matches('/').to_string(),
            token,
            transport,
            rate_limit,
        }
    }

    /// Poll open, non-draft pull requests targeting `base_branch` in FIFO creation order.
    pub fn list_ready_prs(
        &self,
        owner: &str,
        repo: &str,
        base_branch: &str,
        required_label: Option<&str>,
    ) -> Result<Vec<PullRequestInfo>> {
        let url = format!(
            "{}/repos/{owner}/{repo}/pulls?state=open&base={base_branch}&sort=created&direction=asc&per_page=100",
            self.api_base
        );
        let resp = self.send_with_backoff("GET", &url, None)?;
        if !(200..300).contains(&resp.status) {
            bail!(
                "GitHub list_ready_prs returned HTTP {}: {}",
                resp.status,
                redact_with_token(&resp.body, self.token.as_deref())
            );
        }

        #[derive(Deserialize)]
        struct RawRef {
            #[serde(rename = "ref")]
            ref_name: String,
            sha: String,
        }
        #[derive(Deserialize)]
        struct RawLabel {
            name: String,
        }
        #[derive(Deserialize)]
        struct RawPr {
            number: u64,
            title: String,
            #[serde(default)]
            draft: bool,
            head: RawRef,
            base: RawRef,
            #[serde(default)]
            labels: Vec<RawLabel>,
        }

        let raw_prs: Vec<RawPr> = serde_json::from_str(&resp.body)
            .context("failed to parse GitHub pulls response JSON")?;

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
            ready.push(PullRequestInfo {
                number: pr.number,
                title: pr.title,
                draft: pr.draft,
                head_ref: pr.head.ref_name,
                head_sha: pr.head.sha,
                base_ref: pr.base.ref_name,
                labels,
            });
        }
        Ok(ready)
    }

    /// Land a verified PR using either squash merge or non-force fast-forward ref update.
    ///
    /// Never force-pushes, never closes PRs, and never deletes branches.
    pub fn land_pr(
        &self,
        owner: &str,
        repo: &str,
        base_branch: &str,
        pr_number: u64,
        head_sha: &str,
        method: MergeMethod,
    ) -> Result<LandResult> {
        match method {
            MergeMethod::Squash => {
                let url = format!(
                    "{}/repos/{owner}/{repo}/pulls/{pr_number}/merge",
                    self.api_base
                );
                let payload = serde_json::json!({
                    "merge_method": "squash",
                    "sha": head_sha,
                })
                .to_string();
                let resp = self.send_with_backoff("PUT", &url, Some(payload))?;
                if !(200..300).contains(&resp.status) {
                    bail!(
                        "GitHub squash merge for PR #{pr_number} returned HTTP {}: {}",
                        resp.status,
                        redact_with_token(&resp.body, self.token.as_deref())
                    );
                }
                let parsed: serde_json::Value =
                    serde_json::from_str(&resp.body).unwrap_or(serde_json::Value::Null);
                let merged_sha = parsed
                    .get("sha")
                    .and_then(|v| v.as_str())
                    .unwrap_or(head_sha)
                    .to_string();
                Ok(LandResult {
                    pr_number,
                    method,
                    merged_sha,
                })
            }
            MergeMethod::FastForward => {
                let url = format!(
                    "{}/repos/{owner}/{repo}/git/refs/heads/{base_branch}",
                    self.api_base
                );
                // Hard guardrail: `force` is ALWAYS `false`.
                let payload = serde_json::json!({
                    "sha": head_sha,
                    "force": false,
                })
                .to_string();
                let resp = self.send_with_backoff("PATCH", &url, Some(payload))?;
                if !(200..300).contains(&resp.status) {
                    bail!(
                        "GitHub fast-forward update for PR #{pr_number} returned HTTP {}: {}",
                        resp.status,
                        redact_with_token(&resp.body, self.token.as_deref())
                    );
                }
                Ok(LandResult {
                    pr_number,
                    method,
                    merged_sha: head_sha.to_string(),
                })
            }
        }
    }

    /// Post a single consolidated GitHub Commit Status for `head_sha`.
    #[allow(clippy::too_many_arguments)]
    pub fn post_commit_status(
        &self,
        owner: &str,
        repo: &str,
        head_sha: &str,
        context: &str,
        state: CommitStatusState,
        description: &str,
        target_url: Option<&str>,
    ) -> Result<()> {
        let url = format!("{}/repos/{owner}/{repo}/statuses/{head_sha}", self.api_base);
        // GitHub caps commit status description at 140 characters.
        let redacted_desc = redact_with_token(description, self.token.as_deref());
        let truncated_desc: String = redacted_desc.chars().take(140).collect();

        let mut body = serde_json::json!({
            "state": state.as_str(),
            "context": context,
            "description": truncated_desc,
        });
        if let Some(target) = target_url {
            body["target_url"] = serde_json::Value::String(target.to_string());
        }

        let resp = self.send_with_backoff("POST", &url, Some(body.to_string()))?;
        if !(200..300).contains(&resp.status) {
            bail!(
                "GitHub post_commit_status for {head_sha} returned HTTP {}: {}",
                resp.status,
                redact_with_token(&resp.body, self.token.as_deref())
            );
        }
        Ok(())
    }

    fn send_with_backoff(
        &self,
        method: &str,
        url: &str,
        body: Option<String>,
    ) -> Result<HttpResponse> {
        let mut headers = BTreeMap::new();
        headers.insert(
            "Accept".to_string(),
            "application/vnd.github+json".to_string(),
        );
        headers.insert("X-GitHub-Api-Version".to_string(), "2022-11-28".to_string());
        headers.insert("User-Agent".to_string(), "devmap-mq".to_string());
        if body.is_some() {
            headers.insert("Content-Type".to_string(), "application/json".to_string());
        }

        let req = HttpRequest {
            method: method.to_string(),
            url: url.to_string(),
            headers,
            body,
        };

        let mut attempt = 0;
        loop {
            let resp = self.transport.execute(&req, self.token.as_deref())?;
            if is_rate_limited(&resp) && attempt < self.rate_limit.max_retries {
                let wait = compute_backoff(&resp, attempt, &self.rate_limit);
                tracing::warn!(
                    status = resp.status,
                    attempt = attempt + 1,
                    wait_ms = wait.as_millis() as u64,
                    "GitHub API rate-limited; backing off before retry"
                );
                if !wait.is_zero() {
                    thread::sleep(wait);
                }
                attempt += 1;
                continue;
            }
            return Ok(resp);
        }
    }
}

fn is_rate_limited(resp: &HttpResponse) -> bool {
    if resp.status == 429 {
        return true;
    }
    if resp.status == 403 {
        let remaining_zero = resp
            .headers
            .get("x-ratelimit-remaining")
            .is_some_and(|v| v.trim() == "0");
        let has_retry_after = resp.headers.contains_key("retry-after");
        let body_mentions_rate = resp.body.to_ascii_lowercase().contains("rate limit");
        return remaining_zero || has_retry_after || body_mentions_rate;
    }
    false
}

fn compute_backoff(resp: &HttpResponse, attempt: usize, cfg: &RateLimitConfig) -> Duration {
    if cfg.base_backoff.is_zero() {
        return Duration::ZERO;
    }
    if let Some(secs) = resp
        .headers
        .get("retry-after")
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        return Duration::from_secs(secs).min(cfg.max_backoff);
    }
    let multiplier = 1u32.checked_shl(attempt as u32).unwrap_or(u32::MAX);
    cfg.base_backoff
        .saturating_mul(multiplier)
        .min(cfg.max_backoff)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    struct MockTransport {
        responses: Arc<Mutex<VecDeque<HttpResponse>>>,
        recorded: Arc<Mutex<Vec<HttpRequest>>>,
    }

    impl HttpTransport for MockTransport {
        fn execute(&self, req: &HttpRequest, _bearer_token: Option<&str>) -> Result<HttpResponse> {
            self.recorded.lock().unwrap().push(req.clone());
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| anyhow!("no mock response queued"))
        }
    }

    #[test]
    fn rate_limit_429_and_403_retries_and_succeeds() {
        let responses = Arc::new(Mutex::new(VecDeque::from([
            HttpResponse {
                status: 429,
                headers: BTreeMap::from([("retry-after".into(), "1".into())]),
                body: "rate limited".into(),
            },
            HttpResponse {
                status: 403,
                headers: BTreeMap::from([("x-ratelimit-remaining".into(), "0".into())]),
                body: "API rate limit exceeded".into(),
            },
            HttpResponse {
                status: 200,
                headers: BTreeMap::new(),
                body: r#"[{"number":42,"title":"feat","draft":false,"head":{"ref":"f","sha":"abc123"},"base":{"ref":"main","sha":"000"},"labels":[]}]"#.into(),
            },
        ])));
        let recorded = Arc::new(Mutex::new(Vec::new()));

        let client = GitHubClient::with_transport(
            "https://api.github.test",
            Some("ghp_1234567890abcdef1234567890abcdef1234".into()),
            Box::new(MockTransport {
                responses,
                recorded: Arc::clone(&recorded),
            }),
            RateLimitConfig {
                max_retries: 3,
                base_backoff: Duration::ZERO,
                max_backoff: Duration::ZERO,
            },
        );

        let prs = client
            .list_ready_prs("owner", "repo", "main", None)
            .expect("list_ready_prs succeeds after retries");
        assert_eq!(prs.len(), 1);
        assert_eq!(prs[0].number, 42);
        assert_eq!(recorded.lock().unwrap().len(), 3);
    }

    #[test]
    fn fast_forward_landing_never_sets_force_true_and_never_deletes_branches() {
        let responses = Arc::new(Mutex::new(VecDeque::from([
            HttpResponse {
                status: 200,
                headers: BTreeMap::new(),
                body: r#"{"object":{"sha":"deadbeef"}}"#.into(),
            },
            HttpResponse {
                status: 201,
                headers: BTreeMap::new(),
                body: r#"{"state":"success"}"#.into(),
            },
        ])));
        let recorded = Arc::new(Mutex::new(Vec::new()));

        let client = GitHubClient::with_transport(
            "https://api.github.test",
            Some("ghp_1234567890abcdef1234567890abcdef1234".into()),
            Box::new(MockTransport {
                responses,
                recorded: Arc::clone(&recorded),
            }),
            RateLimitConfig {
                max_retries: 1,
                base_backoff: Duration::ZERO,
                max_backoff: Duration::ZERO,
            },
        );

        let landed = client
            .land_pr(
                "owner",
                "repo",
                "main",
                7,
                "deadbeef",
                MergeMethod::FastForward,
            )
            .expect("ff land");
        assert_eq!(landed.merged_sha, "deadbeef");

        client
            .post_commit_status(
                "owner",
                "repo",
                "deadbeef",
                "devmap/mq",
                CommitStatusState::Success,
                "Batch verified; secret=ghp_1234567890abcdef1234567890abcdef1234",
                None,
            )
            .expect("commit status");

        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].method, "PATCH");
        assert!(reqs[0]
            .url
            .ends_with("/repos/owner/repo/git/refs/heads/main"));
        let ff_body: serde_json::Value =
            serde_json::from_str(reqs[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(ff_body["force"], serde_json::Value::Bool(false));

        assert_eq!(reqs[1].method, "POST");
        assert!(reqs[1].url.ends_with("/repos/owner/repo/statuses/deadbeef"));
        assert!(
            !reqs[1]
                .body
                .as_deref()
                .unwrap()
                .contains("ghp_1234567890abcdef1234567890abcdef1234"),
            "commit status description must redact tokens"
        );
        // Never DELETE or close PRs
        assert!(reqs.iter().all(|r| r.method != "DELETE"));
    }
}
