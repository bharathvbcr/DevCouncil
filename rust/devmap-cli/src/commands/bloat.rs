use devmap_query::ResolutionAvailability;

use crate::cli::Cli;
use crate::output::{emit_truncation, emit_unavailable, open_for_read, WIDEN_BUDGET};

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
    /// Override the minimum parameter count for flagging high-arity callables.
    #[arg(long)]
    pub(crate) min_arity: Option<u32>,
    /// Override the minimum control-flow branch count for flagging complex bodies.
    #[arg(long)]
    pub(crate) min_branches: Option<u32>,
    /// Override the minimum control-flow nesting depth for flagging deep nesting.
    #[arg(long)]
    pub(crate) min_nesting: Option<u32>,
    /// Narrow the report to a repository-relative file or directory.
    #[arg(long)]
    pub(crate) path: Option<String>,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args {
        budget,
        min_nodes,
        min_bytes,
        min_arity,
        min_branches,
        min_nesting,
        path,
    } = args;
    let store = open_for_read(cli)?;
    let report = store.engine().bloat_with_complexity(
        *budget,
        *min_nodes,
        *min_bytes,
        *min_arity,
        *min_branches,
        *min_nesting,
        path.as_deref(),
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
    if !report.high_arity.items.is_empty() {
        outln!("high-arity callables:");
        for sym in &report.high_arity.items {
            outln!(
                "  {}:{}..{}  {}  ({} params)",
                sym.file_path,
                sym.span_start,
                sym.span_end,
                sym.symbol_name,
                sym.param_arity
            );
        }
        emit_truncation(
            report.high_arity.shown,
            report.high_arity.hidden,
            report.high_arity.total,
            report.high_arity.truncated,
            Some(WIDEN_BUDGET),
        );
    }
    if !report.complex_bodies.items.is_empty() {
        outln!("complex bodies:");
        for sym in &report.complex_bodies.items {
            outln!(
                "  {}:{}..{}  {}  ({} branches)",
                sym.file_path,
                sym.span_start,
                sym.span_end,
                sym.symbol_name,
                sym.branch_count
            );
        }
        emit_truncation(
            report.complex_bodies.shown,
            report.complex_bodies.hidden,
            report.complex_bodies.total,
            report.complex_bodies.truncated,
            Some(WIDEN_BUDGET),
        );
    }
    if !report.deep_nesting.items.is_empty() {
        outln!("deep nesting:");
        for sym in &report.deep_nesting.items {
            outln!(
                "  {}:{}..{}  {}  (depth {})",
                sym.file_path,
                sym.span_start,
                sym.span_end,
                sym.symbol_name,
                sym.max_nesting
            );
        }
        emit_truncation(
            report.deep_nesting.shown,
            report.deep_nesting.hidden,
            report.deep_nesting.total,
            report.deep_nesting.truncated,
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
}
