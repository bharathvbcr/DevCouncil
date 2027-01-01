use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tracing::{debug, info, warn};

use devmap_extract::{
    collect_project_manifests_with_policy, collect_sources_with_report, extract_file_with_budget,
    source_identity, DiscoverySkipReason, ParseBudgets, PathPolicy, MAX_SOURCE_BYTES,
};
use devmap_resolve::lsp::{
    enrich_with_language_servers_with_reuse, site_is_lsp_eligible, LspEnrichmentConfig, LSP_SERVERS,
};
use devmap_resolve::resolver::{
    DeltaIndexOutcome, ResolutionMetaSnapshot, ResolutionStateSnapshot,
};
use devmap_resolve::{ResolutionLimits, Resolver};
use devmap_store::reuse_cache::{
    apply_reused_lsp_blobs, changed_file_state, check_delta_state_eligible,
    load_delta_hydration_state_from_store, load_resolution_edges_for_paths_from_store,
    load_resolution_meta_from_store, load_resolution_reuse_with_path,
    load_resolver_snapshot_from_store, persist_lsp_reuse, persist_resolution_reuse,
    reuse_must_fall_back, unbind_reuse_cache,
};
use devmap_store::{
    current_git_head, encode_resolver_snapshot_zst_to_temp_file, encode_seam_state_zst,
    serialize_delta_limits_json, serialize_delta_usage_json, DeltaGenerationPersist,
    DeltaResolverPatchPersist, GenerationSidecars, GenerationWriteOpts, Store,
    DELTA_RESOLVER_PATCH_COMPACT_THRESHOLD, GENERATION_RETENTION,
};

use crate::binary_identity::{executable_identity, should_retire_for_new_binary};
#[cfg(unix)]
use crate::repo_scope::StoreFileIdentity;
use crate::warm_state::{
    build_symbol_sizes, update_symbol_sizes, WarmWorkspaceCache, WarmWorkspaceEntry,
    WarmWorkspaceKey,
};
use crate::watcher::{start_file_watcher_observed_excluding, WatchBacklog};

/// Parameters for an IPC-routed build handled by [`Daemon::run_incremental_build`].
#[derive(Debug, Clone, Copy, Default)]
pub struct DaemonBuildRequest {
    pub full: bool,
}

const STABLE_READ_ATTEMPTS: usize = 3;

/// How many per-path failures one drain's error message itemises.
///
/// The count of failures is bounded by `batch_limit` (8192) and each rendered
/// entry carries a path plus a whole error, so an itemised list of all of them
/// is an error message megabytes long — logged in full by `run_loop`, and again
/// on every backoff retry. Five is a sample; `failed.len()` beside it is the
/// truth, and both are reported. Same shape, and the same reason, as
/// `Store::DEGRADED_SAMPLE`.
const DRAIN_FAILURE_SAMPLE: usize = 5;

struct AbortTaskOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortTaskOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Marks the store watcher-live while the daemon's file watcher runs, and
/// clears the mark when the daemon leaves, however it does.
struct WatcherLive(Arc<Store>);

impl WatcherLive {
    fn mark(store: &Arc<Store>) -> Self {
        store.set_watcher_live(true);
        Self(Arc::clone(store))
    }
}

impl Drop for WatcherLive {
    fn drop(&mut self) {
        self.0.set_watcher_live(false);
    }
}

/// Abort the IPC task and *wait* for it to be gone.
///
/// `abort()` only schedules the task's future to be dropped, and the socket
/// file is removed by that drop (`UnixIpcServer::drop`). Returning from
/// `run_loop` without awaiting leaves a window in which the process can exit
/// with the endpoint still on disk — which is the same stale-socket state a
/// `kill -9` leaves, arrived at through the orderly path.
async fn release_ipc_endpoint<T>(task: &mut AbortTaskOnDrop<T>) {
    task.0.abort();
    let _ = (&mut task.0).await;
}

/// The signals that mean "stop serving".
///
/// Held as long-lived streams rather than created per loop iteration: a
/// listener registered only while a `select!` branch is being polled can miss
/// the signal that arrives between iterations, and `recv` on these is
/// cancel-safe, so losing the race to another branch costs nothing.
pub struct ShutdownSignals {
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(windows)]
    ctrl_c: tokio::signal::windows::CtrlC,
    #[cfg(windows)]
    ctrl_break: tokio::signal::windows::CtrlBreak,
    #[cfg(windows)]
    ctrl_shutdown: tokio::signal::windows::CtrlShutdown,
}

impl ShutdownSignals {
    /// Subscribe to the stop signals. Synchronous, so a caller that installs
    /// before any await point has them registered before its first yield; a
    /// signal that arrives afterwards waits in the stream until it is read,
    /// whoever reads it. Hand the streams on with
    /// [`Daemon::with_shutdown_signals`] rather than dropping them: a fresh
    /// subscription does not see a signal that came before it.
    #[cfg(unix)]
    pub fn install() -> anyhow::Result<Self> {
        use tokio::signal::unix::{signal, SignalKind};
        Ok(Self {
            terminate: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
        })
    }

    #[cfg(windows)]
    pub fn install() -> anyhow::Result<Self> {
        Ok(Self {
            ctrl_c: tokio::signal::windows::ctrl_c()?,
            ctrl_break: tokio::signal::windows::ctrl_break()?,
            ctrl_shutdown: tokio::signal::windows::ctrl_shutdown()?,
        })
    }

    /// Resolves with the name of whichever signal arrived.
    #[cfg(unix)]
    pub async fn recv(&mut self) -> &'static str {
        tokio::select! {
            _ = self.terminate.recv() => "SIGTERM",
            _ = self.interrupt.recv() => "SIGINT",
        }
    }

    #[cfg(windows)]
    pub async fn recv(&mut self) -> &'static str {
        tokio::select! {
            _ = self.ctrl_c.recv() => "CTRL_C",
            _ = self.ctrl_break.recv() => "CTRL_BREAK",
            _ = self.ctrl_shutdown.recv() => "CTRL_SHUTDOWN",
        }
    }
}

/// Whether a stat-read-stat round proves the read was not torn.
///
/// K-B3. This was `before.modified().ok() == after.modified().ok()` inline. On
/// a filesystem where `modified()` errors, both sides collapse to `None`,
/// `None == None` is true, and the guard silently degrades to a length
/// comparison — which is exactly what a same-size in-place edit survives. The
/// read would then be admitted as clean and stored as though it were the file
/// on disk, with nothing anywhere recording that the timestamp half of the
/// check never ran.
///
/// The timestamps are the only signal separating "nothing moved" from "it
/// changed to something the same size", so losing them has to make the answer
/// *I cannot tell*, not *yes*. Both sides are required; one alone is not a
/// comparison.
fn read_is_stable(
    before_len: u64,
    after_len: u64,
    before_modified: Option<std::time::SystemTime>,
    after_modified: Option<std::time::SystemTime>,
    source_len: usize,
) -> bool {
    let (Some(before_modified), Some(after_modified)) = (before_modified, after_modified) else {
        return false;
    };
    before_len == after_len
        && before_modified == after_modified
        && u64::try_from(source_len).is_ok_and(|length| length == after_len)
}

fn read_stable_source(path: &std::path::Path, relative: &str) -> anyhow::Result<String> {
    read_stable_source_with(path, relative, || devmap_extract::read_source(path))
}

/// Whether a filesystem error means the path is **not there**, as opposed to
/// the syscall not having been possible.
///
/// The distinction is the whole point. "Not there" is a fact the queue can act
/// on — it reconciles as a deletion. "I could not look" — a symlink loop
/// (`ELOOP`), a parent that lost `+x` (`EACCES`), a stale handle on a network
/// mount, an I/O error on the device — is not, and answering it with a deletion
/// drops the file's rows out of the generation on the strength of a check that
/// never ran.
///
/// `NotADirectory` is absence too: a parent component became a file, so nothing
/// can live at this path and no retry will change that.
fn path_is_absent(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

/// Whether a failure means the path stopped existing while it was being read.
///
/// Searched down the whole cause chain because the read is wrapped in context
/// before it reaches the caller, and a `NotFound` that only survives as text in
/// a message is not a fact anything can branch on.
///
/// This is the one read failure that is not a failure at all: the file is gone,
/// which is a state the queue already knows how to express. Every other kind —
/// `PermissionDenied`, `IsADirectory`, an I/O error on the device — stays a
/// failure, because retrying those can succeed and pretending the file was
/// deleted would drop its rows out of the graph.
fn vanished_under_the_reader(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
        .any(path_is_absent)
}

fn read_stable_source_with<F>(
    path: &std::path::Path,
    relative: &str,
    mut read: F,
) -> anyhow::Result<String>
where
    F: FnMut() -> std::io::Result<String>,
{
    for _ in 0..STABLE_READ_ATTEMPTS {
        let before = std::fs::metadata(path)?;
        if !before.is_file() {
            anyhow::bail!("changed source {relative:?} is not a regular file");
        }
        if before.len() > MAX_SOURCE_BYTES {
            anyhow::bail!(
                "changed source {relative:?} is {} bytes; limit is {MAX_SOURCE_BYTES}",
                before.len()
            );
        }
        // `context`, not `anyhow!("{error}")`: formatting the cause into a
        // string throws the `io::ErrorKind` away, and the caller has to be able
        // to tell "this file was removed under me" from every other read
        // failure — one is a deletion to reconcile, the others are retries to
        // charge. See `vanished_under_the_reader`. The rendered message is the
        // same either way.
        let source = read().map_err(|error| {
            anyhow::Error::new(error).context(format!("cannot read changed source {relative:?}"))
        })?;
        let after = std::fs::metadata(path)?;
        if read_is_stable(
            before.len(),
            after.len(),
            before.modified().ok(),
            after.modified().ok(),
            source.len(),
        ) {
            return Ok(source);
        }
    }
    // Names both ways a round can fail, because they call for different
    // responses: a file genuinely churning will settle, while a filesystem that
    // cannot report modification times never will, and an operator reading only
    // "did not stabilize" would keep waiting for the second case to clear.
    anyhow::bail!(
        "changed source {relative:?} did not stabilize across {STABLE_READ_ATTEMPTS} \
         stat-read-stat attempts: it is being written during the read, or its \
         modification time cannot be read and a same-length edit therefore cannot be \
         distinguished from a stable one"
    )
}

#[derive(Clone)]
pub struct Daemon {
    store: Arc<Store>,
    root: std::path::PathBuf,
    batch_limit: usize,
    /// Where the drain's ignore verdicts come from; a test substitutes one.
    ignore_verdicts: DrainVerdictSource,
    /// The parse budgets of a changed file; a test substitutes smaller ones.
    parse_budgets: ParseBudgets,
    idle_poll: Duration,
    ipc_path: std::path::PathBuf,
    /// How long the daemon may sit with no IPC request, no pending work and
    /// no watcher event before retiring itself. `None` (the default) reads
    /// `DEVMAP_MAX_IDLE_SECS`, falling back to [`DEFAULT_MAX_IDLE_SECS`];
    /// a zero value disables retirement entirely.
    max_idle: Option<Option<Duration>>,
    /// Tripped by [`Daemon::request_shutdown`], and by SIGTERM/SIGINT, to end
    /// [`Daemon::run_loop`] through its orderly-release path.
    shutdown: Arc<tokio::sync::Notify>,
    /// Stop-signal streams installed by the caller before the store was opened,
    /// taken by [`Daemon::run_loop`] in place of subscribing afresh.
    preinstalled_signals: Arc<std::sync::Mutex<Option<ShutdownSignals>>>,
    /// The flag the blocking drain's extraction reads. Tripped wherever
    /// `shutdown` is (a `Notify` cannot be polled from a blocking thread), so
    /// a shutdown mid-retry returns at the next file instead of after the
    /// serial retry's whole budget.
    build_cancel: devmap_query::Cancel,
    /// Latched by [`Daemon::run_loop`] the moment its IPC endpoint is live, and
    /// awaited through [`Daemon::wait_until_serving`].
    ///
    /// Latched rather than levelled, and never cleared: the endpoint's *release*
    /// is an ordinary part of this daemon's life — every retirement path unlinks
    /// the socket — so a signal that fell back to false would be unobservable
    /// exactly when the daemon is short-lived. What a caller needs to know is
    /// that startup got as far as a live endpoint, which is a fact about the
    /// past and cannot stop being true.
    serving: Arc<tokio::sync::watch::Sender<bool>>,
    /// The store file this daemon serves, when it has one on disk.
    ///
    /// `None` means "not stated" — an in-memory store, or a caller that did not
    /// say — and the store half of [`Daemon::vanished_reason`] is then skipped
    /// rather than guessed at. A guess here retires a working daemon.
    store_path: Option<std::path::PathBuf>,
    /// Build identifier of the binary hosting this daemon, reported in IPC
    /// handshakes so upgraded CLI binaries can retire an older daemon cleanly.
    build_id: Option<String>,
    /// Device and inode of `store_path` at [`Self::with_store_path`].
    ///
    /// `None` when that path was not a regular file then. There is nothing to
    /// compare, so [`Self::vanished_reason`] checks absence only.
    ///
    /// Unix only. Off Unix [`StoreFileIdentity`] also carries the size and
    /// mtime, which change on every write. Using that to retire would exit a
    /// daemon for writing its own store.
    #[cfg(unix)]
    opened_store: Option<StoreFileIdentity>,
    /// Bytes per second of disk writes the drain loop paces itself to. See
    /// [`DEFAULT_DRAIN_WRITE_BUDGET`].
    drain_write_budget: u64,
    /// How long the queue must stay quiet after a drain before the whole-tree
    /// freshness walk runs. See [`DEFAULT_FRESHNESS_SETTLE`].
    freshness_settle: Duration,
    /// What the watcher still holds that the store's queue does not show.
    watch_backlog: WatchBacklog,
    /// Tripped with `shutdown` and again when the loop exits, and read by the
    /// freshness walk, so no exit waits for a tree walk.
    walk_cancel: Arc<std::sync::atomic::AtomicBool>,
    /// The token of the walk in flight. A loop walk reads its own token, never
    /// `walk_cancel` directly, so a drain can stop one walk without tripping
    /// the shutdown flag. The mutex orders [`Self::begin_walk_token`] against
    /// [`Self::stop_walks`], so a shutdown is never lost between the two.
    walk_token: Arc<std::sync::Mutex<Option<Arc<std::sync::atomic::AtomicBool>>>>,
    /// Walks started: the cost the settle window exists to bound.
    freshness_walks: Arc<std::sync::atomic::AtomicUsize>,
    /// Runner used by the background encrypted cache sync coordinator.
    cache_sync_runner: Arc<dyn crate::cache_sync::CacheSyncRunner>,
    /// Debounce window after a drain commits a new generation before pushing
    /// an updated encrypted cache bundle to the relay.
    cache_push_debounce: Duration,
    /// The token of the background artifact refresh in flight, ordered against
    /// [`Self::stop_walks`] so shutdown or a new drain cancels it promptly.
    artifact_token: Arc<std::sync::Mutex<Option<Arc<std::sync::atomic::AtomicBool>>>>,
    /// Background artifact refreshes started after edit drains settled.
    artifact_refreshes: Arc<std::sync::atomic::AtomicUsize>,
    /// Opt-in language-server enrichment config for live drains. `None` (the
    /// default) keeps drains strictly syntax-only.
    lsp_config: Option<LspEnrichmentConfig>,
    /// Bounded, idle-evicting warm workspace state retained across consecutive
    /// watcher drains and IPC-routed `devmap build` calls.
    warm_cache: Arc<WarmWorkspaceCache>,
    /// Whether this daemon accepts `IpcCommand::Build` requests over the local
    /// IPC socket. Defaults to `false` so the socket remains read-only for
    /// queries and only the daemon's own watcher/drain loop writes to the
    /// store; callers must opt in explicitly via [`Self::with_ipc_build_enabled`]
    /// (`devmap serve --allow-ipc-build`).
    ipc_build_enabled: bool,
    /// Runs at the top of every walk, on the walk's thread.
    #[cfg(test)]
    freshness_probe: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Runs at the top of every background artifact refresh, on its thread.
    #[cfg(test)]
    artifact_probe: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    connect_time_probe: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Runs in [`Daemon::run_incremental_build`] between reading the tree and
    /// writing the generation.
    #[cfg(test)]
    build_probe: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Stands in for the process's write counter, so a test can state what a
    /// drain wrote instead of depending on what other tests in the same
    /// process happen to be writing.
    #[cfg(test)]
    write_meter: Option<Arc<dyn Fn() -> Option<u64> + Send + Sync>>,
}

/// What one drain established about git HEAD, from one reading of it.
///
/// Two fields rather than two calls: see [`Daemon::head_for_drain`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct DrainHead {
    /// The identity to stamp the generation with.
    sha: String,
    /// Whether it differs from the stored generation's, and the rows in that
    /// generation therefore describe a checkout that is no longer current.
    moved: bool,
}

/// Release freed heap arenas back to the OS on glibc Linux after dropping
/// large cold-build temporaries (`extractions`, `produced`), so resting daemon
/// `VmRSS` reflects the retained thin warm state rather than stale Rayon
/// per-thread arenas.
#[inline]
fn trim_allocator_heaps() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        // SAFETY: `malloc_trim(0)` is a thread-safe glibc hint that returns
        // unused pages at the top of malloc arenas back to the kernel.
        unsafe {
            let _ = malloc_trim(0);
        }
    }
}

/// Metadata captured during a warm or cold-hydrated delta pass so
/// `save_generation_view_with_policy` can persist incremental SQLite delta
/// state and preserve/patch/compact `resolver-snapshot.bin.zst`.
struct DeltaPersistMeta {
    resolver_mutated: bool,
    changed_paths: Vec<String>,
    previous_changed_hashes: std::collections::BTreeMap<String, u64>,
    delta_affected_set: std::collections::BTreeSet<String>,
    base_delta_verified: bool,
}

/// Output of a successful warm in-place or cold-hydrated delta resolution +
/// analysis pass.
struct WarmDeltaOutput {
    resolver: Resolver,
    resolution_state: ResolutionStateSnapshot,
    analysis: devmap_analyze::model::AnalysisSummary,
    architecture: devmap_store::architecture::StoredArchitecture,
    precomputed_intel: Option<devmap_analyze::PrecomputedGraphIntel>,
    symbol_sizes: Vec<devmap_analyze::SymbolSizeRecord>,
    files_resolved: usize,
    incremental_analysis: bool,
    analyze_seconds: f64,
    resolver_mutated: bool,
    changed_paths: Vec<String>,
    previous_changed_hashes: std::collections::BTreeMap<String, u64>,
    delta_affected_set: std::collections::BTreeSet<String>,
    scoped_resolution_slice: bool,
    scoped_extractions: Option<Vec<devmap_extract::Extraction>>,
}

impl WarmDeltaOutput {
    fn take_delta_meta(&mut self) -> DeltaPersistMeta {
        DeltaPersistMeta {
            resolver_mutated: self.resolver_mutated,
            changed_paths: std::mem::take(&mut self.changed_paths),
            previous_changed_hashes: std::mem::take(&mut self.previous_changed_hashes),
            delta_affected_set: std::mem::take(&mut self.delta_affected_set),
            base_delta_verified: self.scoped_resolution_slice,
        }
    }
}

impl Daemon {
    /// Attempt to patch the warm `Resolver` and `ResolutionStateSnapshot` in
    /// place via `Resolver::update_extractions_delta` +
    /// `Resolver::resolve_delta_with_limits`, then update `AnalysisSummary`,
    /// `StoredArchitecture`, `symbol_sizes`, and `PrecomputedGraphIntel`
    /// incrementally.
    ///
    /// Takes ownership of `entry` so that any fallback drops the prior warm
    /// state immediately before the caller allocates a replacement `Resolver`
    /// and full `ResolutionResult`, preventing peak RSS from doubling.
    ///
    /// Prior extractions for `changed_extractions` and any invalidated files
    /// are loaded lazily from SQLite via `latest_extraction_for_path` (avoiding
    /// a full-corpus SQLite decode on the warm delta path).
    fn try_warm_delta_resolve_and_analyze(
        &self,
        mut entry: WarmWorkspaceEntry,
        changed_extractions: &[devmap_extract::Extraction],
        live_file_paths: &std::collections::BTreeSet<String>,
        discovery: &devmap_analyze::DiscoveryCoverage,
        package_manifests: &devmap_extract::PackageManifestSet,
        limits: devmap_resolve::ResolutionLimits,
    ) -> anyhow::Result<Option<WarmDeltaOutput>> {
        if changed_extractions.is_empty() {
            drop(entry);
            return Ok(None);
        }

        if entry.resolution_state_scoped {
            return self.try_scoped_warm_delta_resolve_and_analyze(
                entry,
                changed_extractions,
                live_file_paths,
                discovery,
                package_manifests,
                limits,
            );
        }

        // Load prior extractions lazily for the changed files only.
        let mut prior_changed = Vec::with_capacity(changed_extractions.len());
        let mut changed_set = std::collections::BTreeSet::new();
        let mut previous_changed_hashes = std::collections::BTreeMap::new();
        for ext in changed_extractions {
            changed_set.insert(ext.file_path.clone());
            match self.store.latest_extraction_for_path(&ext.file_path)? {
                Some(prior) => {
                    previous_changed_hashes.insert(ext.file_path.clone(), prior.content_hash);
                    prior_changed.push(prior);
                }
                None => {
                    // If the file was already tracked in the prior snapshot
                    // but its stored extraction cannot be loaded, fall back
                    // rather than applying an incomplete delta.
                    if entry
                        .resolution_state
                        .file_index_deps
                        .contains_key(&ext.file_path)
                    {
                        drop(entry);
                        return Ok(None);
                    }
                }
            }
        }
        let changed_paths: Vec<String> = changed_set.iter().cloned().collect();

        // 1. Patch the warm Resolver's per-file indices in place.
        let (mutated_buckets, resolver_mutated) =
            match entry
                .resolver
                .update_extractions_delta(changed_extractions, &prior_changed, &[])
            {
                DeltaIndexOutcome::Applied {
                    mutated_buckets,
                    resolver_mutated,
                    ..
                } => (mutated_buckets, resolver_mutated),
                DeltaIndexOutcome::FallbackRequired(_) => {
                    drop(entry);
                    return Ok(None);
                }
            };

        // 2. Identify unchanged files invalidated by mutated resolver buckets
        // and load only those extractions lazily from SQLite.
        let invalidated_paths = entry
            .resolution_state
            .invalidated_files(&mutated_buckets, &changed_set);
        let mut invalidated_extractions = Vec::with_capacity(invalidated_paths.len());
        for path in &invalidated_paths {
            match self.store.latest_extraction_for_path(path)? {
                Some(ext) => invalidated_extractions.push(ext),
                None => {
                    drop(entry);
                    return Ok(None);
                }
            }
        }

        let files_resolved = changed_extractions.len() + invalidated_extractions.len();
        let mut delta_affected_set = changed_set;
        for path in &invalidated_paths {
            delta_affected_set.insert(path.clone());
        }

        // 3. Snapshot prior scoped edges/unresolved and incident edges BEFORE
        // patching `entry.resolution_state` in place.
        //
        // `try_analyze_incremental_scoped` computes
        // `total_edges = prev_total_edges - prev_resolution.edges.len() + new_resolution.edges.len()`,
        // so both `prev_scoped_resolution` and `new_scoped_resolution` must use
        // the exact same filter (`WiredTo` or `source_file ∈ delta_affected_set`).
        let prev_scoped_edges: Vec<_> = entry
            .resolution_state
            .edges
            .iter()
            .filter(|e| {
                e.edge_kind == devmap_extract::model::EdgeKind::WiredTo
                    || delta_affected_set.contains(&e.source_file)
            })
            .cloned()
            .collect();
        let prev_scoped_unresolved: Vec<_> = entry
            .resolution_state
            .unresolved
            .iter()
            .filter(|u| delta_affected_set.contains(&u.source_file))
            .cloned()
            .collect();
        let prev_incident_edges: Vec<_> = entry
            .resolution_state
            .edges
            .iter()
            .filter(|e| {
                delta_affected_set.contains(&e.source_file)
                    || delta_affected_set.contains(&e.target_file)
            })
            .cloned()
            .collect();

        // 4. Patch `entry.resolution_state` in place (zero second full
        // ResolutionResult copy).
        if entry
            .resolver
            .resolve_delta_with_limits(
                changed_extractions,
                &invalidated_extractions,
                &[],
                &mut entry.resolution_state,
                limits,
            )
            .is_err()
        {
            drop(entry);
            return Ok(None);
        }

        self.warm_cache.record_delta_resolution();
        let analyze_started = std::time::Instant::now();

        let resolver_degraded_reason = entry.resolver.degraded_reason();

        // 5. Assemble the scoped prev/new extraction and resolution slices for
        // `try_analyze_incremental_scoped` and
        // `try_derive_generation_architecture_incremental`.
        let mut prev_delta_extractions = prior_changed;
        prev_delta_extractions.extend(invalidated_extractions.iter().cloned());
        prev_delta_extractions.sort_by(|a, b| a.file_path.cmp(&b.file_path));

        let mut new_delta_extractions = changed_extractions.to_vec();
        new_delta_extractions.extend(invalidated_extractions);
        new_delta_extractions.sort_by(|a, b| a.file_path.cmp(&b.file_path));

        let new_scoped_edges: Vec<_> = entry
            .resolution_state
            .edges
            .iter()
            .filter(|e| {
                e.edge_kind == devmap_extract::model::EdgeKind::WiredTo
                    || delta_affected_set.contains(&e.source_file)
            })
            .cloned()
            .collect();
        let new_scoped_unresolved: Vec<_> = entry
            .resolution_state
            .unresolved
            .iter()
            .filter(|u| delta_affected_set.contains(&u.source_file))
            .cloned()
            .collect();

        let prev_scoped_resolution = devmap_resolve::ResolutionResult {
            edges: prev_scoped_edges,
            receiver_types: std::collections::BTreeMap::new(),
            reexport_chains: std::collections::BTreeMap::new(),
            unresolved: prev_scoped_unresolved,
        };
        let new_scoped_resolution = devmap_resolve::ResolutionResult {
            edges: new_scoped_edges,
            receiver_types: std::collections::BTreeMap::new(),
            reexport_chains: std::collections::BTreeMap::new(),
            unresolved: new_scoped_unresolved,
        };

        let empty_deleted = std::collections::BTreeSet::new();
        let scoped_outcome = devmap_analyze::try_analyze_incremental_scoped(
            devmap_analyze::ScopedIncrementalAnalysisInput {
                prev_extractions: &prev_delta_extractions,
                prev_resolution: &prev_scoped_resolution,
                prev_analysis: &entry.analysis,
                new_extractions: &new_delta_extractions,
                new_resolution: &new_scoped_resolution,
                total_files: live_file_paths.len(),
                discovery: discovery.clone(),
                affected_files: &delta_affected_set,
                deleted_files: &empty_deleted,
                full: false,
                manifest_changed: false,
            },
        );

        if let Ok(mut inc) = scoped_outcome {
            if let Some(reason) = resolver_degraded_reason.as_deref() {
                inc.summary.qualify(reason);
            }
            if let Some(architecture) =
                devmap_store::architecture::try_derive_generation_architecture_incremental(
                    0,
                    &entry.architecture,
                    &prev_delta_extractions,
                    &new_delta_extractions,
                    &prev_scoped_resolution,
                    &new_scoped_resolution,
                    live_file_paths.len(),
                    &delta_affected_set,
                    &empty_deleted,
                    inc.communities_changed,
                )
            {
                let symbol_sizes = update_symbol_sizes(
                    &entry.symbol_sizes,
                    &new_delta_extractions,
                    &delta_affected_set,
                    &empty_deleted,
                );
                let live_file_refs: std::collections::BTreeSet<&str> =
                    live_file_paths.iter().map(String::as_str).collect();
                let precomputed_intel = devmap_analyze::update_precomputed_intel_incremental(
                    &entry.precomputed_intel,
                    &prev_incident_edges,
                    &entry.resolution_state.edges,
                    &entry.symbol_sizes,
                    &symbol_sizes,
                    &live_file_refs,
                    &delta_affected_set,
                    &empty_deleted,
                );
                self.warm_cache.record_incremental_analysis();
                return Ok(Some(WarmDeltaOutput {
                    resolver: entry.resolver,
                    resolution_state: entry.resolution_state,
                    analysis: inc.summary,
                    architecture,
                    precomputed_intel: Some(precomputed_intel),
                    symbol_sizes,
                    files_resolved,
                    incremental_analysis: true,
                    analyze_seconds: analyze_started.elapsed().as_secs_f64(),
                    resolver_mutated,
                    changed_paths,
                    previous_changed_hashes,
                    delta_affected_set,
                    scoped_resolution_slice: false,
                    scoped_extractions: None,
                }));
            }
        }

        // Delta resolution succeeded, but incremental analysis or architecture
        // derivation needed a full pass. Keep the delta-patched resolver and
        // resolution_state (zero-copy via take/restore) and load full
        // extractions lazily from SQLite only for this fallback.
        drop(prev_scoped_resolution);
        drop(new_scoped_resolution);
        drop(prev_delta_extractions);
        drop(new_delta_extractions);
        drop(prev_incident_edges);

        let changed_path_refs: std::collections::BTreeSet<&str> = changed_extractions
            .iter()
            .map(|e| e.file_path.as_str())
            .collect();
        let mut all_extractions: Vec<devmap_extract::Extraction> = self
            .store
            .latest_extractions()?
            .into_iter()
            .filter(|e| !changed_path_refs.contains(e.file_path.as_str()))
            .collect();
        all_extractions.extend(changed_extractions.iter().cloned());
        all_extractions.sort_by(|a, b| a.file_path.cmp(&b.file_path));

        let resolution = entry.resolution_state.take_resolution_result();
        let mut analysis = devmap_analyze::analyze_with_packages(
            &all_extractions,
            &resolution,
            discovery.clone(),
            Some(package_manifests),
        );
        if let Some(reason) = resolver_degraded_reason.as_deref() {
            analysis.qualify(reason);
        }
        let architecture = devmap_store::architecture::derive_generation_architecture(
            0,
            &all_extractions,
            &resolution,
            &analysis,
        );
        let live_file_refs: std::collections::BTreeSet<&str> = all_extractions
            .iter()
            .map(|e| e.file_path.as_str())
            .collect();
        let symbol_sizes = build_symbol_sizes(&all_extractions);
        let precomputed_intel = devmap_analyze::compute_precomputed_intel(
            &resolution.edges,
            &live_file_refs,
            &symbol_sizes,
        );
        entry
            .resolution_state
            .restore_from_resolution_result(resolution);

        self.warm_cache.record_full_fallback();
        Ok(Some(WarmDeltaOutput {
            resolver: entry.resolver,
            resolution_state: entry.resolution_state,
            analysis,
            architecture,
            precomputed_intel: Some(precomputed_intel),
            symbol_sizes,
            files_resolved,
            incremental_analysis: false,
            analyze_seconds: analyze_started.elapsed().as_secs_f64(),
            resolver_mutated,
            changed_paths,
            previous_changed_hashes,
            delta_affected_set,
            scoped_resolution_slice: false,
            scoped_extractions: None,
        }))
    }

    /// Scoped warm delta pass for a [`WarmWorkspaceEntry`] hydrated from SQLite
    /// delta state (`resolution_state_scoped == true`). Avoids loading full
    /// workspace edge/unresolved vectors by computing a scoped
    /// [`DeltaResolutionPatch`] and letting SQLite carry forward unchanged
    /// edges, unresolved refs, and precomputed intel.
    fn try_scoped_warm_delta_resolve_and_analyze(
        &self,
        mut entry: WarmWorkspaceEntry,
        changed_extractions: &[devmap_extract::Extraction],
        live_file_paths: &std::collections::BTreeSet<String>,
        discovery: &devmap_analyze::DiscoveryCoverage,
        package_manifests: &devmap_extract::PackageManifestSet,
        limits: devmap_resolve::ResolutionLimits,
    ) -> anyhow::Result<Option<WarmDeltaOutput>> {
        if check_delta_state_eligible(&self.store, &limits).is_err() {
            drop(entry);
            return Ok(None);
        }

        let mut prior_changed = Vec::with_capacity(changed_extractions.len());
        let mut changed_set = std::collections::BTreeSet::new();
        let mut previous_changed_hashes = std::collections::BTreeMap::new();
        for ext in changed_extractions {
            changed_set.insert(ext.file_path.clone());
            if let Some(prior) = self.store.latest_extraction_for_path(&ext.file_path)? {
                previous_changed_hashes.insert(ext.file_path.clone(), prior.content_hash);
                prior_changed.push(prior);
            }
        }
        let changed_paths: Vec<String> = changed_set.iter().cloned().collect();

        let (mutated_buckets, resolver_mutated) =
            match entry
                .resolver
                .update_extractions_delta(changed_extractions, &prior_changed, &[])
            {
                DeltaIndexOutcome::Applied {
                    mutated_buckets,
                    resolver_mutated,
                    ..
                } => (mutated_buckets, resolver_mutated),
                DeltaIndexOutcome::FallbackRequired(_) => {
                    drop(entry);
                    return Ok(None);
                }
            };

        let (mut res_meta, invalidated_paths) = if mutated_buckets.is_empty() {
            (
                ResolutionMetaSnapshot {
                    file_index_deps: std::collections::BTreeMap::new(),
                    seam_state: std::mem::take(&mut entry.resolution_state.seam_state),
                    usage: entry.resolution_state.usage,
                },
                Vec::new(),
            )
        } else {
            match load_resolution_meta_from_store(&self.store, &mutated_buckets, &changed_set) {
                Ok(pair) => pair,
                Err(_) => {
                    drop(entry);
                    return Ok(None);
                }
            }
        };

        let mut invalidated_extractions = Vec::with_capacity(invalidated_paths.len());
        for path in &invalidated_paths {
            match self.store.latest_extraction_for_path(path)? {
                Some(ext) => invalidated_extractions.push(ext),
                None => {
                    drop(entry);
                    return Ok(None);
                }
            }
        }

        let files_resolved = changed_extractions.len() + invalidated_extractions.len();
        let mut delta_affected_set = changed_set;
        for path in &invalidated_paths {
            delta_affected_set.insert(path.clone());
        }

        let patch = match entry.resolver.compute_delta_resolution_patch(
            changed_extractions,
            &invalidated_extractions,
            &[],
            &mut res_meta,
            limits,
        ) {
            Ok(patch) => patch,
            Err(_) => {
                drop(entry);
                return Ok(None);
            }
        };

        self.warm_cache.record_delta_resolution();
        let analyze_started = std::time::Instant::now();
        let resolver_degraded_reason = entry.resolver.degraded_reason();

        let (prev_res_edges, prev_wired_to) =
            match load_resolution_edges_for_paths_from_store(&self.store, &delta_affected_set) {
                Ok(pair) => pair,
                Err(_) => {
                    drop(entry);
                    return Ok(None);
                }
            };
        let mut prev_edges = prev_res_edges.edges;
        prev_edges.extend(prev_wired_to);
        let prev_scoped_resolution = devmap_resolve::ResolutionResult {
            edges: prev_edges,
            receiver_types: std::collections::BTreeMap::new(),
            reexport_chains: std::collections::BTreeMap::new(),
            unresolved: prev_res_edges.unresolved,
        };
        let new_scoped_resolution = devmap_resolve::ResolutionResult {
            edges: patch.new_edges,
            receiver_types: patch.receiver_types,
            reexport_chains: patch.reexport_chains,
            unresolved: patch.new_unresolved,
        };

        let mut prev_delta_extractions = prior_changed;
        prev_delta_extractions.extend(invalidated_extractions.iter().cloned());
        prev_delta_extractions.sort_by(|a, b| a.file_path.cmp(&b.file_path));

        let mut new_delta_extractions = changed_extractions.to_vec();
        new_delta_extractions.extend(invalidated_extractions);
        new_delta_extractions.sort_by(|a, b| a.file_path.cmp(&b.file_path));

        let empty_deleted = std::collections::BTreeSet::new();
        let scope_is_writable = entry
            .analysis
            .partial_causes
            .as_ref()
            .is_none_or(|causes| causes.parse_failed == 0)
            && self.store.digests_account_for_live_rows()?;
        if scope_is_writable {
            let scoped_outcome = devmap_analyze::try_analyze_incremental_scoped(
                devmap_analyze::ScopedIncrementalAnalysisInput {
                    prev_extractions: &prev_delta_extractions,
                    prev_resolution: &prev_scoped_resolution,
                    prev_analysis: &entry.analysis,
                    new_extractions: &new_delta_extractions,
                    new_resolution: &new_scoped_resolution,
                    total_files: live_file_paths.len(),
                    discovery: discovery.clone(),
                    affected_files: &delta_affected_set,
                    deleted_files: &empty_deleted,
                    full: false,
                    manifest_changed: false,
                },
            );
            if let Ok(mut inc) = scoped_outcome {
                if let Some(reason) = resolver_degraded_reason.as_deref() {
                    inc.summary.qualify(reason);
                }
                if let Some(architecture) =
                    devmap_store::architecture::try_derive_generation_architecture_incremental(
                        0,
                        &entry.architecture,
                        &prev_delta_extractions,
                        &new_delta_extractions,
                        &prev_scoped_resolution,
                        &new_scoped_resolution,
                        live_file_paths.len(),
                        &delta_affected_set,
                        &empty_deleted,
                        inc.communities_changed,
                    )
                {
                    let resolution_state = ResolutionStateSnapshot {
                        edges: new_scoped_resolution.edges,
                        unresolved: new_scoped_resolution.unresolved,
                        file_index_deps: res_meta.file_index_deps,
                        seam_state: res_meta.seam_state,
                        usage: patch.usage,
                    };
                    self.warm_cache.record_incremental_analysis();
                    return Ok(Some(WarmDeltaOutput {
                        resolver: entry.resolver,
                        resolution_state,
                        analysis: inc.summary,
                        architecture,
                        precomputed_intel: None,
                        symbol_sizes: Vec::new(),
                        files_resolved,
                        incremental_analysis: true,
                        analyze_seconds: analyze_started.elapsed().as_secs_f64(),
                        resolver_mutated,
                        changed_paths,
                        previous_changed_hashes,
                        delta_affected_set,
                        scoped_resolution_slice: true,
                        scoped_extractions: Some(new_delta_extractions),
                    }));
                }
            }
        }

        // Lazy full-corpus fallback when scoped incremental analysis or
        // architecture cannot handle this edit.
        drop(prev_scoped_resolution);
        drop(prev_delta_extractions);
        drop(new_delta_extractions);
        let (full_meta, _, mut full_edges_snap, _) = match load_delta_hydration_state_from_store(
            &self.store,
            &std::collections::BTreeSet::new(),
            &std::collections::BTreeSet::new(),
        ) {
            Ok(state) => state,
            Err(_) => {
                drop(entry);
                return Ok(None);
            }
        };
        full_edges_snap.restore_contract_nodes(&entry.project_manifests.contracts);
        let full_patch = devmap_resolve::resolver::DeltaResolutionPatch {
            removed_or_target: delta_affected_set.clone(),
            new_edges: new_scoped_resolution.edges,
            new_unresolved: new_scoped_resolution.unresolved,
            receiver_types: new_scoped_resolution.receiver_types,
            reexport_chains: new_scoped_resolution.reexport_chains,
            usage: patch.usage,
        };
        let resolution = full_edges_snap.apply_delta(full_patch);
        let mut merged_deps = full_meta.file_index_deps;
        merged_deps.extend(res_meta.file_index_deps);

        let changed_path_refs: std::collections::BTreeSet<&str> = changed_extractions
            .iter()
            .map(|e| e.file_path.as_str())
            .collect();
        let mut all_extractions: Vec<devmap_extract::Extraction> = self
            .store
            .latest_extractions()?
            .into_iter()
            .filter(|e| !changed_path_refs.contains(e.file_path.as_str()))
            .collect();
        all_extractions.extend(changed_extractions.iter().cloned());
        all_extractions.sort_by(|a, b| a.file_path.cmp(&b.file_path));

        let mut analysis = devmap_analyze::analyze_with_packages(
            &all_extractions,
            &resolution,
            discovery.clone(),
            Some(package_manifests),
        );
        if let Some(reason) = resolver_degraded_reason.as_deref() {
            analysis.qualify(reason);
        }
        let architecture = devmap_store::architecture::derive_generation_architecture(
            0,
            &all_extractions,
            &resolution,
            &analysis,
        );
        let live_file_refs: std::collections::BTreeSet<&str> = all_extractions
            .iter()
            .map(|e| e.file_path.as_str())
            .collect();
        let symbol_sizes = build_symbol_sizes(&all_extractions);
        let precomputed_intel = devmap_analyze::compute_precomputed_intel(
            &resolution.edges,
            &live_file_refs,
            &symbol_sizes,
        );
        let resolution_state = ResolutionStateSnapshot {
            edges: resolution.edges,
            unresolved: resolution.unresolved,
            file_index_deps: merged_deps,
            seam_state: res_meta.seam_state,
            usage: patch.usage,
        };

        self.warm_cache.record_full_fallback();
        Ok(Some(WarmDeltaOutput {
            resolver: entry.resolver,
            resolution_state,
            analysis,
            architecture,
            precomputed_intel: Some(precomputed_intel),
            symbol_sizes,
            files_resolved,
            incremental_analysis: false,
            analyze_seconds: analyze_started.elapsed().as_secs_f64(),
            resolver_mutated,
            changed_paths,
            previous_changed_hashes,
            delta_affected_set,
            scoped_resolution_slice: false,
            scoped_extractions: None,
        }))
    }

    /// Hydrate a cold-cache daemon miss from persisted SQLite delta state
    /// (`resolver-snapshot.bin.zst`, `delta_resolution_meta`, `delta_file_state`),
    /// run delta resolution + incremental analysis, and return a
    /// [`WarmDeltaOutput`] ready to persist and populate [`WarmWorkspaceEntry`].
    ///
    /// Returns `Ok(None)` if any persisted artifact is missing, incompatible, or
    /// requires a full rebuild, dropping all hydrated buffers before returning.
    #[allow(clippy::too_many_arguments)]
    fn try_cold_sqlite_delta_resolve_and_analyze(
        &self,
        changed_extractions: &[devmap_extract::Extraction],
        previous_hashes: &std::collections::BTreeMap<String, u64>,
        live_file_paths: &std::collections::BTreeSet<String>,
        go_dirs_incomplete: &[String],
        manifests: &devmap_extract::ProjectManifests,
        discovery: &devmap_analyze::DiscoveryCoverage,
        package_manifests: &devmap_extract::PackageManifestSet,
        limits: devmap_resolve::ResolutionLimits,
    ) -> anyhow::Result<Option<WarmDeltaOutput>> {
        if changed_extractions.is_empty() {
            return Ok(None);
        }

        let mut resolver = match load_resolver_snapshot_from_store(&self.store, manifests) {
            Ok(resolver) => resolver,
            Err(err) => {
                debug!("daemon cold delta: could not load resolver snapshot ({err})");
                return Ok(None);
            }
        };

        let go_dirs_set: std::collections::BTreeSet<String> =
            go_dirs_incomplete.iter().cloned().collect();
        if go_dirs_set != *resolver.go_dirs_incomplete_on_disk() {
            debug!("daemon cold delta: Go incomplete dir set changed, falling back");
            return Ok(None);
        }

        // Load prior extractions lazily for the changed files only.
        let mut prior_changed = Vec::with_capacity(changed_extractions.len());
        let mut changed_set = std::collections::BTreeSet::new();
        let mut previous_changed_hashes = std::collections::BTreeMap::new();
        for ext in changed_extractions {
            changed_set.insert(ext.file_path.clone());
            match self.store.latest_extraction_for_path(&ext.file_path)? {
                Some(prior) => {
                    previous_changed_hashes.insert(ext.file_path.clone(), prior.content_hash);
                    prior_changed.push(prior);
                }
                None => {
                    if previous_hashes.contains_key(&ext.file_path) {
                        return Ok(None);
                    }
                }
            }
        }
        let changed_paths: Vec<String> = changed_set.iter().cloned().collect();

        // 1. Patch the hydrated Resolver in place.
        let (mutated_buckets, resolver_mutated) =
            match resolver.update_extractions_delta(changed_extractions, &prior_changed, &[]) {
                DeltaIndexOutcome::Applied {
                    mutated_buckets,
                    resolver_mutated,
                    ..
                } => (mutated_buckets, resolver_mutated),
                DeltaIndexOutcome::FallbackRequired(reason) => {
                    debug!("daemon cold delta: resolver delta fallback ({reason})");
                    return Ok(None);
                }
            };

        // 2. Load lightweight resolution metadata (`seam_state`, `usage`) and
        //    invalidated paths via `load_resolution_meta_from_store`, avoiding
        //    decoding unchanged files' edge/unresolved blobs.
        let (mut res_meta, invalidated_paths) =
            match load_resolution_meta_from_store(&self.store, &mutated_buckets, &changed_set) {
                Ok(pair) => pair,
                Err(err) => {
                    debug!("daemon cold delta: could not load resolution meta ({err})");
                    return Ok(None);
                }
            };

        let mut invalidated_extractions = Vec::with_capacity(invalidated_paths.len());
        for path in &invalidated_paths {
            match self.store.latest_extraction_for_path(path)? {
                Some(ext) => invalidated_extractions.push(ext),
                None => return Ok(None),
            }
        }

        let files_resolved = changed_extractions.len() + invalidated_extractions.len();
        let mut delta_affected_set = changed_set;
        for path in &invalidated_paths {
            delta_affected_set.insert(path.clone());
        }

        // 3. Resolve only the changed + invalidated files into a scoped
        //    `DeltaResolutionPatch`.
        let patch = match resolver.compute_delta_resolution_patch(
            changed_extractions,
            &invalidated_extractions,
            &[],
            &mut res_meta,
            limits,
        ) {
            Ok(patch) => patch,
            Err(_) => return Ok(None),
        };

        self.warm_cache.record_delta_resolution();
        let analyze_started = std::time::Instant::now();
        let resolver_degraded_reason = resolver.degraded_reason();

        // 4. Load prior edges/unresolved ONLY for `delta_affected_set` (plus
        //    `WiredTo`) and try scoped incremental analysis + architecture.
        let (prev_res_edges, prev_wired_to) =
            match load_resolution_edges_for_paths_from_store(&self.store, &delta_affected_set) {
                Ok(pair) => pair,
                Err(err) => {
                    debug!("daemon cold delta: could not load scoped resolution edges ({err})");
                    return Ok(None);
                }
            };
        let mut prev_edges = prev_res_edges.edges;
        prev_edges.extend(prev_wired_to);
        let prev_scoped_resolution = devmap_resolve::ResolutionResult {
            edges: prev_edges,
            receiver_types: std::collections::BTreeMap::new(),
            reexport_chains: std::collections::BTreeMap::new(),
            unresolved: prev_res_edges.unresolved,
        };
        let new_scoped_resolution = devmap_resolve::ResolutionResult {
            edges: patch.new_edges,
            receiver_types: patch.receiver_types,
            reexport_chains: patch.reexport_chains,
            unresolved: patch.new_unresolved,
        };

        let mut prev_delta_extractions = prior_changed;
        prev_delta_extractions.extend(invalidated_extractions.iter().cloned());
        prev_delta_extractions.sort_by(|a, b| a.file_path.cmp(&b.file_path));

        let mut new_delta_extractions = changed_extractions.to_vec();
        new_delta_extractions.extend(invalidated_extractions);
        new_delta_extractions.sort_by(|a, b| a.file_path.cmp(&b.file_path));

        let empty_deleted = std::collections::BTreeSet::new();
        if let (Some(prev_analysis), Some(prev_architecture)) = (
            self.store.latest_analysis()?,
            self.store.latest_architecture()?,
        ) {
            let scope_is_writable = prev_analysis
                .partial_causes
                .as_ref()
                .is_none_or(|causes| causes.parse_failed == 0)
                && self.store.digests_account_for_live_rows()?;
            if scope_is_writable {
                let scoped_outcome = devmap_analyze::try_analyze_incremental_scoped(
                    devmap_analyze::ScopedIncrementalAnalysisInput {
                        prev_extractions: &prev_delta_extractions,
                        prev_resolution: &prev_scoped_resolution,
                        prev_analysis: &prev_analysis,
                        new_extractions: &new_delta_extractions,
                        new_resolution: &new_scoped_resolution,
                        total_files: live_file_paths.len(),
                        discovery: discovery.clone(),
                        affected_files: &delta_affected_set,
                        deleted_files: &empty_deleted,
                        full: false,
                        manifest_changed: false,
                    },
                );
                if let Ok(mut inc) = scoped_outcome {
                    if let Some(reason) = resolver_degraded_reason.as_deref() {
                        inc.summary.qualify(reason);
                    }
                    if let Some(architecture) =
                        devmap_store::architecture::try_derive_generation_architecture_incremental(
                            0,
                            &prev_architecture,
                            &prev_delta_extractions,
                            &new_delta_extractions,
                            &prev_scoped_resolution,
                            &new_scoped_resolution,
                            live_file_paths.len(),
                            &delta_affected_set,
                            &empty_deleted,
                            inc.communities_changed,
                        )
                    {
                        let resolution_state = ResolutionStateSnapshot {
                            edges: new_scoped_resolution.edges,
                            unresolved: new_scoped_resolution.unresolved,
                            file_index_deps: res_meta.file_index_deps,
                            seam_state: res_meta.seam_state,
                            usage: patch.usage,
                        };
                        self.warm_cache.record_incremental_analysis();
                        return Ok(Some(WarmDeltaOutput {
                            resolver,
                            resolution_state,
                            analysis: inc.summary,
                            architecture,
                            precomputed_intel: None,
                            symbol_sizes: Vec::new(),
                            files_resolved,
                            incremental_analysis: true,
                            analyze_seconds: analyze_started.elapsed().as_secs_f64(),
                            resolver_mutated,
                            changed_paths,
                            previous_changed_hashes,
                            delta_affected_set,
                            scoped_resolution_slice: true,
                            scoped_extractions: Some(new_delta_extractions),
                        }));
                    }
                }
            }
        }

        // Delta resolution succeeded, but incremental analysis/architecture
        // needed a full pass. Materialize full edges/unresolved lazily from
        // SQLite, restore contract nodes, apply the delta patch, and run full
        // analysis/architecture only.
        drop(prev_scoped_resolution);
        drop(prev_delta_extractions);
        drop(new_delta_extractions);

        let (full_meta, _, mut full_edges_snap, _) = match load_delta_hydration_state_from_store(
            &self.store,
            &std::collections::BTreeSet::new(),
            &std::collections::BTreeSet::new(),
        ) {
            Ok(state) => state,
            Err(err) => {
                debug!("daemon cold delta: lazy full hydration failed ({err})");
                return Ok(None);
            }
        };
        full_edges_snap.restore_contract_nodes(&manifests.contracts);
        let full_patch = devmap_resolve::resolver::DeltaResolutionPatch {
            removed_or_target: delta_affected_set.clone(),
            new_edges: new_scoped_resolution.edges,
            new_unresolved: new_scoped_resolution.unresolved,
            receiver_types: new_scoped_resolution.receiver_types,
            reexport_chains: new_scoped_resolution.reexport_chains,
            usage: patch.usage,
        };
        let resolution = full_edges_snap.apply_delta(full_patch);
        let mut merged_deps = full_meta.file_index_deps;
        merged_deps.extend(res_meta.file_index_deps);

        let changed_path_refs: std::collections::BTreeSet<&str> = changed_extractions
            .iter()
            .map(|e| e.file_path.as_str())
            .collect();
        let mut all_extractions: Vec<devmap_extract::Extraction> = self
            .store
            .latest_extractions()?
            .into_iter()
            .filter(|e| !changed_path_refs.contains(e.file_path.as_str()))
            .collect();
        all_extractions.extend(changed_extractions.iter().cloned());
        all_extractions.sort_by(|a, b| a.file_path.cmp(&b.file_path));

        let mut analysis = devmap_analyze::analyze_with_packages(
            &all_extractions,
            &resolution,
            discovery.clone(),
            Some(package_manifests),
        );
        if let Some(reason) = resolver_degraded_reason.as_deref() {
            analysis.qualify(reason);
        }
        let architecture = devmap_store::architecture::derive_generation_architecture(
            0,
            &all_extractions,
            &resolution,
            &analysis,
        );
        let live_file_refs: std::collections::BTreeSet<&str> = all_extractions
            .iter()
            .map(|e| e.file_path.as_str())
            .collect();
        let symbol_sizes = build_symbol_sizes(&all_extractions);
        let precomputed_intel = devmap_analyze::compute_precomputed_intel(
            &resolution.edges,
            &live_file_refs,
            &symbol_sizes,
        );
        let resolution_state = ResolutionStateSnapshot {
            edges: resolution.edges,
            unresolved: resolution.unresolved,
            file_index_deps: merged_deps,
            seam_state: res_meta.seam_state,
            usage: patch.usage,
        };

        self.warm_cache.record_full_fallback();
        Ok(Some(WarmDeltaOutput {
            resolver,
            resolution_state,
            analysis,
            architecture,
            precomputed_intel: Some(precomputed_intel),
            symbol_sizes,
            files_resolved,
            incremental_analysis: false,
            analyze_seconds: analyze_started.elapsed().as_secs_f64(),
            resolver_mutated,
            changed_paths,
            previous_changed_hashes,
            delta_affected_set,
            scoped_resolution_slice: false,
            scoped_extractions: None,
        }))
    }

    /// Build the [`DeltaGenerationPersist`] payload and [`GenerationSidecars`]
    /// for a daemon generation commit (watcher drain or IPC build).
    ///
    /// - LSP-enabled, degraded (`disabled_rung`), budget-capped, non-snapshotable,
    ///   or in-memory stores return `(None, GenerationSidecars::default())`,
    ///   safely clearing any stale delta state.
    /// - On delta hits (`delta_meta: Some(...)`): preserves the existing
    ///   `resolver-snapshot.bin.zst` sidecar when `!resolver_mutated`, appends
    ///   a compact `DeltaResolverPatchPersist` when `resolver_mutated` below
    ///   `DELTA_RESOLVER_PATCH_COMPACT_THRESHOLD` (and all changed paths have
    ///   prior hashes), and compacts the sidecar when the threshold is reached
    ///   or base delta metadata is missing.
    /// - On full/fallback builds (`delta_meta: None`): streams
    ///   `resolver-snapshot.bin.zst` and sets `full_replace_file_state: true`.
    #[allow(clippy::too_many_arguments)]
    fn build_delta_persist(
        &self,
        resolver: &Resolver,
        resolution_state: &ResolutionStateSnapshot,
        resolution_for_write: &devmap_resolve::ResolutionResult,
        limits: &ResolutionLimits,
        delta_meta: Option<DeltaPersistMeta>,
        disabled_rung: bool,
        lsp_enabled: bool,
    ) -> (Option<DeltaGenerationPersist>, GenerationSidecars) {
        if disabled_rung
            || lsp_enabled
            || !resolver.can_snapshot()
            || !resolution_for_write.budget_gaps().is_empty()
        {
            return (None, GenerationSidecars::default());
        }
        let Some(sidecar_path) = self.store.resolver_snapshot_sidecar_path() else {
            return (None, GenerationSidecars::default());
        };
        let staging_dir = sidecar_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));

        let (Ok(seam_state_blob), Ok(limits_json), Ok(usage_json)) = (
            encode_seam_state_zst(&resolution_state.seam_state),
            serialize_delta_limits_json(limits),
            serialize_delta_usage_json(resolution_state.usage),
        ) else {
            return (None, GenerationSidecars::default());
        };

        let (resolver_snapshot_file, resolver_patch, affected_file_deps, full_replace_file_state) =
            match delta_meta {
                Some(meta) => {
                    let base_delta_eligible = meta.base_delta_verified
                        || check_delta_state_eligible(&self.store, limits).is_ok();
                    if !base_delta_eligible {
                        let Ok(snap) =
                            encode_resolver_snapshot_zst_to_temp_file(resolver, staging_dir)
                        else {
                            return (None, GenerationSidecars::default());
                        };
                        (
                            Some(Arc::new(snap)),
                            None,
                            resolution_state.file_index_deps.clone(),
                            true,
                        )
                    } else {
                        let affected_file_deps: std::collections::BTreeMap<String, Vec<u64>> = meta
                            .delta_affected_set
                            .iter()
                            .filter_map(|p| {
                                resolution_state
                                    .file_index_deps
                                    .get(p)
                                    .map(|deps| (p.clone(), deps.clone()))
                            })
                            .collect();
                        if !meta.resolver_mutated {
                            (None, None, affected_file_deps, false)
                        } else {
                            let pending_patches =
                                self.store.delta_resolver_patch_count().unwrap_or(0);
                            let all_have_prior = meta
                                .changed_paths
                                .iter()
                                .all(|p| meta.previous_changed_hashes.contains_key(p));
                            let should_compact = !all_have_prior
                                || pending_patches.saturating_add(1)
                                    >= DELTA_RESOLVER_PATCH_COMPACT_THRESHOLD;
                            if should_compact {
                                let Ok(snap) = encode_resolver_snapshot_zst_to_temp_file(
                                    resolver,
                                    staging_dir,
                                ) else {
                                    return (None, GenerationSidecars::default());
                                };
                                (Some(Arc::new(snap)), None, affected_file_deps, false)
                            } else {
                                (
                                    None,
                                    Some(DeltaResolverPatchPersist {
                                        changed_paths: meta.changed_paths,
                                        prior_hashes: meta.previous_changed_hashes,
                                    }),
                                    affected_file_deps,
                                    false,
                                )
                            }
                        }
                    }
                }
                None => {
                    let Ok(snap) = encode_resolver_snapshot_zst_to_temp_file(resolver, staging_dir)
                    else {
                        return (None, GenerationSidecars::default());
                    };
                    (
                        Some(Arc::new(snap)),
                        None,
                        resolution_state.file_index_deps.clone(),
                        true,
                    )
                }
            };

        (
            Some(DeltaGenerationPersist {
                resolver_snapshot_blob: None,
                resolver_patch,
                seam_state_blob,
                limits_json,
                usage_json,
                affected_file_deps,
                full_replace_file_state,
            }),
            GenerationSidecars {
                resolver_snapshot_file,
                ..GenerationSidecars::default()
            },
        )
    }
}

/// Which rows one drain hands the store, and which paths it names as changed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DrainWriteScope {
    /// HEAD unmoved over current payloads: only the batch's own re-reads are
    /// written, under the batch's affected and deleted paths.
    Batch,
    /// HEAD moved over current payloads and the scan found a difference: the
    /// whole re-read tree is written, naming only the paths whose hashes moved
    /// so the store's per-file digest scope stays on.
    Scanned {
        affected: std::collections::BTreeSet<String>,
        deleted: std::collections::BTreeSet<String>,
    },
    /// Stored payloads predate this kernel: nothing stored may be reused.
    Full,
}

/// The paths a whole-tree scan says changed against the previous generation.
///
/// `affected` is every extracted path that is new or whose content hash moved;
/// `deleted` is every previously stored path the scan produced no extraction
/// for — removed, refused, or over the limit now. Deleted must be named: the
/// store carries any prior file that is neither affected nor deleted, so a
/// path left out of both would survive from the checkout HEAD moved away
/// from.
///
/// When both come back empty the hashes agree and only the discovery
/// inventory differed. That is [`DrainWriteScope::Full`], not an empty
/// `Scanned`: the store reads an empty affected set as the full-rewrite
/// signal, and saying so here keeps the two from meaning different things.
fn scanned_write_scope(
    previous: &std::collections::BTreeMap<String, u64>,
    scanned: &[devmap_extract::Extraction],
) -> DrainWriteScope {
    let mut affected = std::collections::BTreeSet::new();
    let mut present = std::collections::HashSet::with_capacity(scanned.len());
    for extraction in scanned {
        present.insert(extraction.file_path.as_str());
        if previous.get(&extraction.file_path) != Some(&extraction.content_hash) {
            affected.insert(extraction.file_path.clone());
        }
    }
    let deleted: std::collections::BTreeSet<String> = previous
        .keys()
        .filter(|path| !present.contains(path.as_str()))
        .cloned()
        .collect();
    if affected.is_empty() && deleted.is_empty() {
        DrainWriteScope::Full
    } else {
        DrainWriteScope::Scanned { affected, deleted }
    }
}

/// One batch of watcher/discovery work, before it is persisted.
#[derive(Debug, Default)]
struct PendingDelta {
    affected: std::collections::BTreeSet<String>,
    deleted: std::collections::BTreeSet<String>,
    fresh: Vec<devmap_extract::Extraction>,
    /// The sources of the files in `fresh` that overran the first-pass parse
    /// budget, by path. See [`Daemon::retry_over_budget`].
    over_budget: std::collections::BTreeMap<String, String>,
    /// Paths this delta could not read because discovery refuses them, each
    /// with the verdict that says why.
    ///
    /// A map from path to `DiscoverySkipReason`'s own `Display`, not a count
    /// and not a bare set: the generation stores one row per refused path, and
    /// the drain's number is `COUNT(*)` over those rows. Keyed by path because
    /// a batch may name one file through several events, and carrying the
    /// reason because `devmap status` names the paths and an operator reading
    /// one has to be able to tell a correct refusal from a broken one.
    refused: std::collections::BTreeMap<String, String>,
    /// Source files this delta found over `MAX_SOURCE_BYTES`, each with its
    /// `DiscoverySkipReason::Oversized` wording.
    ///
    /// A structural skip, decided once by `candidate_kind`'s size and never
    /// retried: no retry shrinks a file. The path's rows are also in
    /// `deleted`, because a cold build of the same tree writes none — the rule
    /// `devmap build` follows — and the verdict lands in the generation's
    /// `over_limit` inventory rather than in `refused`, which it is not.
    over_limit: std::collections::BTreeMap<String, String>,
}

/// Default bounded lifetime for an idle daemon, in seconds.
///
/// Daemons are spawned detached (`start_new_session=True` on the Python side),
/// so every one whose spawning client exited used to outlive its consumer
/// indefinitely — six were found holding stores open across unrelated
/// repositories on one development machine, some running superseded binaries.
/// A generous idle bound retires them; the next client call respawns a fresh
/// one against the current kernel. Set `DEVMAP_MAX_IDLE_SECS=0` for a
/// never-exit daemon.
pub const DEFAULT_MAX_IDLE_SECS: u64 = 1800;

/// Pending rows one drain generation claims.
///
/// K1(h): this was 64, and the cap multiplied whole rebuilds rather than
/// bounding work. Every drain resolves and analyses the *entire* repository —
/// resolution is global by design — and commits one generation, so the cost of
/// a batch is essentially independent of how many paths it carries. Capping at
/// 64 therefore did not make a tick cheaper; it made a 50,000-path event (a
/// branch switch, a `git checkout` of a large tree) take about 780 consecutive
/// full rebuilds, one every two seconds, each writing a generation and pruning
/// the last.
///
/// 8,192 is a bound, not a budget: it exists so a pathological queue cannot
/// make one transaction unboundedly large, and it is far above any realistic
/// single event. Beyond it the queue still drains over consecutive ticks, as
/// before — just 128 times fewer of them.
pub const DEFAULT_DRAIN_BATCH_LIMIT: usize = 8192;

/// How often a daemon that dropped edits retries the sweep that repairs it.
///
/// The repair walks the whole tree, and the condition it is waiting out — a
/// full volume, a read-only mount — clears on human timescales, not on
/// `idle_poll`'s. Thirty seconds is short enough that a cleared condition is
/// noticed within one, and long enough that a store still refusing writes costs
/// one tree walk a minute rather than one per tick.
const RESWEEP_INTERVAL: Duration = Duration::from_secs(30);

/// The sustained disk-write rate the drain loop holds itself to: 4 MiB/s.
///
/// A drain that changes one file still writes a whole generation. Every
/// generation carries its own copy of the node, full-text and literal rows for
/// the entire tree, and the prune that follows deletes the oldest copy, so the
/// bytes a drain writes scale with the *repository*, not with the edit.
/// Measured with the soak's sampler (`rust/tools/soak`, `--daemon`) on a
/// 125-file corpus with a 40 MB store: 43 MB of logical writes per edit cycle
/// of two one-line drains, ~21.5 MB per drain, about half the store each time.
///
/// Nothing bounded how often that happened. The loop drained whenever the
/// queue held anything, so an agent editing a file every second or two drove
/// a store-sized write every second or two, for as long as the session lasted.
/// That is the shape macOS reported: a `devmap` process dirtying 549.76 GB of
/// file-backed memory over 4,281 s (128 MB/s) on a repository whose store is
/// hundreds of megabytes — a few hundred megabytes a drain, a drain every few
/// seconds.
///
/// So the loop now spends a write budget. After a drain it measures what the
/// process wrote and waits `bytes / budget` before the next one; edits that
/// arrive meanwhile wait in the durable queue and are taken together, so a
/// burst of edits becomes one generation instead of one each. 4 MiB/s keeps a
/// daemon under the 6.36 MB/s that macOS's 24-hour disk-writes monitor
/// reports at, and costs nothing on a quiet tree: an idle daemon writes
/// nothing to pay for, and a drain that only restamps pays for kilobytes.
pub const DEFAULT_DRAIN_WRITE_BUDGET: u64 = 4 * 1024 * 1024;

/// The longest one drain's writes can delay the next. A store large enough to
/// earn more than this is still paced to a duty cycle, and the map is never
/// more than this far behind a burst of edits.
const MAX_DRAIN_PAUSE: Duration = Duration::from_secs(120);

/// How long the queue must stay quiet after a drain that did work before the
/// whole-tree freshness walk runs.
///
/// The walk costs a full tree scan (measured at about 2.2 s wall on this
/// repository's 1,868 files under load), and an edit storm drains many times.
/// Every drain re-arms this window, so a storm costs one walk after it ends
/// instead of one per drain. 400 ms sits above the 250 ms poll the watcher
/// consumer wakes on and above the gap between an editor's successive saves,
/// so a burst reads as one, and it is small against the 10 s a consumer
/// is told to allow for a verified verdict. Injectable through
/// [`Daemon::with_freshness_settle`].
pub const DEFAULT_FRESHNESS_SETTLE: Duration = Duration::from_millis(400);

/// Whether a drain stopped because the build was cancelled (the daemon is
/// shutting down) rather than because it failed.
fn is_cancelled_build(error: &anyhow::Error) -> bool {
    error.is::<devmap_extract::BuildCancelled>()
}

/// How long the drain loop waits after a drain that wrote `bytes`, to hold
/// `budget` bytes per second.
fn drain_pause(bytes: u64, budget: u64) -> Duration {
    // Capped before the conversion: `from_secs_f64` panics past `Duration`'s
    // range, and a counter is not a value to trust with a panic.
    let seconds = (bytes as f64 / budget.max(1) as f64).min(MAX_DRAIN_PAUSE.as_secs_f64());
    Duration::from_secs_f64(seconds)
}

/// Whether a stored refusal names something no pass reads any more because an
/// excluded directory holds it.
///
/// The directory rule is asked about the refusal's *parent*, never about the
/// path itself: a refusal is usually a file or a symlink, and a tracked symlink
/// called `build` or `target` is a real coverage gap that the directory rule
/// would otherwise mistake for build output. The path itself counts only when
/// it is a real directory on disk, which is the row an unreadable
/// `CACHEDIR.TAG` leaves for the directory that holds it.
fn refusal_lies_in_excluded_dir(root: &Path, policy: &PathPolicy, rel_path: &str) -> bool {
    let parent_excluded = Path::new(rel_path)
        .parent()
        .and_then(Path::to_str)
        .filter(|parent| !parent.is_empty())
        .is_some_and(|parent| policy.evaluate_dir(parent).is_some());
    parent_excluded
        || (policy.evaluate_dir(rel_path).is_some()
            && std::fs::symlink_metadata(root.join(rel_path))
                .is_ok_and(|metadata| metadata.is_dir()))
}

/// Reclaim free pages, and take out what an earlier extractor stored once the
/// files that were exported from it are written again.
fn vacuum(store: &Store, root: &Path) -> anyhow::Result<devmap_store::VacuumOutcome> {
    Ok(store.vacuum_if_needed_after(&mut || {
        let unrenewed = devmap_query::renew_exports(store, root)
            .map_err(|error| format!("an exported file could not be written again: {error:#}"))?;
        if let Some(note) = unrenewed.note() {
            warn!("{note}");
        }
        Ok(())
    })?)
}

impl Daemon {
    pub fn new(store: Store, root: std::path::PathBuf) -> Self {
        let ipc_path = default_ipc_path_for(&root);
        Self {
            store: Arc::new(store),
            root,
            batch_limit: DEFAULT_DRAIN_BATCH_LIMIT,
            ignore_verdicts: devmap_extract::ignore_verdicts_with,
            parse_budgets: ParseBudgets::default(),
            idle_poll: Duration::from_secs(2),
            ipc_path,
            max_idle: None,
            shutdown: Arc::new(tokio::sync::Notify::new()),
            preinstalled_signals: Arc::new(std::sync::Mutex::new(None)),
            build_cancel: devmap_query::Cancel::new(),
            // `channel`, not `Sender::new`: the workspace declares tokio 1.38
            // as its floor and this half of the API is older than either, so
            // nothing here depends on the lockfile happening to resolve newer.
            // The receiver is dropped immediately — `send_replace` does not
            // care whether anyone is listening, and `subscribe` works either
            // way.
            serving: Arc::new(tokio::sync::watch::channel(false).0),
            store_path: None,
            build_id: None,
            #[cfg(unix)]
            opened_store: None,
            drain_write_budget: DEFAULT_DRAIN_WRITE_BUDGET,
            freshness_settle: DEFAULT_FRESHNESS_SETTLE,
            watch_backlog: WatchBacklog::default(),
            walk_cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            walk_token: Arc::new(std::sync::Mutex::new(None)),
            freshness_walks: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            cache_sync_runner: crate::cache_sync::default_runner(),
            cache_push_debounce: crate::cache_sync::DEFAULT_CACHE_PUSH_DEBOUNCE,
            artifact_token: Arc::new(std::sync::Mutex::new(None)),
            artifact_refreshes: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            lsp_config: None,
            warm_cache: Arc::new(WarmWorkspaceCache::default()),
            ipc_build_enabled: false,
            #[cfg(test)]
            freshness_probe: None,
            #[cfg(test)]
            artifact_probe: None,
            #[cfg(test)]
            connect_time_probe: None,
            #[cfg(test)]
            build_probe: None,
            #[cfg(test)]
            write_meter: None,
        }
    }

    /// Pace the drain loop to `bytes_per_second` of disk writes instead of
    /// [`DEFAULT_DRAIN_WRITE_BUDGET`]. Never below one byte per second: a
    /// zero budget would divide by zero or, read as "unlimited", switch the
    /// pacing off, and this is a bound, not a toggle.
    pub fn with_drain_write_budget(mut self, bytes_per_second: u64) -> Self {
        self.drain_write_budget = bytes_per_second.max(1);
        self
    }

    /// Hold the post-drain freshness walk until the queue has been quiet for
    /// `settle` instead of [`DEFAULT_FRESHNESS_SETTLE`].
    pub fn with_freshness_settle(mut self, settle: Duration) -> Self {
        self.freshness_settle = settle;
        self
    }

    /// Override the warm workspace state memory cap in bytes (0 disables caching).
    pub fn with_warm_state_memory_cap(mut self, memory_cap_bytes: usize) -> Self {
        let mut cfg = self.warm_cache.config();
        cfg.memory_cap_bytes = memory_cap_bytes;
        self.warm_cache = Arc::new(WarmWorkspaceCache::new(cfg));
        self
    }

    /// Override the warm workspace state idle eviction timeout.
    pub fn with_warm_state_idle_timeout(mut self, idle_timeout: Duration) -> Self {
        let mut cfg = self.warm_cache.config();
        cfg.idle_timeout = idle_timeout;
        self.warm_cache = Arc::new(WarmWorkspaceCache::new(cfg));
        self
    }

    /// Inspect the daemon's warm workspace state cache (for telemetry and tests).
    pub fn warm_cache(&self) -> &Arc<WarmWorkspaceCache> {
        &self.warm_cache
    }

    /// Borrow the daemon's underlying SQLite store (for inspection/tests).
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Override the debounce window before pushing a settled generation to the
    /// remote encrypted DevMap cache.
    pub fn with_cache_push_debounce(mut self, debounce: Duration) -> Self {
        self.cache_push_debounce = debounce;
        self
    }

    /// Substitute the cache sync runner (used by tests to verify attach-time
    /// pulls and debounced pushes without hitting a live relay).
    pub fn with_cache_sync_runner(
        mut self,
        runner: Arc<dyn crate::cache_sync::CacheSyncRunner>,
    ) -> Self {
        self.cache_sync_runner = runner;
        self
    }

    /// Whole-tree freshness walks this daemon has started.
    pub fn freshness_walks(&self) -> usize {
        self.freshness_walks
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Settled background artifact refreshes this daemon has started.
    pub fn artifact_refreshes(&self) -> usize {
        self.artifact_refreshes
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Logical bytes this process has written so far, or `None` where the
    /// platform has no counter.
    fn written_bytes(&self) -> Option<u64> {
        #[cfg(test)]
        if let Some(meter) = &self.write_meter {
            return meter();
        }
        dc_proc::diskio::write_counters(std::process::id())
            .ok()
            .map(|counters| counters.logical_bytes)
    }

    /// Use stop-signal streams the caller installed earlier, so a SIGTERM or
    /// SIGINT that arrived during startup (store creation, migration) stops
    /// the daemon as soon as its loop runs instead of being lost.
    pub fn with_shutdown_signals(self, signals: ShutdownSignals) -> Self {
        *self
            .preinstalled_signals
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(signals);
        self
    }

    /// Record the build identifier of the binary hosting this daemon so IPC
    /// handshakes can detect an upgraded CLI and retire the daemon cleanly.
    pub fn with_build_id(mut self, build_id: impl Into<String>) -> Self {
        self.build_id = Some(build_id.into());
        self
    }

    /// Tell the daemon which file its store lives in, so it can notice the file
    /// being deleted or replaced out from under it.
    ///
    /// Passed in rather than read back off the `Store`, which does not expose
    /// the path it was opened from. On Unix the file's device and inode are
    /// recorded here, before [`Self::run_loop`], via [`StoreFileIdentity`].
    /// Recorded on the first tick instead, a replacement that landed before
    /// that tick would be stored as the file this daemon opened.
    pub fn with_store_path(mut self, store_path: std::path::PathBuf) -> Self {
        #[cfg(unix)]
        {
            self.opened_store = std::fs::metadata(&store_path)
                .ok()
                .filter(|metadata| metadata.is_file())
                .map(|metadata| StoreFileIdentity::of(&metadata, &store_path));
        }
        self.store_path = Some(store_path);
        self
    }

    /// Explicitly enable or disable `IpcCommand::Build` handling on the
    /// daemon's local IPC socket (disabled by default).
    pub fn with_ipc_build_enabled(mut self, enabled: bool) -> Self {
        self.ipc_build_enabled = enabled;
        self
    }

    /// End [`Self::run_loop`] the way a signal does: the loop returns, the IPC
    /// task is dropped, and the endpoint's socket and lock are removed before
    /// the call to `run_loop` resolves.
    ///
    /// Shares the path a SIGTERM takes rather than duplicating it, so a test
    /// that exercises this exercises the signal handling too — sending the
    /// process a real signal from inside a test would take down the whole test
    /// binary, and a second cleanup routine that only tests use would be a
    /// second thing to keep correct.
    pub fn request_shutdown(&self) {
        // `notify_one` stores a permit if nobody is waiting yet, so a shutdown
        // requested before the loop reaches its select is not lost.
        self.shutdown.notify_one();
        self.build_cancel.cancel();
        self.stop_walks();
    }

    /// Trip the shutdown flag, any walk in flight, and any artifact refresh in
    /// flight. Shutdown is sticky: work begun afterwards starts already
    /// cancelled.
    fn stop_walks(&self) {
        let token = self.walk_token.lock().unwrap_or_else(|e| e.into_inner());
        let artifact = self
            .artifact_token
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.walk_cancel
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(token) = token.as_ref() {
            token.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        if let Some(token) = artifact.as_ref() {
            token.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Whether the walk in flight has been told to stop, by a drain or a
    /// shutdown. What a test observes instead of the walk's own thread.
    #[cfg(all(test, unix))]
    fn walk_in_flight_cancelled(&self) -> bool {
        let current = self.walk_token.lock().unwrap_or_else(|e| e.into_inner());
        current
            .as_ref()
            .is_some_and(|token| token.load(std::sync::atomic::Ordering::SeqCst))
    }

    /// A fresh cancel token for a walk about to start, pre-tripped when a
    /// shutdown has already been requested.
    fn begin_walk_token(&self) -> Arc<std::sync::atomic::AtomicBool> {
        let mut current = self.walk_token.lock().unwrap_or_else(|e| e.into_inner());
        let token = Arc::new(std::sync::atomic::AtomicBool::new(
            self.walk_cancel.load(std::sync::atomic::Ordering::SeqCst),
        ));
        *current = Some(Arc::clone(&token));
        token
    }

    /// Stop the walk in flight because a drain is about to change the tree it
    /// is comparing. Leaves the shutdown flag alone.
    fn cancel_walk_for_drain(&self) {
        let current = self.walk_token.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(token) = current.as_ref() {
            token.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// A fresh cancel token for a background artifact refresh about to start,
    /// pre-tripped when shutdown has already been requested.
    fn begin_artifact_token(&self) -> Arc<std::sync::atomic::AtomicBool> {
        let mut current = self
            .artifact_token
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let token = Arc::new(std::sync::atomic::AtomicBool::new(
            self.walk_cancel.load(std::sync::atomic::Ordering::SeqCst)
                || self.build_cancel.is_cancelled(),
        ));
        *current = Some(Arc::clone(&token));
        token
    }

    /// Stop the background artifact refresh in flight because a drain is about
    /// to commit a newer generation. Leaves the shutdown flag alone.
    fn cancel_artifact_for_drain(&self) {
        let current = self
            .artifact_token
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(token) = current.as_ref() {
            token.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Resolve once [`Self::run_loop`] has brought this daemon's IPC endpoint
    /// up — the moment a client could connect to it.
    ///
    /// This is the answer to "is the daemon up yet?", and it exists because the
    /// obvious substitute is wrong in two ways that cost a gate its
    /// credibility. Polling for the socket path cannot see a daemon that
    /// *stopped* — a `run_loop` that returned an error, or panicked, before
    /// binding leaves the path missing for exactly the same reason a slow
    /// startup does, so a waiter attributes the failure to the clock and
    /// reports "it did not bind in time" about a daemon that said precisely why
    /// it would never bind. Measured on an idle machine, a stat-poll bounded at
    /// 500 x 20 ms turned `devmap IPC endpoint is already active` into 11.5 s of
    /// waiting and then a timeout message. It also cannot see an endpoint that
    /// came up and was released again between two polls, which every short-idle
    /// daemon in this crate's tests does by design.
    ///
    /// Awaiting this signal answers the first question honestly and the second
    /// by construction — it is latched, so it is answered whether the caller
    /// arrives before the endpoint exists or after it is gone. It is not a
    /// substitute for watching the task: a caller that wants a *bound* wait
    /// still has to race this against the handle `run_loop` is running on,
    /// because a daemon that died before binding never reaches this signal at
    /// all. `serving_or_dead` — in this file's test module for the unit tests,
    /// and in `tests/support/mod.rs` for the integration tests, which cannot
    /// see inside the library — is that race written out.
    pub async fn wait_until_serving(&self) {
        let mut receiver = self.serving.subscribe();
        // Latched, so this exits without waiting when the endpoint already came
        // up — including after it has been released again.
        //
        // `changed` fails only once every sender has dropped, which `&self`
        // holds one against for the whole call. It is stated rather than
        // swallowed because returning as though the endpoint were live is the
        // one answer this must never give.
        while !*receiver.borrow_and_update() {
            receiver
                .changed()
                .await
                .expect("the daemon holding this signal is borrowed for the whole wait");
        }
    }

    /// Latch [`Self::wait_until_serving`]. Called once the endpoint is live.
    fn announce_serving(&self) {
        // `send_replace`, not `send`: `send` reports an error when there are no
        // receivers yet, and "nobody is waiting" is the ordinary case for a
        // daemon nothing is synchronising on.
        self.serving.send_replace(true);
    }

    pub fn with_batch_limit(mut self, batch_limit: usize) -> Self {
        self.batch_limit = batch_limit.max(1);
        self
    }

    /// Ask the drain's ignore verdicts of `source` instead of the kernel.
    #[cfg(test)]
    fn with_ignore_verdicts(mut self, source: DrainVerdictSource) -> Self {
        self.ignore_verdicts = source;
        self
    }

    /// Extract changed files under `budgets` instead of the default ones.
    #[cfg(test)]
    fn with_parse_budgets(mut self, budgets: ParseBudgets) -> Self {
        self.parse_budgets = budgets;
        self
    }

    pub fn with_ipc_path(mut self, ipc_path: std::path::PathBuf) -> Self {
        self.ipc_path = ipc_path;
        self
    }

    pub fn with_idle_poll(mut self, idle_poll: Duration) -> Self {
        self.idle_poll = idle_poll.max(Duration::from_millis(10));
        self
    }

    /// Override the bounded-idle lifetime. `Some(limit)` with a zero limit
    /// disables retirement; `None` defers to `DEVMAP_MAX_IDLE_SECS` and
    /// [`DEFAULT_MAX_IDLE_SECS`].
    pub fn with_max_idle(mut self, max_idle: Option<Duration>) -> Self {
        self.max_idle = Some(max_idle);
        self
    }

    /// Enable opt-in language-server enrichment during live daemon drains with
    /// the given budgets, or disable it with `None` (the default).
    pub fn with_lsp_config(mut self, config: Option<LspEnrichmentConfig>) -> Self {
        self.lsp_config = config;
        self
    }

    fn resolved_max_idle(&self) -> Option<Duration> {
        match self.max_idle {
            Some(explicit) => explicit,
            None => match std::env::var("DEVMAP_MAX_IDLE_SECS") {
                Ok(raw) => match raw.trim().parse::<u64>() {
                    Ok(0) => None,
                    Ok(secs) => Some(Duration::from_secs(secs)),
                    Err(_) => {
                        warn!(
                            "DEVMAP_MAX_IDLE_SECS={raw:?} is not a non-negative integer; \
                             using the default {DEFAULT_MAX_IDLE_SECS}s"
                        );
                        Some(Duration::from_secs(DEFAULT_MAX_IDLE_SECS))
                    }
                },
                Err(_) => Some(Duration::from_secs(DEFAULT_MAX_IDLE_SECS)),
            },
        }
    }

    /// Why this daemon has nothing left to serve, if that is the case.
    ///
    /// A daemon outlives its repository routinely: a test harness builds a map
    /// under a temporary directory, the directory is deleted, and the daemon
    /// keeps running against a store that no longer exists. Measured on one
    /// development machine: **288** live daemons, one per deleted pytest
    /// temporary directory, each waiting out a 30-minute idle bound.
    ///
    /// The idle bound cannot catch this. It bounds *quiet*, and these daemons
    /// are not quiet — the watcher keeps firing on the deletion itself, the
    /// drain keeps failing and rescheduling — they are pointless, which is a
    /// different fact.
    ///
    /// Both halves are checked because either can go alone: `rm -rf` of the
    /// tree takes the store with it, but `rm` of the database leaves a live
    /// tree behind a daemon answering from a deleted inode. A third case is
    /// the path still existing and naming a different file: the store moved
    /// aside and recreated in its place. `path.exists()` is true again, and
    /// the connection this process holds is the file that was moved.
    ///
    /// On Unix that case is [`StoreFileIdentity`], device and inode against
    /// the record from [`Self::with_store_path`]. A write to the same file
    /// does not change it. A full `VACUUM` does rewrite the file, and that
    /// is treated as a replacement too: this process exits and the next
    /// client opens the file now at the path, rather than this one keeping
    /// an identity that no longer matches it. Elsewhere there is no stable
    /// file id, so only absence is checked.
    ///
    /// `None` is returned whenever the question cannot be answered — an
    /// in-memory store has no path — rather than a guess, because a false
    /// positive here retires a daemon that was working.
    fn vanished_reason(&self) -> Option<String> {
        match self.root.canonicalize() {
            Err(error) => {
                return Some(format!(
                    "repository root {:?} can no longer be resolved ({error})",
                    self.root
                ))
            }
            Ok(canonical) if !canonical.is_dir() => {
                return Some(format!(
                    "repository root {:?} is no longer a directory",
                    self.root
                ))
            }
            Ok(_) => {}
        }
        // Not stated (an in-memory store, or a caller that did not say): there
        // is nothing on disk this daemon claims, so there is nothing to check.
        let path = self.store_path.as_ref()?;
        match std::fs::metadata(path) {
            Ok(metadata) if metadata.is_file() => {
                #[cfg(unix)]
                if let Some(opened) = self.opened_store {
                    let current = StoreFileIdentity::of(&metadata, path);
                    if opened != current {
                        return Some(format!(
                            "store {path:?} was replaced by a different file \
                             (opened {opened:?}, now {current:?})"
                        ));
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = metadata;
                }
                None
            }
            // Missing, not a file, or unstatable. `Path::exists` is false in
            // every one of those, which is the check this replaces.
            _ => Some(format!("store {path:?} no longer exists")),
        }
    }

    /// Reconcile the durable generation against disk before serving queries.
    /// Watchers are lossy across downtime and can miss racy edits, so startup
    /// must hash the current source set and enqueue changed, new, and deleted
    /// paths before it can truthfully report a fresh index.
    pub fn reconcile_connect_time(&self) -> anyhow::Result<usize> {
        #[cfg(test)]
        if let Some(probe) = &self.connect_time_probe {
            probe();
        }
        let (sources, discovery) = collect_sources_with_report(&self.root)?;

        let previous: std::collections::BTreeMap<_, _> = self
            .store
            .latest_extractions()?
            .into_iter()
            .map(|extraction| (extraction.file_path, extraction.content_hash))
            .collect();
        let current: std::collections::BTreeMap<_, _> = sources
            .iter()
            .map(|(path, source)| (path.clone(), source_identity(source)))
            .collect();
        let mut pending = std::collections::BTreeSet::new();
        for (path, hash) in &current {
            if previous.get(path) != Some(hash) {
                pending.insert(path.clone());
            }
        }
        for path in previous.keys() {
            if !current.contains_key(path) {
                pending.insert(path.clone());
            }
        }
        // An over-limit file whose verdict the stored generation does not
        // already hold — new at that size, or grown since — is queued once, so
        // the drain records it. The drain applies the same rule this sweep
        // states below and settles it in one attempt; without the queue entry
        // `status` would compare a tree listing the file against a generation
        // that does not, and read stale for as long as the daemon ran.
        let stored_over_limit = self.store.latest_discovery_inventory()?.over_limit;
        for row in devmap_store::over_limit_inventory(&discovery) {
            if !stored_over_limit.contains(&row) {
                pending.insert(row.path);
            }
        }
        for (path, reason) in discovery.skipped_paths {
            match reason {
                DiscoverySkipReason::NonSource | DiscoverySkipReason::ExcludedByPolicy { .. } => {}
                DiscoverySkipReason::EscapesRoot { .. } => {
                    // Refused, and deliberately not queued *as new work* — for
                    // the reason the arm below gives: no retry can bring a path
                    // that leaves the repository back inside it. A path the
                    // stored graph still claims is a different matter, and the
                    // `previous`/`current` difference above has already queued
                    // that one, so the drain can drop its rows exactly as a full
                    // build would. The two sides agree that a path pointing out
                    // of the repository is not this repository's file, and the
                    // refusal is a coverage fact.
                    warn!(
                        "connect-time sweep refused {path:?} ({reason:?}); it resolves outside \
                         the repository root, so it is absent from the graph and is NOT queued"
                    );
                }
                DiscoverySkipReason::LinksToSecret => {
                    warn!("connect-time sweep refused {path:?} ({reason}); it is NOT queued");
                }
                DiscoverySkipReason::Oversized { .. } => {
                    // Never queued as *retryable* work: no retry shrinks a
                    // file. K1(c) found the 30 MB vendored `parser.c` queued
                    // here failing every attempt until it quarantined and held
                    // `is_fresh` at false. The drain now settles an over-limit
                    // path structurally — rows dropped, verdict listed — so the
                    // one queue entry above, for a verdict the generation does
                    // not yet hold, costs one drain and is never retried.
                    info!(
                        "connect-time sweep: {path:?} is over the source size limit ({reason}); \
                         it is absent from the graph and listed as over_limit"
                    );
                }
                DiscoverySkipReason::Unreadable { .. } => {
                    // K1(c): reported as a refusal, not queued as work. The
                    // drain applies the same readability check, so a path
                    // enqueued here fails every attempt until it quarantines.
                    // A file that later becomes readable is picked up by the
                    // watcher event that changes it, or by the next sweep.
                    warn!(
                        "connect-time sweep refused {path:?} ({reason:?}); it is absent from \
                         the graph and is NOT queued — no retry can change the outcome"
                    );
                }
                DiscoverySkipReason::NonUtf8Path => {
                    // A name that cannot be represented as UTF-8 can never be
                    // stored in the pending queue, which is keyed by string.
                    // Skipping it degrades exactly like the CLI build — which
                    // reports the refusal and continues — instead of killing
                    // IPC availability for a repository that is otherwise
                    // perfectly indexable. The refusal is logged loudly so it
                    // cannot pass for complete coverage.
                    warn!(
                        "connect-time sweep skipped unrepresentable non-UTF-8 source path {path:?}"
                    );
                }
            }
        }
        let pending: Vec<_> = pending.into_iter().collect();
        // K1(a): one canonical spelling. `collect_sources_with_report` already
        // yields repo-relative paths, so this is a no-op for well-formed input
        // — and that is the point: the *same* call the watcher callback makes,
        // so the two producers can no longer write two spellings of one file.
        let report = self
            .store
            .enqueue_pending_paths_under_root(&self.root, &pending)?;
        for (path, reason) in &report.refused {
            warn!("connect-time sweep refused pending path {path:?}: {reason}");
        }
        Ok(report.enqueued.len())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn collect_pending_path(
        &self,
        root: &std::path::Path,
        previous: &[devmap_extract::Extraction],
        pending: &str,
    ) -> anyhow::Result<PendingDelta> {
        let policy = PathPolicy::for_root(root);
        let verdicts = DrainVerdicts::none(self.ignore_verdicts);
        let previous_paths: Vec<&str> = previous.iter().map(|e| e.file_path.as_str()).collect();
        self.collect_pending_path_with_policy(
            root,
            &previous_paths,
            pending,
            &policy,
            &verdicts,
            &read_stable_source,
        )
    }

    /// [`Self::collect_pending_path`] with the source read injected.
    ///
    /// The seam exists so a test can make the file vanish *between* the
    /// existence check and the read — the window this function has to survive
    /// and the one no test can schedule from the outside. Same reason
    /// [`read_stable_source_with`] has one.
    #[cfg_attr(not(test), allow(dead_code))]
    fn collect_pending_path_with(
        &self,
        root: &std::path::Path,
        previous: &[devmap_extract::Extraction],
        pending: &str,
        read_source: &dyn Fn(&std::path::Path, &str) -> anyhow::Result<String>,
    ) -> anyhow::Result<PendingDelta> {
        let policy = PathPolicy::for_root(root);
        let verdicts = DrainVerdicts::none(self.ignore_verdicts);
        let previous_paths: Vec<&str> = previous.iter().map(|e| e.file_path.as_str()).collect();
        self.collect_pending_path_with_policy(
            root,
            &previous_paths,
            pending,
            &policy,
            &verdicts,
            read_source,
        )
    }

    /// The path a queue entry names, under the canonical `root`, or why it
    /// names none: a parent traversal, or a place outside the root.
    fn pending_candidate(
        &self,
        root: &std::path::Path,
        pending: &str,
    ) -> anyhow::Result<std::path::PathBuf> {
        let raw = std::path::Path::new(pending);
        if raw
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
        {
            anyhow::bail!("pending path contains parent traversal: {pending:?}");
        }
        let candidate = if raw.is_absolute() {
            if let Ok(relative) = raw.strip_prefix(&self.root) {
                root.join(relative)
            } else {
                raw.to_path_buf()
            }
        } else {
            root.join(raw)
        };
        if !candidate.starts_with(root) {
            anyhow::bail!(
                "pending path escapes daemon root: {:?} is outside {:?}",
                candidate,
                root
            );
        }
        Ok(candidate)
    }

    fn collect_pending_path_with_policy(
        &self,
        root: &std::path::Path,
        previous_paths: &[&str],
        pending: &str,
        policy: &PathPolicy,
        verdicts: &DrainVerdicts,
        read_source: &dyn Fn(&std::path::Path, &str) -> anyhow::Result<String>,
    ) -> anyhow::Result<PendingDelta> {
        let candidate = self.pending_candidate(root, pending)?;

        // The key this name is stored under, decided before anything else, as
        // the cold walk decides it. A pending entry is a `&str`, so the name is
        // UTF-8, and it is inside the root (checked above); what can still be
        // refused is a name no key spells without colliding — `src/a\b.py` on
        // Unix — and that is answered, not retried.
        let relative = match stored_path(root, &candidate)? {
            StoredKey::Key(key) => key,
            StoredKey::Refused { name, reason } => {
                return refused_name_delta(&candidate, name, reason, policy);
            }
        };
        let mut delta = PendingDelta::default();
        // What the cold walk makes of this path, at the one owner
        // (`devmap_extract::candidate_kind`). Asked before `is_dir()`, which
        // follows a link and would send a symlinked directory down the
        // subtree-expansion branch that discovery itself never descends.
        match devmap_extract::candidate_kind(root, &candidate) {
            // Refused: a link out of the repository, or one whose target will
            // not resolve to say either way. `devmap build` writes no rows for
            // such a path, so the drain has to reach the same state. It used to
            // `bail!` here instead, which charges the path a retry, quarantines
            // it after five — and leaves the rows the build path had already
            // stopped writing in the generation, so the graph went on claiming
            // symbols for a file outside the repository.
            devmap_extract::CandidateKind::Refused(reason) => {
                warn!(
                    "changed source {relative:?} is {reason}; removing its rows, as a \
                     full build of this tree would, and charging the refusal to coverage"
                );
                delta.affected.insert(relative.clone());
                delta.deleted.insert(relative.clone());
                delta.refused.insert(relative, reason.to_string());
                return Ok(delta);
            }
            // A link to a directory inside the repository. The walk does not
            // descend one, and the files under the target are queued under
            // their own names, so nothing is extracted here — expanding it
            // would put the same bytes in the graph twice. What a full build
            // of this tree holds at the link's path, and under it, is no rows
            // at all, so any the stored graph has there — a file the link
            // replaced, or a real directory it replaced — are deleted, by the
            // same rule the Refused and over-limit arms apply. Naming the path
            // affected with no extraction and no deletion is what the store
            // refuses as a silent drop. The same holds for any other name a full
            // build has no rows under.
            devmap_extract::CandidateKind::LinkedDirectory
            | devmap_extract::CandidateKind::NotUnderThisName => {
                let under = format!("{relative}/");
                for prev_path in previous_paths {
                    if prev_path.starts_with(&under) {
                        delta.affected.insert((*prev_path).to_string());
                        delta.deleted.insert((*prev_path).to_string());
                    }
                }
                delta.affected.insert(relative.clone());
                delta.deleted.insert(relative);
                return Ok(delta);
            }
            // Over the size limit: a structural skip, by the same rule the
            // connect-time sweep and the cold walk apply. This used to fall
            // through to `read_stable_source`, which bailed with an ordinary
            // retryable error — so one regenerated 1.7 MB client was retried
            // at 1, 2, 4, 8 and 16 seconds, quarantined, and held `is_fresh`
            // at false until somebody ran `devmap repair --pending`, while the
            // CLI build of the same tree dropped the rows and called itself
            // fresh. Both now drop the rows and list the file.
            devmap_extract::CandidateKind::File { bytes } if bytes > MAX_SOURCE_BYTES => {
                let reason = DiscoverySkipReason::Oversized {
                    bytes,
                    limit: MAX_SOURCE_BYTES,
                };
                info!(
                    "changed source {relative:?} is skipped: {reason}; removing its rows, as a \
                     full build of this tree would, and listing it as over the limit"
                );
                delta.affected.insert(relative.clone());
                delta.deleted.insert(relative.clone());
                delta.over_limit.insert(relative, reason.to_string());
                return Ok(delta);
            }
            devmap_extract::CandidateKind::File { .. }
            | devmap_extract::CandidateKind::Directory
            | devmap_extract::CandidateKind::Other
            | devmap_extract::CandidateKind::Absent
            | devmap_extract::CandidateKind::Undecidable(_) => {}
        }
        if candidate.is_dir() {
            let canonical = candidate.canonicalize()?;
            if !canonical.starts_with(root) {
                anyhow::bail!("watched directory resolves outside daemon root: {canonical:?}");
            }
            // The expansion below walks from inside this directory, and a walk
            // never matches its own root against the rules: an ignored
            // directory removed and recreated (`rm -rf build && mkdir build`)
            // had its removal queued, its recreation dropped as ignored, and
            // then every file under it indexed here. So the directory meets the
            // same check a queued file does, first.
            match verdicts
                .ignored(root, &candidate, true, &canonical)
                .map_err(|error| {
                    error.context(format!(
                        "cannot evaluate the ignore rules for queued directory {relative:?}"
                    ))
                })? {
                Some(false) => {}
                Some(true) => {
                    info!(
                        "queued directory {relative:?} is excluded by the ignore rules; \
                         reconciling everything under it as removed, as a full build of \
                         this tree would, rather than indexing it"
                    );
                    let under = format!("{relative}/");
                    for prev_path in previous_paths {
                        if prev_path.starts_with(&under) {
                            delta.affected.insert((*prev_path).to_string());
                            delta.deleted.insert((*prev_path).to_string());
                        }
                    }
                    return Ok(delta);
                }
                None => {
                    warn!(
                        "queued directory {relative:?} kept moving through every ignore check; \
                         leaving the rows under it as they were rather than expanding it"
                    );
                    return Ok(delta);
                }
            }
            // The canonical spelling can differ from the queued one through a
            // linked component, so its name is asked again, by the same rule.
            let directory_prefix = match stored_path(root, &canonical)? {
                StoredKey::Key(key) => key,
                StoredKey::Refused { name, reason } => {
                    return refused_name_delta(&canonical, name, reason, policy);
                }
            };
            let prefix = if directory_prefix.is_empty() {
                String::new()
            } else {
                format!("{directory_prefix}/")
            };
            // Discovery reports paths relative to the changed directory;
            // stored rows are relative to the daemon root. Map through the same
            // prefix the sources below use, or the deletion guard misses them.
            let at_root = |path: &str| format!("{prefix}{path}");
            // The walk took the changed directory for the root, so for a link it
            // knew neither where the repository ends nor the names in full. Each
            // file, and each link it refused, is judged again as a build does.
            let (walked, mut discovery) = collect_sources_with_report(&canonical)?;
            let mut sources = Vec::with_capacity(walked.len());
            let (again, mut skipped): (Vec<_>, Vec<_>) = discovery
                .skipped_paths
                .into_iter()
                .partition(|(_, reason)| reason.is_containment_refusal());
            let read = walked
                .into_iter()
                .map(|(path, source)| (path, Some(source)));
            for (path, source) in read.chain(again.into_iter().map(|(path, _)| (path, None))) {
                match devmap_extract::candidate_kind(root, &root.join(at_root(&path))) {
                    devmap_extract::CandidateKind::Refused(reason) => skipped.push((path, reason)),
                    devmap_extract::CandidateKind::File { bytes } if bytes > MAX_SOURCE_BYTES => {
                        let limit = MAX_SOURCE_BYTES;
                        skipped.push((path, DiscoverySkipReason::Oversized { bytes, limit }));
                    }
                    devmap_extract::CandidateKind::File { .. } => {
                        let source = source.map_or_else(
                            || devmap_extract::read_listed_source(root, &at_root(&path)),
                            Ok,
                        );
                        match source {
                            Ok(source) => sources.push((path, source)),
                            Err(error) => {
                                let reason = error.to_string();
                                skipped.push((path, DiscoverySkipReason::Unreadable { reason }));
                            }
                        }
                    }
                    devmap_extract::CandidateKind::Undecidable(reason) => {
                        skipped.push((path, DiscoverySkipReason::Unreadable { reason }));
                    }
                    devmap_extract::CandidateKind::Directory
                    | devmap_extract::CandidateKind::LinkedDirectory
                    | devmap_extract::CandidateKind::NotUnderThisName
                    | devmap_extract::CandidateKind::Other
                    | devmap_extract::CandidateKind::Absent => {}
                }
            }
            discovery.skipped_paths = skipped;
            // Discovery refusals inside a changed directory degrade to
            // skipping that one path. Bailing the whole batch made a single
            // poison file permanently block its directory — the watcher then
            // retried with backoff forever. Naively dropping the bail would
            // have been worse: the refusal must not look like a deletion, and
            // the file still exists, so its stored row is kept untouched (it
            // stays at the last good extraction until it becomes readable
            // again).
            //
            // Which skips count is `DiscoverySkipReason::is_refusal`, through
            // `DiscoveryReport::refusals`, and nowhere else. Spelled here as
            // `!matches!(reason, NonSource)` it was a second copy of the rule
            // the CLI's build path reads from the owner — and a wildcard copy
            // at that, so a skip reason added later would silently default to
            // "not a refusal" on this path while the CLI stopped compiling
            // until someone chose a side.
            for (path, reason) in discovery.refusals() {
                warn!("refused source {path:?} in changed directory {canonical:?}: {reason:?}");
            }
            delta.refused.extend(
                discovery
                    .refusals()
                    .map(|(path, reason)| (at_root(path), reason.to_string())),
            );
            // Over-limit files under the directory are neither sources nor
            // refusals: the loop below drops any rows they had, exactly as the
            // single-file branch does, and they are listed here.
            delta.over_limit.extend(
                devmap_store::over_limit_inventory(&discovery)
                    .into_iter()
                    .map(|row| (at_root(&row.path), row.reason)),
            );
            // Only the refusals that are about *this attempt* keep their rows.
            // A containment refusal says the path is not the repository's, and
            // a full build of the same tree writes nothing for it — so keeping
            // its rows here is the drain disagreeing with the build path about
            // where the repository ends. `is_containment_refusal` draws that
            // line once, beside the enum it is about.
            let refused: std::collections::BTreeSet<String> = discovery
                .refusals()
                .filter(|(_, reason)| !reason.is_containment_refusal())
                .map(|(path, _)| at_root(path))
                .collect();
            let mut live_under_directory = std::collections::BTreeSet::new();
            for (relative_to_directory, source) in sources {
                let path = if prefix.is_empty() {
                    relative_to_directory
                } else {
                    format!("{prefix}{relative_to_directory}")
                };
                live_under_directory.insert(path.clone());
                delta.affected.insert(path.clone());
                self.extract_first_pass(path, source, &mut delta.fresh, &mut delta.over_budget);
            }
            for prev_path in previous_paths {
                if (prefix.is_empty() || prev_path.starts_with(&prefix))
                    && !live_under_directory.contains(*prev_path)
                    && !refused.contains(*prev_path)
                {
                    delta.affected.insert((*prev_path).to_string());
                    delta.deleted.insert((*prev_path).to_string());
                }
            }
            return Ok(delta);
        }

        delta.affected.insert(relative.clone());
        // `Path::exists()` collapses *every* stat failure into `false`, not
        // just "no such file": a symlink loop (`ELOOP`), a parent that lost
        // `+x` (`EACCES`), a stale handle on a network mount. Each of those is
        // a question that could not be answered, and this branch answers with a
        // **deletion** — which drops the file's rows out of the generation. A
        // wrongly-kept row is merely stale; a wrongly-dropped one is a symbol
        // the dead-code pass is then free to call unreferenced. So only the
        // errors that actually mean "not there" may reconcile as a deletion,
        // and the rest are failures the queue retries and then quarantines,
        // which is where an unresolvable path is supposed to become visible.
        match std::fs::metadata(&candidate) {
            Ok(_) => {}
            Err(error) if path_is_absent(&error) => {
                delta.deleted.insert(relative);
                return Ok(delta);
            }
            Err(error) => {
                return Err(anyhow::Error::new(error).context(format!(
                    "cannot determine whether changed source {relative:?} still exists"
                )));
            }
        }
        // Everything from here down races an ordinary create-then-delete: the
        // existence check above is a stat, and the canonicalize, the stat inside
        // the stable read and the read itself are three more syscalls after it.
        // A file that goes away in any of those windows used to come back as a
        // *failure*, which charges the path a retry attempt — five of them and
        // the store quarantines it permanently. Editors writing scratch files,
        // a build emitting and removing intermediates, `git checkout` churn:
        // all of them are this, and none of them is an error. A path that is
        // gone is a deletion, which is the answer the absence branch above
        // already gives; losing a race to reach it must not change the answer.
        let vanished = |error: anyhow::Error| -> anyhow::Result<PendingDelta> {
            if !vanished_under_the_reader(&error) {
                return Err(error);
            }
            let mut delta = PendingDelta::default();
            delta.affected.insert(relative.clone());
            delta.deleted.insert(relative.clone());
            info!(
                "changed source {relative:?} was removed while it was being read; \
                 reconciling it as a deletion rather than charging a retry: {error}"
            );
            Ok(delta)
        };
        let canonical = match candidate.canonicalize() {
            Ok(canonical) => canonical,
            Err(error) => return vanished(error.into()),
        };
        if !canonical.starts_with(root) {
            anyhow::bail!("watched file resolves outside daemon root: {canonical:?}");
        }
        // Redirected since it was classified above. The next attempt sees that.
        if devmap_extract::hides_a_secret_file(root, &canonical, std::path::Path::new(&relative)) {
            anyhow::bail!("changed source {relative:?} became a link to a secret file");
        }
        // Same rule as the existence check above: `is_file()` is another stat,
        // and swallowing its failure into `false` turns "I could not look" into
        // "not a regular file, drop its rows".
        let metadata = match std::fs::metadata(&canonical) {
            Ok(metadata) => metadata,
            Err(error) => return vanished(anyhow::Error::new(error)),
        };
        if !metadata.is_file() || !policy.evaluate(&relative).is_indexable() {
            delta.deleted.insert(relative);
            return Ok(delta);
        }
        match verdicts
            .ignored(root, &candidate, false, &canonical)
            .map_err(|error| {
                error.context(format!(
                    "cannot evaluate the ignore rules for queued {relative:?}"
                ))
            })? {
            Some(false) => {}
            Some(true) => {
                info!(
                    "queued source {relative:?} is excluded by the ignore rules; reconciling it \
                     as removed, as a full build of this tree would, rather than indexing it"
                );
                delta.deleted.insert(relative);
                return Ok(delta);
            }
            None => {
                warn!(
                    "queued source {relative:?} kept moving through every ignore check, even \
                     reading changes beside it as churn; leaving its rows as they were rather \
                     than indexing what is most likely an ignored file"
                );
                return Ok(PendingDelta::default());
            }
        }
        let source = match read_source(&canonical, &relative) {
            Ok(source) => source,
            Err(error) => return vanished(error),
        };
        self.extract_first_pass(relative, source, &mut delta.fresh, &mut delta.over_budget);
        Ok(delta)
    }

    /// Extract one changed file into `fresh` under the first-pass budget. A
    /// file that overruns it also leaves its source in `over_budget`, for
    /// [`Self::retry_over_budget`].
    fn extract_first_pass(
        &self,
        path: String,
        source: String,
        fresh: &mut Vec<devmap_extract::Extraction>,
        over_budget: &mut std::collections::BTreeMap<String, String>,
    ) {
        let extraction = extract_file_with_budget(&path, &source, self.parse_budgets.first_pass);
        if extraction.is_budget_refusal() {
            over_budget.insert(path, source);
        }
        fresh.push(extraction);
    }

    /// Extract again, under the retry budget, every file the first pass refused
    /// for time, as a build does.
    ///
    /// The budget is wall-clock, so a stalled host refuses a file of any size.
    /// Such a refusal carries the file's real content hash and none of its
    /// symbols, and the drain that stores it acknowledges the edit: nothing
    /// would read the file again until its content changed.
    fn retry_over_budget(
        &self,
        sources: &std::collections::BTreeMap<String, String>,
        fresh: &mut [devmap_extract::Extraction],
    ) -> anyhow::Result<()> {
        if sources.is_empty() {
            return Ok(());
        }
        // The retry pairs each file with its extraction by position, so the
        // refused ones are brought to the front, in the order of `files`.
        let mut files = Vec::with_capacity(sources.len());
        for index in 0..fresh.len() {
            let Some((path, source)) = sources.get_key_value(&fresh[index].file_path) else {
                continue;
            };
            fresh.swap(files.len(), index);
            files.push(devmap_extract::FileRef { path, source });
        }
        let refused = files.len();
        let report = devmap_extract::retry_budget_refusals(
            &files,
            &mut fresh[..refused],
            None,
            self.parse_budgets,
            Some(self.build_cancel.flag()),
        );
        if report.was_cancelled() {
            return Err(anyhow::Error::new(devmap_extract::BuildCancelled));
        }
        // Back in the callers' order.
        fresh.sort_by(|left, right| left.file_path.cmp(&right.file_path));
        info!(
            "{} changed file(s) overran the parse budget; {} parsed on the retry",
            report.first_pass_refused, report.recovered
        );
        if report.still_refused_total > 0 {
            warn!(
                "{} changed file(s) overran the retry budget too and have no symbols in the \
                 index (`devmap status` lists them as budget_refused), including {:?}",
                report.still_refused_total,
                &report.still_refused[..report.still_refused.len().min(DRAIN_FAILURE_SAMPLE)]
            );
        }
        Ok(())
    }

    /// The git HEAD one drain builds against, read exactly once. (B5)
    ///
    /// Both facts the drain needs about HEAD come out of a *single* reading,
    /// because they are two uses of one observation and the old code took two:
    ///
    /// - `moved` decided whether the rows in the last generation may be carried
    ///   forward, from `current_git_head` called near the top of the drain;
    /// - `sha` stamped the generation about to be written, from a *second*
    ///   `current_git_head` called after extraction, resolution and analysis —
    ///   seconds later on any real repository.
    ///
    /// A checkout landing between the two made the drain decide "HEAD has not
    /// moved, carry the rows forward" and then stamp the result with the HEAD
    /// it had moved to. That stamp is what made the damage permanent rather
    /// than transient: the very next drain compares the current HEAD against
    /// the one just stored, finds them equal, and carries forward again. The
    /// rebuild the checkout called for is never run, by a check reading its own
    /// mistake back as proof that nothing happened.
    ///
    /// `moved` is also no longer gated on a git-HEAD sentinel being in the same
    /// claimed batch. The sentinel is what *wakes* the daemon when only `.git`
    /// changed; it is not evidence, and requiring it meant an ordinary file
    /// event drained at a moved HEAD took the carry-forward path — then stamped
    /// the new HEAD and suppressed the sentinel's own rebuild one batch later.
    /// Comparing unconditionally costs nothing: the drain has to read HEAD for
    /// the stamp regardless, and this is that same read.
    ///
    /// Fails *safe*, not quiet. A stored `head_sha` that cannot be read answers
    /// `moved`, forcing a full rebuild: a redundant one costs time while a
    /// skipped one costs correctness. An unreadable *current* HEAD is folded
    /// into the stamp instead, for the reason stated at the comparison below.
    fn head_for_drain(
        &self,
        root: &std::path::Path,
        read_head: &dyn Fn(&std::path::Path) -> anyhow::Result<String>,
    ) -> DrainHead {
        // `"unavailable"` is what this kernel stamps when HEAD cannot be read —
        // `devmap build` uses the same spelling, and
        // `latest_generation_head_sha` documents that it comes back verbatim
        // rather than as "never built".
        let sha = match read_head(root) {
            Ok(sha) => sha,
            Err(error) => {
                warn!("cannot read git HEAD for {root:?}: {error}");
                devmap_store::UNAVAILABLE_HEAD.to_string()
            }
        };
        // Compared against the *stamp*, not against the raw reading. The two
        // differ in exactly one case and it matters: outside a git repository
        // every reading fails, so treating an unreadable HEAD as "moved" made
        // every drain in such a tree a full re-extraction, for ever. Comparing
        // stamps makes the rule self-consistent — this drain stores `sha`, so
        // the next one finds them equal and stops — while keeping every real
        // move loud: a stored `abc123` against an unreadable HEAD still differs
        // from `"unavailable"` and still rebuilds.
        //
        // The residual: a checkout that moves while HEAD stays unreadable is
        // not noticed *by this check*. It is not lost — the connect-time sweep
        // content-hashes the whole tree and the watcher sees the files a
        // checkout rewrites — only the shortcut is. Weighed against a daemon
        // that re-extracts the entire repository on every batch, which is what
        // the alternative actually did.
        let moved = match self.store.latest_generation_head_sha() {
            // No generation yet: nothing to invalidate.
            Ok(None) => false,
            Ok(Some(stored)) => sha != stored,
            Err(error) => {
                warn!("cannot read the stored head_sha, assuming HEAD moved: {error}");
                true
            }
        };
        DrainHead { sha, moved }
    }

    /// Process up to `batch_limit` claimed paths. Only claimed files are read
    /// from disk; unchanged extraction payloads come from the durable generation.
    /// Attempts are recorded before work starts, and paths are acknowledged only
    /// after extraction, resolution, analysis, and persistence all succeed.
    pub fn drain_pending_batch(&self) -> anyhow::Result<usize> {
        self.drain_pending_batch_with_head(&current_git_head)
    }

    /// [`Self::drain_pending_batch`] with the HEAD reading injected.
    ///
    /// The seam exists for the same reason [`read_stable_source_with`]'s does:
    /// the property under test is *when* the kernel looks at something that
    /// another process is free to change, and a test cannot schedule a `git
    /// checkout` into the middle of a resolve. With the reading injected it can
    /// hand back a different answer on a second call and assert there is no
    /// second call.
    fn drain_pending_batch_with_head(
        &self,
        read_head: &dyn Fn(&std::path::Path) -> anyhow::Result<String>,
    ) -> anyhow::Result<usize> {
        // Idle ticks must not create or rewrite `devmap.sqlite.writer.lock`
        // inside the watched tree or open a write transaction when there is no
        // claimable work. When work is present we acquire the writer lock and
        // re-claim below so a racing `devmap build` cannot invalidate our base.
        let unlocked_claims = self.store.claim_pending_batch(self.batch_limit)?;
        if unlocked_claims.is_empty() {
            return Ok(0);
        }
        let root = self.root.canonicalize().map_err(|error| {
            anyhow::anyhow!("cannot canonicalize daemon root {:?}: {error}", self.root)
        })?;
        // The ignore check every queued path meets is a question about the
        // tree, not the store, so it is answered here, before the writer lock,
        // which is then held for the store's reads and writes alone. Answered
        // for the whole batch at once: one walk lists each directory the batch
        // touches once, where a check per path walked from the root per path
        // (about 1.8 ms each on this repository's shape, all of it under the
        // lock). That puts the lock wait and the rest of the batch between a
        // path's check and its read, which used to be adjacent, so an answer is
        // used under the lock only while what it was about still holds (see
        // `DrainVerdicts`): a path with nothing at it is not asked about here;
        // the rule and boundary files are stamped again once the lock is held,
        // and a change sends the whole batch back to be asked under it; a path
        // whose type or resolution changed, or that was queued again since this
        // read of the queue, is asked on its own where the drain reaches it. A
        // rule edited after the stamps are taken again, during the drain itself,
        // is healed by the whole-tree rescan the watcher queues for every rule
        // edit.
        let candidates: Vec<std::path::PathBuf> = unlocked_claims
            .iter()
            .filter(|claim| claim.path != crate::watcher::GIT_HEAD_SENTINEL)
            .filter_map(|claim| self.pending_candidate(&root, &claim.path).ok())
            .collect();
        let asked_for: std::collections::HashMap<String, devmap_store::PendingClaim> =
            unlocked_claims
                .into_iter()
                .map(|claim| (claim.path.clone(), claim))
                .collect();
        let verdicts = DrainVerdicts::for_paths(self.ignore_verdicts, &root, &candidates);
        // Serialize the complete read/compute/publish cycle. Taking this only
        // at persistence lets a competing build replace the base generation
        // after this drain has read it, invalidating its carry-forward.
        let _writer = self.store.lock_writer(Store::WRITER_LOCK_WAIT)?;
        let mut verdicts = if verdicts.rules_unchanged() {
            verdicts
        } else {
            info!(
                "an ignore rule or repository boundary changed while this drain waited for \
                 the writer lock; asking the batch's ignore verdicts again under it"
            );
            DrainVerdicts::for_paths(self.ignore_verdicts, &root, &candidates)
        };
        if let Some(previous) = self.store.bind_repo_root(&self.root)? {
            info!(
                "store rebound from {previous:?}, which no longer exists, to {}",
                self.root.display()
            );
        }
        let claims = self.store.claim_pending_batch(self.batch_limit)?;
        if claims.is_empty() {
            return Ok(0);
        }
        // An answer belongs to the queue entry it was worked out for. A claim
        // here that is not the one read before the lock is a newer event for
        // the path; acknowledging it on the older answer — an undecided one
        // leaves the rows untouched — would lose that event for good.
        for claim in &claims {
            if asked_for.get(&claim.path) != Some(claim) {
                if let Ok(candidate) = self.pending_candidate(&root, &claim.path) {
                    verdicts.forget(&candidate);
                }
            }
        }
        drop(asked_for);
        if crate::diag::enabled() {
            crate::diag::event(
                "t3_claimed",
                &format!(
                    "{:?}",
                    claims.iter().map(|c| c.path.clone()).collect::<Vec<_>>()
                ),
            );
        }
        let batch: Vec<String> = claims.iter().map(|claim| claim.path.clone()).collect();
        // Timed from the moment real work starts, so the history row reflects
        // incremental resync cost rather than idle polling.
        let resync_started = std::time::Instant::now();
        // K1(d): attempts are charged *after* the per-path loop, and only to
        // the paths that actually failed. Bumping the whole batch up front made
        // every path share one fate: any failure in a later, batch-wide step —
        // a persist, a prune — returned before the acknowledgement below, so
        // all 64 claimed paths carried an attempt they had not earned. Five
        // such failures quarantined the entire batch, which is precisely the
        // count of permanently stuck rows measured on this repository's store.

        let prev_gen_id = self.store.latest_generation_id()?;
        let mut warm_entry = prev_gen_id.and_then(|gid| self.warm_cache.take_matching(&root, gid));
        let warm_cache_hit = warm_entry.is_some();
        let previous_hashes = if prev_gen_id.is_some() {
            self.store.latest_file_hashes()?
        } else {
            std::collections::BTreeMap::new()
        };
        let previous_paths: Vec<&str> = previous_hashes.keys().map(String::as_str).collect();
        let mut affected = std::collections::BTreeSet::new();
        let mut deleted = std::collections::BTreeSet::new();
        // Paths this batch met and discovery refused, with their verdicts. A
        // map, so a file named by several events in one batch is one refusal.
        let mut refused: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();
        // And the ones it found over the size limit — a separate inventory.
        let mut over_limit: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();
        // Keyed by path, because two queue entries can cover one file: a
        // directory and a file inside it arrive together in a single watcher
        // batch, and a whole-tree rescan sits beside whatever per-path events
        // survived the drop that caused it. The store refuses a generation
        // whose input names a path twice, so an overlapping batch used to fail
        // on every retry — backing off to 64 s while `pending_count` stayed
        // non-zero — until the paths quarantined. Both entries describe the
        // same file on disk, so the later read simply wins.
        let mut fresh: std::collections::BTreeMap<String, devmap_extract::Extraction> =
            std::collections::BTreeMap::new();

        let mut over_budget: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();

        let mut succeeded: Vec<devmap_store::PendingClaim> = Vec::new();
        let mut failed: Vec<String> = Vec::new();
        let mut failures = Vec::new();
        // Indexed once rather than scanned per path. `claims` is bounded by
        // `batch_limit` (8192) and `claim_of` runs once per path in it, so the
        // linear `find` this replaces made the lookup step itself O(batch) and
        // the drain O(batch²) — a stride is not a bound when one step is not.
        // The constant was raised from 64 to 8,192 precisely so that large
        // batches become normal, which is what turned the scan from a cost into
        // a bound nobody was holding.
        //
        // The map is *exactly* equivalent to the scan, not merely faster:
        // `pending_paths.path` is the table's conflict target, so a claim set
        // holds each path once — same claim for every path, same panic on a
        // path that came from no claim. Measured, rustc -O: batch 1024
        // 898.8 us -> 45.5 us; 4096 16.18 ms -> 286.3 us; 8192 (the real bound)
        // 62.35 ms -> 348.6 us.
        let claim_of: std::collections::HashMap<&str, &devmap_store::PendingClaim> = claims
            .iter()
            .map(|claim| (claim.path.as_str(), claim))
            .collect();
        let claim_of = |path: &str| {
            claim_of
                .get(path)
                .map(|claim| (*claim).clone())
                .expect("every batch path came from a claim")
        };
        // B5: git moved HEAD or a ref. Not a file to extract — a statement that
        // the generation may describe a tree that no longer exists. Consumed
        // here so `collect_pending_path` never sees a path that is not one, and
        // acknowledged either way so it cannot be redelivered forever.
        let head_event = batch
            .iter()
            .any(|pending| pending == crate::watcher::GIT_HEAD_SENTINEL);
        let policy = PathPolicy::for_root(&root);
        let policy_rule_set = policy.rule_set_stamp();
        let head = self.head_for_drain(&root, read_head);
        let head_moved = head.moved;
        if head_event {
            succeeded.push(claim_of(crate::watcher::GIT_HEAD_SENTINEL));
        }
        for pending in &batch {
            if pending == crate::watcher::GIT_HEAD_SENTINEL {
                continue;
            }
            match self.collect_pending_path_with_policy(
                &root,
                &previous_paths,
                pending,
                &policy,
                &verdicts,
                &read_stable_source,
            ) {
                Ok(delta) => {
                    affected.extend(delta.affected);
                    deleted.extend(delta.deleted);
                    refused.extend(delta.refused);
                    over_limit.extend(delta.over_limit);
                    for extraction in delta.fresh {
                        over_budget.remove(&extraction.file_path);
                        fresh.insert(extraction.file_path.clone(), extraction);
                    }
                    over_budget.extend(delta.over_budget);
                    succeeded.push(claim_of(pending));
                }
                Err(error) => {
                    warn!("pending path {pending:?} failed in isolation: {error}");
                    failed.push(pending.clone());
                    // A sample, kept at a fixed size. The batch is bounded at
                    // `batch_limit` (8192) and every entry here carries a whole
                    // rendered error, so accumulating one per path built an
                    // error message whose length was a function of how badly
                    // the batch went — megabytes into a single `warn!` line,
                    // re-emitted on every retry. `failed.len()` is the honest
                    // total and is reported beside the sample.
                    if failures.len() < DRAIN_FAILURE_SAMPLE {
                        failures.push(format!("{pending}: {error}"));
                    }
                }
            }
        }

        // Charge the attempt now, to the paths that earned it, before any
        // batch-wide step can fail and take the whole batch down with it.
        if !failed.is_empty() {
            self.store.bump_pending_attempts(
                &failed.iter().map(|path| claim_of(path)).collect::<Vec<_>>(),
            )?;
        }

        if succeeded.is_empty() {
            // Both numbers, never just the sample. `StoreStatus::degraded_reason`
            // reports quarantined paths the same way and for the same reason: a
            // list that stops at five without saying so reads exactly like a
            // batch in which only five things went wrong.
            let elided = failed.len().saturating_sub(failures.len());
            let shown = failures.join("; ");
            if elided > 0 {
                anyhow::bail!(
                    "all {} claimed path(s) failed; first {} of them: {shown}, \
                     and {elided} more not shown",
                    failed.len(),
                    failures.len()
                );
            }
            anyhow::bail!("all {} claimed path(s) failed: {shown}", failed.len());
        }
        // One entry per file from here down, whatever the queue asked for.
        let mut fresh: Vec<devmap_extract::Extraction> = fresh.into_values().collect();
        self.retry_over_budget(&over_budget, &mut fresh)?;
        drop(over_budget);

        // Everything below reuses `previous` — the payloads stored by whichever
        // kernel last wrote a generation. After an extractor or grammar upgrade
        // those describe the same bytes with an older schema, and neither the
        // resolution built from them nor the rows carried forward from them are
        // this build's answer. The store refuses to carry them; the daemon's
        // way out is to re-extract the tree once and write a full generation,
        // rather than replaying a batch that can never succeed.
        let payload_is_current = self.store.latest_generation_payload_is_current()?;
        if !payload_is_current {
            warn!(
                "stored payloads predate this kernel; re-extracting {:?} in full before resyncing",
                self.root
            );
        }
        // The manifest pass, once, ahead of both branches: its refusals belong
        // to the inventory each branch builds and to the restamp comparisons
        // that inventory is tested in, and the resolver below indexes the same
        // walk. Fatal, as `devmap build` already treats it — this used to warn
        // and resolve without the tree's module mappings, writing every import
        // they carry as `External` and recording nothing about why. Only a
        // failure about the pass as a whole is fatal; an unreadable
        // `CACHEDIR.TAG` is charged as a refusal of its directory, as discovery
        // charges it, so it costs the inventory a row and not the drain.
        let manifests = collect_project_manifests_with_policy(&self.root, &policy)?;
        let package_manifests =
            devmap_extract::PackageManifestSet::from_project_manifests(&manifests);
        // A moved HEAD used to force a full re-extraction because carry-forward
        // would mix two checkouts. That is required when the tree actually
        // changed — a checkout the watcher missed is exactly B5 — and wasted
        // when only the SHA moved (empty commit, identical-tree branch). File
        // hashes decide; HEAD is provenance and is restamped below when they
        // match. One scan either restamps or feeds the extract, never both.
        // K-A2, daemon half. What discovery refused cannot be seen in
        // `extractions` — a file turned away has no `Extraction` at all — so it
        // must travel beside them, or the analysis below reports full coverage
        // of a corpus it never fully saw. Getting this wrong here does not just
        // produce one bad answer: the drain *overwrites* the stored
        // `analysis_json`, so it also erases the correct `Partial` that
        // `devmap build` recorded, and one watcher event is enough to do it.
        //
        // The generation stores the refusal *inventory* — one row per refused
        // path — and the count is `COUNT(*)` over it. This is what replaced
        // carrying the previous generation's number forward as a floor. The
        // floor kept the `Partial` alive, which was the point, but it could
        // only ever move one way: a repaired file stayed counted until a full
        // re-extraction, and a refusal this batch met vanished into a larger
        // carried number instead of raising it. A count cannot be maintained,
        // only replaced; a set of paths can.
        let policy_stamp_matches = self
            .store
            .latest_policy_rule_set()?
            .as_deref()
            .is_none_or(|stamp| stamp == policy_rule_set.as_str());
        let (mut full_extractions_opt, write_scope, inventory, excluded_by_policy) =
            if payload_is_current && !head_moved && policy_stamp_matches {
                // This branch never re-walks discovery, so it cannot re-decide the
                // whole tree — but it does not have to. The previous generation
                // decided every path in it, and a path this batch did not touch is
                // still what it was: the watcher would have reported a change.
                // Every path this batch *did* touch has just been re-decided by
                // `candidate_kind`/`classify_pending_entry`, so its old verdict is
                // dropped and this batch's answer stands in its place — which is
                // how a repaired file leaves the inventory on the very drain that
                // reads it.
                let stored = self.store.latest_discovery_inventory()?;
                let in_excluded_dir =
                    |path: &str| refusal_lies_in_excluded_dir(&self.root, &policy, path);
                let mut inventory: std::collections::BTreeMap<String, String> = stored
                    .refusals
                    .into_iter()
                    .filter(|refusal| !affected.contains(&refusal.path))
                    // A manifest only the manifest pass reads is re-decided by
                    // every pass, never by the watcher, so its old row goes once
                    // the pass above has read it.
                    .filter(|refusal| !manifests.repaired(&refusal.path))
                    // Nor is a path inside an excluded directory read by either
                    // pass, so a row an older build stored for one would be
                    // carried forever. A config there that a live `extends`
                    // reaches is refused again by the manifest pass below.
                    .filter(|refusal| !in_excluded_dir(&refusal.path))
                    .map(|refusal| (refusal.path, refusal.reason))
                    .collect();
                inventory.extend(refused.clone());
                devmap_store::add_manifest_refusals(&mut inventory, &manifests);
                // The over-limit half by the same rule: carried minus every path
                // this batch re-decided, plus what it found over the limit — so a
                // file that shrank back leaves the list on the drain that reads it.
                let mut carried_over_limit: std::collections::BTreeMap<String, String> = stored
                    .over_limit
                    .into_iter()
                    .filter(|row| !affected.contains(&row.path))
                    .map(|row| (row.path, row.reason))
                    .collect();
                carried_over_limit.extend(over_limit.clone());
                let row = |(path, reason)| devmap_store::DiscoveryRefusal { path, reason };
                (
                    None,
                    DrainWriteScope::Batch,
                    devmap_store::DiscoveryInventory {
                        refusals: inventory.into_iter().map(row).collect(),
                        over_limit: carried_over_limit.into_iter().map(row).collect(),
                        // Read by this pass, never carried: no watcher reports
                        // a file an ignore rule hides.
                        unindexed_manifests: devmap_store::unindexed_manifest_inventory(&manifests),
                    },
                    None,
                )
            } else {
                // `Some(hashes)` when the stored rows are reusable and only HEAD
                // moved: the hashes the scan is diffed against below.
                let (scanned, previous_hashes_for_scan) =
                    if payload_is_current && head_moved && policy_stamp_matches {
                        let scanned = devmap_extract::scan_tree(&self.root)?;
                        let stored = self.store.latest_discovery_inventory()?;
                        let excluded = devmap_store::excluded_by_policy_inventory(&scanned.report);
                        if scanned.matches_file_hashes(&previous_hashes)
                            && devmap_store::DiscoveryInventory::of(&scanned.report, &manifests)
                                == stored
                            && excluded == self.store.latest_excluded_by_policy()?
                            && self.store.latest_policy_rule_set()?.as_deref()
                                == Some(policy_rule_set.as_str())
                            && self.store.latest_package_manifests()?.fingerprint
                                == package_manifests.fingerprint
                        {
                            self.store.restamp_latest_head(&head.sha)?;
                            if let Some(entry) = warm_entry.take() {
                                self.warm_cache.put(entry);
                            }
                            self.store.clear_claimed_pending_paths(&succeeded)?;
                            return Ok(succeeded.len());
                        }
                        warn!(
                    "git HEAD moved since the last generation; re-reading {:?} and writing \
                     the files whose hashes changed",
                    self.root
                );
                        (scanned, Some(&previous_hashes))
                    } else {
                        (devmap_extract::scan_tree(&self.root)?, None)
                    };
                // The branch that actually walks the tree is the one that can
                // measure it. This report was discarded as `_report`, which is what
                // made a full re-extraction the *most* confident thing the daemon
                // did and the least entitled to be.
                // `build_cancel` is the shutdown flag: a retry in flight stops at
                // its next file and the drain returns `BuildCancelled` with the
                // claimed paths still queued (nothing acknowledged or persisted).
                let mut whole_tree = devmap_store::extract_scanned_for_generation(
                    &self.store,
                    &scanned,
                    None,
                    Some(self.build_cancel.flag()),
                )?;
                whole_tree.sort_by(|left, right| left.file_path.cmp(&right.file_path));
                let report = scanned.report;
                let excluded = devmap_store::excluded_by_policy_inventory(&report);
                // A moved HEAD over current payloads is a scan, never a
                // carry-forward (B5) — and the scan has just measured exactly which
                // files differ. Handing the store an empty affected set here threw
                // that away: empty is its full-rewrite signal, which turns off the
                // per-file digest scope and reads every live edge and ledger row in
                // the repository back to change one file. A stale payload identity
                // is the one case that must stay a full write, because nothing
                // stored may be reused at all.
                let write_scope = match previous_hashes_for_scan {
                    Some(hashes) => scanned_write_scope(hashes, &whole_tree),
                    None => DrainWriteScope::Full,
                };
                // A full walk replaces the inventory outright rather than merging
                // into it: it re-decided every path in the tree, so a carried row
                // could only describe a path this walk has just answered for.
                (
                    Some(whole_tree),
                    write_scope,
                    devmap_store::DiscoveryInventory::of(&report, &manifests),
                    Some(excluded),
                )
            };
        let project_manifests_changed = warm_entry
            .as_ref()
            .is_some_and(|w| w.project_manifests != manifests);
        // What this batch means to the graph: a path the store never held and
        // this drain did not extract (an editor's temporary file, an over-limit
        // file) changes no row. The inventory reports it, and the write below
        // still names it: an empty scope there is a full rewrite.
        let fresh_paths: std::collections::HashSet<&str> =
            fresh.iter().map(|e| e.file_path.as_str()).collect();
        let graph_affected: std::collections::BTreeSet<String> = affected
            .iter()
            .filter(|path| {
                previous_hashes.contains_key(*path) || fresh_paths.contains(path.as_str())
            })
            .cloned()
            .collect();
        let graph_deleted: std::collections::BTreeSet<String> = deleted
            .iter()
            .filter(|path| previous_hashes.contains_key(*path))
            .cloned()
            .collect();
        // Prefer the CLI's identical-tree restamp before resolve/analyze: a
        // batch whose bytes still match the latest generation (touch,
        // rewrite-same-content, empty HEAD move already handled above) must not
        // pay for a new generation or a full resolve. An empty store has no
        // generation to restamp — empty hashes matching empty hashes is not
        // that case.
        if payload_is_current
            && policy_stamp_matches
            && !project_manifests_changed
            && prev_gen_id.is_some()
            && Resolver::new().degraded_reason().is_none()
            && self.store.latest_analysis_status()?.is_none_or(|status| {
                !matches!(
                    status,
                    devmap_analyze::model::AnalysisStatus::Partial { reason }
                        if reason.contains("DEVMAP_DISABLE_RUNG")
                )
            })
        {
            // One kind of path without a row still decides an answer: a `.go`
            // file the index lacks makes its package incomplete. With no warm
            // state there is no earlier reading to compare, so resolve again.
            let go_dirs_unchanged = || {
                let names_unheld_go = affected
                    .iter()
                    .any(|path| path.ends_with(".go") && !graph_affected.contains(path));
                !names_unheld_go
                    || warm_entry.as_ref().is_some_and(|w| {
                        w.go_dirs_incomplete
                            == devmap_extract::go_dirs_with_unindexed_files(
                                &self.root,
                                previous_hashes.keys().map(String::as_str),
                            )
                    })
            };
            let hashes_match = match full_extractions_opt.as_ref() {
                Some(whole) => {
                    let batch_hashes: std::collections::BTreeMap<String, u64> = whole
                        .iter()
                        .map(|extraction| (extraction.file_path.clone(), extraction.content_hash))
                        .collect();
                    batch_hashes == previous_hashes
                }
                None => {
                    let fresh_by_path: std::collections::HashMap<&str, u64> = fresh
                        .iter()
                        .map(|e| (e.file_path.as_str(), e.content_hash))
                        .collect();
                    graph_deleted.is_empty()
                        && graph_affected.iter().all(|path| {
                            matches!(
                                (fresh_by_path.get(path.as_str()), previous_hashes.get(path)),
                                (Some(a), Some(b)) if a == b
                            )
                        })
                        && fresh.iter().all(|ext| {
                            previous_hashes.get(&ext.file_path) == Some(&ext.content_hash)
                        })
                        && go_dirs_unchanged()
                }
            };
            let excluded_matches = match &excluded_by_policy {
                Some(excluded) => *excluded == self.store.latest_excluded_by_policy()?,
                None => true,
            };
            if hashes_match
                && inventory == self.store.latest_discovery_inventory()?
                && excluded_matches
                && self.store.latest_package_manifests()?.fingerprint
                    == package_manifests.fingerprint
            {
                self.store.restamp_latest_head(&head.sha)?;
                if let Some(entry) = warm_entry.take() {
                    self.warm_cache.put(entry);
                }
                self.store.clear_claimed_pending_paths(&succeeded)?;
                return Ok(succeeded.len());
            }
        }
        let discovery = inventory.coverage();
        let full_resolve_scope = matches!(write_scope, DrainWriteScope::Full);
        let limits = ResolutionLimits::default();
        let lsp_enabled = self.lsp_config.is_some();
        let lsp_path_override = self
            .lsp_config
            .as_ref()
            .and_then(|config| config.path_override.as_deref());

        let (scope_affected, scope_deleted): (
            std::collections::BTreeSet<String>,
            std::collections::BTreeSet<String>,
        ) = match &write_scope {
            DrainWriteScope::Batch => (graph_affected, graph_deleted),
            DrainWriteScope::Scanned {
                affected: sa,
                deleted: sd,
            } => (sa.clone(), sd.clone()),
            DrainWriteScope::Full => (
                std::collections::BTreeSet::new(),
                std::collections::BTreeSet::new(),
            ),
        };

        let package_manifests_changed = match warm_entry.as_ref() {
            Some(w) => w.key.package_manifest_fingerprint != package_manifests.fingerprint,
            None => {
                prev_gen_id.is_some()
                    && self.store.latest_package_manifests()?.fingerprint
                        != package_manifests.fingerprint
            }
        };
        let manifest_changed = project_manifests_changed || package_manifests_changed;

        let live_file_paths: std::collections::BTreeSet<String> =
            match full_extractions_opt.as_ref() {
                Some(whole) => whole.iter().map(|e| e.file_path.clone()).collect(),
                None => {
                    let mut paths: std::collections::BTreeSet<String> = previous_hashes
                        .keys()
                        .filter(|p| !affected.contains(*p))
                        .cloned()
                        .collect();
                    for ext in &fresh {
                        paths.insert(ext.file_path.clone());
                    }
                    paths
                }
            };
        let go_dirs_incomplete = devmap_extract::go_dirs_with_unindexed_files(
            &self.root,
            live_file_paths.iter().map(String::as_str),
        );

        let delta_eligible = warm_entry.as_ref().is_some_and(|w| {
            !full_resolve_scope
                && !manifest_changed
                && !lsp_enabled
                && w.go_dirs_incomplete == go_dirs_incomplete
                && scope_deleted.is_empty()
                && !scope_affected.is_empty()
        });
        let cold_delta_eligible = warm_entry.is_none()
            && !full_resolve_scope
            && !manifest_changed
            && !lsp_enabled
            && scope_deleted.is_empty()
            && !scope_affected.is_empty()
            && check_delta_state_eligible(&self.store, &limits).is_ok();

        let delta_fresh: Vec<devmap_extract::Extraction> = if delta_eligible || cold_delta_eligible
        {
            match full_extractions_opt.as_ref() {
                Some(whole) => whole
                    .iter()
                    .filter(|e| scope_affected.contains(&e.file_path))
                    .cloned()
                    .collect(),
                None => fresh.clone(),
            }
        } else {
            Vec::new()
        };

        let warm_delta_outcome = if delta_eligible {
            let entry = warm_entry
                .take()
                .expect("delta_eligible checked warm_entry");
            self.try_warm_delta_resolve_and_analyze(
                entry,
                &delta_fresh,
                &live_file_paths,
                &discovery,
                &package_manifests,
                limits,
            )?
        } else if cold_delta_eligible {
            self.try_cold_sqlite_delta_resolve_and_analyze(
                &delta_fresh,
                &previous_hashes,
                &live_file_paths,
                &go_dirs_incomplete,
                &manifests,
                &discovery,
                &package_manifests,
                limits,
            )?
        } else {
            // Drop prior warm state immediately BEFORE allocating a replacement
            // Resolver and full ResolutionResult so peak RSS never doubles.
            drop(warm_entry.take());
            None
        };
        drop(delta_fresh);

        let (
            resolver,
            mut resolution_state,
            analysis,
            architecture,
            precomputed_intel,
            symbol_sizes,
            disabled_rung,
            reuse_persist_data,
            delta_persist_meta,
            scoped_resolution_slice,
            scoped_extractions,
        ) = if let Some(mut delta) = warm_delta_outcome {
            let meta = delta.take_delta_meta();
            (
                delta.resolver,
                delta.resolution_state,
                delta.analysis,
                delta.architecture,
                delta.precomputed_intel,
                delta.symbol_sizes,
                false,
                None,
                Some(meta),
                delta.scoped_resolution_slice,
                delta.scoped_extractions,
            )
        } else {
            let mut extractions = match full_extractions_opt.take() {
                Some(whole) => whole,
                None => {
                    let mut carried: Vec<_> = self
                        .store
                        .latest_extractions()?
                        .into_iter()
                        .filter(|extraction| !affected.contains(&extraction.file_path))
                        .collect();
                    carried.extend(fresh.iter().cloned());
                    carried
                }
            };
            extractions.sort_by(|left, right| left.file_path.cmp(&right.file_path));

            let mut resolver = Resolver::new();
            resolver.index_project_manifests(&manifests);
            resolver.index_extractions(&extractions);
            // After `index_extractions`, which resets the set this extends.
            resolver.mark_go_dirs_incomplete(go_dirs_incomplete.iter().cloned());

            let resolver_degraded_reason = resolver.degraded_reason();
            let disabled_rung = resolver_degraded_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("DEVMAP_DISABLE_RUNG"));

            let force_full_resolve = full_resolve_scope || manifest_changed;
            let reuse_change_state = if force_full_resolve {
                None
            } else {
                Some(changed_file_state(&self.store, &extractions)?)
            };
            let loaded = load_resolution_reuse_with_path(
                &self.root,
                &self.store,
                &resolver,
                &extractions,
                reuse_change_state.as_ref(),
                force_full_resolve,
                lsp_enabled,
                lsp_path_override,
                disabled_rung,
                &limits,
            )?;
            for line in &loaded.diagnostics {
                debug!("{line}");
            }
            let (reused_files, mut reused_lsp_files, saved_usage) =
                (loaded.files, loaded.lsp_files, loaded.usage);

            let mut reused_any = !reused_files.is_empty();
            let mut outcome =
                resolver.resolve_all_with_limits_reusing(&extractions, limits, reused_files)?;
            if reuse_must_fall_back(reused_any, saved_usage.as_ref(), &outcome, &limits) {
                debug!("resolution reuse: daemon drain falling back to full resolve");
                drop(outcome);
                reused_any = false;
                reused_lsp_files.clear();
                outcome = resolver.resolve_all_with_limits_reusing(
                    &extractions,
                    limits,
                    std::collections::BTreeMap::new(),
                )?;
            }
            let produced = outcome.produced;
            // Of the whole tree: this pass did not charge the files it reused.
            let usage = match saved_usage {
                Some(saved) if reused_any => saved.plus(outcome.budget),
                _ => outcome.budget,
            };
            let file_index_deps = outcome.file_index_deps;
            let mut resolution = outcome.result;
            let mut lsp_file_enrichments = std::collections::BTreeMap::new();
            if let Some(lsp_config) = &self.lsp_config {
                let applied = apply_reused_lsp_blobs(&mut resolution, &reused_lsp_files);
                let skip_files: std::collections::BTreeSet<String> =
                    reused_lsp_files.keys().cloned().collect();
                drop(reused_lsp_files);
                let needs_live_lsp = resolution.unresolved.iter().any(|site| {
                    !skip_files.contains(&site.source_file)
                        && site_is_lsp_eligible(site)
                        && LSP_SERVERS
                            .iter()
                            .any(|spec| spec.covers_path(&site.source_file))
                });
                if needs_live_lsp {
                    let mut sources = std::collections::BTreeMap::new();
                    for extraction in &extractions {
                        let path = &extraction.file_path;
                        if let Ok(source) = devmap_extract::read_listed_source(&self.root, path) {
                            sources.insert(path.clone(), source);
                        }
                    }
                    let lsp_outcome = enrich_with_language_servers_with_reuse(
                        &self.root,
                        &extractions,
                        &sources,
                        &mut resolution,
                        lsp_config,
                        &skip_files,
                        self.build_cancel.flag(),
                    );
                    for line in lsp_outcome.report.status_lines() {
                        debug!("daemon {line}");
                    }
                    if applied.edges_reused > 0 || lsp_outcome.report.edges_added > 0 {
                        info!(
                            "daemon lsp: {} live edge(s), {} reused edge(s) across {} reused file(s)",
                            lsp_outcome.report.edges_added,
                            applied.edges_reused,
                            applied.files_reused
                        );
                    }
                    lsp_file_enrichments = lsp_outcome.file_enrichments;
                }
            } else {
                drop(reused_lsp_files);
            }

            if warm_cache_hit {
                self.warm_cache.record_full_fallback();
            }
            let mut analysis = devmap_analyze::analyze_with_packages(
                &extractions,
                &resolution,
                discovery,
                Some(&package_manifests),
            );
            if let Some(reason) = resolver_degraded_reason {
                analysis.qualify(&reason);
            }
            let architecture = devmap_store::architecture::derive_generation_architecture(
                0,
                &extractions,
                &resolution,
                &analysis,
            );
            let live_files: std::collections::BTreeSet<&str> =
                extractions.iter().map(|e| e.file_path.as_str()).collect();
            let symbol_sizes = build_symbol_sizes(&extractions);
            let precomputed_intel = devmap_analyze::compute_precomputed_intel(
                &resolution.edges,
                &live_files,
                &symbol_sizes,
            );
            let resolution_state = ResolutionStateSnapshot::from_full_resolve(
                &extractions,
                resolution.edges,
                resolution.unresolved,
                file_index_deps,
                usage,
            );
            (
                resolver,
                resolution_state,
                analysis,
                architecture,
                Some(precomputed_intel),
                symbol_sizes,
                disabled_rung,
                Some((extractions, produced, usage, lsp_file_enrichments)),
                None,
                false,
                None,
            )
        };

        // The reading the carry-forward decision was made against, not a fresh
        // one: a checkout that landed while the resolve above was running must
        // leave the generation stamped at the HEAD it actually describes, so
        // the next drain still sees a difference and rebuilds. See
        // `head_for_drain`.
        let head_sha = head.sha;
        // What the store is handed, per scope. A batch carries its unaffected
        // rows from the previous generation, so it hands over only what it
        // re-read. A scan re-read the whole tree, so it hands over all of it
        // and names the changed subset; the store carries every other file
        // after checking its content hash and payload identity itself. A full
        // rebuild declares nothing affected: an empty affected set *is* the
        // full-rewrite signal, and every row it needs is in the extractions.
        let (write_input, affected_paths, deleted_paths): (&[devmap_extract::Extraction], _, _) =
            if scoped_resolution_slice {
                let slice = scoped_extractions
                    .as_deref()
                    .expect("scoped_resolution_slice always has scoped_extractions");
                let paths = delta_persist_meta
                    .as_ref()
                    .map(|m| m.delta_affected_set.iter().cloned().collect())
                    .unwrap_or_default();
                (slice, paths, Vec::new())
            } else {
                match write_scope {
                    DrainWriteScope::Batch => (
                        &fresh,
                        affected.into_iter().collect(),
                        deleted.into_iter().collect(),
                    ),
                    DrainWriteScope::Scanned {
                        affected: scanned_affected,
                        deleted: scanned_deleted,
                    } => {
                        let slice = reuse_persist_data
                            .as_ref()
                            .map(|(exts, ..)| exts.as_slice())
                            .or(full_extractions_opt.as_deref())
                            .expect("scanned write scope always has whole_tree extractions");
                        (
                            slice,
                            scanned_affected.into_iter().collect(),
                            scanned_deleted.into_iter().collect(),
                        )
                    }
                    DrainWriteScope::Full => {
                        let slice = reuse_persist_data
                            .as_ref()
                            .map(|(exts, ..)| exts.as_slice())
                            .expect("full write scope always has full extractions");
                        (slice, Vec::new(), Vec::new())
                    }
                }
            };
        let manifest_fingerprint = package_manifests.fingerprint.clone();
        // Temporarily wrap `resolution_state` edges/unresolved in a
        // `ResolutionResult` without cloning, then restore them right back.
        let resolution_for_write = resolution_state.take_resolution_result();
        let trust_affected_scope = scoped_resolution_slice
            || delta_persist_meta.as_ref().is_some_and(|meta| {
                !affected_paths.is_empty()
                    && deleted_paths.is_empty()
                    && meta.delta_affected_set.len() == affected_paths.len()
            });
        let (delta_state, sidecars) = self.build_delta_persist(
            &resolver,
            &resolution_state,
            &resolution_for_write,
            &limits,
            delta_persist_meta,
            disabled_rung,
            lsp_enabled,
        );
        self.store
            .set_trust_affected_resolution_scope(trust_affected_scope);
        self.store
            .set_scoped_resolution_slice(scoped_resolution_slice);
        // Writer ownership has been held since before the base snapshot was read.
        let save_res = self.store.save_generation_view_with_policy(
            write_input,
            &resolution_for_write,
            &analysis,
            GenerationWriteOpts {
                affected_paths,
                deleted_paths,
                repo_root: Some(root.to_string_lossy().into_owned()),
                build_started: Some(resync_started),
                // Always `Some` on this path: both branches above produced a
                // complete inventory for the tree, so the drain has measured
                // discovery even when it did not re-walk it.
                discovery_refusals: Some(inventory.refusals),
                over_limit: Some(inventory.over_limit),
                unindexed_manifests: Some(inventory.unindexed_manifests),
                package_manifests: Some(package_manifests),
                architecture: Some(architecture.clone()),
                precomputed_intel: precomputed_intel.clone(),
                // The daemon is the most frequent writer there is, and the
                // scoping exists for exactly its shape: an edit batch that
                // changes a handful of files — or a moved HEAD whose scan found
                // a handful changed. A full rebuild takes the unscoped path
                // anyway, off the empty affected set above.
                verify_every_row: false,
                delta_state,
            },
            sidecars,
            &head_sha,
            excluded_by_policy.as_deref(),
            Some(&policy_rule_set),
        );
        resolution_state.restore_from_resolution_result(resolution_for_write);
        drop(scoped_extractions);
        let (generation_id, _) = save_res?;

        // Update the shared resolution-reuse cache so subsequent CLI builds and
        // daemon drains reuse unchanged files instead of seeing an unbound cache.
        // On the warm delta path we did not produce per-file reuse blobs, so we
        // cleanly unbind any stale prior reuse cache.
        if disabled_rung {
            if let Err(error) = unbind_reuse_cache(&self.root) {
                warn!(
                    "resolution reuse: could not unbind reuse cache during degraded drain: {error}"
                );
            }
        } else if let Some((extractions, produced, usage, lsp_file_enrichments)) =
            reuse_persist_data
        {
            if let Err(error) = persist_resolution_reuse(
                &self.root,
                &self.store,
                generation_id,
                &extractions,
                &produced,
                &limits,
                usage,
            ) {
                warn!("resolution reuse: generation {generation_id} committed but reuse cache update failed: {error}");
            } else if lsp_enabled {
                if let Err(error) =
                    persist_lsp_reuse(&self.root, &extractions, &produced, &lsp_file_enrichments)
                {
                    warn!("lsp reuse: generation {generation_id} committed but LSP reuse cache update failed: {error}");
                }
            }
            drop(produced);
            drop(extractions);
        } else if let Err(error) = unbind_reuse_cache(&self.root) {
            warn!("resolution reuse: could not unbind reuse cache after delta drain: {error}");
        }
        drop(full_extractions_opt);
        if !disabled_rung {
            let mut stamped_arch = architecture;
            stamped_arch.generation_id = generation_id;
            self.warm_cache.retain(WarmWorkspaceEntry {
                key: WarmWorkspaceKey {
                    repo_root: root.clone(),
                    generation_id,
                    package_manifest_fingerprint: manifest_fingerprint,
                },
                project_manifests: manifests,
                go_dirs_incomplete,
                resolver,
                resolution_state,
                resolution_state_scoped: scoped_resolution_slice,
                analysis,
                architecture: stamped_arch,
                precomputed_intel: precomputed_intel.unwrap_or_default(),
                symbol_sizes,
                estimated_bytes: 0,
                last_accessed: std::time::Instant::now(),
            });
        } else {
            self.warm_cache.invalidate(&root);
        }

        // Bound retention on the write path that runs most often. An always-on
        // watcher commits a generation per edit batch, and each one carries a
        // full copy of the repository (SC1). Vacuuming is left to the
        // maintenance loop so a watcher tick never stalls on an exclusive lock.
        let pinned_owned = devmap_store::resolve_base_branch_head_shas(&self.root);
        let pinned_refs: Vec<&str> = pinned_owned.iter().map(String::as_str).collect();
        self.store
            .prune_generations_keeping(GENERATION_RETENTION, &pinned_refs)?;
        // The watcher is where the cache leak actually bites: one row per edit
        // per file, forever (SC7). Runs after the generation prune so it sees
        // the retained set.
        self.store.prune_extraction_cache()?;
        // The history row was written inside the save transaction, so its
        // `build_ms` stops before the commit and the two prunes above. Close it
        // over them, still under the writer lock; the stored value is a true
        // lower bound, so a failure here is logged and the drain stands.
        if let Err(error) = self.store.finalize_build_ms(generation_id, resync_started) {
            warn!("build_history: could not extend build_ms over the prunes: {error:#}");
        }

        // Acknowledge only after a complete durable generation exists. A crash
        // or any failed stage above leaves the claimed work queued for replay —
        // now without an attempt charged against it, so a store-level fault can
        // no longer quarantine paths that never failed.
        //
        // The claim's `queued_at` is the guard: a watcher event that arrived
        // while this batch was resolving re-enqueued the path with a newer
        // timestamp, and that row survives the acknowledgement.
        self.store.clear_claimed_pending_paths(&succeeded)?;
        // The drain's last write.
        if let Err(error) = self.store.renew_fts_watermark() {
            warn!("search index: could not renew the integrity watermark: {error}");
        }
        Ok(succeeded.len())
    }

    /// Execute an incremental (or full) build inside the warm daemon, reusing
    /// retained extractions, resolver index, resolution reuse blobs, and
    /// incremental graph analysis whenever safe.
    ///
    /// Returns a JSON object matching `devmap build --json` so CLI callers
    /// routed over IPC produce identical machine-readable output.
    pub fn run_incremental_build(
        &self,
        req: DaemonBuildRequest,
    ) -> anyhow::Result<serde_json::Value> {
        let build_started = std::time::Instant::now();
        let root = self.root.canonicalize().map_err(|error| {
            anyhow::anyhow!("cannot canonicalize daemon root {:?}: {error}", self.root)
        })?;
        let _writer = self.store.lock_writer(Store::WRITER_LOCK_WAIT)?;
        if let Some(previous) = self.store.bind_repo_root(&self.root)? {
            info!(
                "store rebound from {previous:?}, which no longer exists, to {}",
                self.root.display()
            );
        }

        // Taken before HEAD and the tree are read: see the end of this build.
        let queued_before = self.store.pending_watermark()?;
        let policy = PathPolicy::for_root(&root);
        let policy_rule_set = policy.rule_set_stamp();
        let head_sha =
            current_git_head(&root).unwrap_or_else(|_| devmap_store::UNAVAILABLE_HEAD.to_string());
        let prev_gen_id = self.store.latest_generation_id()?;
        let payload_is_current = self.store.latest_generation_payload_is_current()?;
        let policy_stamp_matches = self
            .store
            .latest_policy_rule_set()?
            .as_deref()
            .is_none_or(|stamp| stamp == policy_rule_set.as_str());

        let mut warm_entry = prev_gen_id.and_then(|gid| self.warm_cache.take_matching(&root, gid));
        let warm_cache_hit = warm_entry.is_some();

        let extract_started = std::time::Instant::now();
        let scanned_hm = devmap_extract::scan_tree_hashes_and_manifests(&self.root)?;
        let manifests = scanned_hm.manifests;
        let package_manifests =
            devmap_extract::PackageManifestSet::from_project_manifests(&manifests);
        let manifest_fingerprint = package_manifests.fingerprint.clone();
        let inventory = devmap_store::DiscoveryInventory::of(&scanned_hm.hashes.report, &manifests);
        let excluded_by_policy =
            devmap_store::excluded_by_policy_inventory(&scanned_hm.hashes.report);

        let previous_hashes: std::collections::BTreeMap<String, u64> = if prev_gen_id.is_some() {
            self.store.latest_file_hashes()?
        } else {
            std::collections::BTreeMap::new()
        };

        let mut affected_set = std::collections::BTreeSet::new();
        let mut present_paths =
            std::collections::HashSet::with_capacity(scanned_hm.hashes.hashes.len());
        for (path, hash) in &scanned_hm.hashes.hashes {
            present_paths.insert(path.as_str());
            if previous_hashes.get(path) != Some(hash) {
                affected_set.insert(path.clone());
            }
        }
        let deleted_set: std::collections::BTreeSet<String> = previous_hashes
            .keys()
            .filter(|path| !present_paths.contains(path.as_str()))
            .cloned()
            .collect();

        let project_manifests_changed = warm_entry
            .as_ref()
            .is_some_and(|w| w.project_manifests != manifests);
        let can_reuse_unchanged = !req.full
            && !project_manifests_changed
            && payload_is_current
            && policy_stamp_matches
            && prev_gen_id.is_some();

        // Fast-path unchanged tree: restamp HEAD and return without writing a new generation.
        if can_reuse_unchanged
            && affected_set.is_empty()
            && deleted_set.is_empty()
            && inventory == self.store.latest_discovery_inventory()?
            && excluded_by_policy == self.store.latest_excluded_by_policy()?
            && self.store.latest_package_manifests()?.fingerprint == manifest_fingerprint
            && Resolver::new().degraded_reason().is_none()
        {
            self.store.restamp_latest_head(&head_sha)?;
            let gen_id = prev_gen_id.unwrap();
            let (
                files_indexed,
                symbols,
                edges,
                dead_candidates,
                communities,
                unresolved_calls,
                resolution_rate,
            ) = if let Some(entry) = warm_entry.take() {
                let out = (
                    entry.analysis.total_files,
                    entry.analysis.total_symbols,
                    entry.analysis.total_edges,
                    entry
                        .analysis
                        .dead_symbols
                        .iter()
                        .filter(|d| !d.is_exempt)
                        .count(),
                    entry.analysis.communities.len(),
                    entry.analysis.unresolved_calls,
                    entry.analysis.resolution_rate.clone(),
                );
                self.warm_cache.put(entry);
                out
            } else {
                let analysis = self.store.latest_analysis()?.unwrap_or_else(|| {
                    devmap_analyze::analyze_with_packages(
                        &[],
                        &devmap_resolve::ResolutionResult {
                            edges: Vec::new(),
                            receiver_types: std::collections::BTreeMap::new(),
                            reexport_chains: std::collections::BTreeMap::new(),
                            unresolved: Vec::new(),
                        },
                        devmap_analyze::DiscoveryCoverage::none(),
                        None,
                    )
                });
                (
                    analysis.total_files,
                    analysis.total_symbols,
                    analysis.total_edges,
                    analysis
                        .dead_symbols
                        .iter()
                        .filter(|d| !d.is_exempt)
                        .count(),
                    analysis.communities.len(),
                    analysis.unresolved_calls,
                    analysis.resolution_rate,
                )
            };
            let total_seconds = build_started.elapsed().as_secs_f64();
            let extract_seconds = extract_started.elapsed().as_secs_f64();
            return Ok(serde_json::json!({
                "generation_id": gen_id,
                "unchanged": true,
                "warm_daemon": true,
                "warm_cache_hit": warm_cache_hit,
                "incremental_analysis": false,
                "files_indexed": files_indexed,
                "files_resolved": 0,
                "symbols": symbols,
                "edges": edges,
                "dead_candidates": dead_candidates,
                "communities": communities,
                "unresolved_calls": unresolved_calls,
                "resolution_rate": resolution_rate,
                "timings": {
                    "total_seconds": total_seconds,
                    "stages": [
                        { "stage": "extract:files", "seconds": extract_seconds, "sub": [] }
                    ]
                }
            }));
        }

        let full_scope =
            req.full || !payload_is_current || !policy_stamp_matches || prev_gen_id.is_none();
        let (mut full_extractions_opt, fresh_only): (
            Option<Vec<devmap_extract::Extraction>>,
            Vec<devmap_extract::Extraction>,
        ) = if !full_scope {
            let mut fresh = Vec::with_capacity(affected_set.len());
            let mut over_budget = std::collections::BTreeMap::new();
            for rel in &affected_set {
                let abs = root.join(rel);
                let source = read_stable_source_with(&abs, rel, || {
                    devmap_extract::read_listed_source(&root, rel)
                })?;
                self.extract_first_pass(rel.clone(), source, &mut fresh, &mut over_budget);
            }
            self.retry_over_budget(&over_budget, &mut fresh)?;
            (None, fresh)
        } else {
            let scanned = devmap_extract::scan_tree(&self.root)?;
            let mut whole = devmap_store::extract_scanned_for_generation(
                &self.store,
                &scanned,
                None,
                Some(self.build_cancel.flag()),
            )?;
            whole.sort_by(|left, right| left.file_path.cmp(&right.file_path));
            (Some(whole), Vec::new())
        };
        let extract_seconds = extract_started.elapsed().as_secs_f64();

        let resolve_started = std::time::Instant::now();
        let discovery = inventory.coverage();
        let limits = ResolutionLimits::default();
        let package_manifests_changed = match warm_entry.as_ref() {
            Some(w) => w.key.package_manifest_fingerprint != manifest_fingerprint,
            None => {
                prev_gen_id.is_some()
                    && self.store.latest_package_manifests()?.fingerprint != manifest_fingerprint
            }
        };
        let manifest_changed = project_manifests_changed || package_manifests_changed;

        let live_file_paths: std::collections::BTreeSet<String> = scanned_hm
            .hashes
            .hashes
            .iter()
            .map(|(path, _)| path.clone())
            .collect();
        let go_dirs_incomplete = devmap_extract::go_dirs_with_unindexed_files(
            &self.root,
            live_file_paths.iter().map(String::as_str),
        );

        let delta_eligible = warm_entry.as_ref().is_some_and(|w| {
            // No language server is asked here, and an entry left by a drain that
            // asked one holds its edges.
            !full_scope
                && self.lsp_config.is_none()
                && !manifest_changed
                && w.go_dirs_incomplete == go_dirs_incomplete
                && deleted_set.is_empty()
                && !fresh_only.is_empty()
        });
        let cold_delta_eligible = warm_entry.is_none()
            && !full_scope
            && self.lsp_config.is_none()
            && !manifest_changed
            && deleted_set.is_empty()
            && !fresh_only.is_empty()
            && check_delta_state_eligible(&self.store, &limits).is_ok();

        let warm_delta_outcome = if delta_eligible {
            let entry = warm_entry
                .take()
                .expect("delta_eligible checked warm_entry");
            self.try_warm_delta_resolve_and_analyze(
                entry,
                &fresh_only,
                &live_file_paths,
                &discovery,
                &package_manifests,
                limits,
            )?
        } else if cold_delta_eligible {
            self.try_cold_sqlite_delta_resolve_and_analyze(
                &fresh_only,
                &previous_hashes,
                &live_file_paths,
                &go_dirs_incomplete,
                &manifests,
                &discovery,
                &package_manifests,
                limits,
            )?
        } else {
            // Drop prior warm state immediately BEFORE allocating a replacement
            // Resolver and full ResolutionResult so peak RSS never doubles.
            drop(warm_entry.take());
            None
        };

        let delta_resolution_used = warm_delta_outcome.is_some();
        let (
            resolver,
            mut resolution_state,
            analysis,
            architecture,
            precomputed_intel,
            symbol_sizes,
            files_resolved,
            incremental_analysis,
            disabled_rung,
            resolve_seconds,
            analyze_seconds,
            reuse_persist_data,
            delta_persist_meta,
            scoped_resolution_slice,
            scoped_extractions,
        ) = if let Some(mut delta) = warm_delta_outcome {
            let combined_seconds = resolve_started.elapsed().as_secs_f64();
            let meta = delta.take_delta_meta();
            (
                delta.resolver,
                delta.resolution_state,
                delta.analysis,
                delta.architecture,
                delta.precomputed_intel,
                delta.symbol_sizes,
                delta.files_resolved,
                delta.incremental_analysis,
                false,
                (combined_seconds - delta.analyze_seconds).max(0.0),
                delta.analyze_seconds,
                None,
                Some(meta),
                delta.scoped_resolution_slice,
                delta.scoped_extractions,
            )
        } else {
            let mut extractions = match full_extractions_opt.take() {
                Some(whole) => whole,
                None => {
                    let mut merged: Vec<devmap_extract::Extraction> = self
                        .store
                        .latest_extractions()?
                        .into_iter()
                        .filter(|e| {
                            !affected_set.contains(&e.file_path)
                                && !deleted_set.contains(&e.file_path)
                        })
                        .collect();
                    merged.extend(fresh_only.iter().cloned());
                    merged
                }
            };
            extractions.sort_by(|left, right| left.file_path.cmp(&right.file_path));

            let mut resolver = Resolver::new();
            resolver.index_project_manifests(&manifests);
            resolver.index_extractions(&extractions);
            // After `index_extractions`, which resets the set this extends.
            resolver.mark_go_dirs_incomplete(go_dirs_incomplete.iter().cloned());

            let resolver_degraded_reason = resolver.degraded_reason();
            let disabled_rung = resolver_degraded_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("DEVMAP_DISABLE_RUNG"));

            let force_full_resolve = full_scope || manifest_changed;
            let reuse_change_state = if force_full_resolve {
                None
            } else {
                Some(changed_file_state(&self.store, &extractions)?)
            };
            let loaded = load_resolution_reuse_with_path(
                &self.root,
                &self.store,
                &resolver,
                &extractions,
                reuse_change_state.as_ref(),
                force_full_resolve,
                false,
                None,
                disabled_rung,
                &limits,
            )?;
            let (reused_files, saved_usage) = (loaded.files, loaded.usage);

            let mut reused_any = !reused_files.is_empty();
            let mut outcome =
                resolver.resolve_all_with_limits_reusing(&extractions, limits, reused_files)?;
            if reuse_must_fall_back(reused_any, saved_usage.as_ref(), &outcome, &limits) {
                drop(outcome);
                reused_any = false;
                outcome = resolver.resolve_all_with_limits_reusing(
                    &extractions,
                    limits,
                    std::collections::BTreeMap::new(),
                )?;
            }
            let files_resolved = outcome.produced.len();
            // Written beside the store once the generation is committed, for the
            // next build that starts cold.
            let produced = outcome.produced;
            // Of the whole tree: this pass did not charge the files it reused.
            let usage = match saved_usage {
                Some(saved) if reused_any => saved.plus(outcome.budget),
                _ => outcome.budget,
            };
            let file_index_deps = outcome.file_index_deps;
            let resolution = outcome.result;
            let resolve_seconds = resolve_started.elapsed().as_secs_f64();

            let analyze_started = std::time::Instant::now();
            if warm_cache_hit {
                self.warm_cache.record_full_fallback();
            }
            let mut analysis = devmap_analyze::analyze_with_packages(
                &extractions,
                &resolution,
                discovery,
                Some(&package_manifests),
            );
            if let Some(reason) = resolver_degraded_reason {
                analysis.qualify(&reason);
            }
            let architecture = devmap_store::architecture::derive_generation_architecture(
                0,
                &extractions,
                &resolution,
                &analysis,
            );
            let live_files: std::collections::BTreeSet<&str> =
                extractions.iter().map(|e| e.file_path.as_str()).collect();
            let symbol_sizes = build_symbol_sizes(&extractions);
            let precomputed_intel = devmap_analyze::compute_precomputed_intel(
                &resolution.edges,
                &live_files,
                &symbol_sizes,
            );
            let analyze_seconds = analyze_started.elapsed().as_secs_f64();
            let resolution_state = ResolutionStateSnapshot::from_full_resolve(
                &extractions,
                resolution.edges,
                resolution.unresolved,
                file_index_deps,
                usage,
            );
            (
                resolver,
                resolution_state,
                analysis,
                architecture,
                Some(precomputed_intel),
                symbol_sizes,
                files_resolved,
                false,
                disabled_rung,
                resolve_seconds,
                analyze_seconds,
                Some((extractions, produced, usage)),
                None,
                false,
                None,
            )
        };

        #[cfg(test)]
        if let Some(probe) = &self.build_probe {
            probe();
        }
        let persist_started = std::time::Instant::now();
        let write_started = std::time::Instant::now();
        let (write_input, affected_paths, deleted_paths): (&[devmap_extract::Extraction], _, _) =
            if scoped_resolution_slice {
                let slice = scoped_extractions
                    .as_deref()
                    .expect("scoped_resolution_slice always has scoped_extractions");
                let paths = delta_persist_meta
                    .as_ref()
                    .map(|m| m.delta_affected_set.iter().cloned().collect())
                    .unwrap_or_default();
                (slice, paths, Vec::new())
            } else if !full_scope {
                (
                    &fresh_only,
                    affected_set.iter().cloned().collect(),
                    deleted_set.iter().cloned().collect(),
                )
            } else {
                let slice = reuse_persist_data
                    .as_ref()
                    .map(|(extractions, ..)| extractions.as_slice())
                    .expect("full_scope always has full extractions");
                (slice, Vec::new(), Vec::new())
            };
        let resolution_for_write = resolution_state.take_resolution_result();
        let trust_affected_scope = scoped_resolution_slice
            || delta_persist_meta.as_ref().is_some_and(|meta| {
                !affected_paths.is_empty()
                    && deleted_paths.is_empty()
                    && meta.delta_affected_set.len() == affected_paths.len()
            });
        let (delta_state, sidecars) = self.build_delta_persist(
            &resolver,
            &resolution_state,
            &resolution_for_write,
            &limits,
            delta_persist_meta,
            disabled_rung,
            self.lsp_config.is_some(),
        );
        self.store
            .set_trust_affected_resolution_scope(trust_affected_scope);
        self.store
            .set_scoped_resolution_slice(scoped_resolution_slice);
        let save_res = self.store.save_generation_view_with_policy(
            write_input,
            &resolution_for_write,
            &analysis,
            GenerationWriteOpts {
                affected_paths: affected_paths.clone(),
                deleted_paths: deleted_paths.clone(),
                repo_root: Some(root.to_string_lossy().into_owned()),
                build_started: Some(build_started),
                discovery_refusals: Some(inventory.refusals),
                over_limit: Some(inventory.over_limit),
                unindexed_manifests: Some(inventory.unindexed_manifests),
                package_manifests: Some(package_manifests),
                architecture: Some(architecture.clone()),
                precomputed_intel: precomputed_intel.clone(),
                verify_every_row: false,
                delta_state,
            },
            sidecars,
            &head_sha,
            Some(&excluded_by_policy),
            Some(&policy_rule_set),
        );
        resolution_state.restore_from_resolution_result(resolution_for_write);
        drop(scoped_extractions);
        let (generation_id, _) = save_res?;
        let write_seconds = write_started.elapsed().as_secs_f64();

        let skip_delta_maintenance = delta_resolution_used
            && !affected_paths.is_empty()
            && affected_paths.len() * 2 < analysis.total_files
            && self.store.generation_count()? <= devmap_store::DELTA_PRUNE_HIGH_WATER;

        let prune_gen_started = std::time::Instant::now();
        if !skip_delta_maintenance {
            let pinned_owned = devmap_store::resolve_base_branch_head_shas(&self.root);
            let pinned_refs: Vec<&str> = pinned_owned.iter().map(String::as_str).collect();
            self.store
                .prune_generations_keeping(GENERATION_RETENTION, &pinned_refs)?;
        }
        let prune_gen_seconds = prune_gen_started.elapsed().as_secs_f64();

        let prune_ext_started = std::time::Instant::now();
        if !skip_delta_maintenance {
            self.store.prune_extraction_cache()?;
        }
        let prune_ext_seconds = prune_ext_started.elapsed().as_secs_f64();

        let vacuum_started = std::time::Instant::now();
        if !skip_delta_maintenance {
            let _ = vacuum(&self.store, &self.root);
        }
        let vacuum_seconds = vacuum_started.elapsed().as_secs_f64();

        // A delta pass has no per-file blobs to write, so the cache on disk now
        // describes an older generation: it is unbound, and the next build that
        // starts cold resolves every file.
        match reuse_persist_data {
            Some((extractions, produced, usage)) if !disabled_rung => {
                let _ = persist_resolution_reuse(
                    &self.root,
                    &self.store,
                    generation_id,
                    &extractions,
                    &produced,
                    &limits,
                    usage,
                );
                drop((extractions, produced));
                trim_allocator_heaps();
            }
            _ => {
                let _ = unbind_reuse_cache(&self.root);
            }
        }

        // The scan read the whole tree, so this generation answers what was
        // queued before it, and nothing queued since.
        if let Err(error) =
            self.store
                .clear_pending_superseded(devmap_store::PendingSupersede::WholeTreeThrough(
                    &queued_before,
                ))
        {
            warn!("could not retire the paths this build answered: {error}");
        }

        let _ = self.store.finalize_build_ms(generation_id, build_started);
        if let Err(error) = self.store.renew_fts_watermark() {
            warn!("search index: could not renew the integrity watermark: {error}");
        }
        let persist_seconds = persist_started.elapsed().as_secs_f64();

        let dead_candidates = analysis
            .dead_symbols
            .iter()
            .filter(|d| !d.is_exempt)
            .count();
        let files_indexed = analysis.total_files;
        let symbols = analysis.total_symbols;
        let edges = analysis.total_edges;
        let communities = analysis.communities.len();
        let unresolved_calls = analysis.unresolved_calls;
        let resolution_rate = analysis.resolution_rate.clone();

        if !disabled_rung {
            let mut stamped_arch = architecture;
            stamped_arch.generation_id = generation_id;
            self.warm_cache.retain(WarmWorkspaceEntry {
                key: WarmWorkspaceKey {
                    repo_root: root,
                    generation_id,
                    package_manifest_fingerprint: manifest_fingerprint,
                },
                project_manifests: manifests,
                go_dirs_incomplete,
                resolver,
                resolution_state,
                resolution_state_scoped: scoped_resolution_slice,
                analysis,
                architecture: stamped_arch,
                precomputed_intel: precomputed_intel.unwrap_or_default(),
                symbol_sizes,
                estimated_bytes: 0,
                last_accessed: std::time::Instant::now(),
            });
        } else {
            self.warm_cache.invalidate(&root);
        }

        let total_seconds = build_started.elapsed().as_secs_f64();
        Ok(serde_json::json!({
            "generation_id": generation_id,
            "warm_daemon": true,
            "warm_cache_hit": warm_cache_hit,
            "delta_resolution": delta_resolution_used,
            "incremental_analysis": incremental_analysis,
            "files_indexed": files_indexed,
            "files_resolved": files_resolved,
            "symbols": symbols,
            "edges": edges,
            "dead_candidates": dead_candidates,
            "communities": communities,
            "unresolved_calls": unresolved_calls,
            "resolution_rate": resolution_rate,
            "timings": {
                "total_seconds": total_seconds,
                "stages": [
                    { "stage": "extract:files", "seconds": extract_seconds, "sub": [] },
                    { "stage": "resolving", "seconds": resolve_seconds, "sub": [] },
                    { "stage": "analyzing", "seconds": analyze_seconds, "sub": [] },
                    {
                        "stage": "persisting",
                        "seconds": persist_seconds,
                        "sub": [
                            { "stage": "persist:write", "seconds": write_seconds, "sub": [] },
                            { "stage": "persist:prune_generations", "seconds": prune_gen_seconds, "sub": [] },
                            { "stage": "persist:prune_extractions", "seconds": prune_ext_seconds, "sub": [] },
                            { "stage": "persist:vacuum", "seconds": vacuum_seconds, "sub": [] }
                        ]
                    }
                ]
            }
        }))
    }

    /// Establish a verified whole-tree freshness verdict for the generation a
    /// drain just wrote, so the next query envelope reports `true` (or an honest
    /// `false`) instead of `null` until somebody asks for `status`.
    ///
    /// This is `Store::status` itself, not a shortcut: a batch drain re-read only
    /// the paths it claimed, so the digest it wrote proves nothing about the rest
    /// of the tree, and only a walk compared with the stored hashes can. `status`
    /// already refuses to certify while `pending_paths` is non-empty and
    /// re-checks the generation and the queue after its walk, so an edit that
    /// lands mid-drain or mid-walk leaves the queue non-empty and no verdict is
    /// recorded; `query_source_freshness` additionally refuses to replay one
    /// while the queue is non-empty. The returned duration is what the walk took.
    ///
    /// The loop does not call this once per drain: it waits for the queue to
    /// stay quiet for [`DEFAULT_FRESHNESS_SETTLE`] (see
    /// [`Self::freshness_walk_blocked`]), so a storm costs one walk. The walk
    /// reads `walk_cancel` and returns an error, recording no verdict, when
    /// the daemon is leaving.
    /// Test entry. Production drains call [`Self::refresh_freshness_verdict_with`]
    /// with the walk token; this wrapper only exists so a test can ask for the
    /// daemon's own cancel without threading it through.
    #[cfg(test)]
    fn refresh_freshness_verdict(&self) -> anyhow::Result<Duration> {
        self.refresh_freshness_verdict_with(&self.walk_cancel)
    }

    /// [`Self::refresh_freshness_verdict`] reading `cancel`, the walk's own
    /// token (see [`Self::begin_walk_token`]).
    fn refresh_freshness_verdict_with(
        &self,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> anyhow::Result<Duration> {
        let started = std::time::Instant::now();
        self.freshness_walks
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        #[cfg(test)]
        if let Some(probe) = &self.freshness_probe {
            probe();
        }
        self.store.status_cancellable("daemon", cancel)?;
        let elapsed = started.elapsed();
        tracing::debug!("post-drain freshness verification took {elapsed:?}");
        Ok(elapsed)
    }

    /// Refresh on-disk consumer artifacts (`repo_map.json`, `<db>.artifacts.json`,
    /// and existing `code_graph.json` / marker-guarded guides) from the latest
    /// committed SQLite generation, outside the SQLite writer lock.
    fn refresh_artifacts_with(
        &self,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> anyhow::Result<Option<devmap_query::ConsumerArtifactOutcome>> {
        self.artifact_refreshes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        #[cfg(test)]
        if let Some(probe) = &self.artifact_probe {
            probe();
        }
        let Some(db_path) = self.store_path.as_deref().or_else(|| self.store.path()) else {
            return Ok(None);
        };
        let output = devmap_extract::paths::repo_map_path(&self.root);
        let graph_output = devmap_extract::paths::code_graph_path(&self.root);
        let include_code_graph = graph_output.is_file();
        let outcome = devmap_query::write_consumer_artifacts_default(
            &self.store,
            devmap_query::ConsumerArtifactRequest {
                path: &self.root,
                db: db_path,
                output: &output,
                graph_output: &graph_output,
                compact_graph_output: None,
                include_code_graph,
                force: false,
                supplied_stamps: None,
                inventory: devmap_query::freshness::InventoryLimits::default(),
                guides: devmap_query::GuideRefreshMode::ExistingOnly,
                cancel: Some(cancel),
                build_cancel: Some(&self.build_cancel),
            },
        )?;
        Ok(Some(outcome))
    }

    /// Whether a freshness walk started now would be wasted: an edit is queued
    /// in the store, or the watcher holds one it has not queued yet. Either way
    /// the walk's verdict would be discarded (`status` refuses to certify over a
    /// non-empty queue and `query_source_freshness` refuses to replay one), and
    /// the drain that follows will arm a new walk.
    ///
    /// A queue that cannot be read counts as not quiet: a check that could not
    /// run must not start the expensive one.
    fn freshness_walk_blocked(&self) -> bool {
        self.watch_backlog.is_busy() || !matches!(self.store.queued_path_count(), Ok(0))
    }

    /// Discovery, hashing and SQLite work must not occupy the IPC executor.
    /// Startup and later repair sweeps share this path, including runtimes
    /// with a single worker. The durable queue remains the commit boundary.
    async fn reconcile_in_background(&self) -> anyhow::Result<usize> {
        let worker = self.clone();
        tokio::task::spawn_blocking(move || worker.reconcile_connect_time())
            .await
            .map_err(|error| anyhow::anyhow!("reconcile worker failed: {error}"))?
    }

    /// Long-lived loop: file watcher enqueues durable pending paths; idle poll drains them.
    /// Does not return until cancelled / fatal error / idle retirement.
    ///
    /// The IPC listener binds *before* the connect-time reconcile. Reconcile
    /// hashes the whole source tree, which on any real repository takes
    /// seconds; binding first means `status` answers immediately from the last
    /// committed generation (honestly reporting the pending work), instead of
    /// clients seeing a dead endpoint for the entire sweep — the Python client
    /// gave up and killed the daemon it had just spawned after three seconds,
    /// then fell back to re-doing the work through the CLI, on every call.
    pub async fn run_loop(&self) -> anyhow::Result<()> {
        if let Some(previous) = self.store.bind_repo_root(&self.root)? {
            info!(
                "store rebound from {previous:?}, which no longer exists, to {}",
                self.root.display()
            );
        }
        // Captured *first*, before the IPC endpoint binds, because the window
        // between binding and here is not empty: `reconcile_connect_time`
        // sweeps the tree in it, which on a large repository is seconds during
        // which the socket is already visible to clients.
        //
        // Captured after that bind, a binary replaced during startup is read
        // back as the baseline — `started_as == current` from then on — and the
        // daemon serves the old kernel for the rest of its life believing it is
        // current. That is the exact failure the retirement check exists to
        // prevent, reachable through the check itself. And a rebuild lands in
        // that window precisely when it is most likely: rebuilding is what
        // restarts the tooling that spawns this daemon.
        //
        // It also makes the check testable. A test can synchronise on the
        // endpoint coming up — see [`Self::wait_until_serving`] — and has no
        // way to observe a capture that happens after that, so
        // `daemon_binary_retirement.rs` was failing whenever a cold binary made
        // startup slow enough for its `advance_modification_time` to land
        // inside the window.
        let started_as = executable_identity();
        info!(
            "DevMap daemon started for {:?} (batch_limit={})",
            self.root, self.batch_limit
        );
        if let Some(limit) = self.resolved_max_idle() {
            info!(
                "daemon retires after {limit:?} with no requests, pending work or \
                 watcher events (DEVMAP_MAX_IDLE_SECS=0 disables)"
            );
        } else {
            info!("bounded-idle retirement disabled (DEVMAP_MAX_IDLE_SECS=0)");
        }

        let mut state_val = crate::protocol::ServeState::with_identity(
            crate::protocol::ServeIdentity {
                build_id: self.build_id.clone(),
                store_path: self.store_path.clone(),
                started_executable: started_as.clone(),
            },
            Arc::clone(&self.shutdown),
        );
        state_val.owner_root = Some(self.root.clone());
        if self.ipc_build_enabled {
            let build_daemon = self.clone();
            state_val.build_handler =
                Some(Arc::new(move |req| build_daemon.run_incremental_build(req)));
        }
        state_val.cache_sync.seed_from_env();
        let state = Arc::new(state_val);
        state.unapplied.begin_initial_sweep();
        let max_idle = self.resolved_max_idle();

        // Installed before the endpoint is bound, so a signal arriving at any
        // point after it exists is queued rather than missed — and so this
        // failure, which is fatal, happens while there is still no socket on
        // disk to strand. A daemon that cannot install them is a daemon whose
        // socket a `kill` would leave behind.
        let preinstalled = self
            .preinstalled_signals
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        let mut signals = match preinstalled {
            Some(signals) => signals,
            None => ShutdownSignals::install()?,
        };

        let store = Arc::clone(&self.store);
        let root = self.root.clone();
        // The watcher canonicalizes its own root, so the absolute paths it
        // emits are canonical-rooted; normalise against the same form or every
        // event from a symlinked tree looks like an escape.
        let enqueue_root = self
            .root
            .canonicalize()
            .unwrap_or_else(|_| self.root.clone());
        let watcher_state = Arc::clone(&state);
        // This daemon's own socket, endpoint lock, `<db>.artifacts.json` stamp,
        // and `<db>.csr` graph sidecar (plus their atomic temp-file siblings),
        // which it creates, renames, and unlinks itself. See `DaemonOwnArtifacts`.
        let own_store_path = self
            .store_path
            .clone()
            .or_else(|| self.store.db_path().map(std::path::Path::to_path_buf));
        let own_artifacts = Arc::new(DaemonOwnArtifacts::new(
            &self.ipc_path,
            own_store_path.as_deref(),
        ));
        let callback_own_artifacts = Arc::clone(&own_artifacts);
        let watch_backlog = self.watch_backlog.clone();
        let _watcher = start_file_watcher_observed_excluding(
            root,
            move |paths| {
                let paths: Vec<String> = paths
                    .into_iter()
                    .filter(|path| !callback_own_artifacts.matches(std::path::Path::new(path)))
                    .collect();
                if paths.is_empty() {
                    return;
                }
                if crate::diag::enabled() {
                    crate::diag::event("t2c_callback", &format!("{paths:?}"));
                }
                watcher_state.activity.touch();
                // K1(a): the watcher emits *absolute* paths while the connect-time
                // sweep emits repo-relative ones, and the queue used to store both
                // verbatim. That is how this repository's store came to hold 64
                // rows naming a directory the checkout had moved out of, none of
                // which any drain could process and nothing could delete. Both
                // producers now write the same canonical, root-checked form.
                note_watch_batch(&paths, &watcher_state.unapplied, |paths| {
                    Ok(store.enqueue_pending_paths_under_root(&enqueue_root, paths)?)
                });
                if crate::diag::enabled() {
                    crate::diag::event("t2d_enqueued", &format!("{paths:?}"));
                }
            },
            watch_backlog,
            move |path| own_artifacts.matches(path),
        )?;
        // From here an edit the watcher sees queues a path and ends the
        // store's remembered freshness verdict, so verdicts remembered now are
        // not aged out. The guard clears it however this loop leaves.
        let _watching = WatcherLive::mark(&self.store);

        // IPC queries read through a bounded pool of read-only handles sharing
        // `self.store`'s live-watcher and freshness state, while the watcher
        // callback and background drain worker keep `self.store` for writes.
        let reader_pool_path = self
            .store_path
            .clone()
            .or_else(|| self.store.db_path().map(std::path::Path::to_path_buf));
        let reader_pool = Arc::new(crate::protocol::DaemonReaderPool::new(
            Arc::clone(&self.store),
            reader_pool_path,
        ));

        #[cfg(unix)]
        let mut ipc_task = AbortTaskOnDrop({
            let server = crate::protocol::UnixIpcServer::bind(&self.ipc_path)?;
            // The socket is on disk and listening the instant `bind` returns,
            // so this is where the endpoint is live — before the accept loop is
            // even spawned, exactly as a connecting client sees it.
            self.announce_serving();
            tokio::spawn(server.run_with_pool(reader_pool, Arc::clone(&state)))
        });

        #[cfg(windows)]
        let mut ipc_task = AbortTaskOnDrop({
            let state = Arc::clone(&state);
            let name = self.ipc_path.to_string_lossy().into_owned();
            // The named pipe's first instance is created inside the loop rather
            // than before it, so the signal is handed down to the one place
            // that knows the endpoint exists. Latching it out here instead
            // would announce a spawned task, not a live endpoint.
            let serving = self.clone();
            tokio::spawn(async move {
                crate::protocol::run_named_pipe_with_pool(reader_pool, &name, state, || {
                    serving.announce_serving()
                })
                .await
            })
        });

        // Reconcile after the endpoint is live: a failure here is logged and
        // survived rather than fatal. Queries keep answering from the last
        // committed generation, and the drain loop still replays whatever was
        // enqueued before the failure; a daemon that refused to serve until
        // its startup sweep succeeded turned one unreadable path into a full
        // map outage.
        let sweep_watermark = state.unapplied.sweep_watermark();
        match self.reconcile_in_background().await {
            Ok(reconciled) => {
                if reconciled > 0 {
                    info!("connect-time sweep enqueued {reconciled} changed path(s)");
                }
                // The sweep is the only pass that compares every source's
                // content hash against the stored generation, so a completed
                // one is the one thing entitled to retire a record of edits
                // this daemon could not write down: whatever those batches
                // named is now either indexed or queued by name. Nothing else
                // clears it — a later ordinary enqueue that happens to succeed
                // says nothing about the paths an earlier one dropped.
                state.unapplied.cleared_by_sweep(sweep_watermark);
            }
            // The sweep is itself an enqueue, so a store that refuses writes
            // refuses this too — and then the startup pass that would have
            // caught up with the tree did not happen either. Recorded rather
            // than only logged, for the same reason the watcher's failure is.
            Err(err) => {
                warn!("connect-time sweep failed; serving stale generation: {err}");
                state.unapplied.record(0, &err);
            }
        }

        let maintenance_store = Arc::clone(&self.store);
        let maintenance_root = self.root.clone();
        let _maintenance_task = AbortTaskOnDrop(tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(300));
            // Skip the immediate t=0 tick so daemon startup does not emit a
            // checkpoint and writer-lock write alongside initial reconcile.
            interval.tick().await;
            loop {
                interval.tick().await;
                match maintenance_store.checkpoint_wal() {
                    Ok(result) if result.busy != 0 => warn!(
                        "WAL checkpoint remained busy after {:?} fallback: {}/{} frames checkpointed",
                        result.mode, result.checkpointed_frames, result.log_frames
                    ),
                    Ok(_) => {}
                    Err(err) => warn!("WAL checkpoint failed: {err}"),
                }
                // K13: reclaim is a write. Take the same cross-process writer
                // lock a build takes, so a maintenance vacuum and a concurrent
                // `devmap build` queue instead of racing on SQLite's busy
                // timeout. The wait is short and a miss is skipped rather than
                // retried: this loop runs every five minutes, so losing one
                // pass costs nothing, while blocking a build for a minute to
                // reclaim pages would be the wrong trade.
                match maintenance_store.lock_writer(Duration::from_secs(5)) {
                    Ok(_writer) => {
                        if let Err(err) = vacuum(&maintenance_store, &maintenance_root) {
                            warn!("vacuum_if_needed failed: {err}");
                        }
                    }
                    Err(err) => {
                        info!("skipping maintenance vacuum; another writer holds the store: {err}")
                    }
                }
            }
        }));

        let mut ticker = tokio::time::interval(self.idle_poll);
        // Far enough in the past that the first tick after a dropped batch
        // repairs immediately rather than waiting out a full interval the
        // failure had nothing to do with.
        let mut last_resweep = std::time::Instant::now()
            .checked_sub(RESWEEP_INTERVAL)
            .unwrap_or_else(std::time::Instant::now);
        let mut consecutive_failures = 0u32;
        let mut warned_unmetered = false;
        let mut next_attempt = tokio::time::Instant::now();
        // The post-drain freshness walk is a deferred job, not a step of the
        // drain: a drain that did work arms `verdict_due`, every further
        // drain or pending edit pushes it back, and only a queue that has
        // stayed quiet for the settle window starts the walk. The walk is
        // polled by the select below rather than awaited in the tick, so a
        // drain, a request or a shutdown never waits behind it.
        if !self.build_cancel.is_cancelled() {
            self.walk_cancel
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
        let mut verdict_due: Option<tokio::time::Instant> = None;
        let mut verdict_walk: Option<tokio::task::JoinHandle<anyhow::Result<Duration>>> = None;
        let mut walk_token: Option<Arc<std::sync::atomic::AtomicBool>> = None;
        enum CacheSyncJobOutcome {
            Pull(Result<(), String>),
            Push {
                generation: Option<u32>,
                result: Result<(), String>,
            },
        }
        let mut cache_push_due: Option<tokio::time::Instant> = None;
        let mut cache_sync_task: Option<tokio::task::JoinHandle<CacheSyncJobOutcome>> = None;
        if state.cache_sync.take_pull_request() {
            if let Some(creds) = state.cache_sync.credentials() {
                state.cache_sync.begin_pull();
                let runner = Arc::clone(&self.cache_sync_runner);
                let root = self.root.clone();
                cache_sync_task = Some(tokio::task::spawn_blocking(move || {
                    let res = runner
                        .run_pull(&root, &creds)
                        .map_err(|err| crate::cache_sync::scrub_secrets(&err.to_string(), &creds));
                    CacheSyncJobOutcome::Pull(res)
                }));
            }
        }
        let mut artifact_due: Option<tokio::time::Instant> = None;
        let mut artifact_refresh: Option<
            tokio::task::JoinHandle<anyhow::Result<Option<devmap_query::ConsumerArtifactOutcome>>>,
        > = None;
        let mut artifact_token: Option<Arc<std::sync::atomic::AtomicBool>> = None;
        // An untouched activity record means no consumer ever spoke to this
        // daemon — idle time runs from loop start, not from zero. That is the
        // orphan case: spawned, used once, client died, nothing left to ask.
        let started_at = std::time::Instant::now();
        // Every way out of this loop is a `break` carrying a [`LoopExit`], and
        // the single release below is the only caller of
        // `release_ipc_endpoint`. Two of the six exits — the binary-replacement
        // retirement and the idle retirement, the latter being the *routine*
        // one — used to `return` straight out and skip it, which is how the
        // orderly path arrived at the same stale-socket state a `kill -9`
        // leaves. Adding a `return` here would reintroduce that; there is
        // nothing to return to but the `break`.
        let exit = loop {
            tokio::select! {
                result = &mut ipc_task.0 => {
                    break LoopExit::IpcTaskEnded(
                        result
                            .map_err(|error| anyhow::anyhow!("IPC task join failed: {error}"))
                            .and_then(|served| served),
                    );
                }
                // Both shutdown routes converge here. Without them the socket
                // file was removed only by `UnixIpcServer`'s `Drop`, which a
                // signal never reaches: `kill` ended the process where it stood
                // and left `/tmp/devmap-*/ipc.sock` on disk, so the next
                // daemon's start hung on the liveness probe deciding whether
                // the corpse was alive.
                signal = signals.recv() => {
                    info!(
                        "{signal} received; releasing the IPC endpoint and exiting \
                         (pending work stays queued in the store)"
                    );
                    break LoopExit::ReleaseEndpoint(Ok(()));
                }
                _ = self.shutdown.notified() => {
                    info!(
                        "shutdown requested; releasing the IPC endpoint and exiting \
                         (pending work stays queued in the store)"
                    );
                    break LoopExit::ReleaseEndpoint(Ok(()));
                }
                joined = async {
                    match verdict_walk.as_mut() {
                        Some(walk) => walk.await,
                        None => std::future::pending().await,
                    }
                }, if verdict_walk.is_some() => {
                    verdict_walk = None;
                    let drain_cancelled = walk_token.take().is_some_and(|token| {
                        token.load(std::sync::atomic::Ordering::SeqCst)
                    });
                    match joined {
                        Ok(Ok(_)) => {}
                        // The daemon is leaving; the walk stopped on request.
                        Ok(Err(_)) if self.walk_cancel.load(std::sync::atomic::Ordering::SeqCst) => {}
                        // A drain cancelled it: nothing was recorded, and the
                        // next quiet window starts a new walk.
                        Ok(Err(_)) if drain_cancelled => {
                            verdict_due.get_or_insert(
                                tokio::time::Instant::now() + self.freshness_settle,
                            );
                        }
                        Ok(Err(error)) => warn!(
                            "post-drain freshness verification failed; envelopes stay \
                             unverified until `status` runs: {error}"
                        ),
                        Err(error) => warn!(
                            "post-drain freshness verification task failed: {error}"
                        ),
                    }
                }
                _ = state.cache_sync.notified(), if cache_sync_task.is_none() => {
                    if state.cache_sync.take_pull_request() {
                        if let Some(creds) = state.cache_sync.credentials() {
                            state.cache_sync.begin_pull();
                            let runner = Arc::clone(&self.cache_sync_runner);
                            let root = self.root.clone();
                            cache_sync_task = Some(tokio::task::spawn_blocking(move || {
                                let res = runner.run_pull(&root, &creds).map_err(|err| {
                                    crate::cache_sync::scrub_secrets(&err.to_string(), &creds)
                                });
                                CacheSyncJobOutcome::Pull(res)
                            }));
                        }
                    }
                }
                joined = async {
                    match cache_sync_task.as_mut() {
                        Some(task) => task.await,
                        None => std::future::pending().await,
                    }
                }, if cache_sync_task.is_some() => {
                    cache_sync_task = None;
                    match joined {
                        Ok(CacheSyncJobOutcome::Pull(outcome)) => {
                            if let Err(ref err) = outcome {
                                warn!("background devmap cache pull failed: {err}");
                            }
                            state.cache_sync.finish_pull(outcome);
                        }
                        Ok(CacheSyncJobOutcome::Push { generation, result }) => {
                            if let Err(ref err) = result {
                                warn!("background devmap cache push failed: {err}");
                            }
                            state.cache_sync.finish_push(generation, result);
                        }
                        Err(error) => {
                            warn!("background devmap cache sync task failed: {error}");
                            state.cache_sync.finish_pull(Err(format!("cache sync task failed: {error}")));
                        }
                    }
                }
                joined = async {
                    match artifact_refresh.as_mut() {
                        Some(refresh) => refresh.await,
                        None => std::future::pending().await,
                    }
                }, if artifact_refresh.is_some() => {
                    artifact_refresh = None;
                    let drain_cancelled = artifact_token.take().is_some_and(|token| {
                        token.load(std::sync::atomic::Ordering::SeqCst)
                    });
                    match joined {
                        Ok(Ok(Some(outcome))) => {
                            if !outcome.artifacts_unchanged {
                                tracing::debug!(
                                    "post-drain artifact refresh wrote generation #{} ({})",
                                    outcome.generation_id,
                                    outcome.output.display()
                                );
                            }
                        }
                        Ok(Ok(None)) => {}
                        Ok(Err(_))
                            if self.walk_cancel.load(std::sync::atomic::Ordering::SeqCst)
                                || self.build_cancel.is_cancelled() => {}
                        Ok(Err(ref error))
                            if drain_cancelled
                                && error.is::<devmap_query::ArtifactWriteCancelled>() =>
                        {
                            artifact_due.get_or_insert(
                                tokio::time::Instant::now() + self.freshness_settle,
                            );
                        }
                        Ok(Err(error)) => warn!(
                            "post-drain artifact refresh failed; store remains current: {error}"
                        ),
                        Err(error) => warn!(
                            "post-drain artifact refresh task failed: {error}"
                        ),
                    }
                }
                _ = ticker.tick() => {
                    // Evict warm workspace state that has been idle past the
                    // configured idle timeout so long-lived daemons bound RSS.
                    let evicted = self.warm_cache.evict_idle();
                    if evicted > 0 {
                        debug!("warm_state: evicted {evicted} idle workspace snapshot(s)");
                    }
                    // Exit when there is nothing left to serve. Checked before
                    // every other rule on this tick, because a daemon whose
                    // tree or store is gone has no correct answer to give and
                    // no idle bound that would ever end it — the watcher keeps
                    // firing on the deletion and the drain keeps failing, so it
                    // never looks idle.
                    if let Some(reason) = self.vanished_reason() {
                        info!(
                            "{reason}; releasing the IPC endpoint and exiting \
                             (nothing left to serve)"
                        );
                        break LoopExit::ReleaseEndpoint(Ok(()));
                    }
                    // Retire when the binary that started this process has been
                    // replaced on disk.
                    //
                    // The IPC handshake checks `PROTOCOL_VERSION`, which is a
                    // wire-format number, not a build identity — it does not
                    // move when the kernel is rebuilt. So a daemon started
                    // before a `cargo build` keeps answering from the old code
                    // for up to its full idle bound (30 minutes by default),
                    // and every client gets pre-fix answers from a tree that
                    // has been fixed. Observed exactly that while fixing the
                    // oversized-search-hit bug: the rebuilt kernel returned the
                    // match, the daemon in front of it kept returning nothing,
                    // and the difference was invisible from either side.
                    //
                    // Identity is (size, mtime) rather than a version string,
                    // for the reason `find_engine_binary` already documents:
                    // every build of this workspace reports `devmap 0.1.0`, so
                    // a version cannot distinguish two of them.
                    //
                    // Unlike the idle bound below, this does **not** wait for
                    // the pending queue to drain.
                    //
                    // The idle bound waits because retiring mid-queue would
                    // stall the resync until some future client respawned us.
                    // That reasoning inverts here: draining under a superseded
                    // binary means the old kernel writes the generation, which
                    // is the outcome this check exists to prevent. The queue is
                    // persisted in the store, not held in memory, so the daemon
                    // the next client spawns picks up exactly the same paths and
                    // drains them with the new kernel — nothing is lost by
                    // leaving now.
                    //
                    // Waiting would also make the check unreliable precisely
                    // where it matters most: on a repository busy enough that
                    // the queue never empties, a stale daemon would serve old
                    // answers indefinitely.
                    // A daemon that knows it dropped edits can repair itself,
                    // and until it does it is stuck: `UnappliedEdits` is
                    // retired only by a completed sweep, so without this the
                    // honest `is_fresh: false` persists until an operator
                    // restarts the process — correct, and permanently degraded
                    // over a condition that has usually already cleared. The
                    // full volume that dropped the batch is emptied, the
                    // read-only mount is remounted, and nothing notices.
                    //
                    // The sweep is the right repair and not merely a retry: it
                    // is the only pass that compares every source's content
                    // hash against the stored generation, so it re-finds
                    // whatever the dropped batches named without needing to
                    // know what that was — which is exactly the thing that was
                    // lost. It is also already idempotent, because it is what
                    // startup runs.
                    //
                    // Bounded by `RESWEEP_INTERVAL` rather than run every tick:
                    // `idle_poll` is sub-second, the sweep walks the whole tree,
                    // and a store still refusing writes would turn a repair
                    // into a hot loop. Attempted only while degraded, so a
                    // healthy daemon pays nothing.
                    if should_resweep(&state.unapplied, last_resweep, std::time::Instant::now())
                    {
                        last_resweep = std::time::Instant::now();
                        let sweep_watermark = state.unapplied.sweep_watermark();
                        match self.reconcile_in_background().await {
                            Ok(reconciled) => {
                                info!(
                                    "re-swept the tree after edits this daemon could not \
                                     record; {reconciled} changed path(s) queued; \
                                     refusals arriving during the sweep remain recorded"
                                );
                                state.unapplied.cleared_by_sweep(sweep_watermark);
                            }
                            // Still refused. The record stands, which is the
                            // point: a repair that could not run must not
                            // report what one that ran and succeeded reports.
                            Err(err) => warn!(
                                "re-sweep after unrecorded edits failed; this daemon stays \
                                 stale and will try again in {RESWEEP_INTERVAL:?}: {err}"
                            ),
                        }
                    }
                    if should_retire_for_new_binary(&started_as, &executable_identity()) {
                        info!(
                            "devmap binary changed on disk since this daemon started; \
                             retiring so the next client gets the current kernel \
                             (pending work stays queued in the store)"
                        );
                        break LoopExit::ReleaseEndpoint(Ok(()));
                    }
                    if let Some(limit) = max_idle {
                        let idle_for = state
                            .activity
                            .idle_for()
                            .unwrap_or_else(|| started_at.elapsed());
                        if idle_for >= limit {
                            // Pending work keeps the daemon alive through its
                            // idle bound: retiring mid-queue would stall the
                            // resync until some future client respawned us.
                            //
                            // A store that cannot answer is not evidence that
                            // the queue is empty, so it ends the loop through
                            // the release rather than through `?`.
                            match self.store.get_pending_paths() {
                                Ok(pending) if pending.is_empty() => {
                                    info!(
                                        "no IPC request, pending work or watcher event \
                                         for {idle_for:?}; retiring daemon"
                                    );
                                    break LoopExit::ReleaseEndpoint(Ok(()));
                                }
                                Ok(_) => {}
                                Err(error) => {
                                    break LoopExit::ReleaseEndpoint(Err(error.into()));
                                }
                            }
                        }
                    }
                    if cache_sync_task.is_none() {
                        if state.cache_sync.take_pull_request() {
                            if let Some(creds) = state.cache_sync.credentials() {
                                state.cache_sync.begin_pull();
                                let runner = Arc::clone(&self.cache_sync_runner);
                                let root = self.root.clone();
                                cache_sync_task = Some(tokio::task::spawn_blocking(move || {
                                    let res = runner.run_pull(&root, &creds).map_err(|err| {
                                        crate::cache_sync::scrub_secrets(&err.to_string(), &creds)
                                    });
                                    CacheSyncJobOutcome::Pull(res)
                                }));
                            }
                        } else if let Some(due) = cache_push_due {
                            let now = tokio::time::Instant::now();
                            if now >= due {
                                if self.freshness_walk_blocked() {
                                    cache_push_due = Some(now + self.cache_push_debounce);
                                } else {
                                    // Without a relay it stays due: the store may settle
                                    // before the client that configures one attaches.
                                    if let Some(creds) = state.cache_sync.credentials() {
                                        cache_push_due = None;
                                        let latest_gen = self
                                            .store
                                            .status("daemon")
                                            .ok()
                                            .and_then(|s| s.latest_generation);
                                        if latest_gen.is_some()
                                            && latest_gen != state.cache_sync.last_synced_generation()
                                        {
                                            state.cache_sync.begin_push();
                                            let runner = Arc::clone(&self.cache_sync_runner);
                                            let root = self.root.clone();
                                            cache_sync_task =
                                                Some(tokio::task::spawn_blocking(move || {
                                                    let res = runner
                                                        .run_push(&root, &creds)
                                                        .map_err(|err| {
                                                            crate::cache_sync::scrub_secrets(
                                                                &err.to_string(),
                                                                &creds,
                                                            )
                                                        });
                                                    CacheSyncJobOutcome::Push {
                                                        generation: latest_gen,
                                                        result: res,
                                                    }
                                                }));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if verdict_walk.is_none() {
                        if let Some(due) = verdict_due {
                            let now = tokio::time::Instant::now();
                            if now >= due {
                                if self.freshness_walk_blocked() {
                                    // Work is queued or arriving: this walk's
                                    // verdict would be discarded. Wait out a
                                    // fresh settle window instead.
                                    verdict_due = Some(now + self.freshness_settle);
                                } else {
                                    verdict_due = None;
                                    let worker = self.clone();
                                    let token = self.begin_walk_token();
                                    walk_token = Some(Arc::clone(&token));
                                    verdict_walk = Some(tokio::task::spawn_blocking(move || {
                                        worker.refresh_freshness_verdict_with(&token)
                                    }));
                                }
                            }
                        }
                    }
                    if artifact_refresh.is_none() {
                        if let Some(due) = artifact_due {
                            let now = tokio::time::Instant::now();
                            if now >= due {
                                if self.freshness_walk_blocked() {
                                    artifact_due = Some(now + self.freshness_settle);
                                } else {
                                    artifact_due = None;
                                    let worker = self.clone();
                                    let token = self.begin_artifact_token();
                                    artifact_token = Some(Arc::clone(&token));
                                    artifact_refresh = Some(tokio::task::spawn_blocking(move || {
                                        worker.refresh_artifacts_with(&token)
                                    }));
                                }
                            }
                        }
                    }
                    if tokio::time::Instant::now() < next_attempt {
                        continue;
                    }
                    // A drain with work changes the tree a walk in flight is
                    // comparing, and that walk's verdict would be discarded:
                    // stop it now rather than let it burn CPU. An idle tick
                    // (empty queue) changes nothing and leaves it be.
                    if verdict_walk.is_some() && self.freshness_walk_blocked() {
                        self.cancel_walk_for_drain();
                    }
                    if artifact_refresh.is_some() && self.freshness_walk_blocked() {
                        self.cancel_artifact_for_drain();
                    }
                    let written_before = self.written_bytes();
                    let drain_started = std::time::Instant::now();
                    let worker = self.clone();
                    let mut drain = tokio::task::spawn_blocking(move || {
                        worker.drain_pending_batch()
                    });
                    // The drain is awaited inside this arm, so the shutdown and
                    // signal arms above cannot run until it returns. Race them
                    // here: either one trips `build_cancel`, which the blocking
                    // extraction reads, and the drain is then awaited briefly
                    // (it stops at its next file) before the loop exits.
                    let mut stopping = false;
                    let joined = tokio::select! {
                        joined = &mut drain => joined,
                        signal = signals.recv() => {
                            info!(
                                "{signal} received during a drain; cancelling it and \
                                 exiting (pending work stays queued in the store)"
                            );
                            stopping = true;
                            self.build_cancel.cancel();
                            drain.await
                        }
                        _ = self.shutdown.notified() => {
                            info!(
                                "shutdown requested during a drain; cancelling it and \
                                 exiting (pending work stays queued in the store)"
                            );
                            stopping = true;
                            self.build_cancel.cancel();
                            drain.await
                        }
                    };
                    if stopping {
                        if let Err(error) = &joined {
                            warn!("pending drain task failed while stopping: {error}");
                        }
                        break LoopExit::ReleaseEndpoint(Ok(()));
                    }
                    let drain_result = joined
                        .map_err(|error| anyhow::anyhow!("pending drain task failed: {error}"))
                        .and_then(|result| result);
                    // Charge the drain's writes against the budget, whatever it
                    // returned: a generation write that failed and rolled back
                    // still wrote its WAL frames. See
                    // [`DEFAULT_DRAIN_WRITE_BUDGET`].
                    let pause = match (written_before, self.written_bytes()) {
                        (Some(before), Some(after)) => {
                            let wrote = after.saturating_sub(before);
                            let pause = drain_pause(wrote, self.drain_write_budget);
                            if pause >= Duration::from_secs(1) {
                                info!(
                                    "drain wrote {wrote} bytes; next drain in {pause:?} to hold \
                                     {} bytes/s of disk writes",
                                    self.drain_write_budget
                                );
                            }
                            pause
                        }
                        // No counter on this platform, or it could not be read:
                        // the writes are unmeasured, not zero. Pace by the time
                        // the drain took instead, which holds the loop to at most
                        // half its time spent writing, and say so once.
                        _ => {
                            if !warned_unmetered {
                                warned_unmetered = true;
                                warn!(
                                    "this process's disk-write counter cannot be read; pacing \
                                     drains by their duration instead of the bytes they write"
                                );
                            }
                            drain_started.elapsed().min(MAX_DRAIN_PAUSE)
                        }
                    };
                    next_attempt = tokio::time::Instant::now() + pause;
                    if crate::diag::enabled() {
                        if let Ok(n) = &drain_result {
                            if *n > 0 {
                                crate::diag::event(
                                    "t4_drain_done",
                                    &format!(
                                        "drained={n} took_ms={} pause_ms={}",
                                        drain_started.elapsed().as_millis(),
                                        pause.as_millis()
                                    ),
                                );
                            }
                        } else if let Err(err) = &drain_result {
                            crate::diag::event(
                                "t4_drain_err",
                                &format!(
                                    "err={err} took_ms={} pause_ms={}",
                                    drain_started.elapsed().as_millis(),
                                    pause.as_millis()
                                ),
                            );
                        }
                    }
                    match drain_result {
                        // The drain read the shutdown flag before this loop's
                        // own shutdown arm won the select. That is the
                        // shutdown, not a failed drain: no warning, no backoff.
                        Err(ref err) if is_cancelled_build(err) => {
                            info!(
                                "pending drain cancelled by shutdown; releasing the IPC \
                                 endpoint and exiting (pending work stays queued in the store)"
                            );
                            break LoopExit::ReleaseEndpoint(Ok(()));
                        }
                        Ok(0) => consecutive_failures = 0,
                        Ok(n) => {
                            consecutive_failures = 0;
                            info!("drained {n} pending path(s)");
                            // Only a drain that returned `Ok` gets here: a
                            // failed or cancelled one matched an arm above.
                            // Arm (or push back) the deferred walk. A walk
                            // already running describes the tree before this
                            // drain; it was cancelled when the drain began, and
                            // this arms the next one.
                            let settle_at = tokio::time::Instant::now() + self.freshness_settle;
                            verdict_due = Some(settle_at);
                            artifact_due = Some(settle_at);
                            cache_push_due =
                                Some(tokio::time::Instant::now() + self.cache_push_debounce);
                        }
                        Err(err) => {
                            // A failed drain is the loudest symptom of a
                            // deleted tree or store, and backing off means
                            // waiting up to 64 seconds before the next tick
                            // would notice. Ask now rather than schedule a
                            // retry against something that is gone.
                            if let Some(reason) = self.vanished_reason() {
                                info!(
                                    "pending drain failed and {reason}; releasing the \
                                     IPC endpoint and exiting (nothing left to serve): {err}"
                                );
                                break LoopExit::ReleaseEndpoint(Ok(()));
                            }
                            consecutive_failures = consecutive_failures.saturating_add(1);
                            let exponent = consecutive_failures.saturating_sub(1).min(6);
                            let delay = Duration::from_secs(1u64 << exponent).max(pause);
                            next_attempt = tokio::time::Instant::now() + delay;
                            warn!(
                                "pending drain failed (attempt {consecutive_failures}; retry in {delay:?}): {err}"
                            );
                        }
                    }
                }
            }
        };

        // Every exit stops a walk in flight instead of waiting for it: the
        // handle is dropped, not awaited, and the flag the walk reads tells its
        // blocking thread to return at the next directory entry.
        self.stop_walks();
        drop(verdict_walk);
        drop(artifact_refresh);

        match exit {
            // The IPC future has already completed, so `UnixIpcServer::drop`
            // has already run and the endpoint is gone. Awaiting the handle
            // again would poll a `JoinHandle` whose output was taken.
            LoopExit::IpcTaskEnded(result) => result,
            LoopExit::ReleaseEndpoint(result) => {
                release_ipc_endpoint(&mut ipc_task).await;
                result
            }
        }
    }
}

/// How [`Daemon::run_loop`] stopped, and therefore whether the IPC endpoint
/// still has to be released before the call resolves.
///
/// Two states rather than a bare `Result`, because "the endpoint is already
/// gone" and "the endpoint is still bound" are the only two shapes an exit can
/// have and the wrong one is invisible: `AbortTaskOnDrop` *schedules* the drop
/// that removes the socket, so a `return` that skips the await usually looks
/// fine in a test — the runtime gets around to it — and strands the socket in
/// production, where the process exits instead.
enum LoopExit {
    /// The IPC task ended on its own; its future is complete and its listener
    /// dropped with it.
    IpcTaskEnded(anyhow::Result<()>),
    /// Every other exit. The listener is still live and must be awaited away.
    ReleaseEndpoint(anyhow::Result<()>),
}

/// Identity of a repository's IPC endpoint.
///
/// # The formula, exactly
///
/// A second implementation has to reproduce this — the Python client derives
/// the same path without spawning anything, and when the two disagree each side
/// starts its own daemon against one store — so every step is stated rather
/// than implied:
///
/// 1. **Input**: the repository root, *canonicalized* (`realpath`): symlinks
///    resolved, `.`/`..` removed, absolute. Not the string the user typed.
/// 2. **Encoding**: that canonical path's bytes as UTF-8, with no trailing
///    separator and no terminator.
/// 3. **Hash**: FNV-1a, 64-bit. Offset basis `0xcbf29ce484222325`, prime
///    `0x100000001b3`; per byte, `hash = (hash XOR byte) * prime`, multiplication
///    wrapping at 64 bits. This is `devmap_extract::fnv1a64`, reused rather
///    than re-spelled so the constants have one definition.
/// 4. **Rendering**: lowercase hexadecimal, zero-padded to exactly 16 digits.
/// 5. **Directory**: `<system temp dir>/devmap-<hex>`, created mode `0700`.
/// 6. **Socket**: the file `ipc.sock` inside it. On Windows, the pipe
///    `\\.\pipe\devmap-<hex>` instead, with no directory.
///
/// `devmap serve --print-socket-path <root>` prints exactly this and creates
/// nothing, so the two implementations can be checked against each other.
///
/// FNV-1a rather than a cryptographic digest because this is a namespacing
/// hash, not a security boundary — the socket's protection is the `0700`
/// directory and the `0600` socket, not the unguessability of the name.
///
/// # Why canonical
///
/// It hashed the root *as written*, so `devmap serve .`, `devmap serve
/// /tmp/repo` and a symlinked path were three endpoints for one repository,
/// each with its own daemon on the same store.
///
/// Canonicalization that fails — the root does not exist, or is unreadable —
/// falls back to the path as given rather than to a wrong root: a
/// non-existent repository has no daemon to collide with, and refusing here
/// would turn a mistyped path into a startup crash instead of a clear "no such
/// directory" from the store.
pub fn ipc_identity_for(root: &std::path::Path) -> u64 {
    let canonical = root.canonicalize();
    let canonical = canonical.as_deref().unwrap_or(root);
    devmap_extract::fnv1a64(canonical.to_string_lossy().as_bytes())
}

/// `<temp_dir>/devmap-{ipc_identity_for(root):016x}/ipc.sock`.
///
/// The per-repository directory is created 0700 at bind time (see
/// `UnixIpcServer::bind`), so the socket is not merely owner-only itself but
/// sits behind an owner-only directory.
#[cfg(unix)]
pub fn default_ipc_path_for(root: &std::path::Path) -> std::path::PathBuf {
    std::env::temp_dir()
        .join(format!("devmap-{:016x}", ipc_identity_for(root)))
        .join("ipc.sock")
}

/// `\\.\pipe\devmap-{ipc_identity_for(root):016x}`.
#[cfg(windows)]
pub fn default_ipc_path_for(root: &std::path::Path) -> std::path::PathBuf {
    format!(r"\\.\pipe\devmap-{:016x}", ipc_identity_for(root)).into()
}

/// Record one watcher batch as pending work, or record that it could not be.
///
/// Split out of the watcher closure so the failing branch can be driven
/// deterministically — the same reason `collect_pending_path_with` and
/// `read_stable_source_with` take their I/O as a parameter. A store that refuses
/// writes is otherwise reproducible only with a full volume or a read-only
/// mount, and a branch reachable only by filling a disk is a branch that is
/// never tested.
///
/// The failing branch is the whole point. It used to be
/// `Err(err) => warn!("failed to enqueue pending paths: {err}")` and nothing
/// else, and the queue is the only place "this file changed" was ever written
/// down — so a store that would not take the write left `pending_count` at 0
/// and `status` answering `is_fresh: true` about a generation that no longer
/// described the tree. See [`crate::protocol::UnappliedEdits`] for the two
/// measurements that found it.
pub(crate) fn note_watch_batch<F>(
    paths: &[String],
    unapplied: &crate::protocol::UnappliedEdits,
    enqueue: F,
) where
    F: FnOnce(&[String]) -> anyhow::Result<devmap_store::PendingEnqueueReport>,
{
    match enqueue(paths) {
        Ok(report) => {
            for (path, reason) in &report.refused {
                warn!("watcher emitted a path outside the tree: {path:?} ({reason})");
            }
            info!("enqueued {} changed path(s)", report.enqueued.len());
        }
        Err(err) => {
            warn!(
                "failed to enqueue {} changed path(s); they are NOT in the index, and this \
                 daemon reports itself stale until a connect-time sweep succeeds: {err}",
                paths.len()
            );
            unapplied.record(paths.len(), &err);
        }
    }
}

/// The daemon's own runtime artifacts, in the form the watcher emits.
///
/// `watcher_never_reports_its_own_database_files` establishes the rule for the
/// store: a daemon must not report its own files as repository changes. The IPC
/// endpoint is the same class of thing and was not covered, because in the
/// default layout it lives under `std::env::temp_dir()` and never falls inside a
/// watched tree — `--socket` is what puts it there, and `serve_stress`'s fixture
/// is what does.
///
/// It surfaced only once the watcher started flushing its buffer on the way out:
/// `UnixIpcServer::drop` unlinks the socket during shutdown, the watcher sees a
/// removal, and `admitted_watch_path` admits *any* vanished path — correctly,
/// since a deleted directory has to reach deletion reconciliation and a deleted
/// path cannot be stat'd to find out what it was. So the daemon queued its own
/// socket's disappearance as repository work, which is a row no drain can do
/// anything with and one more reason for `status` to answer "not fresh".
///
/// Filtered here rather than in `admitted_watch_path`, which has no idea what
/// this process's endpoint is, and must not learn: it is a pure function of the
/// tree, and the endpoint is a property of this daemon.
///
/// The parent is canonicalized and the file name re-joined, rather than
/// canonicalizing the whole path: at the moment this matters the socket has just
/// been unlinked, so canonicalizing it fails. The watcher's own root is
/// canonical, so the paths it emits are, and this is the form they take.
fn endpoint_artifacts(ipc_path: &std::path::Path) -> Vec<std::path::PathBuf> {
    let normalise = |path: &std::path::Path| -> Option<std::path::PathBuf> {
        let parent = path.parent()?;
        let name = path.file_name()?;
        let parent = parent
            .canonicalize()
            .unwrap_or_else(|_| parent.to_path_buf());
        Some(parent.join(name))
    };
    let mut out = Vec::new();
    if let Some(path) = normalise(ipc_path) {
        out.push(path);
    }
    // Advisory lock files are a Unix-socket companion; Windows named pipes do
    // not create a sibling `.lock` beside the endpoint path.
    #[cfg(unix)]
    if let Some(path) = normalise(&crate::protocol::ipc_lock_path(ipc_path)) {
        out.push(path);
    }
    out
}

/// Paths this daemon itself writes and renames — its IPC endpoint, endpoint
/// lock, `<db>.artifacts.json` stamp, `<db>.csr` graph sidecar, and
/// `<db>.fts-watermark` search-index token plus their atomic temp-file siblings.
///
/// Filtered both before `WatchBacklog` (so writing one of them inside the
/// watched root does not hold the debounce window busy or trigger a
/// self-feeding drain loop) and in the watcher callback.
struct DaemonOwnArtifacts {
    exact: Vec<std::path::PathBuf>,
    stamp_tmp_prefix: Option<String>,
    csr_tmp_prefix: Option<String>,
    fts_watermark_tmp_prefix: Option<String>,
}

impl DaemonOwnArtifacts {
    fn new(ipc_path: &std::path::Path, store_path: Option<&std::path::Path>) -> Self {
        let mut exact = endpoint_artifacts(ipc_path);
        let mut stamp_tmp_prefix = None;
        let mut csr_tmp_prefix = None;
        let mut fts_watermark_tmp_prefix = None;
        let normalise_sidecar = |sidecar: &std::path::Path| -> Option<std::path::PathBuf> {
            let parent = sidecar.parent()?;
            let name = sidecar.file_name()?;
            let parent = parent
                .canonicalize()
                .unwrap_or_else(|_| parent.to_path_buf());
            Some(parent.join(name))
        };
        if let Some(db_path) = store_path {
            let stamp = devmap_query::artifact_stamp_path(db_path);
            if let Some(path) = normalise_sidecar(&stamp) {
                if let Some(text) = path.to_str() {
                    stamp_tmp_prefix = Some(format!("{text}."));
                }
                exact.push(path);
            }
            let csr = devmap_store::Store::csr_sidecar_path(db_path);
            if let Some(path) = normalise_sidecar(&csr) {
                if let (Some(parent), Some(name)) = (
                    path.parent(),
                    path.file_name().and_then(|name| name.to_str()),
                ) {
                    csr_tmp_prefix = parent
                        .join(format!(".{name}.tmp-"))
                        .to_str()
                        .map(str::to_string);
                }
                exact.push(path);
            }
            let watermark = devmap_store::seed::sidecar(db_path, ".fts-watermark");
            if let Some(path) = normalise_sidecar(&watermark) {
                if let Some(text) = path.to_str() {
                    fts_watermark_tmp_prefix = Some(format!("{text}.tmp."));
                }
                exact.push(path);
            }
        }
        Self {
            exact,
            stamp_tmp_prefix,
            csr_tmp_prefix,
            fts_watermark_tmp_prefix,
        }
    }

    fn matches(&self, path: &std::path::Path) -> bool {
        if self
            .exact
            .iter()
            .any(|artifact| artifact.as_os_str() == path.as_os_str())
        {
            return true;
        }
        if self.stamp_tmp_prefix.as_deref().is_some_and(|prefix| {
            path.to_str()
                .is_some_and(|text| text.starts_with(prefix) && text.ends_with(".tmp"))
        }) {
            return true;
        }
        if self
            .fts_watermark_tmp_prefix
            .as_deref()
            .is_some_and(|prefix| {
                path.to_str()
                    .and_then(|text| text.strip_prefix(prefix))
                    .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
            })
        {
            return true;
        }
        self.csr_tmp_prefix.as_deref().is_some_and(|prefix| {
            path.to_str().is_some_and(|text| {
                text.strip_prefix(prefix).is_some_and(|suffix| {
                    suffix.split_once('-').is_some_and(|(pid, seq)| {
                        !pid.is_empty()
                            && !seq.is_empty()
                            && pid.bytes().all(|b| b.is_ascii_digit())
                            && seq.bytes().all(|b| b.is_ascii_digit())
                    })
                })
            })
        })
    }
}

/// Whether a daemon that dropped edits should try the sweep that repairs it.
///
/// Two conditions, and both matter. A healthy daemon must never pay for a tree
/// walk it has no reason to make; a degraded one must not turn the repair into a
/// hot loop against a store that is still refusing writes, which is what an
/// unbounded retry on a sub-second `idle_poll` would be.
///
/// A function rather than an inline `&&` so both halves can be asserted
/// directly: the composition around it — run the sweep, clear the record —
/// lives inside `run_loop` and is exercised end to end, but *when* it fires is
/// the part with two ways to be wrong.
fn should_resweep(
    unapplied: &crate::protocol::UnappliedEdits,
    last: std::time::Instant,
    now: std::time::Instant,
) -> bool {
    !unapplied.is_empty() && now.saturating_duration_since(last) >= RESWEEP_INTERVAL
}

/// The repo-relative key `candidate` is stored under.
///
/// Refuses a name whose bytes are not UTF-8 rather than converting lossily.
/// The lossy spelling is not this file — it is a *different* path, with
/// `U+FFFD` where the bytes were, naming something that does not exist. Stored,
/// it becomes a row no lookup can ever match and no deletion pass can ever
/// clear; used as an extraction key, it claims the daemon indexed a file it
/// did not. Both are the same defect: a conversion that could not be performed
/// answering exactly like one that was.
///
/// The watcher refuses these before they reach the queue, so the reachable
/// route here is a symlinked component resolving through an unrepresentable
/// name during `canonicalize`. A refusal costs the path a retry attempt and,
/// after `MAX_PENDING_ATTEMPTS`, a place in `degraded_reason` — which is the
/// honest end state for a path this kernel cannot index, and the one
/// `collect_sources_with_report` already gives it on the build path.
///
/// A name no key can spell without colliding is answered as
/// [`StoredKey::Refused`], not folded: see [`repo_relative_key`].
fn stored_path(root: &std::path::Path, candidate: &std::path::Path) -> anyhow::Result<StoredKey> {
    let relative = candidate
        .strip_prefix(root)
        .map_err(|_| anyhow::anyhow!("path {:?} is outside daemon root {:?}", candidate, root))?;
    let relative = relative.to_str().ok_or_else(|| {
        anyhow::anyhow!(
            "path {:?} is not UTF-8 relative to daemon root {:?}; it cannot be stored \
             and is absent from the graph",
            candidate,
            root
        )
    })?;
    Ok(match repo_relative_key(relative) {
        Ok(key) => StoredKey::Key(key),
        Err(reason) => StoredKey::Refused {
            name: relative.to_string(),
            reason,
        },
    })
}

/// What [`stored_path`] makes of a name.
#[derive(Debug, PartialEq, Eq)]
enum StoredKey {
    /// The repo-relative key the name is stored under.
    Key(String),
    /// A name discovery refuses, spelled as it is on disk, with the reason.
    /// A settled fact about the name, not a failed attempt: no retry renames
    /// the file.
    Refused { name: String, reason: &'static str },
}

const BACKSLASH_NAME_REFUSAL: &str =
    "a backslash in a file name is a path separator on Windows, so this name cannot be \
     stored without colliding with a real path; refused";

/// The key a repo-relative name is stored under: `/`-separated, spelled the
/// same on every host.
///
/// On Windows `\` is the separator and is folded to `/`. Everywhere else it is
/// an ordinary byte of a name, and folding it made `src/a\b.py` the key of the
/// real `src/a/b.py`: the drain extracted the impostor's bytes over the real
/// file's rows. Discovery refuses the name (D-5,
/// `devmap_extract::repo_relative_key`, introduced on a sibling stack); this
/// is the same rule, with the same wording, for the drain. When the stacks
/// join it is to become a delegation to that owner, not a second copy.
fn repo_relative_key(relative: &str) -> Result<String, &'static str> {
    if cfg!(windows) {
        return Ok(relative.replace('\\', "/"));
    }
    if relative.contains('\\') {
        return Err(BACKSLASH_NAME_REFUSAL);
    }
    Ok(relative.to_string())
}

/// Where the drain's ignore verdicts come from:
/// [`devmap_extract::ignore_verdicts_with`], unless a test substitutes one.
type DrainVerdictSource = fn(
    &std::path::Path,
    &[std::path::PathBuf],
    devmap_extract::SiblingChurn,
) -> anyhow::Result<Vec<anyhow::Result<devmap_extract::IgnoreVerdict>>>;

/// Whether the cold walk would leave each queued path out, worked out for a
/// whole drain batch at once, before the writer lock is taken.
///
/// The watcher's filter cannot be the only check: it judges each event, and a
/// queue entry can outlive the judgment that let it in. The removal of an
/// ignored file answers "not ignored" — nothing is there, so deletion
/// reconciliation may run — and the path is queued; a file recreated at the
/// path is in place by the time the drain reads it, and the watcher dropping
/// the recreation as ignored did not stop the drain indexing it.
///
/// An answer is `Some(true)` (reconcile the path as removed, which is what a
/// full build of the tree holds for it), `Some(false)` (read it), `None` (still
/// unsettled even with sibling churn tolerated, which a file no rule names is
/// only while it is itself moving: neither read nor reconciled), or an error:
/// a check that could not run, retried and then quarantined like any other
/// question the drain cannot answer.
///
/// An answer is about the path's name and type under the rules as they stood
/// when it was worked out, so each is used only while all three still hold:
/// the rule and boundary files are stamped before the batch is asked and
/// stamped again once the lock is held (see [`Self::rules_unchanged`]), the
/// type of each path is recorded from the stat that put it in the batch and
/// compared where the drain reaches it, and the drain forgets the answer for a
/// path queued again since (see [`Self::forget`]). Whatever fails one of those
/// is asked again under the lock.
/// What a queued path was when its verdict was asked: the type of what it
/// names and the path it resolved to. An ancestor swapped for a link (`rm -r
/// x; ln -s build x`) leaves the leaf a file but moves what the drain reads.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Resolved {
    is_dir: bool,
    canonical: std::path::PathBuf,
}

struct DrainVerdicts {
    source: DrainVerdictSource,
    known: std::collections::HashMap<std::path::PathBuf, Result<Option<bool>, String>>,
    /// What each path put in the batch was then: whether a directory, and
    /// what it resolved to. A path with nothing here (its stat or its
    /// resolution failed) is asked again where the drain reaches it.
    resolved: std::collections::HashMap<std::path::PathBuf, Resolved>,
    /// The rule and boundary files the answers were read under, stamped
    /// before they were asked; `None` when one could not be stamped, which no
    /// later stamp can be shown to match.
    rules: Option<Vec<crate::watcher::IgnoreRuleStamp>>,
}

impl DrainVerdicts {
    /// Nothing worked out yet: every path is asked on its own.
    fn none(source: DrainVerdictSource) -> Self {
        Self {
            source,
            known: std::collections::HashMap::new(),
            resolved: std::collections::HashMap::new(),
            rules: Some(Vec::new()),
        }
    }

    /// Answers for `candidates`, to be read before the lock: one batch read
    /// strictly, then one more, tolerating sibling churn, for the ones that
    /// did not settle.
    ///
    /// An absent-path answer is not kept. The drain consults this only once
    /// it has found something at the path, so an answer taken while nothing
    /// was there is about an instant already past: an ignored file removed,
    /// asked about, and recreated while the drain waited for the lock was
    /// indexed on the strength of it. Such paths are asked again on their own
    /// when they are reached.
    ///
    /// For the same reason a path with nothing at it now is not put in the
    /// batch at all, by the stat the drain's own existence check makes: its
    /// answer would be dropped, and working one out walks its parent, which
    /// for a mass delete (a branch switch, an `rm -rf`) is most of the cost
    /// of the drain. One that reappears before the drain reaches it is asked
    /// on its own then.
    fn for_paths(
        source: DrainVerdictSource,
        root: &std::path::Path,
        candidates: &[std::path::PathBuf],
    ) -> Self {
        let mut resolved = std::collections::HashMap::new();
        let mut present = Vec::new();
        for candidate in candidates {
            match std::fs::metadata(candidate) {
                Ok(metadata) => {
                    if let Ok(canonical) = candidate.canonicalize() {
                        resolved.insert(
                            candidate.clone(),
                            Resolved {
                                is_dir: metadata.is_dir(),
                                canonical,
                            },
                        );
                    }
                    present.push(candidate.clone());
                }
                Err(error) if path_is_absent(&error) => {}
                Err(_) => present.push(candidate.clone()),
            }
        }
        // Stamped before asking, so an edit made while the batch is walked is
        // seen as a change too.
        let rules = Self::stamp_rules(root, &present);
        let mut verdicts = Self::answered(source, root, &present, false);
        verdicts.resolved = resolved;
        verdicts.rules = rules;
        verdicts
    }

    /// Stamp every rule and boundary file the answers for `paths` read: the
    /// watcher's stamps, over the union of the files
    /// [`devmap_extract::ignore_rule_files`] names for each distinct parent,
    /// each stamped once.
    fn stamp_rules(
        root: &std::path::Path,
        paths: &[std::path::PathBuf],
    ) -> Option<Vec<crate::watcher::IgnoreRuleStamp>> {
        let mut parents = std::collections::HashSet::new();
        let mut files = std::collections::BTreeSet::new();
        for path in paths {
            if !parents.insert(path.parent()) {
                continue;
            }
            match devmap_extract::ignore_rule_files(root, path, false) {
                Ok(rule_files) => files.extend(rule_files),
                Err(error) => {
                    debug!("cannot list the ignore rules for {path:?}: {error:#}");
                    return None;
                }
            }
        }
        files
            .into_iter()
            .map(|file| crate::watcher::stamp_ignore_rule(file).ok())
            .collect()
    }

    /// Whether every rule and boundary file the answers were read under is
    /// as it was when they were asked.
    fn rules_unchanged(&self) -> bool {
        self.rules.as_ref().is_some_and(|stamps| {
            stamps.iter().all(|stamp| {
                crate::watcher::stamp_ignore_rule(stamp.path().to_path_buf())
                    .is_ok_and(|now| now == *stamp)
            })
        })
    }

    /// Drop the answer for `candidate`, which is then asked again where the
    /// drain reaches it: the queue entry it was worked out for has been
    /// replaced by a newer one.
    fn forget(&mut self, candidate: &std::path::Path) {
        self.known.remove(candidate);
        self.resolved.remove(candidate);
    }

    fn answered(
        source: DrainVerdictSource,
        root: &std::path::Path,
        candidates: &[std::path::PathBuf],
        keep_absent: bool,
    ) -> Self {
        let mut verdicts = Self::none(source);
        if candidates.is_empty() {
            return verdicts;
        }
        let unsettled = verdicts.ask(
            root,
            candidates,
            devmap_extract::SiblingChurn::Disturbs,
            keep_absent,
        );
        if !unsettled.is_empty() {
            // Tolerating sibling churn, a read can misjudge a file that was
            // itself renamed away and back across both walks as left out —
            // never the other way, since only a walk that finds the file
            // answers "not ignored". In the drain that is a delete, then a
            // heal: its rows are removed, and the event its return raised, or
            // the watcher's rescan, puts them back.
            verdicts.ask(
                root,
                &unsettled,
                devmap_extract::SiblingChurn::Tolerated,
                keep_absent,
            );
        }
        verdicts
    }

    /// Record the answers `source` gives for `paths`; return the paths it
    /// could not settle, which are recorded only when `churn` is the last read.
    fn ask(
        &mut self,
        root: &std::path::Path,
        paths: &[std::path::PathBuf],
        churn: devmap_extract::SiblingChurn,
        keep_absent: bool,
    ) -> Vec<std::path::PathBuf> {
        let last = churn == devmap_extract::SiblingChurn::Tolerated;
        let mut unsettled = Vec::new();
        match (self.source)(root, paths, churn) {
            Err(error) => {
                let message = format!("{error:#}");
                for path in paths {
                    self.known.insert(path.clone(), Err(message.clone()));
                }
            }
            Ok(answers) => {
                for (path, answer) in paths.iter().zip(answers) {
                    match answer {
                        Err(error) => {
                            self.known.insert(path.clone(), Err(format!("{error:#}")));
                        }
                        Ok(devmap_extract::IgnoreVerdict::Absent { .. }) if !keep_absent => {}
                        Ok(verdict) => match verdict.ignored() {
                            None if !last => unsettled.push(path.clone()),
                            ignored => {
                                self.known.insert(path.clone(), Ok(ignored));
                            }
                        },
                    }
                }
            }
        }
        unsettled
    }

    /// The answer for `candidate`, which the drain found to be a directory or
    /// not as `is_dir` says, resolving to `canonical`. A path the batch did
    /// not include — queued after the batch was read, or with nothing at it
    /// then — or one whose type or resolution has changed since is asked on its
    /// own, by the same rules: `build/` names directories only, so the answer
    /// for a file named `build` says nothing about the directory that replaced
    /// it, and a path read through a link swapped in for an ancestor is not the
    /// path that was asked about.
    fn ignored(
        &self,
        root: &std::path::Path,
        candidate: &std::path::Path,
        is_dir: bool,
        canonical: &std::path::Path,
    ) -> anyhow::Result<Option<bool>> {
        let recorded = match (self.known.get(candidate), self.resolved.get(candidate)) {
            (Some(answer), Some(then)) if then.is_dir == is_dir && then.canonical == canonical => {
                Some(answer.clone())
            }
            _ => None,
        };
        let answer = match recorded {
            Some(answer) => answer,
            None => Self::answered(self.source, root, &[candidate.to_path_buf()], true)
                .known
                .remove(candidate)
                .unwrap_or_else(|| Err(format!("no ignore verdict was given for {candidate:?}"))),
        };
        answer.map_err(|message| anyhow::anyhow!("{message}"))
    }
}

/// The delta for a changed name discovery refuses, as a cold build of the tree
/// would account for it.
///
/// The build path checks the name before anything else and lists the refusal
/// only where a source file was lost — any other name is passed over as a
/// non-source. Under a refused directory name every path carries the
/// backslash, so each source under it is listed by its own name. No stored row
/// is touched: none can be keyed by a refused name, and the row a fold would
/// have hit belongs to the real path.
fn refused_name_delta(
    candidate: &std::path::Path,
    name: String,
    reason: &'static str,
    policy: &PathPolicy,
) -> anyhow::Result<PendingDelta> {
    let mut delta = PendingDelta::default();
    let metadata = match std::fs::symlink_metadata(candidate) {
        Ok(metadata) => metadata,
        // Gone: the build path lists nothing for a name that is not there.
        Err(error) if path_is_absent(&error) => return Ok(delta),
        Err(error) => {
            return Err(anyhow::Error::new(error).context(format!(
                "cannot determine whether refused name {name:?} still exists"
            )))
        }
    };
    if metadata.is_dir() {
        let (sources, discovery) = collect_sources_with_report(candidate)?;
        let under = sources
            .iter()
            .map(|(path, _)| path)
            .chain(discovery.skipped_paths.iter().map(|(path, _)| path))
            .filter(|path| policy.evaluate(&format!("{name}/{path}")).is_indexable());
        for path in under {
            delta
                .refused
                .insert(format!("{name}/{path}"), reason.to_string());
        }
    } else if policy.evaluate(&name).is_indexable() {
        delta.refused.insert(name, reason.to_string());
    }
    for path in delta.refused.keys() {
        warn!(
            "changed source {path:?} is refused: {reason}; it is absent from the graph — \
             this is a refusal, not a clean tree"
        );
    }
    Ok(delta)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    include!("../../testsupport/restriction.rs");
    use super::*;
    // The fixtures below build their own corpora, so the plain two-argument
    // form is the correct one for them: no discovery step ran over what they
    // assembled. The drain itself must never use it.
    use devmap_analyze::analyze;
    use devmap_analyze::model::AnalysisStatus;
    use devmap_extract::extract_file;

    /// Wait until `daemon`'s IPC endpoint is live, or until the task running it
    /// stops trying — and say which.
    ///
    /// Five tests below opened with the same two hundred stats of the socket
    /// path at 10 ms, then `assert!(socket.exists(), "daemon IPC socket did not
    /// start")`. That message was the only thing any of them could say, and it
    /// was equally true of a slow start, of a `run_loop` that returned an error
    /// naming its own cause, of one that panicked, and of an endpoint that came
    /// up and was released again between two stats. Racing the daemon's own
    /// endpoint signal against its task tells those apart, and costs no wall
    /// clock on the path that works.
    ///
    /// `tests/support/mod.rs` carries the same helper for this crate's
    /// integration tests, which cannot see inside the library; the semantics
    /// both of them rest on have one owner, [`Daemon::wait_until_serving`].
    ///
    /// `cfg(unix)` to match its callers: every test that races the endpoint
    /// signal binds a Unix socket and is gated the same way, so on Windows this
    /// helper had no callers left and `-D warnings` failed the build on it.
    #[cfg(unix)]
    async fn serving_or_dead(
        daemon: &Daemon,
        running: &mut tokio::task::JoinHandle<anyhow::Result<()>>,
    ) {
        let raced = tokio::time::timeout(Duration::from_secs(60), async {
            tokio::select! {
                // Biased, endpoint first: the signal is latched, so this arm is
                // ready whenever the endpoint ever came up — including when the
                // daemon has since retired and both arms are ready together.
                biased;
                () = daemon.wait_until_serving() => {}
                ended = running => {
                    panic!("the daemon stopped before binding its endpoint: {ended:?}")
                }
            }
        })
        .await;
        assert!(
            raced.is_ok(),
            "`run_loop` neither brought its endpoint up nor returned within 60s: \
             it is hung, not slow"
        );
    }

    /// The scan's hash delta, in all three shapes: changed and added paths are
    /// affected, paths the scan no longer produced are deleted, and a delta
    /// with neither is the full-rewrite signal said out loud rather than an
    /// empty `Scanned` the store would read the same way by accident.
    #[test]
    fn a_scan_names_exactly_the_paths_whose_hashes_moved() {
        let extraction = extract_file;
        let kept = extraction("kept.py", "def kept(): pass\n");
        let changed = extraction("changed.py", "def changed(): return 2\n");
        let added = extraction("added.py", "def added(): pass\n");
        let previous: std::collections::BTreeMap<String, u64> = [
            ("kept.py".to_string(), kept.content_hash),
            (
                "changed.py".to_string(),
                changed.content_hash.wrapping_add(1),
            ),
            ("gone.py".to_string(), 7),
        ]
        .into_iter()
        .collect();

        let scope = scanned_write_scope(&previous, &[kept.clone(), changed.clone(), added]);
        assert_eq!(
            scope,
            DrainWriteScope::Scanned {
                affected: ["added.py", "changed.py"]
                    .into_iter()
                    .map(String::from)
                    .collect(),
                deleted: ["gone.py"].into_iter().map(String::from).collect(),
            }
        );

        let identical: std::collections::BTreeMap<String, u64> =
            [("kept.py".to_string(), kept.content_hash)]
                .into_iter()
                .collect();
        assert_eq!(
            scanned_write_scope(&identical, &[kept]),
            DrainWriteScope::Full,
            "no hash moved and no path left: the store's empty-set signal, named"
        );
    }

    #[test]
    fn agentic_drain_takes_the_writer_lock_before_reading_its_base() {
        let root = std::env::temp_dir().join(format!(
            "devmap-agentic-writer-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("main.py"), "def main(): return 1\n").unwrap();
        let db = root.join("index.sqlite");
        let store = Store::open(&db).unwrap();
        store.enqueue_pending_paths(&["main.py".into()]).unwrap();
        let held = store.lock_writer(Duration::from_secs(1)).unwrap();
        let daemon = Daemon::new(store, root.clone());
        let (sent, received) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            daemon.drain_pending_batch_with_head(&|_| {
                sent.send(()).unwrap();
                Ok(devmap_store::UNAVAILABLE_HEAD.into())
            })
        });
        let read_while_locked = received.recv_timeout(Duration::from_millis(500));
        drop(held);
        let outcome = worker.join().unwrap();
        fs::remove_dir_all(&root).unwrap();
        assert!(outcome.is_ok(), "{outcome:?}");
        assert!(
            matches!(
                read_while_locked,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ),
            "drain read its base before obtaining writer ownership"
        );
    }

    /// The HEAD identity a drain reads in a scratch tree that is not a git
    /// repository: `current_git_head` fails there, and the drain stamps
    /// `"unavailable"` — the same spelling `devmap build` uses outside git.
    ///
    /// Fixtures below record it explicitly rather than using `save_generation`,
    /// whose convenience default is `"unknown"`. `"unknown"` is not a claim
    /// that HEAD is unchanged, it is the absence of a claim, and the drain
    /// answers an absent claim by rebuilding rather than carrying rows forward
    /// from a checkout it cannot vouch for. Every real writer — `devmap build`,
    /// the extraction cache, this drain — records a real identity, so
    /// `"unknown"` reaches no production store; a fixture that leaves it there
    /// silently moves the test onto the full-rebuild branch and stops
    /// exercising the differential one it was written for.
    const SCRATCH_HEAD: &str = devmap_store::UNAVAILABLE_HEAD;

    /// `Store::save_generation` with the scratch tree's HEAD recorded. See
    /// [`SCRATCH_HEAD`].
    fn save_scratch_generation(
        store: &Store,
        extractions: &[devmap_extract::Extraction],
        resolution: &devmap_resolve::ResolutionResult,
        analysis: &devmap_analyze::model::AnalysisSummary,
    ) {
        store
            .save_generation_with_metadata(
                extractions,
                resolution,
                analysis,
                GenerationWriteOpts::default(),
                SCRATCH_HEAD,
            )
            .unwrap();
    }

    /// The stat-read-stat loop refuses a file that changed under it, and the
    /// size limit is exclusive.
    ///
    /// All three comparisons here were mutable without a failure. The
    /// conjunction is what makes the read *stable*: relaxing it to `||` accepts
    /// a source whose length matches but whose mtime moved — a torn read, which
    /// then gets indexed and stored as if it were the file on disk.
    #[test]
    fn a_source_changing_under_the_reader_is_refused() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("devmap-stable-{}-{stamp}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("src.py");
        fs::write(&path, "def stable(): pass\n").unwrap();

        // A file that does not move is read successfully.
        assert!(
            read_stable_source(&path, "src.py").is_ok(),
            "an unchanging file must read cleanly"
        );

        // A reader that returns content of a different length than the file on
        // disk is a torn read and must be refused, not returned.
        let torn = read_stable_source_with(&path, "src.py", || {
            Ok("def stable(): pass\nextra\n".to_string())
        });
        assert!(
            torn.is_err(),
            "content disagreeing with the file's size must be refused as a torn read"
        );

        // Oversized sources are refused outright rather than read.
        let big = dir.join("big.py");
        fs::write(&big, "x".repeat((MAX_SOURCE_BYTES + 1) as usize)).unwrap();
        assert!(
            read_stable_source(&big, "big.py").is_err(),
            "a source past the size limit must be refused"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Every path the daemon accepts must resolve inside its root.
    ///
    /// `collect_pending_path` carries three containment guards — a `..`
    /// traversal check and two `starts_with(root)` checks, one for directories
    /// and one for files. Mutation testing deleted the `!` on both
    /// `starts_with` guards and flipped the traversal check without a single
    /// failure. Inverted, they accept exactly the paths meant to be refused and
    /// refuse the legitimate ones: a watcher event naming `../../etc` would be
    /// indexed, and the daemon reads and stores whatever it is pointed at.
    #[test]
    fn pending_paths_outside_the_daemon_root_are_refused() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("devmap-escape-{}-{stamp}", std::process::id()));
        let outside =
            std::env::temp_dir().join(format!("devmap-outside-{}-{stamp}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        // macOS `temp_dir()` is a symlink (`/var` -> `/private/var`), and the
        // guards compare against a *canonicalized* path. Canonicalize the
        // fixture roots too, or the positive control fails for a reason that
        // has nothing to do with containment.
        let root = root.canonicalize().unwrap();
        let outside = outside.canonicalize().unwrap();
        fs::write(root.join("inside.py"), "def ok(): pass\n").unwrap();
        fs::write(outside.join("secret.py"), "def leaked(): pass\n").unwrap();

        let store = Store::open_in_memory().unwrap();
        let daemon = Daemon::new(store, root.clone());
        let previous: Vec<devmap_extract::Extraction> = Vec::new();

        // A parent-traversal component is refused outright.
        assert!(
            daemon
                .collect_pending_path(&root, &previous, "../outside/secret.py")
                .is_err(),
            "a `..` component must be refused before any filesystem access"
        );

        // An absolute path outside the root is refused.
        assert!(
            daemon
                .collect_pending_path(
                    &root,
                    &previous,
                    &outside.join("secret.py").to_string_lossy()
                )
                .is_err(),
            "an absolute path outside the daemon root must be refused"
        );

        // A directory outside the root is refused.
        assert!(
            daemon
                .collect_pending_path(&root, &previous, &outside.to_string_lossy())
                .is_err(),
            "a directory outside the daemon root must be refused"
        );

        // Positive control: a legitimate path inside the root is accepted, so
        // the assertions above cannot pass by refusing everything.
        assert!(
            daemon
                .collect_pending_path(&root, &previous, "inside.py")
                .is_ok(),
            "a path inside the root must still be accepted"
        );

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    use devmap_extract::extract_tree;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn default_ipc_paths_are_repo_scoped_and_portably_short() {
        let first = default_ipc_path_for(std::path::Path::new("/tmp/repo-a"));
        let second = default_ipc_path_for(std::path::Path::new("/tmp/repo-b"));
        assert_ne!(first, second);
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            assert!(first.as_os_str().as_bytes().len() <= 100);
            assert!(second.as_os_str().as_bytes().len() <= 100);
        }
    }

    #[test]
    fn drain_pending_batch_is_bounded() {
        let store = Store::open_in_memory().unwrap();
        let paths: Vec<String> = (0..10).map(|i| format!("f{i}.py")).collect();
        store.enqueue_pending_paths(&paths).unwrap();
        let daemon = Daemon::new(store, ".".into()).with_batch_limit(3);
        let n = daemon.drain_pending_batch().unwrap();
        assert_eq!(n, 3);
        assert_eq!(daemon.store.get_pending_paths().unwrap().len(), 7);
    }

    /// SC1/SC7 on the path that runs most often.
    ///
    /// The watcher commits a generation per edit batch, so it — not the CLI —
    /// is where unbounded retention actually hurts: an always-on daemon would
    /// add a full carry-forward copy of the repository, plus one permanent
    /// extraction-cache row per edit, every time a file was saved. The CLI
    /// prune was covered first and this path was left unproven, so this test
    /// exists to stop "wired in the CLI" from being mistaken for "bounded".
    ///
    /// Fails against a daemon without the prune calls: five drains leave five
    /// generations rather than `GENERATION_RETENTION`.
    #[test]
    fn daemon_resync_bounds_generations_and_cache() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("devmap-daemon-retention-{}", stamp));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let churn = dir.join("churn.py");
        let stable = dir.join("stable.py");
        fs::write(&stable, "def stable():\n    return 1\n").unwrap();

        let db_path = dir.join("index.sqlite");
        let store = Store::open(&db_path).unwrap();
        let daemon = Daemon::new(store, dir.clone());

        let mut sizes = Vec::new();
        for round in 0..5 {
            fs::write(&churn, format!("def churn():\n    return {round}\n")).unwrap();
            daemon
                .store
                .enqueue_pending_paths(&[
                    churn.to_string_lossy().into_owned(),
                    stable.to_string_lossy().into_owned(),
                ])
                .unwrap();
            daemon.drain_pending_batch().unwrap();
            sizes.push(fs::metadata(&db_path).unwrap().len());
        }

        // Asserted on file size rather than a row count: growth on disk is the
        // property that actually matters, and it needs no test-only accessor on
        // the production Store API. Once retention is bounded, later resyncs
        // reuse pages instead of adding them.
        let settled = sizes[2];
        let final_size = sizes[4];
        let limit = settled + settled / 20 + 65_536;
        assert!(
            final_size <= limit,
            "daemon store grew from {settled} to {final_size} bytes between resync 3 and 5 \
             (sizes: {sizes:?}); retention is unbounded on the watcher path"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// An upgraded kernel must not leave the watcher replaying a batch that
    /// can never commit.
    ///
    /// Everything the incremental resync builds on comes from the last
    /// generation: the extractions it resolves, and the rows the store carries
    /// forward. After an extractor or grammar bump those describe the same
    /// bytes in an older schema, so the store refuses to reuse them — and the
    /// daemon, whose only failure handling is to keep the pending paths for a
    /// later attempt, would retry the same impossible batch for as long as it
    /// ran. It re-extracts the tree instead, once.
    ///
    /// Fails against a daemon without that branch: `drain_pending_batch`
    /// returns the store's refusal rather than a committed generation.
    #[test]
    fn an_upgraded_kernel_makes_the_daemon_rebuild_rather_than_replay() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("devmap-daemon-upgrade-{stamp}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for index in 0..6 {
            fs::write(
                dir.join(format!("mod_{index}.py")),
                format!("def leaf_{index}():\n    return {index}\n\n\ndef caller_{index}():\n    return leaf_{index}()\n"),
            )
            .unwrap();
        }

        let db_path = dir.join("index.sqlite");
        let store = Store::open(&db_path).unwrap();
        let daemon = Daemon::new(store, dir.clone());

        // A first generation, written by "the previous kernel".
        daemon
            .store
            .enqueue_pending_paths(
                &(0..6)
                    .map(|index| {
                        dir.join(format!("mod_{index}.py"))
                            .to_string_lossy()
                            .into_owned()
                    })
                    .collect::<Vec<_>>(),
            )
            .unwrap();
        daemon.drain_pending_batch().unwrap();
        assert!(
            daemon.store.latest_generation_payload_is_current().unwrap(),
            "fixture precondition: the first generation is written by this kernel"
        );

        // The upgrade: stored rows now carry an identity this kernel does not
        // produce, exactly as two schema bumps left DevCouncil's own store.
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            // `generation_files` is a view since schema v17; the identity now
            // lives on the payload the current generation's rows point at.
            conn.execute(
                "UPDATE file_payloads SET analyzer_version = '0.0.9:extract-v1'
                  WHERE payload_id IN (
                        SELECT payload_id FROM generation_file_rows
                         WHERE generation_id = (SELECT max(id) FROM generations))",
                [],
            )
            .unwrap();
        }
        assert!(
            !daemon.store.latest_generation_payload_is_current().unwrap(),
            "fixture precondition: the store now looks like it predates this kernel"
        );

        fs::write(
            dir.join("mod_3.py"),
            "def leaf_3():\n    return 33\n\n\ndef caller_3():\n    return leaf_3() + 3\n",
        )
        .unwrap();
        daemon
            .store
            .enqueue_pending_paths(&[dir.join("mod_3.py").to_string_lossy().into_owned()])
            .unwrap();

        let drained = daemon
            .drain_pending_batch()
            .expect("an upgraded store must resync, not fail forever");
        assert_eq!(drained, 1);
        assert!(
            daemon.store.latest_generation_payload_is_current().unwrap(),
            "the resync must leave a generation this kernel could have written"
        );
        assert_eq!(
            daemon.store.get_pending_paths().unwrap().len(),
            0,
            "a committed resync acknowledges its batch instead of replaying it"
        );
        // The rebuild is whole-tree, not just the one pending file.
        assert_eq!(
            daemon.store.latest_extractions().unwrap().len(),
            6,
            "a full re-extraction must keep every file in the generation"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// A refused file inside a changed directory must neither block the
    /// directory's resync nor delete its healthy siblings.
    ///
    /// The directory branch bailed the whole batch when discovery refused any
    /// file: one poison path meant the directory could never be resynced, and
    /// the watcher retried it with backoff forever. The fixture uses an
    /// escaping symlink (`EscapesRoot`) — a real refusal, not an oversized
    /// skip — matching `one_symlink_rule_end_to_end`. Containment refusals
    /// drop their own rows (a full build writes none); non-containment
    /// refusals keep the last good extraction. Either way the sibling must
    /// still update, and the generation must not claim `AnalysisStatus::Ok`.
    #[test]
    fn a_refused_file_in_a_changed_directory_neither_blocks_nor_deletes_siblings() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("devmap-dir-poison-{stamp}"));
        let outside = std::env::temp_dir().join(format!("devmap-dir-poison-outside-{stamp}"));
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        // Canonicalize: macOS `temp_dir()` is a symlink and the daemon compares
        // against a canonical root.
        let root = root.canonicalize().unwrap();
        let outside = outside.canonicalize().unwrap();
        fs::write(root.join("good.py"), "def good_v1():\n    return 1\n").unwrap();
        fs::write(root.join("poison.py"), "def poison_v1():\n    return 2\n").unwrap();

        let initial = extract_tree(&root).unwrap();
        let mut resolver = Resolver::new();
        resolver.index_extractions(&initial);
        let resolution = resolver.resolve_all(&initial).unwrap();
        let analysis = analyze(&initial, &resolution);
        let store = Store::open_in_memory().unwrap();
        save_scratch_generation(&store, &initial, &resolution, &analysis);

        // The edit: one legitimate change, and the sibling becomes a symlink
        // that escapes the repository so discovery refuses it.
        fs::write(root.join("good.py"), "def good_v2():\n    return 11\n").unwrap();
        fs::write(outside.join("secret.py"), "def secret():\n    return 0\n").unwrap();
        fs::remove_file(root.join("poison.py")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.join("secret.py"), root.join("poison.py")).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(outside.join("secret.py"), root.join("poison.py"))
            .unwrap();

        store
            .enqueue_pending_paths(&[root.to_string_lossy().into_owned()])
            .unwrap();
        let daemon = Daemon::new(store, root.clone());

        daemon
            .drain_pending_batch()
            .expect("a refused sibling must not block resyncing the directory");

        let persisted = daemon.store.latest_extractions().unwrap();
        assert!(
            persisted.iter().any(|extraction| {
                extraction.file_path == "good.py"
                    && extraction
                        .symbols
                        .iter()
                        .any(|symbol| symbol.name == "good_v2")
            }),
            "the healthy sibling must be re-extracted"
        );
        assert!(
            !persisted
                .iter()
                .any(|extraction| extraction.file_path == "poison.py"),
            "an EscapesRoot refusal is a containment refusal: a full build \
             writes no rows for it, so the drain must drop them rather than \
             keep claiming symbols for a file outside the repository"
        );
        let status = daemon
            .store
            .latest_analysis()
            .unwrap()
            .expect("the drain persisted a generation")
            .status;
        assert!(
            !matches!(status, AnalysisStatus::Ok),
            "a refused file in the changed directory must not leave the \
             generation claiming a complete corpus: {status:?}"
        );

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    /// A scratch tree with `real/x.py` and `other.py` indexed into a fresh
    /// store, plus whatever `extra` files the caller adds before indexing.
    #[cfg(unix)]
    fn indexed_tree_for_linked_directory(
        tag: &str,
        extra: &[(&str, &str)],
    ) -> (std::path::PathBuf, Store) {
        let root = std::env::temp_dir().join(format!(
            "devmap-linked-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("real")).unwrap();
        let root = root.canonicalize().unwrap();
        fs::write(root.join("real/x.py"), "def x():\n    return 1\n").unwrap();
        fs::write(root.join("other.py"), "def other_v1():\n    return 2\n").unwrap();
        for (path, body) in extra {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }
        let initial = extract_tree(&root).unwrap();
        let mut resolver = Resolver::new();
        resolver.index_extractions(&initial);
        let resolution = resolver.resolve_all(&initial).unwrap();
        let analysis = analyze(&initial, &resolution);
        let store = Store::open_in_memory().unwrap();
        save_scratch_generation(&store, &initial, &resolution, &analysis);
        (root, store)
    }

    #[cfg(unix)]
    fn persisted_paths(daemon: &Daemon) -> Vec<String> {
        let mut paths: Vec<String> = daemon
            .store
            .latest_extractions()
            .unwrap()
            .into_iter()
            .map(|extraction| extraction.file_path)
            .collect();
        paths.sort();
        paths
    }

    /// A symlinked directory is reconciled as a deletion of everything the
    /// stored graph holds at or under its path, and of nothing else.
    ///
    /// The cold walk never descends a link, so a full build writes no rows at
    /// `vendor` or under `vendor/`. The arm used to name the path affected and
    /// return no extraction and no deletion, which the store committed as a
    /// silent drop of `vendor` and a carry of every row under it. A sibling
    /// sharing the prefix as a string (`vendor.py`, `vendorx/`) is a different
    /// path and must survive.
    #[cfg(unix)]
    #[test]
    fn a_linked_directory_deletes_its_own_rows_and_only_those() {
        let (root, daemon) = daemon_with_one_indexed_source("linked-unit");
        fs::create_dir_all(root.join("real")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("vendor")).unwrap();
        let previous = vec![
            extract_file("vendor", "def was_a_file():\n    return 0\n"),
            extract_file("vendor/v.py", "def v():\n    return 1\n"),
            extract_file("vendor.py", "def sibling():\n    return 2\n"),
            extract_file("vendorx/y.py", "def y():\n    return 3\n"),
            extract_file("src/a.py", "def a():\n    return 1\n"),
        ];

        let delta = daemon
            .collect_pending_path(&root, &previous, "vendor")
            .expect("a link to a directory inside the repository is answerable");

        let expected: std::collections::BTreeSet<String> = ["vendor", "vendor/v.py"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(delta.deleted, expected, "deleted exactly the link's rows");
        assert_eq!(
            delta.affected, expected,
            "every affected path is accounted for by a deletion, so the store \
             cannot read it as a silent drop"
        );
        assert!(
            delta.fresh.is_empty(),
            "nothing is extracted through a link"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// On Unix `\` is an ordinary byte of a file name. `stored_path` folded it
    /// to `/`, so a change to `src/a\b.py` was extracted under the key of the
    /// real `src/a/b.py` and overwrote that file's rows; a directory named
    /// `pkg\sub` put its files under `pkg/sub/`. Discovery refuses such a name
    /// (D-5), so the drain refuses it too — counted in `refused` under the
    /// name as spelled, the way the build path lists it — and leaves the real
    /// path's rows alone. A refusal is a settled fact about the name, so it is
    /// an answer, not an error the queue would retry and quarantine.
    #[cfg(unix)]
    #[test]
    fn a_backslash_name_on_unix_is_refused_not_folded_onto_a_real_path() {
        let (root, daemon) = daemon_with_one_indexed_source("backslash-drain");
        fs::create_dir_all(root.join("src/a")).unwrap();
        fs::write(root.join("src/a/b.py"), "def real():\n    return 1\n").unwrap();
        fs::write(root.join("src/a\\b.py"), "def impostor():\n    return 2\n").unwrap();
        fs::create_dir_all(root.join("pkg\\sub")).unwrap();
        fs::write(root.join("pkg\\sub/m.py"), "def m():\n    return 3\n").unwrap();
        let previous = vec![
            extract_file("src/a/b.py", "def real():\n    return 1\n"),
            extract_file("pkg/sub/m.py", "def kept():\n    return 4\n"),
        ];

        for (pending, refused_as) in [
            ("src/a\\b.py".to_string(), "src/a\\b.py"),
            (
                root.join("src/a\\b.py").to_string_lossy().into_owned(),
                "src/a\\b.py",
            ),
            // A directory: each source under it is refused by its own name,
            // as the walk from the root lists it.
            ("pkg\\sub".to_string(), "pkg\\sub/m.py"),
        ] {
            let delta = daemon
                .collect_pending_path(&root, &previous, &pending)
                .unwrap_or_else(|error| {
                    panic!("{pending:?}: a refused name is an answer, not a retry: {error}")
                });
            assert!(
                delta.affected.is_empty() && delta.deleted.is_empty(),
                "{pending:?} must not touch any stored row: affected {:?}, deleted {:?}",
                delta.affected,
                delta.deleted
            );
            assert!(
                delta.fresh.is_empty(),
                "{pending:?} must not be extracted under any key: {:?}",
                delta
                    .fresh
                    .iter()
                    .map(|extraction| &extraction.file_path)
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                delta.refused.keys().collect::<Vec<_>>(),
                vec![refused_as],
                "{pending:?} is counted as a refusal under its own spelling"
            );
            assert!(
                delta.refused[refused_as].contains("backslash"),
                "and the refusal says why: {:?}",
                delta.refused
            );
        }

        // A non-source name is passed over, as the walk passes it over: a hole
        // is charged only where a source file was lost.
        fs::write(root.join("notes\\todo.txt"), "later\n").unwrap();
        let delta = daemon
            .collect_pending_path(&root, &previous, "notes\\todo.txt")
            .expect("a refused non-source name is an answer");
        assert!(
            delta.affected.is_empty() && delta.fresh.is_empty() && delta.refused.is_empty(),
            "a non-source name is neither indexed nor charged: {:?}",
            delta.refused
        );

        // Positive control: the real path still drains under its own key.
        let delta = daemon
            .collect_pending_path(&root, &previous, "src/a/b.py")
            .expect("the real path is answerable");
        assert_eq!(
            delta
                .fresh
                .iter()
                .map(|extraction| extraction.file_path.as_str())
                .collect::<Vec<_>>(),
            vec!["src/a/b.py"]
        );
        assert!(delta.refused.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    /// A symlinked directory that never had rows commits beside a real edit,
    /// and drops nothing that is not its own.
    #[cfg(unix)]
    #[test]
    fn a_new_linked_directory_drains_without_dropping_an_unrelated_file() {
        let (root, store) = indexed_tree_for_linked_directory("new", &[]);
        std::os::unix::fs::symlink(root.join("real"), root.join("alias")).unwrap();
        fs::write(root.join("other.py"), "def other_v2():\n    return 22\n").unwrap();
        store
            .enqueue_pending_paths(&[
                root.join("alias").to_string_lossy().into_owned(),
                root.join("other.py").to_string_lossy().into_owned(),
            ])
            .unwrap();
        let daemon = Daemon::new(store, root.clone());

        daemon
            .drain_pending_batch()
            .expect("a linked directory beside a real edit must commit");

        assert_eq!(
            persisted_paths(&daemon),
            vec!["other.py".to_string(), "real/x.py".to_string()]
        );
        assert!(
            daemon
                .store
                .latest_extractions()
                .unwrap()
                .iter()
                .any(|extraction| {
                    extraction.file_path == "other.py"
                        && extraction
                            .symbols
                            .iter()
                            .any(|symbol| symbol.name == "other_v2")
                }),
            "the edit in the same batch must land"
        );
        assert_eq!(daemon.store.get_pending_paths().unwrap().len(), 0);
        let _ = fs::remove_dir_all(&root);
    }

    /// A real directory replaced by a link to another directory loses the rows
    /// it held, as a full build of the new tree would.
    #[cfg(unix)]
    #[test]
    fn a_directory_replaced_by_a_link_drops_the_rows_under_it() {
        let (root, store) = indexed_tree_for_linked_directory(
            "replaced",
            &[
                ("vendor/v.py", "def v():\n    return 1\n"),
                ("vendor.py", "def sibling():\n    return 2\n"),
            ],
        );
        assert!(
            store
                .latest_extractions()
                .unwrap()
                .iter()
                .any(|extraction| extraction.file_path == "vendor/v.py"),
            "fixture precondition: vendor/v.py is indexed"
        );
        fs::remove_dir_all(root.join("vendor")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("vendor")).unwrap();
        store
            .enqueue_pending_paths(&[root.join("vendor").to_string_lossy().into_owned()])
            .unwrap();
        let daemon = Daemon::new(store, root.clone());

        daemon
            .drain_pending_batch()
            .expect("a directory replaced by a link must drain");

        assert_eq!(
            persisted_paths(&daemon),
            vec![
                "other.py".to_string(),
                "real/x.py".to_string(),
                "vendor.py".to_string()
            ],
            "vendor/v.py is under a link the walk does not descend, so a full build \
             holds no row for it; vendor.py merely shares the prefix"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// One unrepresentable filename must not stop the daemon from starting at
    /// all. The CLI build reports the refusal and continues; connect-time
    /// reconciliation used to bail instead, so a single non-UTF-8 source name
    /// killed IPC availability for the whole repository.
    #[cfg(unix)]
    #[test]
    fn a_non_utf8_source_path_is_skipped_not_fatal_at_reconcile() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("devmap-nonutf8-{stamp}"));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("ok.py"), "def ok(): pass\n").unwrap();

        let initial = extract_tree(&root).unwrap();
        let mut resolver = Resolver::new();
        resolver.index_extractions(&initial);
        let resolution = resolver.resolve_all(&initial).unwrap();
        let analysis = analyze(&initial, &resolution);
        let store = Store::open_in_memory().unwrap();
        save_scratch_generation(&store, &initial, &resolution, &analysis);

        // A source whose name is not valid UTF-8 appears after the last build.
        // Some volume configurations (APFS with name normalization among them)
        // refuse such names outright rather than storing them; there the
        // fixture cannot exist and the daemon-tolerance property has no local
        // subject, so say so instead of panicking on fixture setup.
        if let Err(error) = fs::write(
            root.join(OsStr::from_bytes(b"bad\xff.py")),
            "def odd(): pass\n",
        ) {
            if error.raw_os_error().is_some() {
                eprintln!(
                    "skipping non-UTF-8 reconcile test: this platform/volume refuses \
                     non-UTF-8 filenames ({error})"
                );
                let _ = fs::remove_dir_all(&root);
                return;
            }
            panic!("unexpected fixture failure: {error}");
        }

        let daemon = Daemon::new(store, root.clone());
        let reconciled = daemon
            .reconcile_connect_time()
            .expect("an unrepresentable filename must degrade to a skip, not kill the sweep");
        assert_eq!(
            reconciled, 0,
            "only representable paths may enter the pending queue"
        );
        assert!(daemon.store.get_pending_paths().unwrap().is_empty());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn watcher_enqueue_survives_via_store() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("devmap-daemon-{}", stamp));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("index.sqlite");
        let store = Store::open(&db).unwrap();
        store
            .enqueue_pending_paths(&[format!("{}/a.py", dir.display())])
            .unwrap();
        drop(store);
        let reopened = Store::open(&db).unwrap();
        assert_eq!(reopened.get_pending_paths().unwrap().len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_rebuild_keeps_pending_work_for_replay() {
        // closes B1 — kill-9 / crash mid-build leaves pending work for replay
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("devmap-daemon-missing-{}", stamp));
        let _ = fs::remove_dir_all(&root);
        let store = Store::open_in_memory().unwrap();
        store
            .enqueue_pending_paths(&["missing.py".to_string()])
            .unwrap();
        let daemon = Daemon::new(store, root);

        assert!(daemon.drain_pending_batch().is_err());
        assert_eq!(daemon.store.get_pending_paths().unwrap(), ["missing.py"]);
    }

    #[test]
    fn poison_path_does_not_block_a_valid_sibling_in_the_same_batch() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("devmap-batch-isolation-{stamp}"));
        fs::create_dir_all(&dir).unwrap();
        // Poisoned by bytes that are not UTF-8: a read the drain refuses and
        // retries. This was an oversized file, which is now a structural skip
        // settled in one drain rather than a failure, so it poisons nothing.
        fs::write(dir.join("a_poison.py"), [0xff, 0xfe, 0x00, 0x80]).unwrap();
        fs::write(dir.join("b_good.py"), "def healthy():\n    return 1\n").unwrap();

        let store = Store::open(dir.join("index.sqlite")).unwrap();
        store
            .enqueue_pending_paths(&["a_poison.py".into(), "b_good.py".into()])
            .unwrap();
        let daemon = Daemon::new(store, dir.clone()).with_batch_limit(2);
        assert_eq!(daemon.drain_pending_batch().unwrap(), 1);
        assert_eq!(
            daemon.store.get_pending_paths().unwrap(),
            ["a_poison.py".to_string()]
        );
        assert!(daemon
            .store
            .list_generation_paths(1)
            .unwrap()
            .contains(&"b_good.py".to_string()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_b5_s17_connect_time_sweep_enqueues_changed_new_and_deleted_files() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("devmap-daemon-catchup-{stamp}"));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("changed.py"), "def changed():\n    return 1\n").unwrap();
        fs::write(root.join("deleted.py"), "def deleted():\n    return 1\n").unwrap();

        let initial = extract_tree(&root).unwrap();
        let mut resolver = Resolver::new();
        resolver.index_extractions(&initial);
        let resolution = resolver.resolve_all(&initial).unwrap();
        let analysis = analyze(&initial, &resolution);
        let store = Store::open_in_memory().unwrap();
        save_scratch_generation(&store, &initial, &resolution, &analysis);

        fs::write(root.join("changed.py"), "def changed():\n    return 2\n").unwrap();
        fs::remove_file(root.join("deleted.py")).unwrap();
        fs::write(root.join("new.py"), "def new():\n    return 1\n").unwrap();

        let daemon = Daemon::new(store, root.clone());
        assert_eq!(daemon.reconcile_connect_time().unwrap(), 3);
        assert_eq!(
            daemon.store.get_pending_paths().unwrap(),
            ["changed.py", "deleted.py", "new.py"]
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn successful_rebuild_acknowledges_after_persisting_generation() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("devmap-daemon-success-{}", stamp));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("main.py"), "def main(): pass\n").unwrap();

        let store = Store::open_in_memory().unwrap();
        store
            .enqueue_pending_paths(&[root.join("main.py").display().to_string()])
            .unwrap();
        let daemon = Daemon::new(store, root.clone());

        assert_eq!(daemon.drain_pending_batch().unwrap(), 1);
        assert!(daemon.store.get_pending_paths().unwrap().is_empty());
        let status = daemon.store.status(":memory:").unwrap();
        assert_eq!(status.latest_generation, Some(1));
        assert!(status.node_count >= 2);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn differential_batch_does_not_read_unclaimed_files() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("devmap-daemon-delta-{stamp}"));
        fs::create_dir_all(&root).unwrap();
        let a_path = root.join("a.py");
        let b_path = root.join("b.py");
        fs::write(&a_path, "def old_a():\n    return 1\n").unwrap();
        fs::write(&b_path, "def stable_b():\n    return 2\n").unwrap();

        let initial = extract_tree(&root).unwrap();
        let mut resolver = Resolver::new();
        resolver.index_extractions(&initial);
        let resolution = resolver.resolve_all(&initial).unwrap();
        let analysis = analyze(&initial, &resolution);
        let store = Store::open_in_memory().unwrap();
        save_scratch_generation(&store, &initial, &resolution, &analysis);

        fs::write(&a_path, "def new_a():\n    return 3\n").unwrap();
        fs::remove_file(&b_path).unwrap();
        store
            .enqueue_pending_paths(&[a_path.display().to_string()])
            .unwrap();
        let daemon = Daemon::new(store, root.clone());
        assert_eq!(daemon.drain_pending_batch().unwrap(), 1);

        let persisted = daemon.store.latest_extractions().unwrap();
        assert!(persisted.iter().any(|ext| {
            ext.file_path == "a.py" && ext.symbols.iter().any(|symbol| symbol.name == "new_a")
        }));
        assert!(persisted.iter().any(|ext| {
            ext.file_path == "b.py" && ext.symbols.iter().any(|symbol| symbol.name == "stable_b")
        }));
        let _ = fs::remove_dir_all(&root);
    }

    /// A store whose latest generation holds `slow.py` refused by the parse
    /// budget (the real extractor's refusal, from a zero budget) beside a clean
    /// `a.py`, over a tree whose files are the same bytes the refusal was made
    /// from. This is the state a daemon meets after a `devmap build` that ran
    /// under load.
    fn budget_refused_daemon(tag: &str) -> (std::path::PathBuf, Daemon) {
        let root = std::env::temp_dir().join(format!(
            "devmap-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let slow = "def slow():\n    return 2\n";
        fs::write(root.join("a.py"), "def a():\n    return 1\n").unwrap();
        fs::write(root.join("slow.py"), slow).unwrap();
        let refused = devmap_extract::extract_file_with_budget("slow.py", slow, Duration::ZERO);
        assert!(refused.is_budget_refusal(), "the fixture must be a refusal");
        let initial = vec![
            devmap_extract::extract_file("a.py", "def a():\n    return 1\n"),
            refused,
        ];
        let mut resolver = Resolver::new();
        resolver.index_extractions(&initial);
        let resolution = resolver.resolve_all(&initial).unwrap();
        let analysis = analyze(&initial, &resolution);
        let store = Store::open_in_memory().unwrap();
        save_scratch_generation(&store, &initial, &resolution, &analysis);
        assert_eq!(store.latest_budget_refused_paths().unwrap(), ["slow.py"]);
        let daemon = Daemon::new(store, root.clone());
        (root, daemon)
    }

    /// What a differential write must leave true of a refused file it did not
    /// touch, and what the next build then does with it.
    fn assert_a_refusal_survives_and_the_next_build_recovers_it(
        daemon: &Daemon,
        root: &std::path::Path,
    ) {
        // Still reported, by the same listing `devmap status` renders as
        // `budget_refused`, and still stored as the refusal rather than as a
        // clean row beside the nodes of a file nothing parsed.
        let listing = daemon.store.latest_budget_refusals().unwrap();
        assert_eq!(
            listing.as_ref().map(|sample| sample.total),
            Some(1),
            "the drain dropped the refusal: {listing:?}"
        );
        assert_eq!(
            daemon.store.latest_budget_refused_paths().unwrap(),
            ["slow.py"]
        );
        let stored = daemon.store.latest_file("slow.py").unwrap().unwrap();
        assert!(
            matches!(&stored.parse_outcome, devmap_extract::ParseOutcome::Failed { reason }
                if reason.starts_with(devmap_extract::model::BUDGET_REFUSAL_PREFIX)),
            "slow.py was carried forward as {:?}",
            stored.parse_outcome
        );

        // The next build's input is exactly this path list, and a re-extraction
        // of the unchanged bytes must not come back from a cache as the refusal.
        let scanned = devmap_extract::scan_tree(root).unwrap();
        let extractions =
            devmap_store::extract_scanned_for_generation(&daemon.store, &scanned, None, None)
                .unwrap();
        let again = extractions
            .iter()
            .find(|extraction| extraction.file_path == "slow.py")
            .expect("slow.py is in the tree");
        assert!(!again.is_parse_failure(), "{:?}", again.parse_outcome);
        let mut resolver = Resolver::new();
        resolver.index_extractions(&extractions);
        let resolution = resolver.resolve_all(&extractions).unwrap();
        let analysis = analyze(&extractions, &resolution);
        daemon
            .store
            .save_generation_with_metadata(
                &extractions,
                &resolution,
                &analysis,
                GenerationWriteOpts {
                    affected_paths: daemon.store.latest_budget_refused_paths().unwrap(),
                    architecture: Some(devmap_store::derive_generation_architecture(
                        0,
                        &extractions,
                        &resolution,
                        &analysis,
                    )),
                    ..GenerationWriteOpts::default()
                },
                SCRATCH_HEAD,
            )
            .unwrap();
        assert_eq!(
            daemon
                .store
                .latest_budget_refusals()
                .unwrap()
                .map(|s| s.total),
            Some(0),
            "the build that re-extracted the refused file must clear it"
        );
    }

    /// A batch drain (HEAD unmoved) over a refused file it was not told about
    /// carries the refusal forward as a refusal.
    #[test]
    fn a_batch_drain_keeps_an_untouched_budget_refusal() {
        let (root, daemon) = budget_refused_daemon("refusal-batch");
        fs::write(root.join("a.py"), "def a():\n    return 99\n").unwrap();
        daemon
            .store
            .enqueue_pending_paths(&[root.join("a.py").display().to_string()])
            .unwrap();
        assert_eq!(daemon.drain_pending_batch().unwrap(), 1);
        assert_a_refusal_survives_and_the_next_build_recovers_it(&daemon, &root);
        let _ = fs::remove_dir_all(&root);
    }

    /// A daemon whose first extraction of every file overruns its budget, as on
    /// a stalled host, over a store that holds `a.py` before its edit.
    fn stalled_daemon_with_an_edit(tag: &str) -> (std::path::PathBuf, Daemon) {
        let (root, daemon) = budget_refused_daemon(tag);
        let daemon = daemon.with_parse_budgets(ParseBudgets {
            first_pass: Duration::ZERO,
            ..ParseBudgets::default()
        });
        fs::write(root.join("a.py"), "def edited():\n    return 2\n").unwrap();
        (root, daemon)
    }

    fn symbols_of_a(daemon: &Daemon) -> Vec<String> {
        let stored = daemon.store.latest_extractions().unwrap();
        let a = stored.into_iter().find(|ext| ext.file_path == "a.py");
        let symbols = a.expect("a.py is indexed").symbols;
        symbols.into_iter().map(|symbol| symbol.name).collect()
    }

    /// The budget is wall-clock, so a host that stalls while the daemon is
    /// inside one small file refuses it. The drain used to store that refusal
    /// and acknowledge the edit: nothing pending, no symbols, and nothing that
    /// would look at the file again.
    #[test]
    fn an_edit_whose_first_extraction_overran_the_budget_is_not_lost() {
        let (root, daemon) = stalled_daemon_with_an_edit("stalled-drain");
        for queued in ["a.py", ""] {
            daemon
                .store
                .enqueue_pending_paths(&[root.join(queued).display().to_string()])
                .unwrap();
            assert_eq!(daemon.drain_pending_batch().unwrap(), 1);
            assert_eq!(daemon.store.queued_path_count().unwrap(), 0);
            let names = symbols_of_a(&daemon);
            assert!(names.iter().any(|name| name == "edited"), "{names:?}");
            let refused = daemon.store.latest_budget_refused_paths().unwrap();
            assert!(!refused.contains(&"a.py".to_string()), "{refused:?}");
            // For the second pass, which queues the directory instead.
            fs::write(root.join("a.py"), "def edited():\n    return 3\n").unwrap();
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_build_through_the_daemon_retries_a_file_that_overran_the_budget() {
        let (root, daemon) = stalled_daemon_with_an_edit("stalled-build");
        daemon
            .run_incremental_build(DaemonBuildRequest { full: false })
            .unwrap();
        let names = symbols_of_a(&daemon);
        assert!(names.iter().any(|name| name == "edited"), "{names:?}");
        let _ = fs::remove_dir_all(&root);
    }

    /// Several refused files among accepted ones each get their own source back.
    #[test]
    fn a_retry_pairs_each_refused_file_with_its_own_source() {
        let (root, daemon) = daemon_with_one_indexed_source("stalled-pairs");
        let source = |name: &str| format!("def {name}():\n    return 1\n");
        let mut fresh = Vec::new();
        let mut over_budget = std::collections::BTreeMap::new();
        for name in ["a", "b", "c", "d", "e"] {
            let path = format!("{name}.py");
            if ["b", "d", "e"].contains(&name) {
                let refused = extract_file_with_budget(&path, &source(name), Duration::ZERO);
                assert!(refused.is_budget_refusal());
                fresh.push(refused);
                over_budget.insert(path, source(name));
            } else {
                fresh.push(extract_file(&path, &source(name)));
            }
        }
        daemon.retry_over_budget(&over_budget, &mut fresh).unwrap();
        assert_eq!(fresh.len(), 5);
        for extraction in &fresh {
            let name = extraction.file_path.trim_end_matches(".py");
            assert!(
                extraction.symbols.iter().any(|symbol| symbol.name == name),
                "{extraction:?}"
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// A shutdown during the retry leaves the edit queued for the next daemon.
    #[test]
    fn a_retry_stopped_by_shutdown_leaves_the_edit_queued() {
        let (root, daemon) = stalled_daemon_with_an_edit("stalled-shutdown");
        daemon
            .store
            .enqueue_pending_paths(&[root.join("a.py").display().to_string()])
            .unwrap();
        daemon.build_cancel.cancel();
        let error = daemon.drain_pending_batch().unwrap_err();
        assert!(is_cancelled_build(&error), "{error:#}");
        assert_eq!(daemon.store.queued_path_count().unwrap(), 1);
        assert!(!symbols_of_a(&daemon).iter().any(|name| name == "edited"));
        let _ = fs::remove_dir_all(&root);
    }

    /// The scan branch (HEAD moved, one file's hash differs) re-reads the whole
    /// tree and hands the store every extraction, including a clean one for the
    /// refused file whose bytes did not change. The store must not read that
    /// fresh extraction as license to forget the refusal it still carries, and
    /// must not leave the refused file as a clean row either.
    #[test]
    fn a_scanning_drain_keeps_an_untouched_budget_refusal() {
        let (root, daemon) = budget_refused_daemon("refusal-scan");
        fs::write(root.join("a.py"), "def a():\n    return 99\n").unwrap();
        daemon
            .store
            .enqueue_pending_paths(&[root.join("a.py").display().to_string()])
            .unwrap();
        let moved = "b".repeat(40);
        assert_eq!(
            daemon
                .drain_pending_batch_with_head(&move |_: &std::path::Path| Ok(moved.clone()))
                .unwrap(),
            1
        );
        assert_eq!(
            daemon
                .store
                .latest_generation_head_sha()
                .unwrap()
                .as_deref(),
            Some("b".repeat(40).as_str()),
            "the premise: this drain took the moved-HEAD scan branch"
        );
        assert_a_refusal_survives_and_the_next_build_recovers_it(&daemon, &root);
        let _ = fs::remove_dir_all(&root);
    }

    /// A drain that ended on `BuildCancelled` is the shutdown, never a failure
    /// to back off from (even when other context wraps the error).
    #[test]
    fn a_cancelled_drain_is_classified_as_shutdown_not_failure() {
        use anyhow::Context;
        let cancelled = anyhow::Error::new(devmap_extract::BuildCancelled);
        assert!(is_cancelled_build(&cancelled));
        let wrapped: anyhow::Result<()> =
            Err(anyhow::Error::new(devmap_extract::BuildCancelled)).context("drain");
        assert!(is_cancelled_build(&wrapped.unwrap_err()));
        assert!(!is_cancelled_build(&anyhow::anyhow!("disk full")));
    }

    /// A shutdown requested before (or while) a scanning drain extracts must
    /// stop that drain with `BuildCancelled`: no generation is written, and the
    /// claimed path is neither acknowledged nor charged an attempt, so the next
    /// daemon redoes it. `request_shutdown` is the same route SIGTERM takes.
    #[test]
    fn a_shutdown_cancels_a_scanning_drain_and_leaves_its_work_queued() {
        let (root, daemon) = budget_refused_daemon("refusal-cancel");
        fs::write(root.join("a.py"), "def a():\n    return 99\n").unwrap();
        daemon
            .store
            .enqueue_pending_paths(&[root.join("a.py").display().to_string()])
            .unwrap();
        let before = daemon.store.latest_generation_head_sha().unwrap();
        daemon.request_shutdown();
        let moved = "b".repeat(40);
        let error = daemon
            .drain_pending_batch_with_head(&move |_: &std::path::Path| Ok(moved.clone()))
            .expect_err("a drain started after a shutdown request must be cancelled");
        assert!(
            error.is::<devmap_extract::BuildCancelled>(),
            "wrong error: {error:#}"
        );
        assert_eq!(
            daemon.store.latest_generation_head_sha().unwrap(),
            before,
            "a cancelled drain must not commit a generation"
        );
        assert_eq!(
            daemon.store.get_pending_paths().unwrap().len(),
            1,
            "the cancelled drain's work must stay queued"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// ATTACK: shutdown at a random moment against a real `run_loop` whose
    /// pending path forces the whole-tree (cancellable) drain. Whatever the
    /// interleaving: the loop must return Ok, release the socket and lock, and
    /// the queue must be either fully drained or untouched and uncharged.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn attack_shutdown_at_a_random_moment_leaves_the_queue_drained_or_untouched() {
        let mut state = 0x9E3779B97F4A7C15u64;
        let (mut drained, mut left_queued) = (0, 0);
        for round in 0..40 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let delay = Duration::from_micros(state % 60_000);
            let (root, daemon) = budget_refused_daemon(&format!("atk-shut-{round}"));
            fs::write(root.join("a.py"), "def a():\n    return 99\n").unwrap();
            daemon
                .store
                .enqueue_pending_paths(&[root.join("a.py").display().to_string()])
                .unwrap();
            let queued = daemon.store.get_pending_paths().unwrap();
            let socket = std::path::PathBuf::from(format!(
                "/tmp/devmap-atk-{}-{round}.sock",
                std::process::id()
            ));
            let lock = crate::protocol::ipc_lock_path(&socket);
            let _ = fs::remove_file(&socket);
            let _ = fs::remove_file(&lock);
            let daemon = daemon
                .with_ipc_path(socket.clone())
                .with_idle_poll(Duration::from_millis(5));
            if round % 4 == 0 {
                // Before the loop even starts.
                daemon.request_shutdown();
            }
            let running = daemon.clone();
            let task = tokio::spawn(async move { running.run_loop().await });
            if round % 4 != 0 {
                tokio::time::sleep(delay).await;
                daemon.request_shutdown();
            }
            let outcome = tokio::time::timeout(Duration::from_secs(30), task)
                .await
                .unwrap_or_else(|_| panic!("round {round}: run_loop hung after shutdown"))
                .expect("run_loop must not panic");
            assert!(outcome.is_ok(), "round {round}: {outcome:?}");
            assert!(!socket.exists(), "round {round}: socket left behind");
            assert!(!lock.exists(), "round {round}: lock left behind");
            let pending = daemon.store.get_pending_paths().unwrap();
            if pending.is_empty() {
                drained += 1;
            } else {
                left_queued += 1;
                let _ = &queued;
                for path in &pending {
                    assert_eq!(
                        daemon.store.pending_attempts(path).unwrap(),
                        Some(0),
                        "round {round}: a shutdown charged {path} an attempt"
                    );
                }
            }
            let _ = fs::remove_dir_all(&root);
        }
        eprintln!("drained={drained} left_queued={left_queued}");
    }

    /// A checkout that lands *during* a drain must not be able to stamp itself
    /// onto a generation built from the previous one.
    ///
    /// The drain used to read git HEAD twice: once to decide whether the stored
    /// rows may be carried forward, and again — after extraction, resolution
    /// and analysis, seconds later on any real repository — to stamp the
    /// generation. A `git checkout` in between made it decide "unmoved, carry
    /// forward" and then record the HEAD it had moved to. The next drain then
    /// compared the current HEAD against that stamp, found them equal, and
    /// carried forward again: the rebuild the checkout called for is never run,
    /// because the check reads its own mistake back as proof nothing happened.
    ///
    /// The reading is injected because a test cannot schedule a checkout into
    /// the middle of a resolve. A reader that answers differently the second
    /// time makes the two-read shape visible directly: there must be no second
    /// call, and the stamp must be the answer the decision was made on.
    #[test]
    fn one_drain_reads_git_head_exactly_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let root = std::env::temp_dir().join(format!(
            "devmap-head-once-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("src")).unwrap();
        let root = root.canonicalize().unwrap();
        fs::write(root.join("src/a.py"), "def a():\n    return 1\n").unwrap();

        let decided_at = "a".repeat(40);
        let moved_to = "b".repeat(40);

        let daemon = Daemon::new(Store::open_in_memory().unwrap(), root.clone());
        daemon
            .store
            .enqueue_pending_paths_under_root(&root, &["src/a.py".to_string()])
            .unwrap();
        let first = decided_at.clone();
        assert_eq!(
            daemon
                .drain_pending_batch_with_head(&move |_: &std::path::Path| Ok(first.clone()))
                .unwrap(),
            1
        );

        // A file the drain is never told about, so a carry-forward and a full
        // re-extraction are distinguishable from the stored generation alone.
        fs::write(root.join("src/b.py"), "def b():\n    return 2\n").unwrap();
        fs::write(root.join("src/a.py"), "def a():\n    return 99\n").unwrap();
        daemon
            .store
            .enqueue_pending_paths_under_root(&root, &["src/a.py".to_string()])
            .unwrap();

        let reads = AtomicUsize::new(0);
        let decided = decided_at.clone();
        let moved = moved_to.clone();
        let drained = daemon
            .drain_pending_batch_with_head(&move |_: &std::path::Path| {
                // First answer matches the stored generation, so the drain
                // decides "carry forward". Every later answer is the checkout
                // that landed while it was working.
                if reads.fetch_add(1, Ordering::SeqCst) == 0 {
                    Ok(decided.clone())
                } else {
                    Ok(moved.clone())
                }
            })
            .unwrap();
        assert_eq!(drained, 1);

        assert_eq!(
            daemon
                .store
                .latest_generation_head_sha()
                .unwrap()
                .as_deref(),
            Some(decided_at.as_str()),
            "the generation must be stamped at the HEAD its carry-forward decision \
             was made against; stamping a later reading is what makes the next \
             drain believe the checkout never happened"
        );
        let mut persisted: Vec<String> = daemon
            .store
            .latest_extractions()
            .unwrap()
            .into_iter()
            .map(|extraction| extraction.file_path)
            .collect();
        persisted.sort();
        assert_eq!(
            persisted,
            vec!["src/a.py".to_string()],
            "and it must be the generation that decision produced"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// A stored key that cannot be spelled is a refusal, not a renamed file.
    ///
    /// `to_string_lossy` on a name whose bytes are not UTF-8 does not produce
    /// the path; it produces a different one, with `U+FFFD` where the bytes
    /// were. Stored as an extraction key that is a row nothing can ever match;
    /// used as a queue entry it names a file that does not exist, which the
    /// drain reconciles as a *deletion*. Either way a conversion that could not
    /// be performed answered exactly like one that was.
    #[cfg(unix)]
    #[test]
    fn a_stored_path_that_is_not_utf8_is_refused_not_lossily_renamed() {
        use std::os::unix::ffi::OsStrExt;

        let root = std::path::Path::new("/repo");
        let unrepresentable = root.join(std::ffi::OsStr::from_bytes(b"src/caf\xe9.py"));
        assert!(
            unrepresentable.to_str().is_none(),
            "the fixture must actually be unrepresentable"
        );
        let error = stored_path(root, &unrepresentable)
            .expect_err("an unspellable key must be refused, not invented");
        assert!(
            error.to_string().contains("not UTF-8"),
            "and the refusal must say why: {error}"
        );

        // Positive control: ordinary names still resolve, and still resolve to
        // forward slashes.
        assert_eq!(
            stored_path(root, &root.join("src/cafe.py")).unwrap(),
            StoredKey::Key("src/cafe.py".to_string())
        );
    }

    /// A wholly-failed batch reports a bounded sample and the honest total.
    ///
    /// The message itemised every failure. `batch_limit` is 8192 and each entry
    /// is a path plus a rendered error, so a batch that went entirely wrong —
    /// a vendored tree that lost its read bit, a mount that went away — built a
    /// megabyte-scale string, handed it to `run_loop`, and had it logged whole
    /// on every backoff retry for as long as the condition lasted. Bounding it
    /// without carrying the total would be the other failure: five named paths
    /// and nothing saying there were more reads exactly like a batch in which
    /// only five things went wrong.
    #[cfg(unix)]
    #[test]
    fn a_wholly_failed_batch_reports_a_bounded_sample_and_the_real_total() {
        use std::os::unix::fs::PermissionsExt;

        let (root, daemon) = daemon_with_one_indexed_source("failure-sample");
        let daemon = daemon.with_batch_limit(64);
        let poisoned = DRAIN_FAILURE_SAMPLE * 3;
        let mut paths = Vec::new();
        for index in 0..poisoned {
            let relative = format!("src/poison_{index}.py");
            let path = root.join(&relative);
            fs::write(&path, "def poisoned():\n    return 1\n").unwrap();
            // Readable-by-nobody, so the read inside the drain fails while the
            // file plainly still exists — a failure, not a deletion.
            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
            paths.push(relative);
        }
        if !restriction_holds(root.join(&paths[0])) {
            return;
        }
        // The one indexed source is not enqueued, so every claimed path fails.
        daemon
            .store
            .enqueue_pending_paths_under_root(&root, &paths)
            .unwrap();

        let error = daemon
            .drain_pending_batch()
            .expect_err("every claimed path failed, so the batch must fail");
        let rendered = error.to_string();

        assert!(
            rendered.contains(&format!("all {poisoned} claimed path(s) failed")),
            "the honest total must be reported, got: {rendered}"
        );
        let named = paths
            .iter()
            .filter(|relative| rendered.contains(relative.as_str()))
            .count();
        assert_eq!(
            named, DRAIN_FAILURE_SAMPLE,
            "exactly the sample may be itemised; {named} of {poisoned} were named in: \
             {rendered}"
        );
        assert!(
            rendered.contains(&format!(
                "{} more not shown",
                poisoned - DRAIN_FAILURE_SAMPLE
            )),
            "and the elided count must be stated, or the sample reads as the whole \
             set: {rendered}"
        );

        for relative in &paths {
            let _ = fs::set_permissions(root.join(relative), fs::Permissions::from_mode(0o600));
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// A scratch tree holding one previously-indexed source, and a daemon
    /// rooted at it. Returns the canonical root and the daemon.
    fn daemon_with_one_indexed_source(tag: &str) -> (std::path::PathBuf, Daemon) {
        let root = std::env::temp_dir().join(format!(
            "devmap-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("src")).unwrap();
        let root = root.canonicalize().unwrap();
        fs::write(root.join("src/a.py"), "def a():\n    return 1\n").unwrap();
        let daemon = Daemon::new(Store::open_in_memory().unwrap(), root.clone());
        (root, daemon)
    }

    /// A path queued while a build runs names bytes that build may not have read,
    /// and the git HEAD marker a HEAD it did not see. Both have to outlive it; a
    /// path queued before it started is answered by it.
    #[test]
    fn a_build_retires_only_what_was_queued_before_it_read_the_tree() {
        for full in [true, false] {
            let (root, _) = daemon_with_one_indexed_source(&format!("queued-{full}"));
            let db = root.join(".devcouncil/codeintel/devmap.sqlite");
            fs::create_dir_all(db.parent().unwrap()).unwrap();
            let edited = root.join("src/a.py");
            let mut daemon = Daemon::new(Store::open(&db).unwrap(), root.clone());
            daemon
                .run_incremental_build(DaemonBuildRequest { full: true })
                .unwrap();

            fs::write(root.join("src/b.py"), "def b():\n    return 1\n").unwrap();
            fs::write(&edited, "def a():\n    return 2\n").unwrap();
            let earlier = root.join("src").to_string_lossy().into_owned();
            let late = vec![
                "src/a.py".to_string(),
                crate::watcher::GIT_HEAD_SENTINEL.to_string(),
            ];
            daemon.store.enqueue_pending_paths(&[earlier]).unwrap();
            let queued = late.clone();
            let writer = Store::open(&db).unwrap();
            daemon.build_probe = Some(Arc::new(move || {
                fs::write(&edited, "def a():\n    return 3\n").unwrap();
                writer.enqueue_pending_paths(&queued).unwrap();
            }));
            daemon
                .run_incremental_build(DaemonBuildRequest { full })
                .unwrap();
            let mut left = daemon.store.get_pending_paths().unwrap();
            left.sort();
            let mut late = late;
            late.sort();
            assert_eq!(left, late, "full={full}");
            let _ = fs::remove_dir_all(root);
        }
    }

    /// A file removed between the existence check and the read is a deletion,
    /// not a failed attempt.
    ///
    /// `collect_pending_path` stats the path, canonicalizes it, stats it again
    /// inside the stable read, and only then reads it. A create-then-delete —
    /// an editor's scratch file, a build's intermediate, `git checkout` churn —
    /// routinely lands in one of those windows. Every one of them used to
    /// propagate as an error, and an error charges the path a retry attempt:
    /// five of those and the store quarantines it *permanently*, so a file that
    /// was only ever deleted stops being indexed for the life of the store and
    /// shows up in `degraded_reason` as though something were wrong with it.
    ///
    /// The `!exists()` branch already answers "deleted" for exactly this file.
    /// Losing a race to reach that branch must not change the answer.
    #[test]
    fn a_source_removed_while_it_is_read_is_reconciled_as_a_deletion() {
        let (root, daemon) = daemon_with_one_indexed_source("vanish-read");
        let previous = vec![extract_file("src/a.py", "def a():\n    return 1\n")];

        let delta = daemon
            .collect_pending_path_with(&root, &previous, "src/a.py", &|_, _| {
                Err(anyhow::Error::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "No such file or directory (os error 2)",
                ))
                .context("cannot read changed source \"src/a.py\""))
            })
            .expect(
                "a file that stopped existing under the reader is a deletion the queue \
                 already knows how to express, not an attempt to charge toward quarantine",
            );

        assert!(
            delta.deleted.contains("src/a.py"),
            "the vanished path must be reconciled as deleted, got {:?}",
            delta.deleted
        );
        assert!(
            delta.fresh.is_empty(),
            "and nothing may be extracted from a file that is not there"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// A path whose existence cannot be determined must not be reported gone.
    ///
    /// `Path::exists()` and `Path::is_dir()` answer `false` for *every* stat
    /// failure, not only "no such file": a symlink loop (`ELOOP`), a parent
    /// that lost `+x` (`EACCES`), a stale handle on a network mount. Each is a
    /// question that could not be answered, and the drain answered all of them
    /// with a **deletion** — which removes the file's rows from the graph. That
    /// is the one direction that destroys information: a wrongly-kept row is
    /// stale, a wrongly-dropped one is a symbol the dead-code pass is now free
    /// to call unreferenced.
    ///
    /// The undecidable answer is a failure, which the queue already knows what
    /// to do with: retry, then quarantine and name the path in
    /// `degraded_reason`. `admitted_watch_path` states the same rule for the
    /// same cases on the way in.
    #[cfg(unix)]
    #[test]
    fn a_path_whose_existence_is_undecidable_is_not_reported_deleted() {
        let (root, daemon) = daemon_with_one_indexed_source("eloop");
        // Self-referential: every stat of it returns ELOOP.
        std::os::unix::fs::symlink("looped.py", root.join("src/looped.py")).unwrap();
        assert!(
            fs::metadata(root.join("src/looped.py")).is_err(),
            "the fixture must actually be unstattable"
        );
        let previous = vec![extract_file(
            "src/looped.py",
            "def looped():\n    return 1\n",
        )];

        let error = daemon
            .collect_pending_path(&root, &previous, "src/looped.py")
            .expect_err(
                "a stat that could not run must not answer the same as one that ran and \
                 found the file gone — that answer deletes the file's rows",
            );
        assert!(
            error.to_string().contains("still exists"),
            "and the refusal must say the question is the one that failed: {error}"
        );

        // Positive control: a path that is genuinely absent is still a deletion.
        let previous = vec![extract_file("src/gone.py", "def gone():\n    return 1\n")];
        let delta = daemon
            .collect_pending_path(&root, &previous, "src/gone.py")
            .expect("an absent path is an answerable question");
        assert!(
            delta.deleted.contains("src/gone.py"),
            "a file that is not there is deleted, got {:?}",
            delta.deleted
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// The OFF direction, and the reason this is a `NotFound` check and not a
    /// blanket `Ok`: a file that exists but cannot be read is a *failure*.
    /// Retrying it can succeed once the permission is fixed, and answering
    /// "deleted" would drop its rows out of the graph on the strength of a
    /// check that never ran.
    #[test]
    fn an_unreadable_source_is_still_a_failure_not_a_deletion() {
        let (root, daemon) = daemon_with_one_indexed_source("vanish-denied");
        let previous = vec![extract_file("src/a.py", "def a():\n    return 1\n")];

        let error = daemon
            .collect_pending_path_with(&root, &previous, "src/a.py", &|_, _| {
                Err(anyhow::Error::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Permission denied (os error 13)",
                ))
                .context("cannot read changed source \"src/a.py\""))
            })
            .expect_err("an unreadable file that still exists must not read as deleted");
        assert!(
            error.to_string().contains("cannot read changed source"),
            "and the refusal must still name the read, got: {error}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// The wrapper must keep the `io::ErrorKind` reachable.
    ///
    /// `read_stable_source_with` formatted its cause into a message, which left
    /// "the file was removed" indistinguishable from every other read failure
    /// once it reached the caller — a fact that only survives as text is not
    /// one anything can branch on, and the branch above is what keeps an
    /// ordinary deletion out of quarantine.
    #[test]
    fn a_vanished_read_stays_recognisable_as_vanished() {
        let (root, daemon) = daemon_with_one_indexed_source("vanish-chain");
        drop(daemon);
        let path = root.join("src/a.py");

        let error = read_stable_source_with(&path, "src/a.py", || {
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "No such file or directory (os error 2)",
            ))
        })
        .expect_err("the injected read fails");
        assert!(
            error.to_string().contains("cannot read changed source"),
            "the message must not change: {error}"
        );
        assert!(
            vanished_under_the_reader(&error),
            "and the kind must survive the wrapping, or the caller cannot tell a \
             deletion from a device error: {error:?}"
        );

        let denied = read_stable_source_with(&path, "src/a.py", || {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Permission denied (os error 13)",
            ))
        })
        .expect_err("the injected read fails");
        assert!(
            !vanished_under_the_reader(&denied),
            "and a predicate that answered yes to everything would be worth nothing"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn stat_read_stat_never_accepts_a_concurrently_changing_file() {
        let root = std::env::temp_dir().join(format!(
            "devmap-stable-read-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("changing.py");
        fs::write(&path, "x = 1\n").unwrap();
        let mut iteration = 0;
        let error = read_stable_source_with(&path, "changing.py", || {
            let observed = fs::read_to_string(&path)?;
            iteration += 1;
            fs::write(&path, "#".repeat(10 + iteration))?;
            Ok(observed)
        })
        .unwrap_err();
        assert!(error.to_string().contains("did not stabilize"));
        fs::remove_dir_all(root).unwrap();
    }

    /// Short unix socket base for fixtures: macOS `temp_dir()` alone exceeds
    /// the 100-byte portable sockaddr_un limit once a file name is appended,
    /// which would make every assertion here trip the path-length guard
    /// instead of the behavior under test.
    #[cfg(unix)]
    fn short_unix_fixture_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::path::PathBuf::from("/tmp")
            .join(format!("devmap-fx-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A daemon that cannot bind says so, and says it without spending a clock.
    ///
    /// This is the failure the endpoint signal exists for. The endpoint is
    /// occupied by a live listener, so `UnixIpcServer::bind` refuses at once
    /// and the socket the old wait was stat-polling for will never appear —
    /// which that wait could only render as "it did not bind in time", after
    /// its full 500 x 20 ms. Measured at the time: `run_loop` answered in
    /// milliseconds and the poll reported a timeout 11.5 s later, the same
    /// shape and within 2% the same runtime as the flake that prompted this.
    ///
    /// Two things are pinned. The signal must *not* latch for a start that
    /// failed — a readiness flag that fires on the attempt would be worse than
    /// the stat-poll, since it would report a live endpoint where there is
    /// none. And the answer must arrive well inside the budget the old shape
    /// needed, so a return to stat-polling fails here rather than passing
    /// slowly.
    ///
    /// That second bound is timed from the daemon's own liveness probe, not
    /// from the spawn. `run_loop` binds the store, captures the executable
    /// identity, installs the signal handlers and starts a recursive file
    /// watcher before `bind` is ever reached, and none of that is under test
    /// here. Measured on this machine by timing a *control* daemon that binds
    /// successfully: that prologue costs 41 ms idle and 0.79 s to 5.06 s under
    /// eight concurrent copies of this module — a 120x spread that a flat
    /// deadline from the spawn charges to the code. The answer itself stayed
    /// within 0.25 s to 1.50 s across the same runs. So the prologue alone
    /// reached the 5 s this test used to allow for both, which is why it failed
    /// 3 times in 24 runs at that load and passes 48 of 48 anchored below.
    ///
    /// The probe is what separates them. `UnixIpcServer::bind` decides whether
    /// an existing socket is live by *connecting* to it, so the squatter
    /// accepting a connection is the observable instant at which startup is
    /// behind the daemon and `bind` has reached its decision. Everything before
    /// it belongs to the machine; everything after it belongs to the code, and
    /// only the second is bounded — at 2 s, which is tighter than the 5 s it
    /// replaces and cannot be spent by a loaded host. The outer limits below
    /// are hang guards, deliberately far out of reach: a bound that fires on
    /// load is the failure being fixed here.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_daemon_that_cannot_bind_reports_why_instead_of_timing_out() {
        use std::time::Instant;

        /// How long the answer may take once `bind` has reached its decision.
        const ANSWER_BUDGET: Duration = Duration::from_secs(2);
        /// Not a bound — only a guard so a wedged fixture fails instead of
        /// hanging the suite. Startup is whatever the host makes it.
        const HANG_GUARD: Duration = Duration::from_secs(120);

        let root = short_unix_fixture_dir("occupied");
        fs::write(root.join("main.py"), "def main(): pass\n").unwrap();
        let socket = root.join("taken.sock");

        // A live endpoint on the path, answering, so `bind`'s liveness probe
        // refuses to reclaim it rather than treating it as a stale socket. The
        // first connection it accepts is that probe, and its arrival is what
        // the budget above is measured from.
        let squatter = tokio::net::UnixListener::bind(&socket).unwrap();
        let (probed_tx, probed) = tokio::sync::oneshot::channel();
        let accepting = tokio::spawn(async move {
            let mut probed_tx = Some(probed_tx);
            loop {
                if squatter.accept().await.is_ok() {
                    if let Some(sender) = probed_tx.take() {
                        let _ = sender.send(Instant::now());
                    }
                }
            }
        });

        let daemon = Daemon::new(Store::open_in_memory().unwrap(), root.clone())
            .with_ipc_path(socket.clone())
            .with_idle_poll(Duration::from_millis(20))
            .with_max_idle(None);
        let watching = daemon.clone();
        let mut task = tokio::spawn(async move { daemon.run_loop().await });

        // Stated, not inferred: a probe that was never observed means the
        // budget below was never applied to anything, which must not read the
        // same as a budget that was applied and held.
        let probed = tokio::time::timeout(HANG_GUARD, probed)
            .await
            .expect("the daemon must reach its bind attempt")
            .expect("the accept loop must outlive the probe it reports");
        let reported = tokio::time::timeout(HANG_GUARD, async {
            tokio::select! {
                biased;
                () = watching.wait_until_serving() => None,
                ended = &mut task => Some(ended),
            }
        })
        .await
        .expect("a daemon whose endpoint is occupied must not leave the caller waiting");
        let answered = Instant::now().saturating_duration_since(probed);

        let ended = reported.expect(
            "the endpoint signal latched for a daemon that never bound: it must \
             mean a live endpoint, not an attempted one",
        );
        let error = ended
            .expect("the run loop must fail, not panic")
            .expect_err("binding an occupied endpoint must not report success");
        assert!(
            error.to_string().contains("already active"),
            "the failure must name the cause a caller can act on, not the clock: {error}"
        );
        assert!(
            answered <= ANSWER_BUDGET,
            "the refusal was already decided; reporting it took {answered:?}, \
             past the {ANSWER_BUDGET:?} budget, which is the shape of a caller \
             waiting out a poll instead of being told"
        );

        accepting.abort();
        let _ = accepting.await;
        fs::remove_dir_all(&root).unwrap();
    }

    /// The endpoint signal outlives the endpoint.
    ///
    /// A daemon's socket existing is a fact with a short and unpredictable
    /// life: every retirement path unlinks it, and the short-idle daemons this
    /// crate tests with can be gone before the first stat. Anything that waits
    /// on the *path* therefore has a window it can miss, and missing it is
    /// indistinguishable from a daemon that never started. The signal is
    /// latched precisely so that window does not exist, and this pins it —
    /// asked after the daemon has retired and taken its socket with it, it
    /// still answers.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_endpoint_signal_is_still_answerable_after_the_endpoint_is_gone() {
        let root = short_unix_fixture_dir("latched");
        fs::write(root.join("main.py"), "def main(): pass\n").unwrap();
        let socket = root.join("brief.sock");

        let daemon = Daemon::new(Store::open_in_memory().unwrap(), root.clone())
            .with_ipc_path(socket.clone())
            .with_idle_poll(Duration::from_millis(10))
            .with_max_idle(Some(Duration::from_millis(20)));

        // Run to completion in this task: the daemon binds and retires with
        // nobody watching, which is the case a poll cannot cover.
        let outcome = tokio::time::timeout(Duration::from_secs(30), daemon.run_loop())
            .await
            .expect("a daemon with a 20 ms idle bound must retire");
        assert!(outcome.is_ok(), "idle retirement reported: {outcome:?}");
        assert!(
            !socket.exists(),
            "precondition: the endpoint must already be released, so the only \
             thing left to ask is the signal"
        );

        tokio::time::timeout(Duration::from_secs(5), daemon.wait_until_serving())
            .await
            .expect("the signal must still report that the endpoint came up");

        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn status_answers_while_the_connect_time_sweep_is_still_running() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // A barrier proves that the sweep is still running when IPC answers.
        // Timing a large fixture can pass after a synchronous sweep has blocked
        // the executor and finished, or fail merely because hashing got faster.
        let root = short_unix_fixture_dir("bindfirst");
        fs::write(root.join("main.py"), "def main(): pass\n").unwrap();
        let socket = root.join("b.sock");
        let mut daemon = Daemon::new(Store::open_in_memory().unwrap(), root.clone())
            .with_ipc_path(socket.clone())
            .with_idle_poll(Duration::from_millis(10))
            .with_max_idle(Some(Duration::from_secs(30)));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let started_tx = std::sync::Mutex::new(Some(started_tx));
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = std::sync::Mutex::new(release_rx);
        let completed = Arc::new(AtomicBool::new(false));
        let probe_completed = completed.clone();
        daemon.connect_time_probe = Some(Arc::new(move || {
            if let Some(started) = started_tx.lock().unwrap().take() {
                started.send(()).unwrap();
                // Bounded even on the broken synchronous path, which blocks
                // this test's single executor thread from sending the release.
                let _ = release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5));
                probe_completed.store(true, Ordering::SeqCst);
            }
        }));
        let running = daemon.clone();
        let task = tokio::spawn(async move { running.run_loop().await });
        tokio::time::timeout(Duration::from_secs(10), started_rx)
            .await
            .unwrap()
            .unwrap();

        let answer = tokio::time::timeout(Duration::from_secs(2), async {
            let mut stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
            stream
                .write_all(b"{\"version\":1,\"cmd\":\"status\"}\n")
                .await
                .unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).await.unwrap();
            serde_json::from_str::<serde_json::Value>(response.trim()).unwrap()
        })
        .await;
        let answered_during_sweep = !completed.load(Ordering::SeqCst);
        let _ = release_tx.send(());
        daemon.request_shutdown();
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("shutdown must finish")
            .unwrap()
            .unwrap();
        fs::remove_dir_all(&root).unwrap();

        assert!(
            answered_during_sweep,
            "sweep blocked the IPC executor until it finished"
        );
        let payload = answer.expect("status must answer while the sweep is blocked");
        assert_eq!(payload["ok"], true);
        assert_eq!(payload["result"]["is_fresh"], false);
        assert!(payload["result"]["degraded_reason"]
            .as_str()
            .unwrap()
            .contains("unverified"));
        assert!(payload["result"]["generation_id"].is_null());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_idle_daemon_with_no_pending_work_retires_itself() {
        // Orphaned daemons used to live forever: spawned detached, they kept
        // their store open and their watcher running with no consumer at all.
        // A bounded idle lifetime retires them; pending work keeps them alive.
        let root = short_unix_fixture_dir("idle");
        fs::write(root.join("main.py"), "def main(): pass\n").unwrap();

        let socket = root.join("idle.sock");
        let daemon = Daemon::new(Store::open_in_memory().unwrap(), root.clone())
            .with_ipc_path(socket.clone())
            .with_idle_poll(Duration::from_millis(20))
            .with_max_idle(Some(Duration::from_millis(100)));
        let watching = daemon.clone();
        let mut task = tokio::spawn(async move { daemon.run_loop().await });

        // This one always did ask whether the task had died — it is where the
        // question came from — but it asked between stats, so a daemon that
        // died in the same window its socket would have appeared in still
        // reported the socket's absence. Racing the endpoint signal asks it
        // continuously. The 100 ms idle bound also means this daemon may have
        // retired before the first stat: the latched signal answers anyway,
        // which the `socket.exists()` that followed could not, so the
        // assertion itself has to be on the signal rather than on the path.
        serving_or_dead(&watching, &mut task).await;

        let result = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("daemon did not retire within its idle bound")
            .expect("retirement task panicked");
        result.expect("idle retirement must be a clean exit");
        for _ in 0..100 {
            if !socket.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!socket.exists(), "retired daemon leaked its IPC endpoint");
        fs::remove_dir_all(root).unwrap();
    }

    /// K-A3, closing the loop: what the watcher emits when the OS says it
    /// dropped events must actually re-index the tree, and must make the
    /// freshness surfaces say so while it is outstanding.
    ///
    /// The unit test beside `watch_event_paths` proves the notice produces this
    /// queue entry. This proves the entry is worth producing: it goes through
    /// the same `enqueue_pending_paths_under_root` the daemon's watcher
    /// callback calls, the same `Store::status` the IPC `status` answer derives
    /// `is_fresh` from, and the same `drain_pending_batch` the tick runs.
    ///
    /// The file added here is one no incremental event ever named — exactly
    /// what a dropped-event window leaves behind.
    #[test]
    fn a_rescan_request_re_indexes_the_tree_and_is_not_reported_fresh() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("devmap-daemon-rescan-{stamp}"));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("main.py"), "def main():\n    return 1\n").unwrap();

        let initial = extract_tree(&root).unwrap();
        let mut resolver = Resolver::new();
        resolver.index_extractions(&initial);
        let resolution = resolver.resolve_all(&initial).unwrap();
        let analysis = analyze(&initial, &resolution);
        let store = Store::open_in_memory().unwrap();
        save_scratch_generation(&store, &initial, &resolution, &analysis);

        // The window in which the OS dropped events: this file appears, and no
        // per-path event for it is ever delivered.
        fs::write(
            root.join("missed.py"),
            "def missed_in_the_gap():\n    return 1\n",
        )
        .unwrap();

        let daemon = Daemon::new(store, root.clone());
        assert!(
            !daemon
                .store
                .latest_extractions()
                .unwrap()
                .iter()
                .any(|extraction| extraction.file_path == "missed.py"),
            "precondition: the missed file must not already be indexed"
        );
        assert_eq!(
            daemon.store.status("<memory>").unwrap().pending_count,
            0,
            "precondition: nothing queued, so `is_fresh` currently answers true"
        );

        let canonical_root = root.canonicalize().unwrap();
        let report = daemon
            .store
            .enqueue_pending_paths_under_root(
                &canonical_root,
                &crate::watcher::whole_tree_rescan(&canonical_root),
            )
            .unwrap();
        assert!(
            report.refused.is_empty(),
            "the rescan request must be an acceptable queue entry: {:?}",
            report.refused
        );
        assert!(
            daemon.store.status("<memory>").unwrap().pending_count > 0,
            "a repository whose watcher lost coverage must not read as fresh \
             until the rescan has run"
        );

        assert_eq!(
            daemon.drain_pending_batch().unwrap(),
            1,
            "the rescan entry must be claimed and acknowledged"
        );
        assert!(
            daemon
                .store
                .latest_extractions()
                .unwrap()
                .iter()
                .any(|extraction| extraction.file_path == "missed.py"),
            "the rescan must pick up the file no event ever named"
        );
        assert_eq!(
            daemon.store.status("<memory>").unwrap().pending_count,
            0,
            "and the tree is genuinely fresh again once it has run"
        );

        fs::remove_dir_all(root).unwrap();
    }

    /// A directory and a file inside it, claimed in the same batch, describe the
    /// same file twice — and the store refuses a generation whose input names a
    /// path twice ("duplicate extraction path in generation input").
    ///
    /// Found end to end while proving K-A3: a rescan queues the repository root
    /// beside the per-path events that did survive the drop, every drain then
    /// failed on the collision, and the retries backed off to 64 s while
    /// `pending_count` stayed non-zero — a queue that could never drain. The
    /// same collision was already reachable without a rescan (a new
    /// subdirectory and a file inside it arrive in one watcher batch); the
    /// rescan just makes it the normal case.
    ///
    /// The extractions are deduplicated where they are collected, so no caller
    /// has to know that two queue entries can cover one file.
    #[test]
    fn a_directory_and_a_file_inside_it_in_one_batch_do_not_collide() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("devmap-daemon-overlap-{stamp}"));
        fs::create_dir_all(root.join("pkg")).unwrap();
        fs::write(root.join("main.py"), "def main():\n    return 1\n").unwrap();
        fs::write(root.join("pkg/mod.py"), "def helper():\n    return 1\n").unwrap();

        let initial = extract_tree(&root).unwrap();
        let mut resolver = Resolver::new();
        resolver.index_extractions(&initial);
        let resolution = resolver.resolve_all(&initial).unwrap();
        let analysis = analyze(&initial, &resolution);
        let store = Store::open_in_memory().unwrap();
        save_scratch_generation(&store, &initial, &resolution, &analysis);

        fs::write(root.join("pkg/mod.py"), "def helper():\n    return 2\n").unwrap();

        let canonical_root = root.canonicalize().unwrap();
        let daemon = Daemon::new(store, root.clone());
        // The whole tree, the subdirectory, and one file inside it: every
        // combination a rescan-plus-events batch can hold.
        daemon
            .store
            .enqueue_pending_paths_under_root(
                &canonical_root,
                &[
                    canonical_root.to_string_lossy().into_owned(),
                    canonical_root.join("pkg").to_string_lossy().into_owned(),
                    canonical_root
                        .join("pkg/mod.py")
                        .to_string_lossy()
                        .into_owned(),
                ],
            )
            .unwrap();

        let drained = daemon
            .drain_pending_batch()
            .expect("overlapping queue entries must not make the batch unpersistable");
        assert_eq!(drained, 3, "every claimed entry must be acknowledged");
        assert!(
            daemon.store.get_pending_paths().unwrap().is_empty(),
            "a batch that cannot drain retries forever and quarantines"
        );

        // The generation is correct, not merely writable: the re-read file wins
        // and nothing was lost to the deduplication.
        let stored = daemon.store.latest_extractions().unwrap();
        let mut paths: Vec<&str> = stored
            .iter()
            .map(|extraction| extraction.file_path.as_str())
            .collect();
        paths.sort_unstable();
        assert_eq!(paths, ["main.py", "pkg/mod.py"]);

        fs::remove_dir_all(root).unwrap();
    }

    /// K-A5: idle retirement is the *routine* exit, and it skipped the release
    /// the code documents as mandatory.
    ///
    /// The distinction the existing retirement test cannot see is timing.
    /// `AbortTaskOnDrop::drop` only *schedules* the IPC future to be dropped;
    /// the socket file is removed by that drop. A test that waits a second for
    /// the file to disappear passes either way — the runtime gets around to it.
    /// A real daemon does not wait: it returns from `run_loop` and the process
    /// exits, leaving the endpoint on disk in exactly the state a `kill -9`
    /// leaves. `probe_endpoint_liveness` then answers `Some(true)` for the
    /// corpse and the next client's daemon refuses to start.
    ///
    /// So this awaits `run_loop` in the test's own task and asserts with no
    /// intervening `.await`: on a current-thread runtime nothing else can run
    /// in that gap, which is precisely the window the process exit falls into.
    #[cfg(unix)]
    #[tokio::test]
    async fn idle_retirement_releases_the_endpoint_before_run_loop_returns() {
        let root = short_unix_fixture_dir("idle-release");
        fs::write(root.join("main.py"), "def main(): pass\n").unwrap();

        let socket = root.join("idle-release.sock");
        let lock = crate::protocol::ipc_lock_path(&socket);
        let daemon = Daemon::new(Store::open_in_memory().unwrap(), root.clone())
            .with_ipc_path(socket.clone())
            .with_idle_poll(Duration::from_millis(20))
            .with_max_idle(Some(Duration::from_millis(100)));

        let outcome = tokio::time::timeout(Duration::from_secs(20), daemon.run_loop())
            .await
            .expect("the daemon must retire within its idle bound");
        // NO `.await` between the line above and the assertions below.
        assert!(outcome.is_ok(), "idle retirement reported: {outcome:?}");
        assert!(
            !socket.exists(),
            "idle retirement returned with its socket still at {} — \
             the endpoint must be released before `run_loop` resolves",
            socket.display()
        );
        assert!(
            !lock.exists(),
            "idle retirement returned with its lock still at {}",
            lock.display()
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pending_work_defers_idle_retirement() {
        let root = short_unix_fixture_dir("busyhold");
        fs::write(root.join("main.py"), "def main(): pass\n").unwrap();

        let socket = root.join("busy.sock");
        // max_idle (50ms) is far below the drain cost of the batch below; the
        // daemon must keep working until the queue empties rather than retire
        // mid-resync.
        let store = Store::open_in_memory().unwrap();
        let paths: Vec<String> = (0..3)
            .map(|i| format!("{}/m{i}.py", root.display()))
            .collect();
        for path in &paths {
            fs::write(path, format!("def f{}(): pass\n", path.len())).unwrap();
        }
        store.enqueue_pending_paths(&paths).unwrap();
        let daemon = Daemon::new(store, root.clone())
            .with_ipc_path(socket.clone())
            .with_idle_poll(Duration::from_millis(20))
            .with_max_idle(Some(Duration::from_millis(50)))
            .with_batch_limit(1);
        let handle = tokio::spawn(async move { daemon.run_loop().await });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        // Retiring cleanly after the queue drains is exactly what must happen:
        // max_idle is far below one drain, so only deferred-by-work retirement
        // lets this succeed.
        let retired = matches!(
            tokio::time::timeout_at(deadline, handle).await,
            Ok(Ok(Ok(())))
        );
        assert!(
            retired,
            "daemon neither drained its queue nor retired cleanly in time"
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// A `kill` must not leave the endpoint behind.
    ///
    /// The socket file was removed only by `UnixIpcServer`'s `Drop`, which a
    /// signal never reaches: the process dies where it stands, the socket file
    /// survives, and the next daemon's start depends on the liveness probe
    /// deciding the stale file is dead. The signal handlers route a SIGTERM or
    /// SIGINT into the same orderly shutdown this asserts — the loop returns,
    /// the IPC task is dropped, and the endpoint's socket *and* lock are gone
    /// when it does.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_shutdown_request_releases_the_socket_and_its_lock() {
        let root = std::env::temp_dir().join(format!(
            "devmap-daemon-shutdown-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let socket = std::path::PathBuf::from(format!(
            "/tmp/devmap-shutdown-{:016x}.sock",
            devmap_extract::fnv1a64(root.to_string_lossy().as_bytes())
        ));
        let lock = crate::protocol::ipc_lock_path(&socket);
        let _ = fs::remove_file(&socket);
        let _ = fs::remove_file(&lock);

        let daemon = Daemon::new(Store::open_in_memory().unwrap(), root.clone())
            .with_ipc_path(socket.clone())
            .with_idle_poll(Duration::from_millis(20));
        let running = daemon.clone();
        let mut task = tokio::spawn(async move { running.run_loop().await });

        serving_or_dead(&daemon, &mut task).await;
        assert!(
            socket.exists(),
            "the endpoint came up, so a missing socket means it is not at the \
             configured path"
        );
        assert!(lock.exists(), "daemon IPC lock was never taken");

        daemon.request_shutdown();
        let outcome = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("the run loop must return on a shutdown request")
            .expect("the run loop task must not panic");
        assert!(outcome.is_ok(), "shutdown reported an error: {outcome:?}");

        assert!(
            !socket.exists(),
            "an orderly shutdown left its socket at {}",
            socket.display()
        );
        assert!(
            !lock.exists(),
            "an orderly shutdown left its lock file at {}",
            lock.display()
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// A daemon whose repository was deleted must exit, not wait out its idle
    /// bound.
    ///
    /// Measured on this machine: 288 daemons alive at once, one per deleted
    /// pytest temporary directory, each holding a store that no longer existed
    /// and each waiting out a 30-minute idle bound. The idle bound is the wrong
    /// instrument for this — it is a bound on *quiet*, and a daemon whose tree
    /// is gone is not quiet, it is pointless.
    ///
    /// Idle retirement is disabled here, so nothing but the vanished root can
    /// end this loop.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_daemon_whose_repository_was_deleted_exits() {
        let root = std::env::temp_dir().join(format!(
            "devmap-daemon-vanished-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let socket = std::path::PathBuf::from(format!(
            "/tmp/devmap-vanished-{:016x}.sock",
            devmap_extract::fnv1a64(root.to_string_lossy().as_bytes())
        ));
        let lock = crate::protocol::ipc_lock_path(&socket);
        let _ = fs::remove_file(&socket);
        let _ = fs::remove_file(&lock);

        let daemon = Daemon::new(Store::open_in_memory().unwrap(), root.clone())
            .with_ipc_path(socket.clone())
            .with_idle_poll(Duration::from_millis(20))
            // `None` disables idle retirement, so nothing but the vanished
            // repository can end this loop.
            .with_max_idle(None);
        let watching = daemon.clone();
        let mut task = tokio::spawn(async move { daemon.run_loop().await });

        serving_or_dead(&watching, &mut task).await;
        assert!(
            socket.exists(),
            "the endpoint came up, so a missing socket means it is not at the \
             configured path"
        );

        // Still serving while the tree is there: this must be the deletion that
        // ends it, not merely elapsed time.
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            !task.is_finished(),
            "the daemon exited before anything vanished"
        );

        fs::remove_dir_all(&root).unwrap();

        let outcome = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("a daemon whose repository was deleted must exit")
            .expect("the run loop task must not panic");
        assert!(outcome.is_ok(), "exit reported an error: {outcome:?}");
        assert!(!socket.exists(), "a vanished daemon left its socket behind");
        assert!(!lock.exists(), "a vanished daemon left its lock behind");
    }

    /// F2 (attack round on `damaged-store-recovery`): a fresh store renamed onto
    /// the live path in one step. The path is never missing, so `path.exists()`
    /// stays true and the daemon keeps its connection to the inode that was
    /// replaced, drains into it, and never sees the store now at that path.
    /// The store half of `vanished_reason` must compare the file, not the name,
    /// and the text it returns is what the run loop logs when it exits.
    /// Nothing in this repository sets a store aside any more (the mover is
    /// parked), but an operator's `mv` and a restore do exactly this.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_daemon_whose_store_was_replaced_at_the_same_path_exits() {
        let root = std::env::temp_dir().join(format!(
            "devmap-daemon-replaced-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let db = root.join("devmap.sqlite");
        let socket = std::path::PathBuf::from(format!(
            "/tmp/devmap-replaced-{:016x}.sock",
            devmap_extract::fnv1a64(root.to_string_lossy().as_bytes())
        ));
        let lock = crate::protocol::ipc_lock_path(&socket);
        let _ = fs::remove_file(&socket);
        let _ = fs::remove_file(&lock);

        let daemon = Daemon::new(Store::open(&db).unwrap(), root.clone())
            .with_store_path(db.clone())
            .with_ipc_path(socket.clone())
            .with_idle_poll(Duration::from_millis(20))
            .with_max_idle(None);
        let watching = daemon.clone();
        let mut task = tokio::spawn(async move { daemon.run_loop().await });

        serving_or_dead(&watching, &mut task).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            !task.is_finished(),
            "the daemon exited before anything changed"
        );

        // Staged beside the live file and renamed onto it. `rename` replaces
        // the directory entry in one step, so the path is never missing and
        // the old `path.exists()` check cannot be what ends the loop. Sidecars
        // are not the file the daemon opened; they move with the main file so
        // the fresh store still opens.
        let staged = root.join("devmap.sqlite.fresh");
        drop(Store::open(&staged).unwrap());
        for ext in devmap_store::seed::SQLITE_SIDECARS {
            let live = root.join(format!("devmap.sqlite{ext}"));
            if live.exists() {
                fs::rename(&live, root.join(format!("devmap.sqlite.corrupt-1{ext}"))).unwrap();
            }
        }
        fs::rename(&staged, &db).unwrap();
        for ext in devmap_store::seed::SQLITE_SIDECARS {
            let staged_side = root.join(format!("devmap.sqlite.fresh{ext}"));
            if staged_side.exists() {
                fs::rename(&staged_side, root.join(format!("devmap.sqlite{ext}"))).unwrap();
            }
        }
        let fresh = Store::open(&db).unwrap();
        // The path exists and is a different file. This is the string the run
        // loop logs at both exit sites (`{reason}; releasing the IPC endpoint`).
        let reason = watching.vanished_reason().unwrap_or_else(|| {
            panic!(
                "the path exists and names a different file; vanished_reason \
                 returned nothing"
            )
        });
        assert!(
            reason.contains("replaced by a different file")
                && reason.contains("dev:")
                && reason.contains("ino:"),
            "the text the run loop logs must name the old and new file: {reason}"
        );

        let outcome = tokio::time::timeout(Duration::from_secs(10), &mut task)
            .await
            .expect(
                "a daemon whose store file was replaced at the same path kept \
                 serving the renamed inode",
            );
        let joined = outcome.expect("the run loop task must not panic");
        let _ = fs::remove_file(&socket);
        let _ = fs::remove_file(&lock);
        drop(fresh);
        let _ = fs::remove_dir_all(&root);
        assert!(joined.is_ok(), "exit reported an error: {joined:?}");
    }

    /// A write to the open store changes its size and mtime. Those are not a
    /// different file: device and inode stay, and the daemon must keep serving.
    /// Replacing the directory entry is a different file, and the reason names
    /// both identities — the same text the run loop logs.
    #[cfg(unix)]
    #[test]
    fn a_write_to_the_open_store_file_does_not_count_as_a_replacement() {
        let root = std::env::temp_dir().join(format!(
            "devmap-daemon-samefile-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let db = root.join("devmap.sqlite");
        let daemon =
            Daemon::new(Store::open(&db).unwrap(), root.clone()).with_store_path(db.clone());
        assert!(
            daemon.vanished_reason().is_none(),
            "the file just opened is the file at the path: {:?}",
            daemon.vanished_reason()
        );

        let mut same = fs::OpenOptions::new().append(true).open(&db).unwrap();
        use std::io::Write;
        same.write_all(b"same inode").unwrap();
        same.sync_all().unwrap();
        drop(same);
        assert!(
            daemon.vanished_reason().is_none(),
            "a longer mtime and size are still the opened file: {:?}",
            daemon.vanished_reason()
        );

        let staged = root.join("devmap.sqlite.fresh");
        drop(Store::open(&staged).unwrap());
        fs::rename(&staged, &db).unwrap();
        let reason = daemon.vanished_reason().unwrap_or_else(|| {
            panic!("a renamed-onto path is a different file; vanished_reason returned nothing")
        });
        assert!(
            reason.contains("replaced by a different file")
                && reason.contains("dev:")
                && reason.contains("ino:"),
            "the logged reason must name both identities: {reason}"
        );
        assert!(
            db.exists(),
            "the replacement is in place; absence must not be the reason"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// The store file is the other half: the root can survive a `rm` of the
    /// database alone, and a daemon serving a store that is gone answers from a
    /// connection to a deleted inode.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_daemon_whose_store_was_deleted_exits() {
        let root = std::env::temp_dir().join(format!(
            "devmap-daemon-nostore-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let db = root.join("devmap.sqlite");
        let socket = std::path::PathBuf::from(format!(
            "/tmp/devmap-nostore-{:016x}.sock",
            devmap_extract::fnv1a64(root.to_string_lossy().as_bytes())
        ));
        let lock = crate::protocol::ipc_lock_path(&socket);
        let _ = fs::remove_file(&socket);
        let _ = fs::remove_file(&lock);

        let daemon = Daemon::new(Store::open(&db).unwrap(), root.clone())
            .with_store_path(db.clone())
            .with_ipc_path(socket.clone())
            .with_idle_poll(Duration::from_millis(20))
            // `None` disables idle retirement, so nothing but the vanished
            // repository can end this loop.
            .with_max_idle(None);
        let watching = daemon.clone();
        let mut task = tokio::spawn(async move { daemon.run_loop().await });

        serving_or_dead(&watching, &mut task).await;
        assert!(
            socket.exists(),
            "the endpoint came up, so a missing socket means it is not at the \
             configured path"
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            !task.is_finished(),
            "the daemon exited before anything vanished"
        );

        fs::remove_file(&db).unwrap();

        let outcome = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("a daemon whose store was deleted must exit")
            .expect("the run loop task must not panic");
        assert!(outcome.is_ok(), "exit reported an error: {outcome:?}");
        assert!(
            !socket.exists(),
            "a storeless daemon left its socket behind"
        );
        assert!(!lock.exists(), "a storeless daemon left its lock behind");
        let _ = fs::remove_dir_all(&root);
    }

    /// The endpoint identity is a cross-implementation contract (the Python
    /// client derives it), so its output is pinned as literals rather than
    /// restated through the hash it is built from. The two roots do not exist,
    /// so `ipc_identity_for` falls back to the path as written and the input
    /// bytes are exactly the ones below. The values are plain FNV-1a 64 over
    /// those bytes, computed by an independent implementation; they must not
    /// move when the source-identity hash changes.
    #[cfg(unix)]
    #[test]
    fn the_ipc_identity_is_pinned_to_plain_fnv1a64() {
        use std::path::Path;
        assert_eq!(
            ipc_identity_for(Path::new("/nonexistent-w16/devmap/golden")),
            0x0824_c575_5ad9_30d8
        );
        assert_eq!(
            ipc_identity_for(Path::new("/nonexistent-w16/other-root")),
            0x4bf7_e9ab_f6a2_1b82
        );
        assert_eq!(
            ipc_identity_for(Path::new("")),
            0xcbf2_9ce4_8422_2325,
            "the empty path is the FNV offset basis"
        );
    }

    /// The IPC path must be a function of the *canonical* root.
    ///
    /// It hashed the root string as given, so `devmap serve .`, `devmap serve
    /// /tmp/repo` and `devmap serve` through a symlinked path each derived a
    /// different socket for one repository — and each spawned its own daemon
    /// against the same store. The Python client mirrors this formula without
    /// spawning anything, so it has to be stated in terms of something both
    /// sides can compute: FNV-1a 64 over the UTF-8 bytes of the canonical root.
    #[cfg(unix)]
    #[test]
    fn the_ipc_path_is_a_function_of_the_canonical_root() {
        let base = std::env::temp_dir().join(format!(
            "devmap-ipc-canon-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let real = base.join("real");
        fs::create_dir_all(&real).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let direct = default_ipc_path_for(&real);
        assert_eq!(
            direct,
            default_ipc_path_for(&link),
            "a symlinked root derived a different endpoint than the directory it \
             points at, so one repository would be served by two daemons"
        );
        assert_eq!(
            direct,
            default_ipc_path_for(&real.join(".")),
            "a trailing `.` derived a different endpoint"
        );

        // The formula itself, so the Python client can mirror it: FNV-1a 64
        // over the UTF-8 bytes of the canonical root, in a 0700 directory under
        // the system temp dir.
        let canonical = real.canonicalize().unwrap();
        let expected = std::env::temp_dir()
            .join(format!(
                "devmap-{:016x}",
                devmap_extract::fnv1a64(canonical.to_string_lossy().as_bytes())
            ))
            .join("ipc.sock");
        assert_eq!(direct, expected);

        fs::remove_dir_all(&base).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelling_daemon_cleans_up_ipc_child_and_socket() {
        let root = std::env::temp_dir().join(format!(
            "devmap-daemon-cancel-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let socket = std::path::PathBuf::from(format!(
            "/tmp/devmap-cancel-{:016x}.sock",
            devmap_extract::fnv1a64(root.to_string_lossy().as_bytes())
        ));
        let _ = fs::remove_file(&socket);
        let daemon = Daemon::new(Store::open_in_memory().unwrap(), root.clone())
            .with_ipc_path(socket.clone());
        let watching = daemon.clone();
        let mut task = tokio::spawn(async move { daemon.run_loop().await });

        serving_or_dead(&watching, &mut task).await;
        assert!(
            socket.exists(),
            "the endpoint came up, so a missing socket means it is not at the \
             configured path"
        );
        task.abort();
        let _ = task.await;
        for _ in 0..100 {
            if !socket.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!socket.exists(), "cancelled daemon leaked its IPC child");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn watcher_edit_reaches_durable_generation_and_ipc_query() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let root = std::env::temp_dir().join(format!(
            "devmap-daemon-e2e-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join(".devcouncil/codeintel")).unwrap();
        let source = root.join("main.py");
        fs::write(&source, "def old_symbol():\n    return 1\n").unwrap();
        let initial = extract_tree(&root).unwrap();
        let mut resolver = Resolver::new();
        resolver.index_extractions(&initial);
        let resolution = resolver.resolve_all(&initial).unwrap();
        let analysis = analyze(&initial, &resolution);
        let database = root.join(".devcouncil/codeintel/index.sqlite");
        let store = Store::open(&database).unwrap();
        save_scratch_generation(&store, &initial, &resolution, &analysis);
        let socket = root.join("devmap.sock");
        let daemon = Daemon::new(store, root.clone())
            .with_idle_poll(Duration::from_millis(50))
            .with_ipc_path(socket.clone());
        let watching = daemon.clone();
        let mut task = tokio::spawn(async move { daemon.run_loop().await });
        serving_or_dead(&watching, &mut task).await;
        assert!(
            socket.exists(),
            "the endpoint came up, so a missing socket means it is not at the \
             configured path"
        );

        // Rewrite each round, then stay quiet longer than the watcher's
        // debounce before rewriting again.
        //
        // A single write up front can land before the platform watch is
        // registered and be missed outright, which no amount of waiting
        // recovers. But the watcher only flushes after `DEBOUNCE_SETTLE` of
        // silence, so retrying faster than that resets the timer and starves
        // the very callback it is trying to trigger — the failure mode that
        // made `watcher_never_reports_its_own_database_files` flaky under load.
        const DEBOUNCE_SETTLE: Duration = Duration::from_secs(2);
        let quiet_window = DEBOUNCE_SETTLE * 3;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        let mut found = false;
        let mut round = 0u32;
        let mut next_write = tokio::time::Instant::now();
        while tokio::time::Instant::now() < deadline {
            if tokio::time::Instant::now() >= next_write {
                round += 1;
                fs::write(
                    &source,
                    format!("# probe {round}\ndef new_symbol():\n    return 2\n"),
                )
                .unwrap();
                next_write = tokio::time::Instant::now() + quiet_window;
            }
            let mut stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
            stream
                .write_all(
                    b"{\"version\":1,\"cmd\":\"search\",\"query\":\"new_symbol\",\"budget\":2000}\n",
                )
                .await
                .unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).await.unwrap();
            let payload: serde_json::Value = serde_json::from_str(response.trim()).unwrap();
            if payload["ok"] == true && payload["result"]["total"].as_u64().unwrap_or(0) > 0 {
                found = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            found,
            "watcher edit never became query-visible before deadline"
        );

        task.abort();
        let _ = task.await;
        for _ in 0..100 {
            if !socket.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!socket.exists(), "daemon cancellation leaked socket");
        let reopened = Store::open(&database).unwrap();
        let persisted = reopened.latest_extractions().unwrap();
        assert!(persisted.iter().any(|extraction| {
            extraction.file_path == "main.py"
                && extraction
                    .symbols
                    .iter()
                    .any(|symbol| symbol.name == "new_symbol")
        }));
        fs::remove_dir_all(root).unwrap();
    }

    /// A daemon must not queue its own endpoint as repository work.
    ///
    /// `watcher_never_reports_its_own_database_files` states the rule for the
    /// store. The IPC endpoint was not covered, because in the default layout it
    /// lives under `std::env::temp_dir()` and never falls inside a watched tree
    /// — `--socket` is what puts it there.
    ///
    /// It was invisible until the watcher began flushing its buffer on the way
    /// out: `UnixIpcServer::drop` unlinks the socket during shutdown, so the
    /// removal event always landed inside the debounce window and was always
    /// dropped with it. Flushed instead, it reached the queue —
    /// `admitted_watch_path` admits *any* vanished path, correctly, since a
    /// deleted directory has to reach deletion reconciliation and a path that is
    /// gone cannot be stat'd to find out what it was. So the first run of the
    /// full suite after the flush landed showed
    /// `fifty_spawn_retire_cycles_and_a_kill_mid_drain_leave_the_store_usable`
    /// failing with `left: 2, right: 1`, the second row being `d.sock`.
    ///
    /// A row naming a socket is one no drain can act on and one more reason for
    /// `status` to answer "not fresh", so it is filtered at the one place that
    /// knows which endpoint is this process's own.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_daemon_does_not_queue_its_own_endpoint_as_repository_work() {
        let dir = short_unix_fixture_dir("own-endpoint");
        let root = dir.join("tree");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("a.py"), "def a():\n    return 1\n").unwrap();

        // The endpoint inside the watched tree, which is the layout that makes
        // this reachable at all.
        let socket = root.join("d.sock");
        let db = dir.join("index.sqlite");

        for cycle in 0..3 {
            let store = Store::open(&db).expect("store");
            let daemon = Daemon::new(store, root.clone())
                .with_ipc_path(socket.clone())
                .with_store_path(db.clone())
                .with_idle_poll(Duration::from_millis(10))
                .with_max_idle(Some(Duration::from_millis(20)));
            tokio::time::timeout(Duration::from_secs(60), daemon.run_loop())
                .await
                .unwrap_or_else(|_| panic!("cycle {cycle} never retired"))
                .unwrap_or_else(|err| panic!("cycle {cycle}: {err}"));

            let store = Store::open(&db).expect("store");
            let pending = store.get_pending_paths().unwrap();
            assert!(
                !pending.iter().any(|path| path.contains("d.sock")),
                "cycle {cycle} queued this daemon's own endpoint as repository \
                 work: {pending:?}"
            );
        }

        // The positive control: the filter is by identity, not by suffix. A
        // *source* file the daemon did not create is still queued.
        fs::write(root.join("late.py"), "def late():\n    return 1\n").unwrap();
        let store = Store::open(&db).expect("store");
        store
            .enqueue_pending_paths(&["late.py".to_string()])
            .expect("enqueue");
        assert_eq!(
            store.get_pending_paths().unwrap(),
            vec!["late.py".to_string()],
            "the endpoint filter must remove the endpoint and nothing else"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// The filter names both artifacts, and names them in the form the watcher
    /// emits.
    ///
    /// The lock is easy to forget: it is created beside the socket and unlinked
    /// with it, so it is the same event class. And the parent is canonicalized
    /// rather than the whole path, because at the moment this matters the socket
    /// has just been unlinked and canonicalizing it fails — a `Vec` that came
    /// back empty there would filter nothing while looking like it worked.
    #[cfg(unix)]
    #[test]
    fn the_endpoint_filter_covers_the_socket_and_its_lock_after_they_are_gone() {
        let dir = short_unix_fixture_dir("endpoint-artifacts");
        let socket = dir.join("d.sock");
        let lock = crate::protocol::ipc_lock_path(&socket);

        // Deliberately with neither on disk: that is the state at shutdown.
        assert!(!socket.exists() && !lock.exists());
        let artifacts = endpoint_artifacts(&socket);
        let canonical_dir = dir.canonicalize().unwrap();
        assert!(
            artifacts.contains(&canonical_dir.join("d.sock")),
            "the socket must be filtered even though it no longer exists: {artifacts:?}"
        );
        assert!(
            artifacts.iter().any(|path| path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().contains("lock"))),
            "and so must its endpoint lock, which is unlinked in the same breath: \
             {artifacts:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn the_own_artifact_filter_covers_store_stamp_and_atomic_temps() {
        let dir = short_unix_fixture_dir("own-artifacts");
        let canonical_dir = dir.canonicalize().unwrap();
        let socket = dir.join("d.sock");
        let db = dir.join("devmap.sqlite");
        let own = DaemonOwnArtifacts::new(&socket, Some(&db));

        assert!(own.matches(&canonical_dir.join("d.sock")));
        assert!(own.matches(&canonical_dir.join("devmap.sqlite.artifacts.json")));
        assert!(own.matches(&canonical_dir.join("devmap.sqlite.artifacts.json.1234.1.tmp")));
        assert!(own.matches(&canonical_dir.join("devmap.sqlite.csr")));
        assert!(own.matches(&canonical_dir.join(".devmap.sqlite.csr.tmp-1234-0")));
        assert!(own.matches(&canonical_dir.join("devmap.sqlite.fts-watermark")));
        assert!(own.matches(&canonical_dir.join("devmap.sqlite.fts-watermark.tmp.1234")));
        assert!(!own.matches(&canonical_dir.join("devmap.sqlite.fts-watermark.tmp.1234.py")));
        assert!(!own.matches(&canonical_dir.join("devmap.sqlite.fts-watermark.tmp.")));
        assert!(!own.matches(&canonical_dir.join("devmap.sqlite.csr.py")));
        assert!(!own.matches(&canonical_dir.join("devmap.sqlite.csr_sources/lib.rs")));
        assert!(!own.matches(&canonical_dir.join("lib.rs")));
        assert!(!own.matches(&canonical_dir.join("package.json")));

        let _ = fs::remove_dir_all(&dir);
    }

    /// The repair fires only when there is something to repair, and not oftener.
    ///
    /// Both halves have a way to be wrong that the other hides. Without the
    /// first, every healthy daemon walks its whole tree every 30 seconds
    /// forever; without the second, a daemon whose store is still refusing
    /// writes walks it every `idle_poll` — sub-second — which turns a repair
    /// into the hot loop the drain's own backoff exists to avoid.
    #[test]
    fn the_repair_sweep_fires_only_while_degraded_and_not_oftener_than_its_interval() {
        let now = std::time::Instant::now();
        let long_ago = now.checked_sub(RESWEEP_INTERVAL).unwrap();
        let healthy = crate::protocol::UnappliedEdits::default();
        assert!(
            !should_resweep(&healthy, long_ago, now),
            "a daemon with nothing dropped has nothing to repair, however long it \
             has been since the last attempt"
        );

        let degraded = crate::protocol::UnappliedEdits::default();
        degraded.record(3, "database or disk is full");
        assert!(
            should_resweep(&degraded, long_ago, now),
            "a daemon that dropped edits must try to repair itself rather than \
             stay stale until an operator restarts it"
        );
        assert!(
            !should_resweep(&degraded, now, now),
            "and must not try again immediately: a store still refusing writes \
             would make this a tree walk per tick"
        );
        let nearly =
            now.checked_sub(RESWEEP_INTERVAL).unwrap() + std::time::Duration::from_millis(1);
        assert!(
            !should_resweep(&degraded, nearly, now),
            "the interval is a floor, and one millisecond short of it is short of it"
        );

        // And once a sweep has succeeded there is nothing left to fire for.
        degraded.cleared_by_sweep(degraded.sweep_watermark());
        assert!(!should_resweep(&degraded, long_ago, now));
    }

    /// A store with one indexed file and one real generation.
    ///
    /// Built through the drain rather than by hand, so the `StoreStatus` the
    /// assertions read is the one a live daemon would actually be answering
    /// from — an `is_fresh` claim about a status assembled by the test is a
    /// claim about the test.
    fn drained_store(tag: &str) -> (std::path::PathBuf, Daemon) {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("devmap-{tag}-{stamp}"));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("main.py"), "def main():\n    return 1\n").unwrap();

        let store = Store::open_in_memory().unwrap();
        store
            .enqueue_pending_paths(&[root.join("main.py").display().to_string()])
            .unwrap();
        let daemon = Daemon::new(store, root.clone());
        assert_eq!(daemon.drain_pending_batch().unwrap(), 1);
        (root, daemon)
    }

    /// The removal of an ignored file is queued (its verdict, from nothing
    /// being there, fails open so the drain can drop any rows), and the file is
    /// recreated before the drain runs. The watcher dropped the recreation as
    /// ignored; the drain must not then read the queued path, find a file and
    /// index it. One ignore check at the point a queued file is read.
    #[test]
    fn a_queued_path_the_rules_ignore_is_reconciled_as_removed_not_extracted() {
        let (root, daemon) = drained_store("drain-ignored");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".gitignore"), "secret.py\n").unwrap();
        fs::write(root.join("secret.py"), "def leaked():\n    return 1\n").unwrap();
        daemon
            .store
            .enqueue_pending_paths(&[root.join("secret.py").display().to_string()])
            .unwrap();
        daemon.drain_pending_batch().unwrap();
        let indexed: Vec<String> = daemon
            .store
            .latest_extractions()
            .unwrap()
            .into_iter()
            .map(|extraction| extraction.file_path)
            .collect();
        assert!(
            !indexed.iter().any(|path| path == "secret.py"),
            "the drain indexed a file the ignore rules exclude: {indexed:?}"
        );
        assert!(
            indexed.iter().any(|path| path == "main.py"),
            "positive control: the ordinary file stays indexed: {indexed:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// An ignored directory removed and recreated takes the file's path: its
    /// removal is queued, its recreation dropped as ignored, and the drain
    /// then finds a directory at the queued path and expands it.
    #[test]
    fn a_queued_directory_the_rules_ignore_is_not_expanded_into_the_index() {
        let (root, daemon) = drained_store("drain-ignored-dir");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".gitignore"), "build/\n").unwrap();
        fs::create_dir_all(root.join("build")).unwrap();
        fs::write(
            root.join("build/out.py"),
            "def generated():\n    return 1\n",
        )
        .unwrap();
        daemon
            .store
            .enqueue_pending_paths(&[root.join("build").display().to_string()])
            .unwrap();
        daemon.drain_pending_batch().unwrap();
        let indexed: Vec<String> = daemon
            .store
            .latest_extractions()
            .unwrap()
            .into_iter()
            .map(|extraction| extraction.file_path)
            .collect();
        assert!(
            !indexed.iter().any(|path| path.starts_with("build/")),
            "the drain indexed files under an ignored directory: {indexed:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// A row already in the graph for a file the rules now exclude is removed
    /// when the path is drained, as a full build of the tree would leave it.
    #[test]
    fn a_drained_path_the_rules_now_ignore_loses_its_row() {
        let (root, daemon) = drained_store("drain-ignored-row");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join("secret.py"), "def leaked():\n    return 1\n").unwrap();
        let queue = || {
            daemon
                .store
                .enqueue_pending_paths(&[root.join("secret.py").display().to_string()])
                .unwrap();
            daemon.drain_pending_batch().unwrap();
            daemon
                .store
                .latest_extractions()
                .unwrap()
                .into_iter()
                .map(|extraction| extraction.file_path)
                .collect::<Vec<String>>()
        };
        assert!(
            queue().iter().any(|path| path == "secret.py"),
            "precondition: with no rule naming it, the file is indexed"
        );
        fs::write(root.join(".gitignore"), "secret.py\n").unwrap();
        let indexed = queue();
        assert!(
            !indexed.iter().any(|path| path == "secret.py"),
            "the row of a file the rules now exclude survived its drain: {indexed:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// A queued file under a directory that cannot be listed: whether the rules
    /// exclude it cannot be told, and that is a failure the queue retries and
    /// then quarantines — neither an extraction nor a removal.
    #[cfg(unix)]
    #[test]
    fn a_queued_file_whose_ignore_check_cannot_run_fails_rather_than_being_read() {
        use std::os::unix::fs::PermissionsExt;
        let (root, daemon) = drained_store("drain-unlistable");
        fs::create_dir_all(root.join(".git")).unwrap();
        let locked = root.join("locked");
        fs::create_dir_all(&locked).unwrap();
        fs::write(locked.join("a.py"), "def a():\n    return 1\n").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o300)).unwrap();
        if fs::read_dir(&locked).is_ok() {
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
            eprintln!("skipped: permissions do not bind for this user");
            return;
        }
        let canonical_root = root.canonicalize().unwrap();
        let previous = daemon.store.latest_extractions().unwrap();
        let outcome = daemon.collect_pending_path(&canonical_root, &previous, "locked/a.py");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        let error = outcome.expect_err("an ignore check that could not run must fail the path");
        assert!(
            format!("{error:#}").contains("ignore rules"),
            "the failure must say which check could not run: {error:#}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// The drain's undecided branch, deterministically: a queued file whose
    /// ignore check stays unsettled even tolerating sibling churn is neither
    /// read nor reconciled. Its rows stay as they were and its claim is
    /// acknowledged.
    #[test]
    fn a_queued_file_with_no_ignore_verdict_keeps_its_rows_and_is_not_read() {
        let (root, daemon) = drained_store("drain-undecided");
        let daemon = daemon.with_ignore_verdicts(|_, paths, _| {
            Ok(paths
                .iter()
                .map(|_| Ok(devmap_extract::IgnoreVerdict::Unsettled))
                .collect())
        });
        let main_rows = |daemon: &Daemon| {
            daemon
                .store
                .latest_extractions()
                .unwrap()
                .into_iter()
                .find(|extraction| extraction.file_path == "main.py")
                .map(|extraction| format!("{extraction:?}"))
        };
        let before = main_rows(&daemon);
        assert!(before.is_some(), "precondition: main.py is indexed");
        fs::write(
            root.join("main.py"),
            "def main():\n    return 1\n\ndef added():\n    return 2\n",
        )
        .unwrap();
        daemon
            .store
            .enqueue_pending_paths(&[root.join("main.py").display().to_string()])
            .unwrap();
        daemon.drain_pending_batch().unwrap();
        assert_eq!(
            main_rows(&daemon),
            before,
            "a file with no ignore verdict was read or reconciled"
        );
        assert!(
            matches!(daemon.store.queued_path_count(), Ok(0)),
            "the undecided path's claim must be acknowledged, not retried"
        );
        let _ = fs::remove_dir_all(&root);
    }

    std::thread_local! {
        /// The store whose writer lock [`lock_is_free`] probes.
        static PROBED_STORE: std::cell::RefCell<Option<std::path::PathBuf>> =
            const { std::cell::RefCell::new(None) };
        /// Whether the writer lock was free each time the drain asked for verdicts.
        static LOCK_FREE_WHEN_ASKED: std::cell::RefCell<Vec<bool>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    /// A verdict source that records whether the store's writer lock could be
    /// taken by another thread at the moment it was asked, then answers as the
    /// kernel does.
    fn lock_is_free(
        root: &std::path::Path,
        paths: &[std::path::PathBuf],
        churn: devmap_extract::SiblingChurn,
    ) -> anyhow::Result<Vec<anyhow::Result<devmap_extract::IgnoreVerdict>>> {
        let db = PROBED_STORE.with(|store| store.borrow().clone()).unwrap();
        let free = std::thread::spawn(move || {
            Store::lock_writer_at(&db, std::time::Duration::ZERO).is_ok()
        })
        .join()
        .unwrap();
        LOCK_FREE_WHEN_ASKED.with(|asked| asked.borrow_mut().push(free));
        devmap_extract::ignore_verdicts_with(root, paths, churn)
    }

    /// The batch's ignore verdicts are worked out before the drain takes the
    /// store's writer lock, so the lock is held for the store's work alone.
    #[test]
    fn the_drain_asks_for_ignore_verdicts_before_it_takes_the_writer_lock() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("devmap-verdicts-unlocked-{stamp}"));
        let root = base.join("repo");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join("a.py"), "def a():\n    return 1\n").unwrap();
        fs::write(root.join("b.py"), "def b():\n    return 1\n").unwrap();
        let db = base.join("devmap.sqlite");
        let store = Store::open(&db).unwrap();
        store
            .enqueue_pending_paths(&[
                root.join("a.py").display().to_string(),
                root.join("b.py").display().to_string(),
            ])
            .unwrap();
        PROBED_STORE.with(|probed| *probed.borrow_mut() = Some(db.clone()));
        LOCK_FREE_WHEN_ASKED.with(|asked| asked.borrow_mut().clear());
        let daemon = Daemon::new(store, root.clone()).with_ignore_verdicts(lock_is_free);
        assert_eq!(daemon.drain_pending_batch().unwrap(), 2);
        let asked = LOCK_FREE_WHEN_ASKED.with(|asked| asked.borrow().clone());
        assert_eq!(
            asked,
            vec![true],
            "the batch must be asked once, with the writer lock not yet held"
        );
        let _ = fs::remove_dir_all(&base);
    }

    /// A batch of queued files that are all gone costs no ignore walk at all:
    /// not before the writer lock, where an absent path is left out of the
    /// batch, and not under it, where the drain never asks about a path it
    /// found nothing at. A mass delete (a branch switch, an `rm -rf`) drains
    /// at the cost of its stats.
    #[test]
    fn a_batch_of_deleted_files_asks_for_no_verdict_under_the_writer_lock() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("devmap-verdicts-deleted-{stamp}"));
        let root = base.join("repo");
        fs::create_dir_all(root.join(".git")).unwrap();
        let names = ["a.py", "b.py", "pkg/c.py", "pkg/d.py"];
        for name in names {
            let file = root.join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, "def f():\n    return 1\n").unwrap();
        }
        let db = base.join("devmap.sqlite");
        let store = Store::open(&db).unwrap();
        store
            .enqueue_pending_paths(&[root.display().to_string()])
            .unwrap();
        PROBED_STORE.with(|probed| *probed.borrow_mut() = Some(db.clone()));
        let daemon = Daemon::new(store, root.clone()).with_ignore_verdicts(lock_is_free);
        while daemon.drain_pending_batch().unwrap() > 0 {}
        let indexed = |daemon: &Daemon| -> Vec<String> {
            let mut files: Vec<String> = daemon
                .store
                .latest_extractions()
                .unwrap()
                .into_iter()
                .map(|extraction| extraction.file_path)
                .collect();
            files.sort();
            files
        };
        assert_eq!(indexed(&daemon), ["a.py", "b.py", "pkg/c.py", "pkg/d.py"]);
        for name in names {
            fs::remove_file(root.join(name)).unwrap();
        }
        daemon
            .store
            .enqueue_pending_paths(
                &names
                    .iter()
                    .map(|name| root.join(name).display().to_string())
                    .collect::<Vec<_>>(),
            )
            .unwrap();
        LOCK_FREE_WHEN_ASKED.with(|asked| asked.borrow_mut().clear());
        while daemon.drain_pending_batch().unwrap() > 0 {}
        let asked = LOCK_FREE_WHEN_ASKED.with(|asked| asked.borrow().clone());
        assert_eq!(
            asked,
            Vec::<bool>::new(),
            "deleted paths must cost no ignore walk, before the writer lock or under it \
             (true: asked with the lock free; false: asked holding it)"
        );
        assert!(
            indexed(&daemon).is_empty(),
            "the deleted files' rows must be removed"
        );
        let _ = fs::remove_dir_all(&base);
    }

    std::thread_local! {
        /// A file [`answer_then_recreate`] writes once it has answered.
        static RECREATE_AFTER_ASKING: std::cell::RefCell<Option<std::path::PathBuf>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Answers as the kernel does, then recreates a file: what an editor or a
    /// build does while the drain waits for the writer lock.
    fn answer_then_recreate(
        root: &std::path::Path,
        paths: &[std::path::PathBuf],
        churn: devmap_extract::SiblingChurn,
    ) -> anyhow::Result<Vec<anyhow::Result<devmap_extract::IgnoreVerdict>>> {
        let answers = devmap_extract::ignore_verdicts_with(root, paths, churn);
        if let Some(file) = RECREATE_AFTER_ASKING.with(|file| file.borrow_mut().take()) {
            fs::write(file, "def leaked():\n    return 1\n").unwrap();
        }
        answers
    }

    /// An answer taken while nothing was at a queued path is about that
    /// instant. An ignored file recreated after the batch was asked, before the
    /// drain reads it, must not be indexed on the strength of it.
    #[test]
    fn an_absent_answer_taken_before_the_lock_is_not_used_for_a_file_recreated_since() {
        let (root, daemon) = drained_store("drain-absent-then-recreated");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".gitignore"), "secret.py\n").unwrap();
        let secret = root.join("secret.py");
        RECREATE_AFTER_ASKING.with(|file| *file.borrow_mut() = Some(secret.clone()));
        let daemon = daemon.with_ignore_verdicts(answer_then_recreate);
        // `main.py` is there to be asked about, so the batch is read before the
        // lock and the file reappears after it, as it would while the drain
        // waits for the lock.
        fs::write(root.join("main.py"), "def main():\n    return 2\n").unwrap();
        daemon
            .store
            .enqueue_pending_paths(&[
                root.join("main.py").display().to_string(),
                secret.display().to_string(),
            ])
            .unwrap();
        daemon.drain_pending_batch().unwrap();
        assert!(
            secret.exists(),
            "fixture precondition: the file was recreated"
        );
        let indexed: Vec<String> = daemon
            .store
            .latest_extractions()
            .unwrap()
            .into_iter()
            .map(|extraction| extraction.file_path)
            .collect();
        assert!(
            !indexed.iter().any(|path| path == "secret.py"),
            "an ignored file recreated after an absent answer was indexed: {indexed:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    std::thread_local! {
        /// Run once, just before [`answer_between_hooks`] answers.
        static BEFORE_ANSWERING: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
        /// Run once, just after [`answer_between_hooks`] answers: what another
        /// process does while the drain waits for the writer lock.
        static AFTER_ANSWERING: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Answers as the kernel does, between two one-shot hooks.
    fn answer_between_hooks(
        root: &std::path::Path,
        paths: &[std::path::PathBuf],
        churn: devmap_extract::SiblingChurn,
    ) -> anyhow::Result<Vec<anyhow::Result<devmap_extract::IgnoreVerdict>>> {
        if let Some(before) = BEFORE_ANSWERING.with(|hook| hook.borrow_mut().take()) {
            before();
        }
        let answers = devmap_extract::ignore_verdicts_with(root, paths, churn);
        if let Some(after) = AFTER_ANSWERING.with(|hook| hook.borrow_mut().take()) {
            after();
        }
        answers
    }

    fn indexed_paths(daemon: &Daemon) -> Vec<String> {
        let mut files: Vec<String> = daemon
            .store
            .latest_extractions()
            .unwrap()
            .into_iter()
            .map(|extraction| extraction.file_path)
            .collect();
        files.sort();
        files
    }

    /// The drain reads what a queued path resolves to: `out` links to the
    /// ignored `build/`, and none of `out`, `out/sub` and `out/sub/gen.py` may
    /// put `build/` in the graph. `out` itself is a linked directory, which
    /// the drain never expands. The walk does not follow links (the cold walk
    /// indexes nothing through one), so the verdict walk never reaches a path
    /// spelled through `out` and answers it as left out, as a full build does.
    #[cfg(unix)]
    #[test]
    fn a_path_reached_through_a_link_meets_the_rules_of_what_the_drain_reads() {
        let (root, daemon) = drained_store("drain-linked-component");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".gitignore"), "build/\n").unwrap();
        fs::create_dir_all(root.join("build/sub")).unwrap();
        fs::write(root.join("build/sub/gen.py"), "def gen():\n    return 1\n").unwrap();
        std::os::unix::fs::symlink("build", root.join("out")).unwrap();
        for queued in ["out", "out/sub", "out/sub/gen.py"] {
            daemon
                .store
                .enqueue_pending_paths(&[root.join(queued).display().to_string()])
                .unwrap();
            while daemon.drain_pending_batch().unwrap() > 0 {}
            let indexed = indexed_paths(&daemon);
            assert!(
                !indexed
                    .iter()
                    .any(|path| path.starts_with("build/") || path.starts_with("out/")),
                "queued {queued:?} put an ignored directory's file in the graph: {indexed:?}"
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// Pins parity with `devmap build` as it stands, not the rule that an
    /// ignored file is never indexed: a link to a file is transparent to the
    /// cold walk, which indexes `link.py` under its own name with the bytes it
    /// points at inside the ignored `build/`, and the drain does the same.
    /// Whether a link into an ignored directory should be indexed at all is an
    /// open owner decision; if it changes, both paths change together.
    #[cfg(unix)]
    #[test]
    fn a_link_to_an_ignored_file_is_indexed_as_devmap_build_indexes_it_today() {
        let (root, daemon) = drained_store("drain-link-to-ignored-file");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".gitignore"), "build/\n").unwrap();
        fs::create_dir_all(root.join("build/sub")).unwrap();
        fs::write(root.join("build/sub/gen.py"), "def gen():\n    return 1\n").unwrap();
        std::os::unix::fs::symlink("build/sub/gen.py", root.join("link.py")).unwrap();
        daemon
            .store
            .enqueue_pending_paths(&[root.join("link.py").display().to_string()])
            .unwrap();
        while daemon.drain_pending_batch().unwrap() > 0 {}
        assert_eq!(indexed_paths(&daemon), ["link.py", "main.py"]);
        let _ = fs::remove_dir_all(&root);
    }

    /// A path's answer is about what it resolved to when asked. `x/` is a
    /// real directory then, and `x/gen.py` is not ignored; before the lock
    /// `x` is swapped for a link to the ignored `build/`. The drain now reads
    /// `build/gen.py` under the name `x/gen.py`, which `devmap build` never
    /// indexes (it does not descend a link), so the answer must be asked again.
    #[cfg(unix)]
    #[test]
    fn an_ancestor_swapped_for_a_link_since_it_was_asked_is_asked_again() {
        let (root, daemon) = drained_store("drain-ancestor-swapped");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".gitignore"), "build/\n").unwrap();
        fs::create_dir_all(root.join("build")).unwrap();
        fs::write(root.join("build/gen.py"), "def hidden():\n    return 1\n").unwrap();
        fs::create_dir_all(root.join("x")).unwrap();
        fs::write(root.join("x/gen.py"), "def shown():\n    return 1\n").unwrap();
        let swapped = root.join("x");
        AFTER_ANSWERING.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                fs::remove_dir_all(&swapped).unwrap();
                std::os::unix::fs::symlink("build", &swapped).unwrap();
            }))
        });
        let daemon = daemon.with_ignore_verdicts(answer_between_hooks);
        daemon
            .store
            .enqueue_pending_paths(&[root.join("x/gen.py").display().to_string()])
            .unwrap();
        while daemon.drain_pending_batch().unwrap() > 0 {}
        assert!(
            root.join("x").is_symlink(),
            "fixture precondition: x is a link"
        );
        let indexed = indexed_paths(&daemon);
        assert!(
            !indexed.iter().any(|path| path.starts_with("x/")),
            "a file read through a link swapped in after its answer was indexed: {indexed:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// A rule edited after the batch's verdicts were worked out and before the
    /// drain took the writer lock is read under the lock: `secret.py`,
    /// answered "not ignored", is added to `.gitignore` in that window.
    #[test]
    fn a_rule_edited_between_the_verdicts_and_the_lock_is_read_under_the_lock() {
        let (root, daemon) = drained_store("drain-rule-edit-before-lock");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".gitignore"), "*.log\n").unwrap();
        let secret = root.join("secret.py");
        fs::write(&secret, "TOKEN = 1\n").unwrap();
        let rules = root.join(".gitignore");
        AFTER_ANSWERING.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                fs::write(&rules, "*.log\nsecret.py\n").unwrap();
            }))
        });
        let daemon = daemon.with_ignore_verdicts(answer_between_hooks);
        daemon
            .store
            .enqueue_pending_paths(&[secret.display().to_string()])
            .unwrap();
        while daemon.drain_pending_batch().unwrap() > 0 {}
        let indexed = indexed_paths(&daemon);
        assert!(
            !indexed.iter().any(|path| path == "secret.py"),
            "a file ignored by a rule written before the lock was indexed: {indexed:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// The other half of keeping no absent answer: the file is present when
    /// the batch is put together, gone while it is asked about (so the answer
    /// is an absent-path one, "not ignored"), and back before the drain reads
    /// it. That answer must not let an ignored file in.
    #[test]
    fn an_absent_answer_for_a_file_gone_only_while_it_was_asked_is_not_used() {
        let (root, daemon) = drained_store("drain-gone-while-asked");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".gitignore"), "secret.py\n").unwrap();
        let secret = root.join("secret.py");
        fs::write(&secret, "TOKEN = 1\n").unwrap();
        let (gone, back) = (secret.clone(), secret.clone());
        BEFORE_ANSWERING.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || fs::remove_file(&gone).unwrap()))
        });
        AFTER_ANSWERING.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                fs::write(&back, "TOKEN = 2\n").unwrap();
            }))
        });
        let daemon = daemon.with_ignore_verdicts(answer_between_hooks);
        daemon
            .store
            .enqueue_pending_paths(&[secret.display().to_string()])
            .unwrap();
        while daemon.drain_pending_batch().unwrap() > 0 {}
        assert!(secret.exists(), "fixture precondition: the file is back");
        let indexed = indexed_paths(&daemon);
        assert!(
            !indexed.iter().any(|path| path == "secret.py"),
            "an ignored file was indexed on an absent-path answer: {indexed:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// `build/` names directories only. `build` is a file when the batch is
    /// asked about ("not ignored") and a directory holding a source by the
    /// time the drain reaches it; the drain must not expand it on the file's
    /// answer.
    #[test]
    fn a_name_that_turned_into_a_directory_since_it_was_asked_is_asked_again() {
        let (root, daemon) = drained_store("drain-type-flip");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".gitignore"), "build/\n").unwrap();
        let build = root.join("build");
        fs::write(&build, "not a directory yet\n").unwrap();
        let flipped = build.clone();
        AFTER_ANSWERING.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                fs::remove_file(&flipped).unwrap();
                fs::create_dir(&flipped).unwrap();
                fs::write(flipped.join("out.py"), "def out():\n    return 1\n").unwrap();
            }))
        });
        let daemon = daemon.with_ignore_verdicts(answer_between_hooks);
        daemon
            .store
            .enqueue_pending_paths(&[build.display().to_string()])
            .unwrap();
        while daemon.drain_pending_batch().unwrap() > 0 {}
        assert!(build.is_dir(), "fixture precondition: build is a directory");
        let indexed = indexed_paths(&daemon);
        assert!(
            !indexed.iter().any(|path| path.starts_with("build")),
            "an ignored directory was expanded on its file's answer: {indexed:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// A repository boundary is part of the rules: `vendor/.git` puts
    /// `vendor/` outside the root's `.gitignore`. Removed after the batch was
    /// asked about and before the lock, it brings `vendor/secret.py` back under
    /// the root's rule, and the drain must read that, not the answer before it.
    #[test]
    fn a_repository_boundary_removed_before_the_lock_is_read_under_the_lock() {
        let (root, daemon) = drained_store("drain-boundary-removed-before-lock");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".gitignore"), "secret.py\n").unwrap();
        fs::create_dir_all(root.join("vendor/.git")).unwrap();
        let secret = root.join("vendor/secret.py");
        fs::write(&secret, "TOKEN = 1\n").unwrap();
        let boundary = root.join("vendor/.git");
        AFTER_ANSWERING.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || fs::remove_dir_all(&boundary).unwrap()))
        });
        let daemon = daemon.with_ignore_verdicts(answer_between_hooks);
        daemon
            .store
            .enqueue_pending_paths(&[secret.display().to_string()])
            .unwrap();
        while daemon.drain_pending_batch().unwrap() > 0 {}
        let indexed = indexed_paths(&daemon);
        assert!(
            !indexed.iter().any(|path| path == "vendor/secret.py"),
            "a file the root's rules ignore once the boundary is gone was indexed: {indexed:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    std::thread_local! {
        /// How many times [`unsettled_until_requeued`] has been asked.
        static TIMES_ASKED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// Unsettled for every path on the batch's two askings, running
    /// [`AFTER_ANSWERING`] after the second; the kernel's answer from then on.
    fn unsettled_until_requeued(
        root: &std::path::Path,
        paths: &[std::path::PathBuf],
        churn: devmap_extract::SiblingChurn,
    ) -> anyhow::Result<Vec<anyhow::Result<devmap_extract::IgnoreVerdict>>> {
        let call = TIMES_ASKED.with(|times| {
            times.set(times.get() + 1);
            times.get()
        });
        if call > 2 {
            return devmap_extract::ignore_verdicts_with(root, paths, churn);
        }
        let answers = paths
            .iter()
            .map(|_| Ok(devmap_extract::IgnoreVerdict::Unsettled))
            .collect();
        if call == 2 {
            if let Some(after) = AFTER_ANSWERING.with(|hook| hook.borrow_mut().take()) {
                after();
            }
        }
        Ok(answers)
    }

    /// An answer belongs to the queue entry it was worked out for. The file
    /// was moving when the batch was asked about (no answer), then settled and
    /// was queued again before the lock; the claim under the lock is that
    /// newer entry, and acknowledging it on the old non-answer, rows untouched,
    /// would lose the edit for good.
    #[test]
    fn an_edit_queued_after_an_undecided_answer_is_not_acknowledged_on_it() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("devmap-requeued-undecided-{stamp}"));
        let root = base.join("repo");
        fs::create_dir_all(root.join(".git")).unwrap();
        let main = root.join("main.py");
        fs::write(&main, "def old_name():\n    return 1\n").unwrap();
        let db = base.join("devmap.sqlite");
        let store = Store::open(&db).unwrap();
        store
            .enqueue_pending_paths(&[main.display().to_string()])
            .unwrap();
        TIMES_ASKED.with(|times| times.set(usize::MAX / 2));
        let daemon =
            Daemon::new(store, root.clone()).with_ignore_verdicts(unsettled_until_requeued);
        while daemon.drain_pending_batch().unwrap() > 0 {}
        let (edited, queue) = (main.clone(), db.clone());
        AFTER_ANSWERING.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                fs::write(&edited, "def fresh_name():\n    return 2\n").unwrap();
                Store::open(&queue)
                    .unwrap()
                    .enqueue_pending_paths(&[edited.display().to_string()])
                    .unwrap();
            }))
        });
        TIMES_ASKED.with(|times| times.set(0));
        daemon
            .store
            .enqueue_pending_paths(&[main.display().to_string()])
            .unwrap();
        while daemon.drain_pending_batch().unwrap() > 0 {}
        let symbols: Vec<String> = daemon
            .store
            .latest_extractions()
            .unwrap()
            .into_iter()
            .filter(|extraction| extraction.file_path == "main.py")
            .flat_map(|extraction| extraction.symbols)
            .map(|symbol| symbol.name)
            .collect();
        assert!(
            symbols.iter().any(|name| name == "fresh_name"),
            "the edit queued after the undecided answer was acknowledged and lost: {symbols:?}, \
             queued: {:?}",
            daemon.store.queued_path_count()
        );
        let _ = fs::remove_dir_all(&base);
    }

    /// The daemon resolves through tsconfig `paths`, and a config-only edit
    /// moves the edge on the next drain.
    ///
    /// The CLI build has its own test (`devmap-cli/tests/tsconfig_path_mapping.rs`);
    /// this is the other caller of `collect_project_manifests`. `legacy/` holds
    /// a namesake, so only the mapping — not the unique-global rung — can pick
    /// the target, and the second drain is handed the config path alone, so it
    /// runs the carry-forward branch rather than a whole-tree build.
    #[test]
    fn a_drain_resolves_through_tsconfig_and_follows_a_config_only_edit() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "devmap-daemon-tsconfig-{}-{stamp}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        for dir in ["core/src", "legacy/src", "app"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let config = |target: &str| {
            format!(r#"{{ "compilerOptions": {{ "paths": {{ "@core/*": ["{target}"] }} }} }}"#)
        };
        fs::write(root.join("tsconfig.json"), config("./core/src/*")).unwrap();
        fs::write(
            root.join("core/src/util.ts"),
            "export function coreHelper(): number { return 1; }\n",
        )
        .unwrap();
        fs::write(
            root.join("legacy/src/util.ts"),
            "export function coreHelper(): number { return 2; }\n",
        )
        .unwrap();
        fs::write(
            root.join("app/main.ts"),
            "import { coreHelper } from \"@core/util\";\n\
             export function run(): number { return coreHelper(); }\n",
        )
        .unwrap();

        let calls_from_run = |daemon: &Daemon| -> Vec<String> {
            let mut targets: Vec<String> = daemon
                .store
                .latest_edges_for_test()
                .unwrap()
                .into_iter()
                .filter(|edge| edge.starts_with("app/main.ts::run>") && edge.contains("coreHelper"))
                .map(|edge| {
                    edge.trim_start_matches("app/main.ts::run>")
                        .split(':')
                        .next()
                        .unwrap()
                        .to_string()
                })
                .collect();
            targets.sort();
            targets.dedup();
            targets
        };

        let store = Store::open_in_memory().unwrap();
        let paths: Vec<String> = [
            "tsconfig.json",
            "core/src/util.ts",
            "legacy/src/util.ts",
            "app/main.ts",
        ]
        .iter()
        .map(|path| root.join(path).display().to_string())
        .collect();
        store.enqueue_pending_paths(&paths).unwrap();
        let daemon = Daemon::new(store, root.clone());
        daemon.drain_pending_batch().unwrap();
        assert_eq!(calls_from_run(&daemon), vec!["core/src/util.ts"]);

        fs::write(root.join("tsconfig.json"), config("./legacy/src/*")).unwrap();
        daemon
            .store
            .enqueue_pending_paths(&[root.join("tsconfig.json").display().to_string()])
            .unwrap();
        daemon.drain_pending_batch().unwrap();
        assert_eq!(
            calls_from_run(&daemon),
            vec!["legacy/src/util.ts"],
            "a config-only edit must move the edge on the next drain"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// A watcher batch the store would not take must not leave `status` fresh.
    ///
    /// The pending queue lives in the store, so "this file changed" is normally
    /// recorded by writing a row, and `pending_count` is then what holds
    /// `is_fresh` at false until the drain catches up. When the store refuses
    /// that write there is nowhere to put the fact, and the whole of the
    /// daemon's handling was one `warn!`.
    ///
    /// Measured against the pre-fix release binary, with the store on a full
    /// 128 MB HFS volume (`hdiutil attach -nomount ram://262144`, filled to
    /// 192 KB free) and 60 source files rewritten under a live daemon:
    ///
    /// ```text
    /// daemon log:  WARN failed to enqueue pending paths: database or disk is full
    /// IPC status:  is_fresh=True pending=0 degraded_reason=None gen=1 nodes=180
    /// ```
    ///
    /// — before the failure, during it, and still after the space came back.
    /// Sixty edits absent from the index, and the one surface that could have
    /// said so said `fresh`. A `chmod 444` store — a CI cache, a read-only
    /// mount — is the same shape from a different cause, which is why the
    /// record is keyed on the enqueue *failing* and not on why it failed.
    ///
    /// The store's own answer is asserted here as an explicit control. It still
    /// says fresh, and it is not wrong to: from the store's side the queue
    /// really is empty. That is the pre-fix answer, and the fix is that the
    /// daemon stops repeating it.
    #[test]
    fn edits_the_store_would_not_take_are_not_reported_fresh() {
        use crate::protocol::{daemon_degraded_reason, daemon_index_is_fresh, index_is_fresh};

        let (root, daemon) = drained_store("unapplied");
        let status = daemon.store.status(":memory:").unwrap();
        let unapplied = crate::protocol::UnappliedEdits::default();
        assert!(
            daemon_index_is_fresh(&status, &unapplied),
            "fixture precondition: with nothing dropped the daemon agrees with the store"
        );

        let batch: Vec<String> = (0..60)
            .map(|n| root.join(format!("m{n}.py")).to_string_lossy().into_owned())
            .collect();
        note_watch_batch(&batch, &unapplied, |_| {
            // Verbatim what SQLite produced on the full volume.
            Err(anyhow::anyhow!(
                "database or disk is full: Error code 13: Insertion failed because database is full"
            ))
        });

        // The control: the store is answering a narrower question, correctly.
        assert!(
            index_is_fresh(&status),
            "control: the store's own answer is unchanged — its queue really is \
             empty, which is exactly why it cannot be the one to notice"
        );
        assert_eq!(
            status.pending_count, 0,
            "control: nothing is queued, because the queue write is what failed"
        );

        assert!(
            !daemon_index_is_fresh(&status, &unapplied),
            "60 changed paths could not be written down, so this daemon's index is \
             behind the tree and must not be reported fresh"
        );
        let reason = daemon_degraded_reason(&status, &unapplied)
            .expect("a daemon that is not fresh must say why");
        assert!(
            reason.contains("60"),
            "the reason must carry how much was lost, or an operator cannot judge \
             it: {reason}"
        );
        assert!(
            reason.contains("database or disk is full"),
            "and must carry the store's own words, which name the cause: {reason}"
        );

        // A second refusal is more lost coverage, not the same lost coverage.
        note_watch_batch(&batch[..5], &unapplied, |_| {
            Err(anyhow::anyhow!("attempt to write a readonly database"))
        });
        let reason = daemon_degraded_reason(&status, &unapplied).expect("still not fresh");
        assert!(
            reason.contains("65"),
            "refusals accumulate: 60 then 5 is 65 paths across 2 batches, not 5: {reason}"
        );
        assert!(
            reason.contains("readonly"),
            "and the reason shown is the most recent: {reason}"
        );

        // A batch that succeeds does NOT retire the claim: an enqueue that works
        // now has looked at none of the paths an earlier one dropped.
        note_watch_batch(&batch[..1], &unapplied, |_| {
            Ok(devmap_store::PendingEnqueueReport::default())
        });
        assert!(
            !daemon_index_is_fresh(&status, &unapplied),
            "a later successful enqueue says nothing about the paths already lost"
        );

        // Only a completed connect-time sweep — the one pass that re-reads every
        // source's content hash — can.
        unapplied.cleared_by_sweep(unapplied.sweep_watermark());
        assert!(
            daemon_index_is_fresh(&status, &unapplied),
            "a completed sweep has re-examined the whole tree, so the claim retires"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// The same fact, through the wire a client actually reads.
    ///
    /// `daemon_index_is_fresh` being right is not the claim that matters; the
    /// claim that matters is that the JSON on the socket carries it. `status`
    /// has been two separate literals over one `StoreStatus` before — the
    /// reason `coverage_gaps_json` exists — and a health check that answers
    /// differently depending on which surface you ask is the defect this whole
    /// change is about.
    #[test]
    fn the_ipc_status_frame_carries_the_unapplied_edits() {
        let (root, daemon) = drained_store("unapplied-wire");
        let unapplied = crate::protocol::UnappliedEdits::default();

        let ask = |unapplied: &crate::protocol::UnappliedEdits| {
            crate::protocol::dispatch(
                &daemon.store,
                crate::protocol::IpcRequest {
                    version: crate::protocol::PROTOCOL_VERSION,
                    command: crate::protocol::IpcCommand::Status {
                        summary: false,
                        no_freshness_walk: false,
                    },
                },
                &devmap_query::Cancel::new(),
                unapplied,
            )
            .expect("status must answer")
        };

        let clean = ask(&unapplied);
        assert_eq!(clean["is_fresh"], serde_json::json!(true));
        assert_eq!(clean["degraded_reason"], serde_json::Value::Null);

        note_watch_batch(&["m.py".to_string()], &unapplied, |_| {
            Err(anyhow::anyhow!("database or disk is full"))
        });

        let degraded = ask(&unapplied);
        assert_eq!(
            degraded["is_fresh"],
            serde_json::json!(false),
            "the frame must carry the daemon's answer, not the store's: {degraded}"
        );
        assert_eq!(
            degraded["pending_count"],
            serde_json::json!(0),
            "and `pending_count` stays 0 — which is precisely why it could not be \
             the thing that reported this"
        );
        let reason = degraded["degraded_reason"]
            .as_str()
            .expect("a frame that says stale must say why");
        assert!(reason.contains("could not be recorded"), "reason: {reason}");

        let _ = fs::remove_dir_all(&root);
    }

    /// A store holding one generation whose analysis carries `status`, with a
    /// parse-budget-refused file when `budget_refused`. Nothing is queued, so
    /// freshness is fine and any reason on the wire must come from the analysis.
    fn store_with_analysis(
        status: devmap_analyze::model::AnalysisStatus,
        budget_refused: bool,
    ) -> (std::path::PathBuf, Store) {
        // A generation with no repository root reports "source freshness
        // unverified", which would be the reason in every test below.
        // A counter beside the clock: parallel tests can read the same
        // nanosecond, and a shared root makes one test's file another's delta.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "devmap-analysis-status-{}-{stamp}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("fine.py"), "def fine():\n    return 1\n").unwrap();
        let ok = devmap_extract::extract_file("fine.py", "def fine():\n    return 1\n");
        let mut extractions = vec![ok];
        if budget_refused {
            fs::write(root.join("slow.py"), "def slow():\n    return 2\n").unwrap();
            let refused = devmap_extract::extract_file_with_budget(
                "slow.py",
                "def slow():\n    return 2\n",
                Duration::ZERO,
            );
            assert!(refused.is_budget_refusal(), "fixture must be a refusal");
            extractions.push(refused);
        }
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&extractions);
        let resolution = resolver.resolve_all(&extractions).unwrap();
        let mut analysis = devmap_analyze::analyze(&extractions, &resolution);
        analysis.status = status;
        let store = Store::open_in_memory().unwrap();
        store
            .save_generation_with_opts(
                &extractions,
                &resolution,
                &analysis,
                devmap_store::GenerationWriteOpts {
                    repo_root: Some(root.to_string_lossy().into_owned()),
                    ..Default::default()
                },
            )
            .unwrap();
        (root, store)
    }

    fn ask_status(store: &Store, unapplied: &crate::protocol::UnappliedEdits) -> serde_json::Value {
        crate::protocol::dispatch(
            store,
            crate::protocol::IpcRequest {
                version: crate::protocol::PROTOCOL_VERSION,
                command: crate::protocol::IpcCommand::Status {
                    summary: false,
                    no_freshness_walk: false,
                },
            },
            &devmap_query::Cancel::new(),
            unapplied,
        )
        .expect("status must answer")
    }

    /// A partial generation must not read `degraded_reason: null` over IPC (and
    /// therefore over MCP, which dispatches with no unapplied edits) while
    /// `devmap status` says the analysis is partial. The clause is the shared
    /// helper's, so the two surfaces cannot spell it differently.
    #[test]
    fn the_ipc_status_frame_carries_a_partial_analysis() {
        let (root, store) = store_with_analysis(
            devmap_analyze::model::AnalysisStatus::Partial {
                reason: "1 file(s) refused by discovery".to_string(),
            },
            false,
        );
        let unapplied = crate::protocol::UnappliedEdits::default();
        let frame = ask_status(&store, &unapplied);

        assert_eq!(frame["is_fresh"], serde_json::json!(true), "{frame}");
        assert_eq!(frame["pending_count"], serde_json::json!(0), "{frame}");
        let clause = crate::protocol::analysis_degraded_clause(&store)
            .unwrap()
            .expect("a partial analysis has a clause");
        assert_eq!(clause, "partial: 1 file(s) refused by discovery");
        assert_eq!(
            frame["degraded_reason"],
            serde_json::json!(clause),
            "freshness is fine and nothing is unapplied, so the analysis clause is the whole reason: {frame}"
        );
        let status = store.status("daemon").unwrap();
        assert_eq!(
            crate::protocol::store_degraded_reason(&store, &status, None).unwrap(),
            Some(clause),
            "the CLI's helper and the daemon agree"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_ipc_status_frame_carries_a_timeout_analysis() {
        let (root, store) = store_with_analysis(
            devmap_analyze::model::AnalysisStatus::Timeout {
                reason: "community detection hit its ceiling".to_string(),
            },
            false,
        );
        let frame = ask_status(&store, &crate::protocol::UnappliedEdits::default());
        assert_eq!(
            frame["degraded_reason"],
            serde_json::json!("timeout: community detection hit its ceiling"),
            "{frame}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_ipc_status_frame_carries_budget_refusals_after_the_analysis() {
        let (root, store) = store_with_analysis(
            devmap_analyze::model::AnalysisStatus::Partial {
                reason: "1 file(s) failed to parse".to_string(),
            },
            true,
        );
        let frame = ask_status(&store, &crate::protocol::UnappliedEdits::default());
        let reason = frame["degraded_reason"]
            .as_str()
            .expect("reason")
            .to_string();
        let partial = reason
            .find("partial: 1 file(s) failed to parse")
            .expect(&reason);
        let budget = reason
            .find("budget-degraded: 1 file(s) refused for the parse budget")
            .expect(&reason);
        assert!(
            partial < budget,
            "CLI order is analysis then budget: {reason}"
        );
        assert!(reason.contains("; budget-degraded"), "{reason}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unapplied_edits_and_a_partial_analysis_are_both_reported_in_order() {
        let (root, store) = store_with_analysis(
            devmap_analyze::model::AnalysisStatus::Partial {
                reason: "1 file(s) refused by discovery".to_string(),
            },
            false,
        );
        let unapplied = crate::protocol::UnappliedEdits::default();
        note_watch_batch(&["m.py".to_string()], &unapplied, |_| {
            Err(anyhow::anyhow!("database or disk is full"))
        });
        let frame = ask_status(&store, &unapplied);
        let reason = frame["degraded_reason"].as_str().expect("reason");
        let partial = reason
            .find("partial: 1 file(s) refused by discovery")
            .expect(reason);
        let dropped = reason.find("Also: ").expect(reason);
        assert!(
            partial < dropped,
            "store clauses first, then unapplied: {reason}"
        );
        assert!(reason.contains("could not be recorded"), "{reason}");
        let _ = fs::remove_dir_all(&root);
    }

    /// K-B3: a stability check that could not run must not answer "stable".
    ///
    /// The guard read `before.modified().ok() == after.modified().ok()`. On a
    /// filesystem where `modified()` errors, both sides become `None`, `None ==
    /// None` is true, and the guard silently degrades to a length comparison —
    /// so an in-place edit that keeps the file's length is admitted as a clean
    /// read and stored as though it were the file on disk. The timestamps are
    /// the only thing that distinguishes those two cases, so losing them must
    /// make the answer "I cannot tell", not "yes".
    #[test]
    fn a_read_with_no_usable_timestamp_is_not_called_stable() {
        assert!(
            !read_is_stable(10, 10, None, None, 10),
            "with no modification time on either side there is nothing left but the \
             length, and equal lengths are exactly what a same-size in-place edit \
             produces. Answering `true` here is a check that could not run reporting \
             what a check that ran and passed reports."
        );
        // One side alone is no better: a comparison needs both.
        let now = std::time::SystemTime::now();
        assert!(
            !read_is_stable(10, 10, Some(now), None, 10),
            "half a timestamp comparison is not a timestamp comparison"
        );
        assert!(!read_is_stable(10, 10, None, Some(now), 10));
    }

    /// The OFF direction: a genuinely stable read must still be admitted, or
    /// the daemon simply stops indexing.
    #[test]
    fn a_read_with_matching_metadata_is_still_stable() {
        let now = std::time::SystemTime::now();
        assert!(
            read_is_stable(10, 10, Some(now), Some(now), 10),
            "same length, same mtime, and the content length agrees: this is the \
             case the guard exists to admit"
        );
        // And the real signals still reject.
        assert!(
            !read_is_stable(10, 11, Some(now), Some(now), 10),
            "a length that moved under the reader is a torn read"
        );
        let later = now + std::time::Duration::from_secs(1);
        assert!(
            !read_is_stable(10, 10, Some(now), Some(later), 10),
            "an mtime that moved under the reader is a torn read"
        );
        assert!(
            !read_is_stable(10, 10, Some(now), Some(now), 9),
            "content shorter than the file it came from is a torn read"
        );
    }

    /// The pause is the bytes over the budget, capped, never negative.
    #[test]
    fn a_drain_pause_is_its_writes_over_the_budget_and_capped() {
        const MIB: u64 = 1024 * 1024;
        assert_eq!(drain_pause(0, DEFAULT_DRAIN_WRITE_BUDGET), Duration::ZERO);
        assert_eq!(drain_pause(8 * MIB, 4 * MIB), Duration::from_secs(2));
        assert_eq!(drain_pause(u64::MAX, 1), MAX_DRAIN_PAUSE);
        // A zero budget is a bound of one byte a second, not "unlimited".
        assert_eq!(drain_pause(1, 0), Duration::from_secs(1));
    }

    /// The drain loop reads its own write counter on every platform CI runs.
    ///
    /// Without a reading it waits as long as the last drain took. Windows had
    /// none: with 128 daemons on one runner a drain that waited a minute for
    /// the processor held the next edit for another minute, and the capacity
    /// run's third metadata wait passed its 90 s limit doing nothing.
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    #[test]
    fn the_drain_loop_can_read_what_this_process_wrote() {
        let (root, daemon) = daemon_with_one_indexed_source("own-meter");
        let before = daemon
            .written_bytes()
            .expect("without a counter the loop paces by elapsed time");
        const BYTES: usize = 1024 * 1024;
        fs::write(root.join("written.bin"), vec![0x5a; BYTES]).unwrap();
        let after = daemon.written_bytes().unwrap();
        assert!(
            after - before >= BYTES as u64,
            "{BYTES} bytes were written and the counter moved by {}",
            after - before
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// A drain that wrote waits out its write budget before the next one may
    /// start, however soon the next edit arrives.
    ///
    /// The loop used to drain whenever the queue was non-empty, so each edit
    /// an agent made bought a whole generation — a write that scales with the
    /// repository — as fast as edits arrived. That is how a `devmap` process
    /// came to write 549.76 GB in 71 minutes. Here every drain is metered at
    /// 16 MiB per generation against an 8 MiB/s budget, so the second may not start
    /// until two seconds after the first; unpaced it ran one poll later.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_drain_that_wrote_waits_out_its_write_budget_before_the_next() {
        const MIB: u64 = 1024 * 1024;
        let root = short_unix_fixture_dir("paced").canonicalize().unwrap();
        fs::write(root.join("a.py"), "def a():\n    return 1\n").unwrap();
        let socket = root.join("paced.sock");
        let mut daemon = Daemon::new(Store::open_in_memory().unwrap(), root.clone())
            .with_ipc_path(socket)
            .with_idle_poll(Duration::from_millis(20))
            .with_max_idle(None)
            .with_drain_write_budget(8 * MIB);
        // Every generation written is 16 MiB of writes, two seconds of budget;
        // a drain that wrote none wrote nothing. Read from the store rather
        // than counted per call, so a poll that found the queue empty is not
        // charged for a generation it did not write.
        let generations = Arc::clone(&daemon.store);
        daemon.write_meter = Some(Arc::new(move || {
            let written = generations.latest_generation_id().ok()?.unwrap_or(0);
            Some(u64::from(written) * 16 * MIB)
        }));
        let watching = daemon.clone();
        let mut task = tokio::spawn(async move { daemon.run_loop().await });
        serving_or_dead(&watching, &mut task).await;

        let store = Arc::clone(&watching.store);
        let first = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let generation = store.latest_generation_id().unwrap();
                if generation.is_some() && store.get_pending_paths().unwrap().is_empty() {
                    return generation;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the connect-time sweep must be drained into a first generation");

        fs::write(root.join("b.py"), "def b():\n    return 2\n").unwrap();
        let asked = std::time::Instant::now();
        store
            .enqueue_pending_paths(&[root.join("b.py").display().to_string()])
            .unwrap();
        let second = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let generation = store.latest_generation_id().unwrap();
                if generation > first && store.get_pending_paths().unwrap().is_empty() {
                    return asked.elapsed();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("a paced drain must still run once its budget allows");
        assert!(
            second >= Duration::from_millis(1500),
            "the second drain ran {second:?} after it was queued, inside the two seconds \
             the first drain's 16 MiB earned against an 8 MiB/s budget"
        );

        watching.request_shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(30), task).await;
        let _ = fs::remove_dir_all(&root);
    }

    /// The post-drain verification (`refresh_freshness_verdict`) is the only
    /// thing that lets an envelope say `fresh: true` without a `status` call,
    /// and it must never say it for a tree the drain did not finish with.
    ///
    /// Three situations, one daemon:
    /// 1. a clean drain, then the refresh: the next envelope verdict is `true`;
    /// 2. an edit the watcher queues *while the drain runs* (the HEAD reader the
    ///    drain calls is the only hook inside it): the queued row survives the
    ///    drain's acknowledgement, so the refresh records nothing and the
    ///    envelope is not `true`;
    /// 3. an edit made after the drain that no watcher event has named yet: the
    ///    refresh walks the tree and the verdict is `false`, not `true`.
    #[test]
    fn the_post_drain_verdict_is_true_only_for_a_tree_the_drain_finished_with() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("devmap-post-drain-{stamp}"));
        fs::create_dir_all(root.join("src")).unwrap();
        let root = root.canonicalize().unwrap();
        fs::write(root.join("src/a.py"), "def a():\n    return 1\n").unwrap();
        let a = "src/a.py".to_string();

        let daemon = Daemon::new(Store::open_in_memory().unwrap(), root.clone());
        daemon
            .store
            .enqueue_pending_paths_under_root(&root, std::slice::from_ref(&a))
            .unwrap();
        assert_eq!(daemon.drain_pending_batch().unwrap(), 1);
        assert_eq!(
            daemon.store.query_source_freshness().fresh,
            None,
            "precondition: a drain alone leaves the envelope unverified"
        );
        daemon.refresh_freshness_verdict().unwrap();
        let settled = daemon.store.query_source_freshness();
        assert_eq!(settled.fresh, Some(true), "{settled:?}");

        // (2) An edit lands mid-drain.
        fs::write(root.join("src/a.py"), "def a():\n    return 2\n").unwrap();
        daemon
            .store
            .enqueue_pending_paths_under_root(&root, std::slice::from_ref(&a))
            .unwrap();
        let sha = "c".repeat(40);
        let store = daemon.store.clone();
        let root_in_drain = root.clone();
        let racing = a.clone();
        let drained = daemon
            .drain_pending_batch_with_head(&move |_: &std::path::Path| {
                fs::write(root_in_drain.join("src/a.py"), "def a():\n    return 3\n").unwrap();
                store
                    .enqueue_pending_paths_under_root(&root_in_drain, std::slice::from_ref(&racing))
                    .unwrap();
                Ok(sha.clone())
            })
            .unwrap();
        assert_eq!(drained, 1);
        assert!(
            daemon.store.status("<memory>").unwrap().pending_count > 0,
            "precondition: the mid-drain edit must survive the drain's acknowledgement"
        );
        daemon.refresh_freshness_verdict().unwrap();
        let racing_verdict = daemon.store.query_source_freshness();
        assert_ne!(
            racing_verdict.fresh,
            Some(true),
            "an edit queued during the drain was reported fresh: {racing_verdict:?}"
        );

        // The queued edit drains; the tree is settled again and verifies.
        assert_eq!(daemon.drain_pending_batch().unwrap(), 1);
        daemon.refresh_freshness_verdict().unwrap();
        let after = daemon.store.query_source_freshness();
        assert_eq!(after.fresh, Some(true), "{after:?}");

        // (3) An edit after the drain that no event has named: the walk sees it.
        fs::write(root.join("src/a.py"), "def a():\n    return 4\n").unwrap();
        daemon.refresh_freshness_verdict().unwrap();
        let silent = daemon.store.query_source_freshness();
        assert_eq!(
            silent.fresh,
            Some(false),
            "an unqueued edit after the drain must read stale: {silent:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// The walk itself stops on the flag and records nothing: a walk cut short
    /// compared with the stored hashes would read as a mass deletion, so it is
    /// an error, never a `fresh: false` the envelope would then replay.
    #[test]
    fn a_cancelled_freshness_walk_is_an_error_and_records_no_verdict() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("devmap-walk-cancel-{stamp}"));
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        fs::write(root.join("a.py"), "def a():\n    return 1\n").unwrap();
        let daemon = Daemon::new(Store::open_in_memory().unwrap(), root.clone());
        daemon
            .store
            .enqueue_pending_paths_under_root(&root, &["a.py".to_string()])
            .unwrap();
        assert_eq!(daemon.drain_pending_batch().unwrap(), 1);

        daemon
            .walk_cancel
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let error = daemon
            .refresh_freshness_verdict()
            .expect_err("a cancelled walk must not return a status");
        assert!(
            error.to_string().contains("cancelled"),
            "the error must say the walk was cancelled: {error}"
        );
        assert_eq!(
            daemon.store.query_source_freshness().fresh,
            None,
            "a cancelled walk recorded a verdict"
        );

        daemon
            .walk_cancel
            .store(false, std::sync::atomic::Ordering::SeqCst);
        daemon.refresh_freshness_verdict().unwrap();
        assert_eq!(daemon.store.query_source_freshness().fresh, Some(true));
        let _ = fs::remove_dir_all(&root);
    }

    /// A running daemon over `root` with the freshness walk's settle window set
    /// to `settle` and every drain unpaced, plus its task and store.
    #[cfg(unix)]
    async fn freshness_fixture(
        tag: &str,
        settle: Duration,
        probe: Option<Arc<dyn Fn() + Send + Sync>>,
        paced: bool,
    ) -> (
        Daemon,
        tokio::task::JoinHandle<anyhow::Result<()>>,
        std::path::PathBuf,
    ) {
        let root = short_unix_fixture_dir(tag).canonicalize().unwrap();
        fs::write(root.join("a.py"), "def a():\n    return 0\n").unwrap();
        let mut daemon = Daemon::new(Store::open_in_memory().unwrap(), root.clone())
            .with_ipc_path(root.join(format!("{tag}.sock")))
            .with_idle_poll(Duration::from_millis(20))
            .with_max_idle(None)
            .with_freshness_settle(settle);
        const MIB: u64 = 1024 * 1024;
        if paced {
            // Every generation earns two seconds of budget: 16 MiB at 8 MiB/s.
            daemon = daemon.with_drain_write_budget(8 * MIB);
            let generations = Arc::clone(&daemon.store);
            daemon.write_meter = Some(Arc::new(move || {
                let written = generations.latest_generation_id().ok()?.unwrap_or(0);
                Some(u64::from(written) * 16 * MIB)
            }));
        } else {
            daemon.write_meter = Some(Arc::new(|| Some(0)));
        }
        daemon.freshness_probe = probe;
        let watching = daemon.clone();
        let mut task = tokio::spawn(async move { daemon.run_loop().await });
        serving_or_dead(&watching, &mut task).await;
        (watching, task, root)
    }

    /// Wait until the store holds a generation and an empty queue.
    #[cfg(unix)]
    async fn wait_for_drained_generation(store: &Store) -> u32 {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let generation = store.latest_generation_id().unwrap();
                if let Some(id) = generation {
                    if store.get_pending_paths().unwrap().is_empty() {
                        return id;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the connect-time sweep must be drained into a generation")
    }

    /// An edit storm drains many times and must cost a handful of walks, not one
    /// per drain. Each drain used to buy a whole-tree status walk that the next
    /// drain's edit discarded.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_edit_storm_costs_far_fewer_freshness_walks_than_drains() {
        // The storm runs until it has drained enough times to measure, not for
        // a fixed number of edits: on a slow runner drains take longer, edits
        // coalesce, and 30 edits once gave only 6 drains.
        const MIN_DRAINS: u32 = 10;
        const MAX_EDITS: usize = 300;
        let (daemon, task, root) =
            freshness_fixture("storm", Duration::from_millis(600), None, false).await;
        let store = Arc::clone(&daemon.store);
        let first = wait_for_drained_generation(&store).await;
        let mut edits = 0;
        while edits < MAX_EDITS
            && store.latest_generation_id().unwrap().unwrap_or(first) - first < MIN_DRAINS
        {
            edits += 1;
            fs::write(root.join("a.py"), format!("def a():\n    return {edits}\n")).unwrap();
            store
                .enqueue_pending_paths(&[root.join("a.py").display().to_string()])
                .unwrap();
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        let verified = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if store.get_pending_paths().unwrap().is_empty()
                    && store.query_source_freshness().fresh == Some(true)
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        // Let any trailing walk run before counting.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let drains = store.latest_generation_id().unwrap().unwrap() - first;
        let walks = daemon.freshness_walks();
        daemon.request_shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(30), task).await;
        let _ = fs::remove_dir_all(&root);

        assert!(
            drains >= MIN_DRAINS,
            "{edits} edits produced only {drains} drains, so it does not measure per-drain cost"
        );
        assert!(
            walks <= 3,
            "{walks} freshness walks over {drains} drains from {edits} edits"
        );
        assert!(verified.is_ok(), "the settled tree never read fresh:true");
    }

    /// The 60 s age bound is for verdicts no watcher backs. A daemon marks its
    /// store watcher-live for as long as its watcher runs, so the verdicts its
    /// drains certify are exempt from the bound, and the mark is gone once it
    /// has left (the store-level tests advance the clock past the bound).
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_running_daemon_marks_its_store_watcher_live_and_clears_it_on_exit() {
        let (daemon, task, root) =
            freshness_fixture("watcher-live", Duration::from_millis(20), None, false).await;
        let store = Arc::clone(&daemon.store);
        assert!(
            store.watcher_live(),
            "the watcher is running, so the store must say a watcher backs its verdicts"
        );
        wait_for_drained_generation(&store).await;
        tokio::time::timeout(Duration::from_secs(30), async {
            while store.query_source_freshness().fresh != Some(true) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the settled tree never read fresh:true");
        daemon.request_shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(30), task).await;
        let _ = fs::remove_dir_all(&root);
        assert!(
            !store.watcher_live(),
            "a daemon that has left must not leave its store marked as watched"
        );
    }

    /// A shutdown that arrives while a walk is running must not wait for it.
    /// The tick used to await the walk, so no shutdown or signal arm was polled
    /// until the walk returned. The probe stands in for a walk that does not
    /// finish soon and does not look at the cancel flag.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_shutdown_during_a_freshness_walk_returns_promptly() {
        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let probe_entered = Arc::clone(&entered);
        let probe_release = Arc::clone(&release);
        let probe: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            probe_entered.store(true, std::sync::atomic::Ordering::SeqCst);
            let started = std::time::Instant::now();
            while !probe_release.load(std::sync::atomic::Ordering::SeqCst)
                && started.elapsed() < Duration::from_secs(8)
            {
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let (daemon, task, root) = freshness_fixture(
            "walk-shutdown",
            Duration::from_millis(20),
            Some(probe),
            false,
        )
        .await;
        tokio::time::timeout(Duration::from_secs(30), async {
            while !entered.load(std::sync::atomic::Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the post-drain walk never started");

        let asked = std::time::Instant::now();
        daemon.request_shutdown();
        let outcome = tokio::time::timeout(Duration::from_secs(3), task).await;
        let waited = asked.elapsed();
        release.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = fs::remove_dir_all(&root);
        assert!(
            outcome.is_ok(),
            "run_loop was still waiting for the freshness walk {waited:?} after the shutdown request"
        );
    }

    /// A probe for a walk that outlives the drain it should have been stopped
    /// by: it blocks until `release`, or `limit`, and reports whether the walk
    /// had been told to stop by then. Only the first walk blocks.
    #[cfg(unix)]
    fn blocking_walk_probe(
        daemon_cell: Arc<std::sync::OnceLock<Daemon>>,
        entered: Arc<std::sync::atomic::AtomicBool>,
        release: Arc<std::sync::atomic::AtomicBool>,
        saw_cancel: Arc<std::sync::atomic::AtomicBool>,
        wait_for_cancel: bool,
    ) -> Arc<dyn Fn() + Send + Sync> {
        let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
        Arc::new(move || {
            if !first.swap(false, std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            entered.store(true, std::sync::atomic::Ordering::SeqCst);
            let started = std::time::Instant::now();
            while !release.load(std::sync::atomic::Ordering::SeqCst)
                && started.elapsed() < Duration::from_secs(8)
            {
                if wait_for_cancel
                    && daemon_cell
                        .get()
                        .is_some_and(Daemon::walk_in_flight_cancelled)
                {
                    saw_cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        })
    }

    /// A drain that begins while a walk is in flight cancels that walk, which
    /// records nothing, and the next quiet window walks again and certifies the
    /// tree the drain left. Before, the walk ran to completion over a tree the
    /// drain was changing and its verdict was discarded.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_drain_that_starts_during_a_freshness_walk_cancels_it_and_the_walk_rearms() {
        let cell = Arc::new(std::sync::OnceLock::new());
        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let probe = blocking_walk_probe(
            Arc::clone(&cell),
            Arc::clone(&entered),
            Arc::clone(&release),
            Arc::clone(&saw_cancel),
            true,
        );
        let (daemon, task, root) =
            freshness_fixture("walk-drain", Duration::from_millis(100), Some(probe), false).await;
        let _ = cell.set(daemon.clone());
        tokio::time::timeout(Duration::from_secs(30), async {
            while !entered.load(std::sync::atomic::Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the post-drain walk never started");

        // An edit lands while the walk is in flight; the next tick drains it.
        fs::write(root.join("a.py"), "def a():\n    return 7\n").unwrap();
        daemon
            .store
            .enqueue_pending_paths(&[root.join("a.py").display().to_string()])
            .unwrap();
        let rewalked = tokio::time::timeout(Duration::from_secs(30), async {
            while daemon.freshness_walks() < 2
                || daemon.store.query_source_freshness().fresh != Some(true)
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        release.store(true, std::sync::atomic::Ordering::SeqCst);
        daemon.request_shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(30), task).await;
        let _ = fs::remove_dir_all(&root);

        assert!(
            saw_cancel.load(std::sync::atomic::Ordering::SeqCst),
            "the walk in flight was never told to stop when a drain began; it ran to completion over a tree the drain changed"
        );
        assert!(
            rewalked.is_ok(),
            "the walk did not re-arm and certify the drained tree"
        );
    }

    /// ATTACK: a shutdown arrives while a drain-cancelled walk is still
    /// unwinding (its thread ignores the flag, as a walk stuck in a slow
    /// directory read would). The loop must return promptly and must not
    /// start another walk on its way out or afterwards.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_shutdown_while_a_drain_cancelled_walk_unwinds_exits_without_a_new_walk() {
        let cell = Arc::new(std::sync::OnceLock::new());
        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let probe = blocking_walk_probe(
            Arc::clone(&cell),
            Arc::clone(&entered),
            Arc::clone(&release),
            Arc::clone(&saw_cancel),
            false,
        );
        let (daemon, task, root) = freshness_fixture(
            "walk-drain-shutdown",
            Duration::from_millis(50),
            Some(probe),
            false,
        )
        .await;
        let _ = cell.set(daemon.clone());
        tokio::time::timeout(Duration::from_secs(30), async {
            while !entered.load(std::sync::atomic::Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the post-drain walk never started");

        fs::write(root.join("a.py"), "def a():\n    return 9\n").unwrap();
        daemon
            .store
            .enqueue_pending_paths(&[root.join("a.py").display().to_string()])
            .unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            while !daemon.walk_in_flight_cancelled() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the drain never cancelled the walk");

        let walks_before = daemon.freshness_walks();
        let asked = std::time::Instant::now();
        daemon.request_shutdown();
        let outcome = tokio::time::timeout(Duration::from_secs(3), task).await;
        let waited = asked.elapsed();
        // Let the stuck walk unwind, then give a buggy loop time to re-arm.
        release.store(true, std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(400)).await;
        let walks_after = daemon.freshness_walks();
        let _ = fs::remove_dir_all(&root);

        assert!(
            outcome.is_ok(),
            "run_loop was still running {waited:?} after a shutdown during a cancelled walk"
        );
        assert_eq!(
            walks_after, walks_before,
            "a walk started after the shutdown request"
        );
        assert!(
            daemon.walk_cancel.load(std::sync::atomic::Ordering::SeqCst),
            "the shutdown flag was undone"
        );
    }

    /// No walk starts while an edit is queued or arriving, and one runs once the
    /// queue has been quiet. The pacing meter holds the second drain back for
    /// two seconds, so the queue stays non-empty with nothing draining it.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_freshness_walk_runs_while_events_are_pending() {
        let (daemon, task, root) =
            freshness_fixture("pending-walk", Duration::from_millis(500), None, true).await;
        let store = Arc::clone(&daemon.store);
        wait_for_drained_generation(&store).await;

        // Queue an edit at once. The first drain's pause keeps it queued.
        fs::write(root.join("b.py"), "def b():\n    return 1\n").unwrap();
        store
            .enqueue_pending_paths(&[root.join("b.py").display().to_string()])
            .unwrap();
        let queued_since = std::time::Instant::now();
        while queued_since.elapsed() < Duration::from_millis(1200)
            && !store.get_pending_paths().unwrap().is_empty()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let pending_held = !store.get_pending_paths().unwrap().is_empty();
        let walks_while_pending = daemon.freshness_walks();

        // A raw watcher event not yet queued blocks the walk the same way.
        daemon.watch_backlog.pretend_event_in_flight(true);
        let drained = tokio::time::timeout(Duration::from_secs(30), async {
            while !store.get_pending_paths().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let walks_while_event_in_flight = daemon.freshness_walks();
        daemon.watch_backlog.pretend_event_in_flight(false);
        let resumed = tokio::time::timeout(Duration::from_secs(15), async {
            while daemon.freshness_walks() == walks_while_event_in_flight {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;

        daemon.request_shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(30), task).await;
        let _ = fs::remove_dir_all(&root);

        assert!(
            pending_held,
            "precondition: the edit was drained before the window was observed"
        );
        assert_eq!(
            walks_while_pending, 0,
            "a walk ran while an edit was queued; its verdict would have been discarded"
        );
        assert!(drained.is_ok(), "the queued edit never drained");
        assert_eq!(
            walks_while_event_in_flight, 0,
            "a walk ran while the watcher still held an event"
        );
        assert!(
            resumed.is_ok(),
            "no walk ran after the queue went quiet; the verdict would stay null"
        );
    }

    /// Idle ticks must not create or rewrite `devmap.sqlite.writer.lock` (or
    /// open SQLite write transactions) inside the watched repository tree.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn idle_drain_and_ticks_emit_zero_watched_path_writes() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("devmap-idle-zero-write-{stamp}"));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join("a.py"), "def a():\n    return 1\n").unwrap();
        let root = root.canonicalize().unwrap();

        let db_path = devmap_extract::paths::store_path(&root);
        fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let store = Store::open(&db_path).unwrap();
        let lock_path = Store::writer_lock_path(&db_path);
        let socket = std::path::PathBuf::from("/tmp").join(format!(
            "devmap-idle-zw-{}-{}.sock",
            std::process::id(),
            stamp % 1_000_000
        ));
        let _ = fs::remove_file(&socket);

        let daemon = Daemon::new(store, root.clone())
            .with_store_path(db_path.clone())
            .with_ipc_path(socket.clone())
            .with_idle_poll(Duration::from_millis(20))
            .with_max_idle(None);

        // Drain the initial connect-time reconcile work first, then verify an
        // idle `drain_pending_batch` does not create or touch the writer lock.
        assert_eq!(daemon.reconcile_connect_time().unwrap(), 1);
        assert_eq!(daemon.drain_pending_batch().unwrap(), 1);
        let _ = fs::remove_file(&lock_path);
        assert!(!lock_path.exists());
        assert_eq!(daemon.drain_pending_batch().unwrap(), 0);
        assert!(
            !lock_path.exists(),
            "idle drain_pending_batch must not create or touch {lock_path:?}"
        );

        let handle = daemon.clone();
        let mut running = tokio::spawn(async move { daemon.run_loop().await });
        tokio::select! {
            biased;
            () = handle.wait_until_serving() => {}
            ended = &mut running => panic!("daemon exited before serving: {ended:?}"),
        }
        // Let startup reconcile settle before measuring idle ticks.
        let settle = std::time::Instant::now();
        let reader = Store::open(&db_path).unwrap();
        while !reader.get_pending_paths().unwrap().is_empty()
            && settle.elapsed() < Duration::from_secs(10)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let _ = fs::remove_file(&lock_path);
        let wal_path = db_path.with_extension("sqlite-wal");
        let wal_before = fs::metadata(&wal_path)
            .ok()
            .and_then(|m| Some((m.len(), m.modified().ok()?)));

        // Run ~15+ idle_poll ticks (20 ms each -> 400 ms).
        tokio::time::sleep(Duration::from_millis(400)).await;
        let lock_exists_after_idle = lock_path.exists();
        let wal_after = fs::metadata(&wal_path)
            .ok()
            .and_then(|m| Some((m.len(), m.modified().ok()?)));

        handle.request_shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(10), running).await;
        let _ = fs::remove_file(&socket);
        let _ = fs::remove_dir_all(&root);

        assert!(
            !lock_exists_after_idle,
            "idle run_loop ticks must not create or write {lock_path:?}"
        );
        assert_eq!(
            wal_before, wal_after,
            "idle run_loop ticks must not write to the WAL"
        );
    }

    #[cfg(unix)]
    async fn artifact_fixture(
        tag: &str,
        settle: Duration,
    ) -> (
        Daemon,
        tokio::task::JoinHandle<anyhow::Result<()>>,
        std::path::PathBuf,
    ) {
        let root = short_unix_fixture_dir(tag).canonicalize().unwrap();
        fs::write(root.join("a.py"), "def a():\n    return 0\n").unwrap();
        fs::create_dir_all(root.join(".devmap")).unwrap();
        let db_path = root.join(".devmap").join("index.db");
        let mut daemon = Daemon::new(Store::open(&db_path).unwrap(), root.clone())
            .with_ipc_path(root.join(format!("{tag}.sock")))
            .with_idle_poll(Duration::from_millis(20))
            .with_max_idle(None)
            .with_freshness_settle(settle);
        daemon.write_meter = Some(Arc::new(|| Some(0)));
        let watching = daemon.clone();
        let mut task = tokio::spawn(async move { daemon.run_loop().await });
        serving_or_dead(&watching, &mut task).await;
        (watching, task, root)
    }

    /// Editing a tracked file while the daemon runs commits a new SQLite
    /// generation and refreshes `repo_map.json` + `<db>.artifacts.json` after
    /// the settle window, without creating absent `AGENTS.md`, `CLAUDE.md`, or
    /// `code_graph.json` files. `IpcCommand::Status` then reports
    /// `artifacts.current == true` and `lag_generations == 0`.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn settled_drain_refreshes_repo_map_and_stamp_and_reports_current_status() {
        let (daemon, task, root) =
            artifact_fixture("artifact-settle", Duration::from_millis(80)).await;
        let store = Arc::clone(&daemon.store);
        wait_for_drained_generation(&store).await;

        let map_path = devmap_extract::paths::repo_map_path(&root);
        let graph_path = devmap_extract::paths::code_graph_path(&root);
        let db_path = store.path().expect("disk store path").to_path_buf();
        let stamp_path = devmap_query::artifact_stamp_path(&db_path);

        // Wait for the settled artifact refresh to write repo_map.json and stamp.
        let settled = tokio::time::timeout(Duration::from_secs(15), async {
            while !map_path.is_file() || !stamp_path.is_file() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(
            settled.is_ok(),
            "settled artifact refresh never wrote repo_map.json"
        );
        assert!(
            !graph_path.exists(),
            "daemon refresh must not create absent code_graph.json"
        );
        assert!(
            !root.join("AGENTS.md").exists() && !root.join("CLAUDE.md").exists(),
            "daemon refresh must not create absent AGENTS.md or CLAUDE.md"
        );

        let gen1 = store.latest_generation_id().unwrap().expect("gen1");
        let status = crate::protocol::dispatch_with_stacked(
            &store,
            None,
            crate::protocol::IpcRequest {
                version: crate::protocol::PROTOCOL_VERSION,
                command: crate::protocol::IpcCommand::Status {
                    summary: false,
                    no_freshness_walk: false,
                },
            },
            &devmap_query::Cancel::new(),
            &crate::protocol::UnappliedEdits::default(),
        )
        .expect("status");
        assert_eq!(
            status["artifacts"]["current"],
            serde_json::json!(true),
            "{status}"
        );
        assert_eq!(
            status["artifacts"]["lag_generations"],
            serde_json::json!(0),
            "{status}"
        );
        assert_eq!(
            status["artifacts"]["store_generation"],
            serde_json::json!(gen1),
            "{status}"
        );

        // Now edit a file and verify the settled refresh updates repo_map.json
        // and the stamp to the new generation.
        fs::write(root.join("b.py"), "def settled_gen2():\n    return 2\n").unwrap();
        store
            .enqueue_pending_paths(&[root.join("b.py").display().to_string()])
            .unwrap();
        let gen2_settled = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let Some(stamp) = devmap_query::ArtifactStamp::read(&stamp_path) {
                    let cur = devmap_query::ArtifactCurrency::of(
                        Some(&stamp),
                        store.latest_generation_id().ok().flatten(),
                    );
                    if cur.current && cur.store_generation.is_some_and(|g| g > u64::from(gen1)) {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await;
        assert!(gen2_settled.is_ok(), "second edit did not settle artifacts");
        let map_text = fs::read_to_string(&map_path).unwrap();
        assert!(
            map_text.contains("b.py"),
            "refreshed repo_map.json did not include edited b.py"
        );

        daemon.request_shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(15), task).await;
        let _ = fs::remove_dir_all(&root);
    }

    /// Burst edits coalesce into a single settled artifact refresh without
    /// failing drains, and the final on-disk `repo_map.json` + stamp match the
    /// latest committed generation.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn burst_edits_coalesce_artifact_refreshes_and_converge() {
        let (daemon, task, root) =
            artifact_fixture("artifact-burst", Duration::from_millis(250)).await;
        let store = Arc::clone(&daemon.store);
        wait_for_drained_generation(&store).await;

        let db_path = store.path().expect("disk store path").to_path_buf();
        let stamp_path = devmap_query::artifact_stamp_path(&db_path);

        // Fire 4 edits faster than the 250ms settle window.
        for i in 1..=4 {
            let file = root.join(format!("burst_{i}.py"));
            fs::write(&file, format!("def burst_{i}():\n    return {i}\n")).unwrap();
            store
                .enqueue_pending_paths(&[file.display().to_string()])
                .unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;
        }

        let converged = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let pending_empty = store.get_pending_paths().is_ok_and(|p| p.is_empty());
                if pending_empty {
                    if let Some(stamp) = devmap_query::ArtifactStamp::read(&stamp_path) {
                        let cur = devmap_query::ArtifactCurrency::of(
                            Some(&stamp),
                            store.latest_generation_id().ok().flatten(),
                        );
                        let map_ok =
                            fs::read_to_string(devmap_extract::paths::repo_map_path(&root))
                                .is_ok_and(|t| t.contains("burst_4.py"));
                        if cur.current && map_ok {
                            break;
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await;

        let refreshes = daemon.artifact_refreshes();
        daemon.request_shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(15), task).await;
        let _ = fs::remove_dir_all(&root);

        assert!(converged.is_ok(), "burst edits did not converge artifacts");
        assert!(
            (1..=3).contains(&refreshes),
            "burst edits should coalesce artifact refreshes rather than run once per edit (ran {refreshes})"
        );
    }

    /// On `DrainWriteScope::Batch` single-file edits and delete-only drains, the
    /// daemon passes only `&fresh` (or `&[]`) to the store, so it must supply a
    /// precomputed whole-tree `StoredArchitecture` derived from its full merged
    /// `extractions`. `Store::latest_architecture()` must match a cold build on
    /// every drain rather than wiping untouched subsystems and edges.
    #[test]
    fn batch_drain_edit_and_delete_only_preserve_complete_architecture() {
        let root = std::env::temp_dir().join(format!(
            "devmap-batch-arch-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("api")).unwrap();
        fs::create_dir_all(root.join("store")).unwrap();
        fs::create_dir_all(root.join("auth")).unwrap();
        let root = root.canonicalize().unwrap();

        let api_v1 = "import { query } from '../store/db';\nimport { check } from '../auth/session';\nexport function handle() {\n  return check() + query();\n}\n";
        let store_db = "export function query() {\n  return 1;\n}\n";
        let auth_session = "export function check() {\n  return 2;\n}\n";

        fs::write(root.join("api/handler.ts"), api_v1).unwrap();
        fs::write(root.join("store/db.ts"), store_db).unwrap();
        fs::write(root.join("auth/session.ts"), auth_session).unwrap();

        let initial = vec![
            devmap_extract::extract_file("api/handler.ts", api_v1),
            devmap_extract::extract_file("store/db.ts", store_db),
            devmap_extract::extract_file("auth/session.ts", auth_session),
        ];
        let mut r1 = Resolver::new();
        r1.index_extractions(&initial);
        let res1 = r1.resolve_all(&initial).unwrap();
        let ana1 = analyze(&initial, &res1);
        let store = Store::open_in_memory().unwrap();
        save_scratch_generation(&store, &initial, &res1, &ana1);

        let daemon = Daemon::new(store, root.clone());

        // 1. Single-file edit via `DrainWriteScope::Batch`: untouched `store` and
        //    `auth` subsystems plus both cross-subsystem edges must survive.
        let api_v2 = "import { query } from '../store/db';\nimport { check } from '../auth/session';\nexport function handle() {\n  return check() + query() + 1;\n}\n";
        fs::write(root.join("api/handler.ts"), api_v2).unwrap();
        daemon
            .store
            .enqueue_pending_paths(&[root.join("api/handler.ts").display().to_string()])
            .unwrap();
        assert_eq!(daemon.drain_pending_batch().unwrap(), 1);

        let edit_arch = daemon
            .store
            .latest_architecture()
            .unwrap()
            .expect("architecture after batch edit");
        let cold_edit_exts = vec![
            devmap_extract::extract_file("api/handler.ts", api_v2),
            devmap_extract::extract_file("store/db.ts", store_db),
            devmap_extract::extract_file("auth/session.ts", auth_session),
        ];
        let mut r2 = Resolver::new();
        r2.index_extractions(&cold_edit_exts);
        let res2 = r2.resolve_all(&cold_edit_exts).unwrap();
        let ana2 = analyze(&cold_edit_exts, &res2);
        let cold_edit_store = Store::open_in_memory().unwrap();
        cold_edit_store
            .save_generation(&cold_edit_exts, &res2, &ana2)
            .unwrap();
        let expected_edit_arch = cold_edit_store.latest_architecture().unwrap().unwrap();
        assert_eq!(edit_arch.layers, expected_edit_arch.layers);
        assert_eq!(edit_arch.subsystems, expected_edit_arch.subsystems);
        assert_eq!(edit_arch.files, expected_edit_arch.files);
        assert_eq!(edit_arch.edges, expected_edit_arch.edges);
        assert_eq!(edit_arch.subsystems.len(), 3);
        assert_eq!(edit_arch.edges.len(), 2);

        // 2. Delete-only drain via `DrainWriteScope::Batch` (`&fresh` is empty):
        //    remaining `api` and `store` subsystems plus `api -> store` edge must survive.
        fs::remove_file(root.join("auth/session.ts")).unwrap();
        daemon
            .store
            .enqueue_pending_paths(&[root.join("auth/session.ts").display().to_string()])
            .unwrap();
        assert_eq!(daemon.drain_pending_batch().unwrap(), 1);

        let delete_arch = daemon
            .store
            .latest_architecture()
            .unwrap()
            .expect("architecture after delete-only batch drain");
        let cold_del_exts = vec![
            devmap_extract::extract_file("api/handler.ts", api_v2),
            devmap_extract::extract_file("store/db.ts", store_db),
        ];
        let mut r3 = Resolver::new();
        r3.index_extractions(&cold_del_exts);
        let res3 = r3.resolve_all(&cold_del_exts).unwrap();
        let ana3 = analyze(&cold_del_exts, &res3);
        let cold_del_store = Store::open_in_memory().unwrap();
        cold_del_store
            .save_generation(&cold_del_exts, &res3, &ana3)
            .unwrap();
        let expected_del_arch = cold_del_store.latest_architecture().unwrap().unwrap();
        assert_eq!(delete_arch.layers, expected_del_arch.layers);
        assert_eq!(delete_arch.subsystems, expected_del_arch.subsystems);
        assert_eq!(delete_arch.files, expected_del_arch.files);
        assert_eq!(delete_arch.edges, expected_del_arch.edges);
        assert_eq!(delete_arch.subsystems.len(), 2);
        assert_eq!(delete_arch.edges.len(), 1);

        let _ = fs::remove_dir_all(&root);
    }
}
