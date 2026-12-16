use std::path::Path;

use devmap_query::access_report::{
    build_access_report, build_writers_report, AccessReport, WritersReport, DEFAULT_ACCESS_BUDGET,
    DEFAULT_ACCESS_DEPTH, DEFAULT_ACCESS_LIMIT,
};
use devmap_query::Request;

use crate::cli::Cli;
use crate::output::{open_for_read, ReadStore};

#[derive(clap::Args)]
#[group(id = "Access")]
pub(crate) struct Args {
    /// Symbol, field, or repository-relative file path to analyze read/write provenance for.
    pub(crate) target: String,
    /// Maximum traversal depth for inbound access sites.
    #[arg(long, default_value_t = DEFAULT_ACCESS_DEPTH)]
    pub(crate) depth: usize,
    /// Maximum token budget for the underlying graph walk.
    #[arg(short, long, default_value_t = DEFAULT_ACCESS_BUDGET)]
    pub(crate) budget: u32,
    /// Maximum number of access sites to return per list.
    #[arg(short, long, default_value_t = DEFAULT_ACCESS_LIMIT)]
    pub(crate) limit: usize,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let store = open_for_read(cli)?;
    let report = compute_access(
        &store,
        &cli.root_hint(),
        &args.target,
        args.depth,
        args.budget,
        args.limit,
    )?;
    if cli.json {
        store.emit_answer(cli, report.to_json())?;
    } else {
        emit_access_text(&report);
        store.warn_incomplete()?;
    }
    Ok(())
}

pub(crate) fn compute_access(
    store: &ReadStore,
    repo_root: &Path,
    target: &str,
    depth: usize,
    budget: u32,
    limit: usize,
) -> anyhow::Result<AccessReport> {
    let engine = store.engine();
    let req = Request {
        query: target.to_string(),
        token_budget: budget,
        min_confidence: 0.0,
        max_depth: depth,
    };
    let resp = engine.impact(req)?;
    let scan_root = match store {
        ReadStore::Plain(_) => repo_root,
        ReadStore::Stacked(stacked) => stacked.worktree_root(),
    };
    Ok(build_access_report(
        &resp,
        Some(scan_root),
        None,
        target,
        limit,
    ))
}

pub(crate) fn compute_writers(
    store: &ReadStore,
    repo_root: &Path,
    target: &str,
    depth: usize,
    budget: u32,
    limit: usize,
) -> anyhow::Result<WritersReport> {
    let engine = store.engine();
    let req = Request {
        query: target.to_string(),
        token_budget: budget,
        min_confidence: 0.0,
        max_depth: depth,
    };
    let resp = engine.impact(req)?;
    let scan_root = match store {
        ReadStore::Plain(_) => repo_root,
        ReadStore::Stacked(stacked) => stacked.worktree_root(),
    };
    Ok(build_writers_report(
        &resp,
        Some(scan_root),
        None,
        target,
        limit,
    ))
}

fn emit_access_text(report: &AccessReport) {
    outln!(
        "access {}: {} read(s), {} write(s), {} writer(s)",
        report.target,
        report.read_count,
        report.write_count,
        report.writer_count
    );
    for site in &report.writes {
        outln!("  write  {}  {}", site.file_path, site.symbol);
    }
    for site in &report.reads {
        outln!("  read   {}  {}", site.file_path, site.symbol);
    }
    if report.truncated {
        outln!(
            "  truncated: showing {} of {} ({} hidden)",
            report.shown,
            report.total,
            report.hidden
        );
    }
    if let Some(reason) = &report.walk_incomplete {
        outln!("  walk_incomplete: {reason}");
    }
    if report.unrecorded_sites > 0 {
        outln!("  unrecorded_sites: {}", report.unrecorded_sites);
    }
}
