use anyhow::bail;
use devmap_query::access_report::{
    AccessReport, WritersReport, DEFAULT_ACCESS_BUDGET, DEFAULT_ACCESS_DEPTH, DEFAULT_ACCESS_LIMIT,
    MAX_ACCESS_BATCH_TARGETS,
};

use crate::cli::Cli;
use crate::output::{open_for_read, ReadStore};

#[derive(clap::Args)]
#[group(id = "Access")]
pub(crate) struct Args {
    /// Symbol(s), field(s), or repository-relative file path(s) to analyze read/write provenance for (1..=32).
    #[arg(required = true, num_args = 1..)]
    pub(crate) targets: Vec<String>,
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
    if args.targets.is_empty() || args.targets.len() > MAX_ACCESS_BATCH_TARGETS {
        bail!(
            "access expects 1..={} target(s), got {}",
            MAX_ACCESS_BATCH_TARGETS,
            args.targets.len()
        );
    }
    let store = open_for_read(cli)?;
    if args.targets.len() == 1 {
        let report = compute_access(
            &store,
            &args.targets[0],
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
        return Ok(());
    }

    let mut reports = Vec::with_capacity(args.targets.len());
    for target in &args.targets {
        reports.push(compute_access(
            &store,
            target,
            args.depth,
            args.budget,
            args.limit,
        )?);
    }
    if cli.json {
        let index_state = reports[0].index_state;
        let recovery_action = reports
            .iter()
            .find_map(|r| r.recovery_action.as_ref())
            .cloned();
        let results_json: Vec<serde_json::Value> =
            reports.iter().map(AccessReport::to_json).collect();
        let mut payload = serde_json::json!({
            "index_state": index_state,
            "targets": args.targets,
            "results": results_json,
        });
        if let (Some(map), Some(action)) = (payload.as_object_mut(), recovery_action) {
            map.insert("recovery_action".into(), serde_json::json!(action));
        }
        store.emit_answer(cli, payload)?;
    } else {
        for report in &reports {
            emit_access_text(report);
        }
        store.warn_incomplete()?;
    }
    Ok(())
}

pub(crate) fn compute_access(
    store: &ReadStore,
    target: &str,
    depth: usize,
    budget: u32,
    limit: usize,
) -> anyhow::Result<AccessReport> {
    store.engine().access_report(target, depth, budget, limit)
}

pub(crate) fn compute_writers(
    store: &ReadStore,
    target: &str,
    depth: usize,
    budget: u32,
    limit: usize,
) -> anyhow::Result<WritersReport> {
    store.engine().writers_report(target, depth, budget, limit)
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
        outln!(
            "  {:<10}  {}  {}",
            site.access_kind,
            site.file_path,
            site.symbol
        );
    }
    for site in &report.reads {
        outln!(
            "  {:<10}  {}  {}",
            site.access_kind,
            site.file_path,
            site.symbol
        );
    }
    for site in &report.unrecorded {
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
    if let Some(reason) = &report.walk_incomplete {
        outln!("  walk_incomplete: {reason}");
    }
    if report.unrecorded_sites > 0 {
        outln!("  unrecorded_sites: {}", report.unrecorded_sites);
    }
}
