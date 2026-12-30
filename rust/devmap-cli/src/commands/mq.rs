//! `devmap mq`: local-first Semantic Merge Queue orchestrator (`plan`, `run`, `status`).

use crate::cli::Cli;
use crate::output::{open_for_read, ReadStore};
use clap::{Subcommand, ValueEnum};
use devmap_mq::github::{GitHubClient, MergeMethod};
use devmap_mq::planner::plan_batches;
use devmap_mq::redact::redact;
use devmap_mq::runner::RunnerConfig;
use devmap_mq::state::QueueState;
use devmap_mq::{parse_repo_slug, run_merge_queue, RunConfig, DEFAULT_STATUS_CONTEXT};
use devmap_query::MergeQueuePlanOptions;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum CliMergeMethod {
    Squash,
    FastForward,
}

impl From<CliMergeMethod> for MergeMethod {
    fn from(value: CliMergeMethod) -> Self {
        match value {
            CliMergeMethod::Squash => MergeMethod::Squash,
            CliMergeMethod::FastForward => MergeMethod::FastForward,
        }
    }
}

#[derive(clap::Args)]
#[group(id = "Mq")]
pub(crate) struct Args {
    #[command(subcommand)]
    pub(crate) action: MqAction,
}

#[derive(Subcommand)]
pub(crate) enum MqAction {
    /// Plan zero-conflict compatible batches without mutating the working tree or landing PRs.
    Plan {
        /// Local git branches, commits, or worktree refs to plan (offline mode).
        #[arg(value_name = "TARGET")]
        targets: Vec<String>,
        /// Base branch or ref (default: main).
        #[arg(long, default_value = "main")]
        base: String,
        /// Optional GitHub repository (`owner/repo`) to poll when no local targets are given.
        #[arg(long)]
        repo: Option<String>,
        /// Optional GitHub label filter when polling PRs.
        #[arg(long)]
        label: Option<String>,
        /// Skip native `git merge-tree` checks during semantic planning.
        #[arg(long, default_value_t = false)]
        no_merge_tree: bool,
    },
    /// Plan, build speculative merges, test (via Forge or local fallback), bisect, and land PRs.
    Run {
        /// GitHub repository (`owner/repo`) for PR intake, landing, and Commit Status reporting.
        #[arg(long)]
        repo: Option<String>,
        /// Base branch or ref (default: main).
        #[arg(long, default_value = "main")]
        base: String,
        /// Local git branches/commits for offline or dry-run evaluation.
        #[arg(long = "target", value_name = "REF")]
        targets: Vec<String>,
        /// Optional GitHub label filter when polling ready PRs.
        #[arg(long)]
        label: Option<String>,
        /// Shell command executed to verify each speculative batch.
        #[arg(long, default_value = "cargo test")]
        test_cmd: String,
        /// Merge strategy for landing verified PRs via GitHub API.
        #[arg(long, value_enum, default_value_t = CliMergeMethod::Squash)]
        merge_method: CliMergeMethod,
        /// Consolidated GitHub Commit Status context posted once per evaluated head SHA.
        #[arg(long, default_value = DEFAULT_STATUS_CONTEXT)]
        status_context: String,
        /// Run planning and verification locally without calling GitHub or landing PRs.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Force local quarantined worktree test execution instead of submitting to Forge.
        #[arg(long, default_value_t = false)]
        local: bool,
        /// Path to `forge-sched` binary (default: `forge-sched` on PATH).
        #[arg(long, default_value = "forge-sched")]
        forge_bin: String,
        /// Forge account name (`--account`).
        #[arg(long)]
        forge_account: Option<String>,
        /// Forge job class (`--class`, default: heavy).
        #[arg(long, default_value = "heavy")]
        forge_class: String,
        /// Per-batch verification timeout in seconds.
        #[arg(long, default_value_t = 600)]
        timeout_secs: u64,
        /// Custom path for atomic queue state persistence (defaults to `.devmap/mq/state.json`).
        #[arg(long)]
        state_path: Option<PathBuf>,
        /// Skip native `git merge-tree` checks during semantic planning.
        #[arg(long, default_value_t = false)]
        no_merge_tree: bool,
    },
    /// Inspect persisted local queue state under `.devmap/mq/state.json`.
    Status {
        /// Custom path to queue state file (defaults to `.devmap/mq/state.json`).
        #[arg(long)]
        state_path: Option<PathBuf>,
    },
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let root = cli.root_hint();
    match &args.action {
        MqAction::Plan {
            targets,
            base,
            repo,
            label,
            no_merge_tree,
        } => {
            let opened = open_for_read(cli).ok();
            let store = opened.as_ref().map(|r| match r {
                ReadStore::Plain(s) => s.as_ref(),
                ReadStore::Stacked(st) => st.base_store(),
            });
            let resolved_targets = if !targets.is_empty() {
                targets.clone()
            } else if let Some(slug) = repo.as_deref() {
                let (owner, name) = parse_repo_slug(slug)?;
                let gh = GitHubClient::from_env();
                gh.list_ready_prs(owner, name, base, label.as_deref())?
                    .into_iter()
                    .map(|pr| pr.head_sha)
                    .collect()
            } else {
                Vec::new()
            };

            let opts = MergeQueuePlanOptions {
                base_ref: Some(base.clone()),
                include_merge_tree: !*no_merge_tree,
                ..Default::default()
            };
            let plan = plan_batches(&root, store, Some(base), &resolved_targets, &opts)?;

            if cli.json {
                let json_line = redact(&serde_json::to_string(&plan)?);
                outln!("{json_line}");
            } else {
                outln!(
                    "mq plan: source={:?} status={} batches={}",
                    plan.source,
                    plan.status,
                    plan.batches.len()
                );
                if let Some(reason) = &plan.degraded_reason {
                    outln!("  degraded: {}", redact(reason));
                }
                for batch in &plan.batches {
                    outln!(
                        "  [batch {}] {}",
                        batch.batch_index,
                        batch.targets.join(", ")
                    );
                }
            }
            Ok(())
        }
        MqAction::Run {
            repo,
            base,
            targets,
            label,
            test_cmd,
            merge_method,
            status_context,
            dry_run,
            local,
            forge_bin,
            forge_account,
            forge_class,
            timeout_secs,
            state_path,
            no_merge_tree,
        } => {
            let opened = open_for_read(cli).ok();
            let store = opened.as_ref().map(|r| match r {
                ReadStore::Plain(s) => s.as_ref(),
                ReadStore::Stacked(st) => st.base_store(),
            });

            let account = forge_account
                .clone()
                .or_else(|| std::env::var("FORGE_ACCOUNT").ok())
                .unwrap_or_else(|| "devmap-mq".to_string());

            let cfg = RunConfig {
                repo_root: root,
                repo_slug: repo.clone(),
                base_ref: base.clone(),
                local_targets: targets.clone(),
                required_label: label.clone(),
                test_cmd: test_cmd.clone(),
                merge_method: (*merge_method).into(),
                status_context: status_context.clone(),
                dry_run: *dry_run,
                state_path: state_path.clone(),
                runner_config: RunnerConfig {
                    forge_bin: forge_bin.clone(),
                    forge_account: account,
                    forge_class: forge_class.clone(),
                    force_local: *local,
                    timeout: Duration::from_secs(*timeout_secs),
                },
                plan_options: MergeQueuePlanOptions {
                    base_ref: Some(base.clone()),
                    include_merge_tree: !*no_merge_tree,
                    ..Default::default()
                },
            };

            let report = run_merge_queue(&cfg, store)?;
            if cli.json {
                let json_line = redact(&serde_json::to_string(&report)?);
                outln!("{json_line}");
            } else {
                outln!(
                    "mq run (dry_run={}): verified={} landed={} failed={} statuses={}",
                    report.dry_run,
                    report.verified_ids.len(),
                    report.landed.len(),
                    report.failed.len(),
                    report.statuses_posted.len()
                );
                for id in &report.verified_ids {
                    outln!("  [PASS] {id}");
                }
                for fail in &report.failed {
                    outln!("  [FAIL] {}: {}", fail.item.id, redact(&fail.reason));
                }
            }
            Ok(())
        }
        MqAction::Status { state_path } => {
            let path = state_path
                .clone()
                .unwrap_or_else(|| QueueState::default_path(&root));
            let state = QueueState::load_if_exists(&path)?;
            if cli.json {
                let val = match state {
                    Some(s) => serde_json::to_value(s)?,
                    None => serde_json::json!({
                        "exists": false,
                        "state_path": path.to_string_lossy(),
                    }),
                };
                outln!("{}", redact(&serde_json::to_string(&val)?));
            } else if let Some(s) = state {
                outln!(
                    "mq status ({}): base={} items={} batches={} statuses={}",
                    path.display(),
                    s.base_ref,
                    s.items.len(),
                    s.batches.len(),
                    s.posted_statuses.len()
                );
                for item in &s.items {
                    outln!("  {} [{:?}]", item.id, item.status);
                }
            } else {
                outln!("mq status: no state file at {}", path.display());
            }
            Ok(())
        }
    }
}
