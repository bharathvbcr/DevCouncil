use std::path::PathBuf;

use crate::cli::{default_root_hint, root_parser, Cli};
use crate::commands::routes::{repo_root_for, report_scan, scan_budget};
use crate::output::{emit_recovery_json, emit_text_footer, open_for_read, ReadStore, TextFooter};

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
    let impact = match &read_store {
        ReadStore::Plain(store) => {
            let root = repo_root_for(store, path)?;
            devmap_query::api_routes::api_impact_from_store(&root, store, &budget, route)?
        }
        ReadStore::Stacked(stacked) => {
            let root = stacked.worktree_root().to_path_buf();
            let graph = devmap_query::graph_core_for_stacked(stacked)?;
            let mut impact = devmap_query::api_routes::api_impact(&root, &graph, &budget, route);
            let mut extra = devmap_query::HonestySummary::default();
            if let Some(reason) = stacked.incompleteness_reason()? {
                extra.push_coverage_gap(devmap_query::HonestyCategory::Overlay, None, reason);
            }
            devmap_query::api_routes::attach_route_honesty(
                &mut impact,
                read_store.source_freshness(),
                extra,
            );
            impact
        }
    };
    if cli.json {
        read_store.emit_answer(cli, impact)?;
    } else {
        report_api_impact(&impact);
        emit_text_footer(
            &TextFooter::freshness_and_lane(None, Some(&read_store)),
            cli.verbose,
        )?;
    }
    Ok(())
}

fn report_api_impact(impact: &serde_json::Value) {
    if impact["found"] != serde_json::json!(true) {
        outln!(
            "No route matched {:?}.",
            impact["route"].as_str().unwrap_or("")
        );
        emit_recovery_json(&impact["recovery"]);
        report_scan(impact);
        return;
    }
    outln!(
        "{} {}",
        impact["verb"].as_str().unwrap_or("ANY"),
        impact["route"].as_str().unwrap_or("")
    );
    outln!(
        "  risk: {} — {}",
        impact["risk"].as_str().unwrap_or("unknown"),
        impact["risk_reason"].as_str().unwrap_or("")
    );
    for consumer in impact["consumers"].as_array().into_iter().flatten() {
        outln!(
            "  called from {}:{}",
            consumer["path"].as_str().unwrap_or(""),
            consumer["line"].as_u64().unwrap_or(0)
        );
    }
    for mismatch in impact["shape_mismatches"].as_array().into_iter().flatten() {
        let missing: Vec<&str> = mismatch["missing_in_handler"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|k| k.as_str())
            .collect();
        outln!("  shape: consumers read {}", missing.join(", "));
    }
    report_scan(impact);
}
