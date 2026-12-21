use devmap_query::ResolutionAvailability;

use crate::cli::Cli;
use crate::output::{
    emit_honesty_summary, emit_text_footer, emit_truncation, emit_unavailable, open_for_read,
    ReadStore, TextFooter, WIDEN_BUDGET,
};

#[derive(clap::Args)]
#[group(id = "Intel")]
pub(crate) struct Args {
    #[arg(short, long, default_value_t = 2000)]
    pub(crate) budget: u32,
    /// Restrict to one intelligence section. All three are reported by default.
    #[arg(long, value_parser = ["god_nodes", "circular_imports", "hotspots"])]
    pub(crate) kind: Option<String>,
    /// Narrow the report to a repository-relative file or directory.
    #[arg(long)]
    pub(crate) path: Option<String>,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args { budget, kind, path } = args;
    let store = open_for_read(cli)?;
    let wanted = kind
        .as_deref()
        .and_then(devmap_query::parse_graph_intel_kind);
    let report = store
        .engine()
        .graph_intel(*budget, wanted, path.as_deref())?;
    if cli.json {
        store.emit_answer(cli, serde_json::to_value(&report)?)?;
    } else {
        emit_intel(&report, cli.verbose, &store)?;
    }
    Ok(())
}

fn emit_intel(
    report: &devmap_query::GraphIntelReport,
    verbose: bool,
    store: &ReadStore,
) -> anyhow::Result<()> {
    if let ResolutionAvailability::Unavailable { reason } = &report.god_nodes.resolution {
        emit_unavailable(reason);
        store.warn_incomplete()?;
        return Ok(());
    }
    if !report.god_nodes.items.is_empty() {
        outln!("god nodes:");
        for node in &report.god_nodes.items {
            let size = match (node.body_nodes, node.byte_span) {
                (Some(nodes), Some(bytes)) => format!(" ({nodes} nodes, {bytes} bytes)"),
                (None, Some(bytes)) => format!(" ({bytes} bytes)"),
                _ => String::new(),
            };
            outln!(
                "  {}  degree={} (in={}, out={}){size}",
                node.id,
                node.degree,
                node.fan_in,
                node.fan_out,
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
    if !report.circular_imports.items.is_empty() {
        outln!("circular imports:");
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
    if !report.hotspots.items.is_empty() {
        outln!("hotspots:");
        for hotspot in &report.hotspots.items {
            outln!(
                "  {}  score={:.2}  churn={}  fan_in={} (calls={})",
                hotspot.path,
                hotspot.score,
                hotspot.churn,
                hotspot.fan_in,
                hotspot.call_fan_in,
            );
        }
        emit_truncation(
            report.hotspots.shown,
            report.hotspots.hidden,
            report.hotspots.total,
            report.hotspots.truncated,
            Some(WIDEN_BUDGET),
        );
    } else if !report.hotspots_computed {
        outln!(
            "hotspots: unavailable ({})",
            report.hotspots_unavailable_reason
        );
    }
    if let Some(warning) = intel_churn_warning(report) {
        outln!("{warning}");
    }
    emit_honesty_summary(&report.completeness.honesty, verbose);
    emit_text_footer(
        &TextFooter::freshness_and_lane(Some(&report.completeness.source_freshness), Some(store)),
        verbose,
    )
}

fn intel_churn_warning(report: &devmap_query::GraphIntelReport) -> Option<&'static str> {
    if report.hotspots_computed && report.hotspots_churn_truncated {
        Some("churn: truncated history window (counts are a lower bound)")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::intel_churn_warning;

    #[test]
    fn intel_churn_warning_matches_bloat_when_hotspots_churn_is_truncated() {
        let store = devmap_store::Store::open_in_memory().expect("in-memory store");
        let engine = devmap_query::StoreQueryEngine::new(&store);
        let mut report = engine.graph_intel(2000, None, None).expect("graph_intel");

        assert_eq!(intel_churn_warning(&report), None);

        report.hotspots_computed = true;
        report.hotspots_churn_truncated = false;
        assert_eq!(intel_churn_warning(&report), None);

        report.hotspots_churn_truncated = true;
        assert_eq!(
            intel_churn_warning(&report),
            Some("churn: truncated history window (counts are a lower bound)")
        );
    }
}
