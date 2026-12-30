//! Test execution over `forge-sched submit --priority land --bundle` stdin IPC
//! with automatic fallback to local execution inside the quarantined worktree.

use crate::git::{create_bundle, QuarantinedWorktree};
use crate::redact::redact_text;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Forge exit codes that indicate scheduler unavailability or infra fallback.
/// Matches `forge-sched/internal/exitcode/exitcode.go`.
pub const FORGE_EXIT_NO_DAEMON: i32 = 69;
pub const FORGE_EXIT_INFRA: i32 = 75;
pub const FORGE_EXIT_LOCAL_FALLBACK: i32 = 78;

/// Which execution backend ran the tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionBackend {
    Forge,
    Local,
}

/// Request passed to a test runner for a speculative merge commit.
#[derive(Debug, Clone)]
pub struct TestRequest<'a> {
    pub repo_name: &'a str,
    pub head_sha: &'a str,
    pub affected_tests: &'a [String],
    pub test_cmd: &'a str,
    pub secrets: &'a [&'a str],
}

/// Outcome of running tests on a speculative merge commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestOutcome {
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub backend: ExecutionBackend,
    pub fallback_reason: Option<String>,
    pub output_summary: String,
}

/// Abstraction over test execution so bisection and orchestration can be tested deterministically.
pub trait TestRunner {
    fn run_tests(
        &self,
        worktree: &QuarantinedWorktree,
        req: &TestRequest<'_>,
    ) -> anyhow::Result<TestOutcome>;
}

/// Outcome of attempting to run on Forge before falling back to local execution.
#[derive(Debug)]
enum ForgeAttempt {
    Completed(TestOutcome),
    Unavailable(String),
}

/// Hybrid test runner: prefers `forge-sched submit --priority land --bundle` over stdin,
/// and falls back to local execution in the quarantined worktree when `--local` is set
/// or when `forge-sched` is missing/offline (exit 69, 75, 78).
#[derive(Debug, Clone)]
pub struct HybridRunner {
    pub forge_bin: PathBuf,
    pub forge_account: Option<String>,
    pub force_local: bool,
}

impl HybridRunner {
    pub fn new(forge_bin: impl Into<PathBuf>, force_local: bool) -> Self {
        Self {
            forge_bin: forge_bin.into(),
            forge_account: std::env::var("FORGE_ACCOUNT").ok(),
            force_local,
        }
    }

    fn try_forge(
        &self,
        worktree: &QuarantinedWorktree,
        req: &TestRequest<'_>,
    ) -> anyhow::Result<ForgeAttempt> {
        let bundle_bytes = create_bundle(worktree)?;
        if bundle_bytes.is_empty() {
            return Ok(ForgeAttempt::Unavailable(
                "generated git bundle was empty".to_string(),
            ));
        }

        let shell_cmd = format_test_command(req.test_cmd, req.affected_tests);
        let mut args: Vec<String> = vec![
            "submit".to_string(),
            "--repo".to_string(),
            req.repo_name.to_string(),
            "--sha".to_string(),
            req.head_sha.to_string(),
            "--priority".to_string(),
            "land".to_string(),
            "--bundle".to_string(),
        ];
        if let Some(acct) = &self.forge_account {
            if !acct.trim().is_empty() {
                args.push("--account".to_string());
                args.push(acct.clone());
            }
        }
        if !req.affected_tests.is_empty() {
            args.push("--env".to_string());
            args.push(format!(
                "SMQ_AFFECTED_TESTS={}",
                req.affected_tests.join(",")
            ));
        }
        args.push("--shell".to_string());
        args.push(shell_cmd);

        let mut child = match Command::new(&self.forge_bin)
            .args(&args)
            .current_dir(worktree.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ForgeAttempt::Unavailable(format!(
                    "forge-sched binary '{}' not found",
                    self.forge_bin.display()
                )));
            }
            Err(e) => {
                return Ok(ForgeAttempt::Unavailable(format!(
                    "failed to spawn forge-sched: {e}"
                )));
            }
        };

        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&bundle_bytes);
            let _ = stdin.flush();
        }

        let submit_out = child.wait_with_output()?;
        let submit_code = submit_out.status.code();
        let submit_stdout = String::from_utf8_lossy(&submit_out.stdout)
            .trim()
            .to_string();
        let submit_stderr = String::from_utf8_lossy(&submit_out.stderr)
            .trim()
            .to_string();

        match submit_code {
            Some(0) => {
                let job_id = submit_stdout.lines().next().unwrap_or("").trim();
                if job_id.is_empty() {
                    return Ok(ForgeAttempt::Unavailable(
                        "forge-sched submit exited 0 but returned empty job ID".to_string(),
                    ));
                }
                self.wait_forge_job(worktree.path(), job_id, req.secrets)
            }
            Some(FORGE_EXIT_NO_DAEMON)
            | Some(FORGE_EXIT_INFRA)
            | Some(FORGE_EXIT_LOCAL_FALLBACK) => Ok(ForgeAttempt::Unavailable(redact_text(
                &format!(
                    "forge-sched submit unavailable (exit {:?}): {}",
                    submit_code, submit_stderr
                ),
                req.secrets,
            ))),
            other => {
                let summary = redact_text(
                    &format!("forge-sched submit failed (exit {other:?}): {submit_stderr}"),
                    req.secrets,
                );
                Ok(ForgeAttempt::Completed(TestOutcome {
                    passed: false,
                    exit_code: other,
                    backend: ExecutionBackend::Forge,
                    fallback_reason: None,
                    output_summary: truncate_summary(&summary, 512),
                }))
            }
        }
    }

    fn wait_forge_job(
        &self,
        cwd: &Path,
        job_id: &str,
        secrets: &[&str],
    ) -> anyhow::Result<ForgeAttempt> {
        let out = match Command::new(&self.forge_bin)
            .args(["wait", job_id])
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
        {
            Ok(o) => o,
            Err(e) => {
                return Ok(ForgeAttempt::Unavailable(format!(
                    "failed to spawn forge-sched wait: {e}"
                )));
            }
        };

        let code = out.status.code();
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let redacted = redact_text(combined.trim(), secrets);

        match code {
            Some(FORGE_EXIT_NO_DAEMON)
            | Some(FORGE_EXIT_INFRA)
            | Some(FORGE_EXIT_LOCAL_FALLBACK) => Ok(ForgeAttempt::Unavailable(format!(
                "forge-sched wait unavailable (exit {code:?}): {}",
                truncate_summary(&redacted, 256)
            ))),
            Some(0) => Ok(ForgeAttempt::Completed(TestOutcome {
                passed: true,
                exit_code: Some(0),
                backend: ExecutionBackend::Forge,
                fallback_reason: None,
                output_summary: truncate_summary(&redacted, 512),
            })),
            other => Ok(ForgeAttempt::Completed(TestOutcome {
                passed: false,
                exit_code: other,
                backend: ExecutionBackend::Forge,
                fallback_reason: None,
                output_summary: truncate_summary(&redacted, 512),
            })),
        }
    }

    fn run_local(
        &self,
        worktree: &QuarantinedWorktree,
        req: &TestRequest<'_>,
        fallback_reason: Option<String>,
    ) -> anyhow::Result<TestOutcome> {
        let shell_cmd = format_test_command(req.test_cmd, req.affected_tests);
        let out = Command::new("sh")
            .args(["-c", &shell_cmd])
            .current_dir(worktree.path())
            .env("SMQ_AFFECTED_TESTS", req.affected_tests.join(","))
            .env("SMQ_HEAD_SHA", req.head_sha)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()?;

        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let redacted = redact_text(combined.trim(), req.secrets);

        Ok(TestOutcome {
            passed: out.status.success(),
            exit_code: out.status.code(),
            backend: ExecutionBackend::Local,
            fallback_reason,
            output_summary: truncate_summary(&redacted, 512),
        })
    }
}

impl TestRunner for HybridRunner {
    fn run_tests(
        &self,
        worktree: &QuarantinedWorktree,
        req: &TestRequest<'_>,
    ) -> anyhow::Result<TestOutcome> {
        if self.force_local {
            return self.run_local(worktree, req, Some("--local requested".to_string()));
        }

        match self.try_forge(worktree, req)? {
            ForgeAttempt::Completed(outcome) => Ok(outcome),
            ForgeAttempt::Unavailable(reason) => self.run_local(worktree, req, Some(reason)),
        }
    }
}

/// Substitutes `{tests}` placeholder in `template` if present; otherwise returns `template`.
pub fn format_test_command(template: &str, affected_tests: &[String]) -> String {
    if template.contains("{tests}") {
        template.replace("{tests}", &affected_tests.join(" "))
    } else {
        template.to_string()
    }
}

fn truncate_summary(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars).collect();
    out.push_str("...");
    out
}
