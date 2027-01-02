//! Core breaking-change evaluation engine for git commit ranges and in-memory buffers.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use devmap_extract::secret::{is_secret_path, WITHHELD_SECRET_PATH};
use devmap_query::overlay::WorktreeOverlay;
use devmap_query::{Cancel, HonestyCategory, HonestyCaveat, HonestyEnvelope, StackedStore};
use devmap_store::{Store, RESOLUTION_REUSE_EPOCH};

use crate::cache::{range_variant, worktree_state, CachedVerdict};
use crate::callers::{
    resolve_callers_transitive, resolve_callers_transitive_from, CallerSource, DiffUpdateContext,
    ResolvedCallers, MAX_TRANSITIVE_CALLERS,
};
use crate::extract::{active_extractor_mode, extract_file_decls, extract_file_decls_with_cache};
use crate::git::{
    changed_file_set, diff_changed_files, diff_changed_lines, file_changed_lines, normalize_path,
    resolve_commit_oid, show_file_at_rev, FileStatus,
};
use crate::model::{
    BreakingCheckOptions, BreakingCheckReport, BreakingFinding, BreakingFindingKind,
    BreakingSeverity, BreakingVerdict, CacheStats, CachedSymbolDecl, DegradedReason,
    FileBreakingDelta, RouteContractFinding, SymbolDelta, SymbolDeltaKind, SCHEMA_VERSION,
};
use crate::routes::{
    evaluate_route_contracts, evaluate_route_contracts_stacked, ChangedFiles, FileBefore,
    RouteCheck,
};

#[derive(Clone, Copy)]
enum BreakingCheckSource<'a> {
    Plain(&'a Store),
    Stacked(&'a StackedStore),
}

impl<'a> BreakingCheckSource<'a> {
    fn primary_store(self) -> &'a Store {
        match self {
            Self::Plain(store) => store,
            Self::Stacked(stacked) => stacked.base_store(),
        }
    }

    fn caller_source(self) -> CallerSource<'a> {
        match self {
            Self::Plain(store) => CallerSource::Plain(store),
            Self::Stacked(stacked) => CallerSource::Stacked(stacked),
        }
    }

    /// What a stacked lane lays over [`Self::primary_store`].
    fn delta(self) -> Option<&'a WorktreeOverlay> {
        match self {
            Self::Plain(_) => None,
            Self::Stacked(stacked) => Some(stacked.overlay()),
        }
    }

    /// The extractor and resolver whose output the check answers from. An edge of
    /// a lane's delta is resolved by the running binary.
    fn built_by(self) -> anyhow::Result<String> {
        let base = self.primary_store().latest_generation_built_by()?;
        let Self::Stacked(stacked) = self else {
            return Ok(base);
        };
        let delta = stacked
            .delta_store()
            .map(|delta| delta.extraction_schema_version())
            .transpose()?
            .flatten();
        Ok(format!(
            "{base};delta=extract-v{},epoch={RESOLUTION_REUSE_EPOCH}",
            delta.as_deref().unwrap_or("none")
        ))
    }

    fn evaluate_routes(
        self,
        repo_root: &Path,
        changed: ChangedFiles<'_>,
        cancel: &Cancel,
    ) -> anyhow::Result<Option<RouteCheck>> {
        match self {
            Self::Plain(store) => evaluate_route_contracts(repo_root, store, changed, cancel),
            Self::Stacked(stacked) => {
                evaluate_route_contracts_stacked(repo_root, stacked, changed, cancel)
            }
        }
    }
}

/// Evaluate breaking changes across an arbitrary git commit range `base_rev..head_rev`.
///
/// Reuses generation-keyed SQLite caches in `devmap-store`:
/// - Range verdict cache keyed by `(base_sha, head_sha, generation_id)` and what else
///   decides a verdict ([`range_variant`], [`CachedVerdict`])
/// - Per-file declaration hash cache keyed by `(file_path, content_sha256, extractor)`
pub fn check_range(
    repo_root: &Path,
    store: &Store,
    base_rev: &str,
    head_rev: &str,
    opts: &BreakingCheckOptions,
) -> BreakingCheckReport {
    check_range_with_cache(repo_root, store, None, base_rev, head_rev, opts)
}

/// Evaluate breaking changes over a standalone [`Store`], reading and persisting
/// `breaking_file_decl_cache` and `breaking_range_verdict_cache` entries in an
/// optional writable `cache_store`.
pub fn check_range_with_cache(
    repo_root: &Path,
    store: &Store,
    cache_store: Option<&Store>,
    base_rev: &str,
    head_rev: &str,
    opts: &BreakingCheckOptions,
) -> BreakingCheckReport {
    check_range_cancellable(
        repo_root,
        store,
        cache_store,
        base_rev,
        head_rev,
        opts,
        &Cancel::new(),
    )
}

/// [`check_range_with_cache`], stopped when `cancel` is tripped. A stopped run
/// carries a degraded row and caches no verdict; the per-file declarations it
/// had finished stay cached for the next run.
pub fn check_range_cancellable(
    repo_root: &Path,
    store: &Store,
    cache_store: Option<&Store>,
    base_rev: &str,
    head_rev: &str,
    opts: &BreakingCheckOptions,
    cancel: &Cancel,
) -> BreakingCheckReport {
    check_range_source(
        repo_root,
        BreakingCheckSource::Plain(store),
        cache_store,
        (base_rev, head_rev),
        opts,
        cancel,
    )
}

/// Evaluate breaking changes over a [`StackedStore`] worktree (immutable base
/// snapshot + per-worktree delta store).
pub fn check_range_stacked(
    repo_root: &Path,
    stacked: &StackedStore,
    base_rev: &str,
    head_rev: &str,
    opts: &BreakingCheckOptions,
) -> BreakingCheckReport {
    check_range_stacked_with_cache(repo_root, stacked, None, base_rev, head_rev, opts)
}

/// Evaluate breaking changes over a [`StackedStore`] worktree, persisting
/// `breaking_file_decl_cache` and `breaking_range_verdict_cache` entries in an
/// optional durable writable `cache_store`.
pub fn check_range_stacked_with_cache(
    repo_root: &Path,
    stacked: &StackedStore,
    cache_store: Option<&Store>,
    base_rev: &str,
    head_rev: &str,
    opts: &BreakingCheckOptions,
) -> BreakingCheckReport {
    check_range_stacked_cancellable(
        repo_root,
        stacked,
        cache_store,
        base_rev,
        head_rev,
        opts,
        &Cancel::new(),
    )
}

/// [`check_range_stacked_with_cache`], stopped when `cancel` is tripped.
pub fn check_range_stacked_cancellable(
    repo_root: &Path,
    stacked: &StackedStore,
    cache_store: Option<&Store>,
    base_rev: &str,
    head_rev: &str,
    opts: &BreakingCheckOptions,
    cancel: &Cancel,
) -> BreakingCheckReport {
    check_range_source(
        repo_root,
        BreakingCheckSource::Stacked(stacked),
        cache_store,
        (base_rev, head_rev),
        opts,
        cancel,
    )
}

fn check_range_source(
    repo_root: &Path,
    source: BreakingCheckSource<'_>,
    cache_store: Option<&Store>,
    (base_rev, head_rev): (&str, &str),
    opts: &BreakingCheckOptions,
    cancel: &Cancel,
) -> BreakingCheckReport {
    let mode = active_extractor_mode();
    let store = source.primary_store();

    // 1. Fail closed on store schema drift.
    if let Err(reason) = verify_store_schema(store, opts.expected_schema_version) {
        return BreakingCheckReport::degraded(base_rev, head_rev, None, reason, mode);
    }

    // 2. Canonicalize base & head commit OIDs so cache keys are stable.
    let base_sha = match resolve_commit_oid(repo_root, base_rev) {
        Ok(oid) => oid,
        Err(err) => {
            return BreakingCheckReport::degraded(
                base_rev,
                head_rev,
                None,
                DegradedReason {
                    code: "git_rev_invalid".to_string(),
                    path: None,
                    message: format!("failed to resolve base revision {base_rev:?}: {err}"),
                },
                mode,
            );
        }
    };
    let head_sha = match resolve_commit_oid(repo_root, head_rev) {
        Ok(oid) => oid,
        Err(err) => {
            return BreakingCheckReport::degraded(
                &base_sha,
                head_rev,
                None,
                DegradedReason {
                    code: "git_rev_invalid".to_string(),
                    path: None,
                    message: format!("failed to resolve head revision {head_rev:?}: {err}"),
                },
                mode,
            );
        }
    };

    // 3. Read latest generation id from the store.
    let generation_id = match store.latest_generation_id() {
        Ok(id) => id,
        Err(err) => {
            return BreakingCheckReport::degraded(
                &base_sha,
                &head_sha,
                None,
                DegradedReason {
                    code: "store_read_error".to_string(),
                    path: None,
                    message: format!("failed to read store generation: {err}"),
                },
                mode,
            );
        }
    };

    let cancelled = || {
        BreakingCheckReport::degraded(
            &base_sha,
            &head_sha,
            generation_id,
            DegradedReason {
                code: "cancelled".to_string(),
                path: None,
                message: "breaking-check was cancelled before it finished".to_string(),
            },
            mode,
        )
    };

    // 3b. Inspect store corpus health (analysis status and pattern-recovered/parse-failed gaps)
    //     so degraded stores fail closed and never serve or populate range-verdict cache entries.
    let mut degraded: Vec<DegradedReason> = Vec::new();
    let mut envelope = collect_store_honesty(source, &mut degraded);

    // 4. Range-level cache lookup. An index whose content or makers cannot be
    //    named cannot be told from another one, so nothing is cached for it.
    let indexed = opts
        .use_cache
        .then(|| store.latest_file_hashes().ok())
        .flatten();
    let on_disk = || {
        let indexed = indexed.as_ref()?;
        Some(worktree_state(repo_root, indexed, source.delta()))
    };
    let variant = indexed.as_ref().and_then(|indexed| {
        let built_by = source.built_by().ok()?;
        Some(range_variant(indexed, source.delta(), &built_by, opts))
    });
    if degraded.is_empty() && !envelope.honesty.has_warnings() {
        if let Some(variant) = variant.as_deref() {
            if let Some(gen_id) = generation_id {
                let cached_raw = cache_store
                    .and_then(|cs| {
                        cs.get_breaking_range_verdict(&base_sha, &head_sha, gen_id, variant)
                            .ok()
                            .flatten()
                    })
                    .or_else(|| {
                        store
                            .get_breaking_range_verdict(&base_sha, &head_sha, gen_id, variant)
                            .ok()
                            .flatten()
                    });
                if let Some(cached_json) = cached_raw {
                    if let Ok(cached) = serde_json::from_str::<CachedVerdict>(&cached_json) {
                        if cached.scanned.is_none() || cached.scanned == on_disk() {
                            let mut cached_report = cached.report;
                            cached_report.cache_stats.range_cache_hit = true;
                            return cached_report;
                        }
                    }
                }
            }
        }
    }

    // 5. Collect changed files and post-image diff hunks.
    let changed_files = match diff_changed_files(repo_root, &base_sha, &head_sha) {
        Ok(files) => files,
        Err(err) => {
            return BreakingCheckReport::degraded(
                &base_sha,
                &head_sha,
                generation_id,
                DegradedReason {
                    code: "git_diff_failed".to_string(),
                    path: None,
                    message: format!("failed to diff {base_sha}..{head_sha}: {err}"),
                },
                mode,
            );
        }
    };
    // Without the hunks every caller in a changed file counts as updated, so
    // a break found stands and a caller left behind may be missed.
    let hunks = diff_changed_lines(repo_root, &base_sha, &head_sha).map_err(|err| {
        degraded.push(DegradedReason {
            code: "git_diff_failed".to_string(),
            path: None,
            message: format!("failed to read changed lines {base_sha}..{head_sha}: {err}"),
        });
    });
    let hunks_read = hunks.is_ok();

    let mut diff_ctx = DiffUpdateContext {
        changed_files: changed_file_set(&changed_files),
        changed_lines: hunks.unwrap_or_default(),
        modified_symbols: BTreeSet::new(),
        post_symbol_spans: BTreeMap::new(),
    };

    let mut cache_stats = CacheStats {
        extractor_mode: mode.to_string(),
        ..CacheStats::default()
    };

    // First pass: extract base & head declarations for each eligible source file
    // so `diff_ctx` knows every symbol modified in the PR before caller walks.
    struct PendingFileEval {
        path: String,
        status: String,
        cache_hit: bool,
        symbols: Vec<SymbolDelta>,
        degraded_reason: Option<String>,
    }

    let mut pending: Vec<PendingFileEval> = Vec::with_capacity(changed_files.len());

    for cf in &changed_files {
        if cancel.is_cancelled() {
            return cancelled();
        }
        if !devmap_extract::is_indexable_source(&cf.path) {
            cache_stats.files_skipped_unchanged += 1;
            continue;
        }
        cache_stats.files_evaluated += 1;

        let base_path = cf.old_path.as_deref().unwrap_or(&cf.path);
        let base_src = match cf.status {
            FileStatus::Added => Ok(None),
            _ => show_file_at_rev(repo_root, &base_sha, base_path),
        };
        let head_src = match cf.status {
            FileStatus::Deleted => Ok(None),
            _ => show_file_at_rev(repo_root, &head_sha, &cf.path),
        };

        let (base_src, head_src) = match (base_src, head_src) {
            (Ok(b), Ok(h)) => (b, h),
            (Err(e), _) | (_, Err(e)) => {
                let msg = format!("unable to read file blob: {e}");
                degraded.push(DegradedReason {
                    code: "file_blob_unreadable".to_string(),
                    path: Some(cf.path.clone()),
                    message: msg.clone(),
                });
                pending.push(PendingFileEval {
                    path: cf.path.clone(),
                    status: cf.status.as_str().to_string(),
                    cache_hit: false,
                    symbols: Vec::new(),
                    degraded_reason: Some(msg),
                });
                continue;
            }
        };

        let edited = matches!(cf.status, FileStatus::Modified | FileStatus::Renamed);
        if hunks_read && edited && !diff_ctx.changed_lines.contains_key(&cf.path) {
            let lines = if cf.content_changed {
                file_changed_lines(repo_root, &base_sha, &head_sha, cf)
            } else {
                Some(Vec::new())
            };
            if let Some(lines) = lines {
                diff_ctx.changed_lines.insert(cf.path.clone(), lines);
            } else {
                let path = if is_secret_path(&cf.path) {
                    WITHHELD_SECRET_PATH
                } else {
                    &cf.path
                };
                degraded.push(DegradedReason {
                    code: "git_diff_failed".to_string(),
                    path: Some(path.to_string()),
                    message: "failed to read the changed lines of a file".to_string(),
                });
            }
        }

        let mut file_all_cached = true;
        let base_decls = match base_src.as_deref() {
            Some(src) => {
                let (decls, hit) = extract_file_decls_with_cache(
                    store,
                    cache_store,
                    base_path,
                    src,
                    opts.use_cache,
                );
                if hit {
                    cache_stats.file_cache_hits += 1;
                } else {
                    cache_stats.file_cache_misses += 1;
                    file_all_cached = false;
                }
                decls
            }
            None => Vec::new(),
        };
        let head_decls = match head_src.as_deref() {
            Some(src) => {
                let (decls, hit) = extract_file_decls_with_cache(
                    store,
                    cache_store,
                    &cf.path,
                    src,
                    opts.use_cache,
                );
                if hit {
                    cache_stats.file_cache_hits += 1;
                } else {
                    cache_stats.file_cache_misses += 1;
                    file_all_cached = false;
                }
                decls
            }
            None => Vec::new(),
        };

        for sym in &head_decls {
            diff_ctx
                .post_symbol_spans
                .entry(sym.qualified_name.clone())
                .or_default()
                .push((sym.start_line, sym.end_line));
        }

        let symbols = diff_declarations(&base_decls, &head_decls);
        // A rename gives every symbol a new qualified name, so only the changed
        // lines tell which of them were edited.
        if cf.status != FileStatus::Renamed {
            for delta in &symbols {
                diff_ctx
                    .modified_symbols
                    .insert(delta.qualified_name.clone());
            }
        }

        pending.push(PendingFileEval {
            path: cf.path.clone(),
            status: cf.status.as_str().to_string(),
            cache_hit: file_all_cached,
            symbols,
            degraded_reason: None,
        });
    }

    // Second pass: resolve direct and transitive callers for each file's at-risk symbols.
    let mut file_deltas: Vec<FileBreakingDelta> = Vec::with_capacity(pending.len());
    for item in pending {
        let at_risk: Vec<String> = item
            .symbols
            .iter()
            .filter(|s| s.change.can_break_callers())
            .map(|s| s.qualified_name.clone())
            .collect();

        let (callers, ambiguous_callers) = match resolve_callers_transitive_from(
            source.caller_source(),
            &at_risk,
            &item.path,
            opts.min_confidence,
            opts.max_transitive_depth,
            &diff_ctx,
            cancel,
        ) {
            Ok(res) => {
                record_caller_walk_gaps(&item.path, &res, &mut degraded, &mut envelope);
                (res.callers, res.ambiguous_callers)
            }
            Err(err) => {
                degraded.push(DegradedReason {
                    code: "caller_resolution_failed".to_string(),
                    path: Some(item.path.clone()),
                    message: format!("failed to resolve callers: {err}"),
                });
                (Vec::new(), 0)
            }
        };

        file_deltas.push(FileBreakingDelta {
            file_path: item.path,
            status: item.status,
            cache_hit: item.cache_hit,
            symbols: item.symbols,
            callers,
            ambiguous_callers,
            degraded_reason: item.degraded_reason,
        });
    }

    // Third pass: unified route contract & API impact checks.
    let mut scanned = None;
    let route_contracts = if opts.include_routes && generation_id.is_some() {
        // Taken before the scan, so that an edit made during it is not missed.
        let on_disk_before = on_disk();
        let before = |path: &str| {
            let changed = changed_files.iter().find(|cf| cf.path == path);
            if changed.is_some_and(|cf| cf.status == FileStatus::Added) {
                return Ok(None);
            }
            let path = changed
                .and_then(|cf| cf.old_path.as_deref())
                .unwrap_or(path);
            let source = show_file_at_rev(repo_root, &base_sha, path)?;
            // A file that the range changes and does not add was there. Any other
            // one can be a file that git does not hold.
            if changed.is_some() && source.is_none() {
                anyhow::bail!("the earlier version is not readable text");
            }
            let Some(source) = source else {
                return Ok(None);
            };
            let (decls, _) =
                extract_file_decls_with_cache(store, cache_store, path, &source, opts.use_cache);
            Ok(Some(FileBefore {
                path: path.to_string(),
                source,
                decls,
            }))
        };
        let changed = ChangedFiles {
            paths: &diff_ctx.changed_files,
            before: &before,
        };
        match source.evaluate_routes(repo_root, changed, cancel) {
            Ok(Some(check)) => {
                scanned = on_disk_before;
                // What was found stands; "nothing found" would not.
                degraded.extend(check.degraded());
                check.findings
            }
            Ok(None) => Vec::new(),
            Err(err) => {
                degraded.push(DegradedReason {
                    code: "route_contract_check_failed".to_string(),
                    path: None,
                    message: format!("route contract check failed: {err}"),
                });
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };

    let report = assemble_report(
        base_sha.clone(),
        head_sha.clone(),
        generation_id,
        file_deltas,
        route_contracts,
        degraded,
        envelope,
        cache_stats,
    );

    // Populate range verdict cache only when nothing degraded and no warning-level
    // honesty caveats were recorded.
    if let Some(variant) =
        variant.filter(|_| report.degraded.is_empty() && !report.honesty.has_warnings())
    {
        if let Some(gen_id) = generation_id {
            let cached = CachedVerdict {
                scanned,
                report: report.clone(),
            };
            if let Ok(serialized) = serde_json::to_string(&cached) {
                let target = cache_store.unwrap_or(store);
                let _ = target.put_breaking_range_verdict(
                    &base_sha,
                    &head_sha,
                    gen_id,
                    &variant,
                    &serialized,
                );
            }
        }
    }

    report
}

/// Evaluate breaking changes for an arbitrary list of in-memory `(path, candidate_content)`
/// buffers against the repository's on-disk files (with no 16-file cap).
///
/// Used by Waylode's in-process preview path (`codeintel::breaking`) to replace
/// `devmap/cli.rs` subprocess `preview_many` loops.
pub fn check_buffers(
    repo_root: &Path,
    store: &Store,
    buffers: &[(String, String)],
    opts: &BreakingCheckOptions,
    mut cancel: impl FnMut() -> bool,
) -> (BreakingCheckReport, bool) {
    let mode = active_extractor_mode();

    if let Err(reason) = verify_store_schema(store, opts.expected_schema_version) {
        return (
            BreakingCheckReport::degraded("disk", "buffers", None, reason, mode),
            false,
        );
    }

    let generation_id = store.latest_generation_id().ok().flatten();
    let mut cache_stats = CacheStats {
        extractor_mode: mode.to_string(),
        ..CacheStats::default()
    };
    let mut degraded = Vec::new();
    let mut envelope = collect_store_honesty(BreakingCheckSource::Plain(store), &mut degraded);
    let mut diff_ctx = DiffUpdateContext::default();

    struct PendingBuf {
        path: String,
        cache_hit: bool,
        symbols: Vec<SymbolDelta>,
        degraded_reason: Option<String>,
    }

    let mut pending = Vec::with_capacity(buffers.len());
    let mut cancelled = false;

    for (raw_path, candidate_content) in buffers {
        if cancel() {
            cancelled = true;
            break;
        }
        let path = normalize_path(raw_path);
        if !devmap_extract::is_indexable_source(&path) {
            cache_stats.files_skipped_unchanged += 1;
            continue;
        }
        cache_stats.files_evaluated += 1;
        diff_ctx.changed_files.insert(path.clone());

        let base_content = match devmap_extract::safe_fs::read_repo_source(
            Some(repo_root),
            &path,
            devmap_extract::MAX_SOURCE_BYTES,
        ) {
            Ok(src) => Some(src),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => {
                let msg = format!("unable to read on-disk file: {err}");
                degraded.push(DegradedReason {
                    code: "file_unreadable".to_string(),
                    path: Some(path.clone()),
                    message: msg.clone(),
                });
                pending.push(PendingBuf {
                    path,
                    cache_hit: false,
                    symbols: Vec::new(),
                    degraded_reason: Some(msg),
                });
                continue;
            }
        };

        let mut all_cached = true;
        let base_decls = match base_content.as_deref() {
            Some(src) => {
                let (decls, hit) = extract_file_decls(store, &path, src, opts.use_cache);
                if hit {
                    cache_stats.file_cache_hits += 1;
                } else {
                    cache_stats.file_cache_misses += 1;
                    all_cached = false;
                }
                decls
            }
            None => Vec::new(),
        };
        let (head_decls, head_hit) =
            extract_file_decls(store, &path, candidate_content, opts.use_cache);
        if head_hit {
            cache_stats.file_cache_hits += 1;
        } else {
            cache_stats.file_cache_misses += 1;
            all_cached = false;
        }

        for sym in &head_decls {
            diff_ctx
                .post_symbol_spans
                .entry(sym.qualified_name.clone())
                .or_default()
                .push((sym.start_line, sym.end_line));
        }
        let symbols = diff_declarations(&base_decls, &head_decls);
        for delta in &symbols {
            diff_ctx
                .modified_symbols
                .insert(delta.qualified_name.clone());
        }

        pending.push(PendingBuf {
            path,
            cache_hit: all_cached,
            symbols,
            degraded_reason: None,
        });
    }

    let mut file_deltas = Vec::with_capacity(pending.len());
    for item in pending {
        let at_risk: Vec<String> = item
            .symbols
            .iter()
            .filter(|s| s.change.can_break_callers())
            .map(|s| s.qualified_name.clone())
            .collect();

        let (callers, ambiguous_callers) = match resolve_callers_transitive(
            store,
            &at_risk,
            &item.path,
            opts.min_confidence,
            opts.max_transitive_depth,
            &diff_ctx,
        ) {
            Ok(res) => {
                record_caller_walk_gaps(&item.path, &res, &mut degraded, &mut envelope);
                (res.callers, res.ambiguous_callers)
            }
            Err(err) => {
                degraded.push(DegradedReason {
                    code: "caller_resolution_failed".to_string(),
                    path: Some(item.path.clone()),
                    message: format!("failed to resolve callers: {err}"),
                });
                (Vec::new(), 0)
            }
        };

        file_deltas.push(FileBreakingDelta {
            file_path: item.path,
            status: "buffer".to_string(),
            cache_hit: item.cache_hit,
            symbols: item.symbols,
            callers,
            ambiguous_callers,
            degraded_reason: item.degraded_reason,
        });
    }

    let report = assemble_report(
        "disk".to_string(),
        "buffers".to_string(),
        generation_id,
        file_deltas,
        Vec::new(),
        degraded,
        envelope,
        cache_stats,
    );
    (report, cancelled)
}

fn verify_store_schema(store: &Store, expected: i32) -> Result<(), DegradedReason> {
    match store.schema_user_version() {
        Ok(actual) if actual == expected => Ok(()),
        Ok(actual) => Err(DegradedReason {
            code: "store_schema_mismatch".to_string(),
            path: None,
            message: format!(
                "devmap store schema version {actual} does not match expected schema {expected}"
            ),
        }),
        Err(err) => Err(DegradedReason {
            code: "store_schema_unreadable".to_string(),
            path: None,
            message: format!("failed to read store schema version: {err}"),
        }),
    }
}

/// Compare base and head declaration snapshots for one file.
pub fn diff_declarations(base: &[CachedSymbolDecl], head: &[CachedSymbolDecl]) -> Vec<SymbolDelta> {
    let old_by_name: BTreeMap<&str, &CachedSymbolDecl> = base
        .iter()
        .map(|s| (s.qualified_name.as_str(), s))
        .collect();
    let new_by_name: BTreeMap<&str, &CachedSymbolDecl> = head
        .iter()
        .map(|s| (s.qualified_name.as_str(), s))
        .collect();

    let mut deltas = Vec::new();
    for (qualified, now) in &new_by_name {
        match old_by_name.get(qualified) {
            None => deltas.push(SymbolDelta {
                symbol_name: now.name.clone(),
                qualified_name: now.qualified_name.clone(),
                kind: now.kind.clone(),
                change: SymbolDeltaKind::Added,
                was_signature: None,
                now_signature: now.signature.clone(),
                line: now.start_line,
            }),
            Some(was) => {
                let decl_moved = match (was.declaration_hash, now.declaration_hash) {
                    (Some(a), Some(b)) => Some(a != b),
                    _ => None,
                };
                let change = match decl_moved {
                    Some(true) => SymbolDeltaKind::SignatureChanged,
                    Some(false) => match (was.body_hash, now.body_hash) {
                        (Some(a), Some(b)) if a != b => SymbolDeltaKind::BodyChanged,
                        _ => continue,
                    },
                    None => match (was.body_hash, now.body_hash) {
                        (Some(a), Some(b)) if a != b => SymbolDeltaKind::DeclarationChanged,
                        _ => continue,
                    },
                };
                deltas.push(SymbolDelta {
                    symbol_name: now.name.clone(),
                    qualified_name: now.qualified_name.clone(),
                    kind: now.kind.clone(),
                    change,
                    was_signature: was.signature.clone(),
                    now_signature: now.signature.clone(),
                    line: now.start_line,
                });
            }
        }
    }
    for (qualified, was) in &old_by_name {
        if new_by_name.contains_key(qualified) {
            continue;
        }
        deltas.push(SymbolDelta {
            symbol_name: was.name.clone(),
            qualified_name: was.qualified_name.clone(),
            kind: was.kind.clone(),
            change: SymbolDeltaKind::Removed,
            was_signature: was.signature.clone(),
            now_signature: None,
            line: was.start_line,
        });
    }

    deltas.sort_by(|a, b| (a.change, &a.qualified_name).cmp(&(b.change, &b.qualified_name)));
    deltas
}

fn collect_store_honesty(
    source: BreakingCheckSource<'_>,
    degraded: &mut Vec<DegradedReason>,
) -> HonestyEnvelope {
    let store = source.primary_store();
    let envelope = match source {
        BreakingCheckSource::Plain(s) => HonestyEnvelope::from_store(s),
        BreakingCheckSource::Stacked(stacked) => HonestyEnvelope::from_stacked(stacked),
    }
    .with_store_latest_analysis_status(store)
    .with_store_pattern_recovered(store);

    for caveat in &envelope.honesty.caveats {
        let msg = caveat.message();
        let code = if msg.starts_with("the analysis is partial:") {
            "analysis_partial"
        } else if msg.starts_with("the analysis timed out:") {
            "analysis_timeout"
        } else if msg.starts_with("failed to read store analysis status:") {
            "analysis_status_unreadable"
        } else if msg.contains("pattern-recovered") {
            "corpus_pattern_recovered"
        } else if msg.contains("failed to parse") {
            "corpus_parse_failed"
        } else {
            "corpus_coverage_gap"
        };
        degraded.push(DegradedReason {
            code: code.to_string(),
            path: None,
            message: msg.to_string(),
        });
    }

    envelope
}

fn record_caller_walk_gaps(
    path: &str,
    res: &ResolvedCallers,
    degraded: &mut Vec<DegradedReason>,
    envelope: &mut HonestyEnvelope,
) {
    if res.store_unindexed {
        let msg = format!("store has no indexed generation for caller lookup of `{path}`");
        degraded.push(DegradedReason {
            code: "caller_store_unindexed".to_string(),
            path: Some(path.to_string()),
            message: msg.clone(),
        });
        envelope.push_coverage_gap(HonestyCategory::CoverageGap, None, msg);
    }
    if res.callers_truncated {
        let msg = format!(
            "transitive caller walk for `{path}` hit the {MAX_TRANSITIVE_CALLERS}-caller cap"
        );
        degraded.push(DegradedReason {
            code: "transitive_callers_truncated".to_string(),
            path: Some(path.to_string()),
            message: msg.clone(),
        });
        envelope.push_caveat(HonestyCaveat::WalkCap {
            category: HonestyCategory::NodeLimit,
            count: Some(MAX_TRANSITIVE_CALLERS),
            message: msg,
        });
    }
    if res.depth_capped {
        let msg = format!(
            "transitive caller walk for `{path}` stopped at depth {}; deeper callers exist",
            res.effective_max_depth
        );
        degraded.push(DegradedReason {
            code: "transitive_depth_capped".to_string(),
            path: Some(path.to_string()),
            message: msg.clone(),
        });
        envelope.push_caveat(HonestyCaveat::WalkCap {
            category: HonestyCategory::DepthLimit,
            count: Some(res.effective_max_depth),
            message: msg,
        });
    }
}

fn is_pre_caveated_degraded_code(code: &str) -> bool {
    matches!(
        code,
        "analysis_partial"
            | "analysis_timeout"
            | "analysis_status_unreadable"
            | "corpus_pattern_recovered"
            | "corpus_parse_failed"
            | "corpus_coverage_gap"
            | "caller_store_unindexed"
            | "transitive_callers_truncated"
            | "transitive_depth_capped"
    )
}

#[allow(clippy::too_many_arguments)]
fn assemble_report(
    base_sha: String,
    head_sha: String,
    generation_id: Option<u32>,
    mut files: Vec<FileBreakingDelta>,
    route_contracts: Vec<RouteContractFinding>,
    mut degraded: Vec<DegradedReason>,
    mut envelope: HonestyEnvelope,
    cache_stats: CacheStats,
) -> BreakingCheckReport {
    files.sort_by(|a, b| a.file_path.cmp(&b.file_path));
    degraded.sort();
    degraded.dedup();

    for deg in &degraded {
        if is_pre_caveated_degraded_code(&deg.code) {
            continue;
        }
        let msg = match &deg.path {
            Some(path) => format!("[{}] ({path}): {}", deg.code, deg.message),
            None => format!("[{}]: {}", deg.code, deg.message),
        };
        let caveat = HonestyCaveat::coverage_gap(HonestyCategory::CoverageGap, None, msg);
        if !envelope.honesty.caveats.contains(&caveat) {
            envelope.push_caveat(caveat);
        }
    }

    let mut findings: Vec<BreakingFinding> = Vec::new();
    let mut broken_callers_count = 0usize;
    let mut transitive_broken_callers_count = 0usize;
    let mut updated_callers_count = 0usize;

    for file in &files {
        for sym in &file.symbols {
            if !sym.change.can_break_callers() {
                continue;
            }
            let matching_callers: Vec<_> = file
                .callers
                .iter()
                .filter(|c| c.target_symbol == sym.qualified_name)
                .collect();

            let direct_broken = matching_callers
                .iter()
                .filter(|c| c.depth == 1 && !c.updated_in_diff)
                .count();
            let transitive_broken = matching_callers
                .iter()
                .filter(|c| c.depth > 1 && !c.updated_in_diff)
                .count();
            let updated = matching_callers
                .iter()
                .filter(|c| c.updated_in_diff)
                .count();

            broken_callers_count += direct_broken;
            transitive_broken_callers_count += transitive_broken;
            updated_callers_count += updated;

            let total_broken = direct_broken + transitive_broken;
            // Only block when there is at least one un-updated broken caller!
            // If all callers were updated inside the same PR diff (or there are
            // zero callers), emit an advisory finding instead of a false-positive block.
            let blocking = total_broken > 0;
            let severity = if blocking {
                BreakingSeverity::Blocking
            } else {
                BreakingSeverity::Advisory
            };
            let kind = match sym.change {
                SymbolDeltaKind::Removed => BreakingFindingKind::SymbolRemoved,
                SymbolDeltaKind::SignatureChanged => BreakingFindingKind::SignatureChanged,
                SymbolDeltaKind::DeclarationChanged => BreakingFindingKind::DeclarationChanged,
                _ => continue,
            };

            if total_broken > 0 || updated > 0 {
                findings.push(BreakingFinding {
                    id: format!("{}:{}:{}", kind.as_str(), file.file_path, sym.qualified_name),
                    kind,
                    severity,
                    blocking,
                    file_path: file.file_path.clone(),
                    line: sym.line,
                    symbol_name: sym.qualified_name.clone(),
                    direct_broken_callers: direct_broken,
                    transitive_broken_callers: transitive_broken,
                    updated_callers: updated,
                    summary: format!(
                        "{} has {} direct and {} transitive un-updated broken caller(s) ({} updated in diff)",
                        sym.symbol_name, direct_broken, transitive_broken, updated
                    ),
                });
            }
        }
    }

    let mut route_mismatches_count = 0usize;
    let mut api_impact_high_risk_count = 0usize;

    for rc in &route_contracts {
        if !rc.missing_in_handler.is_empty() && rc.blocking {
            route_mismatches_count += 1;
            findings.push(BreakingFinding {
                id: format!("breaking_route_mismatch:{}:{}", rc.verb, rc.route),
                kind: BreakingFindingKind::RouteShapeMismatch,
                severity: BreakingSeverity::Blocking,
                blocking: true,
                file_path: rc.handler_file.clone().unwrap_or_default(),
                line: 0,
                symbol_name: format!("{} {}", rc.verb, rc.route),
                direct_broken_callers: rc.consumer_count,
                transitive_broken_callers: 0,
                updated_callers: 0,
                summary: format!(
                    "route {} {} missing response field(s) read by {} consumer(s)",
                    rc.verb, rc.route, rc.consumer_count
                ),
            });
        } else if rc.risk.eq_ignore_ascii_case("high") {
            api_impact_high_risk_count += 1;
            findings.push(BreakingFinding {
                id: format!("breaking_route_impact:{}:{}", rc.verb, rc.route),
                kind: BreakingFindingKind::RouteHighRiskImpact,
                severity: BreakingSeverity::Advisory,
                blocking: false,
                file_path: rc.handler_file.clone().unwrap_or_default(),
                line: 0,
                symbol_name: format!("{} {}", rc.verb, rc.route),
                direct_broken_callers: rc.consumer_count,
                transitive_broken_callers: 0,
                updated_callers: 0,
                summary: format!(
                    "high-risk API route {} {} touched ({} consumer(s))",
                    rc.verb, rc.route, rc.consumer_count
                ),
            });
        }
    }

    findings.sort_by(|a, b| {
        (a.severity, a.kind, &a.file_path, a.line, &a.symbol_name).cmp(&(
            b.severity,
            b.kind,
            &b.file_path,
            b.line,
            &b.symbol_name,
        ))
    });

    let blocking_count = findings.iter().filter(|f| f.blocking).count();
    let advisory_count = findings.len().saturating_sub(blocking_count);

    let walk_incomplete = envelope.walk_incomplete();
    let honesty = envelope.honesty;

    // A break that was found is one, whatever else could not be read.
    let verdict = if blocking_count > 0 {
        BreakingVerdict::Blocking
    } else if !degraded.is_empty() || !honesty.is_clean() {
        BreakingVerdict::Degraded
    } else {
        BreakingVerdict::Pass
    };

    let (index_state, recovery_action) = if generation_id.is_none() {
        (
            devmap_store::IndexState::Unbuilt,
            Some(devmap_store::RecoveryAction::build_index()),
        )
    } else if !degraded.is_empty() || !honesty.is_clean() {
        (
            devmap_store::IndexState::Degraded,
            Some(devmap_store::RecoveryAction::build_index()),
        )
    } else {
        (devmap_store::IndexState::Ready, None)
    };

    BreakingCheckReport {
        index_state,
        recovery_action,
        schema: SCHEMA_VERSION.to_string(),
        base_sha,
        head_sha,
        generation_id,
        verdict,
        blocking_count,
        advisory_count,
        broken_callers_count,
        transitive_broken_callers_count,
        updated_callers_count,
        route_mismatches_count,
        api_impact_high_risk_count,
        findings,
        files,
        route_contracts,
        degraded,
        cache_stats,
        walk_incomplete,
        honesty,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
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
            .expect("git command");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn init_repo(label: &str) -> PathBuf {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "dc_breaking_engine_{label}_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        run_git(&dir, &["init", "-b", "main"]);
        dir
    }

    fn seed_store(
        db_path: &Path,
        head_sha: &str,
        analysis_json: &str,
        gap_rows: &[(&str, &str)],
        edges: &[(&str, &str, &str, &str, f32)],
    ) -> Store {
        let store = Store::open(db_path).expect("open store");
        drop(store);

        let conn = rusqlite::Connection::open(db_path).expect("raw sqlite open");
        conn.execute(
            "INSERT INTO generations (created_at, head_sha, analysis_json)
             VALUES (1.0, ?1, ?2)",
            rusqlite::params![head_sha, analysis_json],
        )
        .unwrap();
        let gen_id: i64 = conn.last_insert_rowid();

        let mut path_ids = std::collections::HashMap::new();
        let mut get_or_insert_path = |p: &str| -> i64 {
            if let Some(&id) = path_ids.get(p) {
                return id;
            }
            conn.execute("INSERT OR IGNORE INTO paths (path) VALUES (?1)", [p])
                .unwrap();
            let id: i64 = conn
                .query_row("SELECT id FROM paths WHERE path = ?1", [p], |r| r.get(0))
                .unwrap();
            path_ids.insert(p.to_string(), id);
            id
        };

        for (path, gap) in gap_rows {
            conn.execute(
                "INSERT INTO generation_coverage_gaps (generation_id, gap, path, reason)
                 VALUES (?1, ?2, ?3, 'test gap')",
                rusqlite::params![gen_id, gap, path],
            )
            .unwrap();
        }

        for (src_file, tgt_file, src_sym, tgt_sym, conf) in edges {
            let sf_id = get_or_insert_path(src_file);
            let tf_id = get_or_insert_path(tgt_file);
            conn.execute(
                "INSERT OR IGNORE INTO symbol_texts (text) VALUES (?1)",
                [src_sym],
            )
            .unwrap();
            conn.execute(
                "INSERT OR IGNORE INTO symbol_texts (text) VALUES (?1)",
                [tgt_sym],
            )
            .unwrap();
            let src_id: i64 = conn
                .query_row(
                    "SELECT id FROM symbol_texts WHERE text = ?1",
                    [src_sym],
                    |r| r.get(0),
                )
                .unwrap();
            let tgt_id: i64 = conn
                .query_row(
                    "SELECT id FROM symbol_texts WHERE text = ?1",
                    [tgt_sym],
                    |r| r.get(0),
                )
                .unwrap();
            conn.execute(
                "INSERT INTO edge_facts
                    (source_file_id, target_file_id, source_id, target_id,
                     edge_kind, confidence, resolution, candidate_total, valid_from, valid_to)
                 VALUES (?1, ?2, ?3, ?4, 'Calls', ?5, 'exact', 1, ?6, NULL)",
                rusqlite::params![sf_id, tf_id, src_id, tgt_id, conf, gen_id],
            )
            .unwrap();
        }
        drop(conn);
        Store::open(db_path).expect("reopen store")
    }

    #[test]
    fn partial_analysis_status_degrades_report_populates_honesty_and_skips_cache() {
        let repo = init_repo("partial_status");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn ok(x: i32) -> i32 { x }\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "base"]);
        let base_sha = run_git(&repo, &["rev-parse", "HEAD"]);

        std::fs::write(
            repo.join("src/lib.rs"),
            "pub fn ok(x: i32) -> i32 { x + 1 }\n",
        )
        .unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "body change"]);
        let head_sha = run_git(&repo, &["rev-parse", "HEAD"]);

        let analysis_json =
            r#"{"status":{"Partial":{"reason":"3 file(s) had partial_parse regions"}}}"#;
        let store = seed_store(
            &repo.join(".devmap.sqlite"),
            &head_sha,
            analysis_json,
            &[],
            &[],
        );

        let opts = BreakingCheckOptions {
            include_routes: false,
            ..BreakingCheckOptions::default()
        };
        let first = check_range(&repo, &store, &base_sha, &head_sha, &opts);
        assert_eq!(first.verdict, BreakingVerdict::Degraded);
        assert!(
            first.degraded.iter().any(|d| d.code == "analysis_partial"),
            "expected analysis_partial degraded reason: {:?}",
            first.degraded
        );
        assert!(
            !first.honesty.is_empty(),
            "expected non-empty honesty caveats"
        );
        assert!(
            !first.honesty.is_clean(),
            "partial analysis must mark honesty as not clean"
        );
        assert!(
            first
                .walk_incomplete
                .as_deref()
                .is_some_and(|s| s.contains("3 file(s) had partial_parse regions")),
            "expected walk_incomplete to disclose partial analysis: {:?}",
            first.walk_incomplete
        );

        // Second run must not hit the range verdict cache because the first run was degraded.
        let second = check_range(&repo, &store, &base_sha, &head_sha, &opts);
        assert!(
            !second.cache_stats.range_cache_hit,
            "degraded verdict must not be cached"
        );
        assert_eq!(second.verdict, BreakingVerdict::Degraded);

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn pattern_recovered_corpus_gaps_degrade_and_preserve_blocking_precedence() {
        let repo = init_repo("pattern_recovered");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(
            repo.join("src/core.rs"),
            "pub fn compute(x: i32) -> i32 { x }\n",
        )
        .unwrap();
        std::fs::write(
            repo.join("src/caller.rs"),
            "pub fn run() -> i32 { compute(1) }\n",
        )
        .unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "base"]);
        let base_sha = run_git(&repo, &["rev-parse", "HEAD"]);

        // Clean body-only commit
        std::fs::write(
            repo.join("src/core.rs"),
            "pub fn compute(x: i32) -> i32 { x + 2 }\n",
        )
        .unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "body change"]);
        let body_sha = run_git(&repo, &["rev-parse", "HEAD"]);

        // Breaking signature change commit without updating caller
        std::fs::write(
            repo.join("src/core.rs"),
            "pub fn compute(x: i32, y: i32) -> i32 { x + y }\n",
        )
        .unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "breaking signature"]);
        let breaking_sha = run_git(&repo, &["rev-parse", "HEAD"]);

        let analysis_json = r#"{"status":"Ok"}"#;
        let store = seed_store(
            &repo.join(".devmap.sqlite"),
            &base_sha,
            analysis_json,
            &[("src/legacy.cob", "pattern_recovered")],
            &[(
                "src/caller.rs",
                "src/core.rs",
                "src/caller.rs::run",
                "src/core.rs::compute",
                1.0,
            )],
        );

        let opts = BreakingCheckOptions {
            include_routes: false,
            ..BreakingCheckOptions::default()
        };

        // On a body-only change with pattern-recovered corpus gaps -> Degraded.
        let degraded = check_range(&repo, &store, &base_sha, &body_sha, &opts);
        assert_eq!(degraded.verdict, BreakingVerdict::Degraded);
        assert!(
            degraded
                .degraded
                .iter()
                .any(|d| d.code == "corpus_pattern_recovered"),
            "expected corpus_pattern_recovered: {:?}",
            degraded.degraded
        );
        assert!(!degraded.honesty.is_clean());
        assert!(degraded.walk_incomplete.is_some());

        // On a breaking change with un-updated caller on the same degraded store -> Blocking takes precedence!
        let blocking = check_range(&repo, &store, &base_sha, &breaking_sha, &opts);
        assert_eq!(blocking.verdict, BreakingVerdict::Blocking);
        assert_eq!(blocking.blocking_count, 1);
        assert!(
            blocking
                .degraded
                .iter()
                .any(|d| d.code == "corpus_pattern_recovered"),
            "degraded reasons must still be surfaced alongside Blocking verdict"
        );
        assert!(!blocking.honesty.is_clean());

        // check_buffers must also surface the same corpus degradation on a body-only buffer edit.
        let (buf_report, cancelled) = check_buffers(
            &repo,
            &store,
            &[(
                "src/core.rs".to_string(),
                "pub fn compute(x: i32, y: i32) -> i32 { x + y + 3 }\n".to_string(),
            )],
            &opts,
            || false,
        );
        assert!(!cancelled);
        assert_eq!(buf_report.verdict, BreakingVerdict::Degraded);
        assert!(!buf_report.honesty.is_clean());
        assert!(buf_report.walk_incomplete.is_some());

        let _ = std::fs::remove_dir_all(&repo);
    }
}
