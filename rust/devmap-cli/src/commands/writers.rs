use crate::cli::Cli;
use crate::commands::access::{compute_writers, WritersReport};
use crate::output::{emit_store_answer, open_for_read, ReadStore};

#[derive(clap::Args)]
#[group(id = "Writers")]
pub(crate) struct Args {
    /// Symbol, field, global, or repository-relative file path to find writers for.
    pub(crate) target: String,
    /// Maximum traversal depth for inbound writer sites.
    #[arg(long, default_value_t = 2)]
    pub(crate) depth: usize,
    /// Maximum token budget for the underlying graph walk.
    #[arg(short, long, default_value_t = 2000)]
    pub(crate) budget: u32,
    /// Maximum number of writer sites to return.
    #[arg(short, long, default_value_t = 50)]
    pub(crate) limit: usize,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let store = open_for_read(cli)?;
    let report = compute_writers(&store, &args.target, args.limit)?;
    if cli.json {
        let opened = match &store {
            ReadStore::Plain(s) => s.as_ref(),
            ReadStore::Stacked(stacked) => stacked.base_store(),
        };
        emit_store_answer(cli, opened, report.to_json())?;
    } else {
        emit_writers_text(&report);
        store.warn_incomplete()?;
    }
    Ok(())
}

fn emit_writers_text(report: &WritersReport) {
    outln!(
        "writers {}: {} writer(s)",
        report.target,
        report.writer_count
    );
    for site in &report.writers {
        outln!(
            "  {:<10}  {}  {}",
            site.access_kind,
            site.file_path,
            site.symbol
        );
    }
    if report.truncated {
        outln!(
            "  truncated: showing {} of {} ({} hidden)",
            report.shown,
            report.total,
            report.hidden
        );
    }
    if report.truncated_files > 0 {
        outln!(
            "  hydration: hydrated {} file(s), skipped {} file(s)",
            report.hydrated_files,
            report.truncated_files
        );
    }
    if report.walk_incomplete {
        if let Some(reason) = &report.walk_incomplete_reason {
            outln!("  walk_incomplete: {reason}");
        } else {
            outln!("  walk_incomplete: true");
        }
    }
    if report.unrecorded_sites > 0 {
        outln!("  unrecorded_sites: {}", report.unrecorded_sites);
    }
}
