use anyhow::bail;

use crate::cli::Cli;
use crate::commands::prgate_bundle::open_breaking_cache_store;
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
    let cache_store = open_breaking_cache_store(&read_store, &root);
    let report = match &read_store {
        ReadStore::Plain(store) => dc_breaking_check::diff_check_store_with_cache(
            store,
            cache_store.as_ref(),
            &root,
            since,
            &options,
        )?,
        ReadStore::Stacked(stacked) => dc_breaking_check::diff_check_stacked_with_cache(
            stacked,
            cache_store.as_ref(),
            &root,
            since,
            &options,
        )?,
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

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn run_git(repo: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(repo)
            .args(args)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn unified_diff_check_fails_closed_with_corpus_gap_caveats_on_degraded_store() {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "devmap_cli_diff_check_degraded_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        run_git(&dir, &["init", "-b", "main"]);

        std::fs::write(dir.join("src/lib.py"), "def ok():\n    return 1\n").unwrap();
        run_git(&dir, &["add", "."]);
        run_git(&dir, &["commit", "-m", "base"]);
        let base_sha = run_git(&dir, &["rev-parse", "HEAD"]);

        std::fs::write(dir.join("src/lib.py"), "def ok():\n    return 2\n").unwrap();
        run_git(&dir, &["add", "."]);
        run_git(&dir, &["commit", "-m", "body change"]);
        let head_sha = run_git(&dir, &["rev-parse", "HEAD"]);

        let db_path = dir.join(".devmap.sqlite");
        let store = devmap_store::Store::open(&db_path).expect("open store");
        drop(store);

        let conn = rusqlite::Connection::open(&db_path).expect("raw sqlite");
        let analysis_json =
            r#"{"status":{"Partial":{"reason":"3 file(s) had partial_parse regions"}}}"#;
        conn.execute(
            "INSERT INTO generations (created_at, head_sha, analysis_json)
             VALUES (1.0, ?1, ?2)",
            rusqlite::params![&head_sha, analysis_json],
        )
        .unwrap();
        drop(conn);

        let store = devmap_store::Store::open(&db_path).expect("reopen store");
        let options = devmap_query::DiffCheckOptions {
            head: Some(head_sha),
            ..devmap_query::DiffCheckOptions::default()
        };
        let report =
            dc_breaking_check::diff_check_store(&store, &dir, &base_sha, &options).expect("run");

        assert!(!report.complete, "degraded store must set complete=false");
        assert!(
            report.degraded.iter().any(|d| d.code == "analysis_partial"),
            "expected analysis_partial in degraded: {:?}",
            report.degraded
        );
        assert!(
            !report.completeness.honesty.is_empty(),
            "expected non-empty honesty caveats"
        );
        assert!(
            !report.completeness.honesty.is_clean(),
            "expected honesty.is_clean() == false"
        );
        assert!(
            report
                .completeness
                .walk_incomplete
                .as_deref()
                .is_some_and(|s| s.contains("3 file(s) had partial_parse regions")),
            "expected walk_incomplete to include partial_parse reason: {:?}",
            report.completeness.walk_incomplete
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
