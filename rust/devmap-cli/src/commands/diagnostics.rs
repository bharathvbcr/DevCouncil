use devmap_query::ResolutionAvailability;

use crate::cli::Cli;
use crate::output::{
    emit_text_footer, emit_truncation, emit_unavailable, emit_walk_incomplete, open_for_read,
    ReadStore, TextFooter, WIDEN_BUDGET,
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
    /// Scope dead/clone diagnostics to changes since this git revision (e.g. origin/main, HEAD~1).
    #[arg(long, value_name = "REV")]
    pub(crate) since: Option<String>,
    /// Diff HEAD dead symbols and clone groups against the persisted generation for `--since`.
    #[arg(long, default_value_t = false)]
    pub(crate) delta: bool,
    /// Dead-code results in this language, as the index labels it (repeatable).
    #[arg(long = "language", value_name = "LANGUAGE")]
    pub(crate) languages: Vec<String>,
    /// Dead symbols of this kind (repeatable). Case is ignored.
    #[arg(long = "kind", value_name = "KIND")]
    pub(crate) kinds: Vec<String>,
    /// Minimum confidence in [0, 1] for dead-symbol rows.
    #[arg(long, default_value_t = 0.0)]
    pub(crate) min_confidence: f32,
    /// Report only one clone kind. All kinds are reported by default.
    #[arg(long, value_parser = ["exact", "structural", "near"])]
    pub(crate) clone_kind: Option<String>,
    /// Drop clone groups whose smallest body is under this many parse nodes.
    #[arg(long, default_value_t = 0)]
    pub(crate) min_nodes: u32,
    /// Include test files and test fixtures in clone detection.
    #[arg(long, default_value_t = false)]
    pub(crate) include_tests: bool,
    /// Keep only clone groups whose members span at least two distinct files.
    #[arg(long, default_value_t = false)]
    pub(crate) cross_file_only: bool,
    /// Minimum AST shingle Jaccard similarity in (0.0, 1.0] for `near` clones.
    #[arg(long, default_value_t = devmap_analyze::DEFAULT_NEAR_MIN_SIMILARITY)]
    pub(crate) min_similarity: f32,
    /// Clone granularity: whole symbols, sub-function AST blocks, or both.
    #[arg(long, value_parser = ["symbols", "blocks", "all"], default_value = "symbols")]
    pub(crate) granularity: String,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let store = open_for_read(cli)?;
    let clone_kind = args
        .clone_kind
        .as_deref()
        .and_then(devmap_query::parse_clone_kind);
    let granularity = devmap_query::parse_clone_granularity(&args.granularity)
        .unwrap_or(devmap_analyze::CloneGranularity::Symbols);
    let options = devmap_query::DiagnosticsOptions {
        paths: &args.paths,
        include_churn: !args.no_churn,
        since: args.since.as_deref(),
        delta: args.delta,
        languages: &args.languages,
        kinds: &args.kinds,
        min_confidence: args.min_confidence,
        clone_kind,
        min_nodes: args.min_nodes,
        include_tests: args.include_tests,
        cross_file_only: args.cross_file_only,
        min_similarity: args.min_similarity,
        granularity,
    };
    let report = store
        .engine()
        .diagnostics_with_options(args.budget, &options)?;
    if cli.json {
        store.emit_answer(cli, serde_json::to_value(&report)?)?;
    } else {
        emit_diagnostics(&report, cli.verbose, &store)?;
    }
    Ok(())
}

fn emit_diagnostics(
    report: &devmap_query::DiagnosticsReport,
    verbose: bool,
    store: &ReadStore,
) -> anyhow::Result<()> {
    if let ResolutionAvailability::Unavailable { reason } = &report.resolution {
        emit_unavailable(reason);
        store.warn_incomplete()?;
        return Ok(());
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
    if let Some(basis) = report.delta_basis.as_ref() {
        let mode = match basis.mode {
            devmap_query::DeltaMode::Touched => "touched",
            devmap_query::DeltaMode::Delta => "delta",
        };
        let base_sha = basis.base_sha.as_deref().unwrap_or("unresolved");
        outln!(
            "delta basis: since={} mode={} base_sha={} base_gen={:?} head_gen={:?}",
            basis.since,
            mode,
            base_sha,
            basis.base_generation_id,
            basis.head_generation_id
        );
        if let Some(reason) = basis.delta_incomplete.as_deref() {
            outln!("delta incomplete: {reason}");
        }
    }

    // Dead symbols + clusters
    outln!(
        "\ndead symbols: {} shown (total {}, hidden {})",
        report.dead.shown,
        report.dead.total,
        report.dead.hidden
    );
    for row in &report.dead.items {
        let tag = match row.delta_status {
            Some(devmap_analyze::DeltaStatus::New) => "[new] ",
            Some(devmap_analyze::DeltaStatus::Expanded) => "[expanded] ",
            None => "",
        };
        outln!(
            "  {tag}{:.2}  {}::{}",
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
        let tag = match group.delta_status {
            Some(devmap_analyze::DeltaStatus::New) => "[new] ",
            Some(devmap_analyze::DeltaStatus::Expanded) => "[expanded] ",
            None => "",
        };
        outln!(
            "  {tag}{kind}  {} members  {} nodes  #{:016x}",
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
    emit_text_footer(
        &TextFooter::freshness_and_lane(Some(&report.source_freshness), Some(store)),
        verbose,
    )
}
