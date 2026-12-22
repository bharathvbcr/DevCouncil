use devmap_query::ResolutionAvailability;

use crate::cli::Cli;
use crate::commands::BlastCursorArgs;
use crate::daemon_client::{try_query, DaemonQueryOutcome};
use crate::output::{
    emit_blast_radius, emit_daemon_answer, emit_scope, emit_text_footer, emit_truncation,
    emit_unavailable, emit_walk_incomplete, open_for_read, ReadStore, TextFooter,
    WIDEN_LIMIT_OR_BUDGET,
};

#[derive(clap::Args)]
#[group(id = "Explore")]
pub(crate) struct Args {
    pub(crate) query: String,
    /// Definitions to consider. The budget decides how many are packed;
    /// both numbers are reported.
    #[arg(short, long, default_value_t = 20)]
    pub(crate) limit: usize,
    #[arg(short, long, default_value_t = devmap_query::Budget::EXPLORE)]
    pub(crate) budget: u32,
    #[arg(long, default_value_t = 3)]
    pub(crate) depth: usize,
    #[arg(long, default_value_t = 0.0)]
    pub(crate) min_confidence: f32,
    /// Definitions under this repository-relative path prefix (repeatable).
    /// A prefix matching no indexed file is refused.
    #[arg(long = "path", value_name = "PREFIX")]
    pub(crate) paths: Vec<String>,
    /// Definitions in this language, as the index labels it (repeatable).
    #[arg(long = "language", value_name = "LANGUAGE")]
    pub(crate) languages: Vec<String>,
    /// Definitions of this kind (repeatable). Case is ignored.
    #[arg(long = "kind", value_name = "KIND")]
    pub(crate) kinds: Vec<String>,
    #[command(flatten)]
    pub(crate) cursor: BlastCursorArgs,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args {
        query,
        limit,
        budget,
        depth,
        min_confidence,
        paths,
        languages,
        kinds,
        cursor,
    } = args;
    let parsed_cursor = cursor.parse().map_err(anyhow::Error::msg)?;
    let filter = devmap_query::NameQueryFilter::new(paths, languages, kinds)?;
    match try_query(
        cli,
        serde_json::json!({
            "version": devmap_serve::PROTOCOL_VERSION,
            "cmd": "explore",
            "query": query,
            "limit": *limit,
            "budget": *budget,
            "depth": *depth,
            "min_confidence": *min_confidence,
            "paths": paths,
            "languages": languages,
            "kinds": kinds,
            "cursor": parsed_cursor,
        }),
    ) {
        DaemonQueryOutcome::Answered(value) => {
            if cli.json {
                emit_daemon_answer(cli, &cli.db(), value)?;
                return Ok(());
            }
            if let Ok(report) = serde_json::from_value::<devmap_query::ExploreReport>(value) {
                emit_explore(&report, cli.verbose, None)?;
                return Ok(());
            }
        }
        DaemonQueryOutcome::Rejected(err) => return Err(err),
        DaemonQueryOutcome::Fallback => {}
    }
    let store = open_for_read(cli)?;
    let report = store.engine().explore_filtered_with_cursor(
        query,
        *limit,
        *budget,
        *min_confidence,
        *depth,
        filter.as_ref(),
        parsed_cursor.as_ref(),
    )?;
    if cli.json {
        store.emit_answer(cli, serde_json::to_value(&report)?)?;
    } else {
        emit_explore(&report, cli.verbose, Some(&store))?;
    }
    Ok(())
}

fn edge_count_summary(resp: &devmap_query::Response<devmap_resolve::ResolvedEdge>) -> String {
    match &resp.resolution {
        ResolutionAvailability::Unavailable { reason } => format!("unavailable ({reason})"),
        ResolutionAvailability::Available => format!(
            "{} of {}{}",
            resp.shown,
            resp.total,
            if resp.truncated { " (truncated)" } else { "" }
        ),
    }
}

/// Drop clauses from a per-direction edge `walk_incomplete` reason that are
/// already stated verbatim in `definitions.walk_incomplete`, so corpus-level
/// coverage caveats are not repeated for every definition's callers and callees.
fn dedup_edge_walk_incomplete(
    edge_reason: &str,
    definitions_reason: Option<&str>,
) -> Option<String> {
    let Some(def_reason) = definitions_reason else {
        return (!edge_reason.trim().is_empty()).then(|| edge_reason.to_string());
    };
    let kept: Vec<&str> = edge_reason
        .split(';')
        .map(str::trim)
        .filter(|clause| !clause.is_empty() && !def_reason.contains(*clause))
        .collect();
    (!kept.is_empty()).then(|| kept.join("; "))
}

fn emit_edge_walk_incomplete(
    direction: &str,
    edge_reason: Option<&str>,
    definitions_reason: Option<&str>,
    verbose: bool,
) {
    if let Some(reason) =
        edge_reason.and_then(|r| dedup_edge_walk_incomplete(r, definitions_reason))
    {
        // Prefixing with `callers:` / `callees:` identifies the direction and
        // ensures `honesty_lines` does not rewrite a depth-1 stop into a
        // suggestion to raise `--depth` (which only affects the blast radius).
        emit_walk_incomplete(&format!("{direction}: {reason}"), verbose);
    }
}

fn emit_explore(
    report: &devmap_query::ExploreReport,
    verbose: bool,
    store: Option<&ReadStore>,
) -> anyhow::Result<()> {
    if let ResolutionAvailability::Unavailable { reason } = &report.definitions.resolution {
        emit_unavailable(reason);
        if let Some(store) = store {
            store.warn_incomplete()?;
        }
        return Ok(());
    }
    emit_scope(report.scope.as_ref());
    if report.definitions.items.is_empty() {
        outln!("(no definitions)");
    }
    let definitions_warning = report.definitions.walk_incomplete.as_deref();
    for definition in &report.definitions.items {
        outln!(
            "{}:{}-{}  {}  {}",
            definition.file_path,
            definition.span.0,
            definition.span.1,
            definition.kind,
            definition.id
        );
        // Class A: an unreadable file is reported as unread, never as a symbol
        // whose body happens to be empty.
        match (&definition.withheld, &definition.source_unavailable_reason) {
            (Some(withheld), _) => outln!("  source withheld: {withheld}"),
            (None, Some(reason)) => outln!("  source unavailable: {reason}"),
            (None, None) => {
                for line in definition.source.lines() {
                    outln!("  {line}");
                }
                if let Some(omitted) = definition.source_omitted_bytes {
                    outln!("  ... {omitted} bytes omitted to fit the budget");
                }
            }
        }
        outln!(
            "  callers: {}   callees: {}",
            edge_count_summary(&definition.callers),
            edge_count_summary(&definition.callees),
        );
        emit_edge_walk_incomplete(
            "callers",
            definition.callers.walk_incomplete.as_deref(),
            definitions_warning,
            verbose,
        );
        emit_edge_walk_incomplete(
            "callees",
            definition.callees.walk_incomplete.as_deref(),
            definitions_warning,
            verbose,
        );
    }
    emit_truncation(
        report.definitions.shown,
        report.definitions.hidden,
        report.definitions.total,
        report.definitions.truncated,
        Some(WIDEN_LIMIT_OR_BUDGET),
    );
    if let Some(reason) = &report.definitions.walk_incomplete {
        emit_walk_incomplete(reason, verbose);
    }
    outln!(
        "budget: {} total = {} definitions + {} per edge direction + {} blast radius",
        report.budget.total,
        report.budget.definitions,
        report.budget.edges_per_direction,
        report.budget.blast_radius
    );
    emit_blast_radius(&report.blast_radius, verbose);
    emit_text_footer(
        &TextFooter::freshness_and_lane(Some(&report.definitions.source_freshness), store),
        verbose,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::honesty_lines;

    fn empty_edge_response() -> devmap_query::Response<devmap_resolve::ResolvedEdge> {
        devmap_query::Response {
            index_state: devmap_query::IndexState::Ready,
            recovery_action: None,
            source_freshness: devmap_query::SourceFreshness::unverified(
                "whole-tree source freshness was not checked for this answer",
            ),
            items: Vec::new(),
            shown: 0,
            hidden: 0,
            total: 0,
            truncated: false,
            tokens_used: 0,
            resolution: ResolutionAvailability::Available,
            walk_incomplete: None,
            repo_coverage_gap: None,
            scope_coverage_gap: None,
            honesty: devmap_query::HonestySummary::default(),
            rungs: None,
            dead_clusters: None,
            dead_clusters_truncated: 0,
            dead_clusters_incomplete: None,
            unreachable_files: None,
            unreachable_files_detailed: None,
            unwired_candidates: None,
            unwired_candidates_detailed: None,
            unwired_excluded: None,
            unwired_incomplete: None,
            excluded: None,
            unresolved_namesakes: None,
            note: None,
            scope: None,
            recovery: None,
            access_accounting: None,
            delta_basis: None,
        }
    }

    #[test]
    fn edge_count_summary_reports_unavailable_instead_of_zero_of_zero() {
        let mut resp = empty_edge_response();
        assert_eq!(edge_count_summary(&resp), "0 of 0");

        resp.shown = 2;
        resp.total = 5;
        resp.truncated = true;
        assert_eq!(edge_count_summary(&resp), "2 of 5 (truncated)");

        resp.resolution = ResolutionAvailability::Unavailable {
            reason: "a.tf::x has no indexed traversal start".to_string(),
        };
        assert_eq!(
            edge_count_summary(&resp),
            "unavailable (a.tf::x has no indexed traversal start)"
        );
    }

    #[test]
    fn dedup_edge_walk_incomplete_skips_corpus_gap_already_in_definitions() {
        let corpus =
            "the analysis is partial: 1 file(s) partially parsed (ERROR/MISSING in syntax tree)";
        let def_reason = format!(
            "the corpus behind this answer is not a complete read of the repository, \
             so a name that matches nothing here may still be declared in a file that \
             was never indexed: {corpus}"
        );
        assert_eq!(dedup_edge_walk_incomplete(corpus, Some(&def_reason)), None);

        let mixed = format!(
            "the walk did not complete: stopped at depth 1; the result is a lower bound, \
             not the full blast radius; {corpus}"
        );
        let kept = dedup_edge_walk_incomplete(&mixed, Some(&def_reason)).expect("depth stop kept");
        assert!(kept.contains("stopped at depth 1"), "{kept}");
        assert!(!kept.contains("partially parsed"), "{kept}");

        let without_def = dedup_edge_walk_incomplete(&mixed, None).expect("kept when no def gap");
        assert_eq!(without_def, mixed);
    }

    #[test]
    fn prefixed_depth_one_edge_warning_does_not_suggest_raising_depth() {
        let reason = "the walk did not complete: stopped at depth 1; the result is a lower bound, \
                      not the full blast radius";
        let lines = honesty_lines(
            &devmap_query::HonestySummary::from_legacy_reason(&format!("callers: {reason}")),
            false,
        );
        let line = lines.join("; ");
        assert!(line.starts_with("warning: callers: "), "{line}");
        assert!(
            !line.contains("--depth"),
            "depth-1 edge summary must not tell users to raise --depth: {line}"
        );
    }
}
