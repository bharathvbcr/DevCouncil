use devmap_query::ResolutionAvailability;

use crate::cli::Cli;
use crate::output::{
    emit_suppressions, emit_truncation, emit_unavailable, emit_walk_incomplete, open_for_read,
    WIDEN_BUDGET,
};

#[derive(clap::Args)]
#[group(id = "Diagnostics")]
pub(crate) struct Args {
    #[arg(short, long, default_value_t = devmap_query::Budget::DIAGNOSTICS)]
    pub(crate) budget: u32,
    /// Scope findings to one or more repository-relative files or directories.
    /// May be repeated. When omitted, reports generation-wide diagnostics.
    #[arg(long = "path")]
    pub(crate) paths: Vec<String>,
    /// Skip git-log churn computation (hotspots_computed will be false).
    #[arg(long, default_value_t = false)]
    pub(crate) no_churn: bool,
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
    let store = open_for_read(cli)?;
    let sup_opts = devmap_query::SuppressionOptions {
        suppressions_path: args.suppressions.as_deref(),
        include_suppressed: args.include_suppressed,
        audit_suppressions: args.audit_suppressions,
    };
    let report = store.engine().diagnostics_with_suppressions(
        args.budget,
        &args.paths,
        !args.no_churn,
        &sup_opts,
    )?;
    if cli.json {
        store.emit_answer(cli, serde_json::to_value(&report)?)?;
    } else {
        emit_diagnostics(&report, cli.verbose);
        store.warn_incomplete()?;
    }
    Ok(())
}

fn emit_diagnostics(report: &devmap_query::DiagnosticsReport, verbose: bool) {
    if let ResolutionAvailability::Unavailable { reason } = &report.resolution {
        emit_unavailable(reason);
        return;
    }
    if let Some(gen_id) = report.generation_id {
        outln!(
            "diagnostics (schema v{}, generation {}):",
            report.schema_version,
            gen_id
        );
    }
    if !report.scoped_paths.is_empty() {
        outln!("scope: {}", report.scoped_paths.join(", "));
    }

    // Dead symbols + clusters
    outln!(
        "\ndead symbols: {} shown (total {}, hidden {})",
        report.dead.shown,
        report.dead.total,
        report.dead.hidden
    );
    for row in &report.dead.items {
        outln!(
            "  {:.2}  {}::{}",
            row.confidence,
            row.file_path,
            row.symbol_name
        );
    }
    emit_truncation(
        report.dead.shown,
        report.dead.hidden,
        report.dead.total,
        report.dead.truncated,
        Some(WIDEN_BUDGET),
    );
    if let Some(reason) = report.dead.walk_incomplete.as_ref() {
        emit_walk_incomplete(reason, verbose);
    }
    if let Some(reason) = report.dead.dead_clusters_incomplete.as_ref() {
        outln!("abandoned cycles: incomplete — {reason}");
    } else if let Some(clusters) = report.dead.dead_clusters.as_ref() {
        outln!(
            "abandoned cycles: {} component(s){}",
            clusters.len(),
            if report.dead.dead_clusters_truncated > 0 {
                format!(" (+{} truncated)", report.dead.dead_clusters_truncated)
            } else {
                String::new()
            }
        );
    }

    // Unwired candidates
    outln!(
        "\nunwired candidates: {} in scope (generation total {})",
        report.unwired.paths.len(),
        report.unwired.total
    );
    for path in &report.unwired.paths {
        outln!("  {path}");
    }
    if let Some(reason) = report.unwired.incomplete_reason.as_ref() {
        outln!("unwired incomplete: {reason}");
    }

    // Clones
    outln!(
        "\nclones: {} group(s) shown ({} signed, {} unsigned)",
        report.clones.groups.items.len(),
        report.clones.signed_symbols,
        report.clones.unsigned_symbols
    );
    for group in &report.clones.groups.items {
        let kind = match group.kind {
            devmap_analyze::CloneKind::Exact => "exact",
            devmap_analyze::CloneKind::Structural => "structural",
            devmap_analyze::CloneKind::Near => "near",
        };
        outln!(
            "  {kind}  {} members  {} nodes  #{:016x}",
            group.members.len(),
            group.min_nodes,
            group.signature
        );
    }

    // Graph intel
    let gi = &report.graph_intel;
    outln!(
        "\ngraph intel: {} god node(s), {} circular import(s), {} hotspot(s) (hotspots_computed={})",
        gi.god_nodes.len(),
        gi.circular_imports.len(),
        gi.hotspots.len(),
        gi.hotspots_computed
    );
    if !gi.hotspots_computed && !gi.hotspots_unavailable_reason.is_empty() {
        outln!("  hotspots unavailable: {}", gi.hotspots_unavailable_reason);
    }
    if let Some(reason) = gi.incomplete_reason.as_ref() {
        outln!("  graph intel incomplete: {reason}");
    }
    emit_suppressions(
        report.suppressed_count,
        report.suppressed_items.as_deref(),
        report.stale_suppressions.as_deref(),
    );
}
