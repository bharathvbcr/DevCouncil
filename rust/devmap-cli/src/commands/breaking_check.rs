//! `devmap breaking-check`: run the shared `dc-breaking-check` engine over an
//! arbitrary git commit range (`--base <REV> --head <REV>`).

use std::path::PathBuf;

use anyhow::bail;
use dc_breaking_check::{
    BreakingCheckOptions, BreakingCheckReport, BreakingVerdict, DEFAULT_MIN_CONFIDENCE,
    DEFAULT_TRANSITIVE_DEPTH,
};

use crate::cli::{default_root_hint, root_parser, Cli};
use crate::commands::prgate_bundle::open_breaking_cache_store;
use crate::output::{open_for_read, ReadStore};

#[derive(clap::Args)]
#[group(id = "BreakingCheck")]
pub(crate) struct Args {
    /// Base git revision (branch, tag, or commit SHA).
    #[arg(long)]
    pub(crate) base: String,
    /// Head git revision (defaults to HEAD).
    #[arg(long, default_value = "HEAD")]
    pub(crate) head: String,
    /// Repository root path (defaults to current directory).
    #[arg(default_value_os_t = default_root_hint(), value_parser = root_parser())]
    pub(crate) path: PathBuf,
    /// Minimum edge confidence floor for caller impact.
    #[arg(long, default_value_t = DEFAULT_MIN_CONFIDENCE)]
    pub(crate) min_confidence: f32,
    /// Maximum transitive caller walk depth (1..=6).
    #[arg(long, default_value_t = DEFAULT_TRANSITIVE_DEPTH)]
    pub(crate) max_depth: usize,
    /// Disable reading and writing the generation-keyed SQLite cache.
    #[arg(long, default_value_t = false)]
    pub(crate) no_cache: bool,
    /// Skip API route impact and response-shape checks.
    #[arg(long, default_value_t = false)]
    pub(crate) no_routes: bool,
    /// Emit cache hit/miss telemetry to stderr (or stdout in human mode).
    #[arg(long, default_value_t = false)]
    pub(crate) debug_cache: bool,
    /// Exit non-zero if any blocking breaking change is found or the run is degraded.
    #[arg(long, default_value_t = false)]
    pub(crate) strict: bool,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let read_store = open_for_read(cli)?;
    let root = read_store.repo_root(&args.path)?;
    let opts = BreakingCheckOptions {
        min_confidence: args.min_confidence,
        max_transitive_depth: args.max_depth,
        use_cache: !args.no_cache,
        include_routes: !args.no_routes,
        expected_schema_version: devmap_store::CURRENT_SCHEMA_VERSION,
    };

    let cache_store = if !args.no_cache {
        open_breaking_cache_store(&read_store, &root)
    } else {
        None
    };

    let report = match &read_store {
        ReadStore::Plain(store) => dc_breaking_check::check_range_with_cache(
            &root,
            store,
            cache_store.as_ref(),
            &args.base,
            &args.head,
            &opts,
        ),
        ReadStore::Stacked(stacked) => dc_breaking_check::check_range_stacked_with_cache(
            &root,
            stacked,
            cache_store.as_ref(),
            &args.base,
            &args.head,
            &opts,
        ),
    };

    if args.debug_cache || cli.verbose {
        eprintln!(
            "breaking-check cache: range_hit={} file_hits={} file_misses={} evaluated={} skipped={} mode={}",
            report.cache_stats.range_cache_hit,
            report.cache_stats.file_cache_hits,
            report.cache_stats.file_cache_misses,
            report.cache_stats.files_evaluated,
            report.cache_stats.files_skipped_unchanged,
            report.cache_stats.extractor_mode,
        );
    }

    if cli.json {
        read_store.emit_answer(cli, serde_json::to_value(&report)?)?;
    } else {
        report_human(&report);
        read_store.warn_incomplete()?;
    }

    if args.strict && report.verdict != BreakingVerdict::Pass {
        let msg = format!(
            "breaking-check failed: verdict={}, {} blocking finding(s), {} degraded",
            report.verdict.as_str(),
            report.blocking_count,
            report.degraded.len(),
        );
        if cli.json {
            // `emit_store_answer` already wrote the structured `BreakingCheckReport`
            // to stdout; write the gate failure synchronously to stderr and
            // exit 1 directly so `main` does not append a second JSON object
            // to stdout (and the async progress worker cannot be cut off by
            // `process::exit`).
            eprintln!("Error: {msg}");
            std::process::exit(1);
        }
        bail!("{msg}");
    }

    Ok(())
}

fn report_human(report: &BreakingCheckReport) {
    outln!(
        "Breaking check ({}..{}): {}",
        &report.base_sha[..report.base_sha.len().min(12)],
        &report.head_sha[..report.head_sha.len().min(12)],
        report.verdict.as_str()
    );
    outln!(
        "  blocking={} advisory={} broken_callers={} transitive_broken={} updated_in_diff={} route_mismatches={}",
        report.blocking_count,
        report.advisory_count,
        report.broken_callers_count,
        report.transitive_broken_callers_count,
        report.updated_callers_count,
        report.route_mismatches_count,
    );
    for f in &report.findings {
        outln!(
            "  [{}] {}:{} {} — {}",
            if f.blocking { "BLOCK" } else { "INFO" },
            f.file_path,
            f.line,
            f.symbol_name,
            f.summary
        );
    }
    for d in &report.degraded {
        outln!("  [DEGRADED] {}: {}", d.code, d.message);
    }
}
