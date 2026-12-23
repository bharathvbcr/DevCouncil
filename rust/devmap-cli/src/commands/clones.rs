use devmap_query::ResolutionAvailability;

use crate::cli::Cli;
use crate::output::{
    emit_suppressions, emit_text_footer, emit_truncation, emit_unavailable, emit_walk_incomplete,
    open_for_read, ReadStore, SuppressionArgs, TextFooter, WIDEN_BUDGET,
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
    /// Report only the groups holding a symbol from one of these
    /// repository-relative files or directories (repeatable). Each group still
    /// lists every member, so the copy elsewhere is shown.
    #[arg(long = "path", value_name = "PREFIX")]
    pub(crate) paths: Vec<String>,
    /// Include test files and test fixtures (excluded by default).
    #[arg(long, default_value_t = false)]
    pub(crate) include_tests: bool,
    /// Keep only clone groups whose members span at least two distinct files.
    #[arg(long, default_value_t = false)]
    pub(crate) cross_file_only: bool,
    /// Minimum AST shingle Jaccard similarity in (0.0, 1.0] for `near` clones.
    #[arg(long, default_value_t = devmap_analyze::DEFAULT_NEAR_MIN_SIMILARITY)]
    pub(crate) min_similarity: f32,
    /// Minimum clone-group confidence in [0.0, 1.0].
    #[arg(long, default_value_t = 0.0)]
    pub(crate) min_confidence: f32,
    /// Clone granularity: whole symbols, sub-function AST blocks, or both.
    #[arg(long, value_parser = ["symbols", "blocks", "all"], default_value = "symbols")]
    pub(crate) granularity: String,
    /// Scope clone findings to changes since this git revision (e.g. origin/main, HEAD~1).
    #[arg(long, value_name = "REV")]
    pub(crate) since: Option<String>,
    /// Diff HEAD clone groups against the persisted generation for `--since`.
    #[arg(long, default_value_t = false)]
    pub(crate) delta: bool,
    #[command(flatten)]
    pub(crate) suppression: SuppressionArgs,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args {
        budget,
        kind,
        min_nodes,
        paths,
        include_tests,
        cross_file_only,
        min_similarity,
        min_confidence,
        granularity,
        since,
        delta,
        suppression,
    } = args;
    // `--path` is checked by the engine (`devmap_query::clone_path_scope`),
    // which also knows the indexed root an absolute path must lie under.
    let store = open_for_read(cli)?;
    // `value_parser` has already rejected anything outside the allowed names.
    let wanted = kind.as_deref().and_then(devmap_query::parse_clone_kind);
    let gran = devmap_query::parse_clone_granularity(granularity)
        .unwrap_or(devmap_analyze::CloneGranularity::Symbols);
    let options = devmap_query::CloneQueryOptions {
        kind: wanted,
        min_nodes: *min_nodes,
        under: None,
        paths: paths.as_slice(),
        include_tests: *include_tests,
        cross_file_only: *cross_file_only,
        min_similarity: *min_similarity,
        min_confidence: *min_confidence,
        granularity: gran,
        since: since.as_deref(),
        delta: *delta,
    };
    let report = store
        .engine()
        .clones_suppressed(*budget, &options, &suppression.options())?;
    if cli.json {
        store.emit_answer(cli, serde_json::to_value(&report)?)?;
    } else {
        emit_clones(&report, cli.verbose, &store)?;
    }
    Ok(())
}

fn emit_clones(
    report: &devmap_query::CloneReport,
    verbose: bool,
    store: &ReadStore,
) -> anyhow::Result<()> {
    if let ResolutionAvailability::Unavailable { reason } = &report.groups.resolution {
        emit_unavailable(reason);
        store.warn_incomplete()?;
        return Ok(());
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
    for group in &report.groups.items {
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
        let scope = if group.is_block { " [block]" } else { "" };
        if let Some(sim) = group.similarity {
            outln!(
                "{tag}{kind}{scope}  {} members  {} nodes  {:.0}% sim  conf {:.2}  #{:016x}",
                group.members.len(),
                group.min_nodes,
                sim * 100.0,
                group.confidence,
                group.signature
            );
        } else {
            outln!(
                "{tag}{kind}{scope}  {} members  {} nodes  conf {:.2}  #{:016x}",
                group.members.len(),
                group.min_nodes,
                group.confidence,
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
    if report.lsh_incomplete {
        outln!(
            "lsh incomplete: {} bucket(s) over {} items skipped ({} candidate(s) affected)",
            report.lsh_buckets_skipped,
            devmap_analyze::MAX_LSH_BUCKET,
            report.lsh_candidates_affected
        );
    }
    emit_truncation(
        report.groups.shown,
        report.groups.hidden,
        report.groups.total,
        report.groups.truncated,
        Some(WIDEN_BUDGET),
    );
    emit_suppressions(report.suppressions.as_ref());
    if let Some(reason) = &report.groups.walk_incomplete {
        emit_walk_incomplete(reason, verbose);
    }
    emit_text_footer(
        &TextFooter::freshness_and_lane(Some(&report.groups.source_freshness), Some(store)),
        verbose,
    )
}
