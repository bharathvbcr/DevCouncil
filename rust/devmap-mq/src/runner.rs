//! Batch verification runners: `forge-sched submit --priority land --bundle`
//! with automatic or flag-selected local runner fallback via `dc-proc`.

use crate::redact::redact;
use crate::worktree::QuarantinedWorktree;
use anyhow::{bail, Context, Result};
use dc_proc::{run_bounded, run_bounded_with_stdin, Bounds, Failure};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

/// Exit code returned by `forge-sched` when the scheduler daemon is unreachable
/// (`exitNoDaemon = 69` in `forge-sched/cmd/forge-sched/main.go`).
pub const FORGE_EXIT_NO_DAEMON: i32 = 69;

const FORGE_SUBMIT_BOUNDS: Bounds = Bounds {
    deadline: Duration::from_secs(60),
    stdout_cap: 512 * 1024,
    stderr_cap: 512 * 1024,
};

const DEFAULT_TEST_TIMEOUT: Duration = Duration::from_secs(600);
const LOG_CAPTURE_CAP: usize = 2 * 1024 * 1024;

/// Which execution backend ran a batch verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnerBackend {
    Forge,
    Local,
    LocalFallback,
}

impl RunnerBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Forge => "forge",
            Self::Local => "local",
            Self::LocalFallback => "local_fallback",
        }
    }
}

/// Request passed to a [`BatchRunner`].
#[derive(Debug, Clone)]
pub struct BatchRunRequest<'a> {
    pub repo_name: &'a str,
    pub speculative_sha: &'a str,
    pub worktree: &'a QuarantinedWorktree,
    pub affected_tests: &'a [String],
    pub test_cmd: &'a str,
}

/// Outcome of executing batch tests on Forge or locally.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchRunResult {
    pub passed: bool,
    pub exit_code: i32,
    pub backend: RunnerBackend,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forge_job_id: Option<String>,
    /// Redacted combined stdout/stderr excerpt.
    pub logs: String,
}

/// Abstraction over batch test execution for production and unit tests.
pub trait BatchRunner: Send + Sync {
    fn run_batch(&self, req: &BatchRunRequest<'_>) -> Result<BatchRunResult>;
}

/// Configuration for [`ForgeOrLocalRunner`].
#[derive(Debug, Clone)]
pub struct RunnerConfig {
    /// Path or program name for `forge-sched`.
    pub forge_bin: String,
    /// Optional Forge account (`--account`).
    pub forge_account: String,
    /// Forge job class (`--class`, default `"heavy"`).
    pub forge_class: String,
    /// Force local execution without attempting Forge.
    pub force_local: bool,
    /// Wall-clock timeout for test execution.
    pub timeout: Duration,
}

impl Default for RunnerConfig {
    fn default() -> Self {
        Self {
            forge_bin: "forge-sched".to_string(),
            forge_account: std::env::var("FORGE_ACCOUNT").unwrap_or_else(|_| "devmap-mq".into()),
            forge_class: "heavy".to_string(),
            force_local: false,
            timeout: DEFAULT_TEST_TIMEOUT,
        }
    }
}

/// Executes batch tests via `forge-sched submit --priority land --bundle`,
/// falling back cleanly to local execution in the quarantined worktree when
/// `--local` is requested or the Forge daemon is offline / unavailable.
#[derive(Debug, Clone)]
pub struct ForgeOrLocalRunner {
    config: RunnerConfig,
}

impl ForgeOrLocalRunner {
    pub fn new(config: RunnerConfig) -> Self {
        Self { config }
    }

    fn run_local(
        &self,
        worktree_path: &Path,
        test_cmd: &str,
        affected_tests: &[String],
        backend: RunnerBackend,
    ) -> Result<BatchRunResult> {
        let mut cmd = shell_command(test_cmd);
        cmd.current_dir(worktree_path);
        cmd.env("DEVMAP_MQ_AFFECTED_TESTS", affected_tests.join("\n"));

        let bounds = Bounds {
            deadline: self.config.timeout,
            stdout_cap: LOG_CAPTURE_CAP,
            stderr_cap: LOG_CAPTURE_CAP,
        };
        let captured = run_bounded(&mut cmd, bounds)
            .with_context(|| format!("local test runner failed to execute `{test_cmd}`"))?;

        let exit_code = captured.status.code().unwrap_or(1);
        let combined = format_combined_logs(&captured.stdout_lossy(), &captured.stderr_trimmed());
        Ok(BatchRunResult {
            passed: captured.status.success(),
            exit_code,
            backend,
            forge_job_id: None,
            logs: redact(&combined),
        })
    }

    fn try_run_forge(&self, req: &BatchRunRequest<'_>) -> Result<ForgeAttempt> {
        let bundle_bytes = req
            .worktree
            .create_bundle_bytes(req.speculative_sha)
            .context("failed to build git bundle for forge-sched")?;

        let mut submit = Command::new(&self.config.forge_bin);
        submit.args([
            "submit",
            "--repo",
            req.repo_name,
            "--sha",
            req.speculative_sha,
            "--account",
            &self.config.forge_account,
            "--class",
            &self.config.forge_class,
            "--priority",
            "land",
            "--bundle",
        ]);
        if !req.affected_tests.is_empty() {
            submit.arg("--env");
            submit.arg(format!(
                "DEVMAP_MQ_AFFECTED_TESTS={}",
                req.affected_tests.join(",")
            ));
        }
        submit.args(["--shell", req.test_cmd]);

        let submit_out =
            match run_bounded_with_stdin(&mut submit, &bundle_bytes, FORGE_SUBMIT_BOUNDS) {
                Ok(out) => out,
                Err(Failure::Spawn { error, .. }) => {
                    return Ok(ForgeAttempt::Offline(format!(
                        "forge-sched binary '{}' unavailable: {error}",
                        self.config.forge_bin
                    )));
                }
                Err(other) => {
                    return Err(anyhow::anyhow!(
                        "forge-sched submit failed: {}",
                        redact(&other.to_string())
                    ));
                }
            };

        if !submit_out.status.success() {
            let code = submit_out.status.code().unwrap_or(1);
            let stderr = redact(&submit_out.stderr_trimmed());
            if code == FORGE_EXIT_NO_DAEMON {
                return Ok(ForgeAttempt::Offline(format!(
                    "forge-sched daemon offline (exit {FORGE_EXIT_NO_DAEMON}): {stderr}"
                )));
            }
            bail!("forge-sched submit exited with {code}: {stderr}");
        }

        let job_id = submit_out
            .stdout_lossy()
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("")
            .to_string();
        if job_id.is_empty() {
            bail!("forge-sched submit returned empty job ID");
        }

        let mut wait = Command::new(&self.config.forge_bin);
        wait.args(["wait", &job_id]);
        let wait_bounds = Bounds {
            deadline: self.config.timeout,
            stdout_cap: LOG_CAPTURE_CAP,
            stderr_cap: LOG_CAPTURE_CAP,
        };
        let wait_out = run_bounded(&mut wait, wait_bounds).map_err(|err| {
            anyhow::anyhow!(
                "forge-sched wait {job_id} failed: {}",
                redact(&err.to_string())
            )
        })?;

        let exit_code = wait_out.status.code().unwrap_or(1);
        if exit_code == FORGE_EXIT_NO_DAEMON {
            return Ok(ForgeAttempt::Offline(format!(
                "forge-sched daemon became unreachable during wait (exit {FORGE_EXIT_NO_DAEMON})"
            )));
        }

        let combined = format_combined_logs(&wait_out.stdout_lossy(), &wait_out.stderr_trimmed());
        Ok(ForgeAttempt::Completed(BatchRunResult {
            passed: wait_out.status.success(),
            exit_code,
            backend: RunnerBackend::Forge,
            forge_job_id: Some(job_id),
            logs: redact(&combined),
        }))
    }
}

enum ForgeAttempt {
    Completed(BatchRunResult),
    Offline(String),
}

impl BatchRunner for ForgeOrLocalRunner {
    fn run_batch(&self, req: &BatchRunRequest<'_>) -> Result<BatchRunResult> {
        if self.config.force_local {
            return self.run_local(
                req.worktree.path(),
                req.test_cmd,
                req.affected_tests,
                RunnerBackend::Local,
            );
        }

        match self.try_run_forge(req)? {
            ForgeAttempt::Completed(result) => Ok(result),
            ForgeAttempt::Offline(reason) => {
                tracing::warn!(reason = %redact(&reason), "Forge unavailable; falling back to local runner");
                self.run_local(
                    req.worktree.path(),
                    req.test_cmd,
                    req.affected_tests,
                    RunnerBackend::LocalFallback,
                )
            }
        }
    }
}

fn shell_command(cmd_str: &str) -> Command {
    #[cfg(windows)]
    {
        let mut c = Command::new("cmd");
        c.args(["/C", cmd_str]);
        c
    }
    #[cfg(not(windows))]
    {
        let mut c = Command::new("sh");
        c.args(["-c", cmd_str]);
        c
    }
}

fn format_combined_logs(stdout: &str, stderr: &str) -> String {
    let out = stdout.trim();
    let err = stderr.trim();
    match (out.is_empty(), err.is_empty()) {
        (true, true) => String::new(),
        (false, true) => out.to_string(),
        (true, false) => err.to_string(),
        (false, false) => format!("{out}\n{err}"),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::worktree::run_git_checked;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn setup_repo_with_branch(name: &str) -> (std::path::PathBuf, QuarantinedWorktree, String) {
        let dir = std::env::temp_dir().join(format!(
            "devmap-mq-runner-{}-{name}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        run_git_checked(&dir, &["init", "-b", "main"]).unwrap();
        run_git_checked(&dir, &["config", "user.name", "tester"]).unwrap();
        run_git_checked(&dir, &["config", "user.email", "tester@example.com"]).unwrap();
        fs::write(dir.join("base.txt"), "base\n").unwrap();
        run_git_checked(&dir, &["add", "."]).unwrap();
        run_git_checked(&dir, &["commit", "-m", "init"]).unwrap();

        run_git_checked(&dir, &["checkout", "-b", "pr-1"]).unwrap();
        fs::write(dir.join("feature.txt"), "ok\n").unwrap();
        run_git_checked(&dir, &["add", "."]).unwrap();
        run_git_checked(&dir, &["commit", "-m", "pr-1"]).unwrap();
        run_git_checked(&dir, &["checkout", "main"]).unwrap();

        let wt = QuarantinedWorktree::create(&dir, "main").unwrap();
        let merged = wt.build_speculative_merge(&["pr-1".into()]).unwrap();
        (dir, wt, merged.speculative_sha)
    }

    #[test]
    fn forge_runner_streams_bundle_with_priority_land_and_waits() {
        let (repo, wt, sha) = setup_repo_with_branch("forge-ok");
        let capture_dir = repo.join("mock-forge");
        fs::create_dir_all(&capture_dir).unwrap();
        let args_log = capture_dir.join("args.txt");
        let bundle_log = capture_dir.join("bundle.bin");
        let script = capture_dir.join("forge-sched");

        let body = format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"submit\" ]; then\n\
               printf '%s\\n' \"$*\" > '{}'\n\
               cat > '{}'\n\
               echo 'job-12345'\n\
               exit 0\n\
             elif [ \"$1\" = \"wait\" ]; then\n\
               echo \"waited on $2; token=ghp_1234567890abcdef1234567890abcdef1234\"\n\
               exit 0\n\
             fi\n\
             exit 2\n",
            args_log.display(),
            bundle_log.display()
        );
        fs::write(&script, body).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let runner = ForgeOrLocalRunner::new(RunnerConfig {
            forge_bin: script.to_string_lossy().into_owned(),
            forge_account: "tester".into(),
            forge_class: "heavy".into(),
            force_local: false,
            timeout: Duration::from_secs(30),
        });

        let result = runner
            .run_batch(&BatchRunRequest {
                repo_name: "DevCouncil",
                speculative_sha: &sha,
                worktree: &wt,
                affected_tests: &["tests/a.rs".into()],
                test_cmd: "echo ok",
            })
            .expect("forge run succeeds");

        assert!(result.passed);
        assert_eq!(result.backend, RunnerBackend::Forge);
        assert_eq!(result.forge_job_id.as_deref(), Some("job-12345"));
        assert!(
            !result
                .logs
                .contains("ghp_1234567890abcdef1234567890abcdef1234"),
            "runner logs must be redacted"
        );

        let recorded_args = fs::read_to_string(&args_log).unwrap();
        assert!(recorded_args.contains("--priority land"));
        assert!(recorded_args.contains("--bundle"));
        assert!(recorded_args.contains(&sha));

        let bundle_bytes = fs::read(&bundle_log).unwrap();
        assert!(
            bundle_bytes.starts_with(b"# v2 git bundle")
                || bundle_bytes.starts_with(b"# v3 git bundle"),
            "stdin must carry a valid git bundle header"
        );

        drop(wt);
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn forge_offline_exit_69_falls_back_to_local_worktree_runner() {
        let (repo, wt, sha) = setup_repo_with_branch("forge-offline");
        let script = repo.join("mock-offline-forge");
        fs::write(
            &script,
            "#!/bin/sh\necho 'daemon not running' >&2\nexit 69\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let runner = ForgeOrLocalRunner::new(RunnerConfig {
            forge_bin: script.to_string_lossy().into_owned(),
            forge_account: "tester".into(),
            forge_class: "heavy".into(),
            force_local: false,
            timeout: Duration::from_secs(30),
        });

        let result = runner
            .run_batch(&BatchRunRequest {
                repo_name: "DevCouncil",
                speculative_sha: &sha,
                worktree: &wt,
                affected_tests: &[],
                test_cmd: "test -f feature.txt && echo local-pass",
            })
            .expect("local fallback succeeds");

        assert!(result.passed);
        assert_eq!(result.backend, RunnerBackend::LocalFallback);
        assert!(result.logs.contains("local-pass"));

        drop(wt);
        let _ = fs::remove_dir_all(&repo);
    }
}
