use std::path::PathBuf;

use crate::cli::{default_root_hint, root_parser, Cli};
use crate::commands::routes::{repo_root_for, report_scan_value, scan_budget};
use crate::output::{emit_recovery, emit_walk_incomplete, open_for_read, ReadStore};

#[derive(clap::Args)]
#[group(id = "ApiImpact")]
pub(crate) struct Args {
    /// The route path or `"VERB /path"` id.
    pub(crate) route: String,
    #[arg(default_value_os_t = default_root_hint(), value_parser = root_parser())]
    pub(crate) path: PathBuf,
    #[arg(long, default_value_t = 5_000)]
    pub(crate) max_files: usize,
    #[arg(long, default_value_t = 1 << 20)]
    pub(crate) max_file_bytes: u64,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args {
        route,
        path,
        max_files,
        max_file_bytes,
    } = args;
    let read_store = open_for_read(cli)?;
    let budget = scan_budget(*max_files, *max_file_bytes);
    let root = match &read_store {
        ReadStore::Plain(store) => repo_root_for(store, path)?,
        ReadStore::Stacked(stacked) => stacked.worktree_root().to_path_buf(),
    };
    let impact = read_store.engine().api_impact(&root, &budget, route)?;
    if cli.json {
        read_store.emit_answer(cli, serde_json::to_value(&impact)?)?;
    } else {
        report_api_impact(&impact, cli.verbose);
        read_store.warn_incomplete()?;
    }
    Ok(())
}

fn report_api_impact(impact: &devmap_query::ApiImpactReport, verbose: bool) {
    if !impact.found {
        outln!("No route matched {:?}.", impact.route);
        emit_recovery(impact.recovery.as_ref(), None);
        report_scan_value(&impact.scan);
        if let Some(reason) = impact.walk_incomplete.as_deref() {
            emit_walk_incomplete(reason, verbose);
        }
        return;
    }
    outln!(
        "{} {}",
        impact.verb.as_deref().unwrap_or("ANY"),
        impact.route
    );
    outln!("  risk: {} — {}", impact.risk, impact.risk_reason);
    for consumer in &impact.consumers {
        outln!(
            "  called from {}:{}",
            consumer["path"].as_str().unwrap_or(""),
            consumer["line"].as_u64().unwrap_or(0)
        );
    }
    for mismatch in &impact.shape_mismatches {
        let missing: Vec<&str> = mismatch["missing_in_handler"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|k| k.as_str())
            .collect();
        outln!("  shape: consumers read {}", missing.join(", "));
    }
    report_scan_value(&impact.scan);
    if let Some(reason) = impact.walk_incomplete.as_deref() {
        emit_walk_incomplete(reason, verbose);
    }
}
