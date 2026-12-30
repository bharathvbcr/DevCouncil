use std::path::PathBuf;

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
    #[arg(required = true, num_args = 1..)]
    pub(crate) targets: Vec<String>,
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
    let mut report = store.engine().affected_tests_with_cursor(
        targets,
        *budget,
        *min_confidence,
        *depth,
        parsed_cursor.as_ref(),
    )?;
    match &store {
        ReadStore::Plain(plain) => {
            // `--db` can name another directory's store, so where this command
            // runs says nothing about where its sources are.
            let recorded = plain.latest_generation_repo_root()?.map(PathBuf::from);
            let root = match (&cli.root, recorded) {
                (None, Some(recorded)) => recorded,
                _ => std::path::absolute(cli.root_hint())
                    .unwrap_or_else(|_| cli.root_hint().to_path_buf()),
            };
            dc_regress_store::widen_affected_tests_report(
                plain,
                None,
                &root,
                *budget,
                *depth,
                *min_confidence,
                &mut report,
            );
        }
        ReadStore::Stacked(stacked) => {
            dc_regress_store::widen_affected_tests_report(
                stacked.base_store(),
                Some(stacked),
                stacked.worktree_root(),
                *budget,
                *depth,
                *min_confidence,
                &mut report,
            );
        }
    }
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
    if let ResolutionAvailability::Unavailable { reason } = &report.tests.resolution {
        emit_unavailable(reason);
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
    emit_blast_radius(&report.blast_radius, verbose);
    emit_completeness_footer(report, store, verbose)
}
