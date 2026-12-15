use devmap_query::ResolutionAvailability;

use crate::cli::Cli;
use crate::output::{
    emit_suppressions, emit_truncation, emit_unavailable, open_for_read, WIDEN_BUDGET,
};

#[derive(clap::Args)]
#[group(id = "Bloat")]
pub(crate) struct Args {
    #[arg(short, long, default_value_t = 2000)]
    pub(crate) budget: u32,
    /// Override the minimum AST `body_nodes` count for flagging oversized symbols.
    #[arg(long)]
    pub(crate) min_nodes: Option<u32>,
    /// Override the minimum byte span for flagging oversized symbols.
    #[arg(long)]
    pub(crate) min_bytes: Option<usize>,
    /// Narrow the report to a repository-relative file or directory.
    #[arg(long)]
    pub(crate) path: Option<String>,
    /// Explicit repository-relative path to a TOML suppression allowlist file.
    #[arg(long = "suppressions", value_name = "PATH")]
    pub(crate) suppressions: Option<String>,
    /// Include suppressed findings and their reasons in the output.
    #[arg(long, default_value_t = false)]
    pub(crate) include_suppressed: bool,
    /// Audit inline and allowlist suppressions, reporting unmatched or expired rules.
    #[arg(long, default_value_t = false)]
    pub(crate) audit_suppressions: bool,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args {
        budget,
        min_nodes,
        min_bytes,
        path,
        suppressions,
        include_suppressed,
        audit_suppressions,
    } = args;
    let store = open_for_read(cli)?;
    let sup_opts = devmap_query::SuppressionOptions {
        suppressions_path: suppressions.as_deref(),
        include_suppressed: *include_suppressed,
        audit_suppressions: *audit_suppressions,
    };
    let report = store.engine().bloat_with_suppressions(
        *budget,
        *min_nodes,
        *min_bytes,
        path.as_deref(),
        &sup_opts,
    )?;
    if cli.json {
        store.emit_answer(cli, serde_json::to_value(&report)?)?;
    } else {
        emit_bloat(&report);
        store.warn_incomplete()?;
    }
    Ok(())
}

fn emit_bloat(report: &devmap_query::BloatReport) {
    if let ResolutionAvailability::Unavailable { reason } = &report.oversized_symbols.resolution {
        emit_unavailable(reason);
        return;
    }
    if !report.oversized_symbols.items.is_empty() {
        outln!("oversized symbols:");
        for sym in &report.oversized_symbols.items {
            let nodes_label = match sym.body_nodes {
                Some(n) => format!("{n} nodes"),
                None => "unmeasured nodes".to_string(),
            };
            outln!(
                "  {}:{}..{}  {}  ({nodes_label}, {} bytes)  [{}]",
                sym.file_path,
                sym.span_start,
                sym.span_end,
                sym.symbol_name,
                sym.byte_span,
                sym.reasons.join(", ")
            );
        }
        emit_truncation(
            report.oversized_symbols.shown,
            report.oversized_symbols.hidden,
            report.oversized_symbols.total,
            report.oversized_symbols.truncated,
            Some(WIDEN_BUDGET),
        );
    }
    if !report.god_files.items.is_empty() {
        outln!("god files:");
        for file in &report.god_files.items {
            outln!(
                "  {}  {} symbols ({} exported, {} body_nodes, {} bytes)  [{}]",
                file.file_path,
                file.symbol_count,
                file.exported_symbol_count,
                file.total_body_nodes,
                file.total_symbol_bytes,
                file.reasons.join(", ")
            );
        }
        emit_truncation(
            report.god_files.shown,
            report.god_files.hidden,
            report.god_files.total,
            report.god_files.truncated,
            Some(WIDEN_BUDGET),
        );
    }
    outln!(
        "coverage: {} symbols measured, {} unmeasured ({} total across {} files, {} unmeasured files)",
        report.measured_symbols,
        report.unmeasured_symbols,
        report.total_symbols,
        report.total_files,
        report.unmeasured_files,
    );
    emit_suppressions(
        report.suppressed_count,
        report.suppressed_items.as_deref(),
        report.stale_suppressions.as_deref(),
    );
}
