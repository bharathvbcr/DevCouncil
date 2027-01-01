//! Thin adapter delegating `devmap diff-check` onto the unified `dc-breaking-check` engine.
//!
//! Projects [`BreakingCheckReport`] into [`devmap_query::DiffCheckReport`] while
//! preserving all backward-compatible JSON keys (`change`, `complete`, `findings`,
//! `degraded`, `completeness`) and enforcing `complete = report.degraded.is_empty()
//! && report.honesty.is_clean()`.

use std::path::Path;

use anyhow::Result;
use devmap_query::{
    CompositeCompleteness, DiffCheckDegraded, DiffCheckFinding, DiffCheckFindingKind,
    DiffCheckOptions, DiffCheckReport, HonestyCategory, HonestyCaveat, IndexState, PreviewCaller,
    RecoveryAction, SourceFreshness, StackedStore,
};
use devmap_store::Store;

use crate::engine::{check_range_cancellable, check_range_stacked_cancellable};
use crate::model::{
    BreakingCheckOptions, BreakingCheckReport, SymbolDeltaKind, DEFAULT_TRANSITIVE_DEPTH,
};

/// Evaluate `diff-check` over a standalone [`Store`] by delegating to `dc-breaking-check`.
pub fn diff_check_store(
    store: &Store,
    root: &Path,
    since: &str,
    options: &DiffCheckOptions,
) -> Result<DiffCheckReport> {
    diff_check_store_with_cache(store, None, root, since, options)
}

/// Evaluate `diff-check` over a standalone [`Store`] with an optional writable cache store.
pub fn diff_check_store_with_cache(
    store: &Store,
    cache_store: Option<&Store>,
    root: &Path,
    since: &str,
    options: &DiffCheckOptions,
) -> Result<DiffCheckReport> {
    let freshness = SourceFreshness::from_store(store.query_source_freshness());
    if store.latest_generation_id()?.is_none() {
        let mut report = DiffCheckReport::unbuilt(since, RecoveryAction::for_repo_root(root));
        report.completeness.source_freshness = freshness;
        return Ok(report);
    }

    let indexed_head = store.latest_generation_head_sha()?;
    let head_rev = resolve_head_rev(options, indexed_head.as_deref());
    let opts = breaking_opts(options);

    let report = check_range_cancellable(
        root,
        store,
        cache_store,
        since,
        &head_rev,
        &opts,
        &options.cancel,
    );

    let missing_paths = missing_indexed_paths(&report, indexed_head.as_deref(), |path| {
        Ok(store.latest_extraction_for_path(path)?.is_some())
    })?;

    Ok(project_breaking_report_to_diff_check(
        report,
        root,
        freshness,
        missing_paths,
    ))
}

/// Evaluate `diff-check` over a [`StackedStore`] by delegating to `dc-breaking-check`.
pub fn diff_check_stacked(
    stacked: &StackedStore,
    root: &Path,
    since: &str,
    options: &DiffCheckOptions,
) -> Result<DiffCheckReport> {
    diff_check_stacked_with_cache(stacked, None, root, since, options)
}

/// Evaluate `diff-check` over a [`StackedStore`] with an optional writable cache store.
pub fn diff_check_stacked_with_cache(
    stacked: &StackedStore,
    cache_store: Option<&Store>,
    root: &Path,
    since: &str,
    options: &DiffCheckOptions,
) -> Result<DiffCheckReport> {
    let freshness = stacked.delta_source_freshness();
    if stacked.base_store().latest_generation_id()?.is_none() {
        let mut report = DiffCheckReport::unbuilt(since, RecoveryAction::for_repo_root(root));
        report.completeness.source_freshness = freshness;
        return Ok(report);
    }

    let head_rev = resolve_head_rev(options, None);
    let opts = breaking_opts(options);

    let report = check_range_stacked_cancellable(
        root,
        stacked,
        cache_store,
        since,
        &head_rev,
        &opts,
        &options.cancel,
    );

    let missing_paths = missing_indexed_paths(&report, Some(report.head_sha.as_str()), |path| {
        Ok(stacked.latest_extraction_for_path(path)?.is_some())
    })?;

    Ok(project_breaking_report_to_diff_check(
        report,
        root,
        freshness,
        missing_paths,
    ))
}

fn resolve_head_rev(options: &DiffCheckOptions, indexed_head: Option<&str>) -> String {
    match options.head.as_deref() {
        Some(h) => h.to_string(),
        None => indexed_head
            .filter(|s| !s.is_empty() && *s != "unavailable")
            .unwrap_or("HEAD")
            .to_string(),
    }
}

fn breaking_opts(options: &DiffCheckOptions) -> BreakingCheckOptions {
    BreakingCheckOptions {
        min_confidence: options.min_confidence,
        max_transitive_depth: DEFAULT_TRANSITIVE_DEPTH,
        use_cache: true,
        include_routes: true,
        expected_schema_version: devmap_store::CURRENT_SCHEMA_VERSION,
    }
}

fn missing_indexed_paths(
    report: &BreakingCheckReport,
    indexed_head: Option<&str>,
    has_extraction: impl Fn(&str) -> Result<bool>,
) -> Result<Vec<String>> {
    let store_at_base = indexed_head == Some(report.base_sha.as_str());
    let store_at_head = indexed_head == Some(report.head_sha.as_str());
    let mut missing = Vec::new();
    for file in &report.files {
        if file.status == "deleted" && !store_at_base && store_at_head {
            continue;
        }
        if file.status == "added" && store_at_base && !store_at_head {
            continue;
        }
        if !has_extraction(&file.file_path)? {
            missing.push(file.file_path.clone());
        }
    }
    Ok(missing)
}

/// Project a [`BreakingCheckReport`] into a backward-compatible [`DiffCheckReport`].
pub fn project_breaking_report_to_diff_check(
    report: BreakingCheckReport,
    root: &Path,
    source_freshness: SourceFreshness,
    missing_indexed_paths: Vec<String>,
) -> DiffCheckReport {
    let mut findings: Vec<DiffCheckFinding> = Vec::new();

    for file in &report.files {
        for sym in &file.symbols {
            let kind = match sym.change {
                SymbolDeltaKind::Removed => DiffCheckFindingKind::BreakingSymbolRemoved,
                SymbolDeltaKind::SignatureChanged | SymbolDeltaKind::DeclarationChanged => {
                    DiffCheckFindingKind::BreakingSignatureChanged
                }
                SymbolDeltaKind::BodyChanged | SymbolDeltaKind::Added => continue,
            };

            let broken_callers: Vec<PreviewCaller> = file
                .callers
                .iter()
                .filter(|c| c.target_symbol == sym.qualified_name && !c.updated_in_diff)
                .map(|c| PreviewCaller {
                    target_symbol: c.target_symbol.clone(),
                    caller_file: c.caller_file.clone(),
                    caller_symbol: c.caller_symbol.clone(),
                    confidence: c.confidence,
                })
                .collect();

            if !broken_callers.is_empty() {
                findings.push(DiffCheckFinding {
                    kind,
                    path: file.file_path.clone(),
                    line: Some(sym.line),
                    symbol: Some(sym.symbol_name.clone()),
                    qualified_name: Some(sym.qualified_name.clone()),
                    route: None,
                    verb: None,
                    broken_callers,
                    missing_in_handler: Vec::new(),
                });
            }
        }
    }

    for rc in &report.route_contracts {
        if !rc.missing_in_handler.is_empty() && rc.blocking {
            findings.push(DiffCheckFinding {
                kind: DiffCheckFindingKind::ApiShapeMismatch,
                path: rc.handler_file.clone().unwrap_or_default(),
                line: None,
                symbol: None,
                qualified_name: None,
                route: Some(rc.route.clone()),
                verb: Some(rc.verb.clone()),
                broken_callers: Vec::new(),
                missing_in_handler: rc.missing_in_handler.clone(),
            });
        }
    }

    findings.sort_by(|a, b| {
        (a.kind, &a.path, &a.qualified_name, &a.route).cmp(&(
            b.kind,
            &b.path,
            &b.qualified_name,
            &b.route,
        ))
    });

    let mut degraded: Vec<DiffCheckDegraded> = report
        .degraded
        .iter()
        .map(|d| DiffCheckDegraded {
            code: d.code.clone(),
            path: d.path.clone(),
            reason: d.message.clone(),
        })
        .collect();

    let mut completeness = CompositeCompleteness {
        truncated: false,
        walk_incomplete: report.walk_incomplete.clone(),
        honesty: report.honesty.clone(),
        source_freshness: source_freshness.clone(),
    };

    for path in missing_indexed_paths {
        let reason = format!("changed source file `{path}` is missing from the DevMap index");
        let msg = format!("[file_not_indexed] ({path}): {reason}");
        degraded.push(DiffCheckDegraded {
            code: "file_not_indexed".to_string(),
            path: Some(path),
            reason,
        });
        completeness.push_caveat(HonestyCaveat::coverage_gap(
            HonestyCategory::CoverageGap,
            None,
            msg,
        ));
    }

    degraded.sort_by(|a, b| (&a.code, &a.path, &a.reason).cmp(&(&b.code, &b.path, &b.reason)));
    degraded.dedup();

    let cancelled = degraded.iter().any(|d| d.code == "cancelled");
    let complete = degraded.is_empty() && completeness.honesty.is_clean() && !cancelled;

    let (index_state, recovery_action) = if source_freshness.fresh == Some(false) {
        (IndexState::Stale, Some(RecoveryAction::for_repo_root(root)))
    } else if report.index_state == IndexState::Unbuilt {
        (
            IndexState::Unbuilt,
            Some(RecoveryAction::for_repo_root(root)),
        )
    } else {
        (IndexState::Ready, None)
    };

    let files_checked = report.cache_stats.files_evaluated;
    let files_skipped_non_source = report.cache_stats.files_skipped_unchanged;
    let files_total = files_checked + files_skipped_non_source;
    let change = format!("{}..{}", report.base_sha, report.head_sha);

    DiffCheckReport {
        index_state,
        recovery_action,
        completeness,
        change,
        base_sha: report.base_sha,
        head_sha: report.head_sha,
        complete,
        cancelled,
        files_total,
        files_checked,
        files_skipped_non_source,
        findings,
        degraded,
    }
}
