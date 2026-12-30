//! Per-call repository identity for the shared MCP process.
//!
//! Cursor holds one `devmap mcp` for every workspace tab. The store this process
//! opened at handshake is not "the" repository — each `tools/call` names one,
//! or is refused when more than one MCP root could answer. Opened stores are
//! cached by canonical path so `gitpulse` and `GitPulse` on APFS are one
//! entry, and they are opened read-only so a shared reader never migrates a
//! file the user did not ask to upgrade.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use devmap_store::Store;
use serde_json::Value;

use crate::root_resolve::validate_repo_path;

/// How many distinct stores one MCP process will hold open.
pub const STORE_CACHE_CAP: usize = 8;

/// Maximum number of concurrent read-only `Store` handles pooled per database
/// path in `StoreLru`.
///
/// Four handles let pipelined read queries (e.g. `devmap_search`) execute in
/// parallel alongside a slow `devmap_ask` while sharing one per-entry
/// [`devmap_store::SharedGenerationCaches`] container and keeping the total
/// SQLite page cache budget bounded (`POOLED_READER_MEMORY` × 4 = 16 MiB).
pub const STORE_POOL_CAP: usize = 4;

/// Page cache and file mapping of the connections this server keeps open.
///
/// 16 MiB against the 64 MiB every other read-only connection uses, and no
/// mmap. Measured (`examples/mcp_reader_memory_bench.rs`, 384 MB store, n=10
/// fresh processes per arm, interleaved): physical footprint 218 MiB median
/// at 64 MiB, 154 MiB at 16 MiB, spread within an arm 10 MiB or less. The
/// cold-call latency cost of the smaller cache was not separable from noise
/// at the load of that run (107-130); mmap added about 2 MiB of gain, inside
/// the spread, and a truncated mapped file is SIGBUS, so it is not used.
pub const MCP_READER_MEMORY: devmap_store::ReaderMemory = devmap_store::ReaderMemory {
    cache_kib: 16_384,
    mmap_bytes: 0,
    tolerate_full_text_damage: false,
};

/// Smaller per-handle page cache for pooled read-only `Store` handles in
/// `devmap-serve` (MCP and daemon transports).
///
/// 4 MiB per handle × [`STORE_POOL_CAP`] (4) keeps the total SQLite page cache
/// budget per database path at 16 MiB — matching the previous single-handle
/// [`MCP_READER_MEMORY`] cap while allowing concurrent WAL reads.
pub const POOLED_READER_MEMORY: devmap_store::ReaderMemory = devmap_store::ReaderMemory {
    cache_kib: 4_096,
    mmap_bytes: 0,
    tolerate_full_text_damage: false,
};

/// How long a cached store may go unused before it is dropped.
///
/// A dropped store releases its SQLite page cache (up to 64 MiB per
/// connection) and its cached edge index, which together are most of what an
/// idle `devmap mcp` holds: 27 idle servers held about 2.1 GB between them
/// (2026-11-09 audit, F6). Ten minutes outlasts a pause inside one working
/// session, so a store in use is not reopened mid-conversation, while a server
/// left behind by a closed tab stops holding the memory. The next call after an
/// eviction reopens the store and rebuilds the edge index on demand (one cold
/// call), the same cost as the first call of a fresh server.
///
/// Only stores this cache opened itself expire: a [`StoreOrigin::CallerOwned`]
/// store may exist nowhere else (an in-memory one), so dropping it would lose
/// it rather than release it.
pub const STORE_IDLE_TTL: Duration = Duration::from_secs(10 * 60);

/// How often the idle sweeper looks. A store is therefore dropped between
/// [`STORE_IDLE_TTL`] and [`STORE_IDLE_TTL`] plus this long after its last use.
pub const STORE_IDLE_SWEEP: Duration = Duration::from_secs(30);

/// Where the cache reads the time. Injected so idle eviction is testable
/// without sleeping.
pub type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

fn system_clock() -> Clock {
    Arc::new(Instant::now)
}

/// Which repository or workspace root a successful tool call answered from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryRef {
    pub root: PathBuf,
    pub store: Option<PathBuf>,
    pub resolved_from: &'static str,
}

impl RepositoryRef {
    /// The repository a CLI read command answered from, in the shape the MCP
    /// envelope reports it. `store` is the path the command actually opened
    /// (the caller owns that fact; nothing is re-resolved here). `explicit_db`
    /// pins the store and the root is inferred from it, as a pinned MCP server
    /// does; `explicit_root` is `--root`; neither means the working directory.
    pub fn for_cli_read(
        store: &Path,
        root_hint: &Path,
        explicit_root: bool,
        explicit_db: bool,
    ) -> RepositoryRef {
        let store = canonicalize_path(store);
        if explicit_db {
            return RepositoryRef {
                root: infer_root_from_store(&store),
                store: Some(store),
                resolved_from: "db",
            };
        }
        RepositoryRef {
            root: canonicalize_path(root_hint),
            store: Some(store),
            resolved_from: if explicit_root { "root" } else { "cwd" },
        }
    }

    /// Anchor file beside which session telemetry (`sessions/live.jsonl`) is
    /// written: the SQLite store when present, or `<root>/.devmap/workspace.json`
    /// for store-free workspace roots (whose parent is `<root>/.devmap`, yielding
    /// `<root>/.devmap/sessions/live.jsonl`).
    ///
    /// A stacked lane reads a base every lane of the repository shares, so its
    /// telemetry goes beside its own lease, where the CLI and the hooks look for
    /// it, and never into that base's directory.
    pub fn session_log_anchor(&self) -> PathBuf {
        let Some(store) = &self.store else {
            return devmap_extract::paths::workspace_path(&self.root);
        };
        let own_store = devmap_extract::paths::store_path(&self.root);
        if !own_store.is_file() && devmap_extract::paths::stack_lease_path(&self.root).is_file() {
            return own_store;
        }
        store.clone()
    }

    pub fn to_json(&self) -> Value {
        devmap_query::contract::RepositoryAttribution::new(
            self.root.display().to_string(),
            self.store.as_ref().map(|path| path.display().to_string()),
            self.resolved_from,
        )
        .to_json()
    }
}

/// Which file a cached connection was opened on.
///
/// A `Store` holds one long-lived SQLite connection, and on Unix that
/// connection keeps an unlinked file alive: after `rm -rf .devmap && devmap
/// build` — the documented quarantine remedy — a cache keyed by path alone
/// went on answering from the deleted file's last generation, on every slot
/// mode. The path is the same; the file is not.
///
/// Unix compares `(dev, ino)`, which a recreated file cannot share with one
/// this process still holds open (the open handle keeps the inode allocated).
/// Elsewhere the file id from `devmap_extract::safe_fs::FileIdentity` stands in, together with size
/// and mtime: a write to the store also changes those, which costs a reopen
/// and never a stale answer. Size and mtime alone were not enough: a file put
/// in the store's place by `rename` can have the same length and, when it is a
/// copy, the same modification time, and a damaged store replaced that way was
/// still taken for the file the damage was found in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreFileIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    /// `None` when the id could not be read; the size and time then decide, as
    /// they did before the id was read at all.
    #[cfg(not(unix))]
    id: Option<devmap_extract::safe_fs::FileIdentity>,
    #[cfg(not(unix))]
    len: u64,
    #[cfg(not(unix))]
    modified: Option<std::time::SystemTime>,
}

impl StoreFileIdentity {
    /// The identity of the regular file at `path` now, or `None` when there is
    /// none that can be read.
    pub fn at(path: &Path) -> Option<Self> {
        std::fs::metadata(path)
            .ok()
            .filter(std::fs::Metadata::is_file)
            .map(|metadata| Self::of(&metadata, path))
    }

    /// The identity of the file at `path`, whose metadata is `metadata`.
    pub fn of(metadata: &std::fs::Metadata, path: &Path) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let _ = path;
            Self {
                dev: metadata.dev(),
                ino: metadata.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                id: devmap_extract::safe_fs::FileIdentity::of_path(path).ok(),
                len: metadata.len(),
                modified: metadata.modified().ok(),
            }
        }
    }
}

/// Where a cached store came from, which decides whether a hit is re-checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreOrigin {
    /// Opened by this cache from a file whose identity was taken just before
    /// the open. Every hit re-stats the path against it.
    Opened(StoreFileIdentity),
    /// Handed in already open by a caller that owns it (`StoreSlot::ready`):
    /// an in-memory store, or one whose lifetime the caller manages. There
    /// is no file for this cache to check, so it is served as given.
    CallerOwned,
}

/// What a cache lookup found.
pub enum CacheLookup {
    /// The cached store, still the file at its path.
    Hit(Arc<Store>),
    /// An entry existed but its file is gone or was replaced; it has been
    /// evicted, and the caller must look at the path afresh.
    Evicted,
    /// No entry under this key.
    Miss,
}

/// Return value of [`StoreLru::attach_checked_out`]: `(lease, shared_caches, evicted)`.
pub type AttachedCheckout = (
    Option<(PathBuf, u64)>,
    Option<Arc<devmap_store::SharedGenerationCaches>>,
    Vec<Arc<Store>>,
);

/// Result of attempting to check out a pooled store handle from [`StoreLru`].
pub enum PoolCheckout {
    /// Checked out a healthy handle from the pool (or cloned a caller-owned
    /// handle). Drop `dropped` outside the cache lock.
    Hit {
        store: Arc<Store>,
        /// `Some((key, epoch))` for pooled `Opened` handles that must return on
        /// drop; `None` for `CallerOwned` handles.
        lease: Option<(PathBuf, u64)>,
        /// Any poisoned idle handles evicted while searching for a healthy one.
        dropped: Vec<Arc<Store>>,
    },
    /// No idle handle was available, but `checked_out < pool_cap`, so a slot
    /// was reserved. The caller must open a new read-only `Store` outside the
    /// lock and convert the reservation into a [`StoreLease`] (or let
    /// [`OpenReservation`] cancel it on error/panic).
    NeedOpen {
        key: PathBuf,
        epoch: u64,
        /// The file `shared_caches` was decoded from. The caller opens the path
        /// after this was checked, so it must check again before it attaches.
        identity: StoreFileIdentity,
        shared_caches: Arc<devmap_store::SharedGenerationCaches>,
        dropped: Vec<Arc<Store>>,
    },
    /// All `pool_cap` handles for this path are currently checked out.
    Full { dropped: Vec<Arc<Store>> },
    /// An entry existed, but its file identity changed or disappeared; all
    /// idle handles were evicted. Drop `dropped` outside the cache lock.
    Evicted { dropped: Vec<Arc<Store>> },
    /// No entry under this key.
    Miss,
}

struct LruEntry {
    key: PathBuf,
    /// Idle handles available for checkout (LIFO for cache warmth). For
    /// `StoreOrigin::CallerOwned`, holds the single shared handle.
    idle: Vec<Arc<Store>>,
    /// Per-generation decoded graph/query caches and freshness state shared by
    /// every sibling handle opened on this entry's `StoreFileIdentity`.
    /// Evicting or replacing the entry drops this container and allocates a
    /// fresh one for the new epoch.
    shared_caches: Arc<devmap_store::SharedGenerationCaches>,
    /// Number of handles currently checked out or reserved for opening.
    /// Always 0 for `StoreOrigin::CallerOwned`.
    checked_out: usize,
    /// Monotonic epoch incremented whenever an entry is created or replaced,
    /// so leases from an evicted entry drop instead of re-entering a new pool.
    epoch: u64,
    origin: StoreOrigin,
    last_used: Instant,
}

/// Bounded LRU of open store pools, keyed by canonical store path.
pub struct StoreLru {
    entries: Vec<LruEntry>,
    clock: Clock,
    pool_cap: usize,
    next_epoch: u64,
}

impl Default for StoreLru {
    fn default() -> Self {
        Self::with_clock(system_clock())
    }
}

impl StoreLru {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_clock(clock: Clock) -> Self {
        Self {
            entries: Vec::new(),
            clock,
            pool_cap: STORE_POOL_CAP,
            next_epoch: 1,
        }
    }

    /// Override the maximum number of concurrent handles pooled per path.
    pub fn with_pool_cap(mut self, cap: usize) -> Self {
        self.pool_cap = cap.max(1);
        self
    }

    pub fn pool_cap(&self) -> usize {
        self.pool_cap
    }

    fn alloc_epoch(&mut self) -> u64 {
        let epoch = self.next_epoch;
        self.next_epoch = self.next_epoch.wrapping_add(1).max(1);
        epoch
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Take out every idle handle this cache opened under `key` and remove the
    /// entry so any in-flight leases drop instead of returning. A caller-owned
    /// store is never taken: it may exist nowhere else, so it is reported on
    /// and kept, not dropped and lost.
    ///
    /// The evicted handles are returned, not dropped here: closing a SQLite
    /// connection and freeing an edge index must not happen while the caller
    /// holds the cache lock and other calls wait on it. The caller drops them
    /// after releasing it.
    #[must_use = "drop the evicted stores after releasing the cache lock"]
    pub fn evict_opened(&mut self, key: &Path) -> Vec<Arc<Store>> {
        self.take_where(|entry| entry.key == key && matches!(entry.origin, StoreOrigin::Opened(_)))
    }

    /// Take out every store pool this cache opened that has no active leases
    /// and has gone [`STORE_IDLE_TTL`] without a lookup or lease return.
    /// Returned for the caller to drop outside the lock, as
    /// [`Self::evict_opened`] explains.
    #[must_use = "drop the evicted stores after releasing the cache lock"]
    pub fn evict_idle(&mut self) -> Vec<Arc<Store>> {
        let now = (self.clock)();
        self.take_where(|entry| match entry.origin {
            StoreOrigin::CallerOwned => false,
            StoreOrigin::Opened(_) => {
                entry.checked_out == 0
                    && now.saturating_duration_since(entry.last_used) >= STORE_IDLE_TTL
            }
        })
    }

    /// Whether the entry under `key` was handed in by the caller.
    pub fn holds_caller_owned(&self, key: &Path) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.key == key && matches!(entry.origin, StoreOrigin::CallerOwned))
    }

    fn take_where(&mut self, mut selected: impl FnMut(&LruEntry) -> bool) -> Vec<Arc<Store>> {
        let mut taken = Vec::new();
        let mut kept = Vec::with_capacity(self.entries.len());
        for entry in self.entries.drain(..) {
            if selected(&entry) {
                taken.extend(entry.idle);
            } else {
                kept.push(entry);
            }
        }
        self.entries = kept;
        taken
    }

    pub fn last_store_path(&self) -> Option<PathBuf> {
        self.entries.last().map(|entry| entry.key.clone())
    }

    /// Peek a cached store under `key`, provided the file at `key` is still
    /// the one it was opened on.
    ///
    /// `stat` is asked at most once — `FnOnce` makes that a property of the
    /// signature — and only when an entry exists, so a steady-state hit costs
    /// one stat and no reopen. A stat that fails for any reason, or names
    /// something other than a regular file, evicts: the cache never vouches
    /// for a file it could not see.
    pub fn get_verified(
        &mut self,
        key: &Path,
        stat: impl FnOnce(&Path) -> std::io::Result<std::fs::Metadata>,
    ) -> CacheLookup {
        let Some(pos) = self.entries.iter().position(|entry| entry.key == key) else {
            return CacheLookup::Miss;
        };
        if let StoreOrigin::Opened(recorded) = self.entries[pos].origin {
            let current = stat(key)
                .ok()
                .filter(std::fs::Metadata::is_file)
                .map(|metadata| StoreFileIdentity::of(&metadata, key));
            if current != Some(recorded) {
                self.entries.remove(pos);
                return CacheLookup::Evicted;
            }
        }
        let mut entry = self.entries.remove(pos);
        entry.last_used = (self.clock)();
        let store = entry
            .idle
            .iter()
            .rev()
            .find(|s| !s.is_poisoned())
            .or_else(|| entry.idle.last())
            .cloned();
        self.entries.push(entry);
        match store {
            Some(store) => CacheLookup::Hit(store),
            None => CacheLookup::Miss,
        }
    }

    /// Check out an idle healthy handle from the pool for `key`, or reserve a
    /// slot to open one if below `pool_cap`.
    ///
    /// Poisoned idle handles are evicted individually without dropping sibling
    /// handles in the pool. A file-identity mismatch evicts the entire entry.
    pub fn checkout_verified(
        &mut self,
        key: &Path,
        stat: impl FnOnce(&Path) -> std::io::Result<std::fs::Metadata>,
    ) -> PoolCheckout {
        let Some(pos) = self.entries.iter().position(|entry| entry.key == key) else {
            return PoolCheckout::Miss;
        };
        if let StoreOrigin::Opened(recorded) = self.entries[pos].origin {
            let current = stat(key)
                .ok()
                .filter(std::fs::Metadata::is_file)
                .map(|metadata| StoreFileIdentity::of(&metadata, key));
            if current != Some(recorded) {
                let evicted = self.entries.remove(pos);
                return PoolCheckout::Evicted {
                    dropped: evicted.idle,
                };
            }
        }
        let mut entry = self.entries.remove(pos);
        entry.last_used = (self.clock)();

        let StoreOrigin::Opened(identity) = entry.origin else {
            let store = Arc::clone(&entry.idle[0]);
            self.entries.push(entry);
            return PoolCheckout::Hit {
                store,
                lease: None,
                dropped: Vec::new(),
            };
        };

        let mut dropped = Vec::new();
        while let Some(store) = entry.idle.pop() {
            if store.is_poisoned() {
                dropped.push(store);
                continue;
            }
            entry.checked_out += 1;
            let lease = Some((entry.key.clone(), entry.epoch));
            self.entries.push(entry);
            return PoolCheckout::Hit {
                store,
                lease,
                dropped,
            };
        }

        if entry.checked_out < self.pool_cap {
            entry.checked_out += 1;
            let key = entry.key.clone();
            let epoch = entry.epoch;
            let shared_caches = Arc::clone(&entry.shared_caches);
            self.entries.push(entry);
            PoolCheckout::NeedOpen {
                key,
                epoch,
                identity,
                shared_caches,
                dropped,
            }
        } else {
            self.entries.push(entry);
            PoolCheckout::Full { dropped }
        }
    }

    /// Register a newly opened cold-miss handle as checked out under `key`.
    ///
    /// If another racing request already created an entry for `key` with the
    /// same `identity` while this handle was opening, this joins that pool up
    /// to `pool_cap`; otherwise returns `None` so the caller uses it detached
    /// and drops it when finished.
    #[must_use = "drop evicted stores after releasing the cache lock"]
    pub fn attach_checked_out(
        &mut self,
        key: PathBuf,
        identity: StoreFileIdentity,
    ) -> AttachedCheckout {
        if let Some(pos) = self.entries.iter().position(|entry| entry.key == key) {
            if self.entries[pos].origin == StoreOrigin::Opened(identity)
                && self.entries[pos].checked_out < self.pool_cap
            {
                let mut entry = self.entries.remove(pos);
                entry.checked_out += 1;
                entry.last_used = (self.clock)();
                let lease = (entry.key.clone(), entry.epoch);
                let shared_caches = Arc::clone(&entry.shared_caches);
                self.entries.push(entry);
                return (Some(lease), Some(shared_caches), Vec::new());
            }
            return (None, None, Vec::new());
        }
        let mut evicted = Vec::new();
        if self.entries.len() >= STORE_CACHE_CAP {
            evicted.extend(self.entries.remove(0).idle);
        }
        let epoch = self.alloc_epoch();
        let last_used = (self.clock)();
        let shared_caches = Arc::new(devmap_store::SharedGenerationCaches::new());
        self.entries.push(LruEntry {
            key: key.clone(),
            idle: Vec::new(),
            shared_caches: Arc::clone(&shared_caches),
            checked_out: 1,
            epoch,
            origin: StoreOrigin::Opened(identity),
            last_used,
        });
        (Some((key, epoch)), Some(shared_caches), evicted)
    }

    /// Return a checked-out handle to the pool.
    ///
    /// Returns `Some(store)` when the handle should be dropped outside the
    /// lock (because it is poisoned, the entry was evicted/replaced, or the
    /// pool is already at capacity).
    #[must_use = "drop the returned store after releasing the cache lock"]
    pub fn return_lease(
        &mut self,
        key: &Path,
        epoch: u64,
        store: Arc<Store>,
    ) -> Option<Arc<Store>> {
        let Some(pos) = self
            .entries
            .iter()
            .position(|entry| entry.key == key && entry.epoch == epoch)
        else {
            return Some(store);
        };
        let entry = &mut self.entries[pos];
        entry.checked_out = entry.checked_out.saturating_sub(1);
        entry.last_used = (self.clock)();
        if !store.is_poisoned() && entry.idle.len() + entry.checked_out < self.pool_cap {
            entry.idle.push(store);
            None
        } else {
            if entry.checked_out == 0 && entry.idle.is_empty() {
                self.entries.remove(pos);
            }
            Some(store)
        }
    }

    /// Release a `NeedOpen` slot reservation when opening failed or panicked.
    pub fn cancel_reservation(&mut self, key: &Path, epoch: u64) {
        if let Some(pos) = self
            .entries
            .iter()
            .position(|entry| entry.key == key && entry.epoch == epoch)
        {
            let entry = &mut self.entries[pos];
            entry.checked_out = entry.checked_out.saturating_sub(1);
            if entry.checked_out == 0 && entry.idle.is_empty() {
                self.entries.remove(pos);
            }
        }
    }

    pub fn insert(&mut self, key: PathBuf, store: Arc<Store>, origin: StoreOrigin) {
        if let Some(pos) = self.entries.iter().position(|entry| entry.key == key) {
            self.entries.remove(pos);
        }
        if self.entries.len() >= STORE_CACHE_CAP {
            self.entries.remove(0);
        }
        let epoch = self.alloc_epoch();
        let last_used = (self.clock)();
        let shared_caches = store.shared_caches();
        self.entries.push(LruEntry {
            key,
            idle: vec![store],
            shared_caches,
            checked_out: 0,
            epoch,
            origin,
            last_used,
        });
    }
}

struct LeaseReturn {
    cache: Weak<Mutex<StoreLru>>,
    notify: Arc<tokio::sync::Notify>,
    key: PathBuf,
    epoch: u64,
}

/// RAII lease for a checked-out read-only `Store` handle from [`StoreLru`].
///
/// Dropping the lease (including during a `spawn_blocking` worker panic)
/// returns a healthy handle to the pool or drops a poisoned/stale handle
/// outside the cache lock, and wakes a waiting task via `Notify`.
pub struct StoreLease {
    store: Option<Arc<Store>>,
    return_target: Option<LeaseReturn>,
}

impl StoreLease {
    pub fn pooled(
        store: Arc<Store>,
        cache: Weak<Mutex<StoreLru>>,
        notify: Arc<tokio::sync::Notify>,
        key: PathBuf,
        epoch: u64,
    ) -> Self {
        Self {
            store: Some(store),
            return_target: Some(LeaseReturn {
                cache,
                notify,
                key,
                epoch,
            }),
        }
    }

    /// A lease that does not return to any pool on drop (for `CallerOwned`
    /// handles and detached candidate/overflow opens).
    pub fn detached(store: Arc<Store>) -> Self {
        Self {
            store: Some(store),
            return_target: None,
        }
    }

    pub fn store(&self) -> &Arc<Store> {
        self.store
            .as_ref()
            .expect("StoreLease always holds a Store until Drop")
    }
}

impl std::ops::Deref for StoreLease {
    type Target = Store;

    fn deref(&self) -> &Self::Target {
        self.store()
    }
}

impl Drop for StoreLease {
    fn drop(&mut self) {
        let Some(store) = self.store.take() else {
            return;
        };
        let Some(target) = self.return_target.take() else {
            drop(store);
            return;
        };
        let to_drop = if let Some(cache) = target.cache.upgrade() {
            let mut guard = crate::lock_recover(&cache);
            guard.return_lease(&target.key, target.epoch, store)
        } else {
            Some(store)
        };
        target.notify.notify_one();
        drop(to_drop);
    }
}

/// RAII guard for a reserved pool slot while opening a new read-only `Store`
/// outside the cache lock. Cancels the reservation and wakes a waiter if the
/// open fails or panics.
pub struct OpenReservation {
    cache: Weak<Mutex<StoreLru>>,
    notify: Arc<tokio::sync::Notify>,
    key: PathBuf,
    epoch: u64,
    active: bool,
}

impl OpenReservation {
    pub fn new(
        cache: Weak<Mutex<StoreLru>>,
        notify: Arc<tokio::sync::Notify>,
        key: PathBuf,
        epoch: u64,
    ) -> Self {
        Self {
            cache,
            notify,
            key,
            epoch,
            active: true,
        }
    }

    pub fn into_lease(mut self, store: Arc<Store>) -> StoreLease {
        self.active = false;
        StoreLease::pooled(
            store,
            self.cache.clone(),
            Arc::clone(&self.notify),
            self.key.clone(),
            self.epoch,
        )
    }
}

impl Drop for OpenReservation {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if let Some(cache) = self.cache.upgrade() {
            crate::lock_recover(&cache).cancel_reservation(&self.key, self.epoch);
        }
        self.notify.notify_one();
    }
}

/// Keeps a background thread sweeping idle stores out of one cache.
///
/// Sweeping only on lookup would never run in the case it exists for: a server
/// nobody is calling. The thread holds the cache weakly and ends as soon as the
/// owner of this value is dropped.
pub struct IdleSweeper {
    _stop: Sender<()>,
}

impl IdleSweeper {
    /// `None` when the thread could not be started; the cache is then swept
    /// only when a store is opened, which still bounds a busy server.
    pub fn start(cache: Weak<Mutex<StoreLru>>, every: Duration) -> Option<Self> {
        let (stop, stopped) = mpsc::channel::<()>();
        std::thread::Builder::new()
            .name("devmap-store-idle-sweep".into())
            .spawn(move || {
                while let Err(RecvTimeoutError::Timeout) = stopped.recv_timeout(every) {
                    let Some(cache) = cache.upgrade() else {
                        return;
                    };
                    let idle = crate::lock_recover(&cache).evict_idle();
                    drop(idle);
                }
            })
            .ok()?;
        Some(Self { _stop: stop })
    }

    /// Background sweeper for a [`LaneLru`], dropping idle stacked lanes after
    /// [`STORE_IDLE_TTL`] outside the cache lock.
    pub fn start_lanes(cache: Weak<Mutex<LaneLru>>, every: Duration) -> Option<Self> {
        let (stop, stopped) = mpsc::channel::<()>();
        std::thread::Builder::new()
            .name("devmap-lane-idle-sweep".into())
            .spawn(move || {
                while let Err(RecvTimeoutError::Timeout) = stopped.recv_timeout(every) {
                    let Some(cache) = cache.upgrade() else {
                        return;
                    };
                    let idle = crate::lock_recover(&cache).evict_idle();
                    drop(idle);
                }
            })
            .ok()?;
        Some(Self { _stop: stop })
    }
}

pub fn canonicalize_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// Open a store the MCP server is allowed to hold: read-only, never migrate.
///
/// A schema-behind file is reported as `rebuild_required` rather than upgraded
/// in place. The MCP process is a shared reader; migrating under it would change
/// a file the user did not ask this binary to write, from a host whose cwd may
/// not even be that repository.
pub fn open_mcp_store(path: &Path) -> Result<Store, String> {
    open_mcp_store_classified(path).map_err(|failure| failure.message)
}

/// Why an open failed, with the one distinction a caller acts on kept as a
/// field rather than recovered from the text.
#[derive(Debug)]
pub struct OpenFailure {
    pub message: String,
    /// SQLite reported `SQLITE_CORRUPT` (or a re-worded full-text corruption)
    /// while opening: the file is damaged, and a caller may remember that.
    pub corrupt: bool,
    /// The error itself, without the wording around it, for a caller that
    /// records it.
    pub raw: String,
}

impl OpenFailure {
    fn other(message: String) -> Self {
        Self {
            raw: message.clone(),
            message,
            corrupt: false,
        }
    }
}

/// [`open_mcp_store`], saying whether the failure was damage.
pub fn open_mcp_store_classified(path: &Path) -> Result<Store, OpenFailure> {
    open_mcp_store_classified_with(path, MCP_READER_MEMORY)
}

/// Like [`open_mcp_store_classified`], with an explicit [`devmap_store::ReaderMemory`]
/// configuration (e.g. [`POOLED_READER_MEMORY`] for pooled handles).
pub fn open_mcp_store_classified_with(
    path: &Path,
    memory: devmap_store::ReaderMemory,
) -> Result<Store, OpenFailure> {
    if path.file_name().and_then(|n| n.to_str()) == Some("base.sqlite") {
        // A lane's private base: opened through its lease and recorded identity,
        // the same checks `StackedStore::open` makes.
        let base = devmap_query::stacked::open_lane_base_store(path).map_err(|err| {
            OpenFailure::other(format!(
                "immutable base snapshot at {} could not be opened: {err}",
                path.display()
            ))
        })?;
        // The lane opener takes no memory setting; the lane base is held open
        // for as long as the cache holds it, like any other store here.
        base.apply_reader_memory(memory).map_err(|err| {
            OpenFailure::other(format!(
                "immutable base snapshot at {} could not be configured: {err}",
                path.display()
            ))
        })?;
        return Ok(base);
    }
    // A failed open is a schema the binary cannot read, damage to the file, or
    // anything else. (A closure, not a function: the error type is the store's
    // SQLite error, which this crate does not depend on by name.)
    let classify = |err| {
        if Store::is_unsupported_schema(&err) {
            OpenFailure::other(format!(
                "rebuild_required: the DevMap store at {} is not this binary's schema and \
will not be migrated in-place. Run `devmap build` in that repository. {err}",
                path.display()
            ))
        } else if Store::sqlite_error_is_corrupt(&err) {
            let raw = error_chain(&err);
            OpenFailure {
                message: corrupt_store_message(path, &raw, CorruptContext::Reopened),
                corrupt: true,
                raw,
            }
        } else {
            OpenFailure::other(format!(
                "devmap index at {} could not be opened: {err}",
                path.display()
            ))
        }
    };
    // A reader the server keeps for its whole life: a query that finds its
    // freshness verdict aged out re-walks the tree itself (see
    // `Store::enable_lazy_source_verification`). Every store this opens gets it.
    let lazy = |store: Store| {
        store.enable_lazy_source_verification();
        store
    };
    match Store::open_read_only_with(path, memory).map(lazy) {
        Ok(store) => Ok(store),
        // The strict open found the full-text index to be the only fault. The
        // rest of the store is sound, so open it degraded: tools that do not
        // read the index answer, and search is refused by the same typed error
        // a handle that met the damage later produces. Anything the degraded
        // open finds beyond the index fails as whole-file damage.
        Err(err) if Store::sqlite_error_is_full_text_damage(&err) => {
            Store::open_read_only_with(path, memory.tolerating_full_text_damage())
                .map(lazy)
                .map_err(classify)
        }
        Err(err) => Err(classify(err)),
    }
}

/// `error` and everything it wraps, outermost first, as one line. Consecutive
/// links that print the same text (a wrapper that forwards its source's
/// message) are named once.
pub fn error_chain(error: &dyn std::error::Error) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut link: Option<&dyn std::error::Error> = Some(error);
    while let Some(current) = link {
        let text = current.to_string();
        if parts.last() != Some(&text) {
            parts.push(text);
        }
        link = current.source();
    }
    parts.join(": ")
}

/// File identity, byte length, and modification time of one file on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    identity: StoreFileIdentity,
    len: u64,
    modified: Option<std::time::SystemTime>,
}

impl FileStamp {
    pub fn of(path: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(path)
            .ok()
            .filter(std::fs::Metadata::is_file)?;
        Some(Self {
            identity: StoreFileIdentity::of(&metadata, path),
            len: metadata.len(),
            modified: metadata.modified().ok(),
        })
    }
}

/// Filesystem state of every file that backs a stacked worktree lane:
/// `stack_lease.json`, `stack/base.sqlite`, `delta.sqlite`, and
/// `delta.sqlite-wal`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaneFileStamp {
    lease: FileStamp,
    base: FileStamp,
    delta: Option<FileStamp>,
    delta_wal: Option<FileStamp>,
}

impl LaneFileStamp {
    /// Capture the current stamp for `worktree_root`, or `None` if no valid
    /// leased lane exists (including when a standalone `devmap.sqlite` sits
    /// beside a stale lease).
    pub fn capture(worktree_root: &Path) -> Option<Self> {
        if devmap_extract::paths::store_path(worktree_root).is_file() {
            return None;
        }
        let lease_path = devmap_extract::paths::stack_lease_path(worktree_root);
        let lease = FileStamp::of(&lease_path)?;
        let base_path = devmap_query::stacked::StackLease::read_from(&lease_path)
            .ok()
            .map(|parsed| parsed.base_sqlite_path())
            .unwrap_or_else(|| {
                lease_path
                    .parent()
                    .map(|p| p.join("stack").join("base.sqlite"))
                    .unwrap_or_default()
            });
        let base = FileStamp::of(&base_path)?;
        let delta_path = devmap_extract::paths::stack_delta_path(worktree_root);
        let delta = FileStamp::of(&delta_path);
        let mut wal_name = delta_path.as_os_str().to_owned();
        wal_name.push("-wal");
        let delta_wal = FileStamp::of(Path::new(&wal_name));
        Some(Self {
            lease,
            base,
            delta,
            delta_wal,
        })
    }
}

/// What a [`LaneLru`] lookup found.
pub enum LaneCacheLookup {
    /// The cached stacked lane is still valid on disk and in SQLite.
    Hit(Arc<devmap_query::stacked::StackedStore>),
    /// An entry existed, but one of its backing files or `PRAGMA data_version`
    /// changed or disappeared; returned so the caller drops it outside the lock.
    Evicted(Arc<devmap_query::stacked::StackedStore>),
    /// No cached entry for this worktree root.
    Miss,
}

struct LaneEntry {
    key: PathBuf,
    stacked: Arc<devmap_query::stacked::StackedStore>,
    file_stamp: LaneFileStamp,
    base_data_version: i64,
    delta_data_version: Option<i64>,
    last_used: Instant,
}

/// Bounded, idle-evicting LRU of read-only stacked worktree lanes, keyed by
/// canonical worktree root and modeled on [`StoreLru`].
pub struct LaneLru {
    entries: Vec<LaneEntry>,
    clock: Clock,
}

impl Default for LaneLru {
    fn default() -> Self {
        Self::with_clock(system_clock())
    }
}

impl LaneLru {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_clock(clock: Clock) -> Self {
        Self {
            entries: Vec::new(),
            clock,
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Look up `key` and validate it against `LaneFileStamp` (`stack_lease.json`,
    /// `base.sqlite`, `delta.sqlite`, `delta.sqlite-wal`) and SQLite's
    /// `PRAGMA data_version` on both `base.sqlite` and `delta.sqlite`.
    ///
    /// A lane a panic poisoned is evicted too: it would fail every call that
    /// needs the poisoned lock, and a hit refreshes `last_used`, so the idle
    /// sweep would never retire a lane that keeps being asked.
    pub fn get_verified(&mut self, key: &Path) -> LaneCacheLookup {
        let Some(pos) = self.entries.iter().position(|entry| entry.key == key) else {
            return LaneCacheLookup::Miss;
        };
        let valid = {
            let entry = &self.entries[pos];
            LaneFileStamp::capture(key) == Some(entry.file_stamp)
                && entry.stacked.base_store().data_version().ok() == Some(entry.base_data_version)
                && entry.stacked.delta_data_version().ok() == Some(entry.delta_data_version)
                // The data-version reads above catch a poisoned connection; the
                // derived-cache mutexes are only seen by asking.
                && !entry.stacked.is_poisoned()
        };
        if !valid {
            let removed = self.entries.remove(pos);
            return LaneCacheLookup::Evicted(removed.stacked);
        }
        let mut entry = self.entries.remove(pos);
        entry.last_used = (self.clock)();
        let stacked = Arc::clone(&entry.stacked);
        self.entries.push(entry);
        LaneCacheLookup::Hit(stacked)
    }

    /// Insert a freshly opened lane, returning any LRU-evicted entry so the
    /// caller can drop it outside the cache lock.
    #[must_use = "drop any evicted lane after releasing the cache lock"]
    pub fn insert(
        &mut self,
        key: PathBuf,
        stacked: Arc<devmap_query::stacked::StackedStore>,
        file_stamp: LaneFileStamp,
        base_data_version: i64,
        delta_data_version: Option<i64>,
    ) -> Vec<Arc<devmap_query::stacked::StackedStore>> {
        let mut evicted = Vec::new();
        if let Some(pos) = self.entries.iter().position(|entry| entry.key == key) {
            evicted.push(self.entries.remove(pos).stacked);
        }
        while self.entries.len() >= STORE_CACHE_CAP {
            evicted.push(self.entries.remove(0).stacked);
        }
        let last_used = (self.clock)();
        self.entries.push(LaneEntry {
            key,
            stacked,
            file_stamp,
            base_data_version,
            delta_data_version,
            last_used,
        });
        evicted
    }

    /// Evict the cached lane for `key`, returning it for drop outside the lock.
    #[must_use = "drop the evicted lanes after releasing the cache lock"]
    pub fn evict(&mut self, key: &Path) -> Vec<Arc<devmap_query::stacked::StackedStore>> {
        let mut taken = Vec::new();
        let mut kept = Vec::with_capacity(self.entries.len());
        for entry in self.entries.drain(..) {
            if entry.key == key {
                taken.push(entry.stacked);
            } else {
                kept.push(entry);
            }
        }
        self.entries = kept;
        taken
    }

    /// Evict every cached lane unused for at least [`STORE_IDLE_TTL`].
    #[must_use = "drop the evicted lanes after releasing the cache lock"]
    pub fn evict_idle(&mut self) -> Vec<Arc<devmap_query::stacked::StackedStore>> {
        let now = (self.clock)();
        let mut taken = Vec::new();
        let mut kept = Vec::with_capacity(self.entries.len());
        for entry in self.entries.drain(..) {
            if now.saturating_duration_since(entry.last_used) >= STORE_IDLE_TTL {
                taken.push(entry.stacked);
            } else {
                kept.push(entry);
            }
        }
        self.entries = kept;
        taken
    }
}

/// Thread-safe, idle-sweeping wrapper around [`LaneLru`].
#[derive(Clone)]
pub struct LaneCache {
    lru: Arc<Mutex<LaneLru>>,
    sweeper: Arc<OnceLock<Option<IdleSweeper>>>,
}

impl Default for LaneCache {
    fn default() -> Self {
        Self::new()
    }
}

impl LaneCache {
    pub fn new() -> Self {
        Self::with_clock(system_clock())
    }

    pub fn with_clock(clock: Clock) -> Self {
        Self {
            lru: Arc::new(Mutex::new(LaneLru::with_clock(clock))),
            sweeper: Arc::new(OnceLock::new()),
        }
    }

    /// Return a validated cached `StackedStore` for `attr_root`, or open and
    /// cache a fresh read-only one if `attr_root` holds a stack lease.
    pub fn open_for_call(
        &self,
        attr_root: &Path,
    ) -> anyhow::Result<Option<Arc<devmap_query::stacked::StackedStore>>> {
        let key = canonicalize_path(attr_root);
        let lookup = crate::lock_recover(&self.lru).get_verified(&key);
        match lookup {
            LaneCacheLookup::Hit(stacked) => return Ok(Some(stacked)),
            LaneCacheLookup::Evicted(stale) => drop(stale),
            LaneCacheLookup::Miss => {}
        }

        let stamp_before = LaneFileStamp::capture(&key);
        let Some(stacked) = devmap_query::stacked::StackedStore::open_if_leased(attr_root)? else {
            return Ok(None);
        };
        stacked
            .base_store()
            .apply_reader_memory(MCP_READER_MEMORY)?;
        stacked.base_store().enable_lazy_source_verification();
        let base_dv = stacked.base_store().data_version()?;
        let delta_dv = stacked.delta_data_version()?;
        let stacked = Arc::new(stacked);

        let stamp_after = LaneFileStamp::capture(&key);
        if let Some(stamp) = stamp_before.filter(|before| Some(*before) == stamp_after) {
            self.sweeper.get_or_init(|| {
                IdleSweeper::start_lanes(Arc::downgrade(&self.lru), STORE_IDLE_SWEEP)
            });
            let evicted = crate::lock_recover(&self.lru).insert(
                key,
                Arc::clone(&stacked),
                stamp,
                base_dv,
                delta_dv,
            );
            drop(evicted);
        }

        Ok(Some(stacked))
    }

    /// Immediately evict any cached lane for `attr_root`, dropping handles
    /// outside the cache lock.
    pub fn evict(&self, attr_root: &Path) {
        let key = canonicalize_path(attr_root);
        let evicted = crate::lock_recover(&self.lru).evict(&key);
        drop(evicted);
    }

    /// Evict lanes idle for at least [`STORE_IDLE_TTL`], returning how many
    /// were dropped.
    pub fn evict_idle(&self) -> usize {
        let idle = crate::lock_recover(&self.lru).evict_idle();
        let count = idle.len();
        drop(idle);
        count
    }

    pub fn len(&self) -> usize {
        crate::lock_recover(&self.lru).len()
    }

    pub fn is_empty(&self) -> bool {
        crate::lock_recover(&self.lru).is_empty()
    }
}

/// Whether `error` indicates a damaged delta, corrupt SQLite database, or a
/// stack lease mismatch — all of which require immediate eviction of any cached
/// lane handle so it is never reused.
pub fn is_lane_evictable_error(error: &anyhow::Error) -> bool {
    if error.downcast_ref::<devmap_store::DeltaDamaged>().is_some()
        || Store::is_database_corrupt(error)
    {
        return true;
    }
    if is_lane_mutex_poisoned(error) {
        return true;
    }
    error.chain().any(|cause| {
        let text = cause.to_string();
        text.contains("stack lease")
            || text.contains("was replaced or modified after it was admitted")
            || text.contains("devmap seed --stacked")
    })
}

/// Whether `error` is a stacked lane refusing to continue because a panic
/// poisoned one of its derived-cache mutexes (`merged_edges`,
/// `merged_dead_analysis`).
///
/// The poison belongs to that in-memory `StackedStore`, not to any file, so a
/// freshly opened lane is healthy. Deliberately narrower than "any poisoned
/// mutex": a poisoned plain store says `store mutex poisoned` and has its own
/// recovery, which reopens the store rather than the lane.
pub fn is_lane_mutex_poisoned(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        let text = cause.to_string();
        text.contains("StackedStore") && text.contains("mutex poisoned")
    })
}

static DEFAULT_LANE_CACHE: OnceLock<LaneCache> = OnceLock::new();

/// The stacked lane at `attr_root`, served from a bounded, file-validated,
/// idle-evicting cache if the worktree holds a lease.
///
/// Validates `stack_lease.json`, `base.sqlite`, `delta.sqlite`, and
/// `delta.sqlite-wal` (identity, size, and mtime) plus `PRAGMA data_version`
/// before reusing a cached handle, and applies [`MCP_READER_MEMORY`] to the
/// lane's base connection on open.
pub fn open_lane_for_call(
    attr_root: &Path,
) -> anyhow::Result<Option<Arc<devmap_query::stacked::StackedStore>>> {
    DEFAULT_LANE_CACHE
        .get_or_init(LaneCache::new)
        .open_for_call(attr_root)
}

/// Evict `attr_root` from the process-wide stacked lane cache.
pub fn evict_lane_for_call(attr_root: &Path) {
    if let Some(cache) = DEFAULT_LANE_CACHE.get() {
        cache.evict(attr_root);
    }
}

/// Why a tool call is reporting `SQLITE_CORRUPT`, which decides what it can
/// honestly say about the cause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CorruptContext {
    /// A connection opened afresh reported it too: the file, not a stale handle.
    Reopened,
    /// This file was found damaged on an earlier call and has not changed
    /// (same identity, size and modification time, `-wal` included) since, so
    /// it was not opened and queried again.
    KnownUnchanged,
    /// A store the caller handed in already open reported it. It is not
    /// evicted or reopened: it may exist nowhere else.
    CallerOwned,
}

/// What a tool call says when SQLite reports `SQLITE_CORRUPT`.
///
/// The raw SQLite text ("database disk image is malformed") names no store and
/// offers no way forward, and an agent that receives only that falls back to
/// grep. This names the file, what is known about the cause, and the two
/// commands that act on it.
pub fn corrupt_store_message(
    store: &Path,
    error: &dyn std::fmt::Display,
    context: CorruptContext,
) -> String {
    let cause = match context {
        CorruptContext::Reopened => {
            "including on a connection opened afresh, so this is the file and not a stale handle"
                .to_string()
        }
        CorruptContext::KnownUnchanged => format!(
            "on an earlier call, and the file has not changed since, so it was not read again \
(this clears when the file changes, or after {} seconds)",
            DAMAGE_MEMORY_TTL.as_secs()
        ),
        CorruptContext::CallerOwned => {
            "on a store this server was handed already open, which it does not reopen".to_string()
        }
    };
    format!(
        "the devmap store at {} is damaged: SQLite reported SQLITE_CORRUPT ({error}), {cause}. \
No answer is given, because a read that failed is not a statement that nothing was found. Run \
`devmap doctor` in that repository to inspect the store, and `devmap build` to rebuild it.",
        store.display()
    )
}

/// How many damaged files one server remembers.
pub const DAMAGE_MEMORY_CAP: usize = 32;

/// A store file's identity and state, as far as the filesystem shows it:
/// identity, length and modification time of the file and of its `-wal`.
///
/// A rebuild, a repair, a checkpoint or a restore changes at least one of
/// them; an unchanged stamp is the evidence for "still the file that was
/// damaged".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DamageStamp {
    identity: StoreFileIdentity,
    len: u64,
    modified: Option<std::time::SystemTime>,
    wal: Option<(u64, Option<std::time::SystemTime>)>,
}

impl DamageStamp {
    pub fn of(store: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(store)
            .ok()
            .filter(std::fs::Metadata::is_file)?;
        let mut wal_name = store.as_os_str().to_owned();
        wal_name.push("-wal");
        let wal = std::fs::metadata(PathBuf::from(wal_name))
            .ok()
            .map(|wal| (wal.len(), wal.modified().ok()));
        Some(Self {
            identity: StoreFileIdentity::of(&metadata, store),
            len: metadata.len(),
            modified: metadata.modified().ok(),
            wal,
        })
    }
}

/// How long a remembered verdict stands before one real open is tried again.
///
/// Thirty seconds, the scale of the ref cache's own freshness bounds. A burst
/// of calls (an agent retrying a failed search a few times in a few seconds)
/// costs one failing open between them; a verdict that was wrong, or a repair
/// that leaves the stamp unchanged, clears itself within half a minute instead
/// of needing the server restarted.
pub const DAMAGE_MEMORY_TTL: Duration = Duration::from_secs(30);

/// What was found damaged. Damage confined to the full-text index leaves every
/// question that does not read it answerable, so it is remembered apart from
/// damage to the file as a whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DamageKind {
    File,
    FullText,
}

struct DamageEntry {
    key: PathBuf,
    kind: DamageKind,
    stamp: DamageStamp,
    remembered_at: Instant,
    cause: String,
}

/// Files found damaged, so a damaged store costs one stat per call and not an
/// open and a failing query (twice) on every call, across every server.
///
/// A verdict stands only while the file is the one it was found in (identity,
/// length, modification time, `-wal`) and only for [`DAMAGE_MEMORY_TTL`].
pub struct DamageMemory {
    entries: Vec<DamageEntry>,
    clock: Clock,
}

impl Default for DamageMemory {
    fn default() -> Self {
        Self::with_clock(system_clock())
    }
}

impl DamageMemory {
    pub fn with_clock(clock: Clock) -> Self {
        Self {
            entries: Vec::new(),
            clock,
        }
    }

    pub fn remember(&mut self, key: PathBuf, kind: DamageKind, stamp: DamageStamp, cause: String) {
        self.entries
            .retain(|known| !(known.key == key && known.kind == kind));
        if self.entries.len() >= DAMAGE_MEMORY_CAP {
            self.entries.remove(0);
        }
        let remembered_at = (self.clock)();
        self.entries.push(DamageEntry {
            key,
            kind,
            stamp,
            remembered_at,
            cause,
        });
    }

    /// The cause recorded for `key` if it is remembered as damaged in this way,
    /// `current` is still the file that was, and the verdict has not outlived
    /// [`DAMAGE_MEMORY_TTL`]. Otherwise the entry is forgotten (the file has
    /// changed, cannot be seen, or the verdict is old) and the file is read
    /// again.
    pub fn recall(
        &mut self,
        key: &Path,
        kind: DamageKind,
        current: Option<DamageStamp>,
    ) -> Option<String> {
        let pos = self
            .entries
            .iter()
            .position(|known| known.key == key && known.kind == kind)?;
        let now = (self.clock)();
        let entry = &self.entries[pos];
        let fresh = now.saturating_duration_since(entry.remembered_at) < DAMAGE_MEMORY_TTL;
        if fresh && current == Some(entry.stamp) {
            return Some(entry.cause.clone());
        }
        self.entries.remove(pos);
        None
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Validate `repo_path` and resolve either a readable SQLite store (or valid
/// `stack_lease.json` base snapshot) or a `.devmap/workspace.json` workspace
/// registry, according to `kind`.
///
/// Never falls back to another repository or target kind: a missing store or
/// missing workspace registry at the named root is a tool error naming that path.
pub fn target_for_repo_path(
    raw: &str,
    kind: crate::root_resolve::TargetKind,
) -> Result<RepositoryRef, devmap_store::IndexError> {
    let validated = validate_repo_path(raw).map_err(|msg| {
        devmap_store::IndexError::new(devmap_store::IndexState::Degraded, msg, None)
    })?;
    let root = crate::root_resolve::resolve_worktree_root_for_target(&validated, kind);
    match kind {
        crate::root_resolve::TargetKind::RepositoryStore => {
            let store_opt =
                crate::root_resolve::effective_store_for_root(&root).map_err(|msg| {
                    devmap_store::IndexError::new(
                        devmap_store::IndexState::Degraded,
                        msg,
                        Some(devmap_store::RecoveryAction::for_repo_root(&root)),
                    )
                })?;
            let Some(store) = store_opt else {
                let expected = devmap_extract::paths::store_path(&root);
                return Err(devmap_store::IndexError::missing_store(&root, &expected));
            };
            let canonical_store =
                devmap_extract::safe_fs::resolve_file_alias(&store).map_err(|error| {
                    devmap_store::IndexError::new(
                        devmap_store::IndexState::Degraded,
                        format!("unsafe store path {}: {error}", store.display()),
                        None,
                    )
                })?;
            Ok(RepositoryRef {
                root,
                store: Some(canonical_store),
                resolved_from: "repo_path",
            })
        }
        crate::root_resolve::TargetKind::WorkspaceRegistry => {
            let expected = devmap_extract::paths::workspace_path(&root);
            if crate::root_resolve::workspace_registry_for_root(&root).is_none() {
                return Err(devmap_store::IndexError::new(
                    devmap_store::IndexState::Degraded,
                    format!(
                        "no workspace registry at {}: register the repositories to search together \
                         with `devmap workspace add <path>` run in {}",
                        expected.display(),
                        root.display()
                    ),
                    None,
                ));
            }
            Ok(RepositoryRef {
                root,
                store: None,
                resolved_from: "repo_path",
            })
        }
    }
}

/// Validate `repo_path` and require that `paths::store_path` (or a valid
/// `stack_lease.json` base snapshot) is a readable file.
///
/// Never falls back to another repository: a missing store or corrupt lease at
/// the named root is a tool error naming that path.
pub fn store_for_repo_path(raw: &str) -> Result<RepositoryRef, devmap_store::IndexError> {
    target_for_repo_path(raw, crate::root_resolve::TargetKind::RepositoryStore)
}

/// Whether `store_path` is a stacked worktree's private base snapshot
/// (`…/codeintel/stack/base.sqlite`).
pub fn is_stacked_base_store_path(store_path: &Path) -> bool {
    let is_base_file = store_path.file_name().and_then(|name| name.to_str()) == Some("base.sqlite");
    if !is_base_file {
        return false;
    }
    let Some(stack_dir) = store_path.parent() else {
        return false;
    };
    if stack_dir.file_name().and_then(|name| name.to_str()) != Some("stack") {
        return false;
    }
    let Some(codeintel_dir) = stack_dir.parent() else {
        return false;
    };
    codeintel_dir.file_name().and_then(|name| name.to_str()) == Some("codeintel")
}

/// Infer a repository root from a store file (`<root>/.devmap/codeintel/…`).
///
/// Stacked worktree base snapshots live one directory deeper at
/// `<root>/.devmap/codeintel/stack/base.sqlite` and strip four parent segments
/// instead of three.
pub fn infer_root_from_store(store_path: &Path) -> PathBuf {
    let inferred = if is_stacked_base_store_path(store_path) {
        store_path
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
            .and_then(Path::parent)
    } else {
        store_path
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
    };
    inferred
        .map(canonicalize_path)
        .unwrap_or_else(|| canonicalize_path(store_path))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{
        CacheLookup, Clock, DamageKind, DamageMemory, DamageStamp, IdleSweeper, StoreFileIdentity,
        StoreLru, StoreOrigin, DAMAGE_MEMORY_CAP, DAMAGE_MEMORY_TTL, STORE_IDLE_TTL,
    };

    include!("../../testsupport/timing.rs");
    use devmap_store::Store;
    use std::cell::Cell;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    fn scratch_file(tag: &str) -> PathBuf {
        let file = crate::testdir::create(&format!("store-lru-{tag}")).join("store.sqlite");
        std::fs::write(&file, b"first").unwrap();
        file
    }

    /// The server's stores are the long-lived readers that re-walk an aged-out
    /// freshness verdict on a query; a store opened any other way is not.
    #[test]
    fn a_store_the_server_opens_re_verifies_freshness_lazily() {
        let dir = std::env::temp_dir().join(format!(
            "devmap-lazy-wiring-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("store.sqlite");
        drop(Store::open(&file).unwrap());
        assert!(!Store::open_read_only(&file)
            .unwrap()
            .lazy_source_verification_enabled());
        let opened = super::open_mcp_store(&file).unwrap();
        assert!(opened.lazy_source_verification_enabled());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hit_on_an_unchanged_file_costs_one_stat_and_returns_the_same_store() {
        let file = scratch_file("steady");
        let identity = StoreFileIdentity::of(&std::fs::metadata(&file).unwrap(), &file);
        let store = Arc::new(Store::open_in_memory().unwrap());
        let mut cache = StoreLru::new();
        cache.insert(
            file.clone(),
            Arc::clone(&store),
            StoreOrigin::Opened(identity),
        );
        let stats = Cell::new(0);
        for _ in 0..3 {
            let lookup = cache.get_verified(&file, |path: &Path| {
                stats.set(stats.get() + 1);
                std::fs::metadata(path)
            });
            let CacheLookup::Hit(hit) = lookup else {
                panic!("an unchanged file must be a hit");
            };
            assert!(Arc::ptr_eq(&hit, &store));
        }
        assert_eq!(stats.get(), 3, "one stat per lookup");
        // A miss never stats: there is nothing to compare against.
        assert!(matches!(
            cache.get_verified(Path::new("/nonexistent/other"), |_: &Path| {
                stats.set(stats.get() + 1);
                Err(std::io::Error::other("unreachable"))
            }),
            CacheLookup::Miss
        ));
        assert_eq!(stats.get(), 3);
        std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_replaced_or_vanished_file_evicts_its_entry() {
        let file = scratch_file("replaced");
        let identity = StoreFileIdentity::of(&std::fs::metadata(&file).unwrap(), &file);
        let mut cache = StoreLru::new();
        let store = Arc::new(Store::open_in_memory().unwrap());
        cache.insert(
            file.clone(),
            Arc::clone(&store),
            StoreOrigin::Opened(identity),
        );
        // Keep the original inode alive, as an open SQLite connection does,
        // so the replacement cannot reuse its number.
        let _held = std::fs::File::open(&file).unwrap();
        let sibling = file.with_extension("new");
        std::fs::write(&sibling, b"second, a different length").unwrap();
        std::fs::rename(&sibling, &file).unwrap();
        assert!(matches!(
            cache.get_verified(&file, |path: &Path| std::fs::metadata(path)),
            CacheLookup::Evicted
        ));
        assert!(matches!(
            cache.get_verified(&file, |path: &Path| std::fs::metadata(path)),
            CacheLookup::Miss
        ));

        cache.insert(file.clone(), store, StoreOrigin::Opened(identity));
        std::fs::remove_file(&file).unwrap();
        assert!(matches!(
            cache.get_verified(&file, |path: &Path| std::fs::metadata(path)),
            CacheLookup::Evicted
        ));
        std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }

    /// A clock the test moves by hand: `advance` is the only thing that passes
    /// time, so no test here sleeps.
    fn manual_clock() -> (Clock, Arc<AtomicU64>) {
        let base = Instant::now();
        let offset_ms = Arc::new(AtomicU64::new(0));
        let reader = Arc::clone(&offset_ms);
        let clock: Clock =
            Arc::new(move || base + Duration::from_millis(reader.load(Ordering::SeqCst)));
        (clock, offset_ms)
    }

    fn advance(offset_ms: &AtomicU64, by: Duration) {
        offset_ms.fetch_add(by.as_millis() as u64, Ordering::SeqCst);
    }

    const A_MOMENT: Duration = Duration::from_millis(1);

    fn opened_entry(cache: &mut StoreLru, tag: &str) -> (PathBuf, Arc<Store>) {
        let file = scratch_file(tag);
        let identity = StoreFileIdentity::of(&std::fs::metadata(&file).unwrap(), &file);
        let store = Arc::new(Store::open_in_memory().unwrap());
        cache.insert(
            file.clone(),
            Arc::clone(&store),
            StoreOrigin::Opened(identity),
        );
        (file, store)
    }

    #[test]
    fn a_store_unused_for_the_idle_ttl_is_dropped_and_its_memory_released() {
        let (clock, offset) = manual_clock();
        let mut cache = StoreLru::with_clock(clock);
        let (file, store) = opened_entry(&mut cache, "idle");
        assert_eq!(Arc::strong_count(&store), 2, "the cache holds one handle");

        advance(&offset, STORE_IDLE_TTL - A_MOMENT);
        assert!(
            cache.evict_idle().is_empty(),
            "just inside the ttl is still in use"
        );
        assert_eq!(cache.len(), 1);

        advance(&offset, A_MOMENT);
        let idle = cache.evict_idle();
        assert_eq!(idle.len(), 1, "at the ttl it is taken out");
        assert!(cache.is_empty());
        assert_eq!(
            Arc::strong_count(&store),
            2,
            "the cache hands the store back instead of dropping it under its lock"
        );
        drop(idle);
        assert_eq!(
            Arc::strong_count(&store),
            1,
            "the cache released its handle, so the connection and edge index can be freed"
        );
        assert!(matches!(
            cache.get_verified(&file, |path: &Path| std::fs::metadata(path)),
            CacheLookup::Miss
        ));
        std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_hit_restarts_the_idle_clock() {
        let (clock, offset) = manual_clock();
        let mut cache = StoreLru::with_clock(clock);
        let (file, _store) = opened_entry(&mut cache, "touched");

        advance(&offset, STORE_IDLE_TTL - A_MOMENT);
        assert!(matches!(
            cache.get_verified(&file, |path: &Path| std::fs::metadata(path)),
            CacheLookup::Hit(_)
        ));
        advance(&offset, STORE_IDLE_TTL - A_MOMENT);
        assert!(
            cache.evict_idle().is_empty(),
            "the ttl runs from the last use, not from the open"
        );
        advance(&offset, A_MOMENT);
        assert_eq!(cache.evict_idle().len(), 1);
        std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_caller_owned_store_never_expires() {
        let (clock, offset) = manual_clock();
        let mut cache = StoreLru::with_clock(clock);
        cache.insert(
            PathBuf::from("in-memory"),
            Arc::new(Store::open_in_memory().unwrap()),
            StoreOrigin::CallerOwned,
        );
        advance(&offset, STORE_IDLE_TTL * 100);
        assert!(
            cache.evict_idle().is_empty(),
            "dropping it would lose it, not free it"
        );
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn a_caller_owned_store_is_never_evicted_by_name() {
        let mut cache = StoreLru::new();
        cache.insert(
            PathBuf::from("in-memory"),
            Arc::new(Store::open_in_memory().unwrap()),
            StoreOrigin::CallerOwned,
        );
        assert!(
            cache.evict_opened(Path::new("in-memory")).is_empty(),
            "a corrupt in-memory store is reported, not dropped and lost"
        );
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn evict_opened_takes_only_the_named_entry() {
        let mut cache = StoreLru::new();
        let (first, _a) = opened_entry(&mut cache, "evict-a");
        let (second, _b) = opened_entry(&mut cache, "evict-b");
        assert_eq!(cache.evict_opened(&first).len(), 1);
        assert!(cache.evict_opened(&first).is_empty(), "already gone");
        assert_eq!(cache.len(), 1);
        assert!(matches!(
            cache.get_verified(&second, |path: &Path| std::fs::metadata(path)),
            CacheLookup::Hit(_)
        ));
        std::fs::remove_dir_all(first.parent().unwrap()).unwrap();
        std::fs::remove_dir_all(second.parent().unwrap()).unwrap();
    }

    #[test]
    fn the_sweeper_drops_an_idle_store_with_no_call_arriving() {
        let (clock, offset) = manual_clock();
        let cache = Arc::new(Mutex::new(StoreLru::with_clock(clock)));
        let (file, _store) = opened_entry(&mut cache.lock().unwrap(), "sweeper");
        advance(&offset, STORE_IDLE_TTL);
        let _sweeper = IdleSweeper::start(Arc::downgrade(&cache), Duration::from_millis(5))
            .expect("the sweeper thread starts");
        // Polls for the thread's effect, one millisecond apart, under a
        // deadline scaled the way the repo's other load-tolerant tests are.
        let deadline = Instant::now() + coverage_relaxed(Duration::from_secs(30));
        while !cache.lock().unwrap().is_empty() {
            assert!(Instant::now() < deadline, "the sweeper never ran");
            std::thread::sleep(Duration::from_millis(1));
        }
        std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }

    #[test]
    fn the_mcp_open_uses_the_smaller_cache_and_no_mapping() {
        let file = scratch_file("memory");
        let store_path = file.with_file_name("devmap.sqlite");
        drop(Store::open(&store_path).expect("create store"));
        let opened = super::open_mcp_store(&store_path).expect("the mcp open");
        assert_eq!(
            opened.memory_settings().unwrap(),
            super::MCP_READER_MEMORY,
            "the MCP server's connections use their own setting"
        );
        assert_eq!(super::MCP_READER_MEMORY.cache_kib, 16_384);
        assert_eq!(super::MCP_READER_MEMORY.mmap_bytes, 0);
        let plain = Store::open_read_only(&store_path).expect("a plain read-only open");
        assert_eq!(plain.memory_settings().unwrap().cache_kib, 65_536);
        // Windows cannot delete a store file while a connection holds it open.
        drop((opened, plain));
        std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }

    fn damaged_file(tag: &str) -> PathBuf {
        let file = scratch_file(tag);
        std::fs::write(&file, b"damaged").unwrap();
        file
    }

    #[test]
    fn a_damaged_file_is_remembered_until_it_changes() {
        let file = damaged_file("damage-memory");
        let mut memory = DamageMemory::default();
        let file_kind = DamageKind::File;
        assert!(
            memory
                .recall(&file, file_kind, DamageStamp::of(&file))
                .is_none(),
            "nothing known yet"
        );

        memory.remember(
            file.clone(),
            file_kind,
            DamageStamp::of(&file).unwrap(),
            "page 7 is corrupt".to_string(),
        );
        assert_eq!(
            memory
                .recall(&file, file_kind, DamageStamp::of(&file))
                .as_deref(),
            Some("page 7 is corrupt"),
            "the recorded cause is what is recalled"
        );
        assert!(
            memory
                .recall(&file, file_kind, DamageStamp::of(&file))
                .is_some(),
            "stays known"
        );
        assert!(
            memory
                .recall(&file, DamageKind::FullText, DamageStamp::of(&file))
                .is_none(),
            "a verdict about the file is not a verdict about its full-text index"
        );

        // A new length and a modification time set explicitly later: no sleeping,
        // and no assumption about the timestamp resolution of this filesystem.
        let before = std::fs::metadata(&file).unwrap().modified().unwrap();
        std::fs::write(&file, b"repaired").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(before + Duration::from_secs(5))
            .unwrap();
        assert!(
            memory
                .recall(&file, file_kind, DamageStamp::of(&file))
                .is_none(),
            "a changed file is read again"
        );
        assert!(memory.is_empty(), "and forgotten");

        memory.remember(
            file.clone(),
            file_kind,
            DamageStamp::of(&file).unwrap(),
            "again".to_string(),
        );
        std::fs::remove_file(&file).unwrap();
        assert!(
            memory
                .recall(&file, file_kind, DamageStamp::of(&file))
                .is_none(),
            "a file that cannot be seen is not vouched for"
        );
        std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_remembered_verdict_expires_after_its_ttl_without_the_file_changing() {
        let (clock, offset) = manual_clock();
        let file = damaged_file("damage-ttl");
        let mut memory = DamageMemory::with_clock(clock);
        memory.remember(
            file.clone(),
            DamageKind::File,
            DamageStamp::of(&file).unwrap(),
            "cause".to_string(),
        );
        advance(&offset, DAMAGE_MEMORY_TTL - A_MOMENT);
        assert!(
            memory
                .recall(&file, DamageKind::File, DamageStamp::of(&file))
                .is_some(),
            "just inside the ttl it stands"
        );
        advance(&offset, A_MOMENT);
        assert!(
            memory
                .recall(&file, DamageKind::File, DamageStamp::of(&file))
                .is_none(),
            "at the ttl an unchanged file is read again: a wrong verdict clears itself"
        );
        assert!(memory.is_empty());
        std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_change_to_the_wal_alone_clears_a_remembered_damage() {
        let file = damaged_file("damage-wal");
        let mut memory = DamageMemory::default();
        memory.remember(
            file.clone(),
            DamageKind::File,
            DamageStamp::of(&file).unwrap(),
            "cause".to_string(),
        );
        let mut wal = file.as_os_str().to_owned();
        wal.push("-wal");
        std::fs::write(PathBuf::from(wal), b"frames").unwrap();
        assert!(memory
            .recall(&file, DamageKind::File, DamageStamp::of(&file))
            .is_none());
        std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }

    /// A remembered cause keeps every link of the error, not the outermost
    /// message; links that repeat their source's text are named once.
    #[test]
    fn a_cause_keeps_its_whole_chain() {
        #[derive(Debug)]
        struct Link(&'static str, Option<Box<Link>>);
        impl std::fmt::Display for Link {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.0)
            }
        }
        impl std::error::Error for Link {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                self.1
                    .as_deref()
                    .map(|inner| inner as &(dyn std::error::Error + 'static))
            }
        }
        let chain = Link(
            "full-text index unreadable",
            Some(Box::new(Link(
                "full-text index unreadable",
                Some(Box::new(Link("database disk image is malformed", None))),
            ))),
        );
        assert_eq!(
            super::error_chain(&chain),
            "full-text index unreadable: database disk image is malformed"
        );
    }

    #[test]
    fn damage_memory_is_bounded() {
        let mut memory = DamageMemory::default();
        let file = damaged_file("damage-cap");
        let stamp = DamageStamp::of(&file).unwrap();
        for index in 0..DAMAGE_MEMORY_CAP * 3 {
            memory.remember(
                PathBuf::from(format!("store-{index}")),
                DamageKind::File,
                stamp,
                "cause".to_string(),
            );
        }
        assert_eq!(memory.len(), DAMAGE_MEMORY_CAP);
        assert!(
            memory
                .recall(Path::new("store-0"), DamageKind::File, Some(stamp))
                .is_none(),
            "the oldest is the one forgotten"
        );
        std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_caller_owned_store_is_served_without_a_stat() {
        let mut cache = StoreLru::new();
        let store = Arc::new(Store::open_in_memory().unwrap());
        cache.insert(PathBuf::from("in-memory"), store, StoreOrigin::CallerOwned);
        assert!(matches!(
            cache.get_verified(
                Path::new("in-memory"),
                |_: &Path| -> std::io::Result<std::fs::Metadata> {
                    panic!("a caller-owned store has no file to stat")
                }
            ),
            CacheLookup::Hit(_)
        ));
    }

    #[test]
    fn store_for_repo_path_missing_store_returns_typed_index_error() {
        let dir =
            std::env::temp_dir().join(format!("devmap-repo-scope-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let err = super::store_for_repo_path(&dir.to_string_lossy())
            .expect_err("missing store should fail");
        assert_eq!(err.index_state, devmap_store::IndexState::MissingStore);
        let recovery = err
            .recovery_action
            .as_ref()
            .expect("missing store must include recovery_action");
        assert_eq!(recovery.command, "devmap build --manifest");
        assert!(err.message.contains("devmap build --manifest"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `(scratch root, lane worktree)`: a one-file anchor repository with a
    /// built store and a provisioned stacked lane beside it.
    pub(crate) fn setup_stacked_lane_fixture(tag: &str) -> (PathBuf, PathBuf) {
        let root = crate::testdir::create(&format!("lane-cache-{tag}"));
        let anchor = root.join("anchor");
        std::fs::create_dir_all(anchor.join("src")).unwrap();
        std::fs::write(
            anchor.join("src/app.rs"),
            "pub fn alpha() -> usize { 1 }\npub fn beta() -> usize { alpha() }\n",
        )
        .unwrap();

        let run_git = |cwd: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(cwd)
                .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
                .args(args)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run_git(&anchor, &["init", "-b", "main"]);
        run_git(&anchor, &["add", "."]);
        run_git(&anchor, &["commit", "-m", "init"]);

        let db_path = devmap_extract::paths::store_path(&anchor);
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let store = Store::open(&db_path).unwrap();
        let anchor_canon = anchor.canonicalize().unwrap();
        store.bind_repo_root(&anchor_canon).unwrap();
        let content = std::fs::read_to_string(anchor.join("src/app.rs")).unwrap();
        let exts = vec![devmap_extract::extract_file("src/app.rs", &content)];
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&exts);
        let res = resolver.resolve_all(&exts).unwrap();
        let analysis = devmap_analyze::analyze(&exts, &res);
        let head = std::process::Command::new("git")
            .current_dir(&anchor)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        let head_sha = String::from_utf8_lossy(&head.stdout).trim().to_string();
        store
            .save_generation_with_metadata(
                &exts,
                &res,
                &analysis,
                devmap_store::GenerationWriteOpts::default(),
                &head_sha,
            )
            .unwrap();
        drop(store);

        let lane = root.join("lane");
        run_git(
            &anchor,
            &[
                "worktree",
                "add",
                "-b",
                "lane-branch",
                lane.to_str().unwrap(),
            ],
        );
        devmap_query::stacked::provision_stacked_worktree(&anchor, &lane).unwrap();
        (root, lane)
    }

    #[test]
    fn lane_cache_reuses_unchanged_lane_and_invalidates_on_sync_wal_and_retire() {
        let (root, lane) = setup_stacked_lane_fixture("invalidation");
        std::fs::write(
            lane.join("src/app.rs"),
            "pub fn alpha() -> usize { 2 }\npub fn gamma() -> usize { alpha() }\n",
        )
        .unwrap();
        {
            let mut writer = devmap_query::stacked::StackedStore::open(&lane).unwrap();
            writer.sync_worktree().unwrap();
        }

        let (clock, _offset) = manual_clock();
        let cache = super::LaneCache::with_clock(clock);

        // 1. Consecutive calls on unchanged delta.sqlite reuse the exact same Arc<StackedStore>
        //    with 0 additional load_snapshot() calls.
        let first = cache.open_for_call(&lane).unwrap().expect("leased lane");
        let second = cache.open_for_call(&lane).unwrap().expect("leased lane");
        assert!(
            Arc::ptr_eq(&first, &second),
            "unchanged lane must hit the cache"
        );
        assert_eq!(
            first.delta_store().unwrap().load_snapshot_count(),
            1,
            "cached hit must perform 0 additional load_snapshot() calls"
        );
        drop(second);

        // 2. sync_worktree write invalidates the cached lane and serves fresh symbols.
        std::fs::write(
            lane.join("src/app.rs"),
            "pub fn alpha() -> usize { 3 }\npub fn delta_sym() -> usize { alpha() }\n",
        )
        .unwrap();
        {
            let mut writer = devmap_query::stacked::StackedStore::open(&lane).unwrap();
            writer.sync_worktree().unwrap();
        }
        let third = cache.open_for_call(&lane).unwrap().expect("leased lane");
        assert!(
            !Arc::ptr_eq(&first, &third),
            "sync_worktree write must invalidate cached lane"
        );
        assert!(
            third
                .symbols_for_file("src/app.rs")
                .unwrap()
                .iter()
                .any(|s| s.name == "delta_sym"),
            "reopened lane must observe the new symbol"
        );

        // 3. Creating or modifying `delta.sqlite-wal` invalidates the cached lane.
        let delta_path = devmap_extract::paths::stack_delta_path(&lane);
        let mut wal_name = delta_path.as_os_str().to_owned();
        wal_name.push("-wal");
        let wal_path = PathBuf::from(wal_name);
        let base_dv = third.base_store().data_version().unwrap();
        let delta_dv = third.delta_data_version().unwrap();
        std::fs::write(&wal_path, b"wal-change-1").unwrap();
        let fourth = cache.open_for_call(&lane).unwrap().expect("leased lane");
        assert!(
            !Arc::ptr_eq(&third, &fourth),
            "-wal sidecar change must invalidate cached lane"
        );
        // A lane opened beside a `-wal` holds it open, and Windows deletes no
        // file SQLite holds. So the lane cached for the removal is `third`,
        // which was opened before there was one. Closing the other may take the
        // `-wal` with it, hence the second write.
        cache.evict(&lane);
        drop(fourth);
        std::fs::write(&wal_path, b"wal-change-2").unwrap();
        let key = super::canonicalize_path(&lane);
        let stamp = super::LaneFileStamp::capture(&key).unwrap();
        let evicted = crate::lock_recover(&cache.lru).insert(
            key,
            Arc::clone(&third),
            stamp,
            base_dv,
            delta_dv,
        );
        assert!(evicted.is_empty());
        std::fs::remove_file(&wal_path).unwrap();
        let fifth = cache.open_for_call(&lane).unwrap().expect("leased lane");
        assert!(
            !Arc::ptr_eq(&third, &fifth),
            "-wal removal must invalidate cached lane"
        );

        // 4. Retiring stack_lease.json evicts the lane and returns Ok(None).
        let lease_path = devmap_extract::paths::stack_lease_path(&lane);
        std::fs::remove_file(&lease_path).unwrap();
        assert!(
            cache.open_for_call(&lane).unwrap().is_none(),
            "retired lease must evict cached lane and return None"
        );
        assert!(cache.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn lane_cache_evicts_idle_entries_after_store_idle_ttl() {
        let (root, lane) = setup_stacked_lane_fixture("idle-ttl");
        let (clock, offset) = manual_clock();
        let cache = super::LaneCache::with_clock(clock);

        let handle = cache.open_for_call(&lane).unwrap().expect("leased lane");
        assert_eq!(cache.len(), 1);
        assert_eq!(Arc::strong_count(&handle), 2);

        advance(&offset, STORE_IDLE_TTL - A_MOMENT);
        assert_eq!(
            cache.evict_idle(),
            0,
            "lane inside STORE_IDLE_TTL must stay cached"
        );
        assert_eq!(cache.len(), 1);

        advance(&offset, A_MOMENT);
        assert_eq!(
            cache.evict_idle(),
            1,
            "lane at STORE_IDLE_TTL must be evicted"
        );
        assert!(cache.is_empty());
        assert_eq!(
            Arc::strong_count(&handle),
            1,
            "evicting the lane must drop the cache's Arc handle"
        );

        drop(handle);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn lane_evictable_error_matches_damage_corrupt_and_lease_mismatch() {
        let delta_err = anyhow::Error::new(devmap_store::DeltaDamaged {
            path: PathBuf::from("/tmp/delta.sqlite"),
        });
        assert!(super::is_lane_evictable_error(&delta_err));

        let corrupt_err = anyhow::Error::new(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
            None,
        ));
        assert!(super::is_lane_evictable_error(&corrupt_err));

        let lease_err = anyhow::anyhow!("invalid stack lease /tmp/stack_lease.json: missing field");
        assert!(super::is_lane_evictable_error(&lease_err));

        let busy_err = anyhow::Error::new(devmap_store::DeltaBusy {
            path: PathBuf::from("/tmp/delta.sqlite"),
        });
        assert!(!super::is_lane_evictable_error(&busy_err));

        // A lane whose derived-cache mutex a panic poisoned: the messages
        // `StackedStore` reports, bare and under a caller's context.
        for text in [
            "StackedStore merged_edges mutex poisoned",
            "StackedStore merged_dead_analysis mutex poisoned",
        ] {
            let bare = anyhow::anyhow!(text);
            assert!(super::is_lane_mutex_poisoned(&bare), "{text}");
            assert!(super::is_lane_evictable_error(&bare), "{text}");
            let wrapped = anyhow::anyhow!(text).context("answering devmap_impact");
            assert!(super::is_lane_mutex_poisoned(&wrapped), "{text}");
            assert!(super::is_lane_evictable_error(&wrapped), "{text}");
        }
        // A plain store's poison is the store's to recover, not the lane's.
        let store_poison =
            anyhow::anyhow!("store mutex poisoned — refusing to continue (fail-closed)");
        assert!(!super::is_lane_mutex_poisoned(&store_poison));
        assert!(!super::is_lane_evictable_error(&store_poison));
    }

    /// A panic that unwound while a cached lane held its merged-edge lock
    /// leaves that lane failing every edge query. The file stamp and both
    /// data versions are unchanged, so only the poison check can retire it.
    #[test]
    fn lane_cache_evicts_a_poisoned_lane_and_reopens_a_healthy_one() {
        let (root, lane) = setup_stacked_lane_fixture("poison");
        std::fs::write(
            lane.join("src/app.rs"),
            "pub fn alpha() -> usize { 2 }\npub fn gamma() -> usize { alpha() }\n",
        )
        .unwrap();
        {
            let mut writer = devmap_query::stacked::StackedStore::open(&lane).unwrap();
            writer.sync_worktree().unwrap();
        }
        let cache = super::LaneCache::new();
        let key = super::canonicalize_path(&lane);

        let first = cache.open_for_call(&lane).unwrap().expect("leased lane");
        let cancel = devmap_query::Cancel::new();
        assert!(first.generation_edges_with_id(&cancel).is_ok());
        assert!(!first.is_poisoned());

        first.poison_merged_edges_for_test();
        assert!(first.is_poisoned());
        let error = first
            .generation_edges_with_id(&cancel)
            .expect_err("a poisoned lane refuses edge queries");
        assert!(super::is_lane_mutex_poisoned(&error), "{error:#}");

        // The LRU reports the entry evicted, once, and then holds nothing.
        {
            let mut lru = crate::lock_recover(&cache.lru);
            assert!(matches!(
                lru.get_verified(&key),
                super::LaneCacheLookup::Evicted(_)
            ));
            assert!(matches!(
                lru.get_verified(&key),
                super::LaneCacheLookup::Miss
            ));
        }

        // The next call opens a fresh lane that answers.
        let second = cache.open_for_call(&lane).unwrap().expect("leased lane");
        assert!(!Arc::ptr_eq(&first, &second));
        assert!(!second.is_poisoned());
        assert!(second.generation_edges_with_id(&cancel).is_ok());
        let third = cache.open_for_call(&lane).unwrap().expect("leased lane");
        assert!(Arc::ptr_eq(&second, &third), "a healthy lane stays cached");

        drop((first, second, third, cache));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pooled_checkout_caps_handles_reuses_returned_and_evicts_all_on_identity_change() {
        let file = scratch_file("pool-cap");
        let identity = StoreFileIdentity::of(&std::fs::metadata(&file).unwrap(), &file);
        let cache = Arc::new(Mutex::new(StoreLru::new().with_pool_cap(2)));
        let notify = Arc::new(tokio::sync::Notify::new());

        let mut s1 = Store::open_in_memory().unwrap();
        let (lease_meta, shared1, evicted) = cache
            .lock()
            .unwrap()
            .attach_checked_out(file.clone(), identity);
        assert!(evicted.is_empty());
        let shared1 = shared1.expect("first handle gets shared caches");
        s1.attach_shared_caches(Arc::clone(&shared1));
        let s1 = Arc::new(s1);
        let (k1, e1) = lease_meta.expect("first handle attaches");
        let lease1 = super::StoreLease::pooled(
            Arc::clone(&s1),
            Arc::downgrade(&cache),
            Arc::clone(&notify),
            k1,
            e1,
        );

        // Second checkout reserves a new slot because pool_cap is 2.
        let second = cache
            .lock()
            .unwrap()
            .checkout_verified(&file, |p| std::fs::metadata(p));
        let super::PoolCheckout::NeedOpen {
            key,
            epoch,
            identity: checked,
            shared_caches: shared2,
            dropped,
        } = second
        else {
            panic!("second checkout must request a new handle");
        };
        assert!(dropped.is_empty());
        assert_eq!(checked, identity);
        assert!(
            Arc::ptr_eq(&shared1, &shared2),
            "sibling handle must receive the same SharedGenerationCaches"
        );
        let mut s2 = Store::open_in_memory().unwrap();
        s2.attach_shared_caches(shared2);
        let s2 = Arc::new(s2);
        let lease2 =
            super::OpenReservation::new(Arc::downgrade(&cache), Arc::clone(&notify), key, epoch)
                .into_lease(Arc::clone(&s2));

        // Third concurrent checkout sees Full.
        assert!(matches!(
            cache
                .lock()
                .unwrap()
                .checkout_verified(&file, |p| std::fs::metadata(p)),
            super::PoolCheckout::Full { .. }
        ));

        // Dropping lease1 returns s1 to idle; next checkout reuses s1.
        drop(lease1);
        let reused = cache
            .lock()
            .unwrap()
            .checkout_verified(&file, |p| std::fs::metadata(p));
        let super::PoolCheckout::Hit {
            store: reused_store,
            lease: reused_meta,
            ..
        } = reused
        else {
            panic!("returned handle must be reused");
        };
        assert!(Arc::ptr_eq(&reused_store, &s1));
        let (rk, re) = reused_meta.expect("pooled lease");
        let lease1_again = super::StoreLease::pooled(
            reused_store,
            Arc::downgrade(&cache),
            Arc::clone(&notify),
            rk,
            re,
        );

        // Return lease1_again so s1 is idle while lease2 stays checked out.
        drop(lease1_again);

        // Replace the file on disk: checkout_verified must evict all idle handles.
        let _held = std::fs::File::open(&file).unwrap();
        let sibling = file.with_extension("replacement");
        std::fs::write(&sibling, b"replaced store bytes").unwrap();
        std::fs::rename(&sibling, &file).unwrap();

        let after_replace = cache
            .lock()
            .unwrap()
            .checkout_verified(&file, |p| std::fs::metadata(p));
        let super::PoolCheckout::Evicted { dropped } = after_replace else {
            panic!("replaced file must evict entry");
        };
        assert_eq!(dropped.len(), 1, "idle handle s1 must be evicted");
        assert!(Arc::ptr_eq(&dropped[0], &s1));
        drop(dropped);

        // Dropping stale lease2 after eviction must not re-insert into cache.
        drop(lease2);
        assert!(cache.lock().unwrap().is_empty());
        assert_eq!(Arc::strong_count(&s2), 1, "stale lease dropped cleanly");

        std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }

    #[test]
    fn idle_eviction_skips_active_leases_and_evicts_all_idle_handles() {
        let (clock, offset) = manual_clock();
        let file = scratch_file("pool-idle");
        let identity = StoreFileIdentity::of(&std::fs::metadata(&file).unwrap(), &file);
        let cache = Arc::new(Mutex::new(StoreLru::with_clock(clock).with_pool_cap(2)));
        let notify = Arc::new(tokio::sync::Notify::new());

        let (m1, _, _) = cache
            .lock()
            .unwrap()
            .attach_checked_out(file.clone(), identity);
        let (k1, e1) = m1.unwrap();
        let l1 = super::StoreLease::pooled(
            Arc::new(Store::open_in_memory().unwrap()),
            Arc::downgrade(&cache),
            Arc::clone(&notify),
            k1,
            e1,
        );
        let super::PoolCheckout::NeedOpen { key, epoch, .. } = cache
            .lock()
            .unwrap()
            .checkout_verified(&file, |p| std::fs::metadata(p))
        else {
            panic!("expected NeedOpen");
        };
        let l2 =
            super::OpenReservation::new(Arc::downgrade(&cache), Arc::clone(&notify), key, epoch)
                .into_lease(Arc::new(Store::open_in_memory().unwrap()));

        // Advance past TTL while leases are checked out: must NOT evict.
        advance(&offset, STORE_IDLE_TTL + A_MOMENT);
        assert!(cache.lock().unwrap().evict_idle().is_empty());

        // Return both handles: last_used refreshes, so still not idle yet.
        drop(l1);
        drop(l2);
        assert!(cache.lock().unwrap().evict_idle().is_empty());

        // Advance past TTL with 0 checked_out: both idle handles are evicted.
        advance(&offset, STORE_IDLE_TTL);
        let evicted = cache.lock().unwrap().evict_idle();
        assert_eq!(evicted.len(), 2, "both pooled idle handles must be evicted");
        assert!(cache.lock().unwrap().is_empty());
        drop(evicted);

        std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }

    #[test]
    fn caller_owned_pool_checkout_shares_single_handle_and_never_evicts() {
        let mut cache = StoreLru::new().with_pool_cap(1);
        let store = Arc::new(Store::open_in_memory().unwrap());
        cache.insert(
            PathBuf::from("caller-owned"),
            Arc::clone(&store),
            StoreOrigin::CallerOwned,
        );
        for _ in 0..3 {
            let checkout = cache.checkout_verified(Path::new("caller-owned"), |_| {
                panic!("caller-owned must not stat")
            });
            let super::PoolCheckout::Hit {
                store: hit,
                lease,
                dropped,
            } = checkout
            else {
                panic!("caller-owned must always hit");
            };
            assert!(Arc::ptr_eq(&hit, &store));
            assert!(
                lease.is_none(),
                "caller-owned must fall back to shared handle"
            );
            assert!(dropped.is_empty());
        }
        assert!(cache.evict_opened(Path::new("caller-owned")).is_empty());
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn pooled_reader_memory_keeps_total_page_cache_bounded() {
        assert_eq!(super::STORE_POOL_CAP, 4);
        assert_eq!(super::POOLED_READER_MEMORY.cache_kib, 4_096);
        assert_eq!(super::POOLED_READER_MEMORY.mmap_bytes, 0);
        assert_eq!(
            super::POOLED_READER_MEMORY.cache_kib as usize * super::STORE_POOL_CAP,
            super::MCP_READER_MEMORY.cache_kib as usize,
            "pooled page cache budget across STORE_POOL_CAP matches single-handle MCP_READER_MEMORY"
        );
    }

    #[test]
    fn store_for_repo_path_walks_up_to_worktree_root_and_stops_at_nested_git() {
        let base =
            std::env::temp_dir().join(format!("devmap-repo-scope-walkup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        // Monorepo with .git dir and store at root.
        let repo = base.join("monorepo");
        let pkg = repo.join("packages/api");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&pkg).unwrap();
        let store = devmap_extract::paths::store_path(&repo);
        std::fs::create_dir_all(store.parent().unwrap()).unwrap();
        std::fs::write(&store, b"sqlite").unwrap();

        let resolved = super::store_for_repo_path(&pkg.to_string_lossy())
            .expect("subdirectory inside indexed repo must resolve to worktree root");
        assert_eq!(resolved.root, repo.canonicalize().unwrap());
        assert_eq!(resolved.store, Some(store.canonicalize().unwrap()));

        // Linked worktree (.git gitfile) with store at root.
        let wt = base.join("linked-wt");
        let wt_sub = wt.join("crates/core");
        std::fs::create_dir_all(&wt_sub).unwrap();
        std::fs::write(
            wt.join(".git"),
            "gitdir: ../monorepo/.git/worktrees/linked\n",
        )
        .unwrap();
        let wt_store = devmap_extract::paths::store_path(&wt);
        std::fs::create_dir_all(wt_store.parent().unwrap()).unwrap();
        std::fs::write(&wt_store, b"sqlite").unwrap();

        let wt_resolved = super::store_for_repo_path(&wt_sub.to_string_lossy())
            .expect("subdirectory inside gitfile worktree must resolve");
        assert_eq!(wt_resolved.root, wt.canonicalize().unwrap());

        // Unindexed worktree root: must fail naming the worktree root, never fall back.
        let unindexed = base.join("unindexed");
        let unindexed_sub = unindexed.join("sub/dir");
        std::fs::create_dir_all(unindexed.join(".git")).unwrap();
        std::fs::create_dir_all(&unindexed_sub).unwrap();
        let err = super::store_for_repo_path(&unindexed_sub.to_string_lossy())
            .expect_err("unindexed worktree must be rejected");
        assert!(err.message.contains("no readable DevMap store"), "{err}");
        assert!(
            err.message
                .contains(&unindexed.canonicalize().unwrap().display().to_string()),
            "{err}"
        );

        // Nested inner repo with no store inside outer repo that has a store:
        // must stop at inner .git and refuse, never climbing into outer.
        let inner = repo.join("nested-inner");
        let inner_sub = inner.join("src");
        std::fs::create_dir_all(inner.join(".git")).unwrap();
        std::fs::create_dir_all(&inner_sub).unwrap();
        let nested_err = super::store_for_repo_path(&inner_sub.to_string_lossy())
            .expect_err("nested repo without store must not climb to outer repo");
        assert!(
            nested_err.message.contains("no readable DevMap store"),
            "{nested_err}"
        );
        assert!(
            nested_err
                .message
                .contains(&inner.canonicalize().unwrap().display().to_string()),
            "{nested_err}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn infer_root_from_store_strips_four_segments_for_stacked_base_and_three_for_devmap_sqlite() {
        let base = std::env::temp_dir().join(format!(
            "devmap-infer-root-stacked-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let wt = base.join("wt");
        let stacked_devmap = wt.join(".devmap/codeintel/stack/base.sqlite");
        let stacked_legacy = wt.join(".devcouncil/codeintel/stack/base.sqlite");
        let regular_store = wt.join(".devmap/codeintel/devmap.sqlite");
        std::fs::create_dir_all(stacked_devmap.parent().unwrap()).unwrap();
        std::fs::create_dir_all(stacked_legacy.parent().unwrap()).unwrap();
        std::fs::write(&stacked_devmap, b"base").unwrap();
        std::fs::write(&stacked_legacy, b"base").unwrap();
        std::fs::write(&regular_store, b"store").unwrap();

        let canon_wt = wt.canonicalize().unwrap();
        assert_eq!(
            super::infer_root_from_store(&stacked_devmap),
            canon_wt,
            "stacked .devmap/codeintel/stack/base.sqlite must infer <wt>, not <wt>/.devmap"
        );
        assert_eq!(
            super::infer_root_from_store(&stacked_legacy),
            canon_wt,
            "stacked .devcouncil/codeintel/stack/base.sqlite must infer <wt>"
        );
        assert_eq!(
            super::infer_root_from_store(&regular_store),
            canon_wt,
            "regular .devmap/codeintel/devmap.sqlite must continue to infer <wt>"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
