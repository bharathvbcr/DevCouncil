use anyhow::bail;

use crate::cli::Cli;
use crate::output::{emit_completeness_footer, open_for_read, ReadStore};

#[derive(clap::Args)]
#[group(id = "DiffCheck")]
pub(crate) struct Args {
    /// Base revision to compare against (`<since>..HEAD`).
    #[arg(long)]
    pub(crate) since: String,
    /// Optional post-image revision (defaults to the store's indexed HEAD).
    #[arg(long)]
    pub(crate) head: Option<String>,
    /// Minimum caller edge confidence for breaking-change caller reporting.
    #[arg(long, default_value_t = devmap_query::PREVIEW_CALLER_MIN_CONFIDENCE)]
    pub(crate) min_confidence: f32,
    /// Maximum files scanned for API route shape checks.
    #[arg(long, default_value_t = 5_000)]
    pub(crate) max_files: usize,
    /// Maximum per-file bytes scanned for API route shape checks.
    #[arg(long, default_value_t = 1 << 20)]
    pub(crate) max_file_bytes: u64,
    /// Exit non-zero if any breaking finding is reported or the run is degraded/incomplete.
    #[arg(long, default_value_t = false)]
    pub(crate) strict: bool,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args {
        since,
        head,
        min_confidence,
        max_files,
        max_file_bytes,
        strict,
    } = args;
    let read_store = open_for_read(cli)?;
    let root = read_store.repo_root(&cli.root_hint())?;
    let options = devmap_query::DiffCheckOptions {
        head: head.clone(),
        min_confidence: *min_confidence,
        max_route_files: *max_files,
        max_route_file_bytes: *max_file_bytes,
        ..devmap_query::DiffCheckOptions::default()
    };
    let report = match &read_store {
        ReadStore::Plain(store) => devmap_query::diff_check_store(store, &root, since, &options)?,
        ReadStore::Stacked(stacked) => {
            devmap_query::diff_check_stacked(stacked, &root, since, &options)?
        }
    };
    if cli.json {
        read_store.emit_answer(cli, serde_json::to_value(&report)?)?;
    } else {
        emit_diff_check(&report);
        emit_completeness_footer(&report, Some(&read_store), cli.verbose)?;
    }

    if *strict && (!report.findings.is_empty() || !report.complete || !report.degraded.is_empty()) {
        let msg = format!(
            "diff-check failed: {} breaking finding(s), {} degraded, complete={}",
            report.findings.len(),
            report.degraded.len(),
            report.complete,
        );
        if cli.json {
            // `emit_store_answer` already wrote the structured JSON report to
            // stdout; write the gate failure synchronously to stderr and exit
            // 1 directly so `main` does not append a second JSON object to
            // stdout (and the async progress worker cannot be cut off by
            // `process::exit`).
            eprintln!("Error: {msg}");
            std::process::exit(1);
        }
        bail!("{msg}");
    }

    Ok(())
}

fn emit_diff_check(report: &devmap_query::DiffCheckReport) {
    outln!(
        "{}: {} file(s) checked ({} non-source skipped), {} breaking finding(s), {} degraded",
        report.change,
        report.files_checked,
        report.files_skipped_non_source,
        report.findings.len(),
        report.degraded.len(),
    );
    for finding in &report.findings {
        match finding.kind {
            devmap_query::DiffCheckFindingKind::BreakingSymbolRemoved
            | devmap_query::DiffCheckFindingKind::BreakingSignatureChanged => {
                outln!(
                    "  {}  {}  ({} caller(s))",
                    finding.kind.as_str(),
                    finding.qualified_name.as_deref().unwrap_or(&finding.path),
                    finding.broken_callers.len(),
                );
            }
            devmap_query::DiffCheckFindingKind::ApiShapeMismatch => {
                outln!(
                    "  {}  {} {}  missing: {}",
                    finding.kind.as_str(),
                    finding.verb.as_deref().unwrap_or("ANY"),
                    finding.route.as_deref().unwrap_or(""),
                    finding.missing_in_handler.join(", "),
                );
            }
        }
    }
    for deg in &report.degraded {
        if let Some(path) = &deg.path {
            outln!("  degraded [{}] ({path}): {}", deg.code, deg.reason);
        } else {
            outln!("  degraded [{}]: {}", deg.code, deg.reason);
        }
    }
}
