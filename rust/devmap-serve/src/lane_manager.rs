//! Background lane manager for leased stacked worktrees.
//!
//! A leased stacked worktree answers MCP queries from an immutable `base.sqlite`
//! merged with a per-worktree `delta.sqlite`. Reopening `StackedStore`,
//! rebuilding `merged_edges`, and spawning `git status` / `git diff` on every
//! MCP request puts multi-second latency on the hot path.
//!
//! [`LaneManager`] keeps one bounded LRU of active leased worktrees (capped at
//! [`crate::repo_scope::STORE_CACHE_CAP`], idle-evicted after
//! [`crate::repo_scope::STORE_IDLE_TTL`]). Each active lane holds an atomically
//! swappable `Arc<LaneSnapshot>` whose base [`devmap_store::Store`] and cached
//! `Arc<GenerationEdges>` stay warm across delta reloads, plus a background
//! watcher and freshness tracker that:
//! - watches `stack_lease.json`, `delta.sqlite` (`-wal`), `.git/HEAD`,
//!   `.git/index`, and non-ignored worktree source directories within a bounded
//!   watch budget;
//! - reloads `delta.sqlite` and rebuilds `merged_edges` asynchronously on the
//!   blocking thread pool when the delta changes;
//! - tracks candidate dirty paths from non-ignored OS file events and reconciles
//!   with `unsynced_paths_within` in the background;
//! - falls back cleanly to stat-gated synchronous refresh and synchronous
//!   freshness checks if watch registration fails (e.g. Linux `inotify`
//!   exhaustion) or a watch queue overflows;
//! - tears down OS watches and background tasks when idle for `STORE_IDLE_TTL`
//!   or when `stack_lease.json` is retired.

use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, RecvTimeoutError, TrySendError};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use devmap_extract::{
    git_metadata, ignore_verdict_with, is_cache_directory, is_ignore_rule_file,
    paths::{stack_delta_path, stack_lease_path, store_path, STATE_DIR_NAMES},
    repo_relative_key, PathPolicy, SiblingChurn,
};
use devmap_query::stacked::StackedStore;
use notify::{Config, Event, RecommendedWatcher, RecursiveMode, Watcher};
use tracing::{debug, warn};

use crate::repo_scope::{
    canonicalize_path, Clock, MCP_READER_MEMORY, STORE_CACHE_CAP, STORE_IDLE_TTL,
};

/// Maximum OS directory watches registered by a single lane.
pub const MAX_WATCHES_PER_LANE: usize = 256;

/// Maximum OS directory watches across all active lanes in one `devmap mcp` process.
pub const MAX_TOTAL_WATCHES: usize = 1_024;

/// Bounded event queue between the OS notify callback and the lane event thread.
const WATCH_QUEUE_CAPACITY: usize = 1_024;

/// Coalesce window for background delta refreshes and git reconciliations.
const BG_DEBOUNCE: Duration = Duration::from_millis(25);

/// Backoff before retrying a background delta reload that hit a writer lock.
const BG_DELTA_BUSY_RETRY: Duration = Duration::from_millis(40);

/// Maximum wait for `DeltaStore` lock during a background refresh.
const BG_DELTA_READ_WAIT: Duration = Duration::from_millis(200);

/// Maximum wait for `DeltaStore` lock during a foreground stat-gated refresh.
const FG_DELTA_READ_WAIT: Duration = Duration::from_secs(5);

/// Maximum wait for background `git status` + `git diff` reconciliation.
const BG_GIT_DEADLINE: Duration = Duration::from_secs(5);

/// Cap on itemized candidate dirty paths before collapsing to a full git reconcile.
const MAX_CANDIDATE_DIRTY: usize = 256;

/// How often the lane watcher thread checks for shutdown when idle.
const WATCH_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Configuration for [`LaneManager`], overridable in tests.
#[derive(Clone)]
pub struct LaneManagerConfig {
    pub max_lanes: usize,
    pub idle_ttl: Duration,
    pub max_watches_per_lane: usize,
    pub max_total_watches: usize,
    pub force_watcher_failure: bool,
    pub clock: Clock,
}

impl Default for LaneManagerConfig {
    fn default() -> Self {
        Self {
            max_lanes: STORE_CACHE_CAP,
            idle_ttl: STORE_IDLE_TTL,
            max_watches_per_lane: MAX_WATCHES_PER_LANE,
            max_total_watches: MAX_TOTAL_WATCHES,
            force_watcher_failure: false,
            clock: Arc::new(Instant::now),
        }
    }
}

/// Observable counters for diagnostics and integration tests.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LaneManagerStatsSnapshot {
    pub snapshot_hits: u64,
    pub cold_opens: u64,
    pub sync_delta_reloads: u64,
    pub bg_delta_reloads: u64,
    pub sync_freshness_checks: u64,
    pub bg_freshness_reconciles: u64,
    pub watcher_overflows: u64,
    pub watcher_fallbacks: u64,
    pub active_lanes: usize,
    pub active_watches: usize,
}

#[derive(Default)]
struct LaneManagerStats {
    snapshot_hits: AtomicU64,
    cold_opens: AtomicU64,
    sync_delta_reloads: AtomicU64,
    bg_delta_reloads: AtomicU64,
    sync_freshness_checks: AtomicU64,
    bg_freshness_reconciles: AtomicU64,
    watcher_overflows: AtomicU64,
    watcher_fallbacks: AtomicU64,
}

/// Metadata stamp of a single file on disk.
///
/// Includes `mtime` and `ctime` with full nanosecond precision on Unix so
/// in-place overwrites of the same length and inode (such as page corruption
/// or SQLite checkpoint writes) are always detected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    len: u64,
    #[cfg(unix)]
    mtime_sec: i64,
    #[cfg(unix)]
    mtime_nsec: i64,
    #[cfg(unix)]
    ctime_sec: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
    #[cfg(not(unix))]
    id: Option<devmap_extract::safe_fs::FileIdentity>,
    #[cfg(not(unix))]
    modified: Option<std::time::SystemTime>,
}

impl FileStamp {
    fn probe(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_file() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                dev: meta.dev(),
                ino: meta.ino(),
                len: meta.len(),
                mtime_sec: meta.mtime(),
                mtime_nsec: meta.mtime_nsec(),
                ctime_sec: meta.ctime(),
                ctime_nsec: meta.ctime_nsec(),
            })
        }
        #[cfg(not(unix))]
        {
            Some(Self {
                id: devmap_extract::safe_fs::FileIdentity::of_path(path).ok(),
                len: meta.len(),
                modified: meta.modified().ok(),
            })
        }
    }
}

/// On-disk state of a lane's control files (`stack_lease.json`, `delta.sqlite`,
/// `delta.sqlite-wal`, and whether a standalone `devmap.sqlite` exists).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaneDiskStamp {
    lease: Option<FileStamp>,
    delta: Option<FileStamp>,
    delta_wal: Option<FileStamp>,
    standalone_store_present: bool,
}

impl LaneDiskStamp {
    pub fn probe(worktree_root: &Path) -> Self {
        let lease_path = stack_lease_path(worktree_root);
        let delta_path = stack_delta_path(worktree_root);
        let mut wal_os = delta_path.as_os_str().to_owned();
        wal_os.push("-wal");
        let wal_path = PathBuf::from(wal_os);
        let standalone_store_present = store_path(worktree_root).is_file();
        Self {
            lease: FileStamp::probe(&lease_path),
            delta: FileStamp::probe(&delta_path),
            delta_wal: FileStamp::probe(&wal_path),
            standalone_store_present,
        }
    }

    fn lease_matches(&self, other: &Self) -> bool {
        self.lease == other.lease && self.standalone_store_present == other.standalone_store_present
    }

    fn delta_matches(&self, other: &Self) -> bool {
        self.delta == other.delta && self.delta_wal == other.delta_wal
    }
}

/// Immutable, atomically swappable snapshot of an active stacked lane.
pub struct LaneSnapshot {
    pub stacked: StackedStore,
    pub stamp: LaneDiskStamp,
    pub delta_revision: u64,
}

/// Result returned to an MCP request reading from a managed lane.
pub struct LaneAccess {
    pub snapshot: Arc<LaneSnapshot>,
    pub unsynced: Result<BTreeSet<String>, String>,
}

/// Health of a lane's OS file watcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatcherHealth {
    /// OS watches are active and no queue overflow is pending reconciliation.
    Healthy,
    /// The OS watcher dropped events or signalled a rescan; requests fall back
    /// to synchronous freshness checks until a background reconciliation finishes.
    Overflowed,
    /// OS watcher registration failed or exceeded the watch budget; this lane
    /// permanently falls back to stat-gated synchronous refresh and freshness checks.
    Degraded(String),
}

struct FreshnessTracker {
    health: WatcherHealth,
    reconciled: Option<Result<BTreeSet<String>, String>>,
    event_epoch: u64,
    candidate_dirty: BTreeSet<String>,
    git_state_dirty: bool,
    delta_dirty: bool,
}

impl FreshnessTracker {
    fn new(initial: Result<BTreeSet<String>, String>, health: WatcherHealth) -> Self {
        let git_state_dirty = !matches!(health, WatcherHealth::Healthy);
        Self {
            health,
            reconciled: Some(initial),
            event_epoch: 0,
            candidate_dirty: BTreeSet::new(),
            git_state_dirty,
            delta_dirty: false,
        }
    }

    fn record_worktree_edit(&mut self, rel_path: String) {
        self.event_epoch = self.event_epoch.saturating_add(1);
        if self.candidate_dirty.len() >= MAX_CANDIDATE_DIRTY {
            self.git_state_dirty = true;
        } else {
            self.candidate_dirty.insert(rel_path);
        }
    }

    fn record_git_change(&mut self) {
        self.event_epoch = self.event_epoch.saturating_add(1);
        self.git_state_dirty = true;
    }

    fn record_delta_change(&mut self) {
        self.event_epoch = self.event_epoch.saturating_add(1);
        self.delta_dirty = true;
    }

    fn record_overflow(&mut self) {
        self.event_epoch = self.event_epoch.saturating_add(1);
        if matches!(self.health, WatcherHealth::Healthy) {
            self.health = WatcherHealth::Overflowed;
        }
        self.git_state_dirty = true;
    }

    fn mark_degraded(&mut self, reason: String) {
        self.event_epoch = self.event_epoch.saturating_add(1);
        self.health = WatcherHealth::Degraded(reason);
        self.git_state_dirty = true;
    }

    fn needs_freshness_reconcile(&self) -> bool {
        !self.candidate_dirty.is_empty()
            || self.git_state_dirty
            || self.reconciled.is_none()
            || matches!(self.health, WatcherHealth::Overflowed)
    }

    fn finish_reconcile(&mut self, start_epoch: u64, result: Result<BTreeSet<String>, String>) {
        let is_ok = result.is_ok();
        self.reconciled = Some(result);
        if self.event_epoch == start_epoch {
            self.candidate_dirty.clear();
            self.git_state_dirty = false;
            if matches!(self.health, WatcherHealth::Overflowed) && is_ok {
                self.health = WatcherHealth::Healthy;
            }
        }
    }

    fn cached_verdict(&self, stacked: &StackedStore) -> Option<Result<BTreeSet<String>, String>> {
        if !matches!(self.health, WatcherHealth::Healthy) || self.git_state_dirty {
            return None;
        }
        let base = self.reconciled.as_ref()?;
        match base {
            Err(err) => Some(Err(err.clone())),
            Ok(reconciled_set) => {
                if self.candidate_dirty.is_empty() {
                    return Some(Ok(reconciled_set.clone()));
                }
                let mut combined = reconciled_set.clone();
                for path in &self.candidate_dirty {
                    if !stacked.delta_covers_path(path) {
                        combined.insert(path.clone());
                    }
                }
                Some(Ok(combined))
            }
        }
    }
}

struct WatcherRuntime {
    shutdown: Arc<AtomicBool>,
    watcher_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    bg_task: Mutex<Option<tokio::task::AbortHandle>>,
    watch_count: Arc<AtomicUsize>,
    total_watches: Arc<AtomicUsize>,
}

impl Drop for WatcherRuntime {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(handle) = crate::lock_recover(&self.bg_task).take() {
            handle.abort();
        }
        if let Some(thread) = crate::lock_recover(&self.watcher_thread).take() {
            // Avoid deadlocking if Drop runs on the watcher thread itself.
            if thread.thread().id() != std::thread::current().id() {
                let _ = thread.join();
            }
        }
        let held = self.watch_count.swap(0, Ordering::AcqRel);
        if held > 0 {
            self.total_watches.fetch_sub(held, Ordering::AcqRel);
        }
    }
}

/// One active leased worktree managed in the background.
pub struct ManagedLane {
    worktree_root: PathBuf,
    snapshot: RwLock<Arc<LaneSnapshot>>,
    freshness: Mutex<FreshnessTracker>,
    last_used: Mutex<Instant>,
    refresh_lock: Mutex<()>,
    wake: Arc<tokio::sync::Notify>,
    retired: AtomicBool,
    runtime: Mutex<Option<WatcherRuntime>>,
}

impl ManagedLane {
    pub fn current_snapshot(&self) -> Arc<LaneSnapshot> {
        self.snapshot
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn watcher_health(&self) -> WatcherHealth {
        crate::lock_recover(&self.freshness).health.clone()
    }

    pub fn delta_revision(&self) -> u64 {
        self.current_snapshot().delta_revision
    }

    fn touch(&self, now: Instant) {
        *crate::lock_recover(&self.last_used) = now;
    }

    fn last_used(&self) -> Instant {
        *crate::lock_recover(&self.last_used)
    }

    fn swap_snapshot(&self, next: Arc<LaneSnapshot>) {
        *self
            .snapshot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = next;
    }

    fn cached_freshness(&self, stacked: &StackedStore) -> Option<Result<BTreeSet<String>, String>> {
        crate::lock_recover(&self.freshness).cached_verdict(stacked)
    }

    /// Simulate a watcher queue overflow (for tests verifying fallback behavior).
    fn simulate_overflow(&self, stats: &LaneManagerStats) {
        crate::lock_recover(&self.freshness).record_overflow();
        stats.watcher_overflows.fetch_add(1, Ordering::Relaxed);
        self.wake.notify_one();
    }

    /// Shutdown watcher and background task immediately.
    fn stop_runtime(&self) {
        self.retired.store(true, Ordering::Release);
        let runtime = crate::lock_recover(&self.runtime).take();
        drop(runtime);
    }
}

impl Drop for ManagedLane {
    fn drop(&mut self) {
        self.stop_runtime();
    }
}

struct LaneEntry {
    root: PathBuf,
    lane: Arc<ManagedLane>,
}

/// Manages warm [`LaneSnapshot`]s and background watchers for active leased worktrees.
pub struct LaneManager {
    config: LaneManagerConfig,
    entries: Mutex<Vec<LaneEntry>>,
    total_watches: Arc<AtomicUsize>,
    stats: Arc<LaneManagerStats>,
}

impl Default for LaneManager {
    fn default() -> Self {
        Self::new()
    }
}

impl LaneManager {
    pub fn new() -> Self {
        Self::with_config(LaneManagerConfig::default())
    }

    pub fn with_config(config: LaneManagerConfig) -> Self {
        Self {
            config,
            entries: Mutex::new(Vec::new()),
            total_watches: Arc::new(AtomicUsize::new(0)),
            stats: Arc::new(LaneManagerStats::default()),
        }
    }

    /// Snapshot of diagnostic/test counters.
    pub fn stats(&self) -> LaneManagerStatsSnapshot {
        let active_lanes = crate::lock_recover(&self.entries).len();
        LaneManagerStatsSnapshot {
            snapshot_hits: self.stats.snapshot_hits.load(Ordering::Relaxed),
            cold_opens: self.stats.cold_opens.load(Ordering::Relaxed),
            sync_delta_reloads: self.stats.sync_delta_reloads.load(Ordering::Relaxed),
            bg_delta_reloads: self.stats.bg_delta_reloads.load(Ordering::Relaxed),
            sync_freshness_checks: self.stats.sync_freshness_checks.load(Ordering::Relaxed),
            bg_freshness_reconciles: self.stats.bg_freshness_reconciles.load(Ordering::Relaxed),
            watcher_overflows: self.stats.watcher_overflows.load(Ordering::Relaxed),
            watcher_fallbacks: self.stats.watcher_fallbacks.load(Ordering::Relaxed),
            active_lanes,
            active_watches: self.total_watches.load(Ordering::Relaxed),
        }
    }

    /// Look up an active managed lane by worktree root without opening it.
    pub fn get_lane(&self, worktree_root: &Path) -> Option<Arc<ManagedLane>> {
        let wt_canon = canonicalize_path(worktree_root);
        let entries = crate::lock_recover(&self.entries);
        entries
            .iter()
            .find(|e| e.root == wt_canon)
            .map(|e| Arc::clone(&e.lane))
    }

    /// Simulate a watcher queue overflow on an active lane (for tests).
    pub fn simulate_overflow_for(&self, worktree_root: &Path) -> bool {
        let Some(lane) = self.get_lane(worktree_root) else {
            return false;
        };
        lane.simulate_overflow(&self.stats);
        true
    }

    /// Evict a specific worktree lane, returning it to be dropped outside locks.
    #[must_use = "drop the evicted lane after releasing locks"]
    pub fn evict(&self, worktree_root: &Path) -> Option<Arc<ManagedLane>> {
        let wt_canon = canonicalize_path(worktree_root);
        let mut entries = crate::lock_recover(&self.entries);
        let pos = entries.iter().position(|e| e.root == wt_canon)?;
        Some(entries.remove(pos).lane)
    }

    /// Evict every lane idle for at least `idle_ttl`. Returned handles must be
    /// dropped outside the lock so watcher teardown never blocks other calls.
    #[must_use = "drop evicted lanes after releasing locks"]
    pub fn evict_idle(&self) -> Vec<Arc<ManagedLane>> {
        let now = (self.config.clock)();
        let ttl = self.config.idle_ttl;
        let mut entries = crate::lock_recover(&self.entries);
        let mut evicted = Vec::new();
        let mut kept = Vec::with_capacity(entries.len());
        for entry in entries.drain(..) {
            if entry.lane.retired.load(Ordering::Acquire)
                || now.saturating_duration_since(entry.lane.last_used()) >= ttl
            {
                evicted.push(entry.lane);
            } else {
                kept.push(entry);
            }
        }
        *entries = kept;
        evicted
    }

    /// Acquire a warm [`LaneSnapshot`] and freshness verdict for `worktree_root`,
    /// or `Ok(None)` if `worktree_root` does not hold a stack lease.
    ///
    /// When `force_reconcile` is `true` (e.g. `devmap_status`), performs a
    /// synchronous reconciliation barrier so the output is authoritative.
    pub fn acquire_snapshot(
        self: &Arc<Self>,
        worktree_root: &Path,
        force_reconcile: bool,
        cancel: &devmap_query::Cancel,
    ) -> anyhow::Result<Option<LaneAccess>> {
        let wt_canon = canonicalize_path(worktree_root);
        let current_stamp = LaneDiskStamp::probe(&wt_canon);

        // No lease on disk: evict any retired lane, preserve legacy-pointer refusal.
        if current_stamp.lease.is_none() {
            let evicted = self.evict(&wt_canon);
            drop(evicted);
            devmap_query::stacked::refuse_legacy_base_store_ref(&wt_canon)?;
            return Ok(None);
        }

        // Standalone store beside a lease (interrupted materialize): evict and
        // delegate to StackedStore::open_if_leased for the authoritative refusal.
        if current_stamp.standalone_store_present {
            let evicted = self.evict(&wt_canon);
            drop(evicted);
            let _ = StackedStore::open_if_leased(&wt_canon)?;
            return Ok(None);
        }

        let now = (self.config.clock)();
        let idle = self.evict_idle();
        drop(idle);

        let existing = {
            let mut entries = crate::lock_recover(&self.entries);
            if let Some(pos) = entries.iter().position(|e| e.root == wt_canon) {
                let entry = entries.remove(pos);
                entry.lane.touch(now);
                let lane = Arc::clone(&entry.lane);
                entries.push(entry);
                Some(lane)
            } else {
                None
            }
        };

        if let Some(lane) = existing {
            return self
                .serve_existing_lane(&wt_canon, &lane, current_stamp, force_reconcile, cancel)
                .map(Some);
        }

        self.open_and_register_lane(&wt_canon, current_stamp, now, cancel)
            .map(Some)
    }

    fn serve_existing_lane(
        self: &Arc<Self>,
        wt_canon: &Path,
        lane: &Arc<ManagedLane>,
        current_stamp: LaneDiskStamp,
        force_reconcile: bool,
        cancel: &devmap_query::Cancel,
    ) -> anyhow::Result<LaneAccess> {
        let snapshot = lane.current_snapshot();

        // Fast warm path: disk stamp unchanged, no barrier requested, cached
        // freshness verdict is healthy and current.
        if !force_reconcile && current_stamp == snapshot.stamp {
            if let Some(unsynced) = lane.cached_freshness(&snapshot.stacked) {
                self.stats.snapshot_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(LaneAccess { snapshot, unsynced });
            }
            // Watcher is degraded/overflowed or git state changed before
            // background reconciliation caught up: fall back synchronously.
            let _guard = crate::lock_recover(&lane.refresh_lock);
            let latest = lane.current_snapshot();
            if let Some(unsynced) = lane.cached_freshness(&latest.stacked) {
                self.stats.snapshot_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(LaneAccess {
                    snapshot: latest,
                    unsynced,
                });
            }
            let start_epoch = crate::lock_recover(&lane.freshness).event_epoch;
            let unsynced = latest
                .stacked
                .unsynced_paths()
                .map_err(|err| err.to_string());
            self.stats
                .sync_freshness_checks
                .fetch_add(1, Ordering::Relaxed);
            crate::lock_recover(&lane.freshness).finish_reconcile(start_epoch, unsynced.clone());
            return Ok(LaneAccess {
                snapshot: latest,
                unsynced,
            });
        }

        // Slow path: stamp changed (delta/lease edited before background caught
        // up, or watcher degraded) or synchronous reconciliation barrier requested.
        let _guard = crate::lock_recover(&lane.refresh_lock);
        let latest = lane.current_snapshot();
        let prev_rev = latest.delta_revision;
        let fresh_stamp = LaneDiskStamp::probe(wt_canon);

        let active_snapshot = if !fresh_stamp.lease_matches(&latest.stamp) {
            match open_fresh_stacked(wt_canon, cancel) {
                Ok(Some(stacked)) => {
                    let next = Arc::new(LaneSnapshot {
                        stacked,
                        stamp: fresh_stamp,
                        delta_revision: latest.delta_revision.saturating_add(1),
                    });
                    lane.swap_snapshot(Arc::clone(&next));
                    self.stats
                        .sync_delta_reloads
                        .fetch_add(1, Ordering::Relaxed);
                    next
                }
                Ok(None) => {
                    let evicted = self.evict(wt_canon);
                    drop(evicted);
                    anyhow::bail!(
                        "stack lease in {} was retired during request",
                        wt_canon.display()
                    );
                }
                Err(err) => {
                    let evicted = self.evict(wt_canon);
                    drop(evicted);
                    return Err(err);
                }
            }
        } else if !fresh_stamp.delta_matches(&latest.stamp) {
            match latest
                .stacked
                .reload_delta_with_retained_base(FG_DELTA_READ_WAIT, cancel)
            {
                Ok(stacked) => {
                    let next = Arc::new(LaneSnapshot {
                        stacked,
                        stamp: fresh_stamp,
                        delta_revision: latest.delta_revision.saturating_add(1),
                    });
                    lane.swap_snapshot(Arc::clone(&next));
                    self.stats
                        .sync_delta_reloads
                        .fetch_add(1, Ordering::Relaxed);
                    crate::lock_recover(&lane.freshness).delta_dirty = false;
                    next
                }
                Err(err) => {
                    // Evict so a corrupt delta is never masked and a repaired
                    // delta is picked up immediately on the next call.
                    let evicted = self.evict(wt_canon);
                    drop(evicted);
                    return Err(err);
                }
            }
        } else {
            latest
        };

        let unsynced = if force_reconcile || active_snapshot.delta_revision != prev_rev {
            let start_epoch = crate::lock_recover(&lane.freshness).event_epoch;
            let res = active_snapshot
                .stacked
                .unsynced_paths()
                .map_err(|err| err.to_string());
            self.stats
                .sync_freshness_checks
                .fetch_add(1, Ordering::Relaxed);
            crate::lock_recover(&lane.freshness).finish_reconcile(start_epoch, res.clone());
            res
        } else if let Some(cached) = lane.cached_freshness(&active_snapshot.stacked) {
            cached
        } else {
            let start_epoch = crate::lock_recover(&lane.freshness).event_epoch;
            let res = active_snapshot
                .stacked
                .unsynced_paths()
                .map_err(|err| err.to_string());
            self.stats
                .sync_freshness_checks
                .fetch_add(1, Ordering::Relaxed);
            crate::lock_recover(&lane.freshness).finish_reconcile(start_epoch, res.clone());
            res
        };

        Ok(LaneAccess {
            snapshot: active_snapshot,
            unsynced,
        })
    }

    fn open_and_register_lane(
        self: &Arc<Self>,
        wt_canon: &Path,
        stamp: LaneDiskStamp,
        now: Instant,
        cancel: &devmap_query::Cancel,
    ) -> anyhow::Result<LaneAccess> {
        let Some(stacked) = open_fresh_stacked(wt_canon, cancel)? else {
            anyhow::bail!(
                "stack lease in {} disappeared while opening",
                wt_canon.display()
            );
        };
        let initial_unsynced = stacked.unsynced_paths().map_err(|err| err.to_string());
        self.stats.cold_opens.fetch_add(1, Ordering::Relaxed);
        self.stats
            .sync_freshness_checks
            .fetch_add(1, Ordering::Relaxed);

        let snapshot = Arc::new(LaneSnapshot {
            stacked,
            stamp,
            delta_revision: 1,
        });

        let lane = Arc::new(ManagedLane {
            worktree_root: wt_canon.to_path_buf(),
            snapshot: RwLock::new(Arc::clone(&snapshot)),
            freshness: Mutex::new(FreshnessTracker::new(
                initial_unsynced.clone(),
                WatcherHealth::Healthy,
            )),
            last_used: Mutex::new(now),
            refresh_lock: Mutex::new(()),
            wake: Arc::new(tokio::sync::Notify::new()),
            retired: AtomicBool::new(false),
            runtime: Mutex::new(None),
        });

        // Start background watcher + Tokio coordinator if a Tokio runtime is present.
        self.start_lane_background(&lane);

        // Insert into bounded LRU, evicting the oldest if at capacity.
        let evicted = {
            let mut entries = crate::lock_recover(&self.entries);
            let mut evicted = Vec::new();
            if let Some(pos) = entries.iter().position(|e| e.root == wt_canon) {
                evicted.push(entries.remove(pos).lane);
            }
            while entries.len() >= self.config.max_lanes.max(1) {
                evicted.push(entries.remove(0).lane);
            }
            entries.push(LaneEntry {
                root: wt_canon.to_path_buf(),
                lane: Arc::clone(&lane),
            });
            evicted
        };
        drop(evicted);

        Ok(LaneAccess {
            snapshot,
            unsynced: initial_unsynced,
        })
    }

    fn start_lane_background(self: &Arc<Self>, lane: &Arc<ManagedLane>) {
        let Ok(rt_handle) = tokio::runtime::Handle::try_current() else {
            crate::lock_recover(&lane.freshness)
                .mark_degraded("no Tokio runtime available for background watcher".to_string());
            self.stats.watcher_fallbacks.fetch_add(1, Ordering::Relaxed);
            return;
        };

        if self.config.force_watcher_failure {
            crate::lock_recover(&lane.freshness)
                .mark_degraded("simulated watcher registration failure".to_string());
            self.stats.watcher_fallbacks.fetch_add(1, Ordering::Relaxed);
            return;
        }

        let shutdown = Arc::new(AtomicBool::new(false));
        let overflow_flag = Arc::new(AtomicBool::new(false));
        let watch_count = Arc::new(AtomicUsize::new(0));

        let (tx, rx) = sync_channel::<notify::Result<Event>>(WATCH_QUEUE_CAPACITY);
        let cb_overflow = Arc::clone(&overflow_flag);
        let cb_wake = Arc::clone(&lane.wake);
        let watcher_res = RecommendedWatcher::new(
            move |event| match tx.try_send(event) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    cb_overflow.store(true, Ordering::Release);
                    cb_wake.notify_one();
                }
                Err(TrySendError::Disconnected(_)) => {}
            },
            Config::default(),
        );

        let mut watcher = match watcher_res {
            Ok(w) => w,
            Err(err) => {
                warn!(
                    worktree = %lane.worktree_root.display(),
                    error = %err,
                    "lane watcher creation failed; falling back to stat-gated synchronous refresh"
                );
                crate::lock_recover(&lane.freshness)
                    .mark_degraded(format!("watcher creation failed: {err}"));
                self.stats.watcher_fallbacks.fetch_add(1, Ordering::Relaxed);
                return;
            }
        };

        let policy = PathPolicy::for_root(&lane.worktree_root);
        let codeintel_dir = stack_lease_path(&lane.worktree_root)
            .parent()
            .map(Path::to_path_buf);
        let git_dir = git_metadata(&lane.worktree_root)
            .ok()
            .flatten()
            .map(|meta| meta.git_dir);

        if let Err(reason) = register_lane_watches(
            &mut watcher,
            &lane.worktree_root,
            codeintel_dir.as_deref(),
            git_dir.as_deref(),
            &policy,
            &watch_count,
            &self.total_watches,
            self.config.max_watches_per_lane,
            self.config.max_total_watches,
        ) {
            warn!(
                worktree = %lane.worktree_root.display(),
                reason = %reason,
                "lane watch registration degraded; falling back to stat-gated synchronous refresh"
            );
            drop(watcher);
            let held = watch_count.swap(0, Ordering::AcqRel);
            if held > 0 {
                self.total_watches.fetch_sub(held, Ordering::AcqRel);
            }
            crate::lock_recover(&lane.freshness).mark_degraded(reason);
            self.stats.watcher_fallbacks.fetch_add(1, Ordering::Relaxed);
            return;
        }

        // Spawn the Tokio async coordinator that debounces and runs refreshes on spawn_blocking.
        let manager_weak = Arc::downgrade(self);
        let bg_lane = Arc::downgrade(lane);
        let bg_shutdown = Arc::clone(&shutdown);
        let bg_stats = Arc::clone(&self.stats);
        let bg_join = rt_handle.spawn(async move {
            run_background_coordinator(manager_weak, bg_lane, bg_shutdown, bg_stats).await;
        });
        let bg_abort = bg_join.abort_handle();

        // Spawn lightweight OS thread to drain notify events, filter .gitignore / PathPolicy,
        // and signal the async coordinator. Owns `watcher` so dropping the thread releases FDs.
        let thread_lane = Arc::downgrade(lane);
        let thread_shutdown = Arc::clone(&shutdown);
        let thread_overflow = Arc::clone(&overflow_flag);
        let thread_stats = Arc::clone(&self.stats);
        let thread_watch_count = Arc::clone(&watch_count);
        let thread_total_watches = Arc::clone(&self.total_watches);
        let max_per_lane = self.config.max_watches_per_lane;
        let max_total = self.config.max_total_watches;
        let wt_root = lane.worktree_root.clone();

        let thread = std::thread::Builder::new()
            .name("devmap-lane-watch".into())
            .spawn(move || {
                run_watcher_event_loop(
                    watcher,
                    rx,
                    wt_root,
                    codeintel_dir,
                    git_dir,
                    thread_lane,
                    thread_shutdown,
                    thread_overflow,
                    thread_stats,
                    thread_watch_count,
                    thread_total_watches,
                    max_per_lane,
                    max_total,
                );
            });

        match thread {
            Ok(handle) => {
                *crate::lock_recover(&lane.runtime) = Some(WatcherRuntime {
                    shutdown,
                    watcher_thread: Mutex::new(Some(handle)),
                    bg_task: Mutex::new(Some(bg_abort)),
                    watch_count,
                    total_watches: Arc::clone(&self.total_watches),
                });
            }
            Err(err) => {
                bg_abort.abort();
                let held = watch_count.swap(0, Ordering::AcqRel);
                if held > 0 {
                    self.total_watches.fetch_sub(held, Ordering::AcqRel);
                }
                crate::lock_recover(&lane.freshness)
                    .mark_degraded(format!("could not spawn lane watcher thread: {err}"));
                self.stats.watcher_fallbacks.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

fn open_fresh_stacked(
    wt_canon: &Path,
    cancel: &devmap_query::Cancel,
) -> anyhow::Result<Option<StackedStore>> {
    let Some(stacked) = StackedStore::open_if_leased(wt_canon)? else {
        return Ok(None);
    };
    stacked
        .base_store()
        .apply_reader_memory(MCP_READER_MEMORY)?;
    stacked.warm_merged_edges(cancel)?;
    Ok(Some(stacked))
}

fn try_reserve_watch(
    lane_count: &AtomicUsize,
    total_count: &AtomicUsize,
    max_per_lane: usize,
    max_total: usize,
) -> Result<(), String> {
    let cur_lane = lane_count.load(Ordering::Acquire);
    if cur_lane >= max_per_lane {
        return Err(format!(
            "per-lane watch budget exhausted ({cur_lane}/{max_per_lane})"
        ));
    }
    loop {
        let cur_total = total_count.load(Ordering::Acquire);
        if cur_total >= max_total {
            return Err(format!(
                "global watch budget exhausted ({cur_total}/{max_total})"
            ));
        }
        if total_count
            .compare_exchange(
                cur_total,
                cur_total + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            lane_count.fetch_add(1, Ordering::AcqRel);
            return Ok(());
        }
    }
}

fn release_one_watch(lane_count: &AtomicUsize, total_count: &AtomicUsize) {
    lane_count.fetch_sub(1, Ordering::AcqRel);
    total_count.fetch_sub(1, Ordering::AcqRel);
}

#[allow(clippy::too_many_arguments)]
fn watch_non_recursive(
    watcher: &mut RecommendedWatcher,
    dir: &Path,
    lane_count: &AtomicUsize,
    total_count: &AtomicUsize,
    max_per_lane: usize,
    max_total: usize,
) -> Result<(), String> {
    try_reserve_watch(lane_count, total_count, max_per_lane, max_total)?;
    if let Err(err) = watcher.watch(dir, RecursiveMode::NonRecursive) {
        release_one_watch(lane_count, total_count);
        return Err(format!("watch {} failed: {err}", dir.display()));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn register_lane_watches(
    watcher: &mut RecommendedWatcher,
    worktree_root: &Path,
    codeintel_dir: Option<&Path>,
    git_dir: Option<&Path>,
    policy: &PathPolicy,
    lane_count: &AtomicUsize,
    total_count: &AtomicUsize,
    max_per_lane: usize,
    max_total: usize,
) -> Result<(), String> {
    // 1. Watch `.devmap/codeintel` for `stack_lease.json`, `delta.sqlite`, `-wal`, `devmap.sqlite`.
    if let Some(dir) = codeintel_dir {
        if dir.is_dir() {
            watch_non_recursive(
                watcher,
                dir,
                lane_count,
                total_count,
                max_per_lane,
                max_total,
            )?;
        }
    }

    // 2. Watch `.git` worktree dir for `HEAD` and `index`, plus `logs/` if present.
    if let Some(gdir) = git_dir {
        if gdir.is_dir() {
            watch_non_recursive(
                watcher,
                gdir,
                lane_count,
                total_count,
                max_per_lane,
                max_total,
            )?;
            let logs_dir = gdir.join("logs");
            if logs_dir.is_dir() {
                let _ = watch_non_recursive(
                    watcher,
                    &logs_dir,
                    lane_count,
                    total_count,
                    max_per_lane,
                    max_total,
                );
            }
        }
    }

    // 3. Walk non-ignored worktree source directories and register bounded NonRecursive watches.
    let mut queue = VecDeque::new();
    queue.push_back(worktree_root.to_path_buf());
    while let Some(dir) = queue.pop_front() {
        watch_non_recursive(
            watcher,
            &dir,
            lane_count,
            total_count,
            max_per_lane,
            max_total,
        )?;
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() || !ft.is_dir() {
                continue;
            }
            if should_skip_dir(worktree_root, &path, policy) {
                continue;
            }
            queue.push_back(path);
        }
    }
    Ok(())
}

fn rel_key_for_path(worktree_root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(worktree_root).ok()?;
    let rel_str = rel.to_str()?;
    repo_relative_key(rel_str).ok()
}

fn should_skip_dir(worktree_root: &Path, dir: &Path, policy: &PathPolicy) -> bool {
    let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
        return true;
    };
    if name == ".git" || STATE_DIR_NAMES.contains(&name) || is_cache_directory(dir).unwrap_or(false)
    {
        return true;
    }
    if let Some(rel) = rel_key_for_path(worktree_root, dir) {
        if policy.is_excluded(&rel) {
            return true;
        }
    }
    matches!(
        ignore_verdict_with(worktree_root, dir, true, SiblingChurn::Tolerated),
        Ok(verdict) if verdict.ignored() == Some(true)
    )
}

#[allow(clippy::too_many_arguments)]
fn run_watcher_event_loop(
    mut watcher: RecommendedWatcher,
    rx: std::sync::mpsc::Receiver<notify::Result<Event>>,
    worktree_root: PathBuf,
    codeintel_dir: Option<PathBuf>,
    git_dir: Option<PathBuf>,
    lane_weak: Weak<ManagedLane>,
    shutdown: Arc<AtomicBool>,
    overflow_flag: Arc<AtomicBool>,
    stats: Arc<LaneManagerStats>,
    lane_watch_count: Arc<AtomicUsize>,
    total_watches: Arc<AtomicUsize>,
    max_per_lane: usize,
    max_total: usize,
) {
    let mut policy = PathPolicy::for_root(&worktree_root);
    let lease_path = stack_lease_path(&worktree_root);
    let standalone_db = store_path(&worktree_root);

    while !shutdown.load(Ordering::Acquire) {
        if overflow_flag.swap(false, Ordering::AcqRel) {
            let Some(lane) = lane_weak.upgrade() else {
                return;
            };
            crate::lock_recover(&lane.freshness).record_overflow();
            stats.watcher_overflows.fetch_add(1, Ordering::Relaxed);
            lane.wake.notify_one();
        }

        let event = match rx.recv_timeout(WATCH_POLL_INTERVAL) {
            Ok(ev) => ev,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };

        let Some(lane) = lane_weak.upgrade() else {
            return;
        };

        let event = match event {
            Ok(ev) => ev,
            Err(err) => {
                debug!(
                    worktree = %worktree_root.display(),
                    error = %err,
                    "notify watcher error on lane; marking overflow"
                );
                crate::lock_recover(&lane.freshness).record_overflow();
                stats.watcher_overflows.fetch_add(1, Ordering::Relaxed);
                lane.wake.notify_one();
                continue;
            }
        };

        if event.need_rescan() {
            crate::lock_recover(&lane.freshness).record_overflow();
            stats.watcher_overflows.fetch_add(1, Ordering::Relaxed);
            lane.wake.notify_one();
            continue;
        }

        let mut should_wake = false;
        for path in &event.paths {
            // 1. Control files under `.devmap/codeintel/`
            if codeintel_dir
                .as_deref()
                .is_some_and(|dir| path.starts_with(dir))
            {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if name == "stack_lease.json" || name == "devmap.sqlite" {
                    if !lease_path.is_file() || standalone_db.is_file() {
                        lane.retired.store(true, Ordering::Release);
                    } else {
                        crate::lock_recover(&lane.freshness).record_delta_change();
                    }
                    should_wake = true;
                } else if name == "delta.sqlite"
                    || name == "delta.sqlite-wal"
                    || name == "delta.sqlite-journal"
                {
                    crate::lock_recover(&lane.freshness).record_delta_change();
                    should_wake = true;
                }
                continue;
            }

            // 2. Git metadata files (`HEAD`, `index`, `logs/HEAD`)
            if git_dir.as_deref().is_some_and(|dir| path.starts_with(dir)) {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if name == "HEAD" || name == "index" || name == "packed-refs" {
                    policy = PathPolicy::for_root(&worktree_root);
                    crate::lock_recover(&lane.freshness).record_git_change();
                    should_wake = true;
                }
                continue;
            }

            // 3. Worktree source files
            if !path.starts_with(&worktree_root) {
                continue;
            }
            let Some(rel) = rel_key_for_path(&worktree_root, path) else {
                continue;
            };
            if is_internal_state_rel(&rel) {
                continue;
            }
            if is_ignore_rule_file(path) {
                policy = PathPolicy::for_root(&worktree_root);
                crate::lock_recover(&lane.freshness).record_git_change();
                should_wake = true;
                continue;
            }

            // Watch newly created non-ignored subdirectories so edits inside them are observed.
            if let Ok(meta) = std::fs::symlink_metadata(path) {
                if meta.is_dir() && !meta.file_type().is_symlink() {
                    if !should_skip_dir(&worktree_root, path, &policy) {
                        if let Err(reason) = watch_non_recursive(
                            &mut watcher,
                            path,
                            &lane_watch_count,
                            &total_watches,
                            max_per_lane,
                            max_total,
                        ) {
                            crate::lock_recover(&lane.freshness).mark_degraded(reason);
                            stats.watcher_fallbacks.fetch_add(1, Ordering::Relaxed);
                            should_wake = true;
                        }
                    }
                    continue;
                }
            }

            if !policy.evaluate(&rel).is_indexable() {
                continue;
            }
            let ignored = matches!(
                ignore_verdict_with(&worktree_root, path, false, SiblingChurn::Tolerated),
                Ok(verdict) if verdict.ignored() == Some(true)
            );
            if ignored {
                continue;
            }

            crate::lock_recover(&lane.freshness).record_worktree_edit(rel);
            should_wake = true;
        }

        if should_wake {
            lane.wake.notify_one();
        }
    }
    drop(watcher);
}

fn is_internal_state_rel(rel: &str) -> bool {
    let first = rel.split('/').next().unwrap_or("");
    first == ".git" || STATE_DIR_NAMES.contains(&first)
}

async fn run_background_coordinator(
    manager_weak: Weak<LaneManager>,
    lane_weak: Weak<ManagedLane>,
    shutdown: Arc<AtomicBool>,
    stats: Arc<LaneManagerStats>,
) {
    loop {
        let Some(lane) = lane_weak.upgrade() else {
            return;
        };
        let wake = Arc::clone(&lane.wake);
        drop(lane);

        wake.notified().await;
        if shutdown.load(Ordering::Acquire) {
            return;
        }
        tokio::time::sleep(BG_DEBOUNCE).await;
        if shutdown.load(Ordering::Acquire) {
            return;
        }

        let Some(lane) = lane_weak.upgrade() else {
            return;
        };
        let Some(manager) = manager_weak.upgrade() else {
            return;
        };

        // Check for lease retirement first (non-blocking check via spawn_blocking).
        let wt_root = lane.worktree_root.clone();
        let lane_for_blocking = Arc::clone(&lane);
        let stats_for_blocking = Arc::clone(&stats);
        let outcome = tokio::task::spawn_blocking(move || {
            run_background_refresh_step(&lane_for_blocking, &stats_for_blocking)
        })
        .await;

        match outcome {
            Ok(BgRefreshOutcome::Retired) => {
                let evicted = manager.evict(&wt_root);
                let _ = tokio::task::spawn_blocking(move || {
                    drop(evicted);
                    drop(lane);
                })
                .await;
                return;
            }
            Ok(BgRefreshOutcome::RetryLater) => {
                tokio::time::sleep(BG_DELTA_BUSY_RETRY).await;
                lane.wake.notify_one();
            }
            Ok(BgRefreshOutcome::NeedsAnotherPass) => {
                lane.wake.notify_one();
            }
            Ok(BgRefreshOutcome::Idle) | Err(_) => {}
        }
    }
}

enum BgRefreshOutcome {
    Idle,
    NeedsAnotherPass,
    RetryLater,
    Retired,
}

fn run_background_refresh_step(lane: &ManagedLane, stats: &LaneManagerStats) -> BgRefreshOutcome {
    if lane.retired.load(Ordering::Acquire) {
        return BgRefreshOutcome::Retired;
    }

    let _guard = crate::lock_recover(&lane.refresh_lock);
    let current_stamp = LaneDiskStamp::probe(&lane.worktree_root);
    if current_stamp.lease.is_none() || current_stamp.standalone_store_present {
        lane.retired.store(true, Ordering::Release);
        return BgRefreshOutcome::Retired;
    }

    let latest = lane.current_snapshot();
    let (delta_dirty, needs_reconcile, start_epoch) = {
        let tracker = crate::lock_recover(&lane.freshness);
        (
            tracker.delta_dirty,
            tracker.needs_freshness_reconcile(),
            tracker.event_epoch,
        )
    };

    let cancel = devmap_query::Cancel::new();

    // 1. Lease changed -> full reopen.
    if !current_stamp.lease_matches(&latest.stamp) {
        match open_fresh_stacked(&lane.worktree_root, &cancel) {
            Ok(Some(stacked)) => {
                let unsynced = stacked
                    .unsynced_paths_within(BG_GIT_DEADLINE)
                    .map_err(|err| err.to_string());
                let next = Arc::new(LaneSnapshot {
                    stacked,
                    stamp: current_stamp,
                    delta_revision: latest.delta_revision.saturating_add(1),
                });
                lane.swap_snapshot(next);
                stats.bg_delta_reloads.fetch_add(1, Ordering::Relaxed);
                stats
                    .bg_freshness_reconciles
                    .fetch_add(1, Ordering::Relaxed);
                let mut tracker = crate::lock_recover(&lane.freshness);
                tracker.delta_dirty = false;
                tracker.finish_reconcile(start_epoch, unsynced);
                return if tracker.event_epoch != start_epoch {
                    BgRefreshOutcome::NeedsAnotherPass
                } else {
                    BgRefreshOutcome::Idle
                };
            }
            Ok(None) => {
                lane.retired.store(true, Ordering::Release);
                return BgRefreshOutcome::Retired;
            }
            Err(err) => {
                debug!(
                    worktree = %lane.worktree_root.display(),
                    error = %err,
                    "background lease reopen failed; foreground call will surface error"
                );
                return BgRefreshOutcome::Idle;
            }
        }
    }

    // 2. Delta changed -> reload delta overlay and rebuild merged_edges on retained base.
    if !current_stamp.delta_matches(&latest.stamp) || delta_dirty {
        match latest
            .stacked
            .reload_delta_with_retained_base(BG_DELTA_READ_WAIT, &cancel)
        {
            Ok(stacked) => {
                let unsynced = stacked
                    .unsynced_paths_within(BG_GIT_DEADLINE)
                    .map_err(|err| err.to_string());
                let next = Arc::new(LaneSnapshot {
                    stacked,
                    stamp: current_stamp,
                    delta_revision: latest.delta_revision.saturating_add(1),
                });
                lane.swap_snapshot(next);
                stats.bg_delta_reloads.fetch_add(1, Ordering::Relaxed);
                stats
                    .bg_freshness_reconciles
                    .fetch_add(1, Ordering::Relaxed);
                let mut tracker = crate::lock_recover(&lane.freshness);
                tracker.delta_dirty = false;
                tracker.finish_reconcile(start_epoch, unsynced);
                return if tracker.event_epoch != start_epoch {
                    BgRefreshOutcome::NeedsAnotherPass
                } else {
                    BgRefreshOutcome::Idle
                };
            }
            Err(err) if err.downcast_ref::<devmap_store::DeltaBusy>().is_some() => {
                return BgRefreshOutcome::RetryLater;
            }
            Err(err) => {
                debug!(
                    worktree = %lane.worktree_root.display(),
                    error = %err,
                    "background delta reload failed; leaving stamp mismatched so foreground surfaces error"
                );
                return BgRefreshOutcome::Idle;
            }
        }
    }

    // 3. Only freshness changed -> reconcile unsynced paths in background.
    if needs_reconcile {
        let unsynced = latest
            .stacked
            .unsynced_paths_within(BG_GIT_DEADLINE)
            .map_err(|err| err.to_string());
        stats
            .bg_freshness_reconciles
            .fetch_add(1, Ordering::Relaxed);
        let mut tracker = crate::lock_recover(&lane.freshness);
        tracker.finish_reconcile(start_epoch, unsynced);
        return if tracker.event_epoch != start_epoch {
            BgRefreshOutcome::NeedsAnotherPass
        } else {
            BgRefreshOutcome::Idle
        };
    }

    BgRefreshOutcome::Idle
}
