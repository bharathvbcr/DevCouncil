//! `smq`: Local-first Semantic Merge Queue CLI.

use clap::{Parser, Subcommand, ValueEnum};
use smq::devmap::DevmapClient;
use smq::github::{GitHubClient, MergeMethod, DEFAULT_GITHUB_API_BASE, DEFAULT_STATUS_CONTEXT};
use smq::orchestrator::{plan_queue, run_queue, RunConfig};
use smq::redact::redact_text;
use smq::runner::HybridRunner;
use smq::state::StateStore;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser, Debug)]
#[command(
    name = "smq",
    version,
    about = "Local-first Semantic Merge Queue CLI over devmap and forge-sched IPC"
)]
struct Cli {
    /// Emit machine-readable JSON on stdout.
    #[arg(long, global = true, default_value_t = false)]
    json: bool,

    /// Path to the local git repository root (defaults to current working directory).
    #[arg(long, global = true)]
    root: Option<PathBuf>,

    /// Directory for atomic local queue state persistence (defaults to <root>/.smq).
    #[arg(long, global = true)]
    state_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Plan compatible PR/branch merge batches without mutating GitHub or the caller checkout.
    Plan(PlanArgs),
    /// Execute speculative merge verification, bisection, landing, and Commit Status reporting.
    Run(RunArgs),
    /// Display the persisted local queue state from the most recent run.
    Status,
}

#[derive(clap::Args, Debug)]
struct PlanArgs {
    /// GitHub repository in `owner/repo` format (for polling ready PRs).
    #[arg(long)]
    repo: Option<String>,

    /// Base branch or ref to plan against.
    #[arg(long, default_value = "main")]
    base: String,

    /// Optional local branch/revision targets for offline planning.
    #[arg(long = "target", value_name = "REF")]
    targets: Vec<String>,

    /// Optional GitHub label filter when polling ready PRs.
    #[arg(long)]
    label: Option<String>,

    /// Path to `devmap` binary.
    #[arg(long, default_value = "devmap")]
    devmap_bin: PathBuf,

    /// GitHub REST API base URL (HTTPS required except localhost/127.0.0.1 for tests).
    #[arg(long, default_value = DEFAULT_GITHUB_API_BASE)]
    github_api_base: String,
}

#[derive(clap::Args, Debug)]
struct RunArgs {
    /// GitHub repository in `owner/repo` format.
    #[arg(long)]
    repo: Option<String>,

    /// Base branch or ref to merge into.
    #[arg(long, default_value = "main")]
    base: String,

    /// Optional local branch/revision targets for offline/dry runs.
    #[arg(long = "target", value_name = "REF")]
    targets: Vec<String>,

    /// Optional GitHub label filter when polling ready PRs.
    #[arg(long)]
    label: Option<String>,

    /// Run planning, speculative merges, and tests without mutating GitHub state.
    #[arg(long, default_value_t = false)]
    dry_run: bool,

    /// Force local test execution instead of submitting bundles to `forge-sched`.
    #[arg(long, default_value_t = false)]
    local: bool,

    /// Landing strategy for passing PRs (`squash` or `ff`; force-push is never allowed).
    #[arg(long, value_enum, default_value_t = CliMergeMethod::Squash)]
    merge_method: CliMergeMethod,

    /// Shell test command executed on Forge or locally inside the quarantined worktree.
    /// Supports `{tests}` placeholder and `SMQ_AFFECTED_TESTS` env var.
    #[arg(long, default_value = "cargo test")]
    test_cmd: String,

    /// Consolidated GitHub Commit Status context posted per PR head SHA.
    #[arg(long, default_value = DEFAULT_STATUS_CONTEXT)]
    status_context: String,

    /// Path to `devmap` binary.
    #[arg(long, default_value = "devmap")]
    devmap_bin: PathBuf,

    /// Path to `forge-sched` binary.
    #[arg(long, default_value = "forge-sched")]
    forge_bin: PathBuf,

    /// GitHub REST API base URL (HTTPS required except localhost/127.0.0.1 for tests).
    #[arg(long, default_value = DEFAULT_GITHUB_API_BASE)]
    github_api_base: String,
}

#[derive(ValueEnum, Debug, Clone, Copy)]
enum CliMergeMethod {
    Squash,
    Ff,
}

impl From<CliMergeMethod> for MergeMethod {
    fn from(m: CliMergeMethod) -> Self {
        match m {
            CliMergeMethod::Squash => MergeMethod::Squash,
            CliMergeMethod::Ff => MergeMethod::FastForward,
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let env_secrets: Vec<String> = ["SMQ_GITHUB_TOKEN", "GITHUB_TOKEN"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .filter(|v| !v.is_empty())
        .collect();
    let secret_refs: Vec<&str> = env_secrets.iter().map(String::as_str).collect();

    if let Err(err) = dispatch(cli) {
        let redacted = redact_text(&format!("{err:#}"), &secret_refs);
        eprintln!("smq error: {redacted}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn dispatch(cli: Cli) -> anyhow::Result<()> {
    let repo_root = match cli.root {
        Some(p) => p,
        None => std::env::current_dir()?,
    };
    let state_dir = cli.state_dir.unwrap_or_else(|| repo_root.join(".smq"));

    match cli.command {
        Commands::Plan(args) => {
            let devmap = DevmapClient::new(&args.devmap_bin);
            let github = if args.targets.is_empty() && args.repo.is_some() {
                Some(GitHubClient::from_env(&args.github_api_base)?)
            } else {
                None
            };
            let cfg = RunConfig {
                repo_root,
                repo_slug: args.repo,
                base_ref: args.base,
                dry_run: true,
                merge_method: MergeMethod::Squash,
                status_context: DEFAULT_STATUS_CONTEXT.to_string(),
                test_cmd: String::new(),
                required_label: args.label,
                state_dir,
            };

            let plan = plan_queue(&cfg, &args.targets, &devmap, github.as_ref())?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&plan)?);
            } else {
                println!(
                    "smq plan (base={}, source={:?}, targets={}, batches={})",
                    plan.base_ref,
                    plan.plan_source,
                    plan.targets.len(),
                    plan.compatible_batches.len()
                );
                if let Some(reason) = &plan.fallback_reason {
                    println!("  fallback: {reason}");
                }
                for batch in &plan.compatible_batches {
                    println!(
                        "  [batch {}] {}",
                        batch.batch_index,
                        batch.targets.join(", ")
                    );
                }
            }
            Ok(())
        }
        Commands::Run(args) => {
            let devmap = DevmapClient::new(&args.devmap_bin);
            let runner = HybridRunner::new(&args.forge_bin, args.local);
            let need_github = args.repo.is_some() && (args.targets.is_empty() || !args.dry_run);
            let github = if need_github {
                Some(GitHubClient::from_env(&args.github_api_base)?)
            } else {
                None
            };

            let cfg = RunConfig {
                repo_root,
                repo_slug: args.repo,
                base_ref: args.base,
                dry_run: args.dry_run,
                merge_method: args.merge_method.into(),
                status_context: args.status_context,
                test_cmd: args.test_cmd,
                required_label: args.label,
                state_dir,
            };

            let state = run_queue(&cfg, &args.targets, &devmap, &runner, github.as_ref())?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&state)?);
            } else {
                println!(
                    "smq run {} (phase={:?}, dry_run={}, source={:?})",
                    state.run_id, state.phase, state.dry_run, state.plan_source
                );
                for t in &state.targets {
                    println!(
                        "  - {}: {:?} (status_posted={})",
                        t.target, t.outcome, t.status_posted
                    );
                }
            }
            Ok(())
        }
        Commands::Status => {
            let store = StateStore::new(&state_dir);
            match store.load()? {
                None => {
                    if cli.json {
                        println!("null");
                    } else {
                        println!(
                            "smq status: no state recorded at {}",
                            store.path().display()
                        );
                    }
                }
                Some(state) => {
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&state)?);
                    } else {
                        println!(
                            "smq status: run={} phase={:?} base={} dry_run={} batches={} targets={}",
                            state.run_id,
                            state.phase,
                            state.base_ref,
                            state.dry_run,
                            state.batches.len(),
                            state.targets.len()
                        );
                        for t in &state.targets {
                            println!(
                                "  - {}: {:?} (status_posted={})",
                                t.target, t.outcome, t.status_posted
                            );
                        }
                    }
                }
            }
            Ok(())
        }
    }
}
