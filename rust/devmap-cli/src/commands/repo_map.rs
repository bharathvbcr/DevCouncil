use devmap_query::{RepoMapQuery, RepoMapReport, ResolutionAvailability};

use crate::cli::Cli;
use crate::output::{
    emit_text_footer, emit_truncation, emit_unavailable, emit_walk_incomplete, open_for_read,
    sanitize_terminal_text, ReadStore, TextFooter, WIDEN_BUDGET,
};

#[derive(clap::Args)]
#[group(id = "RepoMap")]
pub(crate) struct Args {
    /// Hard token budget for the ranked symbol rows (never exceeded).
    #[arg(short, long, default_value_t = devmap_query::DEFAULT_REPO_MAP_BUDGET)]
    pub(crate) budget: u32,

    /// Repository-relative path or prefix to boost in the PageRank teleport
    /// vector; repeatable. A prefix that matches no indexed file is refused.
    #[arg(long = "focus-path", value_name = "PATH")]
    pub(crate) focus_paths: Vec<String>,

    /// Restrict the map to files in this language (as the index labels it, e.g.
    /// rust, go, typescript); repeatable. A language no file has is refused.
    #[arg(long = "language", value_name = "LANG")]
    pub(crate) languages: Vec<String>,

    /// Include test files in the ranked symbol map.
    #[arg(long, default_value_t = false)]
    pub(crate) include_tests: bool,

    /// Minimum edge confidence admitted to the PageRank graph (0.0..=1.0).
    #[arg(long, default_value_t = 0.0)]
    pub(crate) min_confidence: f32,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let store = open_for_read(cli)?;
    let query = RepoMapQuery {
        budget: args.budget,
        focus_paths: args.focus_paths.clone(),
        languages: args.languages.clone(),
        include_tests: args.include_tests,
        min_confidence: args.min_confidence,
    };
    let payload = store.engine().repo_map(&query)?;
    if cli.json {
        store.emit_answer(cli, serde_json::to_value(&payload)?)
    } else {
        emit_repo_map(&payload, cli.verbose, &store)
    }
}

fn emit_repo_map(report: &RepoMapReport, verbose: bool, store: &ReadStore) -> anyhow::Result<()> {
    if let ResolutionAvailability::Unavailable { reason } = &report.resolution {
        emit_unavailable(reason);
        if let Some(action) = &report.recovery_action {
            outln!("recovery: {}", sanitize_terminal_text(&action.command));
        }
        store.warn_incomplete()?;
        return Ok(());
    }
    outln!(
        "repo-map: {} of {} symbol(s) (~{}/{} tokens)",
        report.shown,
        report.total,
        report.estimated_tokens,
        report.budget
    );
    let mut current_file: Option<&str> = None;
    for item in &report.items {
        let symbol = &item.symbol;
        if current_file != Some(symbol.file_path.as_str()) {
            outln!("{}", sanitize_terminal_text(&symbol.file_path));
            current_file = Some(symbol.file_path.as_str());
        }
        let sig = symbol
            .signature
            .as_deref()
            .or(symbol.signature_note.as_deref())
            .unwrap_or(&symbol.qualified_name);
        outln!(
            "  L{}-{}  [rank {:.4}]  {}  ({})  {}",
            symbol.start_line,
            symbol.end_line,
            item.rank,
            sanitize_terminal_text(&symbol.qualified_name),
            symbol.kind,
            sanitize_terminal_text(sig)
        );
    }
    emit_truncation(
        report.shown,
        report.hidden,
        report.total,
        report.truncated,
        Some(WIDEN_BUDGET),
    );
    if let Some(reason) = report.walk_incomplete.as_deref() {
        emit_walk_incomplete(reason, verbose);
    }
    emit_text_footer(
        &TextFooter::freshness_and_lane(Some(&report.source_freshness), Some(store)),
        verbose,
    )
}
