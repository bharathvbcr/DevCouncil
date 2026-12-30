//! Warm in-memory workspace state retained by `devmap-serve` across consecutive
//! incremental builds and watcher drains.
//!
//! Retaining the latest committed generation's indexed `Resolver`, delta-patchable
//! `ResolutionStateSnapshot`, `AnalysisSummary`, `GenerationArchitecture`,
//! `PrecomputedGraphIntel`, and `symbol_sizes` — without holding full
//! `Vec<Extraction>` or duplicate `reused_files` maps — avoids full resolver
//! index rebuilds and full-workspace graph analysis when only a small set of
//! files changed, while keeping resting memory and peak RSS low.
//!
//! What is kept is bounded by [`WarmStateConfig::memory_cap_bytes`] (default
//! 6 GiB, configurable via `DEVMAP_WARM_STATE_MAX_MB` or builder API), compared
//! with the state's measured heap size. A workspace over the limit is not kept,
//! and its next build reads the store. The limit is on what is kept between
//! builds: a build needs memory of its own on top. Entries are evicted
//! automatically after [`WarmStateConfig::idle_timeout`]
//! (default 300 s, configurable via `DEVMAP_WARM_STATE_IDLE_SECS` or builder API).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use devmap_analyze::model::AnalysisSummary;
use devmap_analyze::{PrecomputedGraphIntel, SymbolSizeRecord};
use devmap_extract::{Extraction, ProjectManifests};
use devmap_resolve::resolver::ResolutionStateSnapshot;
use devmap_resolve::Resolver;
use devmap_store::architecture::StoredArchitecture;

use crate::heap_size::{block, grown_block, heap_bytes};
use crate::resolution_size::ResolutionMeter;

/// Default hard cap on warm workspace state memory (6 GiB).
///
/// Room for a repository of about 6,000 files, whose state measured 5.0 GiB. A
/// build that starts from a kept state and one that reads the store each win on
/// some edits; the kept state wins where no line moves.
pub const DEFAULT_WARM_STATE_MEMORY_CAP_BYTES: usize = 6 * 1024 * 1024 * 1024;
/// Default idle eviction timeout for retained warm workspace state (5 minutes).
pub const DEFAULT_WARM_STATE_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// Configuration for [`WarmWorkspaceCache`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WarmStateConfig {
    /// Hard upper bound on the measured heap bytes retained across all cached
    /// workspaces. Setting this to `0` disables caching.
    pub memory_cap_bytes: usize,
    /// Evict cached workspace state after this much time without access.
    /// Setting this to `Duration::ZERO` disables idle eviction.
    pub idle_timeout: Duration,
}

impl Default for WarmStateConfig {
    fn default() -> Self {
        Self::from_env()
    }
}

impl WarmStateConfig {
    /// Read warm-state limits from `DEVMAP_WARM_STATE_MAX_MB` and
    /// `DEVMAP_WARM_STATE_IDLE_SECS`, falling back to the defaults.
    pub fn from_env() -> Self {
        let memory_cap_bytes = std::env::var("DEVMAP_WARM_STATE_MAX_MB")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map(|mb| mb.saturating_mul(1024 * 1024))
            .unwrap_or(DEFAULT_WARM_STATE_MEMORY_CAP_BYTES);
        let idle_timeout = std::env::var("DEVMAP_WARM_STATE_IDLE_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_WARM_STATE_IDLE_TIMEOUT);
        Self {
            memory_cap_bytes,
            idle_timeout,
        }
    }
}

/// Canonical identity of a cached warm workspace snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WarmWorkspaceKey {
    pub repo_root: PathBuf,
    pub generation_id: u32,
    pub package_manifest_fingerprint: String,
}

/// Thin warm state for one repository at a committed generation.
///
/// Omits full `Vec<Extraction>` and redundant `reused_files` maps; prior
/// extractions for affected files (or the full corpus on fallback) are loaded
/// lazily from SQLite, and `resolution_state` is patched in place via
/// `Resolver::resolve_delta_with_limits`.
pub struct WarmWorkspaceEntry {
    pub key: WarmWorkspaceKey,
    /// Project manifests (`tsconfig.json`, `go.mod`, `Cargo.toml`, etc.)
    /// indexed into `resolver`.
    pub project_manifests: ProjectManifests,
    /// Go package directories `resolver` was told hold files the index lacks
    /// ([`devmap_extract::go_dirs_with_unindexed_files`]): read from the disk,
    /// so no comparison of extractions can say that it still holds.
    pub go_dirs_incomplete: Vec<String>,
    /// Pre-indexed resolver matching `project_manifests`, `go_dirs_incomplete`,
    /// and `key.package_manifest_fingerprint`.
    pub resolver: Resolver,
    /// Delta-patchable resolution snapshot for `key.generation_id`
    /// (including `usage`, what the whole tree has been charged).
    pub resolution_state: ResolutionStateSnapshot,
    /// Analysis summary for `key.generation_id`.
    pub analysis: AnalysisSummary,
    /// Derived architectural snapshot for `key.generation_id`.
    pub architecture: StoredArchitecture,
    /// Precomputed graph intelligence (god-node degrees + file coupling).
    pub precomputed_intel: PrecomputedGraphIntel,
    /// Live symbol size records for incremental graph intel updates.
    pub symbol_sizes: Vec<SymbolSizeRecord>,
    /// Heap memory held by this entry, set by [`WarmWorkspaceCache::retain`].
    pub estimated_bytes: usize,
    /// Last time this entry was read or stored.
    pub last_accessed: Instant,
}

impl WarmWorkspaceEntry {
    /// Heap bytes this entry holds.
    ///
    /// Every part is walked whole ([`crate::heap_size`]), and what the
    /// resolver's rows share is counted once ([`crate::resolution_size`]); no
    /// field is assumed to be small. The pattern names each one, so a field
    /// added to the entry does not compile until it is counted here or written
    /// off.
    fn measure(&self) -> usize {
        let Self {
            key: _,
            // A few names per manifest, against rows per call and symbol.
            project_manifests: _,
            go_dirs_incomplete,
            resolver,
            resolution_state,
            analysis,
            architecture,
            precomputed_intel,
            symbol_sizes,
            estimated_bytes: _,
            last_accessed: _,
        } = self;
        let PrecomputedGraphIntel {
            god_nodes,
            circular_imports,
            file_coupling,
        } = precomputed_intel;
        let mut rows = ResolutionMeter::default();
        [
            std::mem::size_of::<Self>(),
            heap_bytes(go_dirs_incomplete),
            heap_bytes(resolver),
            rows.state_snapshot(resolution_state),
            heap_bytes(analysis),
            heap_bytes(architecture),
            heap_bytes(god_nodes),
            heap_bytes(circular_imports),
            heap_bytes(file_coupling),
            symbol_sizes_bytes(symbol_sizes),
        ]
        .into_iter()
        .fold(0, usize::saturating_add)
    }
}

/// [`SymbolSizeRecord`] is not `Serialize`; its text is counted by name.
fn symbol_sizes_bytes(sizes: &[SymbolSizeRecord]) -> usize {
    sizes.iter().fold(
        grown_block(std::mem::size_of_val(sizes)),
        |total, record| {
            let SymbolSizeRecord {
                file_path,
                symbol_name,
                qualified_name,
                kind: _,
                span_start: _,
                span_end: _,
                is_exported: _,
                body_nodes: _,
            } = record;
            [file_path, symbol_name, qualified_name]
                .into_iter()
                .fold(total, |total, text| total.saturating_add(block(text.len())))
        },
    )
}

/// Build [`SymbolSizeRecord`]s from extractions for [`devmap_analyze::compute_precomputed_intel`].
pub fn build_symbol_sizes(extractions: &[Extraction]) -> Vec<SymbolSizeRecord> {
    let total_symbols: usize = extractions.iter().map(|e| e.symbols.len()).sum();
    let mut sizes = Vec::with_capacity(total_symbols);
    for ext in extractions {
        for sym in &ext.symbols {
            if sym.kind == devmap_extract::model::SymbolKind::File {
                continue;
            }
            sizes.push(SymbolSizeRecord {
                file_path: ext.file_path.clone(),
                symbol_name: sym.name.clone(),
                qualified_name: sym.qualified_name.clone(),
                kind: sym.kind,
                span_start: sym.span.start_byte,
                span_end: sym.span.end_byte,
                is_exported: sym.is_exported,
                body_nodes: sym.body_signature.map(|sig| sig.nodes),
            });
        }
    }
    sizes
}

/// Produce updated [`SymbolSizeRecord`]s for changed/deleted files while
/// reusing untouched entries from `prev_symbol_sizes`.
pub fn update_symbol_sizes(
    prev_symbol_sizes: &[SymbolSizeRecord],
    new_extractions: &[Extraction],
    affected_files: &std::collections::BTreeSet<String>,
    deleted_files: &std::collections::BTreeSet<String>,
) -> Vec<SymbolSizeRecord> {
    let mut sizes: Vec<SymbolSizeRecord> = prev_symbol_sizes
        .iter()
        .filter(|r| !affected_files.contains(&r.file_path) && !deleted_files.contains(&r.file_path))
        .cloned()
        .collect();
    for ext in new_extractions {
        if affected_files.contains(&ext.file_path) {
            for sym in &ext.symbols {
                if sym.kind == devmap_extract::model::SymbolKind::File {
                    continue;
                }
                sizes.push(SymbolSizeRecord {
                    file_path: ext.file_path.clone(),
                    symbol_name: sym.name.clone(),
                    qualified_name: sym.qualified_name.clone(),
                    kind: sym.kind,
                    span_start: sym.span.start_byte,
                    span_end: sym.span.end_byte,
                    is_exported: sym.is_exported,
                    body_nodes: sym.body_signature.map(|sig| sig.nodes),
                });
            }
        }
    }
    sizes
}

/// Return `true` when nothing `Resolver::index_extractions` reads differs
/// between `old` and `new`, so the warm [`Resolver`] index can be reused
/// without calling it again.
///
/// Compares [`Extraction::into_index_projection`] of both, whole. That
/// projection is the one statement of what the index passes read, a cold build
/// indexes from nothing else, and `index_projection_parity.rs` in
/// `devmap-resolve` checks it. A list of fields kept here instead went stale:
/// it missed what struct fields, containers and macros are typed from, and the
/// daemon stored edges a cold build of the same tree does not have. Comparing
/// the serialized form means a field added to [`Extraction`] is compared from
/// the day it exists.
///
/// Byte offsets are part of what the index keeps, so an edit that moves the
/// declarations below it reindexes. Resolutions of the untouched files are
/// still reused then, each one checked against the new index.
pub fn extraction_index_inputs_unchanged(old: &Extraction, new: &Extraction) -> bool {
    let index_inputs = |extraction: &Extraction| {
        let mut projection = extraction.clone().into_index_projection();
        // The identity of the file's bytes, which differs on every edit and
        // which no index pass reads.
        projection.content_hash = 0;
        serde_json::to_vec(&projection)
    };
    matches!((index_inputs(old), index_inputs(new)), (Ok(a), Ok(b)) if a == b)
}

/// Observable telemetry counters for [`WarmWorkspaceCache`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WarmWorkspaceStats {
    pub hits: u64,
    pub misses: u64,
    pub memory_cap_evictions: u64,
    pub idle_evictions: u64,
    pub delta_resolutions: u64,
    pub incremental_analyses: u64,
    pub full_fallbacks: u64,
    pub entries: usize,
    pub estimated_bytes: usize,
}

#[derive(Default)]
struct CacheInner {
    entries: HashMap<PathBuf, WarmWorkspaceEntry>,
    total_bytes: usize,
    hits: u64,
    misses: u64,
    memory_cap_evictions: u64,
    idle_evictions: u64,
    delta_resolutions: u64,
    incremental_analyses: u64,
    full_fallbacks: u64,
}

/// Thread-safe, memory-bounded, idle-evicting cache of warm workspace state
/// keyed by canonical `repo_root`.
pub struct WarmWorkspaceCache {
    config: WarmStateConfig,
    inner: Mutex<CacheInner>,
}

impl Default for WarmWorkspaceCache {
    fn default() -> Self {
        Self::new(WarmStateConfig::default())
    }
}

impl WarmWorkspaceCache {
    pub fn new(config: WarmStateConfig) -> Self {
        Self {
            config,
            inner: Mutex::new(CacheInner::default()),
        }
    }

    pub fn config(&self) -> WarmStateConfig {
        self.config
    }

    /// Take the cached entry for `repo_root` if and only if its committed
    /// `generation_id` matches and it has not expired.
    ///
    /// Taking ownership avoids cloning `Resolver` and `Vec<Extraction>` during
    /// an incremental build; the caller calls [`Self::put`] with the updated
    /// state after the new generation commits.
    pub fn take_matching(
        &self,
        repo_root: &Path,
        generation_id: u32,
    ) -> Option<WarmWorkspaceEntry> {
        let mut inner = crate::lock_recover(&self.inner);
        Self::evict_idle_locked(&mut inner, self.config.idle_timeout);
        let entry = inner.entries.remove(repo_root);
        match entry {
            Some(mut entry) => {
                inner.total_bytes = inner.total_bytes.saturating_sub(entry.estimated_bytes);
                if entry.key.generation_id == generation_id {
                    inner.hits = inner.hits.saturating_add(1);
                    entry.last_accessed = Instant::now();
                    Some(entry)
                } else {
                    inner.misses = inner.misses.saturating_add(1);
                    None
                }
            }
            None => {
                inner.misses = inner.misses.saturating_add(1);
                None
            }
        }
    }

    /// Measure the state of a generation just committed and [`Self::put`] it.
    /// With caching disabled nothing is measured.
    pub fn retain(&self, mut entry: WarmWorkspaceEntry) -> bool {
        if self.config.memory_cap_bytes != 0 {
            entry.estimated_bytes = entry.measure();
        }
        self.put(entry)
    }

    /// Store a warm workspace entry under the size it carries, enforcing the
    /// configured memory cap by evicting least-recently-used entries (or refusing to retain an
    /// entry that individually exceeds the cap).
    ///
    /// Returns `true` if the entry was retained, or `false` if it exceeded
    /// `memory_cap_bytes`.
    pub fn put(&self, mut entry: WarmWorkspaceEntry) -> bool {
        let mut inner = crate::lock_recover(&self.inner);
        Self::evict_idle_locked(&mut inner, self.config.idle_timeout);

        if let Some(prev) = inner.entries.remove(&entry.key.repo_root) {
            inner.total_bytes = inner.total_bytes.saturating_sub(prev.estimated_bytes);
        }

        if self.config.memory_cap_bytes == 0 || entry.estimated_bytes > self.config.memory_cap_bytes
        {
            inner.memory_cap_evictions = inner.memory_cap_evictions.saturating_add(1);
            return false;
        }

        while inner.total_bytes.saturating_add(entry.estimated_bytes) > self.config.memory_cap_bytes
        {
            let Some(oldest_key) = inner
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_accessed)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(evicted) = inner.entries.remove(&oldest_key) {
                inner.total_bytes = inner.total_bytes.saturating_sub(evicted.estimated_bytes);
                inner.memory_cap_evictions = inner.memory_cap_evictions.saturating_add(1);
            }
        }

        entry.last_accessed = Instant::now();
        inner.total_bytes = inner.total_bytes.saturating_add(entry.estimated_bytes);
        inner.entries.insert(entry.key.repo_root.clone(), entry);
        true
    }

    /// Evict all entries whose idle duration has reached `idle_timeout`.
    /// Returns the number of evicted entries.
    pub fn evict_idle(&self) -> usize {
        let mut inner = crate::lock_recover(&self.inner);
        Self::evict_idle_locked(&mut inner, self.config.idle_timeout)
    }

    /// Drop any cached entry for `repo_root`.
    pub fn invalidate(&self, repo_root: &Path) {
        let mut inner = crate::lock_recover(&self.inner);
        if let Some(prev) = inner.entries.remove(repo_root) {
            inner.total_bytes = inner.total_bytes.saturating_sub(prev.estimated_bytes);
        }
    }

    /// Drop all cached entries immediately.
    pub fn clear(&self) {
        let mut inner = crate::lock_recover(&self.inner);
        inner.entries.clear();
        inner.total_bytes = 0;
    }

    pub fn record_delta_resolution(&self) {
        let mut inner = crate::lock_recover(&self.inner);
        inner.delta_resolutions = inner.delta_resolutions.saturating_add(1);
    }

    pub fn record_incremental_analysis(&self) {
        let mut inner = crate::lock_recover(&self.inner);
        inner.incremental_analyses = inner.incremental_analyses.saturating_add(1);
    }

    pub fn record_full_fallback(&self) {
        let mut inner = crate::lock_recover(&self.inner);
        inner.full_fallbacks = inner.full_fallbacks.saturating_add(1);
    }

    pub fn stats(&self) -> WarmWorkspaceStats {
        let inner = crate::lock_recover(&self.inner);
        WarmWorkspaceStats {
            hits: inner.hits,
            misses: inner.misses,
            memory_cap_evictions: inner.memory_cap_evictions,
            idle_evictions: inner.idle_evictions,
            delta_resolutions: inner.delta_resolutions,
            incremental_analyses: inner.incremental_analyses,
            full_fallbacks: inner.full_fallbacks,
            entries: inner.entries.len(),
            estimated_bytes: inner.total_bytes,
        }
    }

    fn evict_idle_locked(inner: &mut CacheInner, idle_timeout: Duration) -> usize {
        if idle_timeout.is_zero() || inner.entries.is_empty() {
            return 0;
        }
        let now = Instant::now();
        let expired: Vec<PathBuf> = inner
            .entries
            .iter()
            .filter(|(_, e)| now.saturating_duration_since(e.last_accessed) >= idle_timeout)
            .map(|(k, _)| k.clone())
            .collect();
        let count = expired.len();
        for key in expired {
            if let Some(evicted) = inner.entries.remove(&key) {
                inner.total_bytes = inner.total_bytes.saturating_sub(evicted.estimated_bytes);
                inner.idle_evictions = inner.idle_evictions.saturating_add(1);
            }
        }
        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use devmap_analyze::DiscoveryCoverage;

    fn dummy_entry(root: &str, gen_id: u32, estimated_bytes: usize) -> WarmWorkspaceEntry {
        use devmap_resolve::resolver::ResolutionBudgetUsage;
        use devmap_resolve::ResolutionResult;
        use std::collections::BTreeMap;

        let resolver = Resolver::new();
        let resolution = ResolutionResult {
            edges: Vec::new(),
            receiver_types: BTreeMap::new(),
            reexport_chains: BTreeMap::new(),
            unresolved: Vec::new(),
        };
        let analysis = devmap_analyze::analyze_with_packages(
            &[],
            &resolution,
            DiscoveryCoverage::none(),
            None,
        );
        let architecture = devmap_store::architecture::derive_generation_architecture(
            gen_id,
            &[],
            &resolution,
            &analysis,
        );
        let live_files = std::collections::BTreeSet::new();
        let precomputed_intel =
            devmap_analyze::compute_precomputed_intel(&resolution.edges, &live_files, &[]);
        let resolution_state = ResolutionStateSnapshot::from_full_resolve(
            &[],
            resolution.edges,
            resolution.unresolved,
            BTreeMap::new(),
            ResolutionBudgetUsage::default(),
        );
        WarmWorkspaceEntry {
            key: WarmWorkspaceKey {
                repo_root: PathBuf::from(root),
                generation_id: gen_id,
                package_manifest_fingerprint: "fp".to_string(),
            },
            project_manifests: ProjectManifests::default(),
            go_dirs_incomplete: Vec::new(),
            resolver,
            resolution_state,
            analysis,
            architecture,
            precomputed_intel,
            symbol_sizes: Vec::new(),
            estimated_bytes,
            last_accessed: Instant::now(),
        }
    }

    /// The largest state measured when the default was chosen: a repository of
    /// 6,105 files, after a few updates. The default has to keep it.
    #[test]
    fn the_default_limit_keeps_the_largest_state_measured() {
        let measured = 5_152 * 1024 * 1024;
        let cache = WarmWorkspaceCache::new(WarmStateConfig {
            memory_cap_bytes: DEFAULT_WARM_STATE_MEMORY_CAP_BYTES,
            idle_timeout: Duration::ZERO,
        });
        assert!(cache.put(dummy_entry("/large", 1, measured)));
        assert_eq!(cache.stats().entries, 1);
    }

    /// Every edit here changes what the index holds for the file; the last one
    /// changes nothing the index reads.
    #[test]
    fn the_warm_index_is_kept_only_while_its_inputs_stand() {
        let same = |path: &str, old: &str, new: &str| {
            extraction_index_inputs_unchanged(
                &devmap_extract::extract_file(path, old),
                &devmap_extract::extract_file(path, new),
            )
        };
        for (path, old, new) in [
            (
                "a.rs",
                "pub struct H { pub a: A }\n",
                "pub struct H { pub a: B }\n",
            ),
            (
                "a.rs",
                "pub struct H { pub a: Vec<A> }\n",
                "pub struct H { pub a: Vec<B> }\n",
            ),
            (
                "a.rs",
                "macro_rules! m { () => { f(); } }\n",
                "macro_rules! m { () => { fn f() {} } }\n",
            ),
            (
                "a.ts",
                "export class H { a: A }\n",
                "export class H { a: B }\n",
            ),
            (
                "a.go",
                "package p\ntype H struct{ a A }\n",
                "package p\ntype H struct{ a B }\n",
            ),
            ("a.kt", "package p\nclass H\n", "package q\nclass H\n"),
            (
                "a.py",
                "__all__ = ['f']\ndef f(): pass\n",
                "__all__ = ['g']\ndef f(): pass\n",
            ),
            (
                "a.rs",
                "fn a() {}\nfn b() {}\n",
                "// moved\nfn a() {}\nfn b() {}\n",
            ),
        ] {
            assert!(!same(path, old, new), "{old:?} -> {new:?}");
        }
        assert!(same("a.rs", "fn a() -> u8 { 1 }\n", "fn a() -> u8 { 2 }\n"));
    }

    #[test]
    fn memory_cap_evicts_oversized_and_lru_entries() {
        let cache = WarmWorkspaceCache::new(WarmStateConfig {
            memory_cap_bytes: 1000,
            idle_timeout: Duration::from_secs(60),
        });
        assert!(!cache.put(dummy_entry("/oversized", 1, 1500)));
        assert_eq!(cache.stats().memory_cap_evictions, 1);
        assert_eq!(cache.stats().entries, 0);

        assert!(cache.put(dummy_entry("/repo_a", 1, 600)));
        std::thread::sleep(Duration::from_millis(5));
        assert!(cache.put(dummy_entry("/repo_b", 1, 600)));
        // repo_a should be evicted to keep total <= 1000.
        assert_eq!(cache.stats().entries, 1);
        assert_eq!(cache.stats().estimated_bytes, 600);
        assert!(cache.take_matching(Path::new("/repo_a"), 1).is_none());
        assert!(cache.take_matching(Path::new("/repo_b"), 1).is_some());
    }

    #[test]
    fn idle_timeout_evicts_expired_entries() {
        let cache = WarmWorkspaceCache::new(WarmStateConfig {
            memory_cap_bytes: 10_000,
            idle_timeout: Duration::from_millis(20),
        });
        assert!(cache.put(dummy_entry("/repo_idle", 7, 500)));
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(cache.evict_idle(), 1);
        assert_eq!(cache.stats().idle_evictions, 1);
        assert_eq!(cache.stats().entries, 0);
        assert!(cache.take_matching(Path::new("/repo_idle"), 7).is_none());
    }

    #[test]
    fn generation_mismatch_invalidates_entry() {
        let cache = WarmWorkspaceCache::new(WarmStateConfig {
            memory_cap_bytes: 10_000,
            idle_timeout: Duration::from_secs(60),
        });
        assert!(cache.put(dummy_entry("/repo", 3, 500)));
        assert!(cache.take_matching(Path::new("/repo"), 4).is_none());
        assert_eq!(cache.stats().misses, 1);
        assert_eq!(cache.stats().entries, 0);
    }
}
