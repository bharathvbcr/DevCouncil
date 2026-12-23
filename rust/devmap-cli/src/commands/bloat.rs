use devmap_query::ResolutionAvailability;

use crate::cli::Cli;
use crate::output::{
    emit_honesty_summary, emit_suppressions, emit_text_footer, emit_truncation, emit_unavailable,
    open_for_read, ReadStore, SuppressionArgs, TextFooter, WIDEN_BUDGET,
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
    /// Include test files and symbols in the bloat report.
    #[arg(long, default_value_t = false)]
    pub(crate) include_tests: bool,
    #[command(flatten)]
    pub(crate) suppression: SuppressionArgs,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args {
        budget,
        min_nodes,
        min_bytes,
        path,
        include_tests,
        suppression,
    } = args;
    let store = open_for_read(cli)?;
    let report = store.engine().bloat_suppressed(
        *budget,
        *min_nodes,
        *min_bytes,
        path.as_deref(),
        *include_tests,
        &suppression.options(),
    )?;
    if cli.json {
        store.emit_answer(cli, serde_json::to_value(&report)?)?;
    } else {
        emit_bloat(&report, cli.verbose, &store)?;
    }
    Ok(())
}

fn emit_bloat(
    report: &devmap_query::BloatReport,
    verbose: bool,
    store: &ReadStore,
) -> anyhow::Result<()> {
    if let ResolutionAvailability::Unavailable { reason } = &report.oversized_symbols.resolution {
        emit_unavailable(reason);
        store.warn_incomplete()?;
        return Ok(());
    }
    if !report.oversized_symbols.items.is_empty() {
        outln!("oversized symbols:");
        for sym in &report.oversized_symbols.items {
            let nodes_label = match sym.body_nodes {
                Some(n) => format!("{n} nodes"),
                None => "unmeasured nodes".to_string(),
            };
            let churn_label = match sym.churn {
                Some(c) => format!(", churn={c}"),
                None => String::new(),
            };
            outln!(
                "  {}:{}..{}  {}  score={:.2} ({nodes_label}, {} bytes, fan_in={}, fan_out={}{churn_label})  [{}]",
                sym.file_path,
                sym.span_start,
                sym.span_end,
                sym.symbol_name,
                sym.bloat_score,
                sym.byte_span,
                sym.fan_in,
                sym.fan_out,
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
            let churn_label = match file.churn {
                Some(c) => format!(", churn={c}"),
                None => String::new(),
            };
            outln!(
                "  {}  score={:.2}  {} symbols ({} exported, {} body_nodes, {} bytes, fan_in={}, fan_out={}{churn_label})  [{}]",
                file.file_path,
                file.bloat_score,
                file.symbol_count,
                file.exported_symbol_count,
                file.total_body_nodes,
                file.total_symbol_bytes,
                file.fan_in,
                file.fan_out,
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
    emit_suppressions(report.suppressions.as_ref());
    if !report.churn_computed {
        outln!(
            "churn: unavailable ({}) — scored by size and coupling only",
            report.churn_unavailable_reason
        );
    } else if report.churn_truncated {
        outln!("churn: truncated history window (counts are a lower bound)");
    }
    outln!(
        "coverage: {} symbols measured, {} unmeasured ({} total across {} files, {} unmeasured files)",
        report.measured_symbols,
        report.unmeasured_symbols,
        report.total_symbols,
        report.total_files,
        report.unmeasured_files,
    );
    emit_honesty_summary(&report.completeness.honesty, verbose);
    emit_text_footer(
        &TextFooter::freshness_and_lane(Some(&report.completeness.source_freshness), Some(store)),
        verbose,
    )
}
