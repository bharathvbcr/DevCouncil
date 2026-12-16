use devmap_query::{ArchitectureQuery, ArchitectureReport, ResolutionAvailability};

use crate::cli::Cli;
use crate::output::{
    emit_text_footer, emit_truncation, emit_unavailable, open_for_read, ReadStore, TextFooter,
    WIDEN_BUDGET,
};

#[derive(clap::Args)]
#[group(id = "Architecture")]
pub(crate) struct Args {
    /// Restrict to one subsystem id or directory prefix (e.g. `rust/devmap-store`).
    #[arg(long)]
    pub(crate) subsystem: Option<String>,
    /// Restrict to one architectural layer (e.g. `ui`, `cli`, `api`, `service`, `core`, `data`, `infra`, `tests`).
    #[arg(long)]
    pub(crate) layer: Option<String>,
    /// Maximum directory hierarchy depth to include (0 = top-level areas).
    #[arg(long)]
    pub(crate) depth: Option<u32>,
    #[arg(short, long, default_value_t = 2000)]
    pub(crate) budget: u32,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let store = open_for_read(cli)?;
    let query = ArchitectureQuery {
        subsystem: args.subsystem.clone(),
        layer: args.layer.clone(),
        depth: args.depth,
        budget: args.budget,
    };
    let report = store.engine().architecture(&query)?;
    if cli.json {
        store.emit_answer(cli, serde_json::to_value(&report)?)?;
    } else {
        emit_architecture(&report, cli.verbose, &store)?;
    }
    Ok(())
}

fn emit_architecture(
    report: &ArchitectureReport,
    verbose: bool,
    store: &ReadStore,
) -> anyhow::Result<()> {
    if let ResolutionAvailability::Unavailable { reason } = &report.resolution {
        emit_unavailable(reason);
        store.warn_incomplete()?;
        return Ok(());
    }
    if !report.layers.is_empty() {
        outln!("Layers ({}):", report.total_layers);
        for layer in &report.layers {
            outln!(
                "  {:<10}  {} subsystems  {} files",
                layer.layer,
                layer.subsystem_count,
                layer.file_count
            );
        }
    }
    if !report.subsystems.is_empty() {
        outln!("Subsystems ({} of {}):", report.shown, report.total);
        for sub in &report.subsystems {
            outln!(
                "  [{}] {}  ({} files, {} symbols, out:{} in:{})",
                sub.layer,
                sub.subsystem_id,
                sub.file_count,
                sub.symbol_count,
                sub.outbound_edges,
                sub.inbound_edges
            );
            if !sub.entry_points.is_empty() {
                outln!("    entry_points: {}", sub.entry_points.join(", "));
            }
        }
    }
    if !report.edges.is_empty() {
        outln!(
            "Cross-subsystem edges ({} of {}):",
            report.edges_shown,
            report.edges_total
        );
        for edge in &report.edges {
            outln!(
                "  {} -> {}  ({} edges)",
                edge.source_subsystem,
                edge.target_subsystem,
                edge.edge_count
            );
        }
    }
    emit_truncation(
        report.shown,
        report.hidden,
        report.total,
        report.truncated,
        Some(WIDEN_BUDGET),
    );
    emit_text_footer(
        &TextFooter::freshness_and_lane(Some(&report.source_freshness), Some(store)),
        verbose,
    )
}
