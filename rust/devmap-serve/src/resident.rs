//! Resident in-memory resolver index and per-file resolution cache for the daemon.
//!
//! Holding the warmed [`Resolver`], per-file [`Extraction`]s, and per-file
//! [`ReusedFileResolution`]s in memory across drain batches lets steady-state
//! watcher drains and delegated `devmap build` requests patch only changed and
//! deleted files without re-reading every extraction blob from SQLite
//! (`Store::latest_extractions`) or re-indexing the full repository.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use devmap_extract::model::Extraction;
use devmap_extract::ProjectManifests;
use devmap_resolve::resolver::{
    PatchReport, ResolutionBudgetUsage, ResolveReuse, ReusedFileResolution,
};
use devmap_resolve::{LimitPolicy, ResolutionLimits, Resolver};
use devmap_store::DiscoveryInventory;
use serde::{Deserialize, Serialize};
use tracing::warn;

/// Default idle duration after which the daemon drops its resident resolver
/// state to bound background RAM. Set `DEVMAP_RESIDENT_IDLE_SECS=0` to disable.
pub const DEFAULT_RESIDENT_IDLE_SECS: u64 = 300;

/// Default resident memory ceiling (process RSS in MiB). When exceeded after a
/// build/drain or on an idle tick, the resident resolver state is evicted and
/// rebuilt on demand on the next edit. Set `DEVMAP_RESIDENT_MAX_RSS_MB=0` to
/// disable.
pub const DEFAULT_RESIDENT_MAX_RSS_MB: u64 = 2048;

/// Fraction of repository files that, if changed across a git HEAD jump, triggers
/// a full resident rebuild instead of an incremental patch (1/4 = 25%).
pub const HEAD_CHANGE_REBUILD_RATIO_NUM: usize = 1;
pub const HEAD_CHANGE_REBUILD_RATIO_DEN: usize = 4;

/// Absolute file-change count across a git HEAD jump above which the daemon
/// rebuilds resident state from scratch.
pub const HEAD_CHANGE_REBUILD_ABS_FILES: usize = 500;

/// Resolution-limit overrides serialized over IPC for a delegated `build`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcResolveLimits {
    #[serde(default)]
    pub candidate_visits: Option<u64>,
    #[serde(default)]
    pub retained_candidate_bytes: Option<u64>,
    #[serde(default)]
    pub ambiguity_evidence_bytes: Option<u64>,
    #[serde(default)]
    pub degraded_candidates: Option<usize>,
    #[serde(default)]
    pub refuse: bool,
}

impl IpcResolveLimits {
    pub fn to_resolution_limits(&self) -> ResolutionLimits {
        let mut limits = ResolutionLimits::default();
        if let Some(v) = self.candidate_visits {
            limits.candidate_visits = v;
        }
        if let Some(v) = self.retained_candidate_bytes {
            limits.retained_candidate_bytes = v;
        }
        if let Some(v) = self.ambiguity_evidence_bytes {
            limits.ambiguity_evidence_bytes = v;
        }
        if let Some(v) = self.degraded_candidates {
            limits.degraded_candidates = v;
        }
        if self.refuse {
            limits.on_exceed = LimitPolicy::Refuse;
        }
        limits
    }

    pub fn from_resolution_limits(limits: &ResolutionLimits) -> Self {
        Self {
            candidate_visits: Some(limits.candidate_visits),
            retained_candidate_bytes: Some(limits.retained_candidate_bytes),
            ambiguity_evidence_bytes: Some(limits.ambiguity_evidence_bytes),
            degraded_candidates: Some(limits.degraded_candidates),
            refuse: matches!(limits.on_exceed, LimitPolicy::Refuse),
        }
    }
}

/// Parameters for an IPC-delegated incremental `devmap build`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DelegatedBuildRequest {
    #[serde(default)]
    pub affected: Vec<String>,
    #[serde(default)]
    pub deleted: Vec<String>,
    #[serde(default)]
    pub verify_rows: bool,
    #[serde(default)]
    pub resolve_limits: Option<IpcResolveLimits>,
}

/// Atomic counters tracking resident-index lifecycle events.
#[derive(Default)]
pub struct ResidentStats {
    hits: AtomicU64,
    rebuilds: AtomicU64,
    evictions: AtomicU64,
    delegated_builds: AtomicU64,
}

/// Point-in-time snapshot of [`ResidentStats`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResidentStatsSnapshot {
    pub hits: u64,
    pub rebuilds: u64,
    pub evictions: u64,
    pub delegated_builds: u64,
}

impl ResidentStats {
    pub fn record_hit(&self) {
        self.hits.fetch_add(1, Ordering::SeqCst);
    }

    pub fn record_rebuild(&self) {
        self.rebuilds.fetch_add(1, Ordering::SeqCst);
    }

    pub fn record_eviction(&self) {
        self.evictions.fetch_add(1, Ordering::SeqCst);
    }

    pub fn record_delegated_build(&self) {
        self.delegated_builds.fetch_add(1, Ordering::SeqCst);
    }

    pub fn snapshot(&self) -> ResidentStatsSnapshot {
        ResidentStatsSnapshot {
            hits: self.hits.load(Ordering::SeqCst),
            rebuilds: self.rebuilds.load(Ordering::SeqCst),
            evictions: self.evictions.load(Ordering::SeqCst),
            delegated_builds: self.delegated_builds.load(Ordering::SeqCst),
        }
    }
}

/// Warmed resolver + extraction + per-file resolution state retained in memory
/// by [`crate::Daemon`] between drain batches and delegated builds.
pub(crate) struct ResidentState {
    pub(crate) generation_id: u32,
    pub(crate) head_sha: String,
    pub(crate) policy_rule_set: String,
    pub(crate) manifests: ProjectManifests,
    /// Sorted by `file_path`.
    pub(crate) extractions: BTreeMap<String, Extraction>,
    pub(crate) resolver: Resolver,
    pub(crate) file_resolutions: BTreeMap<String, ReusedFileResolution>,
    pub(crate) last_full_usage: Option<ResolutionBudgetUsage>,
    pub(crate) limits: ResolutionLimits,
    pub(crate) inventory: DiscoveryInventory,
    pub(crate) last_used: Instant,
}

impl ResidentState {
    pub(crate) fn sorted_extractions(&self) -> Vec<Extraction> {
        self.extractions.values().cloned().collect()
    }

    pub(crate) fn file_hashes(&self) -> BTreeMap<String, u64> {
        self.extractions
            .iter()
            .map(|(path, ext)| (path.clone(), ext.content_hash))
            .collect()
    }

    pub(crate) fn limits_match(&self, limits: &ResolutionLimits) -> bool {
        self.limits.candidate_visits == limits.candidate_visits
            && self.limits.retained_candidate_bytes == limits.retained_candidate_bytes
            && self.limits.ambiguity_evidence_bytes == limits.ambiguity_evidence_bytes
            && self.limits.degraded_candidates == limits.degraded_candidates
            && matches!(
                (&self.limits.on_exceed, &limits.on_exceed),
                (LimitPolicy::Degrade, LimitPolicy::Degrade)
                    | (LimitPolicy::Refuse, LimitPolicy::Refuse)
            )
    }

    pub(crate) fn touch(&mut self) {
        self.last_used = Instant::now();
    }
}

/// Resolve the resident idle eviction timeout from an explicit override or
/// `DEVMAP_RESIDENT_IDLE_SECS` (falling back to [`DEFAULT_RESIDENT_IDLE_SECS`]).
/// `None` means idle eviction is disabled.
pub(crate) fn resolve_resident_idle_timeout(
    explicit: Option<Option<Duration>>,
) -> Option<Duration> {
    match explicit {
        Some(value) => value,
        None => match std::env::var("DEVMAP_RESIDENT_IDLE_SECS") {
            Ok(raw) => match raw.trim().parse::<u64>() {
                Ok(0) => None,
                Ok(secs) => Some(Duration::from_secs(secs)),
                Err(_) => {
                    warn!(
                        "DEVMAP_RESIDENT_IDLE_SECS={raw:?} is not a non-negative integer; \
                         using the default {DEFAULT_RESIDENT_IDLE_SECS}s"
                    );
                    Some(Duration::from_secs(DEFAULT_RESIDENT_IDLE_SECS))
                }
            },
            Err(_) => Some(Duration::from_secs(DEFAULT_RESIDENT_IDLE_SECS)),
        },
    }
}

/// Resolve the resident memory ceiling in bytes from an explicit override or
/// `DEVMAP_RESIDENT_MAX_RSS_MB` (falling back to [`DEFAULT_RESIDENT_MAX_RSS_MB`]).
/// `None` means memory-ceiling eviction is disabled.
pub(crate) fn resolve_resident_memory_ceiling(explicit: Option<Option<u64>>) -> Option<u64> {
    match explicit {
        Some(value) => value,
        None => match std::env::var("DEVMAP_RESIDENT_MAX_RSS_MB") {
            Ok(raw) => match raw.trim().parse::<u64>() {
                Ok(0) => None,
                Ok(mib) => Some(mib.saturating_mul(1024 * 1024)),
                Err(_) => {
                    warn!(
                        "DEVMAP_RESIDENT_MAX_RSS_MB={raw:?} is not a non-negative integer; \
                         using the default {DEFAULT_RESIDENT_MAX_RSS_MB} MiB"
                    );
                    Some(DEFAULT_RESIDENT_MAX_RSS_MB.saturating_mul(1024 * 1024))
                }
            },
            Err(_) => Some(DEFAULT_RESIDENT_MAX_RSS_MB.saturating_mul(1024 * 1024)),
        },
    }
}

/// Best-effort resident set size (RSS) of the current process in bytes.
///
/// On Linux this parses `VmRSS:` from `/proc/self/status` without external
/// dependencies or `unsafe`. On platforms without `/proc/self/status` it
/// returns `None` and the idle eviction policy still bounds background RAM.
pub(crate) fn current_rss_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                let kib = rest.split_whitespace().next()?.parse::<u64>().ok()?;
                return Some(kib.saturating_mul(1024));
            }
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Whether a git HEAD jump changed enough of the tree to warrant a clean
/// resident rebuild rather than an incremental patch.
pub(crate) fn head_change_exceeds_threshold(changed_count: usize, total_files: usize) -> bool {
    if changed_count > HEAD_CHANGE_REBUILD_ABS_FILES {
        return true;
    }
    if total_files == 0 {
        return false;
    }
    changed_count.saturating_mul(HEAD_CHANGE_REBUILD_RATIO_DEN)
        > total_files.saturating_mul(HEAD_CHANGE_REBUILD_RATIO_NUM)
}

/// Whether a partial resolution pass reusing cached per-file results must fall
/// back to a full resolve because a resolution budget was exceeded or could
/// have been exceeded when combined with the reused files' prior budget.
pub(crate) fn reuse_must_fall_back(
    reused: &BTreeMap<String, ReusedFileResolution>,
    saved: Option<&ResolutionBudgetUsage>,
    outcome: &ResolveReuse,
    limits: &ResolutionLimits,
) -> bool {
    if reused.is_empty() {
        return false;
    }
    let Some(saved) = saved else {
        return true;
    };
    if !outcome.result.budget_gaps().is_empty() {
        return true;
    }
    saved.visits.saturating_add(outcome.budget.visits) > limits.candidate_visits
        || saved
            .retained_bytes
            .saturating_add(outcome.budget.retained_bytes)
            > limits.retained_candidate_bytes
        || saved
            .evidence_bytes
            .saturating_add(outcome.budget.evidence_bytes)
            > limits.ambiguity_evidence_bytes
}

/// Compute the set of files that must be re-resolved after patching `changed`
/// and `deleted` files in the resident [`Resolver`].
///
/// Returns `None` when a full resolve (still over the already-patched resident
/// `Resolver`) is required to guarantee byte-for-byte parity with a cold build.
pub(crate) fn compute_resident_affected_closure(
    old_extractions: &BTreeMap<String, Extraction>,
    new_extractions: &BTreeMap<String, Extraction>,
    file_resolutions: &BTreeMap<String, ReusedFileResolution>,
    changed: &BTreeSet<String>,
    deleted: &BTreeSet<String>,
    patch_report: &PatchReport,
) -> Option<BTreeSet<String>> {
    if patch_report.full_resolve_required {
        return None;
    }
    if new_extractions.is_empty() {
        return Some(BTreeSet::new());
    }
    // Any manifest / resolution-input file change can redirect imports across
    // the whole tree without changing any symbol name.
    if changed.iter().chain(deleted.iter()).any(|path| {
        devmap_extract::is_resolution_input_name(path.rsplit(['/', '\\']).next().unwrap_or(path))
    }) {
        return None;
    }

    let mut touched: BTreeSet<String> = changed.iter().cloned().collect();
    touched.extend(deleted.iter().cloned());
    if touched.is_empty() {
        return Some(BTreeSet::new());
    }

    // Collect every symbol name whose definition was added, removed, or edited
    // in a touched file, plus every file that previously resolved an edge into
    // a touched file (so return-type / signature / visibility / re-export edits
    // invalidate direct callers and importers even when symbol names stay the same).
    let mut changed_names: BTreeSet<String> = BTreeSet::new();
    let mut interface_changed_files: BTreeSet<String> = BTreeSet::new();
    for file in &touched {
        interface_changed_files.insert(file.clone());
        let old_ext = old_extractions.get(file);
        let new_ext = new_extractions.get(file);
        match (old_ext, new_ext) {
            (Some(old_ext), Some(new_ext)) => {
                let old_names: BTreeSet<&str> =
                    old_ext.symbols.iter().map(|s| s.name.as_str()).collect();
                let new_names: BTreeSet<&str> =
                    new_ext.symbols.iter().map(|s| s.name.as_str()).collect();
                for name in old_names.symmetric_difference(&new_names) {
                    changed_names.insert((*name).to_string());
                }
            }
            (Some(old_ext), None) => {
                for sym in &old_ext.symbols {
                    changed_names.insert(sym.name.clone());
                }
            }
            (None, Some(new_ext)) => {
                for sym in &new_ext.symbols {
                    changed_names.insert(sym.name.clone());
                }
            }
            (None, None) => {}
        }
    }

    let mut affected: BTreeSet<String> = changed
        .iter()
        .filter(|path| new_extractions.contains_key(path.as_str()))
        .cloned()
        .collect();

    // Rust `mod foo;` / `#[path = "..."] mod foo;` changes alter crate membership
    // and visibility of the target module.
    let mut mod_targets: Vec<String> = Vec::new();
    for file in touched.iter().filter(|path| path.ends_with(".rs")) {
        let current_mods = new_extractions
            .get(file.as_str())
            .map(rust_mod_decls_of)
            .unwrap_or_default();
        let previous_mods = old_extractions
            .get(file.as_str())
            .map(rust_mod_decls_of)
            .unwrap_or_default();
        if current_mods == previous_mods {
            continue;
        }
        for (mod_name, spec) in current_mods
            .symmetric_difference(&previous_mods)
            .chain(current_mods.iter())
        {
            for candidate in rust_mod_target_candidates(file, mod_name, spec) {
                if new_extractions.contains_key(candidate.as_str()) {
                    mod_targets.push(candidate);
                }
            }
        }
    }
    for target in mod_targets {
        if affected.insert(target.clone()) {
            if let Some(ext) = new_extractions.get(&target) {
                for sym in &ext.symbols {
                    changed_names.insert(sym.name.clone());
                }
            }
        }
    }

    // Include every file whose previously cached resolution had an edge into a
    // file whose interface changed (or that was deleted).
    if !interface_changed_files.is_empty() {
        for (file, cached) in file_resolutions {
            if !new_extractions.contains_key(file.as_str()) || affected.contains(file) {
                continue;
            }
            if cached
                .edges
                .iter()
                .any(|edge| interface_changed_files.contains(&edge.target_file))
            {
                affected.insert(file.clone());
            }
        }
    }

    // Include every file that mentions any changed symbol name in its calls,
    // references, or imports.
    if !changed_names.is_empty() {
        for (file, ext) in new_extractions {
            if affected.contains(file) {
                continue;
            }
            let mentions = ext
                .calls
                .iter()
                .any(|call| changed_names.contains(&call.callee_name))
                || ext
                    .references
                    .iter()
                    .any(|reference| changed_names.contains(&reference.name))
                || ext.imports.iter().any(|import| {
                    import
                        .imported_names
                        .iter()
                        .any(|name| changed_names.contains(name))
                });
            if mentions {
                affected.insert(file.clone());
            }
        }
    }

    // If any file in `new_extractions` lacks a cached resolution entry, it must
    // also be resolved.
    for file in new_extractions.keys() {
        if !file_resolutions.contains_key(file) {
            affected.insert(file.clone());
        }
    }

    // Narrowing only pays when it actually narrows.
    if affected.len() * 2 >= new_extractions.len() {
        return None;
    }
    Some(affected)
}

fn rust_mod_decls_of(ext: &Extraction) -> BTreeSet<(String, String)> {
    ext.imports
        .iter()
        .filter_map(|imp| {
            let name = devmap_extract::model::rust_mod_declaration_name(&imp.raw_import)?;
            Some((name.to_string(), imp.module_specifier.clone()))
        })
        .collect()
}

fn rust_mod_target_candidates(declarer: &str, mod_name: &str, spec: &str) -> Vec<String> {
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
