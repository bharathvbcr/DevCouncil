//! `devmap merge-queue-plan`: plan an N-by-N merge queue across branches/revisions
//! or worktree directories, computing semantic conflicts, merge risk scores,
//! lowest-risk-first ordering, and zero-conflict compatible batches.

use crate::cli::Cli;
use crate::output::{emit_text_footer, open_for_read, ReadStore, TextFooter};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Hard ceiling on `--external-conflicts-file` size (1 MiB).
const MAX_EXTERNAL_CONFLICTS_FILE_BYTES: u64 = 1024 * 1024;
/// Hard ceiling on external conflict pairs accepted in one call.
const MAX_EXTERNAL_CONFLICT_PAIRS: usize = 1024;
/// Hard ceiling on conflicted paths per external conflict pair.
const MAX_EXTERNAL_CONFLICT_PATHS_PER_PAIR: usize = 512;
/// Hard ceiling on individual target/source/path byte length.
const MAX_EXTERNAL_CONFLICT_FIELD_BYTES: usize = 4096;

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
    /// Optional path to a JSON array of ExternalConflictPair objects (e.g. from
    /// `git merge-tree`) to merge into the conflict matrix and compatible batches.
    #[arg(long)]
    pub(crate) external_conflicts_file: Option<PathBuf>,
    /// Exit 0 instead of 2 when the plan is degraded (e.g. missing CSR sidecar).
    #[arg(long, default_value_t = false)]
    pub(crate) allow_degraded: bool,
    /// Skip native `git merge-tree` textual conflict checks (each target against
    /// the base and against each other target, with worktrees snapshotted first)
    /// and run CSR-only semantic planning.
    #[arg(long, default_value_t = false)]
    pub(crate) no_merge_tree: bool,
    /// Treat 1-hop caller/callee adjacency links as hard batch-splitting conflicts
    /// instead of soft ordering advisories.
    #[arg(long, default_value_t = false)]
    pub(crate) block_on_1hop: bool,
    /// Wall-clock planning budget in milliseconds (1 to 300000, default 15000).
    /// The same request over daemon IPC or MCP may ask for at most 25000, because
    /// the daemon stops a query after 30 seconds.
    #[arg(long, default_value_t = devmap_query::DEFAULT_MERGE_QUEUE_BUDGET_MS)]
    pub(crate) budget_ms: u64,
}

fn load_external_conflicts_file(
    path: &Path,
) -> anyhow::Result<Vec<devmap_query::ExternalConflictPair>> {
    let meta = std::fs::metadata(path).map_err(|err| {
        anyhow::anyhow!(
            "failed to stat --external-conflicts-file '{}': {err}",
            path.display()
        )
    })?;
    if !meta.is_file() {
        anyhow::bail!(
            "--external-conflicts-file '{}' must be a regular file",
            path.display()
        );
    }
    if meta.len() > MAX_EXTERNAL_CONFLICTS_FILE_BYTES {
        anyhow::bail!(
            "--external-conflicts-file '{}' exceeds maximum size of {} bytes",
            path.display(),
            MAX_EXTERNAL_CONFLICTS_FILE_BYTES
        );
    }

    let file = std::fs::File::open(path).map_err(|err| {
        anyhow::anyhow!(
            "failed to open --external-conflicts-file '{}': {err}",
            path.display()
        )
    })?;
    let mut raw = Vec::with_capacity(meta.len().min(MAX_EXTERNAL_CONFLICTS_FILE_BYTES) as usize);
    file.take(MAX_EXTERNAL_CONFLICTS_FILE_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|err| {
            anyhow::anyhow!(
                "failed to read --external-conflicts-file '{}': {err}",
                path.display()
            )
        })?;
    if raw.len() as u64 > MAX_EXTERNAL_CONFLICTS_FILE_BYTES {
        anyhow::bail!(
            "--external-conflicts-file '{}' exceeds maximum size of {} bytes",
            path.display(),
            MAX_EXTERNAL_CONFLICTS_FILE_BYTES
        );
    }

    let pairs: Vec<devmap_query::ExternalConflictPair> =
        serde_json::from_slice(&raw).map_err(|err| {
            anyhow::anyhow!(
                "invalid JSON in --external-conflicts-file '{}': expected JSON array of external conflict pairs: {err}",
                path.display()
            )
        })?;

    if pairs.len() > MAX_EXTERNAL_CONFLICT_PAIRS {
        anyhow::bail!(
            "--external-conflicts-file '{}' contains {} pairs (max {})",
            path.display(),
            pairs.len(),
            MAX_EXTERNAL_CONFLICT_PAIRS
        );
    }
    for (idx, pair) in pairs.iter().enumerate() {
        if pair.target_a.trim().is_empty() || pair.target_b.trim().is_empty() {
            anyhow::bail!(
                "--external-conflicts-file '{}' entry {idx} has empty target_a or target_b",
                path.display()
            );
        }
        if pair.target_a.len() > MAX_EXTERNAL_CONFLICT_FIELD_BYTES
            || pair.target_b.len() > MAX_EXTERNAL_CONFLICT_FIELD_BYTES
            || pair.source.len() > MAX_EXTERNAL_CONFLICT_FIELD_BYTES
        {
            anyhow::bail!(
                "--external-conflicts-file '{}' entry {idx} exceeds {MAX_EXTERNAL_CONFLICT_FIELD_BYTES}-byte field limit",
                path.display()
            );
        }
        if pair.paths.len() > MAX_EXTERNAL_CONFLICT_PATHS_PER_PAIR {
            anyhow::bail!(
                "--external-conflicts-file '{}' entry {idx} has {} paths (max {MAX_EXTERNAL_CONFLICT_PATHS_PER_PAIR})",
                path.display(),
                pair.paths.len()
            );
        }
        for p in &pair.paths {
            if p.len() > MAX_EXTERNAL_CONFLICT_FIELD_BYTES {
                anyhow::bail!(
                    "--external-conflicts-file '{}' entry {idx} contains a path exceeding {MAX_EXTERNAL_CONFLICT_FIELD_BYTES} bytes",
                    path.display()
                );
            }
        }
    }

    Ok(pairs)
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let external_conflicts = match &args.external_conflicts_file {
        Some(path) => load_external_conflicts_file(path)?,
        None => Vec::new(),
    };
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
        budget_ms: args.budget_ms,
        include_merge_tree: !args.no_merge_tree,
        block_on_1hop: args.block_on_1hop,
        external_conflicts,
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
        let batch = if t.conflicts_with_base {
            "excluded(base-conflict)".to_string()
        } else if t.merge_unverified {
            "excluded(unverified)".to_string()
        } else {
            t.batch_index.to_string()
        };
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
            batch,
        );
    }
    for unverified in &report.unverified_targets {
        outln!(
            "  [UNVERIFIED] {}: {}",
            unverified.target,
            unverified.reason
        );
    }
    for bc in &report.base_conflicts {
        if bc.paths.is_empty() {
            outln!("  [BASE-CONFLICT] {} <-> base", bc.target);
        } else {
            outln!(
                "  [BASE-CONFLICT] {} <-> base (paths={})",
                bc.target,
                bc.paths.join(", "),
            );
        }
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
