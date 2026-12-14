//! Shared proportional incremental build pipeline for both `devmap-cli` and `devmap-serve`.
//!
//! Instead of deserializing every unchanged file's full `Extraction` JSON or
//! `.json.zst` resolution blob, this orchestrator:
//! 1. Checks automatic full-fallback guards (`--full`, `--lsp`, `DEVMAP_DISABLE_RUNG`,
//!    custom resolution budget caps, manifest changes, missing/stale previous
//!    generation, missing v31 stubs or analysis contributions, or oversized closure).
//! 2. Computes the affected closure from lightweight stored `ExtractionIndexStub`s,
//!    symbol/import/heritage diffs of changed/deleted files, Rust `mod` declarations,
//!    and incoming edges via `idx_edge_rows_target`.
//! 3. Indexes `Resolver` from unchanged stubs + affected full extractions, then
//!    resolves ONLY the affected closure via `Resolver::resolve_subset_with_limits`.
//! 4. Computes `FileAnalysisContribution`s for the affected closure and combines
//!    them with stored unchanged contributions via `analyze_from_contributions` to
//!    produce an exact-parity global `AnalysisSummary`.
//! 5. Returns spliced write inputs so `devmap-store` splices only affected/deleted
//!    files' `edge_rows`, `unresolved_rows`, `digest_rows`, and
//!    `analysis_contribution_rows` onto unchanged validity-ranged rows.

use anyhow::Result;
use devmap_analyze::model::{AnalysisStatus, AnalysisSummary};
use devmap_analyze::resolution_rate::UnresolvedTaxonomy;
use devmap_analyze::{
    analyze_from_contributions_with_packages, analyze_with_packages,
    build_contributions_from_resolution, DiscoveryCoverage, FileAnalysisContribution,
};
use devmap_extract::model::{ExtractedImport, ExtractedSymbol, Extraction, ExtractionIndexStub};
use devmap_extract::{PackageManifestSet, ProjectManifests};
use devmap_resolve::model::{ResolutionLimits, ResolutionResult};
use devmap_resolve::Resolver;
use devmap_store::Store;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

/// Whether the shared orchestrator ran proportional spliced incremental
/// resolution or fell back to full resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildExecutionMode {
    SplicedIncremental,
    FullFallback(&'static str),
}

/// Inputs to [`run_incremental_or_full`].
pub struct IncrementalBuildInput<'a> {
    pub root: &'a Path,
    pub store: &'a Store,
    pub manifests: &'a ProjectManifests,
    pub package_manifests: Option<&'a PackageManifestSet>,
    pub discovery: DiscoveryCoverage,
    /// Freshly extracted files for this build.
    ///
    /// When `fresh_is_complete_corpus` is `true`, this holds the full corpus
    /// (e.g. `--full`, `--lsp`, or daemon whole-tree scan). When `false`, this
    /// holds only changed/added/re-extracted files; unchanged files remain in
    /// `store`.
    pub fresh_extractions: Vec<Extraction>,
    /// True when `fresh_extractions` already contains every file in the tree.
    pub fresh_is_complete_corpus: bool,
    /// Paths changed, added, or re-extracted in this build.
    pub changed_paths: BTreeSet<String>,
    /// Paths deleted since the previous generation.
    pub deleted_paths: BTreeSet<String>,
    /// True when `--full` was requested.
    pub force_full: bool,
    /// True when `--lsp` is active (forces full resolution).
    pub lsp_enabled: bool,
    /// Explicit `--affected` paths from CLI (forces full resolution when `Some`).
    pub explicit_affected: Option<Vec<String>>,
    /// Resolution budget limits.
    pub limits: ResolutionLimits,
    /// Previous generation's file hashes if already fetched by the caller.
    pub previous_hashes: Option<BTreeMap<String, u64>>,
}

/// Output of [`run_incremental_or_full`], ready to persist via
/// `Store::save_generation_timed_with_policy`.
pub struct IncrementalBuildOutput {
    pub mode: BuildExecutionMode,
    /// Extractions to hand to `save_generation_timed_with_policy`.
    /// - `SplicedIncremental`: affected extractions only (`O(|affected|)`).
    /// - `FullFallback`: all extractions in the corpus (sorted by `file_path`).
    pub write_extractions: Vec<Extraction>,
    /// Resolution result to hand to `save_generation_timed_with_policy`.
    /// - `SplicedIncremental`: subset resolution for `affected_paths` only.
    /// - `FullFallback`: full resolution over the entire corpus.
    pub resolution: ResolutionResult,
    /// Global analysis summary.
    pub analysis: AnalysisSummary,
    /// Per-file analysis contributions to persist in `analysis_contribution_rows`.
    pub analysis_contributions: Vec<FileAnalysisContribution>,
    /// Affected paths for `GenerationWriteOpts::affected_paths`.
    pub affected_paths: Vec<String>,
    /// Deleted paths for `GenerationWriteOpts::deleted_paths`.
    pub deleted_paths: Vec<String>,
    /// Whether `GenerationWriteOpts::spliced_resolution` should be `true`.
    pub spliced_resolution: bool,
    /// Serialized `generations.resolution_budget_json` when capped, else `None`.
    pub resolution_budget_json: Option<String>,
    /// Diagnostic messages emitted during resolution/fallback.
    pub diagnostics: Vec<String>,
    /// Number of files resolved in this run.
    pub files_resolved: usize,
    /// Total files in the corpus after this run.
    pub total_files: usize,
    /// Global 9-class unresolved taxonomy across all live files (including vendored).
    pub unresolved_taxonomy: UnresolvedTaxonomy,
}

/// Returns `true` when `limits` differs from [`ResolutionLimits::default`].
pub fn has_custom_budget_cap(limits: &ResolutionLimits) -> bool {
    let default = ResolutionLimits::default();
    limits.candidate_visits != default.candidate_visits
        || limits.retained_candidate_bytes != default.retained_candidate_bytes
        || limits.ambiguity_evidence_bytes != default.ambiguity_evidence_bytes
        || limits.on_exceed != default.on_exceed
        || limits.degraded_candidates != default.degraded_candidates
}

/// Returns `true` if `path` names a manifest or build config that affects
/// cross-file resolution globally.
pub fn is_manifest_path(path: &str) -> bool {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    devmap_extract::is_resolution_input_name(name)
        || name == "build.gradle"
        || name == "build.gradle.kts"
        || name == "AndroidManifest.xml"
        || name == "project.pbxproj"
}

/// Run proportional spliced incremental resolution when all soundness guards
/// pass, or fall back automatically to full resolution.
pub fn run_incremental_or_full(input: IncrementalBuildInput<'_>) -> Result<IncrementalBuildOutput> {
    let IncrementalBuildInput {
        root,
        store,
        manifests,
        package_manifests,
        discovery,
        fresh_extractions,
        fresh_is_complete_corpus,
        mut changed_paths,
        deleted_paths,
        force_full,
        lsp_enabled,
        explicit_affected,
        limits,
        previous_hashes,
    } = input;

    let mut diagnostics = Vec::new();

    // 1. Check immediate full-fallback conditions before touching stubs/contributions.
    let mut force_full_for_fallback = force_full;
    let immediate_fallback: Option<&'static str> = if force_full {
        Some("full build requested")
    } else if lsp_enabled {
        Some("lsp pass enabled")
    } else if explicit_affected.is_some() {
        Some("explicit --affected override")
    } else if has_custom_budget_cap(&limits) {
        Some("resolution budget cap active")
    } else if Resolver::new().degraded_reason().is_some() {
        Some("resolver degraded (DEVMAP_DISABLE_RUNG)")
    } else if store.latest_generation_id()?.is_none() {
        Some("no previous generation")
    } else if !store.latest_generation_payload_is_current()? {
        Some("stored payloads not current")
    } else if !store.live_edge_count_matches_latest_analysis()? {
        force_full_for_fallback = true;
        Some("stored edge_rows drifted from latest analysis")
    } else if store.latest_resolution_budget_json()?.is_some()
        || !store.latest_resolution_budget_gaps()?.is_empty()
    {
        Some("previous generation was resolution-capped")
    } else if store.latest_analysis_status()?.is_some_and(|status| {
        matches!(
            status,
            AnalysisStatus::Partial { reason } if reason.contains("DEVMAP_DISABLE_RUNG")
        )
    }) {
        Some("previous generation was degraded by DEVMAP_DISABLE_RUNG")
    } else if changed_paths
        .iter()
        .chain(deleted_paths.iter())
        .any(|p| is_manifest_path(p))
    {
        Some("manifest or resolution input changed")
    } else {
        None
    };

    if let Some(reason) = immediate_fallback {
        return run_full_fallback(
            root,
            store,
            manifests,
            package_manifests,
            discovery,
            fresh_extractions,
            fresh_is_complete_corpus,
            &changed_paths,
            &deleted_paths,
            force_full_for_fallback,
            explicit_affected,
            limits,
            reason,
            diagnostics,
        );
    }

    // Include any previously budget-refused files in `changed_paths` if still present.
    let prev_hashes = match previous_hashes {
        Some(h) => h,
        None => store.latest_file_hashes()?,
    };
    if prev_hashes.is_empty() {
        return run_full_fallback(
            root,
            store,
            manifests,
            package_manifests,
            discovery,
            fresh_extractions,
            fresh_is_complete_corpus,
            &changed_paths,
            &deleted_paths,
            force_full,
            explicit_affected,
            limits,
            "previous generation has no files",
            diagnostics,
        );
    }

    // Build a lookup of fresh extractions by path.
    let mut fresh_by_path: HashMap<String, Extraction> = fresh_extractions
        .into_iter()
        .map(|ext| (ext.file_path.clone(), ext))
        .collect();
    if !fresh_is_complete_corpus {
        for path in fresh_by_path.keys() {
            if !deleted_paths.contains(path) {
                changed_paths.insert(path.clone());
            }
        }
    }

    // Load lightweight stubs for all files NOT in `changed_paths ∪ deleted_paths`.
    let base_exclude: HashSet<String> = changed_paths
        .iter()
        .chain(deleted_paths.iter())
        .cloned()
        .collect();
    let Some(stubs) = store.latest_index_stubs_excluding(&base_exclude)? else {
        let recovered = recover_fresh_vec(fresh_by_path);
        return run_full_fallback(
            root,
            store,
            manifests,
            package_manifests,
            discovery,
            recovered,
            fresh_is_complete_corpus,
            &changed_paths,
            &deleted_paths,
            force_full,
            explicit_affected,
            limits,
            "missing v40 index stubs",
            diagnostics,
        );
    };

    // Load previous extractions ONLY for `changed_paths ∪ deleted_paths` (O(|changed|)).
    let prev_changed_list: Vec<String> = base_exclude
        .iter()
        .filter(|p| prev_hashes.contains_key(*p))
        .cloned()
        .collect();
    let prev_changed_by_path: HashMap<String, Extraction> = store
        .latest_extractions_for_paths(&prev_changed_list)?
        .into_iter()
        .map(|ext| (ext.file_path.clone(), ext))
        .collect();

    // Compute changed symbol names, file stems, Rust `mod` targets, and incoming edge callers.
    let mut changed_names: HashSet<String> = HashSet::new();
    let mut changed_stems: HashSet<String> = HashSet::new();
    let mut rust_mod_targets: Vec<String> = Vec::new();
    let stub_paths: HashSet<&str> = stubs
        .iter()
        .map(|s| s.extraction.file_path.as_str())
        .collect();

    for path in &changed_paths {
        let before = prev_changed_by_path.get(path);
        let after = fresh_by_path.get(path);
        collect_symbol_and_import_diff(before, after, path, &mut changed_names, &mut changed_stems);
        if path.ends_with(".rs") {
            let current_mods = after.map(rust_mod_decls_of).unwrap_or_default();
            let previous_mods = before.map(rust_mod_decls_of).unwrap_or_default();
            if current_mods != previous_mods {
                for (mod_name, spec) in current_mods
                    .symmetric_difference(&previous_mods)
                    .chain(current_mods.iter())
                {
                    for candidate in rust_mod_target_candidates(path, mod_name, spec) {
                        if stub_paths.contains(candidate.as_str())
                            || fresh_by_path.contains_key(&candidate)
                        {
                            rust_mod_targets.push(candidate);
                        }
                    }
                }
            }
        }
    }
    for path in &deleted_paths {
        let before = prev_changed_by_path.get(path);
        collect_symbol_and_import_diff(before, None, path, &mut changed_names, &mut changed_stems);
        if path.ends_with(".rs") {
            let previous_mods = before.map(rust_mod_decls_of).unwrap_or_default();
            for (mod_name, spec) in &previous_mods {
                for candidate in rust_mod_target_candidates(path, mod_name, spec) {
                    if stub_paths.contains(candidate.as_str())
                        || fresh_by_path.contains_key(&candidate)
                    {
                        rust_mod_targets.push(candidate);
                    }
                }
            }
        }
    }
    drop(prev_changed_by_path);

    let mut affected: BTreeSet<String> = changed_paths.clone();

    // Pull in every file that previously had a live edge targeting any changed/deleted file
    // (covers imports, heritage, framework/wiring edges, and deletions via idx_edge_rows_target).
    let target_paths_for_incoming: Vec<String> = base_exclude.iter().cloned().collect();
    for caller_path in store.latest_incoming_edge_source_files(&target_paths_for_incoming)? {
        if !deleted_paths.contains(&caller_path) {
            affected.insert(caller_path);
        }
    }

    // Apply Rust `mod` targets and add their defined symbol names to `changed_names`.
    let stub_by_path: HashMap<&str, &ExtractionIndexStub> = stubs
        .iter()
        .map(|s| (s.extraction.file_path.as_str(), s))
        .collect();
    for target in rust_mod_targets {
        if !deleted_paths.contains(&target) && affected.insert(target.clone()) {
            if let Some(stub) = stub_by_path.get(target.as_str()) {
                for sym in &stub.extraction.symbols {
                    changed_names.insert(sym.name.clone());
                }
            } else if let Some(ext) = fresh_by_path.get(&target) {
                for sym in &ext.symbols {
                    changed_names.insert(sym.name.clone());
                }
            }
        }
    }
    drop(stub_by_path);

    // Expand `affected` over unchanged stubs using `mentioned_names` and import/heritage stems.
    if !changed_names.is_empty() || !changed_stems.is_empty() {
        for stub in &stubs {
            let path = &stub.extraction.file_path;
            if affected.contains(path) || deleted_paths.contains(path) {
                continue;
            }
            let mentions_name = stub
                .mentioned_names
                .iter()
                .any(|name| changed_names.contains(name));
            let mentions_stem = !changed_stems.is_empty()
                && stub.extraction.imports.iter().any(|imp| {
                    imp.module_specifier
                        .split(['/', '.', ':', '\\'])
                        .any(|seg| !seg.is_empty() && changed_stems.contains(seg))
                });
            if mentions_name || mentions_stem {
                affected.insert(path.clone());
            }
        }
    }

    let total_files = stubs.len() + changed_paths.len();
    if total_files > 0 && (affected.len() + deleted_paths.len()) * 2 >= total_files {
        let recovered = recover_fresh_vec(fresh_by_path);
        return run_full_fallback(
            root,
            store,
            manifests,
            package_manifests,
            discovery,
            recovered,
            fresh_is_complete_corpus,
            &changed_paths,
            &deleted_paths,
            force_full,
            explicit_affected,
            limits,
            "affected closure >= 50% of corpus",
            diagnostics,
        );
    }

    // Load unchanged analysis contributions BEFORE resolving so we can fall back
    // cleanly if any unchanged file lacks a v40 contribution row.
    let affected_and_deleted: HashSet<String> = affected
        .iter()
        .chain(deleted_paths.iter())
        .cloned()
        .collect();
    let Some(mut unchanged_contributions) =
        store.latest_analysis_contributions_excluding(&affected_and_deleted)?
    else {
        let recovered = recover_fresh_vec(fresh_by_path);
        return run_full_fallback(
            root,
            store,
            manifests,
            package_manifests,
            discovery,
            recovered,
            fresh_is_complete_corpus,
            &changed_paths,
            &deleted_paths,
            force_full,
            explicit_affected,
            limits,
            "missing v40 analysis contributions",
            diagnostics,
        );
    };

    // Partition stubs into unchanged vs newly-pulled-into-closure.
    let mut unchanged_stubs: Vec<ExtractionIndexStub> = Vec::with_capacity(stubs.len());
    let mut need_full_from_store: Vec<String> = Vec::new();
    for stub in stubs {
        if affected.contains(&stub.extraction.file_path) {
            if !fresh_by_path.contains_key(&stub.extraction.file_path) {
                need_full_from_store.push(stub.extraction.file_path);
            }
        } else {
            unchanged_stubs.push(stub);
        }
    }

    // Build `affected_extractions` (fresh changed files + newly affected unchanged files).
    let mut affected_extractions: Vec<Extraction> = Vec::with_capacity(affected.len());
    for path in &affected {
        if let Some(ext) = fresh_by_path.remove(path) {
            affected_extractions.push(ext);
        }
    }
    if !need_full_from_store.is_empty() {
        let fetched = store.latest_extractions_for_paths(&need_full_from_store)?;
        affected_extractions.extend(fetched);
    }
    affected_extractions.sort_by(|a, b| a.file_path.cmp(&b.file_path));

    // Index `Resolver` from moved stub extractions + cloned affected extractions,
    // sorted by `file_path` so symbol table ordering is identical to a full build.
    let mut index_inputs: Vec<Extraction> =
        Vec::with_capacity(unchanged_stubs.len() + affected_extractions.len());
    index_inputs.extend(unchanged_stubs.into_iter().map(|stub| stub.extraction));
    index_inputs.extend(affected_extractions.iter().cloned());
    index_inputs.sort_by(|a, b| a.file_path.cmp(&b.file_path));

    let mut resolver = Resolver::new();
    resolver.index_project_manifests(manifests);
    resolver.index_extractions(&index_inputs);
    resolver.mark_go_dirs_incomplete(devmap_extract::go_dirs_with_unindexed_files(
        root,
        index_inputs.iter().map(|ext| ext.file_path.as_str()),
    ));
    drop(index_inputs);

    let subset = resolver.resolve_subset_with_limits(&affected_extractions, limits)?;
    if !subset.result.budget_gaps().is_empty() {
        // Subset hit a resolution budget cap — fall back to full resolution so
        // global budget accounting and degradation are exact.
        drop(resolver);
        drop(unchanged_contributions);
        // Put affected_extractions back into fresh_by_path for recovery.
        for ext in affected_extractions {
            fresh_by_path.insert(ext.file_path.clone(), ext);
        }
        let recovered = recover_fresh_vec(fresh_by_path);
        return run_full_fallback(
            root,
            store,
            manifests,
            package_manifests,
            discovery,
            recovered,
            fresh_is_complete_corpus,
            &changed_paths,
            &deleted_paths,
            force_full,
            explicit_affected,
            limits,
            "resolution budget gap during subset resolve",
            diagnostics,
        );
    }

    // Compute per-file analysis contributions for the affected closure and merge
    // with stored unchanged contributions.
    let affected_contributions =
        build_contributions_from_resolution(&affected_extractions, &subset.result);
    unchanged_contributions.extend(affected_contributions.iter().cloned());
    let total_files_after = unchanged_contributions.len();
    let mut unresolved_taxonomy = UnresolvedTaxonomy::default();
    for c in &unchanged_contributions {
        unresolved_taxonomy.merge(&c.taxonomy);
    }
    let mut analysis = analyze_from_contributions_with_packages(
        &unchanged_contributions,
        discovery,
        None,
        package_manifests,
    );
    if let Some(reason) = resolver.degraded_reason() {
        diagnostics.push(reason.clone());
        analysis.qualify(&reason);
    }
    let files_resolved = subset.files_resolved;
    drop(resolver);
    drop(unchanged_contributions);

    Ok(IncrementalBuildOutput {
        mode: BuildExecutionMode::SplicedIncremental,
        write_extractions: affected_extractions,
        resolution: subset.result,
        analysis,
        analysis_contributions: affected_contributions,
        affected_paths: affected.into_iter().collect(),
        deleted_paths: deleted_paths.into_iter().collect(),
        spliced_resolution: true,
        resolution_budget_json: None,
        diagnostics,
        files_resolved,
        total_files: total_files_after,
        unresolved_taxonomy,
    })
}

#[allow(clippy::too_many_arguments)]
fn run_full_fallback(
    root: &Path,
    store: &Store,
    manifests: &ProjectManifests,
    package_manifests: Option<&PackageManifestSet>,
    discovery: DiscoveryCoverage,
    fresh_extractions: Vec<Extraction>,
    fresh_is_complete_corpus: bool,
    changed_paths: &BTreeSet<String>,
    deleted_paths: &BTreeSet<String>,
    force_full: bool,
    explicit_affected: Option<Vec<String>>,
    limits: ResolutionLimits,
    reason: &'static str,
    mut diagnostics: Vec<String>,
) -> Result<IncrementalBuildOutput> {
    let mut all_extractions: Vec<Extraction> = if fresh_is_complete_corpus {
        fresh_extractions
            .into_iter()
            .filter(|ext| !deleted_paths.contains(&ext.file_path))
            .collect()
    } else {
        let mut by_path: BTreeMap<String, Extraction> = fresh_extractions
            .into_iter()
            .filter(|ext| !deleted_paths.contains(&ext.file_path))
            .map(|ext| (ext.file_path.clone(), ext))
            .collect();
        let stored = store.latest_extractions()?;
        for ext in stored {
            if !deleted_paths.contains(&ext.file_path) && !by_path.contains_key(&ext.file_path) {
                by_path.insert(ext.file_path.clone(), ext);
            }
        }
        by_path.into_values().collect()
    };
    all_extractions.sort_by(|a, b| a.file_path.cmp(&b.file_path));

    let mut resolver = Resolver::new();
    resolver.index_project_manifests(manifests);
    resolver.index_extractions(&all_extractions);
    resolver.mark_go_dirs_incomplete(devmap_extract::go_dirs_with_unindexed_files(
        root,
        all_extractions.iter().map(|ext| ext.file_path.as_str()),
    ));
    let resolution = resolver.resolve_all_with_limits(&all_extractions, limits)?;

    let budget_gaps = resolution.budget_gaps();
    let resolution_budget_json = if budget_gaps.is_empty() && !has_custom_budget_cap(&limits) {
        None
    } else {
        for gap in &budget_gaps {
            diagnostics.push(format!("resolution capped: {}", gap.describe()));
        }
        let docs: Vec<serde_json::Value> = budget_gaps
            .iter()
            .map(|gap| {
                serde_json::json!({
                    "limit": gap.limit,
                    "names_truncated": gap.names_truncated,
                    "candidates_dropped": gap.candidates_dropped,
                    "names_skipped": gap.names_skipped,
                    "sites": gap.sites,
                    "sample_names": gap.sample_names,
                    "names_total": gap.names_total,
                })
            })
            .collect();
        Some(serde_json::to_string(&serde_json::json!({
            "custom_limits": has_custom_budget_cap(&limits),
            "gaps": docs,
        }))?)
    };

    let analysis_contributions = build_contributions_from_resolution(&all_extractions, &resolution);
    let mut unresolved_taxonomy = UnresolvedTaxonomy::default();
    for c in &analysis_contributions {
        unresolved_taxonomy.merge(&c.taxonomy);
    }
    let mut analysis =
        analyze_with_packages(&all_extractions, &resolution, discovery, package_manifests);
    if let Some(degraded) = resolver.degraded_reason() {
        diagnostics.push(degraded.clone());
        analysis.qualify(&degraded);
    }

    let affected_paths = if force_full {
        Vec::new()
    } else if let Some(explicit) = explicit_affected {
        explicit
    } else if store
        .latest_generation_payload_is_current()
        .unwrap_or(false)
        && (!changed_paths.is_empty() || !deleted_paths.is_empty())
    {
        changed_paths.iter().cloned().collect()
    } else {
        Vec::new()
    };

    let files_resolved = all_extractions.len();
    let total_files = all_extractions.len();
    drop(resolver);

    Ok(IncrementalBuildOutput {
        mode: BuildExecutionMode::FullFallback(reason),
        write_extractions: all_extractions,
        resolution,
        analysis,
        analysis_contributions,
        affected_paths,
        deleted_paths: deleted_paths.iter().cloned().collect(),
        spliced_resolution: false,
        resolution_budget_json,
        diagnostics,
        files_resolved,
        total_files,
        unresolved_taxonomy,
    })
}

fn recover_fresh_vec(map: HashMap<String, Extraction>) -> Vec<Extraction> {
    let mut vec: Vec<Extraction> = map.into_values().collect();
    vec.sort_by(|a, b| a.file_path.cmp(&b.file_path));
    vec
}

/// Compare symbol signatures, imports, and exports between `before` and `after`
/// for `path`, recording every affected symbol name and module stem.
fn collect_symbol_and_import_diff(
    before: Option<&Extraction>,
    after: Option<&Extraction>,
    path: &str,
    changed_names: &mut HashSet<String>,
    changed_stems: &mut HashSet<String>,
) {
    fn sig_of(
        s: &ExtractedSymbol,
    ) -> (
        &str,
        &str,
        devmap_extract::model::SymbolKind,
        bool,
        Option<&str>,
        Option<&str>,
        Option<&str>,
    ) {
        (
            s.name.as_str(),
            s.qualified_name.as_str(),
            s.kind,
            s.is_exported,
            s.return_type.as_deref(),
            s.parent_symbol.as_deref(),
            s.signature.as_deref(),
        )
    }
    let before_sigs: HashSet<_> = before
        .map(|e| e.symbols.iter().map(sig_of).collect())
        .unwrap_or_default();
    let after_sigs: HashSet<_> = after
        .map(|e| e.symbols.iter().map(sig_of).collect())
        .unwrap_or_default();

    for sig in before_sigs.symmetric_difference(&after_sigs) {
        changed_names.insert(sig.0.to_string());
    }

    fn import_sig(
        i: &ExtractedImport,
    ) -> (
        &str,
        &str,
        &[String],
        &[String],
        Option<&str>,
        Option<&devmap_extract::model::PathLoad>,
    ) {
        (
            i.raw_import.as_str(),
            i.module_specifier.as_str(),
            i.imported_names.as_slice(),
            i.local_names.as_slice(),
            i.alias.as_deref(),
            i.path_load.as_ref(),
        )
    }
    let imports_changed = match (before, after) {
        (Some(b), Some(a)) => {
            b.imports.len() != a.imports.len()
                || b.imports
                    .iter()
                    .zip(a.imports.iter())
                    .any(|(bi, ai)| import_sig(bi) != import_sig(ai))
        }
        (None, Some(_)) | (Some(_), None) => true,
        (None, None) => false,
    };
    let exports_changed = match (before, after) {
        (Some(b), Some(a)) => {
            b.exports.len() != a.exports.len()
                || b.exports.iter().zip(a.exports.iter()).any(|(be, ae)| {
                    be.exported_name != ae.exported_name
                        || be.local_name != ae.local_name
                        || be.module_specifier != ae.module_specifier
                })
        }
        (None, Some(_)) | (Some(_), None) => true,
        (None, None) => false,
    };
    if before.is_none() || after.is_none() || imports_changed || exports_changed {
        add_path_stems(path, changed_stems);
        for ext in before.into_iter().chain(after) {
            for imp in &ext.imports {
                for name in &imp.imported_names {
                    changed_names.insert(name.clone());
                }
            }
            for exp in &ext.exports {
                changed_names.insert(exp.exported_name.clone());
                if let Some(local) = &exp.local_name {
                    changed_names.insert(local.clone());
                }
            }
        }
    }
}

fn add_path_stems(path: &str, stems: &mut HashSet<String>) {
    let file_name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let stem = file_name
        .rsplit_once('.')
        .map_or(file_name, |(base, _)| base);
    if !stem.is_empty() {
        stems.insert(stem.to_string());
    }
    if matches!(stem, "mod" | "index" | "__init__" | "lib" | "main") {
        if let Some(parent) = path.rsplit_once('/').map(|(d, _)| d) {
            let dir_name = parent.rsplit('/').next().unwrap_or(parent);
            if !dir_name.is_empty() {
                stems.insert(dir_name.to_string());
            }
        }
    }
}

/// Rust `mod foo;` / `#[path = "..."] mod foo;` declarations in an extraction.
pub fn rust_mod_decls_of(ext: &Extraction) -> BTreeSet<(String, String)> {
    ext.imports
        .iter()
        .filter_map(|imp| {
            let name = devmap_extract::model::rust_mod_declaration_name(&imp.raw_import)?;
            Some((name.to_string(), imp.module_specifier.clone()))
        })
        .collect()
}

/// Candidate repo-relative target paths for a Rust `mod` declaration.
pub fn rust_mod_target_candidates(declarer: &str, mod_name: &str, spec: &str) -> Vec<String> {
    let dir = declarer.rsplit_once('/').map_or("", |(d, _)| d);
    let file_name = declarer.rsplit('/').next().unwrap_or(declarer);
    let join = |base: &str, rel: &str| {
        let mut parts: Vec<&str> = base.split('/').filter(|s| !s.is_empty()).collect();
        for seg in rel.split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                s => parts.push(s),
            }
        }
        parts.join("/")
    };
    let mut out = Vec::new();
    let tail = spec.strip_prefix("self::").unwrap_or(spec);
    if tail.contains('/') || tail.ends_with(".rs") || tail.starts_with('.') {
        out.push(join(dir, tail));
        return out;
    }
    let is_mod_root = matches!(file_name, "lib.rs" | "main.rs" | "mod.rs");
    let base = if is_mod_root {
        dir.to_string()
    } else {
        let stem = file_name.strip_suffix(".rs").unwrap_or(file_name);
        if dir.is_empty() {
            stem.to_string()
        } else {
            format!("{dir}/{stem}")
        }
    };
    out.push(join(&base, &format!("{mod_name}.rs")));
    out.push(join(&base, &format!("{mod_name}/mod.rs")));
    out
}
