use devmap_query::ResolutionAvailability;

use crate::cli::Cli;
use crate::output::{
    emit_scope, emit_source_freshness, emit_store_answer, emit_truncation, emit_unavailable,
    emit_walk_incomplete, open_for_read, WIDEN_BUDGET,
};

#[derive(clap::Args)]
#[group(id = "Clones")]
pub(crate) struct Args {
    #[arg(short, long, default_value_t = 2000)]
    pub(crate) budget: u32,
    /// Report only one kind. All kinds are reported by default.
    #[arg(long, value_parser = ["exact", "structural", "near"])]
    pub(crate) kind: Option<String>,
    /// Drop groups whose smallest body is under this many parse nodes.
    /// Raises the floor for this query only; it cannot lower it below the
    /// one signatures were computed with.
    #[arg(long, default_value_t = 0)]
    pub(crate) min_nodes: u32,
    /// Report only the groups holding a symbol from these repository-relative
    /// files or directories (repeatable). Each group still lists every member,
    /// so copies elsewhere are shown.
    #[arg(long = "path", value_name = "PREFIX")]
    pub(crate) paths: Vec<String>,
    /// Report only groups holding a symbol in these languages (repeatable).
    #[arg(long = "language", value_name = "LANGUAGE")]
    pub(crate) languages: Vec<String>,
    /// Base Git revision; scope to groups touching files changed between this
    /// revision and the indexed head, classifying each group as `new`,
    /// `expanded`, or `unchanged`.
    #[arg(long, value_name = "REV")]
    pub(crate) since: Option<String>,
    /// Return only `new` and `expanded` clone groups. Requires `--since`.
    #[arg(long, default_value_t = false)]
    pub(crate) delta_only: bool,
    /// Include test files and test fixtures (excluded by default).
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
    let Args {
        budget,
        kind,
        min_nodes,
        paths,
        languages,
        since,
        delta_only,
        include_tests,
        cross_file_only,
        min_similarity,
        granularity,
    } = args;
    // `value_parser` has already rejected anything outside the allowed names.
    let wanted = kind.as_deref().and_then(devmap_query::parse_clone_kind);
    let gran = devmap_query::parse_clone_granularity(granularity)
        .unwrap_or(devmap_analyze::CloneGranularity::Symbols);
    let options = devmap_query::CloneQueryOptions {
        kind: wanted,
        min_nodes: *min_nodes,
        under: None,
        include_tests: *include_tests,
        cross_file_only: *cross_file_only,
        min_similarity: *min_similarity,
        granularity: gran,
    };
    if let Some(rev) = since.as_deref() {
        let store = open_for_read(cli)?.require_plain()?;
        let cancel = devmap_query::Cancel::new();
        let resolved = devmap_serve::diff_scope::resolve_diff_scope(&store, rev, &cancel)?;
        let baseline =
            devmap_serve::diff_scope::resolve_clone_baseline(&store, &resolved, &cancel)?;
        let filter = devmap_query::ClonesQueryFilter {
            paths: paths.clone(),
            languages: languages.clone(),
            diff: Some(resolved.diff_scope),
            baseline: Some(baseline),
            delta_only: *delta_only,
        };
        let engine = devmap_query::StoreQueryEngine::new(&store);
        let report = engine.clones_with_options_and_filter(*budget, &options, Some(&filter))?;
        if cli.json {
            emit_store_answer(cli, &store, serde_json::to_value(&report)?)?;
        } else {
            emit_clones(&report, cli.verbose);
        }
        return Ok(());
    }
    // `--path` is checked by the engine (`devmap_query::clone_path_scope`),
    // which also knows the indexed root an absolute path must lie under.
    let store = open_for_read(cli)?;
    let filter = devmap_query::ClonesQueryFilter {
        paths: paths.clone(),
        languages: languages.clone(),
        diff: None,
        baseline: None,
        delta_only: *delta_only,
    };
    let active = (!filter.is_empty()).then_some(&filter);
    let report = store
        .engine()
        .clones_with_options_and_filter(*budget, &options, active)?;
    if cli.json {
        store.emit_answer(cli, serde_json::to_value(&report)?)?;
    } else {
        emit_clones(&report, cli.verbose);
        store.warn_incomplete()?;
    }
    Ok(())
}

fn emit_clones(report: &devmap_query::CloneReport, verbose: bool) {
    if let ResolutionAvailability::Unavailable { reason } = &report.groups.resolution {
        emit_unavailable(reason);
        return;
    }
    emit_scope(report.scope.as_ref());
    for group in &report.groups.items {
        let kind = match group.kind {
            devmap_analyze::CloneKind::Exact => "exact",
            devmap_analyze::CloneKind::Structural => "structural",
            devmap_analyze::CloneKind::Near => "near",
        };
        let scope = if group.is_block { " [block]" } else { "" };
        let delta_tag = match group.delta {
            Some(devmap_analyze::CloneDeltaStatus::New) => "  [new]",
            Some(devmap_analyze::CloneDeltaStatus::Expanded) => "  [expanded]",
            Some(devmap_analyze::CloneDeltaStatus::Unchanged) => "  [unchanged]",
            None => "",
        };
        if let Some(sim) = group.similarity {
            outln!(
                "{kind}{scope}  {} members  {} nodes  {:.0}% sim  #{:016x}{delta_tag}",
                group.members.len(),
                group.min_nodes,
                sim * 100.0,
                group.signature
            );
        } else {
            outln!(
                "{kind}{scope}  {} members  {} nodes  #{:016x}{delta_tag}",
                group.members.len(),
                group.min_nodes,
                group.signature
            );
        }
        for member in &group.members {
            if let Some(block_kind) = member.block_kind.as_deref() {
                outln!(
                    "    {}:{}..{}  {} ({block_kind})",
                    member.file_path,
                    member.span_start,
                    member.span_end,
                    member.symbol_name
                );
            } else {
                outln!(
                    "    {}:{}  {}",
                    member.file_path,
                    member.span_start,
                    member.symbol_name
                );
            }
        }
        if group.members_omitted > 0 {
            outln!("    ... {} more members not listed", group.members_omitted);
        }
    }
    // Always printed, including when nothing was found: "no duplicates" and
    // "nothing was examined" are different answers and must not print the same.
    outln!(
        "coverage: {} symbols signed, {} unsigned",
        report.signed_symbols,
        report.unsigned_symbols
    );
    emit_truncation(
        report.groups.shown,
        report.groups.hidden,
        report.groups.total,
        report.groups.truncated,
        Some(WIDEN_BUDGET),
    );
    if let Some(reason) = &report.groups.walk_incomplete {
        emit_walk_incomplete(reason, verbose);
    }
    emit_source_freshness(&report.groups.source_freshness);
}
