use devmap_query::ResolutionAvailability;

use crate::cli::Cli;
use crate::output::{emit_truncation, emit_unavailable, open_for_read, WIDEN_BUDGET};

#[derive(clap::Args)]
#[group(id = "GraphIntel")]
pub(crate) struct Args {
    #[arg(short, long, default_value_t = 2000)]
    pub(crate) budget: u32,
    /// Restrict to one graph-intelligence section. All three are reported by default.
    #[arg(long, value_parser = ["god_nodes", "cycles", "hotspots"])]
    pub(crate) kind: Option<String>,
    /// Scope results to a repository-relative file or directory.
    #[arg(long)]
    pub(crate) path: Option<String>,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let store = open_for_read(cli)?;
    let wanted = args
        .kind
        .as_deref()
        .and_then(devmap_query::parse_graph_intel_kind);
    let report = store
        .engine()
        .graph_intel(args.budget, wanted, args.path.as_deref())?;
    if cli.json {
        store.emit_answer(cli, serde_json::to_value(&report)?)?;
    } else {
        emit_graph_intel(&report);
        store.warn_incomplete()?;
    }
    Ok(())
}

fn emit_graph_intel(report: &devmap_query::GraphIntelReport) {
    if let ResolutionAvailability::Unavailable { reason } = &report.god_nodes.resolution {
        emit_unavailable(reason);
        return;
    }
    if !report.god_nodes.items.is_empty() || report.god_nodes.truncated {
        outln!("god_nodes ({}):", report.god_nodes.total);
        for node in &report.god_nodes.items {
            outln!(
                "  {}  degree={} (in={} out={})  lines={} branches={} nesting={}",
                node.id,
                node.degree,
                node.fan_in,
                node.fan_out,
                node.line_span
                    .map_or_else(|| "-".to_string(), |v| v.to_string()),
                node.branch_count
                    .map_or_else(|| "-".to_string(), |v| v.to_string()),
                node.max_nesting
                    .map_or_else(|| "-".to_string(), |v| v.to_string()),
            );
        }
        emit_truncation(
            report.god_nodes.shown,
            report.god_nodes.hidden,
            report.god_nodes.total,
            report.god_nodes.truncated,
            Some(WIDEN_BUDGET),
        );
    }
    if !report.circular_imports.items.is_empty() || report.circular_imports.truncated {
        outln!("circular_imports ({}):", report.circular_imports.total);
        for cycle in &report.circular_imports.items {
            outln!("  [{}] {}", cycle.length, cycle.nodes.join(" -> "));
        }
        emit_truncation(
            report.circular_imports.shown,
            report.circular_imports.hidden,
            report.circular_imports.total,
            report.circular_imports.truncated,
            Some(WIDEN_BUDGET),
        );
    }
    if !report.hotspots_computed && !report.hotspots_unavailable_reason.is_empty() {
        outln!(
            "hotspots: unavailable ({})",
            report.hotspots_unavailable_reason
        );
    } else if !report.hotspots.items.is_empty() || report.hotspots.truncated {
        outln!("hotspots ({}):", report.hotspots.total);
        for h in &report.hotspots.items {
            outln!(
                "  {}  score={:.2} churn={} fan_in={}",
                h.path,
                h.score,
                h.churn,
                h.fan_in,
            );
        }
        emit_truncation(
            report.hotspots.shown,
            report.hotspots.hidden,
            report.hotspots.total,
            report.hotspots.truncated,
            Some(WIDEN_BUDGET),
        );
    }
}
