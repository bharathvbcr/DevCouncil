use devmap_query::ResolutionAvailability;

use crate::cli::Cli;
use crate::output::{
    emit_recovery, emit_text_footer, emit_truncation, emit_unavailable, emit_walk_incomplete,
    open_for_read, ReadStore, TextFooter, WIDEN_BUDGET,
};

#[derive(clap::Args)]
#[group(id = "Skeleton")]
pub(crate) struct Args {
    /// Repository-relative path, or an absolute path under the indexed root.
    pub(crate) file: String,
    #[arg(short, long, default_value_t = 2000)]
    pub(crate) budget: u32,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args { file, budget } = args;
    let store = open_for_read(cli)?;
    let payload = store.engine().skeleton(file, *budget)?;
    if cli.json {
        store.emit_answer(cli, serde_json::to_value(&payload)?)?;
    } else {
        emit_skeleton(&payload, cli.verbose, &store)?;
    }
    Ok(())
}

/// File signatures without bodies.
fn emit_skeleton(
    report: &devmap_query::SkeletonReport,
    verbose: bool,
    store: &ReadStore,
) -> anyhow::Result<()> {
    use devmap_query::SkeletonPresence;
    if let ResolutionAvailability::Unavailable { reason } = &report.resolution {
        emit_unavailable(reason);
        store.warn_incomplete()?;
        return Ok(());
    }
    match report.presence {
        SkeletonPresence::NotInIndex => {
            outln!("{}: not in the index", report.file);
            emit_recovery(report.recovery.as_ref(), None);
            return emit_text_footer(
                &TextFooter::freshness_and_lane(Some(&report.source_freshness), Some(store)),
                verbose,
            );
        }
        SkeletonPresence::Empty => {
            outln!("{}: indexed, no definitions", report.file);
            if let Some(reason) = report.walk_incomplete.as_deref() {
                emit_walk_incomplete(reason, verbose);
            }
            return emit_text_footer(
                &TextFooter::freshness_and_lane(Some(&report.source_freshness), Some(store)),
                verbose,
            );
        }
        SkeletonPresence::Indexed => {
            outln!("{}: {} definition(s)", report.file, report.total);
        }
    }
    for item in &report.items {
        let sig = item
            .signature
            .as_deref()
            .or(item.signature_note.as_deref())
            .unwrap_or("not extracted");
        // Collapse newlines in the signature so a multi-line declaration does
        // not break the one-row-per-symbol layout the budget counts against.
        let sig_one_line: String = sig
            .chars()
            .map(|ch| if ch == '\n' || ch == '\r' { ' ' } else { ch })
            .collect();
        outln!(
            "  L{}-{}  {}  ({})  {}",
            item.start_line,
            item.end_line,
            item.qualified_name,
            item.kind,
            sig_one_line
        );
    }
    emit_truncation(
        report.shown,
        report.total.saturating_sub(report.shown),
        report.total,
        report.truncated,
        Some(WIDEN_BUDGET),
    );
    if let Some(reason) = report.walk_incomplete.as_deref() {
        emit_walk_incomplete(reason, verbose);
    }
    emit_text_footer(
        &TextFooter::freshness_and_lane(Some(&report.source_freshness), Some(store)),
        verbose,
    )
}
