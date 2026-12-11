use devmap_query::ResolutionAvailability;

use crate::cli::Cli;
use crate::output::{emit_truncation, emit_unavailable, open_for_read, WIDEN_BUDGET};

#[derive(clap::Args)]
#[group(id = "Bloat")]
pub(crate) struct Args {
    #[arg(short, long, default_value_t = 2000)]
    pub(crate) budget: u32,
    /// Restrict to one bloat category. All five are reported by default.
    #[arg(long, value_parser = ["oversized", "god_files", "arity", "complexity", "nesting"])]
    pub(crate) kind: Option<String>,
    /// Scope findings to a repository-relative file or directory.
    #[arg(long)]
    pub(crate) path: Option<String>,
    /// Minimum line span for oversized symbols (default 80).
    #[arg(long)]
    pub(crate) min_lines: Option<u32>,
    /// Minimum AST body_nodes for oversized symbols (default 400).
    #[arg(long)]
    pub(crate) min_nodes: Option<u32>,
    /// Minimum parameter arity for high-arity callables (default 6).
    #[arg(long)]
    pub(crate) min_arity: Option<u32>,
    /// Minimum control-flow branch count for high-complexity bodies (default 10).
    #[arg(long)]
    pub(crate) min_branches: Option<u32>,
    /// Minimum nesting depth for deeply nested bodies (default 4).
    #[arg(long)]
    pub(crate) min_nesting: Option<u32>,
    /// Minimum symbol count per file for god files (default 30).
    #[arg(long)]
    pub(crate) min_file_symbols: Option<u32>,
    /// Minimum cumulative symbol line span per file for god files (default 500).
    #[arg(long)]
    pub(crate) min_file_lines: Option<u32>,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let store = open_for_read(cli)?;
    let wanted = args
        .kind
        .as_deref()
        .and_then(devmap_query::parse_bloat_kind);
    let mut thresholds = devmap_analyze::BloatThresholds::default();
    if let Some(v) = args.min_lines {
        thresholds.min_symbol_lines = v;
    }
    if let Some(v) = args.min_nodes {
        thresholds.min_symbol_nodes = v;
    }
    if let Some(v) = args.min_arity {
        thresholds.min_arity = v;
    }
    if let Some(v) = args.min_branches {
        thresholds.min_branches = v;
    }
    if let Some(v) = args.min_nesting {
        thresholds.min_nesting = v;
    }
    if let Some(v) = args.min_file_symbols {
        thresholds.min_file_symbols = v;
    }
    if let Some(v) = args.min_file_lines {
        thresholds.min_file_lines = v;
    }

    let report = store
        .engine()
        .bloat(args.budget, wanted, thresholds, args.path.as_deref())?;
    if cli.json {
        store.emit_answer(cli, serde_json::to_value(&report)?)?;
    } else {
        emit_bloat(&report);
        store.warn_incomplete()?;
    }
    Ok(())
}

fn emit_symbol_section(
    heading: &str,
    response: &devmap_query::Response<devmap_analyze::SymbolBloatFinding>,
) {
    if response.items.is_empty() && !response.truncated {
        return;
    }
    outln!("{heading} ({}):", response.total);
    for item in &response.items {
        outln!(
            "  {}:{}  {}  lines={} nodes={} arity={} branches={} nesting={}",
            item.file_path,
            item.span_start,
            item.symbol_name,
            item.line_span
                .map_or_else(|| "-".to_string(), |v| v.to_string()),
            item.body_nodes
                .map_or_else(|| "-".to_string(), |v| v.to_string()),
            item.param_arity
                .map_or_else(|| "-".to_string(), |v| v.to_string()),
            item.branch_count
                .map_or_else(|| "-".to_string(), |v| v.to_string()),
            item.max_nesting
                .map_or_else(|| "-".to_string(), |v| v.to_string()),
        );
    }
    emit_truncation(
        response.shown,
        response.hidden,
        response.total,
        response.truncated,
        Some(WIDEN_BUDGET),
    );
}

fn emit_bloat(report: &devmap_query::BloatReport) {
    if let ResolutionAvailability::Unavailable { reason } = &report.oversized_symbols.resolution {
        emit_unavailable(reason);
        return;
    }
    emit_symbol_section("oversized_symbols", &report.oversized_symbols);
    if !report.god_files.items.is_empty() || report.god_files.truncated {
        outln!("god_files ({}):", report.god_files.total);
        for file in &report.god_files.items {
            outln!(
                "  {}  symbols={} lines={} nodes={} max_branches={} max_nesting={}",
                file.file_path,
                file.symbol_count,
                file.total_line_span,
                file.total_body_nodes,
                file.max_branch_count,
                file.max_nesting,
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
    emit_symbol_section("high_arity", &report.high_arity);
    emit_symbol_section("high_complexity", &report.high_complexity);
    emit_symbol_section("deep_nesting", &report.deep_nesting);
    outln!(
        "coverage: {} symbols measured, {} unmeasured",
        report.measured_symbols,
        report.unmeasured_symbols
    );
}
