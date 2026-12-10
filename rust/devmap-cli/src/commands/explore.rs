use devmap_query::ResolutionAvailability;

use crate::cli::Cli;
use crate::daemon_client::{try_query, DaemonQueryOutcome};
use crate::output::{
    emit_blast_radius, emit_daemon_answer, emit_scope, emit_source_freshness, emit_truncation,
    emit_unavailable, emit_walk_incomplete, open_for_read, walk_incomplete_line,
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
    } = args;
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
        }),
    ) {
        DaemonQueryOutcome::Answered(value) => {
            if cli.json {
                emit_daemon_answer(cli, &cli.db(), value)?;
                return Ok(());
            }
            if let Ok(report) = serde_json::from_value::<devmap_query::ExploreReport>(value) {
                emit_explore(&report, cli.verbose);
                return Ok(());
            }
        }
        DaemonQueryOutcome::Rejected(err) => return Err(err),
        DaemonQueryOutcome::Fallback => {}
    }
    let store = open_for_read(cli)?;
    let report = store.engine().explore_filtered(
        query,
        *limit,
        *budget,
        *min_confidence,
        *depth,
        filter.as_ref(),
    )?;
    if cli.json {
        store.emit_answer(cli, serde_json::to_value(&report)?)?;
    } else {
        emit_explore(&report, cli.verbose);
        store.warn_incomplete()?;
    }
    Ok(())
}

fn emit_explore(report: &devmap_query::ExploreReport, verbose: bool) {
    if let ResolutionAvailability::Unavailable { reason } = &report.definitions.resolution {
        emit_unavailable(reason);
        return;
    }
    emit_scope(report.scope.as_ref());
    if report.definitions.items.is_empty() {
        outln!("(no definitions)");
    }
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
            "  callers: {} of {}{}   callees: {} of {}{}",
            definition.callers.shown,
            definition.callers.total,
            if definition.callers.truncated {
                " (truncated)"
            } else {
                ""
            },
            definition.callees.shown,
            definition.callees.total,
            if definition.callees.truncated {
                " (truncated)"
            } else {
                ""
            },
        );
        if let Some(reason) = &definition.callers.walk_incomplete {
            outln!("  callers: {}", walk_incomplete_line(reason, verbose));
        }
        if let Some(reason) = &definition.callees.walk_incomplete {
            outln!("  callees: {}", walk_incomplete_line(reason, verbose));
        }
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
    emit_source_freshness(&report.definitions.source_freshness);
    outln!(
        "budget: {} total = {} definitions + {} per edge direction + {} blast radius",
        report.budget.total,
        report.budget.definitions,
        report.budget.edges_per_direction,
        report.budget.blast_radius
    );
    emit_blast_radius(&report.blast_radius, verbose);
}
