//! `devmap merge-queue-train`: deterministic speculative batch, optimistic merge
//! (PFD), and binary bisection runner with `--dry-run` replay and opt-in
//! `forge-sched` (`submit --priority land`, `wait`, `cancel`) adapter.

use crate::cli::Cli;
use devmap_query::{
    default_eight_branch_fixture, simulate_plan_report, simulate_train, JobOutcome,
    MergeQueuePlanReport, MergeQueueTrain, SyntheticFixtureConfig, TrainAction, TrainConfig,
    TrainEvent, TrainMetrics,
};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;

/// Hard ceiling on JSON input files (`--plan-file`, `--outcomes-file`) (1 MiB).
const MAX_INPUT_JSON_BYTES: u64 = 1024 * 1024;
/// Upper bound on `--max-speculative-batches`.
pub(crate) const MAX_SPECULATIVE_BATCHES: usize = 32;
/// Upper bound on `--pfd`.
pub(crate) const MAX_PENDING_FAILURE_DEPTH: usize = 16;

#[derive(clap::Args)]
#[group(id = "MergeQueueTrain")]
pub(crate) struct Args {
    /// Run deterministic dry-run / replay simulation without touching live hosts or git remotes.
    #[arg(long, default_value_t = false)]
    pub(crate) dry_run: bool,
    /// Optional path to a JSON MergeQueuePlanReport file (e.g. from `devmap merge-queue-plan --json`).
    #[arg(long)]
    pub(crate) plan_file: Option<PathBuf>,
    /// Optional path to a JSON SyntheticFixtureConfig file specifying deterministic failures
    /// and single-shot flakes for `--dry-run` replay.
    #[arg(long)]
    pub(crate) outcomes_file: Option<PathBuf>,
    /// Optional base SHA override for dry-run or forge-sched execution.
    #[arg(long)]
    pub(crate) base_sha: Option<String>,
    /// Maximum concurrent speculative batches in flight (1 to 32, default 3).
    #[arg(long, default_value_t = devmap_query::DEFAULT_MAX_SPECULATIVE_BATCHES)]
    pub(crate) max_speculative_batches: usize,
    /// Pending Failure Depth for optimistic downstream merging (0 to 16, default 1).
    #[arg(long, default_value_t = devmap_query::DEFAULT_PENDING_FAILURE_DEPTH)]
    pub(crate) pfd: usize,
    /// Explicitly opt into sequential FIFO fallback when the input plan status is `"degraded"`.
    #[arg(long, default_value_t = false)]
    pub(crate) fifo_fallback: bool,
    /// Opt-in path to a `forge-sched` executable for live batch submission (`--priority land`),
    /// waiting (`wait`), and cancellation (`cancel`).
    #[arg(long)]
    pub(crate) forge_sched_bin: Option<PathBuf>,
    /// Repository name passed to `forge-sched submit --repo`.
    #[arg(long)]
    pub(crate) repo: Option<String>,
    /// Account name passed to `forge-sched submit --account`.
    #[arg(long)]
    pub(crate) account: Option<String>,
    /// Job class passed to `forge-sched submit --class` (default: heavy).
    #[arg(long, default_value = "heavy")]
    pub(crate) class: String,
    /// Gate command passed to `forge-sched submit --shell`.
    #[arg(long)]
    pub(crate) gate_cmd: Option<String>,
}

fn read_bounded_bytes(path: &Path, flag: &str) -> anyhow::Result<Vec<u8>> {
    let meta = std::fs::metadata(path)
        .map_err(|err| anyhow::anyhow!("failed to stat {flag} '{}': {err}", path.display()))?;
    if !meta.is_file() {
        anyhow::bail!("{flag} '{}' must be a regular file", path.display());
    }
    if meta.len() > MAX_INPUT_JSON_BYTES {
        anyhow::bail!(
            "{flag} '{}' exceeds maximum size of {} bytes",
            path.display(),
            MAX_INPUT_JSON_BYTES
        );
    }
    let file = std::fs::File::open(path)
        .map_err(|err| anyhow::anyhow!("failed to open {flag} '{}': {err}", path.display()))?;
    let mut raw = Vec::with_capacity(meta.len().min(MAX_INPUT_JSON_BYTES) as usize);
    file.take(MAX_INPUT_JSON_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|err| anyhow::anyhow!("failed to read {flag} '{}': {err}", path.display()))?;
    if raw.len() as u64 > MAX_INPUT_JSON_BYTES {
        anyhow::bail!(
            "{flag} '{}' exceeds maximum size of {} bytes",
            path.display(),
            MAX_INPUT_JSON_BYTES
        );
    }
    Ok(raw)
}

fn read_plan_file(path: &Path) -> anyhow::Result<MergeQueuePlanReport> {
    let raw = read_bounded_bytes(path, "--plan-file")?;
    serde_json::from_slice(&raw)
        .map_err(|err| anyhow::anyhow!("invalid JSON in --plan-file '{}': {err}", path.display()))
}

fn read_outcomes_file(path: &Path) -> anyhow::Result<SyntheticFixtureConfig> {
    let raw = read_bounded_bytes(path, "--outcomes-file")?;
    serde_json::from_slice(&raw).map_err(|err| {
        anyhow::anyhow!(
            "invalid JSON in --outcomes-file '{}': {err}",
            path.display()
        )
    })
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let config = TrainConfig {
        max_speculative_batches: args.max_speculative_batches,
        pfd: args.pfd,
        fifo_fallback: args.fifo_fallback,
    };

    if args.dry_run {
        return run_dry_run(cli, args, config);
    }

    if let Some(bin) = &args.forge_sched_bin {
        return run_forge_sched(cli, args, bin, config);
    }

    anyhow::bail!(
        "merge-queue-train requires either `--dry-run` for deterministic simulation or `--forge-sched-bin <PATH>` for opt-in forge-sched execution"
    )
}

fn run_dry_run(cli: &Cli, args: &Args, config: TrainConfig) -> anyhow::Result<()> {
    let report = if let Some(plan_path) = &args.plan_file {
        let mut plan: MergeQueuePlanReport = read_plan_file(plan_path)?;
        if let Some(base_sha) = &args.base_sha {
            plan.base_head_sha = Some(base_sha.clone());
        }
        let fixture = match &args.outcomes_file {
            Some(path) => read_outcomes_file(path)?,
            None => SyntheticFixtureConfig::default(),
        };
        simulate_plan_report(&plan, config, &fixture)?
    } else {
        let (default_base, batches, default_fixture) = default_eight_branch_fixture();
        let base_sha = args.base_sha.clone().unwrap_or(default_base);
        let fixture = match &args.outcomes_file {
            Some(path) => read_outcomes_file(path)?,
            None => default_fixture,
        };
        simulate_train(base_sha, batches, config, &fixture)?
    };

    if cli.json {
        let payload = serde_json::json!({
            "mode": "dry_run",
            "base_sha": report.base_sha,
            "config": report.config,
            "serial_baseline_runs": report.serial_baseline_runs,
            "total_gate_runs": report.total_gate_runs,
            "gate_run_reduction_pct": report.gate_run_reduction_pct,
            "false_evictions": report.false_evictions,
            "landed_targets": report.landed_targets,
            "evicted_targets": report.evicted_targets,
            "actions": report.actions,
            "events": report.events,
            "metrics": report.metrics,
        });
        outln!("{}", serde_json::to_string(&payload)?);
    } else {
        emit_human(
            "dry_run",
            &report.base_sha,
            report.serial_baseline_runs,
            report.gate_run_reduction_pct,
            report.false_evictions,
            &report.landed_targets,
            &report.evicted_targets,
            &report.actions,
            &report.metrics,
        );
    }
    Ok(())
}

struct ForgeSchedRunReport {
    base_sha: String,
    config: TrainConfig,
    serial_baseline_runs: usize,
    landed_targets: Vec<String>,
    evicted_targets: Vec<String>,
    actions: Vec<TrainAction>,
    events: Vec<TrainEvent>,
    external_job_ids: HashMap<u64, String>,
    metrics: TrainMetrics,
}

struct ForgeSchedAdapter {
    bin: PathBuf,
    repo: String,
    account: String,
    class: String,
    gate_cmd: String,
}

impl ForgeSchedAdapter {
    fn submit_batch(
        &self,
        base_sha: &str,
        batch_targets: &[String],
        cumulative_targets: &[String],
        is_bisection: bool,
    ) -> anyhow::Result<String> {
        let output = Command::new(&self.bin)
            .arg("submit")
            .arg("--repo")
            .arg(&self.repo)
            .arg("--sha")
            .arg(base_sha)
            .arg("--account")
            .arg(&self.account)
            .arg("--class")
            .arg(&self.class)
            .arg("--priority")
            .arg("land")
            .arg("--env")
            .arg(format!("DEVMAP_BATCH_TARGETS={}", batch_targets.join(",")))
            .arg("--env")
            .arg(format!(
                "DEVMAP_CUMULATIVE_TARGETS={}",
                cumulative_targets.join(",")
            ))
            .arg("--env")
            .arg(format!("DEVMAP_BASE_SHA={base_sha}"))
            .arg("--env")
            .arg(format!("DEVMAP_IS_BISECTION={is_bisection}"))
            .arg("--shell")
            .arg(&self.gate_cmd)
            .output()
            .map_err(|err| {
                anyhow::anyhow!(
                    "failed to spawn forge-sched submit '{}': {err}",
                    self.bin.display()
                )
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!(
                "forge-sched submit exited with {}: {}",
                output.status,
                stderr.trim()
            );
        }
        let job_id = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if job_id.is_empty() {
            anyhow::bail!("forge-sched submit returned empty job id");
        }
        Ok(job_id)
    }

    fn cancel_job(&self, external_job_id: &str) -> anyhow::Result<()> {
        let output = Command::new(&self.bin)
            .arg("cancel")
            .arg(external_job_id)
            .output()
            .map_err(|err| {
                anyhow::anyhow!(
                    "failed to spawn forge-sched cancel '{}': {err}",
                    self.bin.display()
                )
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!(
                "forge-sched cancel {external_job_id} exited with {}: {}",
                output.status,
                stderr.trim()
            );
        }
        Ok(())
    }

    fn spawn_waiter(
        bin: PathBuf,
        job_id: u64,
        external_job_id: String,
        tx: mpsc::Sender<(u64, JobOutcome)>,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let outcome = match Command::new(&bin)
                .arg("wait")
                .arg(&external_job_id)
                .output()
            {
                Ok(out) => {
                    match out.status.code() {
                        Some(0) => JobOutcome::Pass,
                        Some(130) => JobOutcome::Cancelled,
                        Some(code) => {
                            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                            let reason = if stderr.is_empty() {
                                format!("forge-sched wait {external_job_id} failed with exit code {code}")
                            } else {
                                format!("forge-sched wait {external_job_id} failed (rc={code}): {stderr}")
                            };
                            JobOutcome::Fail { reason }
                        }
                        None => JobOutcome::Fail {
                            reason: format!(
                                "forge-sched wait {external_job_id} terminated by signal"
                            ),
                        },
                    }
                }
                Err(err) => JobOutcome::Fail {
                    reason: format!("failed to spawn forge-sched wait {external_job_id}: {err}"),
                },
            };
            let _ = tx.send((job_id, outcome));
        })
    }

    fn run_train(
        &self,
        mut train: MergeQueueTrain,
        serial_baseline_runs: usize,
    ) -> anyhow::Result<ForgeSchedRunReport> {
        let base_sha = train.base_sha().to_string();
        let config = train.config().clone();
        let mut actions = Vec::new();
        let mut events = Vec::new();
        let mut external_job_ids: HashMap<u64, String> = HashMap::new();
        let mut handles: Vec<std::thread::JoinHandle<()>> = Vec::new();
        let (tx, rx) = mpsc::channel::<(u64, JobOutcome)>();
        let mut in_flight = 0usize;

        let initial = train.start();
        self.execute_actions(
            initial,
            &tx,
            &mut actions,
            &mut external_job_ids,
            &mut handles,
            &mut in_flight,
        )?;

        while !train.is_complete() && in_flight > 0 {
            let (job_id, outcome) = rx.recv().map_err(|_| {
                anyhow::anyhow!("forge-sched waiter channel closed with {in_flight} jobs in flight")
            })?;
            in_flight = in_flight.saturating_sub(1);
            let event = TrainEvent::JobFinished { job_id, outcome };
            events.push(event.clone());
            let next = train.handle_event(event)?;
            self.execute_actions(
                next,
                &tx,
                &mut actions,
                &mut external_job_ids,
                &mut handles,
                &mut in_flight,
            )?;
        }

        drop(tx);
        for handle in handles {
            let _ = handle.join();
        }

        Ok(ForgeSchedRunReport {
            base_sha,
            config,
            serial_baseline_runs,
            landed_targets: train.landed_targets().to_vec(),
            evicted_targets: train.evicted_targets().to_vec(),
            actions,
            events,
            external_job_ids,
            metrics: train.metrics().clone(),
        })
    }

    fn execute_actions(
        &self,
        emitted: Vec<TrainAction>,
        tx: &mpsc::Sender<(u64, JobOutcome)>,
        all_actions: &mut Vec<TrainAction>,
        external_job_ids: &mut HashMap<u64, String>,
        handles: &mut Vec<std::thread::JoinHandle<()>>,
        in_flight: &mut usize,
    ) -> anyhow::Result<()> {
        for action in emitted {
            match &action {
                TrainAction::SubmitBatch {
                    job_id,
                    base_sha,
                    batch_targets,
                    cumulative_targets,
                    is_bisection,
                } => {
                    let ext_id = self.submit_batch(
                        base_sha,
                        batch_targets,
                        cumulative_targets,
                        *is_bisection,
                    )?;
                    external_job_ids.insert(*job_id, ext_id.clone());
                    let handle = Self::spawn_waiter(self.bin.clone(), *job_id, ext_id, tx.clone());
                    handles.push(handle);
                    *in_flight += 1;
                }
                TrainAction::CancelJob { job_id, .. } => {
                    if let Some(ext_id) = external_job_ids.get(job_id) {
                        self.cancel_job(ext_id)?;
                    }
                }
                TrainAction::LandBatch { .. } | TrainAction::EvictTarget { .. } => {}
            }
            all_actions.push(action);
        }
        Ok(())
    }
}

fn run_forge_sched(cli: &Cli, args: &Args, bin: &Path, config: TrainConfig) -> anyhow::Result<()> {
    let repo = args
        .repo
        .clone()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("--repo is required with --forge-sched-bin"))?;
    let account = args
        .account
        .clone()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("--account is required with --forge-sched-bin"))?;
    let gate_cmd = args
        .gate_cmd
        .clone()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("--gate-cmd is required with --forge-sched-bin"))?;

    let (train, serial_baseline_runs) = if let Some(plan_path) = &args.plan_file {
        let mut plan: MergeQueuePlanReport = read_plan_file(plan_path)?;
        if let Some(base_sha) = &args.base_sha {
            plan.base_head_sha = Some(base_sha.clone());
        }
        let baseline = if !plan.compatible_batches.is_empty() {
            plan.compatible_batches
                .iter()
                .map(|b| b.targets.len())
                .sum()
        } else {
            plan.recommended_order.len().max(plan.targets.len())
        };
        (MergeQueueTrain::from_plan_report(&plan, config)?, baseline)
    } else {
        let (default_base, batches, _) = default_eight_branch_fixture();
        let base_sha = args.base_sha.clone().unwrap_or(default_base);
        let baseline: usize = batches.iter().map(|b| b.targets.len()).sum();
        (
            MergeQueueTrain::from_batches(base_sha, batches, config)?,
            baseline,
        )
    };

    let adapter = ForgeSchedAdapter {
        bin: bin.to_path_buf(),
        repo,
        account,
        class: args.class.clone(),
        gate_cmd,
    };
    let report = adapter.run_train(train, serial_baseline_runs)?;
    let total_gate_runs = report.metrics.total_gate_runs;
    let reduction_pct =
        if report.serial_baseline_runs == 0 || total_gate_runs >= report.serial_baseline_runs {
            0
        } else {
            (((report.serial_baseline_runs - total_gate_runs) * 100) / report.serial_baseline_runs)
                as u32
        };

    if cli.json {
        let payload = serde_json::json!({
            "mode": "forge_sched",
            "base_sha": report.base_sha,
            "config": report.config,
            "serial_baseline_runs": report.serial_baseline_runs,
            "total_gate_runs": total_gate_runs,
            "gate_run_reduction_pct": reduction_pct,
            "landed_targets": report.landed_targets,
            "evicted_targets": report.evicted_targets,
            "external_job_ids": report.external_job_ids,
            "actions": report.actions,
            "events": report.events,
            "metrics": report.metrics,
        });
        outln!("{}", serde_json::to_string(&payload)?);
    } else {
        emit_human(
            "forge_sched",
            &report.base_sha,
            report.serial_baseline_runs,
            reduction_pct,
            0,
            &report.landed_targets,
            &report.evicted_targets,
            &report.actions,
            &report.metrics,
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_human(
    mode: &str,
    base_sha: &str,
    serial_baseline_runs: usize,
    gate_run_reduction_pct: u32,
    false_evictions: usize,
    landed_targets: &[String],
    evicted_targets: &[String],
    actions: &[TrainAction],
    metrics: &TrainMetrics,
) {
    outln!(
        "merge-queue-train ({mode}): base={} gate_runs={}/{} (-{}%) landed={} evicted={} flake_recoveries={} false_evictions={} cache_hits={} cancelled={}",
        base_sha,
        metrics.total_gate_runs,
        serial_baseline_runs,
        gate_run_reduction_pct,
        landed_targets.len(),
        evicted_targets.len(),
        metrics.flake_recoveries,
        false_evictions,
        metrics.cache_hits,
        metrics.cancelled_jobs,
    );
    for action in actions {
        match action {
            TrainAction::SubmitBatch {
                job_id,
                batch_targets,
                cumulative_targets,
                is_bisection,
                ..
            } => {
                let kind = if *is_bisection { "BISECT" } else { "SUBMIT" };
                outln!(
                    "  [{kind} job={job_id}] batch=[{}] cumulative=[{}]",
                    batch_targets.join(", "),
                    cumulative_targets.join(", "),
                );
            }
            TrainAction::CancelJob { job_id, reason } => {
                outln!("  [CANCEL job={job_id}] {reason}");
            }
            TrainAction::LandBatch { targets, .. } => {
                outln!("  [LAND] {}", targets.join(", "));
            }
            TrainAction::EvictTarget { target, reason } => {
                outln!("  [EVICT] {target}: {reason}");
            }
        }
    }
}
