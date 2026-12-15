use devmap_query::ResolutionAvailability;

use crate::cli::Cli;
use crate::output::{
    emit_source_freshness, emit_suppressions, emit_truncation, emit_unavailable,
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
    /// Report only the groups holding a symbol from this repository-relative
    /// file or directory. Each group still lists every member, so the copy
    /// elsewhere is shown.
    #[arg(long)]
    pub(crate) path: Option<String>,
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
        kind,
        min_nodes,
        path,
        include_tests,
        cross_file_only,
        min_similarity,
        granularity,
        suppressions,
        include_suppressed,
        audit_suppressions,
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
        under: path.as_deref(),
        include_tests: *include_tests,
        cross_file_only: *cross_file_only,
        min_similarity: *min_similarity,
        granularity: gran,
        suppressions: devmap_query::SuppressionOptions {
            suppressions_path: suppressions.as_deref(),
            include_suppressed: *include_suppressed,
            audit_suppressions: *audit_suppressions,
        },
    };
    let report = store.engine().clones_with_options(*budget, &options)?;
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
    for group in &report.groups.items {
        let kind = match group.kind {
            devmap_analyze::CloneKind::Exact => "exact",
            devmap_analyze::CloneKind::Structural => "structural",
            devmap_analyze::CloneKind::Near => "near",
        };
        let scope = if group.is_block { " [block]" } else { "" };
        if let Some(sim) = group.similarity {
            outln!(
                "{kind}{scope}  {} members  {} nodes  {:.0}% sim  #{:016x}",
                group.members.len(),
                group.min_nodes,
                sim * 100.0,
                group.signature
            );
        } else {
            outln!(
                "{kind}{scope}  {} members  {} nodes  #{:016x}",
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
    emit_suppressions(
        report.suppressed_count,
        report.suppressed_items.as_deref(),
        report.stale_suppressions.as_deref(),
    );
}
