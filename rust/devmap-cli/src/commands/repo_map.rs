use devmap_query::RepoMapQuery;

use crate::cli::Cli;
use crate::output::{emit_truncation, open_for_read, WIDEN_BUDGET};

#[derive(clap::Args)]
#[group(id = "RepoMap")]
pub(crate) struct Args {
    /// Token budget for the whole-repository PageRank symbol map.
    #[arg(short, long, default_value_t = 2000)]
    pub(crate) budget: u32,

    /// Repository-relative paths or prefixes to boost in PageRank personalization.
    #[arg(long = "focus-path", value_name = "PATH")]
    pub(crate) focus_paths: Vec<String>,

    /// Restrict included symbols to these languages (e.g. rust, go, typescript).
    #[arg(long = "language", value_name = "LANG")]
    pub(crate) languages: Vec<String>,

    /// Include test files in the ranked symbol map.
    #[arg(long, default_value_t = false)]
    pub(crate) include_tests: bool,

    /// Minimum edge confidence to include in PageRank graph ranking (0.0..=1.0).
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
        store.emit_answer(cli, serde_json::to_value(&payload)?)?;
    } else {
        emit_repo_map(&payload);
        store.warn_incomplete()?;
    }
    Ok(())
}

fn emit_repo_map(report: &devmap_query::RepoMapReport) {
    outln!(
        "repo-map: {} of {} symbol(s) (~{}/{} tokens)",
        report.shown,
        report.total,
        report.estimated_tokens,
        report.budget
    );
    let mut current_file: Option<&str> = None;
    for item in &report.items {
        if current_file != Some(item.file_path.as_str()) {
            outln!("{}", item.file_path);
            current_file = Some(item.file_path.as_str());
        }
        let sig = item
            .signature
            .as_deref()
            .or(item.signature_note.as_deref())
            .unwrap_or(&item.qualified_name);
        let sig_one_line: String = sig
            .chars()
            .map(|ch| if ch == '\n' || ch == '\r' { ' ' } else { ch })
            .collect();
        outln!(
            "  L{}-{}  [rank {:.4}]  {}  ({})  {}",
            item.start_line,
            item.end_line,
            item.rank,
            item.qualified_name,
            item.kind,
            sig_one_line
        );
    }
    emit_truncation(
        report.shown,
        report.total.saturating_sub(report.shown),
        report.total,
        report.truncated,
        Some(WIDEN_BUDGET),
    );
}
