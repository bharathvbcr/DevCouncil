use crate::cli::Cli;
use crate::output::{emit_store_answer, open_for_read};
use devmap_query::bounded::bounded_reason;
use devmap_query::SemanticConflictsReport;

#[derive(clap::Args)]
#[group(id = "SemanticConflicts")]
pub(crate) struct Args {
    /// First branch, commit SHA, or worktree directory path to compare.
    #[arg(long)]
    pub(crate) target_a: String,
    /// Second branch, commit SHA, or worktree directory path to compare.
    #[arg(long)]
    pub(crate) target_b: String,
    /// Optional base revision to diff both targets against (defaults to the
    /// indexed store head commit).
    #[arg(long)]
    pub(crate) base_ref: Option<String>,
    /// Maximum number of direct symbols and caller/callee links returned per category.
    #[arg(long, default_value_t = devmap_query::DEFAULT_SEMANTIC_CONFLICTS_LIMIT)]
    pub(crate) limit: usize,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let store = open_for_read(cli)?.require_plain()?;
    let root =
        std::path::absolute(cli.root_hint()).unwrap_or_else(|_| cli.root_hint().to_path_buf());
    let mut report = devmap_query::query_semantic_conflicts(
        &root,
        &store,
        &args.target_a,
        &args.target_b,
        args.base_ref.as_deref(),
        args.limit,
    )?;
    sanitize_report(&mut report);
    if cli.json {
        emit_store_answer(cli, &store, serde_json::to_value(&report)?)?;
    } else {
        emit_semantic_conflicts(&report);
    }
    Ok(())
}

fn sanitize_report(report: &mut SemanticConflictsReport) {
    report.target_a = bounded_reason(&report.target_a);
    report.target_b = bounded_reason(&report.target_b);
    if let Some(base) = report.base_head_sha.as_mut() {
        *base = bounded_reason(base);
    }
    if let Some(reason) = report.degraded_reason.as_mut() {
        *reason = bounded_reason(reason);
    }
    for sym in &mut report.direct_symbols {
        sym.file_path = bounded_reason(&sym.file_path);
        sym.qualified_name = bounded_reason(&sym.qualified_name);
    }
    for link in &mut report.caller_callee_links {
        link.caller_file = bounded_reason(&link.caller_file);
        link.caller_symbol = bounded_reason(&link.caller_symbol);
        link.callee_file = bounded_reason(&link.callee_file);
        link.callee_symbol = bounded_reason(&link.callee_symbol);
    }
}

fn format_file_line(path: &str, line: Option<u32>) -> String {
    match line {
        Some(l) if l > 0 => format!("{path}:{l}"),
        _ => path.to_string(),
    }
}

fn emit_semantic_conflicts(report: &SemanticConflictsReport) {
    if let Some(reason) = &report.degraded_reason {
        outln!(
            "semantic-conflicts {} vs {}: degraded ({})",
            report.target_a,
            report.target_b,
            reason
        );
        return;
    }
    outln!(
        "semantic-conflicts {} vs {} (conflicts: {}, direct: {}, 1-hop links: {})",
        report.target_a,
        report.target_b,
        report.has_conflicts,
        report.direct_dirty_node_overlap,
        report.caller_callee_linked_nodes
    );
    for sym in &report.direct_symbols {
        outln!(
            "  direct: {} ({})",
            format_file_line(&sym.file_path, sym.line),
            sym.qualified_name
        );
    }
    for link in &report.caller_callee_links {
        outln!(
            "  link: {} ({}) -> {} ({})",
            format_file_line(&link.caller_file, link.caller_line),
            link.caller_symbol,
            format_file_line(&link.callee_file, link.callee_line),
            link.callee_symbol
        );
    }
}
