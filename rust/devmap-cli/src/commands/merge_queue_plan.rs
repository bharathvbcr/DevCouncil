//! `devmap merge-queue-plan`: plan an N-by-N merge queue across branches/revisions
//! or worktree directories, computing semantic conflicts, merge risk scores,
//! lowest-risk-first ordering, and zero-conflict compatible batches.

use crate::cli::Cli;
use crate::output::{emit_text_footer, open_for_read, ReadStore, TextFooter};

/// Sentinel error carrying a structured non-zero exit code (`1` for conflicts,
/// `2` for degraded) after the report has already been emitted to stdout.
#[derive(Debug)]
pub(crate) struct MergeQueuePlanExit(pub(crate) u8);

impl std::fmt::Display for MergeQueuePlanExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            1 => write!(f, "merge-queue conflicts detected"),
            2 => write!(f, "merge-queue plan degraded"),
            code => write!(f, "merge-queue-plan exited with code {code}"),
        }
    }
}

impl std::error::Error for MergeQueuePlanExit {}

#[derive(clap::Args)]
#[group(id = "MergeQueuePlan")]
pub(crate) struct Args {
    /// Git branch/revision names or worktree directory paths to plan (1 to 32).
    #[arg(required = true)]
    pub(crate) targets: Vec<String>,
    /// Optional base commit or ref to compute merge-bases against (defaults to
    /// the indexed generation's HEAD SHA).
    #[arg(long)]
    pub(crate) base_ref: Option<String>,
    /// Maximum symbol diagnostic entries returned per conflict edge category.
    #[arg(long, default_value_t = devmap_query::DEFAULT_MERGE_QUEUE_DIAGNOSTICS_LIMIT)]
    pub(crate) limit: usize,
    /// Maximum targets analyzed in one call (capped at 32).
    #[arg(long, default_value_t = devmap_query::DEFAULT_MERGE_QUEUE_MAX_TARGETS)]
    pub(crate) max_targets: usize,
    /// Exit 0 instead of 2 when the plan is degraded (e.g. missing CSR sidecar).
    #[arg(long, default_value_t = false)]
    pub(crate) allow_degraded: bool,
    /// Skip native `git merge-tree` textual conflict checks and run CSR-only semantic planning.
    #[arg(long, default_value_t = false)]
    pub(crate) no_merge_tree: bool,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let opened = open_for_read(cli)?;
    let (store, stacked) = match &opened {
        ReadStore::Plain(s) => (s.as_ref(), None),
        ReadStore::Stacked(st) => (st.base_store(), Some(st.as_ref())),
    };
    let root = opened.repo_root(&cli.root_hint())?;
    let opts = devmap_query::MergeQueuePlanOptions {
        base_ref: args.base_ref.clone(),
        limit: args.limit,
        max_targets: args.max_targets,
        include_merge_tree: !args.no_merge_tree,
        ..Default::default()
    };
    let engine = devmap_query::StoreQueryEngine::new(store).with_stacked(stacked);
    let report = engine.merge_queue_plan(&root, &args.targets, &opts)?;

    if cli.json {
        opened.emit_answer(cli, serde_json::to_value(&report)?)?;
    } else {
        emit_human(&report);
        emit_text_footer(
            &TextFooter::freshness_and_lane(None, Some(&opened)),
            cli.verbose,
        )?;
    }

    match report.status.as_str() {
        "clean" => Ok(()),
        "conflicts" => Err(MergeQueuePlanExit(1).into()),
        "degraded" => {
            if args.allow_degraded {
                Ok(())
            } else {
                Err(MergeQueuePlanExit(2).into())
            }
        }
        _ => Err(MergeQueuePlanExit(2).into()),
    }
}

fn emit_human(report: &devmap_query::MergeQueuePlanReport) {
    outln!(
        "merge-queue-plan ({}/{} targets): status={} verified={}",
        report.targets_analyzed,
        report.targets_requested,
        report.status,
        report.verified,
    );
    if let Some(reason) = &report.degraded_reason {
        outln!("  degraded: {reason}");
    }
    if let Some(note) = &report.diagnostic_note {
        outln!("  note: {note}");
    }
    for t in &report.targets {
        outln!(
            "  #{} {} risk={} ({}) blast={} conflicts={} symbols={} hot={} batch={}",
            t.rank,
            t.target,
            t.risk_score,
            t.risk_tier,
            t.blast_radius,
            t.conflict_degree,
            t.touched_symbols,
            t.hot_file_overlap,
            t.batch_index,
        );
    }
    for edge in &report.conflict_matrix {
        if edge.merge_tree_paths.is_empty() {
            outln!(
                "  [CONFLICT:{}] {} <-> {} (direct={} add_add={} 1hop={} merge_tree={})",
                edge.relation,
                edge.target_a,
                edge.target_b,
                edge.direct_symbol_overlap,
                edge.path_add_add_collisions,
                edge.caller_callee_links,
                edge.git_merge_tree_conflict,
            );
        } else {
            outln!(
                "  [CONFLICT:{}] {} <-> {} (direct={} add_add={} 1hop={} merge_tree={} paths={})",
                edge.relation,
                edge.target_a,
                edge.target_b,
                edge.direct_symbol_overlap,
                edge.path_add_add_collisions,
                edge.caller_callee_links,
                edge.git_merge_tree_conflict,
                edge.merge_tree_paths.join(", "),
            );
        }
    }
    for batch in &report.compatible_batches {
        outln!(
            "  [BATCH {}] {} (max_risk={})",
            batch.batch_index,
            batch.targets.join(", "),
            batch.max_risk_score,
        );
    }
}
