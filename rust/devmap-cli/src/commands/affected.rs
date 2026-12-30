use devmap_query::ResolutionAvailability;

use crate::cli::Cli;
use crate::commands::BlastCursorArgs;
use crate::daemon_client::{try_query, DaemonQueryOutcome};
use crate::output::{
    emit_blast_radius, emit_completeness_footer, emit_daemon_answer, emit_truncation,
    emit_unavailable, emit_walk_incomplete, open_for_read, ReadStore, WIDEN_BUDGET,
};

#[derive(clap::Args)]
#[group(id = "Affected")]
pub(crate) struct Args {
    #[arg(num_args = 0..)]
    pub(crate) targets: Vec<String>,
    /// Diff from this base git revision instead of naming explicit targets.
    #[arg(long)]
    pub(crate) since: Option<String>,
    /// Post-image git revision for `--since` (defaults to `HEAD`, without requiring it to be indexed).
    #[arg(long, requires = "since")]
    pub(crate) until: Option<String>,
    /// Plan runnable test commands (`cargo test -p`, `go test`, JS/TS) and fail-closed full-suite fallback.
    #[arg(long, default_value_t = false)]
    pub(crate) plan: bool,
    #[arg(short, long, default_value_t = devmap_query::Budget::AFFECTED)]
    pub(crate) budget: u32,
    #[arg(long, default_value_t = 3)]
    pub(crate) depth: usize,
    #[arg(long, default_value_t = 0.0)]
    pub(crate) min_confidence: f32,
    #[command(flatten)]
    pub(crate) cursor: BlastCursorArgs,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args {
        targets,
        since,
        until,
        plan,
        budget,
        depth,
        min_confidence,
        cursor,
    } = args;
    let parsed_cursor = cursor.parse().map_err(anyhow::Error::msg)?;
    match try_query(
        cli,
        serde_json::json!({
            "version": devmap_serve::PROTOCOL_VERSION,
            "cmd": "affected",
            "targets": targets,
            "since": since,
            "until": until,
            "plan": *plan,
            "budget": *budget,
            "depth": *depth,
            "min_confidence": *min_confidence,
            "cursor": parsed_cursor,
        }),
    ) {
        DaemonQueryOutcome::Answered(value) => {
            if cli.json {
                emit_daemon_answer(cli, &cli.db(), value)?;
                return Ok(());
            }
            if let Ok(report) = serde_json::from_value::<devmap_query::AffectedTestsReport>(value) {
                emit_affected(&report, cli.verbose, None)?;
                return Ok(());
            }
        }
        DaemonQueryOutcome::Rejected(err) => return Err(err),
        DaemonQueryOutcome::Fallback => {}
    }
    let store = open_for_read(cli)?;
    let repo_root = match &store {
        ReadStore::Plain(_) => Some(
            std::path::absolute(cli.root_hint()).unwrap_or_else(|_| cli.root_hint().to_path_buf()),
        ),
        ReadStore::Stacked(stacked) => Some(stacked.worktree_root().to_path_buf()),
    };
    let report =
        store
            .engine()
            .affected_tests_with_options(&devmap_query::AffectedQueryOptions {
                targets: targets.clone(),
                since: since.clone(),
                until: until.clone(),
                plan: *plan,
                token_budget: *budget,
                min_confidence: *min_confidence,
                max_depth: *depth,
                cursor: parsed_cursor,
                repo_root,
            })?;
    if cli.json {
        store.emit_answer(cli, serde_json::to_value(&report)?)?;
    } else {
        emit_affected(&report, cli.verbose, Some(&store))?;
    }
    Ok(())
}

fn emit_affected(
    report: &devmap_query::AffectedTestsReport,
    verbose: bool,
    store: Option<&ReadStore>,
) -> anyhow::Result<()> {
    if report.full_suite_required == Some(true) {
        if let Some(reasons) = &report.full_suite_reasons {
            outln!("Full test suite required: {}", reasons.join("; "));
        } else {
            outln!("Full test suite required.");
        }
    }
    if let ResolutionAvailability::Unavailable { reason } = &report.tests.resolution {
        emit_unavailable(reason);
        if let Some(commands) = &report.commands {
            if !commands.is_empty() {
                emit_planned_commands(commands);
            }
        }
        if let Some(store) = store {
            store.warn_incomplete()?;
        }
        return Ok(());
    }
    for test in &report.tests.items {
        outln!(
            "{}  depth {}  {} reached symbol(s)",
            test.path,
            test.depth,
            test.reached_symbols
        );
    }
    emit_truncation(
        report.tests.shown,
        report.tests.hidden,
        report.tests.total,
        report.tests.truncated,
        Some(WIDEN_BUDGET),
    );
    if let Some(reason) = &report.tests.walk_incomplete {
        emit_walk_incomplete(reason, verbose);
    }
    if let Some(commands) = &report.commands {
        if !commands.is_empty() {
            emit_planned_commands(commands);
        }
    }
    emit_blast_radius(&report.blast_radius, verbose);
    emit_completeness_footer(report, store, verbose)
}

fn emit_planned_commands(commands: &[devmap_query::PlannedTestCommand]) {
    outln!("Planned test commands:");
    for cmd in commands {
        outln!("  [{} @ {}] {}", cmd.kind, cmd.work_dir, cmd.argv.join(" "));
    }
}
