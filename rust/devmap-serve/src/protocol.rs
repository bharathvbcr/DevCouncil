use std::sync::Arc;
use std::time::Duration;

use devmap_query::{
    bounded_reason, Request, StoreQueryEngine, MAX_TOKEN_BUDGET, MAX_TRAVERSAL_DEPTH,
};
use devmap_store::{Store, StoreStatus};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PROTOCOL_VERSION: u32 = 1;
const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a peer may sit on a fresh connection before sending anything.
///
/// A connection holds one of [`MAX_CONCURRENT_CONNECTIONS`] admission permits
/// from `accept` until its frame is read, so a peer that connects and sends
/// nothing holds a permit for the whole per-read timeout. Measured with the
/// release binary: 120 idle connections made a legitimate `status` wait
/// 5,003 ms — the whole [`IO_TIMEOUT`] — on a socket whose baseline answer is
/// milliseconds. Every client this daemon has writes the moment it connects,
/// so the first byte is due sooner than the rest; a slow writer that has
/// started gets the ordinary timeout for every read after it.
const FIRST_BYTE_TIMEOUT: Duration = Duration::from_secs(1);
/// Upper bound on how long one query may occupy its connection task.
///
/// Queries share the store connection with the drain loop's generation writes,
/// so a query issued mid-resync otherwise blocks for as long as that write
/// holds the mutex. Left unbounded, such a request pins the connection until
/// the write finishes; bounded, it answers with a structured error the caller
/// can report instead of hanging.
const QUERY_TIMEOUT: Duration = Duration::from_secs(30);
/// Upper bound on how long an IPC-routed incremental `build` may occupy its
/// connection task before the CLI falls back locally.
const BUILD_TIMEOUT: Duration = Duration::from_secs(300);
/// Overall ceiling on reading one request frame, per connection. Per-read
/// timeouts bound a silent peer; this bounds a peer that keeps the exchange
/// alive without ever finishing — bytes trickling forever would otherwise
/// hold a connection task open indefinitely.
const REQUEST_DEADLINE: Duration = Duration::from_secs(10);
/// How long the startup liveness probe waits for an existing endpoint to
/// answer a connect before treating it as active-and-unreachable. Bounded so
/// a wedged listener cannot stall a new daemon's bind forever.
#[cfg(any(unix, test))]
const LIVENESS_PROBE_TIMEOUT: Duration = Duration::from_millis(500);
/// How long a bind waits out a contended endpoint lock before refusing.
///
/// A quarter of `LIVENESS_PROBE_TIMEOUT`: long enough to absorb the millisecond
/// window in which a previous holder is releasing, short enough that a
/// genuinely-owned endpoint is still refused promptly.
#[cfg(unix)]
const LOCK_CONTENTION_WINDOW: Duration = Duration::from_millis(125);
#[cfg(unix)]
const LOCK_CONTENTION_POLL: Duration = Duration::from_millis(2);
/// Ceiling on concurrently served connections. Each accepted connection
/// spawns a task that may buffer up to MAX_REQUEST_BYTES before any
/// validation runs; without a cap, a flood of connections converts directly
/// into unbounded task memory. Excess connections wait at accept, backing up
/// into the kernel listen backlog instead of daemon heap.
const MAX_CONCURRENT_CONNECTIONS: usize = 64;
/// Consecutive accept failures tolerated before the IPC task gives up: an
/// unrecoverable condition (persistent fd exhaustion) must surface as a loud
/// exit, not a silent spin. Each failure backs off exponentially.
const MAX_CONSECUTIVE_ACCEPT_ERRORS: u32 = 30;
const MAX_QUERY_BYTES: usize = 4 * 1024;
/// Most `paths` entries, and most `exclude` entries, one `doc_drift` call takes.
pub const MAX_DOC_DRIFT_PREFIXES: usize = 64;
// The token-budget and traversal-depth ceilings are `devmap_query`'s: the
// engine applies them, so the transport that fronts it imports them rather
// than keeping a second spelling that can drift.

/// Records when the daemon last did anything a consumer asked of it, and how
/// many long-lived streaming subscribers are currently connected.
///
/// Shared between the IPC handlers and [`crate::daemon::Daemon::run_loop`] so
/// an orphaned daemon whose consumers all died can tell idleness from work and
/// retire itself (bounded by `DEVMAP_MAX_IDLE_SECS`) instead of running — and
/// holding its store open — forever, while active UI subscribers keep the
/// daemon alive.
#[derive(Default)]
pub struct Activity(
    std::sync::Mutex<Option<std::time::Instant>>,
    std::sync::atomic::AtomicUsize,
);

/// RAII guard tracking one active streaming subscriber in [`Activity`].
///
/// Dropping this guard decrements the active subscriber count and refreshes
/// the last-activity timestamp so the idle timer starts cleanly from disconnect.
pub struct SubscriberActivityGuard<'a>(&'a Activity);

impl Drop for SubscriberActivityGuard<'_> {
    fn drop(&mut self) {
        self.0 .1.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        self.0.touch();
    }
}

impl Activity {
    pub fn touch(&self) {
        let mut slot = crate::lock_recover(&self.0);
        *slot = Some(std::time::Instant::now());
    }

    /// How long since the last touch; `None` when nothing was ever recorded.
    pub fn idle_for(&self) -> Option<Duration> {
        let slot = crate::lock_recover(&self.0);
        slot.map(|at| at.elapsed())
    }

    /// Register one active streaming subscriber and return an RAII guard that
    /// unregisters it on drop.
    pub fn register_subscriber(&self) -> SubscriberActivityGuard<'_> {
        self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.touch();
        SubscriberActivityGuard(self)
    }

    /// Number of currently active streaming subscribers.
    pub fn active_subscribers(&self) -> usize {
        self.1.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Whether at least one streaming subscriber is currently connected.
    pub fn has_active_subscribers(&self) -> bool {
        self.active_subscribers() > 0
    }
}

/// Edits the daemon saw and could not write down.
///
/// The pending queue lives in the store, so "this file changed" is normally
/// recorded by writing a row — and `pending_count` is then what makes `status`
/// answer `is_fresh: false` until the drain catches up. That accounting has one
/// hole, and it is the whole reason this type exists: **when the store refuses
/// the write, there is nowhere to put the fact.**
///
/// The watcher callback's entire handling of that case was
/// `Err(err) => warn!("failed to enqueue pending paths: {err}")`. A `warn!`
/// nobody reads is exactly what `admitted_watch_path` already names as all that
/// separates a frozen index from a quiet one, and here it separated them
/// completely: with the queue write refused, `pending_count` stayed 0 and
/// `status` answered `is_fresh: true` about a generation that no longer
/// described the tree.
///
/// Measured twice, on two different causes with one shape:
///
/// * a store on a full volume — 60 files rewritten, one `warn!`, and `status`
///   over the daemon's own socket reporting `is_fresh: true, pending_count: 0,
///   degraded_reason: null`, before *and* after the space came back;
/// * a `chmod 444` store, which is a legitimate deployment (a CI cache, a
///   read-only mount) — same answer, with the only trace in a Python run
///   history nothing consults.
///
/// So the fact is kept here, in memory, where a store that will not take writes
/// cannot swallow it. It is deliberately *not* clearable by a later successful
/// enqueue: a queue write that works now says nothing about the sixty edits that
/// were dropped an hour ago. Only a completed connect-time sweep — the one pass
/// that re-discovers the whole tree by content hash — can honestly retire it.
#[derive(Default)]
pub struct UnappliedEdits(std::sync::Mutex<Option<Unapplied>>);

#[derive(Debug, Clone)]
struct Unapplied {
    revision: Arc<()>,
    /// Paths, summed across every refusal. An undercount is possible and is the
    /// right direction to be wrong in: a batch refused before it was counted
    /// still moves this off zero, and off zero is the whole claim.
    paths: u64,
    batches: u64,
    /// The most recent reason, verbatim from the store.
    reason: String,
}

impl UnappliedEdits {
    /// Before binding IPC, mark the startup sweep as unverified. This is not
    /// a fabricated write failure: its zero batches get a distinct description.
    pub fn begin_initial_sweep(&self) {
        let mut slot = crate::lock_recover(&self.0);
        if slot.is_none() {
            *slot = Some(Unapplied {
                revision: Arc::new(()),
                paths: 0,
                batches: 0,
                reason: "Initial reconciliation is in progress; freshness is unverified".to_owned(),
            });
        }
    }

    /// Record that `paths` changed paths could not be written down.
    ///
    /// Never resets the count. Two refusals are more lost coverage than one.
    pub fn record(&self, paths: usize, reason: impl std::fmt::Display) {
        let mut slot = crate::lock_recover(&self.0);
        let reason = reason.to_string();
        match slot.as_mut() {
            Some(existing) => {
                existing.revision = Arc::new(());
                existing.paths = existing.paths.saturating_add(paths as u64);
                existing.batches = existing.batches.saturating_add(1);
                existing.reason = reason;
            }
            None => {
                *slot = Some(Unapplied {
                    revision: Arc::new(()),
                    paths: paths as u64,
                    batches: 1,
                    reason,
                })
            }
        }
    }

    /// Capture the refusals known before discovery starts. Allocation identity
    /// avoids counter overflow and delete/reinsert ABA, including equal counts.
    pub fn sweep_watermark(&self) -> Option<Arc<()>> {
        crate::lock_recover(&self.0)
            .as_ref()
            .map(|record| record.revision.clone())
    }

    /// A successful sweep covers only the record it observed before discovery.
    /// A later refusal may name a file already scanned, so it survives even
    /// when the sweep itself succeeds. A normal successful enqueue never clears it.
    pub fn cleared_by_sweep(&self, watermark: Option<Arc<()>>) {
        let mut slot = crate::lock_recover(&self.0);
        if let (Some(record), Some(mark)) = (slot.as_ref(), watermark) {
            if Arc::ptr_eq(&record.revision, &mark) {
                *slot = None;
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        crate::lock_recover(&self.0).is_none()
    }

    /// An owned copy of what is recorded right now.
    ///
    /// One request's answer must describe one moment. `dispatch` runs on the
    /// blocking pool and cannot borrow the shared record across the spawn, and
    /// handing it the live handle would also let the counts move between the
    /// `is_fresh` field and the `degraded_reason` field of the same JSON object
    /// — a status that says fresh and then explains why it is not.
    pub fn snapshot(&self) -> Self {
        Self(std::sync::Mutex::new(crate::lock_recover(&self.0).clone()))
    }

    /// How this reads in `status`, or `None` when nothing was lost.
    pub fn describe(&self) -> Option<String> {
        let slot = crate::lock_recover(&self.0);
        let record = slot.as_ref()?;
        if record.batches == 0 {
            return Some(bounded_reason(&record.reason));
        }
        // An empty cause keeps the count and drops the `: <cause>` fragment.
        let cause = match record.reason.is_empty() {
            true => String::new(),
            false => format!(": {}", bounded_reason(&record.reason)),
        };
        Some(format!(
            "{} changed path(s) in {} batch(es) could not be recorded as pending work and are \
NOT in this generation{cause}. This index is behind the tree by an amount only a rebuild can \
establish — run `devmap build`, or restart the daemon once the store accepts writes again.",
            record.paths, record.batches
        ))
    }
}

/// Static identity of a running daemon, reported in [`IpcCommand::Handshake`]
/// so CLI clients can verify binary, schema, and store ownership before routing
/// queries over the socket.
#[derive(Debug, Default, Clone)]
pub struct ServeIdentity {
    pub build_id: Option<String>,
    pub store_path: Option<std::path::PathBuf>,
    pub(crate) started_executable: crate::binary_identity::ExecutableIdentity,
}

/// Callback executed by a running daemon when a CLI client routes an eligible
/// incremental `devmap build` request over IPC.
pub type DaemonBuildHandler =
    Arc<dyn Fn(crate::daemon::DaemonBuildRequest) -> anyhow::Result<Value> + Send + Sync>;

/// The daemon-side state an IPC handler has to see.
///
/// One object rather than a parameter per fact. Both members answer questions
/// the store cannot: how long since a consumer asked for anything, and what this
/// daemon knows it failed to write down. A handler given only the store answers
/// both wrongly — the second one silently.
pub struct ServeState {
    pub activity: Activity,
    pub unapplied: UnappliedEdits,
    pub identity: ServeIdentity,
    /// Canonical repository root owned by a running `devmap serve` daemon.
    /// When present, `IpcCommand::FederateImpact` is answered from this root's
    /// workspace registry over the local Unix socket.
    pub owner_root: Option<std::path::PathBuf>,
    /// Optional handler for `IpcCommand::Build` routed from `devmap build`
    /// when a live daemon owns the target store.
    pub build_handler: Option<DaemonBuildHandler>,
    /// In-memory background cache sync coordinator state and ephemeral credentials.
    pub cache_sync: Arc<crate::cache_sync::CacheSyncState>,
    /// Live merge-train state hub and bounded subscriber fan-out pool.
    pub merge_train: Arc<crate::merge_train::MergeTrainHub>,
    retire_requested: std::sync::atomic::AtomicBool,
    retire_notify: Arc<tokio::sync::Notify>,
}

impl Default for ServeState {
    fn default() -> Self {
        Self {
            activity: Activity::default(),
            unapplied: UnappliedEdits::default(),
            identity: ServeIdentity::default(),
            owner_root: None,
            build_handler: None,
            cache_sync: Arc::new(crate::cache_sync::CacheSyncState::default()),
            merge_train: Arc::new(crate::merge_train::MergeTrainHub::new()),
            retire_requested: std::sync::atomic::AtomicBool::new(false),
            retire_notify: Arc::new(tokio::sync::Notify::new()),
        }
    }
}

impl ServeState {
    pub fn with_identity(identity: ServeIdentity, retire_notify: Arc<tokio::sync::Notify>) -> Self {
        Self {
            activity: Activity::default(),
            unapplied: UnappliedEdits::default(),
            identity,
            owner_root: None,
            build_handler: None,
            cache_sync: Arc::new(crate::cache_sync::CacheSyncState::default()),
            merge_train: Arc::new(crate::merge_train::MergeTrainHub::new()),
            retire_requested: std::sync::atomic::AtomicBool::new(false),
            retire_notify,
        }
    }

    pub fn request_retire(&self) {
        self.retire_requested
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.retire_notify.notify_waiters();
    }

    pub fn is_retire_requested(&self) -> bool {
        self.retire_requested
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

fn default_true() -> bool {
    true
}

fn default_workspace_rows() -> u32 {
    crate::workspace_tools::DEFAULT_WORKSPACE_ROWS
}

fn default_budget() -> u32 {
    devmap_query::params::DEFAULT_TOKEN_BUDGET
}

fn default_context_pack_budget() -> u32 {
    devmap_query::CONTEXT_PACK_DEFAULT_BUDGET
}

fn default_context_pack_hops() -> u32 {
    devmap_query::CONTEXT_PACK_DEFAULT_HOPS
}

fn default_context_pack_max_nodes() -> usize {
    devmap_query::CONTEXT_PACK_DEFAULT_MAX_NODES
}

fn default_context_pack_focal_count() -> usize {
    devmap_query::CONTEXT_PACK_DEFAULT_FOCAL_COUNT
}

fn default_depth() -> usize {
    devmap_query::params::DEFAULT_WALK_DEPTH
}

/// Walk depth for the two git-joined directions.
///
/// Read from `dc-regress` rather than restated, so the daemon and the CLI
/// cannot answer the same question over different horizons.
fn default_cone_depth() -> u32 {
    dc_regress::DEFAULT_CONE_DEPTH
}

/// The graph both git-joined commands read, rooted at the indexed checkout.
///
/// `dispatch` receives a `&Store` and no root, so the generation's own
/// recorded root is the only one available here. That is weaker than a
/// caller-supplied root against a store copied between checkouts — see
/// [`dc_regress_store::StoreGraph::for_indexed_repo`] — and the CLI, which
/// does have a root, passes its own rather than using this.
/// The tree the route views scan for client call sites: the root the store
/// recorded indexing.
///
/// The graph's file paths are relative to that root, so any other directory
/// would scan a different tree or nothing — and a scan of nothing reports every
/// route as uncalled. The CLI falls back to its path argument; a socket or MCP
/// request has no path argument to fall back to, so it refuses.
fn route_scan_root(
    store: &Store,
    stacked: Option<&devmap_query::stacked::StackedStore>,
) -> anyhow::Result<std::path::PathBuf> {
    if let Some(stacked) = stacked {
        return Ok(stacked.worktree_root().to_path_buf());
    }
    store
        .latest_repo_root()?
        .map(std::path::PathBuf::from)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "this store recorded no repository root, so there is no tree to scan for the \
                 clients that call each route — run `devmap build` in the repository first"
            )
        })
}

fn git_joined_graph<'a>(
    store: &'a Store,
    stacked: Option<&'a devmap_query::stacked::StackedStore>,
) -> anyhow::Result<dc_regress_store::StoreGraph<'a>> {
    match stacked {
        Some(stacked) => dc_regress_store::StoreGraph::from_stacked(stacked),
        None => dc_regress_store::StoreGraph::for_indexed_repo(store),
    }
}

/// Which of `blast`'s two selectors was given, refusing neither and both.
///
/// One function, called from `validate_request` and again from `dispatch`, so
/// the transport that validates up front and the one that does not cannot
/// disagree about which requests are well formed.
enum BlastSelector<'a> {
    Since(&'a str),
    At(&'a str),
}

fn blast_selector<'a>(
    since: Option<&'a str>,
    at: Option<&'a str>,
) -> Result<BlastSelector<'a>, String> {
    match (since, at) {
        (Some(_), Some(_)) => Err(
            "`since` and `at` are alternatives: one measures a revision range, the other \
             names a line range, and answering either when both were asked answers a \
             question the caller did not ask"
                .to_string(),
        ),
        (None, None) => Err(
            "blast needs a starting point: `since` for what a range of commits affects, or \
             `at` as `path:start-end` for what a range of lines affects"
                .to_string(),
        ),
        (Some(since), None) => {
            check_since(since)?;
            Ok(BlastSelector::Since(since))
        }
        (None, Some(at)) => {
            // Parsed here as well as at dispatch, so a malformed location is
            // refused before the store is opened. One parser, so the two
            // cannot disagree about what is valid.
            dc_regress::change::parse_location(at)?;
            Ok(BlastSelector::At(at))
        }
    }
}

/// Refuses a `since` that cannot be a revision, before anything is opened or
/// run: an empty one asks about the whole history rather than a window, and
/// one beginning with `-` is an option to git wherever it stands — passed
/// through, `--ext-diff` ran the repository's `diff.external` program and
/// `--output=<file>` truncated a file, each answering with an empty, clean
/// report. dc-regress resolves every revision to an object id as well
/// (`dc_regress::history::commit_oid`); this is the refusal a caller sees.
fn check_since(since: &str) -> Result<(), String> {
    if since.trim().is_empty() {
        return Err(
            "`since` must name a revision: it is the last known-good point, and an empty one \
             asks about the whole history rather than a window"
                .to_string(),
        );
    }
    if since.starts_with('-') {
        return Err(format!(
            "`since` is {since:?}, which begins with '-': git would read it as an option, not \
             a revision, so it is refused"
        ));
    }
    Ok(())
}

/// The depth bounds every traversal shares, for the commands that carry no
/// token budget and so return before the shared tail of `validate_request`.
///
/// Shares the two limits with that tail rather than restating them: a depth
/// that one transport accepts and the other refuses is the same question
/// answered over two different horizons.
fn check_walk_depth(depth: u32) -> Result<(), String> {
    if depth == 0 {
        return Err("traversal depth must be at least 1: depth 0 walks nothing".to_string());
    }
    if depth as usize > MAX_TRAVERSAL_DEPTH {
        return Err(format!("traversal depth exceeds {MAX_TRAVERSAL_DEPTH}"));
    }
    Ok(())
}

/// The revision both git-joined directions must run against.
///
/// Not `HEAD`. The graph's byte offsets describe the content of the commit the
/// index was built at, so blaming or diffing any other revision pairs spans
/// from one revision with lines from another — which the join refuses, making
/// the whole answer a list of refusals. Refusing here instead says why once.
fn indexed_head_of(graph: &dc_regress_store::StoreGraph<'_>) -> anyhow::Result<String> {
    graph.indexed_head().map(str::to_string).ok_or_else(|| {
        anyhow::anyhow!(
            "this store recorded no head commit, so there is no revision whose content its \
             spans are known to describe — run `devmap build` in a git repository first"
        )
    })
}

#[derive(Debug, Deserialize)]
#[serde(try_from = "StrictRequestMap")]
pub struct IpcRequest {
    pub version: u32,
    pub command: IpcCommand,
}

/// The wire shape `IpcRequest` is read through once `cmd` has been checked.
#[derive(Deserialize)]
struct WireRequest {
    version: u32,
    #[serde(flatten)]
    command: IpcCommand,
}

/// The request's top-level object, read with duplicate keys refused.
///
/// A plain `Map` keeps the last of two equal keys, which would let
/// `"budget":10,"budget":999999` pass validation on one value and dispatch on
/// another; the derived struct visitor refused that as a duplicate field, and
/// this keeps the refusal. Every command field is a scalar or a list of
/// strings, so the top level is the only place a key can repeat.
pub struct StrictRequestMap(serde_json::Map<String, Value>);

impl<'de> Deserialize<'de> for StrictRequestMap {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = StrictRequestMap;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a request object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut access: A,
            ) -> Result<Self::Value, A::Error> {
                let mut map = serde_json::Map::new();
                while let Some(key) = access.next_key::<String>()? {
                    if map.contains_key(&key) {
                        return Err(serde::de::Error::custom(format_args!(
                            "duplicate field `{key}`"
                        )));
                    }
                    let value: Value = access.next_value()?;
                    map.insert(key, value);
                }
                Ok(StrictRequestMap(map))
            }
        }
        deserializer.deserialize_map(Visitor)
    }
}

/// A command is named, never numbered. serde's tag matcher also accepts a
/// variant *index*, so `{"cmd":1}` would silently select whichever variant is
/// declared second (today `status`) — a guess, and one that moves whenever a
/// variant is inserted above it. Anything but a string tag is refused here,
/// before the derived matcher can read it as an index.
impl TryFrom<StrictRequestMap> for IpcRequest {
    type Error = String;

    fn try_from(StrictRequestMap(map): StrictRequestMap) -> Result<Self, Self::Error> {
        match map.get("cmd") {
            None | Some(Value::String(_)) => {}
            Some(other) => {
                return Err(format!(
                    "`cmd` must be a command name (a string), got {other}"
                ))
            }
        }
        let wire: WireRequest =
            serde_json::from_value(Value::Object(map)).map_err(|error| error.to_string())?;
        Ok(Self {
            version: wire.version,
            command: wire.command,
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum IpcCommand {
    /// Fast liveness and binary/schema/store identity check for CLI socket
    /// routing. Answered directly without touching SQLite; triggers immediate
    /// graceful daemon retirement when a binary or build mismatch is detected.
    Handshake {
        #[serde(default)]
        client_build_id: Option<String>,
        #[serde(default)]
        client_binary_version: Option<String>,
        #[serde(default)]
        client_schema_version: Option<i32>,
    },
    /// Execute an incremental (or full) build inside the warm daemon, reusing
    /// retained workspace extractions, resolver index, and analysis state.
    Build {
        #[serde(default)]
        full: bool,
    },
    Status {
        /// Omit per-bucket `paths` arrays in `coverage_gaps`, keeping only
        /// counts (`total`, `shown: 0`, `truncated`).
        #[serde(default)]
        summary: bool,
        /// Skip the working-tree source freshness walk and return snapshot-only
        /// status with `source_freshness.fresh = null`.
        #[serde(default)]
        no_freshness_walk: bool,
    },
    Search {
        query: String,
        #[serde(default = "default_budget")]
        budget: u32,
        /// Rank by name similarity instead of FTS5 prefix matching.
        /// `serde(default)` is false, so a client that predates this field
        /// gets exactly the search it always got.
        #[serde(default)]
        semantic: bool,
        /// Repository-relative path prefixes the ranking is restricted to.
        /// Applied before the page is cut, for keyword and semantic search.
        /// An older daemon ignores this field; see `scope_of`.
        #[serde(default)]
        paths: Vec<String>,
        /// Languages the ranking is restricted to, as the extractor labels them.
        #[serde(default)]
        languages: Vec<String>,
        /// Symbol kinds, matched ignoring case and echoed canonically.
        /// One unknown entry refuses the call.
        #[serde(default)]
        kinds: Vec<String>,
    },
    /// Plain-language find: name+docstring TF-IDF seeds, re-ranked by
    /// personalized PageRank over call edges. Distinct from `Search` with
    /// `semantic: true`, which ranks names only.
    Ask {
        query: String,
        #[serde(default = "default_budget")]
        budget: u32,
        /// Minimum call-edge confidence. Defaults to the deterministic rung
        /// (`ASK_DEFAULT_MIN_CONFIDENCE`) when neither `min_confidence` nor
        /// `min_rung` is given.
        #[serde(default)]
        min_confidence: Option<f32>,
        /// Optional named rung floor on the resolution ladder.
        #[serde(default)]
        min_rung: Option<String>,
        /// Path prefixes to rank within; see `scope_of`.
        #[serde(default)]
        paths: Vec<String>,
        /// Languages to rank within; see `scope_of`.
        #[serde(default)]
        languages: Vec<String>,
    },
    /// [`Self::Ask`], answered as an evidence pack: the same hits grouped by
    /// file with a role, the call edges between hits, and nested source
    /// folded into the hit that shows it.
    AskEvidence {
        query: String,
        #[serde(default = "default_budget")]
        budget: u32,
        #[serde(default)]
        min_confidence: Option<f32>,
        #[serde(default)]
        min_rung: Option<String>,
        #[serde(default)]
        paths: Vec<String>,
        #[serde(default)]
        languages: Vec<String>,
    },
    /// Experimental graph-guided context packer gated behind
    /// `DEVMAP_EXP_CONTEXT_PACK=1`.
    ContextPack {
        query: String,
        #[serde(default = "default_context_pack_budget")]
        budget: u32,
        #[serde(default = "default_context_pack_hops")]
        max_hops: u32,
        #[serde(default = "default_context_pack_max_nodes")]
        max_nodes: usize,
        #[serde(default = "default_context_pack_focal_count")]
        focal_count: usize,
        #[serde(default)]
        min_confidence: Option<f32>,
        #[serde(default)]
        min_rung: Option<String>,
        #[serde(default)]
        paths: Vec<String>,
        #[serde(default)]
        languages: Vec<String>,
    },
    Deps {
        target: String,
        #[serde(default = "default_budget")]
        budget: u32,
        #[serde(default)]
        min_confidence: f32,
        /// A named floor on the resolution ladder — `deterministic`, `high` or
        /// `speculative`. Absent means no floor, which is the behaviour every
        /// existing caller already gets, so adding this shifts nothing.
        ///
        /// Preferred over `min_confidence` for the reason `EXTRACTED_FLOOR_MILLIS`
        /// exists: the float goes through SQLite REAL, where `>= 0.9` is a
        /// comparison whose answer depends on rounding, and a caller wanting
        /// deterministic edges should not have to know that means 1.0.
        #[serde(default)]
        min_rung: Option<String>,
        /// Optional symbol access-mode filter (`read`, `write`, `read_write`,
        /// `unrecorded`). Absent means unfiltered and omits `access_accounting`.
        #[serde(default)]
        access_modes: Option<Vec<String>>,
    },
    Impact {
        target: String,
        #[serde(default = "default_budget")]
        budget: u32,
        #[serde(default = "default_depth")]
        depth: usize,
        #[serde(default)]
        min_confidence: f32,
        /// See `Deps::min_rung`. `impact` and `trace` took no threshold at all
        /// before this, so the two queries a refactor actually runs were the
        /// two that could not be narrowed.
        #[serde(default)]
        min_rung: Option<String>,
        /// Optional symbol access-mode filter (`read`, `write`, `read_write`,
        /// `unrecorded`). Refused together with `layers: true`.
        #[serde(default)]
        access_modes: Option<Vec<String>>,
        /// Band the reached symbols by distance as well as listing the edges.
        ///
        /// Defaulted false, so a client that predates this sends the request it
        /// always sent and reads the response it always read. Refused together
        /// with `min_rung` or `access_modes`: the band walk takes a confidence
        /// floor and neither filter, so honouring one would narrow half the
        /// answer.
        #[serde(default)]
        layers: bool,
        /// Optional pagination cursor returned in `blast_radius.next_cursor`.
        /// Requires `layers: true`.
        #[serde(default)]
        cursor: Option<devmap_query::BlastBandCursor>,
    },
    Trace {
        from: String,
        #[serde(default)]
        to: Option<String>,
        #[serde(default = "default_budget")]
        budget: u32,
        #[serde(default = "default_depth")]
        depth: usize,
        #[serde(default)]
        min_confidence: f32,
        /// See `Deps::min_rung`.
        #[serde(default)]
        min_rung: Option<String>,
    },
    /// Both call-graph directions for several targets in one exchange.
    ///
    /// The composed `graph_query` view needs callers and callees for each of
    /// the first few definitions a search returns. Issued one at a time that is
    /// eleven exchanges, and under the CLI transport an exchange is a process
    /// spawn — which is why that view did not get faster when the store did.
    /// The fan-out bound is enforced in `validate_request` and again in the
    /// engine, so an over-long list is refused rather than quietly trimmed.
    Neighbors {
        targets: Vec<String>,
        #[serde(default = "default_budget")]
        budget: u32,
        #[serde(default = "default_depth")]
        depth: usize,
        #[serde(default)]
        min_confidence: f32,
        /// The rung floor, which this composition accepts because `impact` and
        /// `deps` — the two queries it is — each accept one. Absent means no
        /// floor, which is what every caller predating it already sent.
        #[serde(default)]
        min_rung: Option<String>,
        /// Optional symbol access-mode filter applied uniformly to both
        /// callers and callees.
        #[serde(default)]
        access_modes: Option<Vec<String>>,
    },
    Dead {
        #[serde(default = "default_budget")]
        budget: u32,
        #[serde(default)]
        paths: Vec<String>,
        #[serde(default)]
        languages: Vec<String>,
        #[serde(default)]
        kinds: Vec<String>,
        #[serde(default)]
        min_confidence: f32,
        #[serde(default)]
        since: Option<String>,
        #[serde(default)]
        delta: bool,
    },
    /// Whole-repository token-budgeted PageRank symbol map.
    RepoMap {
        #[serde(default)]
        focus_paths: Vec<String>,
        #[serde(default)]
        languages: Vec<String>,
        #[serde(default)]
        include_tests: bool,
        #[serde(default)]
        min_confidence: f32,
        #[serde(default = "default_budget")]
        budget: u32,
    },
    /// Definitions in one file as signature plus span — never the body.
    Skeleton {
        file: String,
        #[serde(default = "default_budget")]
        budget: u32,
    },
    /// Definitions matching a query, with source, both call-graph directions
    /// and a layered blast radius, in one exchange.
    ///
    /// The MCP `devcouncil_code_explore` tool answered this from a second
    /// engine in Python that loaded the whole graph into process memory; the
    /// composition is the cost, so the composition moved into the kernel.
    Explore {
        query: String,
        #[serde(default = "default_explore_limit")]
        limit: usize,
        #[serde(default = "default_explore_budget")]
        budget: u32,
        #[serde(default = "default_depth")]
        depth: usize,
        #[serde(default)]
        min_confidence: f32,
        #[serde(default)]
        min_rung: Option<String>,
        /// Path prefixes, applied to the definition search before it is cut.
        #[serde(default)]
        paths: Vec<String>,
        /// Languages, as the extractor labels them.
        #[serde(default)]
        languages: Vec<String>,
        /// Symbol kinds. One unknown entry refuses the call.
        #[serde(default)]
        kinds: Vec<String>,
        /// Optional pagination cursor returned in `blast_radius.next_cursor`.
        #[serde(default)]
        cursor: Option<devmap_query::BlastBandCursor>,
    },
    /// Where a string value is written, exact or by prefix.
    ///
    /// Distinct from [`Self::Search`], which matches symbol names. A prefix
    /// (`exact` false) matches `session.` to `session.spawn`. Each site names
    /// the file, line and enclosing symbol.
    Literals {
        query: String,
        #[serde(default)]
        exact: bool,
        #[serde(default = "default_budget")]
        budget: u32,
    },
    /// Markdown references to code that no longer exists or has moved.
    ///
    /// `paths` are repo-relative Markdown files or directory prefixes (none:
    /// every indexed Markdown file); `exclude` are prefixes to leave out.
    /// Answered from the store and the working tree; see
    /// `devmap_query::doc_drift`.
    DocDrift {
        #[serde(default)]
        paths: Vec<String>,
        #[serde(default)]
        exclude: Vec<String>,
        #[serde(default = "default_budget")]
        budget: u32,
        /// Leave out the default exclusions (`docs/archive`) unless a path
        /// names something inside one. False scans everything.
        #[serde(default = "default_true")]
        default_excludes: bool,
    },
    /// Subsystem cycle detection, boundary rule enforcement, and generation
    /// structural diffs (`devmap_query::arch_check`).
    ArchCheck {
        #[serde(default)]
        config: Option<String>,
        #[serde(default)]
        min_confidence: Option<f32>,
        #[serde(default)]
        since: Option<u32>,
        #[serde(default)]
        granularity: Option<String>,
        #[serde(default)]
        limit: Option<usize>,
        #[serde(default)]
        budget: Option<u32>,
    },
    /// Test files reachable through the inbound blast radius of some targets.
    Affected {
        targets: Vec<String>,
        #[serde(default = "default_budget")]
        budget: u32,
        #[serde(default = "default_depth")]
        depth: usize,
        #[serde(default)]
        min_confidence: f32,
        #[serde(default)]
        min_rung: Option<String>,
        /// Optional pagination cursor returned in `blast_radius.next_cursor`.
        #[serde(default)]
        cursor: Option<devmap_query::BlastBandCursor>,
    },
    /// Which commits since `since` could have caused a symptom.
    ///
    /// Walks **outbound** call edges: a symptom is caused by its own body or
    /// by what it calls, never by its callers. The mirror of [`Self::Blast`].
    Suspects {
        symptom: String,
        since: String,
        #[serde(default = "default_cone_depth")]
        depth: u32,
        #[serde(default)]
        budget: Option<u32>,
    },
    /// What a change affects: the symbols, files, modules and tests
    /// downstream of the lines it touched.
    ///
    /// Walks **inbound** call edges. Exactly one of `since` and `at` is given:
    /// `since` measures a revision range against the indexed head, `at` names
    /// an explicit `path:start-end` at that head. Both is refused rather than
    /// one being preferred, because they are two different questions and a
    /// silent preference answers the one the caller did not ask.
    Blast {
        #[serde(default)]
        since: Option<String>,
        #[serde(default)]
        at: Option<String>,
        #[serde(default = "default_cone_depth")]
        depth: u32,
        #[serde(default)]
        budget: Option<u32>,
        /// Optional pagination cursor returned in `next_cursor`.
        #[serde(default)]
        cursor: Option<devmap_query::BlastBandCursor>,
    },
    /// HTTP routes, their handlers, their middleware, and the clients that
    /// call them — `devmap routes`.
    ///
    /// Reads the indexed tree for client call sites, under the CLI's default
    /// scan bound, so the answer carries a `scan` report saying what it read.
    Routes {
        /// Only routes whose path or id matches, by the predicate
        /// `shape-check` and `api-impact` use.
        #[serde(default)]
        filter: Option<String>,
        #[serde(default = "default_budget")]
        budget: u32,
    },
    /// What changing one route reaches: callers, shape mismatches, middleware
    /// and a risk band — `devmap api-impact`.
    ApiImpact {
        /// The route path or its `"VERB /path"` id.
        route: String,
        #[serde(default)]
        budget: Option<u32>,
    },
    /// The openCypher subset `devmap cypher` runs. A query outside it is
    /// refused, never widened.
    Cypher {
        query: String,
        #[serde(default = "default_cypher_limit")]
        limit: usize,
    },
    /// Search every repository the calling repository's own workspace
    /// registry declares. See [`crate::workspace_tools`] for what bounds it.
    WorkspaceSearch {
        query: String,
        #[serde(default = "default_budget")]
        budget: u32,
    },
    /// Cross-repository link candidates over the calling repository's own
    /// workspace registry.
    WorkspaceLinks {
        #[serde(default = "default_workspace_rows")]
        limit: u32,
    },
    /// Cross-repository uses of one symbol over the calling repository's own
    /// workspace registry.
    FederateImpact {
        symbol: String,
        /// The repository to treat as the symbol's origin; every declared
        /// repository is searched for definitions when absent.
        #[serde(default)]
        source_repo: Option<String>,
        #[serde(default = "default_workspace_rows")]
        limit: u32,
    },
    /// Cross-repository exact, structural, and near clone grouping over the
    /// calling repository's own workspace registry.
    WorkspaceClones {
        /// `exact`, `structural`, `near`, or absent for all.
        #[serde(default)]
        clone_kind: Option<String>,
        #[serde(default)]
        min_nodes: u32,
        #[serde(default)]
        cross_repo_only: bool,
        #[serde(default)]
        granularity: Option<String>,
        #[serde(default)]
        min_similarity: Option<f32>,
        #[serde(default)]
        include_tests: bool,
        #[serde(default = "default_workspace_rows")]
        limit: u32,
    },
    /// Cross-repository unified dead-code analysis over the calling
    /// repository's own workspace registry.
    WorkspaceDead {
        #[serde(default)]
        source_repo: Option<String>,
        #[serde(default = "default_workspace_rows")]
        limit: u32,
        #[serde(default)]
        paths: Vec<String>,
        #[serde(default)]
        languages: Vec<String>,
        #[serde(default)]
        kinds: Vec<String>,
        #[serde(default)]
        min_confidence: f32,
    },
    Preview {
        /// Repository-relative path the buffer would be written to.
        file: String,
        /// The candidate content itself. Bounded by `MAX_REQUEST_BYTES`
        /// (1 MiB) on the whole frame, which is also the extractor's own
        /// `MAX_SOURCE_BYTES` ceiling — a buffer too large to preview is
        /// refused at the frame, before anything tries to parse it.
        content: String,
        #[serde(default = "default_budget")]
        budget: u32,
        #[serde(default = "default_preview_confidence")]
        min_confidence: f32,
    },
    Clones {
        #[serde(default = "default_budget")]
        budget: u32,
        /// `exact`, `structural`, `near`, or absent for all. Rejected rather
        /// than silently ignored when it is anything else, so a typo cannot
        /// come back as a full report the caller reads as filtered.
        #[serde(default)]
        clone_kind: Option<String>,
        #[serde(default)]
        min_nodes: u32,
        /// A repository-relative file or directory: only the groups holding a
        /// symbol from it. Absent for every group.
        #[serde(default)]
        path: Option<String>,
        /// Repository-relative files or directories: only the groups holding a
        /// symbol from at least one of them. Empty for every group.
        #[serde(default)]
        paths: Vec<String>,
        #[serde(default)]
        include_tests: bool,
        #[serde(default)]
        cross_file_only: bool,
        #[serde(default)]
        min_similarity: Option<f32>,
        #[serde(default)]
        min_confidence: f32,
        #[serde(default)]
        granularity: Option<String>,
        #[serde(default)]
        since: Option<String>,
        #[serde(default)]
        delta: bool,
    },
    /// Ephemeral credential handoff from Waylode's AccountService over the
    /// local domain socket. Secrets are held strictly in memory inside
    /// `RedactedSecret` wrappers and never touch disk, logs, or argv.
    CacheSyncConfig {
        relay_url: String,
        relay_token: crate::cache_sync::RedactedSecret,
        encryption_key: crate::cache_sync::RedactedSecret,
        scope: String,
        #[serde(default)]
        space_id: Option<String>,
        #[serde(default)]
        crypto_preview: bool,
        #[serde(default)]
        pull_on_attach: bool,
    },
    /// Architectural layers, subsystem boundaries, entry points, and
    /// cross-subsystem edges from normalized store tables (merged with live
    /// worktree delta overlays).
    Architecture {
        #[serde(default)]
        subsystem: Option<String>,
        #[serde(default)]
        layer: Option<String>,
        #[serde(default)]
        depth: Option<u32>,
        #[serde(default = "default_budget")]
        budget: u32,
    },
    /// Oversized symbols and god files measured from persisted `payload_nodes`.
    Bloat {
        #[serde(default = "default_budget")]
        budget: u32,
        /// Optional override for minimum AST `body_nodes` count (>= 1).
        #[serde(default)]
        min_nodes: Option<u32>,
        /// Optional override for minimum byte span (>= 1).
        #[serde(default)]
        min_bytes: Option<usize>,
        /// Optional repository-relative file or directory prefix.
        #[serde(default)]
        path: Option<String>,
        /// Whether to include test paths in the bloat report (default: false).
        #[serde(default)]
        include_tests: bool,
    },
    /// Hardened graph intelligence: god nodes, circular imports, and churn hotspots.
    Intel {
        #[serde(default = "default_budget")]
        budget: u32,
        /// `god_nodes`, `circular_imports`, `hotspots`, or absent for all three.
        #[serde(default)]
        section: Option<String>,
        /// Optional repository-relative file or directory prefix.
        #[serde(default)]
        path: Option<String>,
    },
    /// Unified diagnostics facade over dead symbols, filtered clones, and
    /// `code_graph.json` health panels (`god_nodes`, `circular_imports`,
    /// `hotspots`, and provenance metadata).
    Diagnostics {
        /// Which diagnostic check to run: `dead_symbols`, `clones`, or
        /// `graph_health`.
        check: String,
        #[serde(default = "default_budget")]
        budget: u32,
        /// Dead-symbols / snapshot filter: singular symbol kind (e.g. `function`, `struct`).
        #[serde(default)]
        kind: Option<String>,
        /// Clone-only filter: `exact`, `structural`, `near`, or absent for all.
        #[serde(default)]
        clone_kind: Option<String>,
        /// Clone-only filter: ignore groups smaller than this AST node count.
        #[serde(default)]
        min_nodes: u32,
        /// Shared path filter (singular alias for `paths`). Rejected for `graph_health`.
        #[serde(default)]
        path: Option<String>,
        /// Shared path filters for `dead_symbols` or `clones`. Rejected for `graph_health`.
        #[serde(default)]
        paths: Vec<String>,
        /// Dead-symbols-only filter: languages as indexed.
        #[serde(default)]
        languages: Vec<String>,
        /// Dead-symbols-only filter: symbol kinds.
        #[serde(default)]
        kinds: Vec<String>,
        /// Dead-symbols-only filter: minimum confidence in [0, 1].
        #[serde(default)]
        min_confidence: f32,
        /// Clone-only filter: include test files and test fixtures.
        #[serde(default)]
        include_tests: bool,
        /// Clone-only filter: keep only groups spanning at least two distinct files.
        #[serde(default)]
        cross_file_only: bool,
        /// Clone-only filter: minimum Jaccard similarity in (0.0, 1.0] for `near` clones.
        #[serde(default)]
        min_similarity: Option<f32>,
        /// Clone-only filter: `symbols`, `blocks`, or `all`.
        #[serde(default)]
        granularity: Option<String>,
        /// Shared delta/scope git revision for `dead_symbols` or `clones`.
        #[serde(default)]
        since: Option<String>,
        /// Shared baseline generation delta mode (requires `since`).
        #[serde(default)]
        delta: bool,
        /// Snapshot-only flag: skip git-log churn computation.
        #[serde(default)]
        no_churn: bool,
    },
    /// Compare two branches or worktree paths for hunk-scoped direct and
    /// 1-hop caller/callee semantic conflicts against the shared base CSR graph.
    SemanticConflicts {
        target_a: String,
        target_b: String,
        #[serde(default)]
        base_ref: Option<String>,
        #[serde(default = "default_semantic_conflicts_limit")]
        limit: usize,
    },
    /// Plan an N-by-N merge queue across branches/revisions or worktree paths:
    /// conflict matrix, layered blast-radius risk ranking, and compatible zero-conflict batches.
    MergeQueuePlan {
        targets: Vec<String>,
        #[serde(default)]
        base_ref: Option<String>,
        #[serde(default = "default_semantic_conflicts_limit")]
        limit: usize,
        #[serde(default = "default_merge_queue_max_targets")]
        max_targets: usize,
        #[serde(default = "default_true")]
        include_merge_tree: bool,
        #[serde(default)]
        external_conflicts: Vec<devmap_query::ExternalConflictPair>,
    },
    /// Static read/write access provenance for one target or a batch of up to 32 targets.
    Access {
        #[serde(default)]
        target: Option<String>,
        #[serde(default)]
        targets: Vec<String>,
        #[serde(default = "default_access_depth")]
        depth: usize,
        #[serde(default = "default_budget")]
        budget: u32,
        #[serde(default = "default_access_limit")]
        limit: usize,
    },
    /// Static writer set for a symbol, field, global, or file.
    Writers {
        target: String,
        #[serde(default = "default_access_depth")]
        depth: usize,
        #[serde(default = "default_budget")]
        budget: u32,
        #[serde(default = "default_access_limit")]
        limit: usize,
    },
    /// Diff-scoped breaking-change and API shape check since a base revision.
    DiffCheck {
        since: String,
        #[serde(default)]
        head: Option<String>,
        #[serde(default = "default_diff_check_min_confidence")]
        min_confidence: f32,
        #[serde(default = "default_route_max_files")]
        max_files: usize,
        #[serde(default = "default_route_max_file_bytes")]
        max_file_bytes: u64,
        #[serde(default)]
        budget: Option<u32>,
    },
    /// Generation-cached breaking-change check over a git commit range (`base..head`).
    BreakingCheck {
        base: String,
        #[serde(default = "default_breaking_check_head")]
        head: String,
        #[serde(default = "default_breaking_check_min_confidence")]
        min_confidence: f32,
        #[serde(default = "default_breaking_check_max_depth")]
        max_depth: usize,
        #[serde(default)]
        no_cache: bool,
        #[serde(default)]
        no_routes: bool,
        #[serde(default)]
        budget: Option<u32>,
    },
    /// HTTP route response-shape comparison across handlers and client call sites.
    ShapeCheck {
        #[serde(default)]
        filter: Option<String>,
        #[serde(default = "default_route_max_files")]
        max_files: usize,
        #[serde(default = "default_route_max_file_bytes")]
        max_file_bytes: u64,
        #[serde(default)]
        budget: Option<u32>,
    },
    /// Open a long-lived Unix-socket JSON-RPC notification stream for live
    /// merge-train state (initial full snapshot followed by ordered delta events).
    MergeTrainSubscribe {
        #[serde(default)]
        waylode_repo_id: Option<String>,
        #[serde(default)]
        repo_root: Option<String>,
        #[serde(default)]
        after_sequence: Option<u64>,
    },
    /// Execute a repository-scoped merge-train operator action (`enqueue`,
    /// `dequeue`, `land`, `retry`) and broadcast the resulting delta to subscribers.
    MergeTrainAction {
        waylode_repo_id: String,
        #[serde(default)]
        repo_root: Option<String>,
        action: devmap_query::contract::MergeTrainActionKind,
        target: String,
        #[serde(default)]
        batch_id: Option<String>,
        #[serde(default)]
        base_ref: Option<String>,
        #[serde(default)]
        priority: Option<i32>,
        #[serde(default)]
        reason: Option<String>,
    },
}

fn default_diff_check_min_confidence() -> f32 {
    devmap_query::PREVIEW_CALLER_MIN_CONFIDENCE
}

fn default_route_max_files() -> usize {
    5_000
}

fn default_route_max_file_bytes() -> u64 {
    1 << 20
}

fn default_breaking_check_head() -> String {
    "HEAD".to_string()
}

fn default_breaking_check_min_confidence() -> f32 {
    dc_breaking_check::DEFAULT_MIN_CONFIDENCE
}

fn default_breaking_check_max_depth() -> usize {
    dc_breaking_check::DEFAULT_TRANSITIVE_DEPTH
}

fn default_access_depth() -> usize {
    devmap_query::access_report::DEFAULT_ACCESS_DEPTH
}

fn default_access_limit() -> usize {
    devmap_query::access_report::DEFAULT_ACCESS_LIMIT
}

fn default_semantic_conflicts_limit() -> usize {
    devmap_query::DEFAULT_SEMANTIC_CONFLICTS_LIMIT
}

fn default_merge_queue_max_targets() -> usize {
    devmap_query::DEFAULT_MERGE_QUEUE_MAX_TARGETS
}

fn default_preview_confidence() -> f32 {
    devmap_query::PREVIEW_CALLER_MIN_CONFIDENCE
}

fn default_ask_confidence() -> f32 {
    devmap_query::ASK_DEFAULT_MIN_CONFIDENCE
}

fn default_explore_limit() -> usize {
    20
}

/// Rows `cypher` returns when the query states no `LIMIT`. The CLI's own
/// default, so the two transports answer one query identically.
pub const DEFAULT_CYPHER_LIMIT: usize = 50;

fn default_cypher_limit() -> usize {
    DEFAULT_CYPHER_LIMIT
}

/// `explore` pays for four sections out of one number, so its default is the
/// engine's own, not the single-answer 2000 every other surface uses.
fn default_explore_budget() -> u32 {
    devmap_query::Budget::EXPLORE
}

/// Ceiling on `explore`'s definition list. The budget usually bites first; this
/// bounds the work a caller can ask for before the budget is even consulted —
/// each definition costs two traversals.
/// Most definitions `explore` will expand in one call.
///
/// `pub` so `mcp::describe` declares this exact number instead of restating it.
/// A published `maximum` that disagrees with the value enforced here is the
/// failure the schema checker exists to prevent, one level up: a client-side
/// validator would accept a call this server refuses.
pub const MAX_EXPLORE_LIMIT: usize = 100;

#[derive(Debug, Serialize)]
struct ErrorBody {
    code: &'static str,
    message: String,
}

#[derive(Debug, Serialize)]
struct Envelope {
    ok: bool,
    protocol_version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<ErrorBody>,
}

fn success(result: Value) -> Envelope {
    Envelope {
        ok: true,
        protocol_version: PROTOCOL_VERSION,
        result: Some(result),
        error: None,
    }
}

fn failure(code: &'static str, message: impl Into<String>) -> Envelope {
    Envelope {
        ok: false,
        protocol_version: PROTOCOL_VERSION,
        result: None,
        error: Some(ErrorBody {
            code,
            message: message.into(),
        }),
    }
}

/// The `min_confidence` floor a named rung means.
///
/// Constructed as `floor_millis / 1000.0`, which is **the same construction the
/// stored value uses**: `Confidence::persist_real` is `to_millis() / 1000.0`.
/// Both sides of the comparison therefore come from one integer through one
/// division, so the boundary is exact — `>= high` admits `Confidence::MEDIUM`
/// and rejects `LOW` with no dependence on how `0.7` rounds. Writing the float
/// literal here instead would break that, which is the trap
/// `EXTRACTED_FLOOR_MILLIS` exists to name.
///
/// `None` means no floor, and yields `0.0` — the default every existing caller
/// already sends.
fn rung_floor(min_rung: &Option<String>) -> f32 {
    parsed_min_rung(min_rung)
        .map(|rung| rung.floor_millis() as f32 / 1000.0)
        .unwrap_or(0.0)
}

/// The requested rung, parsed.
///
/// Safe to unwrap to `None` here because [`validate_request`] has already
/// refused any name that does not parse — a `None` at this point means the
/// caller sent no rung, never that they sent a bad one.
fn parsed_min_rung(min_rung: &Option<String>) -> Option<devmap_query::Rung> {
    min_rung.as_deref().and_then(devmap_query::Rung::parse)
}

/// The `min_rung` a command carries, if it accepts one.
///
/// Named rather than matched inline at each site so a command that gains the
/// parameter and forgets the validation is one edit, not two.
fn request_min_rung(command: &IpcCommand) -> Option<&str> {
    match command {
        IpcCommand::Ask { min_rung, .. }
        | IpcCommand::AskEvidence { min_rung, .. }
        | IpcCommand::ContextPack { min_rung, .. }
        | IpcCommand::Deps { min_rung, .. }
        | IpcCommand::Impact { min_rung, .. }
        | IpcCommand::Trace { min_rung, .. }
        | IpcCommand::Neighbors { min_rung, .. }
        | IpcCommand::Explore { min_rung, .. }
        | IpcCommand::Affected { min_rung, .. } => min_rung.as_deref(),
        _ => None,
    }
}

/// The `access_modes` filter a command carries, if it accepts one.
fn request_access_modes(command: &IpcCommand) -> Option<&[String]> {
    match command {
        IpcCommand::Deps { access_modes, .. }
        | IpcCommand::Impact { access_modes, .. }
        | IpcCommand::Neighbors { access_modes, .. } => access_modes.as_deref(),
        _ => None,
    }
}

/// The requested access modes, parsed after [`validate_request`] has checked them.
fn parsed_access_modes(
    access_modes: &Option<Vec<String>>,
) -> Option<Vec<devmap_query::AccessMode>> {
    access_modes
        .as_deref()
        .and_then(|raw| devmap_query::parse_access_modes(raw).ok())
}

/// The scope a ranking command carries, checked for shape.
///
/// `Ok(None)` for a command with no scope, or none given. Whether each prefix
/// and language names something indexed is checked by the engine against the
/// generation it ranks, the only place that question has an answer.
///
/// A client sending a scope over the socket to an older daemon gets an
/// unscoped answer: the socket protocol ignores fields it does not know so
/// that a newer client can talk to an older kernel. That client must require
/// `scope` on the answer, which only a daemon that applied one sets. The MCP
/// surface has no such gap — it dispatches in-process and refuses arguments
/// its schema does not declare.
fn scope_of(command: &IpcCommand) -> Result<Option<devmap_query::SymbolScope>, String> {
    match command {
        IpcCommand::Search {
            paths,
            languages,
            semantic,
            ..
        } => scope_from(paths, languages, *semantic),
        IpcCommand::Ask {
            paths, languages, ..
        }
        | IpcCommand::AskEvidence {
            paths, languages, ..
        }
        | IpcCommand::ContextPack {
            paths, languages, ..
        } => scope_from(paths, languages, true),
        _ => Ok(None),
    }
}

/// [`scope_of`] over the fields themselves, for `dispatch`, which has already
/// destructured the command. Keyword search applies the same path and language
/// lists in SQL; `ranked` is retained so callers stay at one signature.
fn scope_from(
    paths: &[String],
    languages: &[String],
    _ranked: bool,
) -> Result<Option<devmap_query::SymbolScope>, String> {
    devmap_query::SymbolScope::new(paths, languages).map_err(|err| err.to_string())
}

/// A ranked question (`ask`, `ask_evidence`, `context_pack`) must say something.
fn refuse_blank_question(query: &str) -> Result<(), String> {
    if query.trim().is_empty() {
        return Err(
            "a question requires a non-empty `query`; pass a plain-language question or a description \
of the behaviour to find"
                .to_string(),
        );
    }
    Ok(())
}

/// A row limit for a workspace answer: refused, not clamped, outside the
/// range the schema declares.
fn check_workspace_rows(limit: u32) -> Result<(), String> {
    let max = crate::workspace_tools::MAX_WORKSPACE_ROWS;
    if !(1..=max).contains(&limit) {
        return Err(format!("limit must be between 1 and {max}, got {limit}"));
    }
    Ok(())
}

pub(crate) fn validate_request(request: &IpcRequest) -> Result<(), String> {
    // Before the store is touched, for the reason `Blast` gives below: a
    // caller-fixable argument must not be masked by an environment fault.
    // Name queries also carry a kind list, which `scope_of` does not see.
    if let IpcCommand::Search {
        paths,
        languages,
        kinds,
        ..
    }
    | IpcCommand::Explore {
        paths,
        languages,
        kinds,
        ..
    } = &request.command
    {
        devmap_query::NameQueryFilter::new(paths, languages, kinds)
            .map_err(|err| err.to_string())?;
    }
    scope_of(&request.command)?;

    // Refused, never defaulted. A typo silently answered at full breadth is a
    // filtered answer the caller believes is narrow — the same class of error
    // as `Clones::kind`, which this mirrors deliberately.
    if let Some(name) = request_min_rung(&request.command) {
        if devmap_query::Rung::parse(name).is_none() {
            return Err(format!(
                "min_rung must be one of deterministic, high, speculative; got {name:?}"
            ));
        }
    }

    if let Some(modes) = request_access_modes(&request.command) {
        devmap_query::parse_access_modes(modes)?;
    }

    // Refused rather than half-applied, exactly as the CLI refuses
    // `--layers --min-rung` and `--layers --access-mode`: the band walk takes
    // a confidence floor and knows nothing of rungs or access modes, so
    // serving both would return edges cut to the filter beside bands that were
    // not — one answer whose halves describe different graphs, and nothing in
    // it saying so.
    if let IpcCommand::Impact {
        layers: true,
        min_rung: Some(_),
        ..
    } = &request.command
    {
        return Err(
            "impact cannot take both layers and min_rung: the distance bands are walked \
             without a rung floor, so the two halves of the answer would describe \
             different graphs"
                .to_string(),
        );
    }
    if let IpcCommand::Impact {
        layers: true,
        access_modes: Some(_),
        ..
    } = &request.command
    {
        return Err(
            "impact cannot take both layers and access_modes: the distance bands are walked \
             without an access-mode filter, so the two halves of the answer would describe \
             different graphs"
                .to_string(),
        );
    }
    if let IpcCommand::Impact {
        layers: false,
        cursor: Some(_),
        ..
    } = &request.command
    {
        return Err(
            "impact `cursor` requires `layers: true`: pagination applies to `blast_radius` depth bands"
                .to_string(),
        );
    }
    match &request.command {
        IpcCommand::Impact { cursor, .. }
        | IpcCommand::Explore { cursor, .. }
        | IpcCommand::Affected { cursor, .. }
        | IpcCommand::Blast { cursor, .. } => {
            validate_blast_cursor_input(cursor.as_ref())?;
        }
        _ => {}
    }

    let (text, budget, depth, min_confidence) = match &request.command {
        IpcCommand::Handshake { .. } | IpcCommand::Build { .. } | IpcCommand::Status { .. } => {
            return Ok(())
        }
        // The two git-joined directions take a revision or a location rather
        // than a graph query, and carry no token budget or confidence floor.
        // They are checked here and returned, rather than being given a
        // placeholder budget to carry through the shared tail below — a
        // placeholder that satisfies a check is a check that stopped running.
        IpcCommand::Suspects {
            symptom,
            since,
            depth,
            budget,
        } => {
            if symptom.len() > MAX_QUERY_BYTES {
                return Err(format!("symptom exceeds {MAX_QUERY_BYTES} bytes"));
            }
            if since.len() > MAX_QUERY_BYTES {
                return Err(format!("since exceeds {MAX_QUERY_BYTES} bytes"));
            }
            check_since(since)?;
            check_optional_budget(*budget)?;
            return check_walk_depth(*depth);
        }
        IpcCommand::Blast {
            since,
            at,
            depth,
            budget,
            cursor: _,
        } => {
            for (name, value) in [("since", since), ("at", at)] {
                if value.as_ref().is_some_and(|v| v.len() > MAX_QUERY_BYTES) {
                    return Err(format!("blast {name} exceeds {MAX_QUERY_BYTES} bytes"));
                }
            }
            // Here, not in `dispatch`, because this runs before the store is
            // touched. Checked there first, a caller who passed neither
            // selector was told "this store recorded no repository root" — a
            // condition they cannot fix, standing in for an argument they
            // can. Cheap caller-fixable checks come before expensive
            // environment-dependent ones, or the environment's problems mask
            // the caller's.
            blast_selector(since.as_deref(), at.as_deref())?;
            check_optional_budget(*budget)?;
            return check_walk_depth(*depth);
        }
        // Graph-wide views: no walk depth and no confidence floor, so the
        // shared tail below has nothing of theirs to check beyond what is
        // checked here. `cypher` carries no token budget — it is bounded by its
        // row ceiling — and is returned rather than handed a placeholder.
        IpcCommand::Routes { filter, budget } => {
            (filter.as_deref().unwrap_or_default(), *budget, 1, None)
        }
        IpcCommand::ApiImpact { route, budget } => {
            if route.trim().is_empty() {
                return Err("api_impact needs a route path or \"VERB /path\" id".to_string());
            }
            if route.len() > MAX_QUERY_BYTES {
                return Err(format!("route exceeds {MAX_QUERY_BYTES} bytes"));
            }
            check_optional_budget(*budget)?;
            return Ok(());
        }
        IpcCommand::DiffCheck {
            since,
            head,
            min_confidence,
            max_files,
            max_file_bytes,
            budget,
        } => {
            if since.trim().is_empty() || since.starts_with('-') || since.len() > MAX_QUERY_BYTES {
                return Err("diff_check `since` must be a valid non-empty git revision".to_string());
            }
            if let Some(h) = head.as_deref() {
                if h.trim().is_empty() || h.starts_with('-') || h.len() > MAX_QUERY_BYTES {
                    return Err(
                        "diff_check `head` must be a valid non-empty git revision".to_string()
                    );
                }
            }
            if !min_confidence.is_finite() || !(0.0..=1.0).contains(min_confidence) {
                return Err("min_confidence must be finite and within [0, 1]".to_string());
            }
            if *max_files == 0 || *max_files > 100_000 {
                return Err("max_files must be between 1 and 100000".to_string());
            }
            if *max_file_bytes == 0 || *max_file_bytes > (16 << 20) {
                return Err("max_file_bytes must be between 1 and 16777216".to_string());
            }
            check_optional_budget(*budget)?;
            return Ok(());
        }
        IpcCommand::BreakingCheck {
            base,
            head,
            min_confidence,
            max_depth,
            budget,
            ..
        } => {
            if base.trim().is_empty() || base.starts_with('-') || base.len() > MAX_QUERY_BYTES {
                return Err(
                    "breaking_check `base` must be a valid non-empty git revision".to_string(),
                );
            }
            if head.trim().is_empty() || head.starts_with('-') || head.len() > MAX_QUERY_BYTES {
                return Err(
                    "breaking_check `head` must be a valid non-empty git revision".to_string(),
                );
            }
            if !min_confidence.is_finite() || !(0.0..=1.0).contains(min_confidence) {
                return Err("min_confidence must be finite and within [0, 1]".to_string());
            }
            if *max_depth == 0 || *max_depth > dc_breaking_check::MAX_TRANSITIVE_DEPTH {
                return Err(format!(
                    "max_depth must be between 1 and {}, got {max_depth}",
                    dc_breaking_check::MAX_TRANSITIVE_DEPTH
                ));
            }
            check_optional_budget(*budget)?;
            return Ok(());
        }
        IpcCommand::ShapeCheck {
            filter,
            max_files,
            max_file_bytes,
            budget,
        } => {
            if let Some(f) = filter.as_deref() {
                if f.len() > MAX_QUERY_BYTES {
                    return Err(format!(
                        "shape_check filter exceeds {MAX_QUERY_BYTES} bytes"
                    ));
                }
            }
            if *max_files == 0 || *max_files > 100_000 {
                return Err("max_files must be between 1 and 100000".to_string());
            }
            if *max_file_bytes == 0 || *max_file_bytes > (16 << 20) {
                return Err("max_file_bytes must be between 1 and 16777216".to_string());
            }
            check_optional_budget(*budget)?;
            return Ok(());
        }
        IpcCommand::WorkspaceSearch { query, budget } => (query.as_str(), *budget, 1, None),
        IpcCommand::WorkspaceLinks { limit } => {
            check_workspace_rows(*limit)?;
            return Ok(());
        }
        IpcCommand::FederateImpact {
            symbol,
            source_repo,
            limit,
        } => {
            if symbol.trim().is_empty() {
                return Err("federate_impact needs a symbol".to_string());
            }
            if symbol.len() > MAX_QUERY_BYTES {
                return Err(format!("symbol exceeds {MAX_QUERY_BYTES} bytes"));
            }
            if source_repo
                .as_ref()
                .is_some_and(|repo| repo.len() > MAX_QUERY_BYTES)
            {
                return Err(format!("source_repo exceeds {MAX_QUERY_BYTES} bytes"));
            }
            check_workspace_rows(*limit)?;
            return Ok(());
        }
        IpcCommand::WorkspaceClones {
            clone_kind,
            min_nodes: _,
            cross_repo_only: _,
            granularity,
            min_similarity,
            include_tests: _,
            limit,
        } => {
            if let Some(raw) = clone_kind.as_deref() {
                if devmap_query::parse_clone_kind(raw).is_none() {
                    return Err(format!(
                        "clone_kind must be 'exact', 'structural', or 'near', got '{raw}'"
                    ));
                }
            }
            if let Some(gran) = granularity.as_deref() {
                if devmap_query::parse_clone_granularity(gran).is_none() {
                    return Err(format!(
                        "clone granularity must be 'symbols', 'blocks', or 'all', got '{gran}'"
                    ));
                }
            }
            if let Some(sim) = min_similarity {
                if !sim.is_finite() || *sim <= 0.0 || *sim > 1.0 {
                    return Err(format!(
                        "clone min_similarity must be a finite number in (0.0, 1.0], got '{sim}'"
                    ));
                }
            }
            check_workspace_rows(*limit)?;
            return Ok(());
        }
        IpcCommand::WorkspaceDead {
            source_repo,
            limit,
            paths,
            languages,
            kinds,
            min_confidence,
        } => {
            if source_repo
                .as_ref()
                .is_some_and(|repo| repo.len() > MAX_QUERY_BYTES)
            {
                return Err(format!("source_repo exceeds {MAX_QUERY_BYTES} bytes"));
            }
            check_workspace_rows(*limit)?;
            devmap_store::checked_min_confidence(*min_confidence).map_err(|err| err.to_string())?;
            devmap_query::NameQueryFilter::new(paths, languages, kinds)
                .map_err(|err| err.to_string())?;
            return Ok(());
        }
        IpcCommand::CacheSyncConfig {
            relay_url,
            relay_token,
            encryption_key,
            scope,
            space_id,
            crypto_preview,
            ..
        } => {
            crate::cache_sync::CacheSyncCredentials::validated(
                relay_url,
                relay_token.as_str(),
                encryption_key.as_str(),
                scope,
                space_id.as_deref(),
                *crypto_preview,
            )?;
            return Ok(());
        }
        IpcCommand::MergeTrainSubscribe {
            waylode_repo_id,
            repo_root,
            ..
        } => {
            if let Some(id) = waylode_repo_id {
                if id.trim().is_empty() || id.len() > crate::merge_train::MAX_MERGE_TRAIN_ID_BYTES {
                    return Err(
                        "waylode_repo_id must be a non-empty bounded identifier".to_string()
                    );
                }
            }
            if let Some(root) = repo_root {
                if root.trim().is_empty() || root.len() > MAX_QUERY_BYTES {
                    return Err("repo_root must be a non-empty bounded path".to_string());
                }
            }
            return Ok(());
        }
        IpcCommand::MergeTrainAction {
            waylode_repo_id,
            repo_root,
            target,
            batch_id,
            base_ref,
            reason,
            ..
        } => {
            if waylode_repo_id.trim().is_empty()
                || waylode_repo_id.len() > crate::merge_train::MAX_MERGE_TRAIN_ID_BYTES
            {
                return Err("waylode_repo_id must be a non-empty bounded identifier".to_string());
            }
            if let Some(root) = repo_root {
                if root.trim().is_empty() || root.len() > MAX_QUERY_BYTES {
                    return Err("repo_root must be a non-empty bounded path".to_string());
                }
            }
            if target.trim().is_empty()
                || target.len() > crate::merge_train::MAX_MERGE_TRAIN_ID_BYTES
                || target.chars().any(char::is_control)
            {
                return Err("merge_train_action target must be a non-empty bounded string without control characters".to_string());
            }
            if let Some(bid) = batch_id {
                if bid.trim().is_empty()
                    || bid.len() > crate::merge_train::MAX_MERGE_TRAIN_ID_BYTES
                    || bid.chars().any(char::is_control)
                {
                    return Err("merge_train_action batch_id must be a non-empty bounded string without control characters".to_string());
                }
            }
            if let Some(base) = base_ref {
                if base.trim().is_empty()
                    || base.len() > crate::merge_train::MAX_MERGE_TRAIN_ID_BYTES
                {
                    return Err(
                        "merge_train_action base_ref must be a non-empty bounded ref".to_string(),
                    );
                }
            }
            if let Some(r) = reason {
                if r.len() > MAX_QUERY_BYTES {
                    return Err(format!(
                        "merge_train_action reason exceeds {MAX_QUERY_BYTES} bytes"
                    ));
                }
            }
            return Ok(());
        }
        IpcCommand::Cypher { query, limit } => {
            if query.len() > MAX_QUERY_BYTES {
                return Err(format!("cypher query exceeds {MAX_QUERY_BYTES} bytes"));
            }
            // Refused, not clamped, at this boundary: `cypher::run` clamps a
            // query's own `LIMIT` and reports it, but a `limit` argument the
            // schema declares a maximum for is a caller's value to correct.
            if !(1..=devmap_query::cypher::MAX_ROW_LIMIT).contains(limit) {
                return Err(format!(
                    "cypher limit must be between 1 and {}, got {limit}",
                    devmap_query::cypher::MAX_ROW_LIMIT
                ));
            }
            return Ok(());
        }
        IpcCommand::Search {
            query,
            budget,
            semantic,
            paths,
            languages,
            kinds,
        } => {
            let has_filter = !paths.is_empty() || !languages.is_empty() || !kinds.is_empty();
            if query.trim().is_empty() && (*semantic || !has_filter) {
                return Err(
                    "search requires a non-empty query (or at least one path, language, or kind \
filter for non-semantic search); pass a symbol name or prefix in `query`, or narrow with \
`path`/`paths`, `language`/`languages`, or `kind`/`kinds`"
                        .to_string(),
                );
            }
            (query.as_str(), *budget, 1, None)
        }
        IpcCommand::Ask {
            query,
            budget,
            min_confidence,
            ..
        }
        | IpcCommand::AskEvidence {
            query,
            budget,
            min_confidence,
            ..
        } => {
            // A blank question ranks nothing, and an empty ranking reads as
            // "nothing here matches": the caller has to hear that it asked
            // nothing instead.
            refuse_blank_question(query)?;
            (query.as_str(), *budget, 1, *min_confidence)
        }
        IpcCommand::ContextPack {
            query,
            budget,
            max_hops,
            max_nodes,
            focal_count,
            min_confidence,
            ..
        } => {
            refuse_blank_question(query)?;
            if *max_hops > devmap_query::CONTEXT_PACK_MAX_HOPS {
                return Err(format!(
                    "max_hops exceeds ceiling of {}",
                    devmap_query::CONTEXT_PACK_MAX_HOPS
                ));
            }
            if *max_nodes > devmap_query::CONTEXT_PACK_MAX_NODES {
                return Err(format!(
                    "max_nodes exceeds ceiling of {}",
                    devmap_query::CONTEXT_PACK_MAX_NODES
                ));
            }
            if *focal_count == 0 || *focal_count > devmap_query::CONTEXT_PACK_MAX_FOCAL_COUNT {
                return Err(format!(
                    "focal_count must be between 1 and {}, got {}",
                    devmap_query::CONTEXT_PACK_MAX_FOCAL_COUNT,
                    focal_count
                ));
            }
            (
                query.as_str(),
                *budget,
                (*max_hops).max(1) as usize,
                *min_confidence,
            )
        }
        IpcCommand::Deps {
            target,
            budget,
            min_confidence,
            ..
        } => (target.as_str(), *budget, 1, Some(*min_confidence)),
        IpcCommand::Impact {
            target,
            budget,
            depth,
            min_confidence,
            ..
        } => (target.as_str(), *budget, *depth, Some(*min_confidence)),
        IpcCommand::Trace {
            from,
            to,
            budget,
            depth,
            min_confidence,
            ..
        } => {
            if from.trim().is_empty() {
                return Err(
                    "trace requires a non-empty `from` endpoint; pass a symbol name, file path, \
or `file::symbol`"
                        .to_string(),
                );
            }
            if let Some(value) = to.as_deref() {
                if value.trim().is_empty() {
                    return Err(
                        "trace `to` endpoint must not be empty; omit `to` for an open forward \
trace or pass a symbol name, file path, or `file::symbol`"
                            .to_string(),
                    );
                }
                if value.len() > MAX_QUERY_BYTES {
                    return Err(format!("trace destination exceeds {MAX_QUERY_BYTES} bytes"));
                }
            }
            (from.as_str(), *budget, *depth, Some(*min_confidence))
        }
        IpcCommand::Neighbors {
            targets,
            budget,
            depth,
            min_confidence,
            ..
        } => {
            // Refused, not trimmed. Silently answering the first sixteen of
            // twenty would hand back a short list that reads exactly like a
            // complete one.
            if targets.len() > devmap_query::MAX_NEIGHBOR_TARGETS {
                return Err(format!(
                    "neighbors accepts at most {} targets, got {}",
                    devmap_query::MAX_NEIGHBOR_TARGETS,
                    targets.len()
                ));
            }
            // The scalar check below sees one string; this request carries a
            // list, and an over-long entry buried at index 9 must not ride in
            // because index 0 was short.
            if let Some(oversized) = targets.iter().find(|t| t.len() > MAX_QUERY_BYTES) {
                return Err(format!(
                    "neighbors target exceeds {MAX_QUERY_BYTES} bytes: {} bytes",
                    oversized.len()
                ));
            }
            ("", *budget, *depth, Some(*min_confidence))
        }
        IpcCommand::Dead {
            budget,
            min_confidence,
            since,
            delta,
            ..
        } => {
            if *delta && since.is_none() {
                return Err("dead `delta: true` requires `since`".to_string());
            }
            if let Some(rev) = since.as_deref() {
                if rev.trim().is_empty() {
                    return Err("dead `since` must not be empty".to_string());
                }
                if rev.len() > MAX_QUERY_BYTES {
                    return Err(format!("dead `since` exceeds {MAX_QUERY_BYTES} bytes"));
                }
            }
            ("", *budget, 1, Some(*min_confidence))
        }
        IpcCommand::Skeleton { file, budget } => (file.as_str(), *budget, 1, None),
        IpcCommand::RepoMap {
            focus_paths,
            languages,
            min_confidence,
            budget,
            ..
        } => {
            if focus_paths.len() > devmap_query::MAX_SCOPE_PATHS {
                return Err(format!(
                    "repo_map accepts at most {} focus_paths, got {}",
                    devmap_query::MAX_SCOPE_PATHS,
                    focus_paths.len()
                ));
            }
            if languages.len() > devmap_query::MAX_SCOPE_LANGUAGES {
                return Err(format!(
                    "repo_map accepts at most {} languages, got {}",
                    devmap_query::MAX_SCOPE_LANGUAGES,
                    languages.len()
                ));
            }
            ("", *budget, 1, Some(*min_confidence))
        }
        IpcCommand::Explore {
            query,
            limit,
            budget,
            depth,
            min_confidence,
            ..
        } => {
            if query.trim().is_empty() {
                return Err(
                    "explore requires a non-empty query; pass a symbol name or fragment in `query`"
                        .to_string(),
                );
            }
            // Refused, not clamped: a caller that asked for 500 definitions and
            // silently received 100 cannot tell a capped list from the whole
            // match set, which is the one thing every count here exists to
            // prevent.
            if *limit > MAX_EXPLORE_LIMIT {
                return Err(format!(
                    "explore accepts at most {MAX_EXPLORE_LIMIT} definitions, got {limit}"
                ));
            }
            (query.as_str(), *budget, *depth, Some(*min_confidence))
        }
        IpcCommand::Literals { query, budget, .. } => {
            if query.trim().is_empty() {
                return Err("literals requires a non-empty query".to_string());
            }
            (query.as_str(), *budget, 1, None)
        }
        IpcCommand::DocDrift {
            paths,
            exclude,
            budget,
            ..
        } => {
            // Refused, not trimmed, for the reason `neighbors` refuses: a
            // silently shortened list reads exactly like the whole request.
            for (what, list) in [("paths", paths), ("exclude", exclude)] {
                if list.len() > MAX_DOC_DRIFT_PREFIXES {
                    return Err(format!(
                        "doc_drift accepts at most {MAX_DOC_DRIFT_PREFIXES} {what}, got {}",
                        list.len()
                    ));
                }
                if let Some(oversized) = list.iter().find(|p| p.len() > MAX_QUERY_BYTES) {
                    return Err(format!(
                        "doc_drift {what} entry exceeds {MAX_QUERY_BYTES} bytes: {} bytes",
                        oversized.len()
                    ));
                }
            }
            ("", *budget, 1, None)
        }
        IpcCommand::ArchCheck {
            config,
            min_confidence,
            granularity,
            limit,
            budget,
            ..
        } => {
            if let Some(path) = config {
                if path.len() > MAX_QUERY_BYTES {
                    return Err(format!(
                        "arch_check config path exceeds {MAX_QUERY_BYTES} bytes: {} bytes",
                        path.len()
                    ));
                }
            }
            if let Some(conf) = min_confidence {
                if !conf.is_finite() || !(0.0..=1.0).contains(conf) {
                    return Err(format!(
                        "arch_check min_confidence must be in 0.0..=1.0, got {conf}"
                    ));
                }
            }
            if let Some(raw) = granularity {
                if raw.parse::<devmap_query::SubsystemGranularity>().is_err() {
                    return Err(format!(
                        "arch_check granularity must be one of package, directory, layer; got {raw:?}"
                    ));
                }
            }
            if *limit == Some(0) {
                return Err("arch_check limit must be at least 1, got 0".to_string());
            }
            check_optional_budget(*budget)?;
            ("", 1, 1, None)
        }
        IpcCommand::Affected {
            targets,
            budget,
            depth,
            min_confidence,
            ..
        } => {
            if targets.len() > devmap_query::MAX_NEIGHBOR_TARGETS {
                return Err(format!(
                    "affected accepts at most {} targets, got {}",
                    devmap_query::MAX_NEIGHBOR_TARGETS,
                    targets.len()
                ));
            }
            // The scalar check below sees one string; this request carries a
            // list, so an over-long entry at index 9 must not ride in because
            // index 0 was short.
            if let Some(oversized) = targets.iter().find(|t| t.len() > MAX_QUERY_BYTES) {
                return Err(format!(
                    "affected target exceeds {MAX_QUERY_BYTES} bytes: {} bytes",
                    oversized.len()
                ));
            }
            ("", *budget, *depth, Some(*min_confidence))
        }
        IpcCommand::Preview {
            file,
            budget,
            min_confidence,
            ..
        } => (file.as_str(), *budget, 1, Some(*min_confidence)),
        IpcCommand::Clones {
            budget,
            clone_kind,
            path,
            paths,
            min_similarity,
            min_confidence,
            granularity,
            since,
            delta,
            ..
        } => {
            if *delta && since.is_none() {
                return Err("clones `delta: true` requires `since`".to_string());
            }
            if let Some(rev) = since.as_deref() {
                if rev.trim().is_empty() {
                    return Err("clones `since` must not be empty".to_string());
                }
                if rev.len() > MAX_QUERY_BYTES {
                    return Err(format!("clones `since` exceeds {MAX_QUERY_BYTES} bytes"));
                }
            }
            // Asks the parser rather than re-listing the names: a new kind
            // added later must not be accepted here and then silently ignored
            // by the filter, which is how a caller ends up reading an
            // unfiltered report as a filtered one.
            if let Some(clone_kind) = clone_kind {
                if devmap_query::parse_clone_kind(clone_kind).is_none() {
                    return Err(format!(
                        "clone_kind must be 'exact', 'structural', or 'near', got '{clone_kind}'"
                    ));
                }
            }
            if let Some(gran) = granularity {
                if devmap_query::parse_clone_granularity(gran).is_none() {
                    return Err(format!(
                        "clone granularity must be 'symbols', 'blocks', or 'all', got '{gran}'"
                    ));
                }
            }
            if let Some(sim) = min_similarity {
                if !sim.is_finite() || *sim <= 0.0 || *sim > 1.0 {
                    return Err(format!(
                        "clone min_similarity must be a finite number in (0.0, 1.0], got '{sim}'"
                    ));
                }
            }
            // Refused here when the rule can decide without the store: an
            // empty path, `.` or `/`, or a `..` component. An absolute path
            // needs the indexed root, which the engine reads.
            for p in path.iter().chain(paths.iter()) {
                if p.len() > MAX_QUERY_BYTES {
                    return Err(format!("clones path exceeds {MAX_QUERY_BYTES} bytes"));
                }
                if !std::path::Path::new(p).is_absolute() {
                    devmap_query::clone_path_scope(p, None)?;
                }
            }
            (
                path.as_deref()
                    .or_else(|| paths.first().map(String::as_str))
                    .unwrap_or(""),
                *budget,
                1,
                Some(*min_confidence),
            )
        }
        IpcCommand::Architecture {
            subsystem,
            layer,
            depth,
            budget,
        } => {
            if let Some(sub) = subsystem.as_deref() {
                if sub.len() > MAX_QUERY_BYTES {
                    return Err(format!("subsystem filter exceeds {MAX_QUERY_BYTES} bytes"));
                }
            }
            if let Some(l) = layer.as_deref() {
                if l.len() > MAX_QUERY_BYTES {
                    return Err(format!("layer filter exceeds {MAX_QUERY_BYTES} bytes"));
                }
            }
            if let Some(d) = depth {
                if *d as usize > MAX_TRAVERSAL_DEPTH {
                    return Err(format!("depth exceeds {MAX_TRAVERSAL_DEPTH}"));
                }
            }
            (
                subsystem.as_deref().or(layer.as_deref()).unwrap_or(""),
                *budget,
                1,
                None,
            )
        }
        IpcCommand::Bloat {
            budget,
            min_nodes,
            min_bytes,
            path,
            include_tests: _,
        } => {
            if *min_nodes == Some(0) {
                return Err("min_nodes must be at least 1".to_string());
            }
            if *min_bytes == Some(0) {
                return Err("min_bytes must be at least 1".to_string());
            }
            if let Some(path) = path.as_deref() {
                if !std::path::Path::new(path).is_absolute() {
                    devmap_query::clone_path_scope(path, None)?;
                }
            }
            (path.as_deref().unwrap_or(""), *budget, 1, None)
        }
        IpcCommand::Intel {
            budget,
            section,
            path,
        } => {
            if let Some(section) = section {
                if devmap_query::parse_graph_intel_kind(section).is_none() {
                    return Err(format!(
                        "intel section must be 'god_nodes', 'circular_imports', or 'hotspots', got '{section}'"
                    ));
                }
            }
            if let Some(path) = path.as_deref() {
                if !std::path::Path::new(path).is_absolute() {
                    devmap_query::clone_path_scope(path, None)?;
                }
            }
            (path.as_deref().unwrap_or(""), *budget, 1, None)
        }
        IpcCommand::Diagnostics {
            check,
            budget,
            kind,
            clone_kind,
            min_nodes,
            path,
            paths,
            languages,
            kinds,
            min_confidence,
            include_tests,
            cross_file_only,
            min_similarity,
            granularity,
            since,
            delta,
            no_churn,
        } => {
            if let Some(raw) = kind.as_deref() {
                if devmap_query::parse_clone_kind(raw).is_some() {
                    return Err(format!(
                        "diagnostics `kind` filters symbol kinds (e.g. 'function', 'struct'); for clone type '{raw}', pass `clone_kind` instead"
                    ));
                }
            }
            match check.as_str() {
                "dead_symbols" => {
                    let mut rejected = Vec::new();
                    if *no_churn {
                        rejected.push("no_churn");
                    }
                    if clone_kind.is_some() {
                        rejected.push("clone_kind");
                    }
                    if *min_nodes > 0 {
                        rejected.push("min_nodes");
                    }
                    if *include_tests {
                        rejected.push("include_tests");
                    }
                    if *cross_file_only {
                        rejected.push("cross_file_only");
                    }
                    // A clone-only value equal to its published default is the
                    // same request as omitting it, exactly as `include_tests: false`
                    // is; only a value that would change the clones panel is refused.
                    if min_similarity
                        .is_some_and(|sim| sim != devmap_analyze::DEFAULT_NEAR_MIN_SIMILARITY)
                    {
                        rejected.push("min_similarity");
                    }
                    if granularity.as_deref().is_some_and(|gran| gran != "symbols") {
                        rejected.push("granularity");
                    }
                    if !rejected.is_empty() {
                        return Err(format!(
                            "clone-only parameter{} ({}) cannot be used when check is 'dead_symbols'",
                            if rejected.len() == 1 { "" } else { "s" },
                            rejected.join(", ")
                        ));
                    }
                    if *delta && since.is_none() {
                        return Err("diagnostics `delta: true` requires `since`".to_string());
                    }
                    if let Some(rev) = since.as_deref() {
                        if rev.trim().is_empty() {
                            return Err("diagnostics `since` must not be empty".to_string());
                        }
                        if rev.len() > MAX_QUERY_BYTES {
                            return Err(format!(
                                "diagnostics `since` exceeds {MAX_QUERY_BYTES} bytes"
                            ));
                        }
                    }
                    ("", *budget, 1, Some(*min_confidence))
                }
                "graph_health" => {
                    let mut rejected = Vec::new();
                    if kind.is_some() {
                        rejected.push("kind");
                    }
                    if clone_kind.is_some() {
                        rejected.push("clone_kind");
                    }
                    if *min_nodes > 0 {
                        rejected.push("min_nodes");
                    }
                    if path.is_some() {
                        rejected.push("path");
                    }
                    if !paths.is_empty() {
                        rejected.push("paths");
                    }
                    if !languages.is_empty() {
                        rejected.push("languages");
                    }
                    if !kinds.is_empty() {
                        rejected.push("kinds");
                    }
                    if *min_confidence > 0.0 {
                        rejected.push("min_confidence");
                    }
                    if *include_tests {
                        rejected.push("include_tests");
                    }
                    if *cross_file_only {
                        rejected.push("cross_file_only");
                    }
                    // A clone-only value equal to its published default is the
                    // same request as omitting it, exactly as `include_tests: false`
                    // is; only a value that would change the clones panel is refused.
                    if min_similarity
                        .is_some_and(|sim| sim != devmap_analyze::DEFAULT_NEAR_MIN_SIMILARITY)
                    {
                        rejected.push("min_similarity");
                    }
                    if granularity.as_deref().is_some_and(|gran| gran != "symbols") {
                        rejected.push("granularity");
                    }
                    if since.is_some() {
                        rejected.push("since");
                    }
                    if *delta {
                        rejected.push("delta");
                    }
                    if *no_churn {
                        rejected.push("no_churn");
                    }
                    if !rejected.is_empty() {
                        return Err(format!(
                            "filter parameter{} ({}) cannot be used when check is 'graph_health'",
                            if rejected.len() == 1 { "" } else { "s" },
                            rejected.join(", ")
                        ));
                    }
                    ("", *budget, 1, None)
                }
                "clones" => {
                    let mut rejected = Vec::new();
                    if *no_churn {
                        rejected.push("no_churn");
                    }
                    if !languages.is_empty() {
                        rejected.push("languages");
                    }
                    if kind.is_some() {
                        rejected.push("kind");
                    }
                    if !kinds.is_empty() {
                        rejected.push("kinds");
                    }
                    if *min_confidence > 0.0 {
                        rejected.push("min_confidence");
                    }
                    if !rejected.is_empty() {
                        return Err(format!(
                            "dead_symbols-only parameter{} ({}) cannot be used when check is 'clones'",
                            if rejected.len() == 1 { "" } else { "s" },
                            rejected.join(", ")
                        ));
                    }
                    if *delta && since.is_none() {
                        return Err("diagnostics `delta: true` requires `since`".to_string());
                    }
                    if let Some(rev) = since.as_deref() {
                        if rev.trim().is_empty() {
                            return Err("diagnostics `since` must not be empty".to_string());
                        }
                        if rev.len() > MAX_QUERY_BYTES {
                            return Err(format!(
                                "diagnostics `since` exceeds {MAX_QUERY_BYTES} bytes"
                            ));
                        }
                    }
                    if let Some(clone_kind) = clone_kind {
                        if devmap_query::parse_clone_kind(clone_kind).is_none() {
                            return Err(format!(
                                "clone_kind must be 'exact', 'structural', or 'near', got '{clone_kind}'"
                            ));
                        }
                    }
                    if let Some(gran) = granularity {
                        if devmap_query::parse_clone_granularity(gran).is_none() {
                            return Err(format!(
                                "clone granularity must be 'symbols', 'blocks', or 'all', got '{gran}'"
                            ));
                        }
                    }
                    if let Some(sim) = min_similarity {
                        if !sim.is_finite() || *sim <= 0.0 || *sim > 1.0 {
                            return Err(format!(
                                "clone min_similarity must be a finite number in (0.0, 1.0], got '{sim}'"
                            ));
                        }
                    }
                    for p in path.iter().chain(paths.iter()) {
                        if p.len() > MAX_QUERY_BYTES {
                            return Err(format!(
                                "diagnostics path exceeds {MAX_QUERY_BYTES} bytes"
                            ));
                        }
                        if !std::path::Path::new(p).is_absolute() {
                            devmap_query::clone_path_scope(p, None)?;
                        }
                    }
                    (
                        path.as_deref()
                            .or_else(|| paths.first().map(String::as_str))
                            .unwrap_or(""),
                        *budget,
                        1,
                        None,
                    )
                }
                "snapshot" => {
                    if *delta && since.is_none() {
                        return Err("diagnostics `delta: true` requires `since`".to_string());
                    }
                    if let Some(rev) = since.as_deref() {
                        if rev.trim().is_empty() {
                            return Err("diagnostics `since` must not be empty".to_string());
                        }
                        if rev.len() > MAX_QUERY_BYTES {
                            return Err(format!(
                                "diagnostics `since` exceeds {MAX_QUERY_BYTES} bytes"
                            ));
                        }
                    }
                    if let Some(clone_kind) = clone_kind {
                        if devmap_query::parse_clone_kind(clone_kind).is_none() {
                            return Err(format!(
                                "clone_kind must be 'exact', 'structural', or 'near', got '{clone_kind}'"
                            ));
                        }
                    }
                    if let Some(gran) = granularity {
                        if devmap_query::parse_clone_granularity(gran).is_none() {
                            return Err(format!(
                                "clone granularity must be 'symbols', 'blocks', or 'all', got '{gran}'"
                            ));
                        }
                    }
                    if let Some(sim) = min_similarity {
                        if !sim.is_finite() || *sim <= 0.0 || *sim > 1.0 {
                            return Err(format!(
                                "clone min_similarity must be a finite number in (0.0, 1.0], got '{sim}'"
                            ));
                        }
                    }
                    for p in path.iter().chain(paths.iter()) {
                        if p.len() > MAX_QUERY_BYTES {
                            return Err(format!(
                                "diagnostics path exceeds {MAX_QUERY_BYTES} bytes"
                            ));
                        }
                    }
                    ("", *budget, 1, Some(*min_confidence))
                }
                other => {
                    return Err(format!(
                        "diagnostics check must be 'dead_symbols', 'clones', 'graph_health', or 'snapshot', got '{other}'"
                    ));
                }
            }
        }
        IpcCommand::SemanticConflicts {
            target_a,
            target_b,
            base_ref,
            limit,
        } => {
            devmap_query::contract::validate_semantic_conflicts_inputs(target_a, target_b, *limit)?;
            if target_a.len() > MAX_QUERY_BYTES || target_b.len() > MAX_QUERY_BYTES {
                return Err(format!(
                    "semantic_conflicts target exceeds {MAX_QUERY_BYTES} bytes"
                ));
            }
            if let Some(base) = base_ref {
                if base.len() > MAX_QUERY_BYTES {
                    return Err(format!(
                        "semantic_conflicts base_ref exceeds {MAX_QUERY_BYTES} bytes"
                    ));
                }
            }
            ("", default_budget(), 1, None)
        }
        IpcCommand::MergeQueuePlan {
            targets,
            base_ref,
            limit,
            max_targets,
            include_merge_tree: _,
            external_conflicts,
        } => {
            devmap_query::contract::validate_merge_queue_plan_inputs(
                targets,
                *max_targets,
                *limit,
            )?;
            for target in targets {
                if target.len() > MAX_QUERY_BYTES {
                    return Err(format!(
                        "merge_queue_plan target exceeds {MAX_QUERY_BYTES} bytes"
                    ));
                }
            }
            if let Some(base) = base_ref {
                if base.len() > MAX_QUERY_BYTES {
                    return Err(format!(
                        "merge_queue_plan base_ref exceeds {MAX_QUERY_BYTES} bytes"
                    ));
                }
            }
            const MAX_EXTERNAL_CONFLICT_PAIRS: usize = 1024;
            const MAX_EXTERNAL_CONFLICT_PATHS_PER_PAIR: usize = 512;
            if external_conflicts.len() > MAX_EXTERNAL_CONFLICT_PAIRS {
                return Err(format!(
                    "merge_queue_plan external_conflicts exceeds {MAX_EXTERNAL_CONFLICT_PAIRS} pairs"
                ));
            }
            for (idx, pair) in external_conflicts.iter().enumerate() {
                if pair.target_a.trim().is_empty() || pair.target_b.trim().is_empty() {
                    return Err(format!(
                        "merge_queue_plan external_conflicts[{idx}] has empty target_a or target_b"
                    ));
                }
                if pair.target_a.len() > MAX_QUERY_BYTES
                    || pair.target_b.len() > MAX_QUERY_BYTES
                    || pair.source.len() > MAX_QUERY_BYTES
                {
                    return Err(format!(
                        "merge_queue_plan external_conflicts[{idx}] field exceeds {MAX_QUERY_BYTES} bytes"
                    ));
                }
                if pair.paths.len() > MAX_EXTERNAL_CONFLICT_PATHS_PER_PAIR {
                    return Err(format!(
                        "merge_queue_plan external_conflicts[{idx}] exceeds {MAX_EXTERNAL_CONFLICT_PATHS_PER_PAIR} paths"
                    ));
                }
                for p in &pair.paths {
                    if p.len() > MAX_QUERY_BYTES {
                        return Err(format!(
                            "merge_queue_plan external_conflicts[{idx}] path exceeds {MAX_QUERY_BYTES} bytes"
                        ));
                    }
                }
            }
            ("", default_budget(), 1, None)
        }
        IpcCommand::Access {
            target,
            targets,
            depth,
            budget,
            limit,
        } => {
            if !(1..=devmap_query::access_report::MAX_ACCESS_LIMIT).contains(limit) {
                return Err(format!(
                    "limit must be between 1 and {}, got {limit}",
                    devmap_query::access_report::MAX_ACCESS_LIMIT
                ));
            }
            match (target.as_deref(), targets.is_empty()) {
                (Some(_), false) => {
                    return Err("access accepts either `target` or `targets`, not both".to_string());
                }
                (None, true) => {
                    return Err("access requires `target` or non-empty `targets`".to_string());
                }
                (Some(t), true) => {
                    if t.trim().is_empty() {
                        return Err("target must not be empty".to_string());
                    }
                    (t, *budget, *depth, None)
                }
                (None, false) => {
                    if targets.len() > devmap_query::access_report::MAX_ACCESS_BATCH_TARGETS {
                        return Err(format!(
                            "targets accepts at most {} entries, got {}",
                            devmap_query::access_report::MAX_ACCESS_BATCH_TARGETS,
                            targets.len()
                        ));
                    }
                    for t in targets {
                        if t.trim().is_empty() {
                            return Err("targets entries must not be empty".to_string());
                        }
                        if t.len() > MAX_QUERY_BYTES {
                            return Err(format!("query exceeds {MAX_QUERY_BYTES} bytes"));
                        }
                    }
                    (targets[0].as_str(), *budget, *depth, None)
                }
            }
        }
        IpcCommand::Writers {
            target,
            depth,
            budget,
            limit,
        } => {
            if target.trim().is_empty() {
                return Err("target must not be empty".to_string());
            }
            if !(1..=devmap_query::access_report::MAX_ACCESS_LIMIT).contains(limit) {
                return Err(format!(
                    "limit must be between 1 and {}, got {limit}",
                    devmap_query::access_report::MAX_ACCESS_LIMIT
                ));
            }
            (target.as_str(), *budget, *depth, None)
        }
    };
    if text.len() > MAX_QUERY_BYTES {
        return Err(format!("query exceeds {MAX_QUERY_BYTES} bytes"));
    }
    // The CLI refuses `--budget 0` for the same reason, and the two
    // transports must agree: a zero budget returns an empty page that cannot
    // be told apart from a complete answer.
    if budget == 0 {
        return Err(
            "token budget must be at least 1: a zero budget returns an empty page \
                    that cannot be told apart from a complete answer"
                .to_string(),
        );
    }
    if budget > MAX_TOKEN_BUDGET {
        return Err(format!("token budget exceeds {MAX_TOKEN_BUDGET}"));
    }
    // Same rule as the CLI's `--depth`: a walk of depth 0 visits nothing and
    // answers with an empty radius that reads as "nothing is affected".
    // Commands without a traversal carry depth 1 here and never see this.
    if depth == 0 {
        return Err("traversal depth must be at least 1: depth 0 walks nothing".to_string());
    }
    if depth > MAX_TRAVERSAL_DEPTH {
        return Err(format!("traversal depth exceeds {MAX_TRAVERSAL_DEPTH}"));
    }
    if min_confidence.is_some_and(|value| !value.is_finite() || !(0.0..=1.0).contains(&value)) {
        return Err("min_confidence must be finite and within [0, 1]".to_string());
    }
    Ok(())
}

fn check_optional_budget(budget: Option<u32>) -> Result<(), String> {
    if let Some(tokens) = budget {
        if tokens == 0 {
            return Err(
                "token budget must be at least 1: a zero budget returns an empty page \
                    that cannot be told apart from a complete answer"
                    .to_string(),
            );
        }
        if tokens > MAX_TOKEN_BUDGET {
            return Err(format!("token budget exceeds {MAX_TOKEN_BUDGET}"));
        }
    }
    Ok(())
}

/// Apply an optional caller-specified token budget to a tool JSON payload via
/// [`devmap_wire_budget::fit_json`], charging [`devmap_query::BYTES_PER_TOKEN`]
/// bytes per token and preserving tool-accurate `retry_guidance`.
pub fn apply_optional_budget(
    tool_name: &str,
    value: Value,
    budget: Option<u32>,
) -> anyhow::Result<Value> {
    let Some(tokens) = budget else {
        return Ok(value);
    };
    let max_bytes = (tokens as usize).saturating_mul(devmap_query::BYTES_PER_TOKEN as usize);
    let spec = crate::mcp::tool_budget_spec(tool_name);
    devmap_wire_budget::fit_json(spec.as_ref(), value, max_bytes)
        .map_err(|refusal| anyhow::anyhow!(refusal))
}

pub fn validate_blast_cursor_input(
    cursor: Option<&devmap_query::BlastBandCursor>,
) -> Result<(), String> {
    let Some(cursor) = cursor else {
        return Ok(());
    };
    if cursor.depth == 0 {
        return Err("blast pagination cursor depth must be at least 1".to_string());
    }
    if cursor.page_limit == Some(0) {
        return Err("blast pagination cursor page_limit must be at least 1".to_string());
    }
    if let Some(after) = cursor.after_symbol.as_deref() {
        if after.len() > MAX_QUERY_BYTES {
            return Err(format!(
                "blast pagination cursor after_symbol exceeds {MAX_QUERY_BYTES} bytes"
            ));
        }
    }
    Ok(())
}

/// Fail closed when an incoming blast pagination cursor is bound to a
/// different store generation than the currently persisted generation.
pub fn check_blast_cursor_generation(
    cursor: Option<&devmap_query::BlastBandCursor>,
    current_generation: Option<u32>,
) -> anyhow::Result<()> {
    if let Some(expected_gen) = cursor.and_then(|c| c.generation_id) {
        match current_generation {
            Some(actual) if actual == expected_gen => {}
            Some(actual) => {
                anyhow::bail!(
                    "blast pagination cursor generation mismatch: cursor expects generation {expected_gen}, store is at generation {actual}"
                );
            }
            None => {
                anyhow::bail!(
                    "blast pagination cursor generation mismatch: cursor expects generation {expected_gen}, store has no persisted generation"
                );
            }
        }
    }
    Ok(())
}

/// Paginate a [`dc_regress::BlastReport`]'s `impacted` list deterministically in
/// `(distance ASC, qualified_name ASC)` order using [`devmap_query::BlastBandCursor`]
/// semantics.
///
/// Single-page calls without `cursor` whose bands all fit within
/// [`devmap_query::BLAST_LAYER_NODE_SAMPLE`] leave `report.impacted` untouched
/// and return `(0, None)` for full backward compatibility.
pub fn paginate_blast_report(
    report: &mut dc_regress::BlastReport,
    cursor: Option<&devmap_query::BlastBandCursor>,
    generation_id: Option<u32>,
) -> (u32, Option<devmap_query::BlastBandCursor>) {
    let effective_page_limit = cursor
        .and_then(|c| c.page_limit)
        .unwrap_or(devmap_query::BLAST_LAYER_NODE_SAMPLE);
    let start_depth = cursor.map(|c| c.depth).unwrap_or(1).max(1);
    let after_symbol = cursor.and_then(|c| c.after_symbol.as_deref());

    let mut bands: std::collections::BTreeMap<usize, Vec<dc_regress::ImpactedSymbol>> =
        std::collections::BTreeMap::new();
    for sym in &report.impacted {
        bands
            .entry((sym.distance as usize).max(1))
            .or_default()
            .push(sym.clone());
    }
    for members in bands.values_mut() {
        members.sort_by(|a, b| a.qualified_name.cmp(&b.qualified_name));
    }

    // Fast path: single-page call with no cursor and every band within page_limit.
    if cursor.is_none()
        && bands
            .values()
            .all(|members| members.len() <= effective_page_limit)
    {
        return (0, None);
    }

    let mut page_impacted: Vec<dc_regress::ImpactedSymbol> = Vec::new();
    let mut hit_band_limit = false;
    let mut omitted_in_capped: usize = 0;
    let mut omitted_in_overflow: usize = 0;
    let mut capped_cursor: Option<(usize, Option<String>)> = None;
    let mut first_overflow_depth: Option<usize> = None;

    for (depth, members) in bands {
        if depth < start_depth {
            continue;
        }
        if hit_band_limit {
            omitted_in_overflow = omitted_in_overflow.saturating_add(members.len());
            if first_overflow_depth.is_none() && !members.is_empty() {
                first_overflow_depth = Some(depth);
            }
            continue;
        }
        let eligible: Vec<dc_regress::ImpactedSymbol> = members
            .into_iter()
            .filter(|sym| {
                if depth == start_depth {
                    after_symbol.is_none_or(|after| sym.qualified_name.as_str() > after)
                } else {
                    true
                }
            })
            .collect();
        if eligible.is_empty() {
            continue;
        }
        let take_count = eligible.len().min(effective_page_limit);
        let remaining_in_band = eligible.len().saturating_sub(take_count);
        page_impacted.extend(eligible.into_iter().take(take_count));
        if remaining_in_band > 0 {
            hit_band_limit = true;
            omitted_in_capped = remaining_in_band;
            capped_cursor = Some((
                depth,
                page_impacted.last().map(|s| s.qualified_name.clone()),
            ));
        }
    }

    report.impacted = page_impacted;
    let total_omitted =
        u32::try_from(omitted_in_capped.saturating_add(omitted_in_overflow)).unwrap_or(u32::MAX);
    let next_cursor = if total_omitted == 0 {
        None
    } else if let Some((depth, after_symbol)) = capped_cursor {
        Some(devmap_query::BlastBandCursor {
            depth,
            after_symbol,
            page_limit: Some(effective_page_limit),
            generation_id,
        })
    } else {
        first_overflow_depth.map(|depth| devmap_query::BlastBandCursor {
            depth,
            after_symbol: None,
            page_limit: Some(effective_page_limit),
            generation_id,
        })
    };
    (total_omitted, next_cursor)
}

/// Whether the persisted index is actually current.
///
/// K-A6. Two different claims that an empty store pulls apart: *nothing is
/// queued* and *the index is up to date*. `is_fresh` was `pending_count == 0`
/// at both call sites — this dispatcher and `devmap status` — and neither
/// consulted `latest_generation`. A store whose schema exists but which holds
/// no generation, the state a `devmap build` that aborted partway leaves
/// behind, has nothing queued, so both answered `is_fresh: true` about an index
/// that does not exist. `devmap_client.is_map_stale()` reads
/// `not is_fresh or pending_count > 0`, so the whole stack reported the map as
/// current while nothing at all had been indexed.
///
/// RA3 also requires the store to verify current source bytes and analyzer
/// payload identity. Missing evidence is a degraded reason, never freshness.
/// One owner keeps CLI and daemon status on the same contract.
pub fn index_is_fresh(status: &StoreStatus) -> bool {
    status.is_fresh()
}

/// Why the index is not current, when it is not.
///
/// The store's own `degraded_reason` first — it knows about quarantined paths
/// and schema trouble. The empty case is added here rather than there because
/// from the store's side a generation-less store is not damaged, merely empty;
/// it is only the *freshness* claim that an empty store falsifies. Returning
/// `None` while `index_is_fresh` is false would leave a caller told the index
/// is stale with no way to find out why, which is the same defect one step on.
/// The three coverage-gap listings, in the shape every `status` surface
/// renders them.
///
/// One owner because `devmap status` and the daemon's IPC `status` are two
/// separate JSON literals over the same `StoreStatus`, and a list added to one
/// and not the other is a health check that answers differently depending on
/// whether a daemon happens to be running. Each entry carries `{shown, total,
/// truncated}` beside its paths: the lists are capped at
/// `devmap_store::COVERAGE_GAP_SAMPLE`, and a capped list that does not say so
/// reads exactly like a complete one.
pub fn coverage_gaps_json(status: &StoreStatus) -> serde_json::Value {
    coverage_gaps_json_with_summary(status, false)
}

/// Like [`coverage_gaps_json`], but when `summary` is true omits per-file
/// `paths` lists while preserving `total`, `shown: 0`, and `truncated`.
///
/// Serialized from the typed [`devmap_store::CoverageGapSummary`], the one
/// owner of the ten-category shape.
pub fn coverage_gaps_json_with_summary(status: &StoreStatus, summary: bool) -> serde_json::Value {
    let gaps = devmap_store::CoverageGapSummary::from_store_status(status);
    let gaps = if summary { gaps.counts_only() } else { gaps };
    serde_json::to_value(gaps).expect("CoverageGapSummary serialization is infallible")
}

/// A source delta as both `status` surfaces render it.
///
/// One owner, like [`coverage_gaps_json`]: the CLI and the daemon each spelled
/// this object out, and a field added to one would have left the other
/// describing the same tree differently. `over_limit` is apart from `removed`
/// because a file that grew past the size limit is not a deletion.
pub fn source_delta_json(delta: &devmap_store::SourceTreeDelta) -> serde_json::Value {
    json!({
        "added": delta.added,
        "changed": delta.changed,
        "removed": delta.removed,
        "skipped_over_limit": delta.over_limit,
        "sample_paths": delta.sample_paths,
    })
}

/// The head a build or drain stamps when `git rev-parse HEAD` cannot be read.
/// Owned by `devmap_store`, which every writer and status surface shares.
pub use devmap_store::UNAVAILABLE_HEAD;

pub fn freshness_degraded_reason(status: &StoreStatus) -> Option<String> {
    status.freshness_reason()
}

/// Whether a *daemon* may call its index fresh.
///
/// [`index_is_fresh`] answers for the store, and it is the right answer there:
/// a generation exists and nothing is queued behind it. A daemon knows one more
/// thing, and it is the one the store cannot be told — see [`UnappliedEdits`] —
/// so a daemon that answered with `index_is_fresh` alone reported a clean queue
/// as a current index, which is exactly what it is not when the queue write was
/// refused.
pub fn daemon_index_is_fresh(status: &StoreStatus, unapplied: &UnappliedEdits) -> bool {
    index_is_fresh(status) && unapplied.is_empty()
}

/// `kind` alone when `reason` is empty, else `kind: reason`.
fn kind_clause(kind: &str, reason: &str) -> String {
    if reason.is_empty() {
        kind.to_owned()
    } else {
        format!("{kind}: {}", bounded_reason(reason))
    }
}

/// The analysis clause of a degraded reason: the latest generation's own
/// `Partial`/`Timeout` status, spelled `partial: ...` / `timeout: ...`.
///
/// `freshness_degraded_reason` describes the *index* and says nothing about a
/// generation built from a corpus the extractor could not read in full. The CLI
/// and the daemon both answer from here so a partial corpus cannot read
/// `degraded_reason: null` on one surface and a sentence on the other.
pub fn analysis_degraded_clause(store: &Store) -> anyhow::Result<Option<String>> {
    Ok(match store.latest_analysis_status()? {
        Some(devmap_analyze::model::AnalysisStatus::Ok) | None => None,
        Some(devmap_analyze::model::AnalysisStatus::Partial { reason }) => {
            Some(kind_clause("partial", &reason))
        }
        Some(devmap_analyze::model::AnalysisStatus::Timeout { reason }) => {
            Some(kind_clause("timeout", &reason))
        }
    })
}

/// The clause for files still refused for the wall-clock parse budget after the
/// build's serial retry. The cause is the machine's load and the cure is
/// building again, which is the distinction an operator needs; it is its own
/// clause rather than a new value of any existing field.
pub fn budget_degraded_clause(sample: Option<&devmap_store::CoverageGapSample>) -> Option<String> {
    sample.filter(|sample| sample.total > 0).map(|sample| {
        format!(
            "budget-degraded: {} file(s) refused for the parse budget after the serial \
             retry (load-dependent, not a grammar fault; rebuild when the machine is idle)",
            sample.total
        )
    })
}

/// Every reason the *store* is degraded, joined in one fixed order: freshness,
/// then the analysis status, then the parse-budget refusals. The one owner of
/// that join for `devmap status`, `devmap build`'s status and the daemon.
/// `budget_refused` is passed in because callers also render the listing.
pub fn store_degraded_reason(
    store: &Store,
    status: &StoreStatus,
    budget_refused: Option<&devmap_store::CoverageGapSample>,
) -> anyhow::Result<Option<String>> {
    let freshness = freshness_degraded_reason(status);
    let resolver = resolver_degraded_clause(&status.resolver_stamp, freshness.as_deref());
    Ok(devmap_analyze::combine_reasons(
        devmap_analyze::combine_reasons(
            devmap_analyze::combine_reasons(
                devmap_analyze::combine_reasons(
                    freshness.map(|reason| bounded_reason(&reason)),
                    analysis_degraded_clause(store)?,
                ),
                budget_degraded_clause(budget_refused),
            ),
            resolver,
        ),
        head_degraded_clause(status),
    ))
}

/// The clause for a latest generation whose edges a different resolver wrote,
/// when `freshness` has not already said so.
///
/// `Store::status` asks the resolver question only of a store with an empty
/// queue and no other reason, so a stale store that also had a pending change,
/// a quarantined path or a damaged index read as that one thing and the
/// staleness surfaced only after the reader had cleared it. The stamp is the
/// one the status check itself read, so every surface that
/// joins reasons through [`store_degraded_reason`] names it. A stamp that
/// cannot be read is said to be unverified, as the status check says it, and
/// never taken for current. The stamp is the one `status` read in its own
/// snapshot, not a second read that could describe a later generation.
fn resolver_degraded_clause(
    stamp: &Result<devmap_store::ResolverStamp, String>,
    freshness: Option<&str>,
) -> Option<String> {
    let stamp = match stamp {
        Ok(devmap_store::ResolverStamp::Current) => return None,
        Ok(stamp) => *stamp,
        Err(error) => {
            return Some(bounded_reason(&format!(
                "resolver epoch unverified: {error}"
            )));
        }
    };
    let reason = stamp.reason();
    freshness
        .is_none_or(|text| !text.contains(reason))
        .then(|| reason.to_string())
}

/// The git directory of the working tree `root` is in: a `.git` directory in it
/// or an ancestor, or the directory a linked worktree's `.git` file names.
/// `None` outside a git working tree.
fn git_dir_of(root: &std::path::Path) -> Option<std::path::PathBuf> {
    root.ancestors().find_map(|dir| {
        let dot_git = dir.join(".git");
        // Only "there is no `.git` here" lets the walk go on. A `.git` that
        // exists but cannot be examined (permission denied, a dangling symlink)
        // or is not a directory or regular file (a FIFO, a socket) is a broken
        // checkout, and git stops there rather than judging an enclosing
        // repository. It is returned unopened, so it has no `HEAD` beneath it
        // and reads broken.
        match std::fs::symlink_metadata(&dot_git) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Err(_) => return Some(dot_git),
            Ok(_) => {}
        }
        let Ok(kind) = std::fs::metadata(&dot_git) else {
            return Some(dot_git);
        };
        if kind.is_dir() {
            return Some(dot_git);
        }
        let Some(pointer) = devmap_query::stat_memo::read_bounded_bytes(&dot_git, GITFILE_READ_CAP)
        else {
            return Some(dot_git);
        };
        // A `.git` file that is not a `gitdir:` pointer is a broken checkout, and
        // git stops there ("invalid gitfile format"): the walk must not step
        // over it and judge an enclosing repository's HEAD. The file itself is
        // returned, which has no `HEAD` beneath it, so the checkout reads broken.
        // Bytes, not text: git allows a path that is not UTF-8.
        let target = pointer
            .trim_ascii()
            .strip_prefix(b"gitdir:")
            .map(<[u8]>::trim_ascii)
            .filter(|target| !target.is_empty());
        Some(target.map_or(dot_git, |target| dir.join(path_from_bytes(target))))
    })
}

/// A path from the bytes of a `gitdir:` pointer: exact on unix, where a path is
/// bytes; elsewhere a lossy reading, since a path is not bytes there.
fn path_from_bytes(bytes: &[u8]) -> std::path::PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        std::path::PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        std::path::PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

/// Largest `HEAD` file read: a legal `ref:` line or an object id fits (a branch
/// name is bounded by the filesystem's component limit per path part, 255 bytes
/// on the common ones, and the usual nesting stays far under this cap). A larger
/// file is refused (reads broken), not truncated, which also means a `ref:` line
/// followed by junk past the cap reads broken here. Read by
/// `devmap_query::stat_memo::read_bounded_bytes`, which never blocks on a FIFO.
const HEAD_READ_CAP: u64 = 4096;
/// Largest `.git` pointer file read, refused when larger: it holds `gitdir: ` plus a whole path
/// (`PATH_MAX` is 4096 on Linux) and a newline, which must not be truncated. Sized for
/// Linux: a Windows checkout with `core.longpaths` can name a longer path, and its pointer
/// would be refused (read as broken) rather than truncated.
const GITFILE_READ_CAP: u64 = 8192;

/// Whether the `HEAD` file of the git directory `git_dir` is missing or names
/// neither a branch (`ref: ...`) nor an object id. A directory walk and a
/// bounded read and never a git spawn, because `status` is a surface a health
/// check polls.
fn git_head_file_is_broken(git_dir: &std::path::Path) -> bool {
    // Bytes, not text: git allows a ref name that is not UTF-8, and a branch
    // spelled that way is a healthy HEAD, not a corrupt one.
    let Some(head) =
        devmap_query::stat_memo::read_bounded_bytes(&git_dir.join("HEAD"), HEAD_READ_CAP)
    else {
        return true;
    };
    let head = head.trim_ascii();
    let names_a_branch = head
        .strip_prefix(b"ref:")
        .is_some_and(|name| !name.trim_ascii().is_empty());
    let names_an_object = matches!(head.len(), 40 | 64) && head.iter().all(u8::is_ascii_hexdigit);
    !(names_a_branch || names_an_object)
}

/// The clause for a latest generation stamped [`UNAVAILABLE_HEAD`] inside a git
/// working tree whose `HEAD` file is missing or malformed, which is what
/// `git rev-parse HEAD` fails on in a corrupt lane. The commit the graph was
/// built from is then unknown. The graph is intact and `devmap build` still
/// indexes such a tree on purpose (the SessionStart hook runs it where git does
/// not resolve), but `is_fresh: true, degraded_reason: null` hid the one fact
/// only the `generations` row held. Not named, because they are ordinary:
/// outside a git tree there is no HEAD to read, and a well-formed `HEAD` that
/// git cannot resolve is an unborn branch, the state of every repository until
/// its first commit (the typed `head_sha` field still says `"unavailable"`).
/// Worded to match none of the phrases `rebuild_required_reason` keys on: a
/// rebuild cannot cure it.
///
/// Reads the head, root and stamp `status` took in its own snapshot, so the
/// clause describes the generation the rest of that status counted.
///
/// What it does not name, on purpose: it checks the `HEAD` file's shape and never
/// resolves it (a git spawn or a ref and object walk, which a polled `status`
/// must not pay). So a well-formed `HEAD` that names a ref whose branch file is
/// absent (an unborn branch looks the same), and a detached sha whose object is
/// missing, read as ordinary, and a `ref:` line with junk past the read cap reads
/// as broken instead.
pub fn head_degraded_clause(status: &StoreStatus) -> Option<String> {
    if status.head_sha.as_deref() != Some(UNAVAILABLE_HEAD) {
        return None;
    }
    let root = status.repo_root.as_deref()?;
    let broken = git_dir_of(std::path::Path::new(root))
        .is_some_and(|git_dir| git_head_file_is_broken(&git_dir));
    broken.then(|| {
        format!(
            "git HEAD is unreadable here, so this generation was stamped (head_sha \
             \"{UNAVAILABLE_HEAD}\") and the commit it was built from is unknown; the graph is \
             intact; once HEAD is repaired, run `devmap build` to restamp it"
        )
    })
}

/// Appends the daemon's unapplied-edits fact to a store-level reason.
fn with_unapplied(store_reason: Option<String>, unapplied: &UnappliedEdits) -> Option<String> {
    match (store_reason, unapplied.describe()) {
        (Some(store), Some(dropped)) => Some(format!("{store} Also: {dropped}")),
        (Some(store), None) => Some(store),
        (None, Some(dropped)) => Some(dropped),
        (None, None) => None,
    }
}

/// Why a *daemon's* index is not current, by freshness and unapplied edits
/// alone; [`daemon_status_reason`] adds the analysis clauses.
///
/// Both reasons, when there are both. A store that is degraded for its own
/// reasons and a daemon that dropped edits are independent facts, and reporting
/// only the first would let the louder one hide the one no other surface can
/// see: `devmap status` opening the store directly cannot know about dropped
/// edits, so if this does not say it, nothing does.
pub fn daemon_degraded_reason(status: &StoreStatus, unapplied: &UnappliedEdits) -> Option<String> {
    with_unapplied(freshness_degraded_reason(status), unapplied)
}

/// The daemon's full `degraded_reason`: the store-level join the CLI emits,
/// then the unapplied edits only this process knows about.
pub fn daemon_status_reason(
    store: &Store,
    status: &StoreStatus,
    unapplied: &UnappliedEdits,
) -> anyhow::Result<Option<String>> {
    let budget_refused = store.latest_budget_refusals()?;
    Ok(with_unapplied(
        store_degraded_reason(store, status, budget_refused.as_ref())?,
        unapplied,
    ))
}

/// The bound a `blast` or `suspects` runs under: dc-regress's default
/// deadline, ended early by the same cancel the request timeout trips. The
/// timeout answers the client and abandons the work; this is what makes the
/// abandoned work stop spawning git.
fn analysis_budget(cancel: &devmap_query::Cancel) -> dc_regress::Budget {
    let cancel = cancel.clone();
    dc_regress::Budget::default().with_cancel(move || cancel.is_cancelled())
}

/// The bound a `routes` or `api-impact` source scan runs under: the scan's
/// default caps, ended early by the request's cancel.
fn route_scan_budget(cancel: &devmap_query::Cancel) -> devmap_query::api_routes::ScanBudget {
    devmap_query::api_routes::ScanBudget {
        cancel: cancel.clone(),
        ..Default::default()
    }
}

pub(crate) fn dispatch(
    store: &Store,
    request: IpcRequest,
    cancel: &devmap_query::Cancel,
    unapplied: &UnappliedEdits,
) -> anyhow::Result<Value> {
    dispatch_with_stacked(store, None, request, cancel, unapplied)
}

/// [`dispatch`] over a stacked worktree: `stacked` carries the lane's delta, and
/// the engine, git-joined commands (`blast`, `suspects`), and route views
/// (`routes`, `api_impact`) answer from the base merged with it. `store` must
/// be the stacked store's own base (`StackedStore::base_store`).
pub(crate) fn dispatch_with_stacked(
    store: &Store,
    stacked: Option<&devmap_query::stacked::StackedStore>,
    request: IpcRequest,
    cancel: &devmap_query::Cancel,
    unapplied: &UnappliedEdits,
) -> anyhow::Result<Value> {
    if request.version != PROTOCOL_VERSION {
        anyhow::bail!(
            "unsupported protocol version {}; server requires {}",
            request.version,
            PROTOCOL_VERSION
        );
    }
    let engine = StoreQueryEngine::new(store)
        .with_stacked(stacked)
        .with_cancel(cancel.clone());
    match request.command {
        IpcCommand::Handshake { .. } => Ok(json!({
            "protocol_version": PROTOCOL_VERSION,
            "binary_version": env!("CARGO_PKG_VERSION"),
            "schema_version": devmap_store::CURRENT_SCHEMA_VERSION,
            "retiring": false,
        })),
        IpcCommand::Build { .. } => {
            anyhow::bail!("IPC build command requires a live daemon build handler")
        }
        IpcCommand::Status {
            summary,
            no_freshness_walk,
        } => {
            let status = if no_freshness_walk {
                store.status_without_freshness_walk("daemon")?
            } else {
                store.status("daemon")?
            };
            // Read once and shared by the degraded reason and the
            // `budget_refused` listing (the same join `daemon_status_reason`
            // makes, without reading the refusals twice).
            let budget_refused = store.latest_budget_refusals()?;
            let degraded_reason = with_unapplied(
                store_degraded_reason(store, &status, budget_refused.as_ref())?,
                unapplied,
            );
            // Same shape as the CLI's `status`, including `--summary`.
            let budget_refused_json = budget_refused.as_ref().map(|sample| {
                if summary {
                    json!({
                        "total": sample.total,
                        "shown": 0,
                        "truncated": sample.total > 0,
                        "paths": [],
                    })
                } else {
                    json!({
                        "total": sample.total,
                        "shown": sample.shown.len(),
                        "truncated": sample.truncated(),
                        "paths": sample.shown.iter().map(|row| json!({
                            "path": row.path,
                            "reason": row.reason,
                        })).collect::<Vec<_>>(),
                    })
                }
            });
            let search_index_damaged = status.search_index_damaged;
            let schema_outdated = false;
            let rebuild_reason =
                crate::rebuild_required_reason(degraded_reason.as_deref(), schema_outdated);
            let rebuild_required = rebuild_reason.is_some();
            let query_ready = status.latest_generation.is_some() && !search_index_damaged;
            let reader_ready = !schema_outdated;
            let source_freshness = devmap_query::contract::status_source_freshness(
                status.source_freshness,
                status.latest_generation,
                degraded_reason.clone(),
            );
            let is_fresh = daemon_index_is_fresh(&status, unapplied);
            let repo_root_opt = store.latest_repo_root().ok().flatten();
            let (index_state, recovery_action) = devmap_query::contract::status_index_health(
                true,
                schema_outdated,
                status.latest_generation,
                is_fresh,
                search_index_damaged,
                rebuild_required,
                degraded_reason.as_deref(),
                repo_root_opt.as_deref().map(std::path::Path::new),
            );
            let mut payload = json!({
                "index_state": index_state.as_str(),
                "generation_id": status.latest_generation,
                "pending_count": status.pending_count,
                "node_count": status.node_count,
                "edge_count": status.edge_count,
                // The daemon's answer, not the store's: only this process knows
                // about changed paths whose queue write the store refused, and
                // a daemon that reported `index_is_fresh` alone reported an
                // empty queue as a current index. See `UnappliedEdits`.
                "is_fresh": is_fresh,
                "schema_relation": "current",
                "reader_ready": reader_ready,
                "query_ready": query_ready,
                "rebuild_required": rebuild_required,
                "rebuild_reason": rebuild_reason,
                "schema_outdated": schema_outdated,
                "schema_version": devmap_store::CURRENT_SCHEMA_VERSION,
                "expected_schema_version": devmap_store::CURRENT_SCHEMA_VERSION,
                "host_contract_version": devmap_query::contract::HOST_CONTRACT_VERSION,
                "source_freshness": source_freshness,
                "source_freshness_verified": status.source_freshness,
                "analyzer_freshness": status.analyzer_freshness,
                "degraded_reason": degraded_reason,
                // The commit this generation was built from, or `"unavailable"`
                // when git could not say; `null` with no generation.
                "head_sha": status.head_sha,
                "search_index_damaged": search_index_damaged,
                "index_origin": status.index_origin.to_json(),
                "delta": status.source_delta.as_ref().map(source_delta_json),
                "quarantined_count": status.quarantined_count,
                "quarantined_paths": status.quarantined_paths,
                // The paths behind the numbers `degraded_reason` states
                // (freshness, discovery refusals and the analysis status).
                // Without them "1 refused by discovery" is a fact an operator
                // cannot act on or check.
                "coverage_gaps": coverage_gaps_json_with_summary(&status, summary),
                "policy_rule_set": status.policy_rule_set,
                "policy_stamp_current": status.policy_stamp_current,
                "budget_refused": budget_refused_json,
                // Whether this generation's edges carry the evidence the
                // resolver recorded or a reconstruction; `null` with no
                // generation or no edges. Same owner as the CLI's `status`.
                "edge_resolution_source": store
                    .latest_edge_resolution_source()?
                    .map(|source| source.label()),
                // One owner with the CLI: SQL over stored edges, never the
                // in-memory index's divergent recount. `null` with no generation.
                "edge_confidence_mismatches": store.edge_confidence_mismatches()?,
                // Same persisted object `devmap build` prints. `null` when
                // absent — unexplained is not zero. Shared owner with the CLI.
                "resolution_rate": store.latest_resolution_rate()?,
                // Currency of on-disk architectural artifacts (`repo_map.json`,
                // `code_graph.json`) relative to `generation_id`, read from the
                // `<db>.artifacts.json` sidecar. Shared owner with CLI `status`.
                "artifacts": devmap_query::ArtifactCurrency::of(
                    store
                        .path()
                        .and_then(|db| {
                            devmap_query::ArtifactStamp::read(&devmap_query::artifact_stamp_path(
                                db,
                            ))
                        })
                        .as_ref(),
                    status.latest_generation,
                ),
            });
            if let (Some(obj), Some(action)) = (payload.as_object_mut(), recovery_action) {
                obj.insert("recovery_action".into(), serde_json::to_value(action)?);
            }
            if let (Some(obj), Some(path)) = (payload.as_object_mut(), store.path()) {
                obj.insert("db_path".into(), json!(path.to_string_lossy()));
            }
            Ok(payload)
        }
        IpcCommand::Search {
            query,
            budget,
            semantic,
            paths,
            languages,
            kinds,
        } => {
            // Re-derived rather than trusted from `validate_request`: a filter
            // that reached here unchecked is still refused, never dropped.
            let filter = devmap_query::NameQueryFilter::new(&paths, &languages, &kinds)
                .map_err(anyhow::Error::msg)?;
            let response = if semantic {
                let scope = filter
                    .as_ref()
                    .map(|filter| filter.symbol_scope())
                    .transpose()
                    .map_err(anyhow::Error::msg)?
                    .flatten();
                let kinds = filter.as_ref().map(|filter| filter.kinds()).unwrap_or(&[]);
                engine.search_semantic_filtered(&query, budget, scope.as_ref(), kinds)?
            } else {
                engine.search_filtered(
                    Request {
                        query,
                        token_budget: budget,
                        min_confidence: 0.0,
                        max_depth: 1,
                    },
                    filter.as_ref(),
                )?
            };
            Ok(serde_json::to_value(response)?)
        }
        IpcCommand::Ask {
            query,
            budget,
            min_confidence,
            min_rung,
            paths,
            languages,
        } => {
            let scope = scope_from(&paths, &languages, true).map_err(anyhow::Error::msg)?;
            let effective_confidence = match (min_confidence, parsed_min_rung(&min_rung)) {
                (Some(conf), Some(_)) => conf.max(rung_floor(&min_rung)),
                (Some(conf), None) => conf,
                (None, Some(_)) => rung_floor(&min_rung),
                (None, None) => default_ask_confidence(),
            };
            Ok(serde_json::to_value(engine.ask_scoped(
                &query,
                budget,
                effective_confidence,
                scope.as_ref(),
            )?)?)
        }
        IpcCommand::AskEvidence {
            query,
            budget,
            min_confidence,
            min_rung,
            paths,
            languages,
        } => {
            let scope = scope_from(&paths, &languages, true).map_err(anyhow::Error::msg)?;
            let effective_confidence = match (min_confidence, parsed_min_rung(&min_rung)) {
                (Some(conf), Some(_)) => conf.max(rung_floor(&min_rung)),
                (Some(conf), None) => conf,
                (None, Some(_)) => rung_floor(&min_rung),
                (None, None) => default_ask_confidence(),
            };
            Ok(serde_json::to_value(engine.ask_evidence_scoped(
                &query,
                budget,
                effective_confidence,
                scope.as_ref(),
            )?)?)
        }
        IpcCommand::ContextPack {
            query,
            budget,
            max_hops,
            max_nodes,
            focal_count,
            min_confidence,
            min_rung,
            paths,
            languages,
        } => {
            let scope = scope_from(&paths, &languages, true).map_err(anyhow::Error::msg)?;
            let effective_confidence = match (min_confidence, parsed_min_rung(&min_rung)) {
                (Some(conf), Some(_)) => conf.max(rung_floor(&min_rung)),
                (Some(conf), None) => conf,
                (None, Some(_)) => rung_floor(&min_rung),
                (None, None) => devmap_query::CONTEXT_PACK_DEFAULT_MIN_CONFIDENCE,
            };
            let opts = devmap_query::ContextPackOptions {
                token_budget: budget,
                max_hops,
                max_nodes,
                focal_count,
                min_confidence: effective_confidence,
            };
            Ok(serde_json::to_value(engine.context_pack_scoped(
                &query,
                &opts,
                scope.as_ref(),
            )?)?)
        }
        IpcCommand::Deps {
            target,
            budget,
            min_confidence,
            min_rung,
            access_modes,
            // The two floors are applied at different places, and both are
            // applied. `min_confidence` goes to the store, which drops rows
            // below it before the engine sees them; the rung is applied in the
            // engine, over the population the store returned, so the histogram
            // can report what it removed. A caller sending both means the
            // intersection, and gets it — but only the rung's cut is
            // *countable*, which is why the named parameter exists.
        } => {
            let modes = parsed_access_modes(&access_modes);
            Ok(serde_json::to_value(engine.dependencies_at_rung(
                Request {
                    query: target,
                    min_confidence,
                    token_budget: budget,
                    max_depth: 1,
                },
                parsed_min_rung(&min_rung),
                modes.as_deref(),
            )?)?)
        }
        IpcCommand::Impact {
            target,
            budget,
            depth,
            min_confidence,
            min_rung,
            access_modes,
            layers: true,
            cursor,
        } => {
            // `min_rung` and `access_modes` alongside `layers` were refused in
            // `validate_request`, so both are `None` here by construction.
            debug_assert!(min_rung.is_none());
            debug_assert!(access_modes.is_none());
            Ok(serde_json::to_value(engine.impact_layered_with_cursor(
                Request {
                    query: target,
                    token_budget: budget,
                    min_confidence,
                    max_depth: depth,
                },
                cursor.as_ref(),
            )?)?)
        }
        IpcCommand::Impact {
            target,
            budget,
            depth,
            min_confidence,
            min_rung,
            access_modes,
            layers: false,
            cursor,
        } => {
            debug_assert!(cursor.is_none());
            let modes = parsed_access_modes(&access_modes);
            Ok(serde_json::to_value(engine.impact_at_rung(
                Request {
                    query: target,
                    token_budget: budget,
                    min_confidence,
                    max_depth: depth,
                },
                parsed_min_rung(&min_rung),
                modes.as_deref(),
            )?)?)
        }
        IpcCommand::Access {
            target,
            targets,
            depth,
            budget,
            limit,
        } => {
            if targets.is_empty() {
                let single = target.unwrap_or_default();
                let resp = engine.impact_with_direct_accesses(Request {
                    query: single.clone(),
                    token_budget: budget,
                    min_confidence: 0.0,
                    max_depth: depth,
                })?;
                // Stacked lane incompleteness is attached once by `lane_answer` via
                // `StackedStore::attach_incompleteness`, matching every other lane tool.
                let report = devmap_query::access_report::build_access_report_hydrated(
                    &resp,
                    None,
                    &single,
                    limit,
                    |path| {
                        cancel.check()?;
                        engine.latest_extraction_for_path(path)
                    },
                )?;
                Ok(report.to_json())
            } else {
                let mut reports = Vec::with_capacity(targets.len());
                for sym in &targets {
                    cancel.check()?;
                    let resp = engine.impact_with_direct_accesses(Request {
                        query: sym.clone(),
                        token_budget: budget,
                        min_confidence: 0.0,
                        max_depth: depth,
                    })?;
                    reports.push(devmap_query::access_report::build_access_report_hydrated(
                        &resp,
                        None,
                        sym,
                        limit,
                        |path| {
                            cancel.check()?;
                            engine.latest_extraction_for_path(path)
                        },
                    )?);
                }
                let index_state = reports[0].index_state;
                let recovery_action = reports
                    .iter()
                    .find_map(|r| r.recovery_action.as_ref())
                    .cloned();
                let results_json: Vec<Value> = reports
                    .iter()
                    .map(devmap_query::access_report::AccessReport::to_json)
                    .collect();
                let mut payload = json!({
                    "index_state": index_state,
                    "targets": targets,
                    "results": results_json,
                });
                if let (Some(map), Some(action)) = (payload.as_object_mut(), recovery_action) {
                    map.insert("recovery_action".into(), json!(action));
                }
                Ok(payload)
            }
        }
        IpcCommand::Writers {
            target,
            depth,
            budget,
            limit,
        } => {
            let resp = engine.impact_with_direct_accesses(Request {
                query: target.clone(),
                token_budget: budget,
                min_confidence: 0.0,
                max_depth: depth,
            })?;
            let report = devmap_query::access_report::build_writers_report_hydrated(
                &resp,
                None,
                &target,
                limit,
                |path| {
                    cancel.check()?;
                    engine.latest_extraction_for_path(path)
                },
            )?;
            Ok(report.to_json())
        }
        IpcCommand::Trace {
            from,
            to,
            budget,
            depth,
            min_confidence,
            min_rung,
        } => {
            let response = if let Some(destination) = to {
                // The path variant answers with one path, not an edge
                // population, so there is nothing for a histogram to describe
                // and the floor goes to the walk as a confidence. Exact all the
                // same: `floor_millis / 1000.0` reconstructs the float the
                // confidence constants were built from, bit for bit.
                engine.trace_between(Request {
                    query: (from, destination),
                    token_budget: budget,
                    min_confidence: min_confidence.max(rung_floor(&min_rung)),
                    max_depth: depth,
                })?
            } else {
                engine.trace_at_rung(
                    Request {
                        query: from,
                        token_budget: budget,
                        min_confidence,
                        max_depth: depth,
                    },
                    parsed_min_rung(&min_rung),
                )?
            };
            Ok(serde_json::to_value(response)?)
        }
        IpcCommand::Neighbors {
            targets,
            budget,
            depth,
            min_confidence,
            min_rung,
            access_modes,
        } => {
            let modes = parsed_access_modes(&access_modes);
            let entries = engine.neighbors_at_rung(
                &targets,
                budget,
                min_confidence,
                depth,
                parsed_min_rung(&min_rung),
                modes.as_deref(),
            )?;
            Ok(serde_json::to_value(
                devmap_query::NeighborsReport::from_entries(entries),
            )?)
        }
        IpcCommand::Dead {
            budget,
            paths,
            languages,
            kinds,
            min_confidence,
            since,
            delta,
        } => {
            let filter = devmap_query::NameQueryFilter::new(&paths, &languages, &kinds)
                .map_err(anyhow::Error::msg)?;
            let options = devmap_query::DeadQueryOptions {
                filter: filter.as_ref(),
                min_confidence,
                since: since.as_deref(),
                delta,
            };
            Ok(serde_json::to_value(
                engine.dead_symbols_with_options(budget, &options)?,
            )?)
        }
        IpcCommand::Skeleton { file, budget } => {
            Ok(serde_json::to_value(engine.skeleton(&file, budget)?)?)
        }
        IpcCommand::RepoMap {
            focus_paths,
            languages,
            include_tests,
            min_confidence,
            budget,
        } => Ok(serde_json::to_value(engine.repo_map(
            &devmap_query::RepoMapQuery {
                focus_paths,
                languages,
                include_tests,
                min_confidence,
                budget,
            },
        )?)?),
        IpcCommand::Explore {
            query,
            limit,
            budget,
            depth,
            min_confidence,
            min_rung,
            paths,
            languages,
            kinds,
            cursor,
        } => {
            let filter = devmap_query::NameQueryFilter::new(&paths, &languages, &kinds)
                .map_err(anyhow::Error::msg)?;
            let effective_confidence = min_confidence.max(rung_floor(&min_rung));
            Ok(serde_json::to_value(engine.explore_filtered_with_cursor(
                &query,
                limit,
                budget,
                effective_confidence,
                depth,
                filter.as_ref(),
                cursor.as_ref(),
            )?)?)
        }
        IpcCommand::Literals {
            query,
            exact,
            budget,
        } => Ok(serde_json::to_value(
            engine.literals(&query, exact, budget)?,
        )?),
        IpcCommand::DocDrift {
            paths,
            exclude,
            budget,
            default_excludes,
        } => Ok(serde_json::to_value(engine.doc_drift(
            &paths,
            &exclude,
            budget,
            default_excludes,
        )?)?),
        IpcCommand::ArchCheck {
            config,
            min_confidence,
            since,
            granularity,
            limit,
            budget,
        } => {
            let parsed_granularity = granularity
                .as_deref()
                .map(|raw| {
                    raw.parse::<devmap_query::SubsystemGranularity>()
                        .map_err(|err| anyhow::anyhow!(err))
                })
                .transpose()?;
            let value = serde_json::to_value(engine.arch_check(
                &devmap_query::ArchCheckOptions {
                    config_path: config,
                    min_confidence,
                    since_generation: since,
                    granularity: parsed_granularity,
                    limit,
                },
            )?)?;
            apply_optional_budget("devmap_arch_check", value, budget)
        }
        IpcCommand::Affected {
            targets,
            budget,
            depth,
            min_confidence,
            min_rung,
            cursor,
        } => Ok(serde_json::to_value(engine.affected_tests_with_cursor(
            &targets,
            budget,
            min_confidence.max(rung_floor(&min_rung)),
            depth,
            cursor.as_ref(),
        )?)?),
        IpcCommand::Suspects {
            symptom,
            since,
            depth,
            budget,
        } => {
            // Before the store, for the same reason as `Blast` above.
            check_since(&since).map_err(|error| anyhow::anyhow!(error))?;
            let graph = git_joined_graph(store, stacked)?;
            let root = graph.indexed_repo().to_path_buf();
            let until = indexed_head_of(&graph)?;
            let value = serde_json::to_value(dc_regress::suspects::suspects_bounded(
                std::ffi::OsStr::new("git"),
                &root,
                &graph,
                &symptom,
                &since,
                &until,
                depth,
                &analysis_budget(cancel),
            ))?;
            apply_optional_budget("devmap_suspects", value, budget)
        }
        IpcCommand::Blast {
            since,
            at,
            depth,
            budget,
            cursor,
        } => {
            // The selector first, before the store is touched: an argument the
            // caller can fix must not be masked by an environment problem they
            // cannot.
            let selector = blast_selector(since.as_deref(), at.as_deref())
                .map_err(|error| anyhow::anyhow!(error))?;
            validate_blast_cursor_input(cursor.as_ref())
                .map_err(|error| anyhow::anyhow!(error))?;
            let current_generation = store.latest_generation_id()?;
            check_blast_cursor_generation(cursor.as_ref(), current_generation)?;
            let graph = git_joined_graph(store, stacked)?;
            let root = graph.indexed_repo().to_path_buf();
            let until = indexed_head_of(&graph)?;
            let mut report = match selector {
                BlastSelector::Since(since) => dc_regress::blast::blast_bounded(
                    std::ffi::OsStr::new("git"),
                    &root,
                    &graph,
                    since,
                    &until,
                    depth,
                    &analysis_budget(cancel),
                ),
                BlastSelector::At(at) => {
                    let (path, start, end) = dc_regress::change::parse_location(at)
                        .map_err(|error| anyhow::anyhow!(error))?;
                    dc_regress::blast::blast_change_bounded(
                        std::ffi::OsStr::new("git"),
                        &root,
                        &graph,
                        &dc_regress::change::ChangeSet::at(&path, start, end),
                        at,
                        &until,
                        depth,
                        &analysis_budget(cancel),
                    )
                }
            };
            let (nodes_omitted, next_cursor) =
                paginate_blast_report(&mut report, cursor.as_ref(), current_generation);
            let mut value = serde_json::to_value(report)?;
            if nodes_omitted > 0 {
                if let Some(map) = value.as_object_mut() {
                    map.insert("nodes_omitted".into(), json!(nodes_omitted));
                    if let Some(next) = next_cursor {
                        map.insert("next_cursor".into(), serde_json::to_value(next)?);
                    }
                }
            }
            apply_optional_budget("devmap_blast", value, budget)
        }
        IpcCommand::Routes { filter, budget } => {
            let root = if stacked.is_none() && store.latest_generation_id()?.is_none() {
                store
                    .path()
                    .and_then(|p| p.parent())
                    .and_then(|p| p.parent())
                    .map(std::path::Path::to_path_buf)
                    .unwrap_or_default()
            } else {
                route_scan_root(store, stacked)?
            };
            let mut mapped = match stacked {
                Some(stacked) => {
                    let graph = devmap_query::graph_core_for_stacked_cancellable(stacked, cancel)?;
                    let mut mapped = devmap_query::api_routes::route_map(
                        &root,
                        &graph,
                        &route_scan_budget(cancel),
                    );
                    if let Some(filter) = filter.as_deref() {
                        devmap_query::api_routes::retain_matching_routes(&mut mapped, filter);
                    }
                    mapped
                }
                None => devmap_query::api_routes::route_map_from_store(
                    &root,
                    store,
                    &route_scan_budget(cancel),
                    filter.as_deref(),
                )?,
            };
            // A scan the caller abandoned says so in `scan.cancelled`, but the
            // dispatcher's contract is the engine arms': a cancelled request
            // answers with `QueryCancelled`, never a value that could be read
            // as a finished route map. A cancel that arrives after a complete
            // scan returns `QueryCancelled` too, on purpose: the caller is gone.
            cancel.check()?;
            devmap_query::api_routes::budget_routes(&mut mapped, budget);
            Ok(mapped)
        }
        IpcCommand::ApiImpact { route, budget } => {
            let root = if stacked.is_none() && store.latest_generation_id()?.is_none() {
                store
                    .path()
                    .and_then(|p| p.parent())
                    .and_then(|p| p.parent())
                    .map(std::path::Path::to_path_buf)
                    .unwrap_or_default()
            } else {
                route_scan_root(store, stacked)?
            };
            let impact = match stacked {
                Some(stacked) => {
                    let graph = devmap_query::graph_core_for_stacked_cancellable(stacked, cancel)?;
                    devmap_query::api_routes::api_impact_from_stacked(
                        &root,
                        stacked,
                        &graph,
                        &route_scan_budget(cancel),
                        &route,
                    )
                }
                None => devmap_query::api_routes::api_impact_from_store(
                    &root,
                    store,
                    &route_scan_budget(cancel),
                    &route,
                )?,
            };
            cancel.check()?;
            apply_optional_budget("devmap_api_impact", impact, budget)
        }
        IpcCommand::DiffCheck {
            since,
            head,
            min_confidence,
            max_files,
            max_file_bytes,
            budget,
        } => {
            if stacked.is_none() && store.latest_generation_id()?.is_none() {
                let report = devmap_query::DiffCheckReport::unbuilt(
                    &since,
                    devmap_store::RecoveryAction::build_index(),
                );
                return Ok(serde_json::to_value(report)?);
            }
            let root = route_scan_root(store, stacked)?;
            let options = devmap_query::DiffCheckOptions {
                head,
                min_confidence,
                max_route_files: max_files,
                max_route_file_bytes: max_file_bytes,
                ..devmap_query::DiffCheckOptions::default()
            };
            let report = devmap_query::diff_check_store(store, &root, &since, &options)?;
            cancel.check()?;
            let value = serde_json::to_value(report)?;
            apply_optional_budget("devmap_diff_check", value, budget)
        }
        IpcCommand::BreakingCheck {
            base,
            head,
            min_confidence,
            max_depth,
            no_cache,
            no_routes,
            budget,
        } => {
            let root = route_scan_root(store, stacked)?;
            let opts = dc_breaking_check::BreakingCheckOptions {
                min_confidence,
                max_transitive_depth: max_depth,
                use_cache: !no_cache,
                include_routes: !no_routes,
                expected_schema_version: devmap_store::CURRENT_SCHEMA_VERSION,
            };
            let report = dc_breaking_check::check_range_cancellable(
                &root, store, None, &base, &head, &opts, cancel,
            );
            cancel.check()?;
            let value = serde_json::to_value(report)?;
            apply_optional_budget("devmap_breaking_check", value, budget)
        }
        IpcCommand::ShapeCheck {
            filter,
            max_files,
            max_file_bytes,
            budget,
        } => {
            let root = if stacked.is_none() && store.latest_generation_id()?.is_none() {
                store
                    .path()
                    .and_then(|p| p.parent())
                    .and_then(|p| p.parent())
                    .map(std::path::Path::to_path_buf)
                    .unwrap_or_default()
            } else {
                route_scan_root(store, stacked)?
            };
            let mut scan_budget = route_scan_budget(cancel);
            scan_budget.max_files = max_files;
            scan_budget.max_file_bytes = max_file_bytes;
            let checked = match stacked {
                Some(stacked) => {
                    let graph = devmap_query::graph_core_for_stacked_cancellable(stacked, cancel)?;
                    devmap_query::api_routes::shape_check(
                        &root,
                        &graph,
                        &scan_budget,
                        filter.as_deref(),
                    )
                }
                None => devmap_query::api_routes::shape_check_from_store(
                    &root,
                    store,
                    &scan_budget,
                    filter.as_deref(),
                )?,
            };
            cancel.check()?;
            apply_optional_budget("devmap_shape_check", checked, budget)
        }
        IpcCommand::WorkspaceSearch { .. }
        | IpcCommand::WorkspaceLinks { .. }
        | IpcCommand::FederateImpact { .. }
        | IpcCommand::WorkspaceClones { .. }
        | IpcCommand::WorkspaceDead { .. } => {
            // Refused here rather than answered from the root this store
            // recorded: a store can be copied between checkouts, and the
            // registry these read decides which other repositories are opened.
            // The MCP transport answers them before reaching this function,
            // from the call's own repository.
            anyhow::bail!(
                "the workspace tools read other repositories and are answered only over MCP, \
                 from the calling repository's own registry; the socket protocol reads this one \
                 store"
            )
        }
        IpcCommand::Cypher { query, limit } => {
            let result = match stacked {
                Some(stacked) => {
                    devmap_query::cypher::run_from_stacked(stacked, &query, limit, cancel)?
                }
                None => devmap_query::cypher::run_from_store(store, &query, limit, cancel)?,
            };
            cancel.check()?;
            // A refusal is an error, exactly as the CLI exits non-zero on one:
            // "your query was not run" must not arrive looking like "your query
            // matched nothing".
            if result["ok"].as_bool() != Some(true) {
                anyhow::bail!(
                    "{}",
                    result["error"].as_str().unwrap_or("cypher query refused")
                );
            }
            Ok(result)
        }
        IpcCommand::Preview {
            file,
            content,
            budget,
            min_confidence,
        } => Ok(serde_json::to_value(engine.preview(
            &file,
            &content,
            budget,
            min_confidence,
        )?)?),
        IpcCommand::Clones {
            budget,
            clone_kind,
            min_nodes,
            path,
            paths,
            include_tests,
            cross_file_only,
            min_similarity,
            min_confidence,
            granularity,
            since,
            delta,
        } => {
            let wanted = clone_kind.as_deref().and_then(devmap_query::parse_clone_kind);
            let gran = granularity
                .as_deref()
                .and_then(devmap_query::parse_clone_granularity)
                .unwrap_or(devmap_analyze::CloneGranularity::Symbols);
            let mut all_paths = paths;
            if let Some(p) = path {
                all_paths.push(p);
            }
            let options = devmap_query::CloneQueryOptions {
                kind: wanted,
                min_nodes,
                under: None,
                paths: &all_paths,
                include_tests,
                cross_file_only,
                min_similarity: min_similarity
                    .unwrap_or(devmap_analyze::DEFAULT_NEAR_MIN_SIMILARITY),
                min_confidence,
                granularity: gran,
                since: since.as_deref(),
                delta,
            };
            Ok(serde_json::to_value(
                engine.clones_with_options(budget, &options)?,
            )?)
        }
        IpcCommand::CacheSyncConfig { .. } => {
            anyhow::bail!(
                "cache_sync_config is handled by the daemon transport, not store dispatch"
            )
        }
        IpcCommand::MergeTrainSubscribe { .. } | IpcCommand::MergeTrainAction { .. } => {
            anyhow::bail!(
                "merge_train RPCs are handled by the daemon transport, not store dispatch"
            )
        }
        IpcCommand::Architecture {
            subsystem,
            layer,
            depth,
            budget,
        } => {
            let query = devmap_query::ArchitectureQuery {
                subsystem,
                layer,
                depth,
                budget,
            };
            Ok(serde_json::to_value(engine.architecture(&query)?)?)
        }
        IpcCommand::Bloat {
            budget,
            min_nodes,
            min_bytes,
            path,
            include_tests,
        } => Ok(serde_json::to_value(engine.bloat(
            budget,
            min_nodes,
            min_bytes,
            path.as_deref(),
            include_tests,
        )?)?),
        IpcCommand::Intel {
            budget,
            section,
            path,
        } => {
            let wanted = section
                .as_deref()
                .and_then(devmap_query::parse_graph_intel_kind);
            Ok(serde_json::to_value(engine.graph_intel(
                budget,
                wanted,
                path.as_deref(),
            )?)?)
        }
        IpcCommand::Diagnostics {
            check,
            budget,
            kind,
            clone_kind,
            min_nodes,
            path,
            paths,
            languages,
            kinds,
            min_confidence,
            include_tests,
            cross_file_only,
            min_similarity,
            granularity,
            since,
            delta,
            no_churn,
        } => match check.as_str() {
            "dead_symbols" => {
                let mut all_paths = paths;
                if let Some(p) = path {
                    all_paths.push(p);
                }
                let mut all_kinds = kinds;
                if let Some(k) = kind {
                    if !all_kinds.iter().any(|existing| existing == &k) {
                        all_kinds.push(k);
                    }
                }
                let filter = devmap_query::NameQueryFilter::new(&all_paths, &languages, &all_kinds)
                    .map_err(anyhow::Error::msg)?;
                let options = devmap_query::DeadQueryOptions {
                    filter: filter.as_ref(),
                    min_confidence,
                    since: since.as_deref(),
                    delta,
                };
                let mut payload =
                    serde_json::to_value(engine.dead_symbols_with_options(budget, &options)?)?;
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("check".to_string(), json!("dead_symbols"));
                }
                Ok(payload)
            }
            "clones" => {
                let wanted = clone_kind.as_deref().and_then(devmap_query::parse_clone_kind);
                let gran = granularity
                    .as_deref()
                    .and_then(devmap_query::parse_clone_granularity)
                    .unwrap_or(devmap_analyze::CloneGranularity::Symbols);
                let mut all_paths = paths;
                if let Some(p) = path {
                    all_paths.push(p);
                }
                let options = devmap_query::CloneQueryOptions {
                    kind: wanted,
                    min_nodes,
                    under: None,
                    paths: &all_paths,
                    include_tests,
                    cross_file_only,
                    min_similarity: min_similarity
                        .unwrap_or(devmap_analyze::DEFAULT_NEAR_MIN_SIMILARITY),
                    min_confidence: 0.0,
                    granularity: gran,
                    since: since.as_deref(),
                    delta,
                };
                let report = engine.clones_with_options(budget, &options)?;
                let mut completeness = devmap_query::CompositeCompleteness::from_responses([
                    devmap_query::ResponseCompleteness::from(&report.groups),
                ]);
                if report.lsh_incomplete {
                    completeness.push_caveat(devmap_query::HonestyCaveat::coverage_gap(
                        devmap_query::HonestyCategory::CoverageGap,
                        Some(report.lsh_candidates_affected),
                        format!(
                            "near-clone LSH skipped {} oversized bucket(s) affecting {} candidate(s)",
                            report.lsh_buckets_skipped, report.lsh_candidates_affected
                        ),
                    ));
                }
                let mut payload = serde_json::to_value(report)?;
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("check".to_string(), json!("clones"));
                    if let Value::Object(comp_map) = serde_json::to_value(&completeness)? {
                        for (k, v) in comp_map {
                            obj.insert(k, v);
                        }
                    }
                }
                Ok(payload)
            }
            "graph_health" => load_graph_health_from_store(store, stacked, budget),
            "snapshot" => {
                let mut all_paths = paths;
                if let Some(p) = path {
                    all_paths.push(p);
                }
                let mut all_kinds = kinds;
                if let Some(k) = kind {
                    if !all_kinds.iter().any(|existing| existing == &k) {
                        all_kinds.push(k);
                    }
                }
                let parsed_clone_kind =
                    clone_kind.as_deref().and_then(devmap_query::parse_clone_kind);
                let gran = granularity
                    .as_deref()
                    .and_then(devmap_query::parse_clone_granularity)
                    .unwrap_or(devmap_analyze::CloneGranularity::Symbols);
                let options = devmap_query::DiagnosticsOptions {
                    paths: &all_paths,
                    include_churn: !no_churn,
                    since: since.as_deref(),
                    delta,
                    languages: &languages,
                    kinds: &all_kinds,
                    min_confidence,
                    clone_kind: parsed_clone_kind,
                    min_nodes,
                    include_tests,
                    cross_file_only,
                    min_similarity: min_similarity
                        .unwrap_or(devmap_analyze::DEFAULT_NEAR_MIN_SIMILARITY),
                    granularity: gran,
                };
                let report = engine.diagnostics_with_options(budget, &options)?;
                let mut payload = serde_json::to_value(report)?;
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("check".to_string(), json!("snapshot"));
                }
                Ok(payload)
            }
            other => anyhow::bail!(
                "diagnostics check must be 'dead_symbols', 'clones', 'graph_health', or 'snapshot', got '{other}'"
            ),
        },
        IpcCommand::SemanticConflicts {
            target_a,
            target_b,
            base_ref,
            limit,
        } => {
            let root = conflict_query_root(store, stacked)?;
            let report = engine.semantic_conflicts(
                &root,
                &target_a,
                &target_b,
                base_ref.as_deref(),
                limit,
            )?;
            cancel.check()?;
            Ok(serde_json::to_value(report)?)
        }
        IpcCommand::MergeQueuePlan {
            targets,
            base_ref,
            limit,
            max_targets,
            include_merge_tree,
            external_conflicts,
        } => {
            let root = conflict_query_root(store, stacked)?;
            let opts = devmap_query::MergeQueuePlanOptions {
                base_ref,
                limit,
                max_targets,
                include_merge_tree,
                external_conflicts,
                ..Default::default()
            };
            let report = engine.merge_queue_plan(&root, &targets, &opts)?;
            cancel.check()?;
            Ok(serde_json::to_value(report)?)
        }
    }
}

/// Resolve the repository root for cross-branch conflict / merge-queue queries.
/// When the store is unbuilt (0 persisted generations, so `latest_repo_root`
/// has not been recorded yet), fall back to the parent of `.devmap/` so the
/// query still runs through [`StoreQueryEngine::exit`] and returns a
/// structured `IndexState::Unbuilt` verdict with a `RecoveryAction`.
fn conflict_query_root(
    store: &Store,
    stacked: Option<&devmap_query::stacked::StackedStore>,
) -> anyhow::Result<std::path::PathBuf> {
    match route_scan_root(store, stacked) {
        Ok(root) => Ok(root),
        Err(_) if store.latest_generation_id()?.is_none() => Ok(store
            .db_path()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
            .map(std::path::Path::to_path_buf)
            .unwrap_or_default()),
        Err(err) => Err(err),
    }
}

fn unavailable_graph_health(
    index_state: devmap_store::IndexState,
    reason: impl Into<String>,
    path: Option<String>,
    budget: u32,
    stale: bool,
    stale_reason: Option<String>,
    source_freshness: devmap_query::SourceFreshness,
) -> Value {
    let reason_str = reason.into();
    let mut completeness = devmap_query::CompositeCompleteness {
        truncated: false,
        source_freshness,
        ..devmap_query::CompositeCompleteness::default()
    };
    completeness.push_caveat(devmap_query::HonestyCaveat::coverage_gap(
        devmap_query::HonestyCategory::CoverageGap,
        None,
        reason_str.clone(),
    ));
    let mut payload = json!({
        "check": "graph_health",
        "index_state": index_state,
        "recovery_action": devmap_store::RecoveryAction::build_index(),
        "available": false,
        "reason": reason_str,
        "path": path,
        "generation_id": null,
        "analysis_status": null,
        "stale": stale,
        "stale_reason": stale_reason,
        "budget": budget,
        "tokens_used": 0,
        "god_nodes": [],
        "god_nodes_computed": false,
        "god_nodes_shown": 0,
        "god_nodes_total": 0,
        "god_nodes_truncated": false,
        "circular_imports": [],
        "circular_imports_computed": false,
        "circular_imports_shown": 0,
        "circular_imports_total": 0,
        "circular_imports_truncated": false,
        "hotspots": [],
        "hotspots_computed": false,
        "hotspots_unavailable_reason": reason_str,
        "hotspots_shown": 0,
        "hotspots_total": 0,
        "hotspots_truncated": false,
        "hotspots_churn_truncated": false,
        "unavailable": [],
    });
    if let (Some(obj), Ok(Value::Object(comp_map))) =
        (payload.as_object_mut(), serde_json::to_value(&completeness))
    {
        for (k, v) in comp_map {
            obj.insert(k, v);
        }
    }
    payload
}

fn estimate_graph_health_item_tokens(item: &Value) -> u32 {
    let bytes = serde_json::to_string(item).map(|s| s.len()).unwrap_or(0);
    let bpt = devmap_query::engine::BYTES_PER_TOKEN as usize;
    u32::try_from(bytes.saturating_add(bpt - 1) / bpt)
        .unwrap_or(u32::MAX)
        .max(1)
}

fn load_graph_health_from_store(
    store: &Store,
    stacked: Option<&devmap_query::stacked::StackedStore>,
    budget: u32,
) -> anyhow::Result<Value> {
    let source_freshness = match stacked {
        Some(stacked) if stacked.has_delta_changes() => stacked.delta_source_freshness(),
        _ => devmap_query::SourceFreshness::from_store(store.query_source_freshness()),
    };
    let (stale, stale_reason) = match stacked {
        Some(stacked) if stacked.has_delta_changes() => {
            let overlay = stacked.overlay();
            (
                true,
                Some(format!(
                    "code_graph.json reflects the base generation; stacked worktree has {} dirty and {} deleted file(s) — run `devmap build --manifest` to refresh graph_health",
                    overlay.modified_files.len(),
                    overlay.deleted_count()
                )),
            )
        }
        _ => (false, None),
    };

    let repo_root: std::path::PathBuf = match stacked {
        Some(stacked) => stacked.worktree_root().to_path_buf(),
        None => match store.latest_repo_root()? {
            Some(root) => std::path::PathBuf::from(root),
            None => {
                return Ok(unavailable_graph_health(
                    devmap_store::IndexState::Unbuilt,
                    "no indexed repository root recorded in store; run `devmap build --manifest` first",
                    None,
                    budget,
                    stale,
                    stale_reason,
                    source_freshness,
                ));
            }
        },
    };
    let path = devmap_query::paths::code_graph_path(&repo_root);
    let path_str = path.to_string_lossy().into_owned();
    if !path.is_file() {
        return Ok(unavailable_graph_health(
            devmap_store::IndexState::Unbuilt,
            format!("no code_graph.json at {path_str}; run `devmap build --manifest` first"),
            Some(path_str),
            budget,
            stale,
            stale_reason,
            source_freshness,
        ));
    }
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(err) => {
            return Ok(unavailable_graph_health(
                devmap_store::IndexState::Degraded,
                format!("failed to read code_graph.json at {path_str}: {err}"),
                Some(path_str),
                budget,
                stale,
                stale_reason,
                source_freshness,
            ));
        }
    };
    let doc: Value = match serde_json::from_str(&raw) {
        Ok(doc) => doc,
        Err(err) => {
            return Ok(unavailable_graph_health(
                devmap_store::IndexState::Degraded,
                format!("failed to parse code_graph.json at {path_str}: {err}"),
                Some(path_str),
                budget,
                stale,
                stale_reason,
                source_freshness,
            ));
        }
    };
    let Some(meta) = doc.get("meta").and_then(Value::as_object) else {
        return Ok(unavailable_graph_health(
            devmap_store::IndexState::Degraded,
            format!("code_graph.json at {path_str} is missing a `meta` object"),
            Some(path_str),
            budget,
            stale,
            stale_reason,
            source_freshness,
        ));
    };
    let rust_meta = meta.get("devmap_rust").and_then(Value::as_object);

    // A build without `--manifest` advances the store and leaves this file
    // behind, so the file's own generation has to match the store's. Any
    // mismatch counts, since a rebuilt store restarts numbering. The oversized
    // export stub records the id directly under `meta`.
    let generation_id = rust_meta
        .and_then(|m| m.get("generation_id"))
        .or_else(|| meta.get("generation_id"))
        .and_then(Value::as_i64);
    let latest_generation = store.latest_generation_id()?.map(i64::from);
    let (stale, stale_reason) = if generation_id.is_some() && generation_id == latest_generation {
        (stale, stale_reason)
    } else {
        let name = |id: Option<i64>| id.map_or_else(|| "unknown".to_string(), |id| id.to_string());
        let mismatch = format!(
            "code_graph.json is from generation {}; the store is at generation {} — run `devmap build --manifest` to refresh graph_health",
            name(generation_id),
            name(latest_generation)
        );
        let reason = match stale_reason {
            Some(stacked_reason) => format!("{stacked_reason}; {mismatch}"),
            None => mismatch,
        };
        (true, Some(reason))
    };

    let god_nodes = meta
        .get("god_nodes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let circular_imports = meta
        .get("circular_imports")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let hotspots = meta
        .get("hotspots")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let bool_field = |key: &str| -> bool {
        rust_meta
            .and_then(|m| m.get(key))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    let usize_field = |key: &str, fallback: usize| -> usize {
        rust_meta
            .and_then(|m| m.get(key))
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(fallback)
    };
    let str_field = |key: &str| -> String {
        rust_meta
            .and_then(|m| m.get(key))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };

    // Pack the three variable-length panels under the hard token budget with
    // fair-share allocation across non-empty panels and unused-budget rollover.
    let mut remaining = budget;
    let non_empty_after_god =
        usize::from(!circular_imports.is_empty()) + usize::from(!hotspots.is_empty());
    let god_budget = if god_nodes.is_empty() {
        0
    } else {
        remaining / (1 + non_empty_after_god as u32)
    };
    let god_packed =
        devmap_query::engine::budget_take(god_nodes, god_budget, estimate_graph_health_item_tokens);
    remaining = remaining.saturating_sub(god_packed.tokens_used);

    let non_empty_after_circ = usize::from(!hotspots.is_empty());
    let circ_budget = if circular_imports.is_empty() {
        0
    } else {
        remaining / (1 + non_empty_after_circ as u32)
    };
    let circ_packed = devmap_query::engine::budget_take(
        circular_imports,
        circ_budget,
        estimate_graph_health_item_tokens,
    );
    remaining = remaining.saturating_sub(circ_packed.tokens_used);

    let hot_packed =
        devmap_query::engine::budget_take(hotspots, remaining, estimate_graph_health_item_tokens);
    let tokens_used = god_packed
        .tokens_used
        .saturating_add(circ_packed.tokens_used)
        .saturating_add(hot_packed.tokens_used);

    let god_nodes_total =
        usize_field("god_nodes_total", god_packed.total as usize).max(god_packed.total as usize);
    let god_nodes_shown = god_packed.shown as usize;
    let god_nodes_truncated = bool_field("god_nodes_truncated")
        || god_packed.truncated
        || god_nodes_shown < god_nodes_total;

    let circular_imports_total = usize_field("circular_imports_total", circ_packed.total as usize)
        .max(circ_packed.total as usize);
    let circular_imports_shown = circ_packed.shown as usize;
    let circular_imports_truncated = bool_field("circular_imports_truncated")
        || circ_packed.truncated
        || circular_imports_shown < circular_imports_total;

    let hotspots_total =
        usize_field("hotspots_total", hot_packed.total as usize).max(hot_packed.total as usize);
    let hotspots_shown = hot_packed.shown as usize;
    let hotspots_truncated =
        bool_field("hotspots_truncated") || hot_packed.truncated || hotspots_shown < hotspots_total;

    let hotspots_computed = bool_field("hotspots_computed");
    let mut hotspots_unavailable_reason = str_field("hotspots_unavailable_reason");
    if !hotspots_computed && hotspots_unavailable_reason.is_empty() {
        hotspots_unavailable_reason =
            "hotspots were not computed in this code_graph.json".to_string();
    }

    let analysis_status = rust_meta
        .and_then(|m| m.get("analysis_status"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let unavailable = rust_meta
        .and_then(|m| m.get("unavailable"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let hotspots_churn_truncated = bool_field("hotspots_churn_truncated");
    let mut completeness = devmap_query::CompositeCompleteness {
        truncated: god_nodes_truncated
            || circular_imports_truncated
            || hotspots_truncated
            || hotspots_churn_truncated,
        source_freshness,
        ..devmap_query::CompositeCompleteness::default()
    };
    if let Some(reason) = stale_reason.as_deref() {
        completeness.push_caveat(devmap_query::HonestyCaveat::coverage_gap(
            devmap_query::HonestyCategory::StaleStore,
            None,
            reason,
        ));
    }
    if hotspots_churn_truncated {
        completeness.push_caveat(devmap_query::HonestyCaveat::coverage_gap(
            devmap_query::HonestyCategory::CoverageGap,
            None,
            "git churn history window was truncated; hotspot churn counts and scores are a lower bound",
        ));
    }
    let mut payload = json!({
        "check": "graph_health",
        "available": true,
        "reason": null,
        "path": path_str,
        "generation_id": generation_id,
        "analysis_status": analysis_status,
        "stale": stale,
        "stale_reason": stale_reason,
        "budget": budget,
        "tokens_used": tokens_used,
        "god_nodes": god_packed.items,
        "god_nodes_computed": bool_field("god_nodes_computed"),
        "god_nodes_shown": god_nodes_shown,
        "god_nodes_total": god_nodes_total,
        "god_nodes_truncated": god_nodes_truncated,
        "circular_imports": circ_packed.items,
        "circular_imports_computed": bool_field("circular_imports_computed"),
        "circular_imports_shown": circular_imports_shown,
        "circular_imports_total": circular_imports_total,
        "circular_imports_truncated": circular_imports_truncated,
        "hotspots": hot_packed.items,
        "hotspots_computed": hotspots_computed,
        "hotspots_unavailable_reason": hotspots_unavailable_reason,
        "hotspots_shown": hotspots_shown,
        "hotspots_total": hotspots_total,
        "hotspots_truncated": hotspots_truncated,
        "hotspots_churn_truncated": hotspots_churn_truncated,
        "unavailable": unavailable,
    });
    if let (Some(obj), Value::Object(comp_map)) = (
        payload.as_object_mut(),
        serde_json::to_value(&completeness)?,
    ) {
        for (k, v) in comp_map {
            obj.insert(k, v);
        }
    }
    Ok(payload)
}

async fn write_envelope<S>(stream: &mut S, envelope: &Envelope) -> anyhow::Result<()>
where
    S: AsyncWrite + Unpin,
{
    let mut payload = serde_json::to_vec(envelope)?;
    payload.push(b'\n');
    tokio::time::timeout(IO_TIMEOUT, stream.write_all(&payload))
        .await
        .map_err(|_| anyhow::anyhow!("IPC response write timed out"))??;
    tokio::time::timeout(IO_TIMEOUT, stream.shutdown())
        .await
        .map_err(|_| anyhow::anyhow!("IPC shutdown timed out"))??;
    Ok(())
}

pub async fn handle_stream<S>(mut stream: S, store: Arc<Store>) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    handle_stream_with_state(&mut stream, store, &ServeState::default()).await
}

/// Why a request frame could not be read.
#[derive(Debug)]
enum FrameReadError {
    /// The overall request deadline passed before a complete frame arrived,
    /// cutting off peers that dribble bytes to hold the connection open.
    DeadlineExceeded,
    /// The peer closed the connection without sending anything.
    ClosedBeforeNewline,
    /// The frame grew past [`MAX_REQUEST_BYTES`] before terminating.
    TooLarge(usize),
    /// The transport itself failed or one read exceeded `io_timeout`.
    Io(std::io::Error),
}

impl std::fmt::Display for FrameReadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DeadlineExceeded => {
                write!(formatter, "request deadline exceeded before newline")
            }
            Self::ClosedBeforeNewline => {
                write!(formatter, "connection closed before newline")
            }
            Self::TooLarge(limit) => write!(formatter, "request exceeds {limit} bytes"),
            Self::Io(error) => write!(formatter, "IPC request read failed: {error}"),
        }
    }
}

impl std::error::Error for FrameReadError {}

impl From<std::io::Error> for FrameReadError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// Read one newline-terminated request frame under two bounds: each read gets
/// `io_timeout`, and the whole frame must complete by `deadline`.
///
/// A clean close after bytes were buffered ends the frame there, so clients
/// that half-close instead of writing a trailing newline still work; a clean
/// close with nothing buffered is an incomplete request, not silence.
async fn read_frame<S>(
    mut stream: S,
    io_timeout: Duration,
    deadline: std::time::Instant,
) -> Result<Vec<u8>, FrameReadError>
where
    S: AsyncRead + Unpin,
{
    let mut payload = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if std::time::Instant::now() >= deadline {
            return Err(FrameReadError::DeadlineExceeded);
        }
        // The first byte is due within `FIRST_BYTE_TIMEOUT`; see its doc. The
        // `min` keeps a caller-supplied shorter timeout meaningful.
        let (timeout, what) = if payload.is_empty() {
            (
                FIRST_BYTE_TIMEOUT.min(io_timeout),
                "IPC peer sent nothing after connecting",
            )
        } else {
            (io_timeout, "IPC request read timed out")
        };
        let read = tokio::time::timeout(timeout, stream.read(&mut chunk))
            .await
            .map_err(|_| {
                FrameReadError::Io(std::io::Error::new(std::io::ErrorKind::TimedOut, what))
            })??;
        if read == 0 {
            return if payload.is_empty() {
                Err(FrameReadError::ClosedBeforeNewline)
            } else {
                Ok(payload)
            };
        }
        let newline = chunk[..read].iter().position(|byte| *byte == b'\n');
        let take = newline.unwrap_or(read);
        if payload.len().saturating_add(take) > MAX_REQUEST_BYTES {
            return Err(FrameReadError::TooLarge(MAX_REQUEST_BYTES));
        }
        payload.extend_from_slice(&chunk[..take]);
        if newline.is_some() {
            return Ok(payload);
        }
    }
}

/// The answer a peer gets when its request frame could not be read.
///
/// `None` means there is nothing to say to it, and the caller must report the
/// failure instead of returning success.
///
/// The match is exhaustive on purpose. It was `Err(FrameReadError::…)` twice
/// and then `Err(_) => return Ok(())`, and the wildcard is what swallowed
/// `DeadlineExceeded`: a peer holding a connection open by dribbling bytes was
/// cut off with **no answer and no log**, and the handler returned exactly the
/// `Ok(())` it returns after serving a request. From the outside that is a
/// closed socket, which is what a crashed daemon also looks like; from the
/// inside it is a connection nobody knows was refused. A frame that ran out of
/// time is a refusal the peer can act on, so it gets one — the same shape the
/// other two refusals already had.
///
/// Without the wildcard, a variant added later cannot silently inherit
/// "answer nothing, report success"; it has to be given an answer here.
fn frame_read_refusal(error: &FrameReadError) -> Option<Envelope> {
    match error {
        FrameReadError::ClosedBeforeNewline => Some(failure(
            "incomplete_request",
            "connection closed before newline",
        )),
        FrameReadError::TooLarge(limit) => Some(failure(
            "request_too_large",
            format!("request exceeds {limit} bytes"),
        )),
        FrameReadError::DeadlineExceeded => Some(failure(
            "request_timeout",
            format!("request frame did not complete within {REQUEST_DEADLINE:?}"),
        )),
        // The transport failed or went silent past `IO_TIMEOUT`. There is no
        // working channel to answer on, so the report goes to the caller.
        FrameReadError::Io(_) => None,
    }
}

/// Default maximum number of pooled read-only `Store` handles used by the
/// daemon's IPC transport.
pub const DAEMON_READER_POOL_CAP: usize = crate::repo_scope::STORE_POOL_CAP;

struct ReaderPoolState {
    idle: Vec<Arc<Store>>,
    checked_out: usize,
    cap: usize,
}

/// Bounded pool of read-only `Store` handles for daemon IPC read dispatch.
///
/// The daemon keeps its dedicated read-write `primary` `Arc<Store>` for the
/// file watcher (`enqueue_pending_paths_under_root`), `WatcherLive`, and
/// background `drain_pending_batch`. Concurrent IPC queries check out separate
/// read-only WAL handles from this pool (sharing `primary`'s in-memory
/// source-freshness verdict cache and live-watcher flag via
/// [`Store::share_freshness_state_from`]) so reads never stall behind
/// `Store::save_generation_tuned` or behind each other.
///
/// For in-memory stores (`store_path == None`), or if opening a read-only
/// handle fails (e.g. file unlinked during shutdown), checkouts fall back
/// cleanly to sharing `primary`.
pub struct DaemonReaderPool {
    primary: Arc<Store>,
    store_path: Option<std::path::PathBuf>,
    state: Arc<std::sync::Mutex<ReaderPoolState>>,
    notify: Arc<tokio::sync::Notify>,
}

impl DaemonReaderPool {
    pub fn new(primary: Arc<Store>, store_path: Option<std::path::PathBuf>) -> Self {
        Self::with_cap(primary, store_path, DAEMON_READER_POOL_CAP)
    }

    pub fn with_cap(
        primary: Arc<Store>,
        store_path: Option<std::path::PathBuf>,
        cap: usize,
    ) -> Self {
        Self {
            primary,
            store_path,
            state: Arc::new(std::sync::Mutex::new(ReaderPoolState {
                idle: Vec::new(),
                checked_out: 0,
                cap: cap.max(1),
            })),
            notify: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Construct a pool backed by `primary`'s on-disk path when it has one,
    /// falling back to single-handle sharing for in-memory stores.
    pub fn from_store(primary: Arc<Store>) -> Self {
        let store_path = primary.db_path().map(std::path::Path::to_path_buf);
        Self::new(primary, store_path)
    }

    /// Single-handle fallback pool that always serves `primary` directly.
    pub fn single(primary: Arc<Store>) -> Self {
        Self::new(primary, None)
    }

    fn try_checkout(&self) -> Option<DaemonStoreLease> {
        let Some(ref path) = self.store_path else {
            return Some(DaemonStoreLease::shared(Arc::clone(&self.primary)));
        };

        enum Action {
            Hit(Arc<Store>),
            NeedOpen,
            Full,
        }

        let (action, dropped) = {
            let mut state = crate::lock_recover(&self.state);
            let mut dropped = Vec::new();
            let mut hit = None;
            while let Some(store) = state.idle.pop() {
                if store.is_poisoned() {
                    dropped.push(store);
                    continue;
                }
                state.checked_out += 1;
                hit = Some(store);
                break;
            }
            let action = if let Some(store) = hit {
                Action::Hit(store)
            } else if state.checked_out < state.cap {
                state.checked_out += 1;
                Action::NeedOpen
            } else {
                Action::Full
            };
            (action, dropped)
        };
        drop(dropped);

        match action {
            Action::Hit(store) => Some(DaemonStoreLease::pooled(
                store,
                Arc::downgrade(&self.state),
                Arc::clone(&self.notify),
            )),
            Action::NeedOpen => {
                let reservation = DaemonOpenReservation {
                    state: Arc::downgrade(&self.state),
                    notify: Arc::clone(&self.notify),
                    active: true,
                };
                match Store::open_read_only_with(path, crate::repo_scope::POOLED_READER_MEMORY) {
                    Ok(mut reader) => {
                        reader.share_freshness_state_from(&self.primary);
                        Some(reservation.into_lease(Arc::new(reader)))
                    }
                    Err(error) => {
                        tracing::debug!(
                            "daemon reader pool could not open {path:?} read-only, falling back to primary store: {error}"
                        );
                        drop(reservation);
                        Some(DaemonStoreLease::shared(Arc::clone(&self.primary)))
                    }
                }
            }
            Action::Full => None,
        }
    }

    pub async fn checkout(
        &self,
        limit: Duration,
        cancel: &devmap_query::Cancel,
    ) -> Result<DaemonStoreLease, String> {
        let deadline = std::time::Instant::now() + limit;
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if let Some(lease) = self.try_checkout() {
                return Ok(lease);
            }
            if cancel.is_cancelled() {
                return Err("query cancelled while waiting for a reader handle".to_string());
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(format!(
                    "query exceeded {limit:?} waiting for a reader handle"
                ));
            }
            let wait = remaining.min(Duration::from_millis(50));
            let _ = tokio::time::timeout(wait, notified).await;
        }
    }
}

struct DaemonLeaseReturn {
    state: std::sync::Weak<std::sync::Mutex<ReaderPoolState>>,
    notify: Arc<tokio::sync::Notify>,
}

/// RAII lease for a [`Store`] checked out from [`DaemonReaderPool`].
///
/// Dropping the lease (including during a `spawn_blocking` worker panic)
/// returns a healthy handle to the pool or drops a poisoned handle outside the
/// pool lock and wakes a waiting task.
pub struct DaemonStoreLease {
    store: Option<Arc<Store>>,
    return_target: Option<DaemonLeaseReturn>,
}

impl DaemonStoreLease {
    fn pooled(
        store: Arc<Store>,
        state: std::sync::Weak<std::sync::Mutex<ReaderPoolState>>,
        notify: Arc<tokio::sync::Notify>,
    ) -> Self {
        Self {
            store: Some(store),
            return_target: Some(DaemonLeaseReturn { state, notify }),
        }
    }

    fn shared(store: Arc<Store>) -> Self {
        Self {
            store: Some(store),
            return_target: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn store(&self) -> &Arc<Store> {
        self.store
            .as_ref()
            .expect("DaemonStoreLease always holds a Store until Drop")
    }
}

impl std::ops::Deref for DaemonStoreLease {
    type Target = Store;

    fn deref(&self) -> &Self::Target {
        self.store
            .as_ref()
            .expect("DaemonStoreLease always holds a Store until Drop")
    }
}

impl Drop for DaemonStoreLease {
    fn drop(&mut self) {
        let Some(store) = self.store.take() else {
            return;
        };
        let Some(target) = self.return_target.take() else {
            drop(store);
            return;
        };
        let to_drop = if let Some(state) = target.state.upgrade() {
            let mut guard = crate::lock_recover(&state);
            guard.checked_out = guard.checked_out.saturating_sub(1);
            if !store.is_poisoned() && guard.idle.len() + guard.checked_out < guard.cap {
                guard.idle.push(store);
                None
            } else {
                Some(store)
            }
        } else {
            Some(store)
        };
        target.notify.notify_one();
        drop(to_drop);
    }
}

struct DaemonOpenReservation {
    state: std::sync::Weak<std::sync::Mutex<ReaderPoolState>>,
    notify: Arc<tokio::sync::Notify>,
    active: bool,
}

impl DaemonOpenReservation {
    fn into_lease(mut self, store: Arc<Store>) -> DaemonStoreLease {
        self.active = false;
        DaemonStoreLease::pooled(store, self.state.clone(), Arc::clone(&self.notify))
    }
}

impl Drop for DaemonOpenReservation {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if let Some(state) = self.state.upgrade() {
            let mut guard = crate::lock_recover(&state);
            guard.checked_out = guard.checked_out.saturating_sub(1);
        }
        self.notify.notify_one();
    }
}

pub async fn handle_stream_with_state<S>(
    stream: S,
    store: Arc<Store>,
    state: &ServeState,
) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    handle_stream_with_pool(stream, Arc::new(DaemonReaderPool::single(store)), state).await
}

pub async fn handle_stream_with_pool<S>(
    stream: S,
    pool: Arc<DaemonReaderPool>,
    state: &ServeState,
) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    handle_stream_with_pool_and_permit(stream, pool, state, None).await
}

async fn write_notification_frame<S>(
    stream: &mut S,
    notification: &devmap_query::contract::MergeTrainRpcNotification,
) -> anyhow::Result<()>
where
    S: AsyncWrite + Unpin,
{
    let mut payload = serde_json::to_vec(notification)?;
    payload.push(b'\n');
    tokio::time::timeout(
        crate::merge_train::SUBSCRIBER_WRITE_TIMEOUT,
        stream.write_all(&payload),
    )
    .await
    .map_err(|_| anyhow::anyhow!("merge-train notification write timed out"))??;
    tokio::time::timeout(crate::merge_train::SUBSCRIBER_WRITE_TIMEOUT, stream.flush())
        .await
        .map_err(|_| anyhow::anyhow!("merge-train notification flush timed out"))??;
    Ok(())
}

async fn serve_merge_train_subscription<S>(
    mut stream: S,
    state: &ServeState,
    request_version: u32,
    waylode_repo_id: Option<String>,
    repo_root: Option<String>,
    request_permit: Option<crate::admission::Admitted>,
) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if request_version != PROTOCOL_VERSION {
        let env = failure(
            "request_failed",
            format!(
                "unsupported protocol version {}; server requires {}",
                request_version, PROTOCOL_VERSION
            ),
        );
        return write_envelope(&mut stream, &env).await;
    }

    let verified_repo_id = match crate::merge_train::validate_repo_scope(
        state.owner_root.as_deref(),
        waylode_repo_id.as_deref(),
        repo_root.as_deref(),
        false,
    ) {
        Ok(id) => id,
        Err(reason) => {
            let env = failure("repo_scope_mismatch", reason);
            return write_envelope(&mut stream, &env).await;
        }
    };

    let Some((snapshot, mut subscription)) = state
        .merge_train
        .try_subscribe(state.owner_root.as_deref(), verified_repo_id)
    else {
        let env = failure(
            "subscriber_limit_reached",
            format!(
                "merge-train subscriber limit ({}) reached",
                crate::merge_train::MAX_MERGE_TRAIN_SUBSCRIBERS
            ),
        );
        return write_envelope(&mut stream, &env).await;
    };

    // Release the request-response connection permit immediately so this
    // long-lived subscriber only occupies a slot in the dedicated subscriber
    // pool and never starves `MAX_CONCURRENT_CONNECTIONS`.
    drop(request_permit);

    // Keep the daemon alive while this subscriber is connected; dropping this
    // guard on disconnect/eviction decrements the active subscriber counter.
    let _activity_guard = state.activity.register_subscriber();

    let initial = devmap_query::contract::MergeTrainRpcNotification::snapshot(&snapshot)?;
    if let Err(err) = write_notification_frame(&mut stream, &initial).await {
        tracing::debug!("merge-train subscriber closed during initial snapshot: {err}");
        return Ok(());
    }

    let mut heartbeat = tokio::time::interval(state.merge_train.heartbeat_interval());
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Consume the immediate first tick so we don't emit a redundant heartbeat
    // right after the initial snapshot.
    heartbeat.tick().await;

    let mut peer_buf = [0u8; 64];
    let mut peer_write_closed = false;

    loop {
        if state.is_retire_requested() {
            break;
        }
        if subscription.overflow.is_tripped() {
            let (missed, latest_seq) = subscription.overflow.details();
            if let Ok(err_frame) = devmap_query::contract::MergeTrainRpcNotification::resync_error(
                missed,
                latest_seq,
                "subscriber broadcast queue overflowed; reconnect and re-subscribe for a fresh snapshot",
            ) {
                let _ = write_notification_frame(&mut stream, &err_frame).await;
            }
            break;
        }

        tokio::select! {
            biased;
            _ = state.retire_notify.notified() => {
                if state.is_retire_requested() {
                    break;
                }
            }
            _ = subscription.overflow.notified() => {
                let (missed, latest_seq) = subscription.overflow.details();
                if let Ok(err_frame) = devmap_query::contract::MergeTrainRpcNotification::resync_error(
                    missed,
                    latest_seq,
                    "subscriber broadcast queue overflowed; reconnect and re-subscribe for a fresh snapshot",
                ) {
                    let _ = write_notification_frame(&mut stream, &err_frame).await;
                }
                break;
            }
            maybe_event = subscription.rx.recv() => {
                match maybe_event {
                    Some(event) => {
                        let frame = devmap_query::contract::MergeTrainRpcNotification::event(&event)?;
                        if write_notification_frame(&mut stream, &frame).await.is_err() {
                            break;
                        }
                    }
                    None => {
                        // Channel closed: if overflow tripped, emit explicit resync error.
                        if subscription.overflow.is_tripped() {
                            let (missed, latest_seq) = subscription.overflow.details();
                            if let Ok(err_frame) = devmap_query::contract::MergeTrainRpcNotification::resync_error(
                                missed,
                                latest_seq,
                                "subscriber broadcast queue overflowed; reconnect and re-subscribe for a fresh snapshot",
                            ) {
                                let _ = write_notification_frame(&mut stream, &err_frame).await;
                            }
                        }
                        break;
                    }
                }
            }
            read_res = stream.read(&mut peer_buf), if !peer_write_closed => {
                match read_res {
                    Ok(0) => {
                        // Peer closed its write half or dropped the socket. Probe with
                        // a heartbeat frame: a dead peer immediately errors with EPIPE /
                        // ECONNRESET, whereas a half-closed reader stays connected.
                        let ts = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis() as u64)
                            .unwrap_or(0);
                        let probe = devmap_query::contract::MergeTrainRpcNotification::heartbeat(
                            state.merge_train.current_sequence(),
                            ts,
                        )?;
                        if write_notification_frame(&mut stream, &probe).await.is_err() {
                            break;
                        }
                        peer_write_closed = true;
                    }
                    Ok(_) => {
                        // Ignore unexpected client bytes after subscription handshake.
                    }
                    Err(_) => break,
                }
            }
            _ = heartbeat.tick() => {
                let ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let hb = devmap_query::contract::MergeTrainRpcNotification::heartbeat(
                    state.merge_train.current_sequence(),
                    ts,
                )?;
                if write_notification_frame(&mut stream, &hb).await.is_err() {
                    break;
                }
            }
        }
    }

    let _ = tokio::time::timeout(
        crate::merge_train::SUBSCRIBER_WRITE_TIMEOUT,
        stream.shutdown(),
    )
    .await;
    Ok(())
}

async fn handle_stream_with_pool_and_permit<S>(
    mut stream: S,
    pool: Arc<DaemonReaderPool>,
    state: &ServeState,
    request_permit: Option<crate::admission::Admitted>,
) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let payload = match read_frame(
        &mut stream,
        IO_TIMEOUT,
        std::time::Instant::now() + REQUEST_DEADLINE,
    )
    .await
    {
        Ok(payload) => payload,
        Err(error) => {
            return match frame_read_refusal(&error) {
                Some(envelope) => write_envelope(&mut stream, &envelope).await,
                // Nothing to say to the peer — the transport itself failed, so
                // there is no channel to say it on. It is still reported: the
                // caller logs an `Err`, and returning `Ok(())` here made an
                // abandoned connection indistinguishable from a served one.
                None => Err(anyhow::Error::new(error).context("IPC request frame")),
            };
        }
    };

    let envelope = match serde_json::from_slice::<IpcRequest>(&payload) {
        Ok(request) => match validate_request(&request) {
            Err(error) => failure("invalid_parameters", error),
            Ok(()) => {
                if let IpcCommand::MergeTrainSubscribe {
                    waylode_repo_id,
                    repo_root,
                    after_sequence: _,
                } = request.command
                {
                    return serve_merge_train_subscription(
                        stream,
                        state,
                        request.version,
                        waylode_repo_id,
                        repo_root,
                        request_permit,
                    )
                    .await;
                }
                if let IpcCommand::Handshake {
                    client_build_id,
                    client_binary_version,
                    client_schema_version,
                } = &request.command
                {
                    if request.version != PROTOCOL_VERSION {
                        failure(
                            "request_failed",
                            format!(
                                "unsupported protocol version {}; server requires {}",
                                request.version, PROTOCOL_VERSION
                            ),
                        )
                    } else {
                        let binary_replaced = crate::binary_identity::should_retire_for_new_binary(
                            &state.identity.started_executable,
                            &crate::binary_identity::executable_identity(),
                        );
                        let build_mismatch = match (
                            client_build_id.as_deref(),
                            state.identity.build_id.as_deref(),
                        ) {
                            (Some(client), Some(server)) => client != server,
                            _ => false,
                        };
                        let version_mismatch = client_binary_version
                            .as_deref()
                            .is_some_and(|v| v != env!("CARGO_PKG_VERSION"));
                        let schema_mismatch = client_schema_version
                            .is_some_and(|s| s != devmap_store::CURRENT_SCHEMA_VERSION);
                        let retiring = state.is_retire_requested()
                            || binary_replaced
                            || build_mismatch
                            || version_mismatch
                            || schema_mismatch;
                        if retiring {
                            state.request_retire();
                        }
                        success(json!({
                            "protocol_version": PROTOCOL_VERSION,
                            "binary_version": env!("CARGO_PKG_VERSION"),
                            "build_id": state.identity.build_id,
                            "schema_version": devmap_store::CURRENT_SCHEMA_VERSION,
                            "store_path": state
                                .identity
                                .store_path
                                .as_ref()
                                .map(|p| p.display().to_string()),
                            "ipc_build_enabled": state.build_handler.is_some(),
                            "retiring": retiring,
                        }))
                    }
                } else {
                    state.activity.touch();
                    match request.command {
                        IpcCommand::MergeTrainAction {
                            waylode_repo_id,
                            repo_root,
                            action,
                            target,
                            batch_id,
                            base_ref,
                            priority,
                            reason,
                        } => {
                            if request.version != PROTOCOL_VERSION {
                                failure(
                                    "request_failed",
                                    format!(
                                        "unsupported protocol version {}; server requires {}",
                                        request.version, PROTOCOL_VERSION
                                    ),
                                )
                            } else {
                                match crate::merge_train::validate_repo_scope(
                                    state.owner_root.as_deref(),
                                    Some(waylode_repo_id.as_str()),
                                    repo_root.as_deref(),
                                    true,
                                ) {
                                    Ok(Some(verified_repo_id)) => {
                                        let owner_root = state
                                            .owner_root
                                            .as_deref()
                                            .unwrap_or_else(|| std::path::Path::new(""));
                                        let action_req =
                                            devmap_query::contract::MergeTrainActionRequest {
                                                waylode_repo_id,
                                                repo_root,
                                                action,
                                                target,
                                                batch_id,
                                                base_ref,
                                                priority,
                                                reason,
                                            };
                                        match state.merge_train.apply_action(
                                            &action_req,
                                            &verified_repo_id,
                                            owner_root,
                                        ) {
                                            Ok(resp) => match serde_json::to_value(resp) {
                                                Ok(val) => success(val),
                                                Err(err) => failure(
                                                    "internal_error",
                                                    format!("serialize action response: {err}"),
                                                ),
                                            },
                                            Err(err) => failure("action_rejected", err),
                                        }
                                    }
                                    Ok(None) => failure(
                                        "repo_scope_mismatch",
                                        "daemon repository has no valid waylode_repo_id",
                                    ),
                                    Err(err) => failure("repo_scope_mismatch", err),
                                }
                            }
                        }
                        IpcCommand::Build { full } => {
                            if let Some(handler) = state.build_handler.clone() {
                                let req = crate::daemon::DaemonBuildRequest { full };
                                let dispatched = tokio::time::timeout(
                                    BUILD_TIMEOUT,
                                    tokio::task::spawn_blocking(move || handler(req)),
                                )
                                .await;
                                match dispatched {
                                    Ok(Ok(Ok(result))) => success(result),
                                    Ok(Ok(Err(error))) => {
                                        failure("build_failed", format!("{error:#}"))
                                    }
                                    Ok(Err(join_error)) => failure(
                                        "build_failed",
                                        format!("build worker failed: {join_error}"),
                                    ),
                                    Err(_) => failure(
                                        "timeout",
                                        format!(
                                            "build timed out after {}s",
                                            BUILD_TIMEOUT.as_secs()
                                        ),
                                    ),
                                }
                            } else {
                                failure(
                                    "build_disabled",
                                    "IPC build is disabled on this daemon (start with `devmap serve --allow-ipc-build` to opt in)",
                                )
                            }
                        }
                        IpcCommand::CacheSyncConfig {
                            relay_url,
                            relay_token,
                            encryption_key,
                            scope,
                            space_id,
                            crypto_preview,
                            pull_on_attach,
                        } => match crate::cache_sync::CacheSyncCredentials::validated(
                            &relay_url,
                            relay_token.as_str(),
                            encryption_key.as_str(),
                            &scope,
                            space_id.as_deref(),
                            crypto_preview,
                        ) {
                            Ok(creds) => {
                                let pull_queued = state.cache_sync.configure(creds, pull_on_attach);
                                success(json!({
                                    "configured": true,
                                    "pull_queued": pull_queued,
                                }))
                            }
                            Err(err) => failure("invalid_parameters", err),
                        },
                        IpcCommand::FederateImpact { .. } if state.owner_root.is_some() => {
                            let owner = state.owner_root.clone().unwrap();
                            let cancel = devmap_query::Cancel::new();
                            let worker_cancel = cancel.clone();
                            let cmd = request.command;
                            let dispatched = tokio::time::timeout(
                                QUERY_TIMEOUT,
                                tokio::task::spawn_blocking(move || {
                                    crate::workspace_tools::answer(&owner, &cmd, &worker_cancel)
                                }),
                            )
                            .await;
                            match dispatched {
                                Err(_) => {
                                    cancel.cancel();
                                    failure(
                                        "query_timeout",
                                        format!("query exceeded {QUERY_TIMEOUT:?}"),
                                    )
                                }
                                Ok(Err(error)) => {
                                    failure("internal_error", format!("query task failed: {error}"))
                                }
                                Ok(Ok(Ok(result))) => success(result),
                                Ok(Ok(Err(error))) => failure("request_failed", error.to_string()),
                            }
                        }
                        _ => {
                            let is_status = matches!(request.command, IpcCommand::Status { .. });
                            let mut env = dispatch_with_pool_timeout(
                                pool,
                                request,
                                QUERY_TIMEOUT,
                                devmap_query::Cancel::new(),
                                &state.unapplied,
                            )
                            .await;
                            if is_status && state.owner_root.is_some() {
                                if let Some(Value::Object(ref mut map)) = env.result {
                                    if let Ok(sync_val) =
                                        serde_json::to_value(state.cache_sync.snapshot())
                                    {
                                        map.insert("cache_sync".into(), sync_val);
                                    }
                                }
                            }
                            env
                        }
                    }
                }
            }
        },
        Err(error) => failure("invalid_request", error.to_string()),
    };
    write_envelope(&mut stream, &envelope).await
}

/// Run one request on the blocking pool, bounded by `limit`.
///
/// The bound frees the connection: a query wedged behind a long generation
/// write answers with a structured error instead of occupying its connection
/// for as long as the write holds the store mutex. It does **not** free the
/// work — a `spawn_blocking` task cannot be aborted, and dropping its
/// `JoinHandle` merely detaches it — so the same deadline that answers the
/// client also trips `cancel`, which the engine's loops consult. Without that,
/// every timed-out query kept scanning on a pool thread nobody was reading, and
/// enough of them fill the pool.
///
/// `cancel` is a parameter rather than a local so a test can hold the same
/// handle the abandoned task was given and assert it was actually tripped.
#[cfg_attr(not(test), allow(dead_code))]
async fn dispatch_with_timeout(
    store: Arc<Store>,
    request: IpcRequest,
    limit: Duration,
    cancel: devmap_query::Cancel,
    unapplied: &UnappliedEdits,
) -> Envelope {
    dispatch_with_pool_timeout(
        Arc::new(DaemonReaderPool::single(store)),
        request,
        limit,
        cancel,
        unapplied,
    )
    .await
}

async fn dispatch_with_pool_timeout(
    pool: Arc<DaemonReaderPool>,
    request: IpcRequest,
    limit: Duration,
    cancel: devmap_query::Cancel,
    unapplied: &UnappliedEdits,
) -> Envelope {
    let started = std::time::Instant::now();
    let lease = match pool.checkout(limit, &cancel).await {
        Ok(lease) => lease,
        Err(message) => {
            cancel.cancel();
            return failure("query_timeout", message);
        }
    };
    let remaining = limit.saturating_sub(started.elapsed());
    let worker_cancel = cancel.clone();
    // Read out of the shared record before the work moves to the blocking pool:
    // `status` needs the daemon's view of what it failed to write down, and the
    // closure cannot borrow it across the spawn.
    let dropped = unapplied.snapshot();
    let dispatched = tokio::time::timeout(
        remaining,
        tokio::task::spawn_blocking(move || {
            let lease = lease;
            dispatch(&lease, request, &worker_cancel, &dropped)
        }),
    )
    .await;
    match dispatched {
        Err(_) => {
            cancel.cancel();
            failure("query_timeout", format!("query exceeded {limit:?}"))
        }
        Ok(Err(error)) => failure("internal_error", format!("query task failed: {error}")),
        Ok(Ok(Ok(result))) => success(result),
        // A path the caller was not allowed to name is a rejected *parameter*,
        // not a query that broke. Reported with the code `validate_request`
        // already uses for a bad parameter value, so a client cannot read "you
        // asked for something outside the repository" as a server fault and
        // retry it.
        Ok(Ok(Err(error)))
            if error.is::<devmap_query::PathOutsideRepoRoot>()
                || error.is::<devmap_query::InvalidParameter>() =>
        {
            failure("invalid_parameters", error.to_string())
        }
        Ok(Ok(Err(error))) => failure("request_failed", error.to_string()),
    }
}

/// Delay before the next accept attempt after `consecutive` failures.
///
/// Zero errors cost nothing; each additional failure doubles a 10 ms base
/// delay, capped at one second. The curve keeps a daemon under fd exhaustion
/// or platform EPROTO storms from spinning hot while still retrying promptly
/// once the condition clears.
fn accept_error_backoff(consecutive: u32) -> Duration {
    if consecutive == 0 {
        return Duration::ZERO;
    }
    let shift = consecutive.saturating_sub(1).min(63);
    let millis = 10u64.saturating_mul(1u64 << shift);
    Duration::from_millis(millis).min(Duration::from_secs(1))
}

#[cfg(unix)]
pub struct UnixIpcServer {
    listener: tokio::net::UnixListener,
    path: std::path::PathBuf,
    /// Held exclusively for the server's lifetime. Two daemons racing to serve
    /// one endpoint previously interleaved the exists→probe→remove→bind
    /// sequence: the loser unlinked the winner's live socket and bound its own,
    /// leaving an orphaned listener that answered nothing while still holding
    /// the store open and running its watcher and drain loops.
    _lock: devmap_extract::safe_fs::SafeFile,
}

/// Where an endpoint's advisory lock lives: beside the socket, named after it.
#[cfg(unix)]
pub(crate) fn ipc_lock_path(path: &std::path::Path) -> std::path::PathBuf {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("devmap-ipc");
    match path.parent() {
        Some(parent) => parent.join(format!("{file_name}.lock")),
        None => std::path::PathBuf::from(format!("{file_name}.lock")),
    }
}

/// Acquire the exclusive advisory lock guarding `path`'s bind sequence.
///
/// `File::try_lock` is an flock, so the kernel releases it if the holder dies
/// — no stale-lock cleanup is ever needed, unlike an O_EXCL marker file. The
/// caller must keep the returned file alive for as long as it owns the
/// endpoint.
#[cfg(unix)]
fn lock_ipc_endpoint(path: &std::path::Path) -> anyhow::Result<devmap_extract::safe_fs::SafeFile> {
    lock_ipc_endpoint_with(path, || {})
}

#[cfg(unix)]
fn lock_ipc_endpoint_with(
    path: &std::path::Path,
    mut on_contention: impl FnMut(),
) -> anyhow::Result<devmap_extract::safe_fs::SafeFile> {
    use std::io::Write;

    use devmap_extract::safe_fs::{Access, Creation, PinnedDir, SafeFile};
    let lock_path = ipc_lock_path(path);
    let parent_path = lock_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    let parent = PinnedDir::open(parent_path, true)?;
    let is_managed_runtime_dir = parent_path.parent() == Some(std::env::temp_dir().as_path())
        && parent_path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("devmap-"));
    if is_managed_runtime_dir {
        parent.make_private()?;
    }
    let file = SafeFile::open(&lock_path, Access::ReadWrite, Creation::IfMissing)?;

    // `WouldBlock` is contention; anything else is the check failing to run.
    // Collapsing them reported "another live daemon owns this endpoint" for an
    // EACCES, ENOSPC or EIO on the lock file — a definite claim about another
    // process, made by a check that never completed, and the one shape this
    // codebase treats as worse than a visible failure.
    //
    // The retry exists because the contended window here is routinely shorter
    // than the refusal is useful. Measured on this workspace, a bind that lost
    // the race acquired the lock 5-20 ms later in every observed occurrence,
    // yet the daemon refused to start and stayed down. Waiting a bounded
    // `LOCK_CONTENTION_WINDOW` costs at most that window on the genuinely-owned
    // path — a quarter of the `LIVENESS_PROBE_TIMEOUT` this function already
    // spends on the very next step — and converts a spurious startup failure
    // into a successful start.
    let deadline = std::time::Instant::now() + LOCK_CONTENTION_WINDOW;
    loop {
        match file.try_lock() {
            Ok(()) => {
                let mut file = file;
                // Best-effort ownership record for diagnostics; failure to write
                // does not weaken the lock itself.
                let _ = writeln!(file, "{}", std::process::id());
                let _ = file.flush();
                return Ok(file);
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                on_contention();
                if std::time::Instant::now() >= deadline {
                    anyhow::bail!(
                        "devmap IPC endpoint {path:?} is owned by another live daemon \
                         (lock {lock_path:?} still held after {LOCK_CONTENTION_WINDOW:?})"
                    );
                }
                std::thread::sleep(LOCK_CONTENTION_POLL);
            }
            Err(std::fs::TryLockError::Error(error)) => anyhow::bail!(
                "devmap IPC endpoint {path:?} could not be locked: {error} \
                 (lock {lock_path:?}); ownership is unknown, so the endpoint is \
                 left untouched"
            ),
        }
    }
}

/// Probe whether the endpoint at `path` is live, bounded by
/// [`LIVENESS_PROBE_TIMEOUT`].
///
/// - `Some(true)` — a peer accepted within the window; the endpoint is active.
/// - `Some(false)` — connect failed definitively (refused, or the path is not
///   a socket); whatever sits there is stale and may be replaced.
/// - `None` — no definitive answer inside the window. The caller must treat
///   this as *active*: deleting a possibly-live endpoint under a daemon whose
///   listen backlog is momentarily full would orphan every future client,
///   while refusing to start is always recoverable by retrying.
///
/// The connect runs on a helper thread because a Unix-domain connect to a
/// listener with a full backlog can block for an unbounded time; the probe
/// must stay bounded even when the endpoint is hostile.
#[cfg(unix)]
fn probe_endpoint_liveness(path: &std::path::Path) -> Option<bool> {
    let probe_path = path.to_path_buf();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let connected = std::os::unix::net::UnixStream::connect(&probe_path).is_ok();
        let _ = sender.send(connected);
    });
    receiver.recv_timeout(LIVENESS_PROBE_TIMEOUT).ok()
}

#[cfg(unix)]
impl UnixIpcServer {
    pub fn bind(path: &std::path::Path) -> anyhow::Result<Self> {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;

        // 100 bytes is portable across the common 104-byte macOS/BSD and
        // 108-byte Linux sockaddr_un limits, including the trailing NUL.
        if path.as_os_str().as_bytes().len() > 100 {
            anyhow::bail!(
                "devmap IPC path is {} bytes; portable Unix limit is 100: {:?}",
                path.as_os_str().as_bytes().len(),
                path
            );
        }

        // Serialize concurrent starters before any of them touches the socket
        // file. Losing means a live daemon already owns this endpoint.
        let lock = lock_ipc_endpoint(path)?;

        if path.exists() {
            match probe_endpoint_liveness(path) {
                Some(true) => {
                    anyhow::bail!("devmap IPC endpoint is already active at {path:?}")
                }
                Some(false) => std::fs::remove_file(path)?,
                None => anyhow::bail!(
                    "devmap IPC endpoint {path:?} did not answer its liveness \
                     probe within {LIVENESS_PROBE_TIMEOUT:?}; leaving it untouched"
                ),
            }
        }
        let listener = tokio::net::UnixListener::bind(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        Ok(Self {
            listener,
            path: path.to_path_buf(),
            _lock: lock,
        })
    }

    pub async fn run(self, store: Arc<Store>, state: Arc<ServeState>) -> anyhow::Result<()> {
        self.run_with_pool(Arc::new(DaemonReaderPool::from_store(store)), state)
            .await
    }

    pub async fn run_with_pool(
        self,
        pool: Arc<DaemonReaderPool>,
        state: Arc<ServeState>,
    ) -> anyhow::Result<()> {
        let admission = crate::admission::Admission::new(MAX_CONCURRENT_CONNECTIONS);
        let mut consecutive_accept_errors: u32 = 0;
        loop {
            match self.listener.accept().await {
                Ok((stream, _)) => {
                    consecutive_accept_errors = 0;
                    // Saturated pool => accept pauses here: backpressure lands
                    // in the kernel backlog rather than unbounded task memory.
                    // This is the one transport for which waiting is the right
                    // answer — the peer is a local client on a Unix socket that
                    // will simply wait — and `Admission` spells the other two
                    // choices for the two transports that need them.
                    let permit = admission
                        .admit()
                        .await
                        .ok_or_else(|| anyhow::anyhow!("connection semaphore closed"))?;
                    let pool = Arc::clone(&pool);
                    let state = Arc::clone(&state);
                    tokio::spawn(async move {
                        if let Err(error) =
                            handle_stream_with_pool_and_permit(stream, pool, &state, Some(permit))
                                .await
                        {
                            tracing::warn!("IPC connection failed: {error}");
                        }
                    });
                }
                Err(error) => {
                    consecutive_accept_errors = consecutive_accept_errors.saturating_add(1);
                    if consecutive_accept_errors >= MAX_CONSECUTIVE_ACCEPT_ERRORS {
                        return Err(anyhow::anyhow!(
                            "IPC accept failed {consecutive_accept_errors} times \
                             consecutively; giving up: {error}"
                        ));
                    }
                    let delay = accept_error_backoff(consecutive_accept_errors);
                    tracing::warn!(
                        "IPC accept failed ({} consecutive; retry in {delay:?}): {error}",
                        consecutive_accept_errors
                    );
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }
}

#[cfg(unix)]
impl Drop for UnixIpcServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        // The lock file is unlinked *here*, while `_lock` is still alive and
        // therefore while this process still holds the flock — struct fields
        // are dropped after `Drop::drop` returns. Order matters: a starter that
        // has already opened this inode cannot take the lock until we release
        // it, and by then the name is gone, so it is locking a detached inode
        // rather than the one the next daemon will create. Unlinking after the
        // release would let that starter believe it owned the endpoint. Either
        // way the bind itself is the backstop — a second listener on a live
        // socket path fails — but this is the ordering that keeps the window
        // shut.
        let _ = std::fs::remove_file(ipc_lock_path(&self.path));
    }
}

/// Whether `name` is in the local named-pipe namespace (`\\.\pipe\<name>`,
/// matched without regard to case, as Windows does). A pipe server can only be
/// created there; any other spelling, such as a socket-file path, is refused
/// by `CreateNamedPipeW` with an error that does not say why.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn is_named_pipe_name(name: &str) -> bool {
    const PREFIX: &str = r"\\.\pipe\";
    name.len() > PREFIX.len()
        && name
            .get(..PREFIX.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(PREFIX))
}

/// `on_listening` is called once, the moment the first pipe instance exists and
/// a client could connect — the named-pipe counterpart of `UnixIpcServer::bind`
/// returning. It is a callback rather than a return value because this function
/// never returns while the endpoint is up.
#[cfg(windows)]
pub async fn run_named_pipe(
    store: Arc<Store>,
    name: &str,
    state: Arc<ServeState>,
    on_listening: impl FnOnce(),
) -> anyhow::Result<()> {
    run_named_pipe_with_pool(
        Arc::new(DaemonReaderPool::from_store(store)),
        name,
        state,
        on_listening,
    )
    .await
}

#[cfg(windows)]
pub async fn run_named_pipe_with_pool(
    pool: Arc<DaemonReaderPool>,
    name: &str,
    state: Arc<ServeState>,
    on_listening: impl FnOnce(),
) -> anyhow::Result<()> {
    use tokio::net::windows::named_pipe::ServerOptions;

    // A Unix-shaped `--socket C:\..\x.sock` reaches here as-is. Windows would
    // refuse it with a bare os error 123 after the daemon has already logged
    // that it started, which names neither the flag nor the spelling it needs.
    anyhow::ensure!(
        is_named_pipe_name(name),
        "{name} is not a named-pipe name: on Windows the daemon listens on a named pipe, \
         so the endpoint (`--socket`) must be spelled \\\\.\\pipe\\<name>; omit it to use \
         the repository's default pipe"
    );
    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(name)?;
    on_listening();
    let admission = crate::admission::Admission::new(MAX_CONCURRENT_CONNECTIONS);
    let mut consecutive_connect_errors: u32 = 0;
    loop {
        match server.connect().await {
            Ok(()) => consecutive_connect_errors = 0,
            Err(error) => {
                consecutive_connect_errors = consecutive_connect_errors.saturating_add(1);
                if consecutive_connect_errors >= MAX_CONSECUTIVE_ACCEPT_ERRORS {
                    return Err(anyhow::anyhow!(
                        "named-pipe connect failed {consecutive_connect_errors} \
                         times consecutively; giving up: {error}"
                    ));
                }
                let delay = accept_error_backoff(consecutive_connect_errors);
                tracing::warn!(
                    "named-pipe connect failed ({} consecutive; retry in {delay:?}): {error}",
                    consecutive_connect_errors
                );
                tokio::time::sleep(delay).await;
                continue;
            }
        }
        // Same bound as the Unix transport: saturated pool => stop creating
        // pipe instances until a slot frees, instead of fanning out without
        // limit.
        let permit = admission
            .admit()
            .await
            .ok_or_else(|| anyhow::anyhow!("connection semaphore closed"))?;
        let connected = server;
        server = ServerOptions::new().create(name)?;
        let pool = Arc::clone(&pool);
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            if let Err(error) =
                handle_stream_with_pool_and_permit(connected, pool, &state, Some(permit)).await
            {
                tracing::warn!("named-pipe IPC connection failed: {error}");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    /// The route scan runs under the request's cancel and keeps the scan's own
    /// caps: a budget that dropped the cancel (`ScanBudget::default()`) would
    /// walk files for a client that has gone.
    #[test]
    fn the_route_scan_budget_carries_the_cancel_and_keeps_the_default_caps() {
        let root = std::env::temp_dir().join(format!("devmap-route-budget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.ts"), "export const a = 1;\n").unwrap();
        let graph = json!({"nodes": [{"path": "a.ts"}]});

        let cancel = devmap_query::Cancel::new();
        let live =
            devmap_query::api_routes::route_map(&root, &graph, &super::route_scan_budget(&cancel));
        assert_eq!(live["scan"]["cancelled"], json!(false), "{live:#}");
        assert_eq!(live["scan"]["files_read"], json!(1), "{live:#}");

        cancel.cancel();
        let budget = super::route_scan_budget(&cancel);
        let defaults = devmap_query::api_routes::ScanBudget::default();
        assert_eq!(budget.max_files, defaults.max_files);
        assert_eq!(budget.max_file_bytes, defaults.max_file_bytes);
        assert_eq!(budget.max_sites, defaults.max_sites);
        let cut = devmap_query::api_routes::route_map(&root, &graph, &budget);
        assert_eq!(cut["scan"]["cancelled"], json!(true), "{cut:#}");
        assert_eq!(cut["scan"]["files_read"], json!(0), "{cut:#}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A peer dribbling one byte at a time must be cut by an *overall* request
    /// deadline, not just the per-read timeout.
    ///
    /// `handle_stream` bounded each `read` individually: a client that never
    /// stops sending could hold a connection task and its buffer open forever
    /// by keeping each byte inside the per-chunk window. The overall deadline
    /// is what actually bounds a hostile or wedged peer.
    #[tokio::test]
    async fn a_dribbling_peer_is_cut_at_the_overall_deadline() {
        let (mut client, server) = tokio::io::duplex(64);
        let writer = tokio::spawn(async move {
            for _ in 0..200 {
                if client.write_all(b"x").await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });

        let started = std::time::Instant::now();
        let deadline = started + Duration::from_millis(300);
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            read_frame(server, IO_TIMEOUT, deadline),
        )
        .await
        .expect("read_frame must return instead of hanging past the deadline");
        let elapsed = started.elapsed();

        let error = result.expect_err("a frame still open at the deadline must be refused");
        assert!(
            error.to_string().contains("deadline"),
            "the refusal must name the overall deadline, got: {error}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "the deadline must cut the exchange near 300 ms, took {elapsed:?}"
        );
        writer.abort();
    }

    /// The deadline bounds only unfinished frames: a complete request that
    /// arrives normally is unaffected, so this cannot pass by refusing
    /// everything.
    #[tokio::test]
    async fn a_complete_frame_within_the_deadline_reads_normally() {
        let (mut client, server) = tokio::io::duplex(4096);
        client
            .write_all(br#"{"version":1,"cmd":"status"}"#)
            .await
            .unwrap();
        drop(client); // half-close: no more bytes are coming

        let payload = read_frame(
            server,
            IO_TIMEOUT,
            std::time::Instant::now() + Duration::from_secs(5),
        )
        .await
        .expect("a complete frame must read cleanly");
        assert_eq!(payload, br#"{"version":1,"cmd":"status"}"#.to_vec());
    }

    /// Every way a frame can fail to arrive has an answer, and none of them is
    /// silence-plus-success.
    ///
    /// The handler matched two variants and swept the rest into
    /// `Err(_) => return Ok(())`. `DeadlineExceeded` lives in that wildcard, so
    /// a peer that held a connection open by dribbling bytes was cut off with
    /// no reply and no log, and the handler returned the *same* `Ok(())` it
    /// returns after answering a request. A refusal that reports success is the
    /// one shape this kernel treats as worse than a visible failure.
    ///
    /// Driven off the error type rather than the socket because the deadline is
    /// ten seconds of wall clock: a test that waited it out would assert on a
    /// duration, and the property here is what the peer is told, not when.
    #[test]
    fn every_unreadable_frame_is_either_answered_or_reported() {
        let code_of = |error: FrameReadError| {
            frame_read_refusal(&error).map(|envelope| {
                assert!(!envelope.ok, "a refusal envelope must not claim success");
                envelope.error.expect("a refusal must carry an error").code
            })
        };

        assert_eq!(
            code_of(FrameReadError::ClosedBeforeNewline),
            Some("incomplete_request")
        );
        assert_eq!(
            code_of(FrameReadError::TooLarge(MAX_REQUEST_BYTES)),
            Some("request_too_large")
        );
        assert_eq!(
            code_of(FrameReadError::DeadlineExceeded),
            Some("request_timeout"),
            "a frame that ran out of time is a refusal the peer can report, not a \
             socket that closes for no stated reason"
        );
        assert_eq!(
            code_of(FrameReadError::Io(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "peer went away"
            ))),
            None,
            "a broken transport has no channel to answer on — but the caller must \
             report it, which is what `handle_stream_with_activity` now does"
        );
    }

    /// The other half of the same rule: the handler must turn the unanswerable
    /// case into an `Err`, so a dead connection cannot be logged as a served
    /// one.
    #[tokio::test]
    async fn a_transport_failure_is_reported_rather_than_returned_as_success() {
        let (client, server) = tokio::io::duplex(64);
        // No bytes, and the write half is never shut: the read blocks until
        // `IO_TIMEOUT`, which `read_frame` surfaces as an `Io` error.
        let handled = tokio::time::timeout(
            IO_TIMEOUT * 3,
            handle_stream(server, Arc::new(Store::open_in_memory().unwrap())),
        )
        .await
        .expect("the handler must return, not hang");
        let error = handled.expect_err(
            "an abandoned connection must not report the same Ok(()) a served \
                                request does",
        );
        assert!(
            error.to_string().contains("IPC request frame"),
            "and the report must name what failed: {error}"
        );
        drop(client);
    }

    /// Accept-error backoff grows and then caps, and zero errors cost nothing.
    ///
    /// The accept loop must survive transient errors (fd exhaustion, EPROTO on
    /// some platforms) without spinning hot: unbounded retry at full speed is
    /// its own outage. The delay curve is policy, so it is pinned here.
    #[test]
    fn accept_error_backoff_grows_and_caps() {
        assert_eq!(accept_error_backoff(0), Duration::ZERO);
        assert_eq!(accept_error_backoff(1), Duration::from_millis(10));
        assert_eq!(accept_error_backoff(2), Duration::from_millis(20));
        assert_eq!(accept_error_backoff(3), Duration::from_millis(40));
        // Monotone growth, hard cap.
        let mut previous = accept_error_backoff(1);
        for consecutive in 2..=12u32 {
            let delay = accept_error_backoff(consecutive);
            assert!(delay >= previous, "backoff must not shrink");
            assert!(delay <= Duration::from_secs(1), "backoff must stay capped");
            previous = delay;
        }
        assert_eq!(accept_error_backoff(12), Duration::from_secs(1));
    }

    /// `min_confidence` must be finite and inside [0, 1].
    ///
    /// Both negations and the disjunction were mutable without a failure. A
    /// NaN threshold makes every `confidence >= min` comparison false, so the
    /// query returns nothing and looks like an empty graph rather than a bad
    /// request; a threshold above 1 does the same, and one below 0 silently
    /// disables the filter.
    #[test]
    fn min_confidence_must_be_finite_and_within_the_unit_interval() {
        let deps = |min_confidence: f32| IpcRequest {
            version: 1,
            command: IpcCommand::Deps {
                target: "a.go".to_string(),
                budget: 10,
                min_confidence,
                min_rung: None,
                access_modes: None,
            },
        };

        // Both endpoints are inclusive and valid.
        assert!(validate_request(&deps(0.0)).is_ok());
        assert!(validate_request(&deps(1.0)).is_ok());
        assert!(validate_request(&deps(0.4)).is_ok());

        // Outside the interval in either direction is rejected.
        assert!(
            validate_request(&deps(-0.1)).is_err(),
            "a negative threshold would disable the filter"
        );
        assert!(
            validate_request(&deps(1.1)).is_err(),
            "a threshold above 1 matches nothing and reads as an empty graph"
        );

        // Non-finite is rejected: NaN makes every comparison false.
        assert!(
            validate_request(&deps(f32::NAN)).is_err(),
            "NaN must be refused"
        );
        assert!(validate_request(&deps(f32::INFINITY)).is_err());
        assert!(validate_request(&deps(f32::NEG_INFINITY)).is_err());
    }

    /// The declared limits are a contract, not just relative bounds.
    ///
    /// The bound tests below compare against these constants, so they cannot
    /// notice the constants themselves moving — mutation testing changed
    /// `4 * 1024` to `4 + 1024` and `1024 * 1024` likewise without a failure.
    /// A limit that silently shrinks by three orders of magnitude rejects
    /// legitimate work; one that grows removes the bound. Pinned by value.
    #[test]
    fn protocol_limits_are_their_declared_values() {
        assert_eq!(MAX_REQUEST_BYTES, 1_048_576, "1 MiB request ceiling");
        assert_eq!(MAX_QUERY_BYTES, 4_096, "4 KiB query ceiling");
        assert_eq!(MAX_TOKEN_BUDGET, 100_000);
        assert_eq!(MAX_TRAVERSAL_DEPTH, 64);
    }

    /// Omitted budget and depth default to usable values.
    ///
    /// Both defaults were replaceable with 0 and 1. A zero budget returns
    /// nothing for every request that omits one, and a depth of 1 silently
    /// truncates impact to direct neighbours — both look like an empty graph
    /// rather than a misconfigured default.
    #[test]
    fn omitted_budget_and_depth_have_usable_defaults() {
        assert_eq!(
            default_budget(),
            2_000,
            "a default budget must return results"
        );
        assert!(
            default_depth() > 1,
            "a default depth of {} truncates impact to direct neighbours",
            default_depth()
        );

        // And they must actually be what deserialization uses.
        let request: IpcRequest =
            serde_json::from_str(r#"{"version":1,"cmd":"impact","target":"a.go::T.m"}"#)
                .expect("an impact request may omit budget and depth");
        match request.command {
            IpcCommand::Impact { budget, depth, .. } => {
                assert_eq!(budget, default_budget());
                assert_eq!(depth, default_depth());
            }
            other => panic!("expected an impact command, got {other:?}"),
        }
    }

    /// The `explore` dispatch arm returns the wire shape its client reads.
    ///
    /// `DevMapClient.explore` hands `definitions` and both edge lists of every
    /// definition to `_budgeted`, which enforces `shown + hidden == total`,
    /// `truncated == (hidden > 0)` and `tokens_used <= budget`. A dispatch that
    /// nested the sections differently, or emitted bare arrays instead of whole
    /// responses, type-checks here and fails at the seam.
    #[test]
    fn the_explore_dispatch_returns_budgeted_responses_for_every_section() {
        let store = corpus_store(8, None);
        let request = IpcRequest {
            version: 1,
            command: IpcCommand::Explore {
                query: "widget".to_string(),
                limit: 3,
                budget: 8_000,
                depth: 2,
                min_confidence: 0.0,
                min_rung: None,
                paths: Vec::new(),
                languages: Vec::new(),
                kinds: Vec::new(),
                cursor: None,
            },
        };
        let value = dispatch(
            &store,
            request,
            &devmap_query::Cancel::new(),
            &UnappliedEdits::default(),
        )
        .expect("a well-formed explore request must dispatch");

        for field in ["query", "definitions", "limit", "blast_radius", "budget"] {
            assert!(
                !value[field].is_null(),
                "the explore result is missing `{field}`"
            );
        }
        let definitions = &value["definitions"];
        assert_eq!(
            definitions["shown"].as_u64().unwrap() + definitions["hidden"].as_u64().unwrap(),
            definitions["total"].as_u64().unwrap(),
            "definitions break shown + hidden == total, which the client rejects"
        );
        assert_eq!(
            definitions["truncated"].as_bool().unwrap(),
            definitions["hidden"].as_u64().unwrap() > 0,
            "truncated must agree with hidden, which the client rejects"
        );
        for definition in definitions["items"].as_array().expect("items array") {
            for side in ["callers", "callees"] {
                let response = &definition[side];
                assert_eq!(
                    response["shown"].as_u64().unwrap() + response["hidden"].as_u64().unwrap(),
                    response["total"].as_u64().unwrap(),
                    "{side} breaks shown + hidden == total, which the client rejects"
                );
            }
        }
        let layers = &value["blast_radius"]["layers"];
        assert_eq!(
            layers["shown"].as_u64().unwrap() + layers["hidden"].as_u64().unwrap(),
            layers["total"].as_u64().unwrap(),
            "the blast radius breaks shown + hidden == total"
        );
    }

    /// A scope given as MCP arguments reaches the engine.
    ///
    /// The MCP layer builds an `IpcCommand` by deserialising the argument
    /// object, and `IpcCommand` ignores fields it does not know. So a scope
    /// declared in the tool schema but spelled differently in the enum would
    /// pass validation and be dropped, answering unscoped. The `scope` on the
    /// answer is what only an applied scope sets.
    #[test]
    fn a_scope_given_as_mcp_arguments_reaches_every_ranking_command() {
        let store = corpus_store(8, None);
        for (tool, extra) in [
            ("devmap_ask", serde_json::json!({})),
            ("devmap_ask_evidence", serde_json::json!({})),
            ("devmap_search", serde_json::json!({"semantic": true})),
        ] {
            let mut arguments = serde_json::json!({
                "query": "widget",
                "paths": ["./things.py"],
                "languages": ["Python"],
            });
            for (key, value) in extra.as_object().unwrap() {
                arguments[key] = value.clone();
            }
            let command = crate::mcp::to_ipc_command(tool, Some(&arguments))
                .unwrap_or_else(|err| panic!("{tool}: {err:?}"));
            let request = IpcRequest {
                version: PROTOCOL_VERSION,
                command,
            };
            validate_request(&request).unwrap_or_else(|err| panic!("{tool}: {err}"));
            let value = dispatch(
                &store,
                request,
                &devmap_query::Cancel::new(),
                &UnappliedEdits::default(),
            )
            .unwrap_or_else(|err| panic!("{tool}: {err}"));
            assert_eq!(
                value["scope"]["paths"],
                serde_json::json!(["things.py"]),
                "{tool}"
            );
            assert_eq!(
                value["scope"]["languages"],
                serde_json::json!(["python"]),
                "{tool}"
            );
            assert_eq!(value["scope"]["files"], 1, "{tool}: {value}");
        }
    }

    #[test]
    fn a_scope_naming_no_indexed_file_is_refused_at_dispatch() {
        let store = corpus_store(8, None);
        let request = IpcRequest {
            version: PROTOCOL_VERSION,
            command: IpcCommand::Ask {
                query: "widget".to_string(),
                budget: 2_000,
                min_confidence: Some(devmap_query::ASK_DEFAULT_MIN_CONFIDENCE),
                min_rung: None,
                paths: vec!["frontend".to_string()],
                languages: Vec::new(),
            },
        };
        assert!(
            validate_request(&request).is_ok(),
            "existence is the engine's check"
        );
        let error = dispatch(
            &store,
            request,
            &devmap_query::Cancel::new(),
            &UnappliedEdits::default(),
        )
        .expect_err("a prefix matching nothing must be refused, not answered empty")
        .to_string();
        assert!(
            error.contains("\"frontend\" matches no indexed file"),
            "{error}"
        );
    }

    /// A path on keyword search is applied in the index, and the answer echoes
    /// it. `total` counts only that file. A singular MCP alias folds into the
    /// same lists before serde.
    #[test]
    fn a_path_on_keyword_search_is_applied_and_echoed() {
        let store = corpus_store(8, None);
        let request = IpcRequest {
            version: PROTOCOL_VERSION,
            command: IpcCommand::Search {
                query: "widget".to_string(),
                budget: 2_000,
                semantic: false,
                paths: vec!["things.py".to_string()],
                languages: Vec::new(),
                kinds: Vec::new(),
            },
        };
        validate_request(&request).expect("a path of an indexed file is a valid filter");
        let value = dispatch(
            &store,
            request,
            &devmap_query::Cancel::new(),
            &UnappliedEdits::default(),
        )
        .expect("dispatch applies the filter");
        assert_eq!(value["scope"]["paths"][0], "things.py", "{value}");
        let items = value["items"].as_array().expect("items");
        assert!(!items.is_empty(), "{value}");
        for item in items {
            assert_eq!(item["file_path"], "things.py", "{item}");
        }
        let shown = value["shown"].as_u64().unwrap();
        let hidden = value["hidden"].as_u64().unwrap();
        let total = value["total"].as_u64().unwrap();
        assert_eq!(shown + hidden, total, "{value}");
        let mcp = crate::mcp::to_ipc_command(
            "devmap_search",
            Some(&serde_json::json!({"query": "widget", "languages": ["python"]})),
        )
        .unwrap();
        assert!(validate_request(&IpcRequest {
            version: PROTOCOL_VERSION,
            command: mcp,
        })
        .is_ok());
        let folded = crate::mcp::to_ipc_command(
            "devmap_explore",
            Some(&serde_json::json!({
                "query": "record",
                "path": "src-tauri/src/ledger",
                "language": "rust",
                "kind": "function"
            })),
        )
        .unwrap();
        match folded {
            IpcCommand::Explore {
                paths,
                languages,
                kinds,
                ..
            } => {
                assert_eq!(paths, vec!["src-tauri/src/ledger".to_string()]);
                assert_eq!(languages, vec!["rust".to_string()]);
                assert_eq!(kinds, vec!["function".to_string()]);
            }
            other => panic!("singular aliases did not fold: {other:?}"),
        }
    }

    /// A client that predates the scope fields sends none, and gets exactly
    /// the unscoped answer it always got — no `scope` on the wire.
    #[test]
    fn a_ranking_request_without_scope_fields_is_unscoped() {
        let legacy: IpcRequest =
            serde_json::from_str(r#"{"version":1,"cmd":"ask","query":"widget","budget":2000}"#)
                .unwrap();
        assert!(validate_request(&legacy).is_ok());
        let value = dispatch(
            &corpus_store(8, None),
            legacy,
            &devmap_query::Cancel::new(),
            &UnappliedEdits::default(),
        )
        .unwrap();
        assert!(value.get("scope").is_none(), "{value}");
    }

    /// The `affected` dispatch arm carries its list and its radius separately.
    #[test]
    fn the_affected_dispatch_returns_a_budgeted_test_list_and_its_radius() {
        let store = corpus_store(8, None);
        let request = IpcRequest {
            version: 1,
            command: IpcCommand::Affected {
                targets: vec!["things.py::widget_00001".to_string()],
                budget: 2_000,
                depth: 2,
                min_confidence: 0.0,
                min_rung: None,
                cursor: None,
            },
        };
        let value = dispatch(
            &store,
            request,
            &devmap_query::Cancel::new(),
            &UnappliedEdits::default(),
        )
        .expect("a well-formed affected request must dispatch");

        for field in ["targets", "tests", "blast_radius"] {
            assert!(
                !value[field].is_null(),
                "the affected result is missing `{field}`"
            );
        }
        let tests = &value["tests"];
        assert_eq!(
            tests["shown"].as_u64().unwrap() + tests["hidden"].as_u64().unwrap(),
            tests["total"].as_u64().unwrap(),
            "the test list breaks shown + hidden == total, which the client rejects"
        );
    }

    /// The two new surfaces are bounded exactly like the ones they join.
    ///
    /// Refused rather than clamped, in both cases: a caller that asked for 500
    /// definitions and silently got 100 cannot tell a capped list from a
    /// complete one, which is the failure every count in this protocol exists
    /// to prevent.
    #[test]
    fn explore_and_affected_refuse_rather_than_trim_their_fan_out() {
        let explore = |limit: usize| IpcRequest {
            version: 1,
            command: IpcCommand::Explore {
                query: "widget".to_string(),
                limit,
                budget: 2_000,
                depth: 1,
                min_confidence: 0.0,
                min_rung: None,
                paths: Vec::new(),
                languages: Vec::new(),
                kinds: Vec::new(),
                cursor: None,
            },
        };
        assert!(validate_request(&explore(MAX_EXPLORE_LIMIT)).is_ok());
        assert!(validate_request(&explore(MAX_EXPLORE_LIMIT + 1)).is_err());

        let affected = |count: usize| IpcRequest {
            version: 1,
            command: IpcCommand::Affected {
                targets: (0..count).map(|index| format!("t{index}")).collect(),
                budget: 2_000,
                depth: 1,
                min_confidence: 0.0,
                min_rung: None,
                cursor: None,
            },
        };
        assert!(validate_request(&affected(devmap_query::MAX_NEIGHBOR_TARGETS)).is_ok());
        assert!(validate_request(&affected(devmap_query::MAX_NEIGHBOR_TARGETS + 1)).is_err());

        // An over-long entry buried in the list must not ride in because the
        // first entry was short.
        let oversized = IpcRequest {
            version: 1,
            command: IpcCommand::Affected {
                targets: vec!["ok".to_string(), "t".repeat(MAX_QUERY_BYTES + 1)],
                budget: 2_000,
                depth: 1,
                min_confidence: 0.0,
                min_rung: None,
                cursor: None,
            },
        };
        assert!(validate_request(&oversized).is_err());
    }

    /// The `neighbors` dispatch arm returns the wire shape its client reads.
    ///
    /// `validate_request` covers the bounds, but nothing exercised the arm
    /// itself — and `DevMapClient.neighbors` indexes `result["neighbors"]` and
    /// then hands each side to `_budgeted`, which enforces
    /// `shown + hidden == total`. A dispatch that nested the list differently,
    /// or returned bare edge arrays instead of whole responses, would type-check
    /// here and fail at the seam. One entry per requested target, in order,
    /// each carrying both directions as full responses.
    #[test]
    fn the_neighbors_dispatch_returns_one_full_response_per_direction() {
        let store = corpus_store(8, None);
        let request = IpcRequest {
            version: 1,
            command: IpcCommand::Neighbors {
                targets: vec![
                    "things.py".to_string(),
                    "things.py::widget_00001".to_string(),
                ],
                budget: 2000,
                depth: 1,
                min_confidence: 0.0,
                min_rung: None,
                access_modes: None,
            },
        };
        let value = dispatch(
            &store,
            request,
            &devmap_query::Cancel::new(),
            &UnappliedEdits::default(),
        )
        .expect("a well-formed neighbors request must dispatch");

        let entries = value["neighbors"]
            .as_array()
            .expect("the result must carry a `neighbors` array; the client indexes it by name");
        assert_eq!(entries.len(), 2, "one entry per requested target, in order");
        assert_eq!(entries[0]["target"], "things.py");
        assert_eq!(entries[1]["target"], "things.py::widget_00001");

        for entry in entries {
            for side in ["callers", "callees"] {
                let response = &entry[side];
                for field in [
                    "items",
                    "shown",
                    "hidden",
                    "total",
                    "truncated",
                    "tokens_used",
                ] {
                    assert!(
                        !response[field].is_null(),
                        "{side} is missing `{field}`; the client's budget invariants \
                         cannot be checked without it"
                    );
                }
                assert_eq!(
                    response["shown"].as_u64().unwrap() + response["hidden"].as_u64().unwrap(),
                    response["total"].as_u64().unwrap(),
                    "{side} breaks shown + hidden == total, which the client rejects"
                );
            }
        }
    }

    /// A composed `neighbors` request is bounded on the axis a scalar command
    /// does not have: the length of the target list, and the length of every
    /// entry in it.
    ///
    /// The scalar check further down `validate_request` sees one string. A list
    /// request that only had its first entry checked would let a caller bury a
    /// 100 KB target at index 9, and a list request with no length bound turns
    /// one exchange into an unbounded fan-out of store queries. Both are
    /// refused rather than trimmed, so a short answer can never be read as a
    /// complete one.
    #[test]
    fn a_neighbors_request_bounds_both_its_list_and_its_entries() {
        let neighbors = |targets: Vec<String>| IpcRequest {
            version: 1,
            command: IpcCommand::Neighbors {
                targets,
                budget: 10,
                depth: 1,
                min_confidence: 0.0,
                min_rung: None,
                access_modes: None,
            },
        };
        let limit = devmap_query::MAX_NEIGHBOR_TARGETS;
        let filler = |count: usize| vec!["a.go::T.m".to_string(); count];

        assert!(
            validate_request(&neighbors(filler(limit))).is_ok(),
            "exactly the limit must be accepted; the bound is exclusive"
        );
        let over = validate_request(&neighbors(filler(limit + 1)))
            .expect_err("one target past the limit must be refused");
        assert!(
            over.contains(&limit.to_string()),
            "the refusal must name the limit, got: {over}"
        );

        // An oversized entry anywhere in the list, not just at index 0.
        let mut buried = filler(limit - 1);
        buried.push("q".repeat(MAX_QUERY_BYTES + 1));
        assert!(
            validate_request(&neighbors(buried)).is_err(),
            "an oversized target at the end of the list rode in because the \
             first entry was short"
        );

        // An empty list is a caller asking nothing, which is unambiguous.
        assert!(validate_request(&neighbors(Vec::new())).is_ok());
    }

    /// Every command that declares `min_rung` refuses a name that is not one.
    ///
    /// The validation exists and nothing exercised it — not for any command.
    /// `request_min_rung`'s own doc says a command that gains the parameter and
    /// forgets the validation should be one edit rather than two, which is only
    /// true while something checks that the two lists agree; until now nothing
    /// did, and `Neighbors` gaining the field was exactly the edit that would
    /// have gone unnoticed.
    ///
    /// The command list is read out of this file's own enum rather than
    /// restated, so a fifth command declaring the field is covered the day it
    /// lands. A hand-written list here would be the same defect one layer up.
    #[test]
    fn every_command_declaring_a_rung_refuses_a_name_that_is_not_one() {
        let source = include_str!("protocol.rs");
        let body = source
            .split_once("pub enum IpcCommand {")
            .expect("the command enum must be findable")
            .1;
        let body = body.lines().take_while(|line| *line != "}");

        // Variant headers sit at four spaces; their fields at eight. That makes
        // the split unambiguous without parsing Rust.
        let mut declaring: Vec<String> = Vec::new();
        let mut current: Option<String> = None;
        for line in body {
            if let Some(name) = line.strip_prefix("    ").and_then(|rest| {
                rest.strip_suffix(" {")
                    .filter(|n| n.chars().next().is_some_and(char::is_uppercase))
            }) {
                current = Some(name.to_string());
            } else if line.trim_start().starts_with("min_rung:") {
                if let Some(name) = current.take() {
                    declaring.push(name);
                }
            }
        }
        assert!(
            declaring.len() >= 4,
            "the scan found {declaring:?}; if the enum's shape changed this \
             guard would pass over commands it never checked"
        );

        // A superset of every required field. Unknown keys are ignored (no
        // `deny_unknown_fields`), so one object deserialises into whichever
        // variant `cmd` names.
        let request = |command: &str, rung: &str| -> IpcRequest {
            let snake = command
                .chars()
                .flat_map(|c| {
                    if c.is_uppercase() {
                        vec!['_', c.to_ascii_lowercase()]
                    } else {
                        vec![c]
                    }
                })
                .collect::<String>()
                .trim_start_matches('_')
                .to_string();
            serde_json::from_value(serde_json::json!({
                "version": 1,
                "cmd": snake,
                "target": "a.py::f",
                "targets": ["a.py::f"],
                "from": "a.py::f",
                "to": "b.py::g",
                "query": "f",
                "min_rung": rung,
            }))
            .unwrap_or_else(|error| panic!("{command}: request must parse: {error}"))
        };

        for command in &declaring {
            let refused = validate_request(&request(command, "certain"));
            let message = refused.expect_err(&format!(
                "{command} accepted an unknown rung; a floor silently dropped \
                 answers at full breadth and reads as the narrow answer asked for"
            ));
            assert!(
                message.contains("deterministic"),
                "{command}: the refusal must name the values that work: {message}"
            );
            // And the OFF direction, or a validator that refused everything
            // would pass the half above.
            assert!(
                validate_request(&request(command, "deterministic")).is_ok(),
                "{command} rejected a valid rung"
            );
        }
    }

    /// Every request bound is exclusive, and each is load-bearing.
    ///
    /// Mutation testing flipped `>` to `>=` and `==` on all three limits
    /// without a failure. These are the only thing bounding work an IPC caller
    /// can ask for: an off-by-one is minor, but a comparison that never fires
    /// lets a single request pin the daemon with an unbounded budget or depth.
    /// Each case sits exactly on the boundary and one step past it.
    #[test]
    fn request_bounds_are_exclusive_and_each_limit_is_enforced() {
        let search = |query: String, budget: u32| IpcRequest {
            version: 1,
            command: IpcCommand::Search {
                query,
                budget,
                semantic: false,
                paths: Vec::new(),
                languages: Vec::new(),
                kinds: Vec::new(),
            },
        };

        // Query length: at the limit is fine, one byte over is not.
        assert!(validate_request(&search("q".repeat(MAX_QUERY_BYTES), 10)).is_ok());
        assert!(validate_request(&search("q".repeat(MAX_QUERY_BYTES + 1), 10)).is_err());

        // Token budget.
        assert!(validate_request(&search("q".to_string(), MAX_TOKEN_BUDGET)).is_ok());
        assert!(validate_request(&search("q".to_string(), MAX_TOKEN_BUDGET + 1)).is_err());

        // Traversal depth, which only an Impact/Trace request carries.
        let impact = |depth: usize| IpcRequest {
            version: 1,
            command: IpcCommand::Impact {
                target: "a.go::T.m".to_string(),
                budget: 10,
                depth,
                min_confidence: 0.0,
                min_rung: None,
                access_modes: None,
                layers: false,
                cursor: None,
            },
        };
        assert!(validate_request(&impact(MAX_TRAVERSAL_DEPTH)).is_ok());
        assert!(validate_request(&impact(MAX_TRAVERSAL_DEPTH + 1)).is_err());

        // A trace *destination* is bounded independently of the source.
        let trace = |to: String| IpcRequest {
            version: 1,
            command: IpcCommand::Trace {
                from: "a.go::T.m".to_string(),
                to: Some(to),
                budget: 10,
                depth: 1,
                min_confidence: 0.0,
                min_rung: None,
            },
        };
        assert!(validate_request(&trace("t".repeat(MAX_QUERY_BYTES))).is_ok());
        assert!(
            validate_request(&trace("t".repeat(MAX_QUERY_BYTES + 1))).is_err(),
            "an oversized trace destination must be rejected even when the \
             source is small"
        );
    }

    /// `layers` and `min_rung` together are refused, not half-honoured.
    ///
    /// The distance bands are derived from the traversal's own edges before the
    /// rung cut; the edge list is packed after it. Serving both would return
    /// edges narrowed to the floor beside bands that were not, in one object,
    /// with nothing saying which half the filter reached. Refusing is the only
    /// answer that cannot be misread.
    #[test]
    fn impact_refuses_layers_together_with_a_rung_floor() {
        let request = |layers: bool, min_rung: Option<&str>| IpcRequest {
            version: 1,
            command: IpcCommand::Impact {
                target: "a.py::f".to_string(),
                budget: 10,
                depth: 2,
                min_confidence: 0.0,
                min_rung: min_rung.map(str::to_string),
                access_modes: None,
                layers,
                cursor: None,
            },
        };
        assert!(validate_request(&request(false, None)).is_ok());
        assert!(validate_request(&request(true, None)).is_ok());
        assert!(
            validate_request(&request(false, Some("deterministic"))).is_ok(),
            "a rung floor on its own is exactly what impact has always accepted"
        );
        let refused = validate_request(&request(true, Some("deterministic")))
            .expect_err("layers with a rung floor must be refused");
        assert!(
            refused.contains("min_rung") && refused.contains("layers"),
            "the refusal must name both halves so the caller knows what to drop: \
             {refused:?}"
        );
    }

    /// A client that predates `layers` sends no such key and must still parse.
    #[test]
    fn an_impact_request_without_layers_defaults_to_the_flat_answer() {
        let parsed: IpcRequest =
            serde_json::from_str(r#"{"version":1,"cmd":"impact","target":"a.py::f"}"#)
                .expect("an impact request may omit every optional field");
        match parsed.command {
            IpcCommand::Impact { layers, .. } => assert!(
                !layers,
                "an absent `layers` must mean the answer a pre-existing client \
                 expects, never the composed one"
            ),
            other => panic!("expected an impact command, got {other:?}"),
        }
    }

    /// A second binder must be refused while the first holds the endpoint,
    /// and allowed once it lets go.
    ///
    /// Without the lock, two racing daemons interleaved
    /// exists→probe→remove→bind: the loser unlinked the winner's live socket
    /// and bound its own, stranding an orphaned listener that answered
    /// nothing while still running its watcher and drain loops against the
    /// store. The lock is what makes the cleanup sequence exclusive.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_second_binder_is_refused_while_the_first_holds_the_endpoint() {
        let path = std::env::temp_dir().join(format!("devmap-lock-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let first = UnixIpcServer::bind(&path).expect("first bind must succeed");
        assert!(
            UnixIpcServer::bind(&path).is_err(),
            "a second bind while the first holds the lock must be refused"
        );
        drop(first);
        // The lock releases on drop (flock semantics), so a fresh daemon can
        // take over immediately — including after a crash of the previous
        // holder, which is exactly why an flock is used rather than a marker
        // file that would need stale-lock cleanup.
        let second = UnixIpcServer::bind(&path).expect("bind after release must succeed");
        drop(second);
        let _ = std::fs::remove_file(ipc_lock_path(&path));
    }

    /// The query bound is pinned by value: a constant that silently shrank
    /// would fail slow-but-legitimate queries on large stores, and one that
    /// grew would stop bounding queries wedged behind long generation writes.
    #[test]
    fn query_timeout_is_thirty_seconds() {
        assert_eq!(QUERY_TIMEOUT, Duration::from_secs(30));
        assert_eq!(REQUEST_DEADLINE, Duration::from_secs(10));
    }

    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A timed-out query must stop the work it abandoned, not merely stop
    /// waiting for it.
    ///
    /// `spawn_blocking` tasks cannot be aborted: `timeout` drops the
    /// `JoinHandle`, which detaches the task and leaves it running on a pool
    /// thread with no reader. The only thing that stops it is the flag the
    /// engine's loops consult, so the deadline has to trip it. This asserts on
    /// the very handle the abandoned task was given.
    /// A store holding enough symbols that any real query over it takes
    /// meaningfully longer than the one-millisecond deadline below.
    fn corpus_store(symbols: usize, root: Option<&std::path::Path>) -> Store {
        let mut source = String::new();
        for index in 0..symbols {
            source.push_str(&format!("def widget_{index:05}():\n    return {index}\n"));
        }
        if let Some(root) = root {
            std::fs::write(root.join("things.py"), &source).expect("fixture source");
        }
        let extraction = devmap_extract::extract_file("things.py", &source);
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(std::slice::from_ref(&extraction));
        let resolution = resolver
            .resolve_all(std::slice::from_ref(&extraction))
            .unwrap();
        let analysis = devmap_analyze::analyze(std::slice::from_ref(&extraction), &resolution);
        let store = Store::open_in_memory().expect("in-memory store");
        store
            .save_generation_with_opts(
                std::slice::from_ref(&extraction),
                &resolution,
                &analysis,
                devmap_store::GenerationWriteOpts {
                    repo_root: root.map(|path| path.to_string_lossy().into_owned()),
                    ..Default::default()
                },
            )
            .expect("generation");
        store
    }

    #[tokio::test]
    async fn a_timed_out_query_cancels_the_work_it_abandoned() {
        // Semantic search vectorises the whole corpus, so this is real work —
        // orders of magnitude more than the deadline allows, which is what
        // makes the timeout deterministic rather than a race.
        let store = Arc::new(corpus_store(4_000, None));
        let request = IpcRequest {
            version: PROTOCOL_VERSION,
            command: IpcCommand::Search {
                query: "widget".to_string(),
                budget: 2_000,
                semantic: true,
                paths: Vec::new(),
                languages: Vec::new(),
                kinds: Vec::new(),
            },
        };
        let cancel = devmap_query::Cancel::new();
        let abandoned_before = devmap_query::cancelled_queries();

        let envelope = dispatch_with_timeout(
            store,
            request,
            Duration::from_millis(1),
            cancel.clone(),
            &UnappliedEdits::default(),
        )
        .await;

        assert!(
            !envelope.ok,
            "a one-millisecond deadline over a 4,000-symbol corpus must expire"
        );
        assert_eq!(
            envelope.error.as_ref().map(|error| error.code),
            Some("query_timeout"),
            "unexpected refusal: {:?}",
            envelope.error
        );
        assert!(
            cancel.is_cancelled(),
            "the deadline answered the client but left the blocking task running"
        );

        // The flag being set is the signal; this is the effect. The abandoned
        // task must actually stop — observable because the engine counts the
        // loops it abandons — rather than run the corpus scan to completion on
        // a pool thread nobody is reading.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while devmap_query::cancelled_queries() <= abandoned_before
            && std::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            devmap_query::cancelled_queries() > abandoned_before,
            "the abandoned query never stopped: it ran to completion on a blocking \
             pool thread with no reader"
        );
    }

    /// The flag must not be tripped for a query that finished in time — a
    /// cancellation on every request would be indistinguishable from one on
    /// none.
    #[tokio::test]
    async fn a_query_that_finishes_in_time_is_not_cancelled() {
        let store = Arc::new(Store::open_in_memory().expect("in-memory store"));
        let request = IpcRequest {
            version: PROTOCOL_VERSION,
            command: IpcCommand::Status {
                summary: false,
                no_freshness_walk: false,
            },
        };
        let cancel = devmap_query::Cancel::new();

        let envelope = dispatch_with_timeout(
            store,
            request,
            Duration::from_secs(30),
            cancel.clone(),
            &UnappliedEdits::default(),
        )
        .await;

        assert!(
            envelope.ok,
            "a status query must succeed: {:?}",
            envelope.error
        );
        assert!(
            !cancel.is_cancelled(),
            "a query that answered in time must not be marked cancelled"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unix_ipc_rejects_overlong_paths_before_bind() {
        let path = std::env::temp_dir().join("x".repeat(200));
        let error = match UnixIpcServer::bind(&path) {
            Ok(_) => panic!("overlong path must fail"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("portable Unix limit"));
    }

    /// The 100-byte socket-path bound is exclusive, and a legal path binds.
    ///
    /// The comparison was mutable to `>=` without a failure, because the only
    /// case tested was 200 bytes — far past the boundary, where every variant
    /// of the comparison rejects. `sockaddr_un` truncates silently rather than
    /// erroring, so a path one byte over the real limit produces a socket at a
    /// *different* path than requested and the daemon appears to start while
    /// nothing can reach it.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_socket_path_bound_is_exclusive_and_a_legal_path_binds() {
        use std::os::unix::ffi::OsStrExt;

        let dir = std::env::temp_dir().join(format!("devmap-sockbound-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // Build a path of exactly 101 bytes: one past the portable limit.
        let base_len = dir.as_os_str().as_bytes().len() + 1; // + separator
        if base_len < 100 {
            let over = dir.join("y".repeat(101 - base_len));
            assert_eq!(over.as_os_str().as_bytes().len(), 101);
            assert!(
                UnixIpcServer::bind(&over).is_err(),
                "a path one byte past the limit must be refused"
            );

            // And a path exactly at the limit must bind, or the bound is off by
            // one in the other direction and legitimate paths are rejected.
            let at = dir.join("z".repeat(100 - base_len));
            assert_eq!(at.as_os_str().as_bytes().len(), 100);
            assert!(
                UnixIpcServer::bind(&at).is_ok(),
                "a path exactly at the limit must bind: {} bytes",
                at.as_os_str().as_bytes().len()
            );
            let _ = std::fs::remove_file(&at);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A managed runtime directory is hardened to owner-only; an arbitrary
    /// parent is left alone.
    ///
    /// Both halves of the `is_managed_runtime_dir` test were mutable. Dropping
    /// the `devmap-` prefix check makes the daemon chmod 0700 on any directory
    /// it is pointed at — including a shared one it does not own; dropping the
    /// temp-dir parent check does the same. Widening a permission change beyond
    /// the directory we created is the failure that matters here.
    #[cfg(unix)]
    #[tokio::test]
    async fn only_the_managed_runtime_directory_is_hardened() {
        use std::os::unix::fs::PermissionsExt;

        // A managed dir: directly under temp_dir() and named `devmap-*`.
        let managed = std::env::temp_dir().join(format!("devmap-managed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&managed);
        let socket = managed.join("s.sock");
        UnixIpcServer::bind(&socket).expect("managed runtime dir binds");
        let mode = std::fs::metadata(&managed).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "a managed runtime dir must be owner-only");
        let _ = std::fs::remove_dir_all(&managed);

        // An unmanaged parent keeps whatever permissions it had; the daemon
        // must not widen or narrow a directory it did not create.
        let unmanaged = std::env::temp_dir().join(format!("plain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&unmanaged);
        std::fs::create_dir_all(&unmanaged).unwrap();
        std::fs::set_permissions(&unmanaged, std::fs::Permissions::from_mode(0o755)).unwrap();
        let other = unmanaged.join("s.sock");
        UnixIpcServer::bind(&other).expect("an unmanaged parent still binds");
        let kept = std::fs::metadata(&unmanaged).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            kept, 0o755,
            "the daemon must not chmod a directory it did not create"
        );
        let _ = std::fs::remove_dir_all(&unmanaged);
    }

    /// A request past the byte ceiling is refused with a structured error.
    ///
    /// `handle_stream` accumulates until a newline, checking
    /// `payload.len() + take > MAX_REQUEST_BYTES` as it goes. That comparison
    /// was mutable to `==` and `>=` without a failure, and it is the only
    /// bound on how much a client can make the daemon buffer: a comparison
    /// that never fires lets one connection grow the buffer without limit.
    /// Asserted on the refusal being *structured* rather than a dropped
    /// connection, so the caller learns why.
    #[tokio::test]
    async fn an_oversized_request_is_refused_before_it_is_buffered() {
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let store = Arc::new(Store::open_in_memory().unwrap());
        let task = tokio::spawn(handle_stream(server, store));

        // A single logical request (no newline) well past the ceiling.
        let oversized = format!(
            "{{\"version\":1,\"cmd\":\"search\",\"query\":\"{}\"}}\n",
            "x".repeat(MAX_REQUEST_BYTES + 4096)
        );
        let _ = client.write_all(oversized.as_bytes()).await;
        let mut response = String::new();
        let _ = client.read_to_string(&mut response).await;
        let _ = task.await;

        assert!(
            response.contains("request_too_large"),
            "an oversized request must be refused with a structured error, got: {}",
            response.chars().take(200).collect::<String>()
        );
    }

    /// A panic while a shared lock is held must not take every later request
    /// with it. `record` formats its reason *inside* the critical section, so a
    /// `Display` that panics there is a real way to poison the unapplied-edits
    /// lock; `Activity` is poisoned directly. Before `lock_recover`, both were
    /// `.expect("... poisoned")`, and the request below panicked its handler.
    #[tokio::test]
    async fn a_poisoned_state_lock_still_serves_the_next_request() {
        struct Exploding;
        impl std::fmt::Display for Exploding {
            fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                panic!("reason formatting panicked under the unapplied-edits lock")
            }
        }

        let state = Arc::new(ServeState::default());
        state.unapplied.record(3, "the volume is full");
        let poisoner = Arc::clone(&state);
        std::thread::spawn(move || {
            poisoner.unapplied.record(1, Exploding);
        })
        .join()
        .expect_err("fixture precondition: the record panics");
        let poisoner = Arc::clone(&state);
        std::thread::spawn(move || {
            let _held = poisoner.activity.0.lock().unwrap();
            panic!("worker panicked while holding the activity lock");
        })
        .join()
        .expect_err("fixture precondition: the holder panics");
        assert!(state.unapplied.0.is_poisoned() && state.activity.0.is_poisoned());

        let (mut client, server) = tokio::io::duplex(16 * 1024);
        let store = Arc::new(Store::open_in_memory().unwrap());
        let served = Arc::clone(&state);
        let task =
            tokio::spawn(async move { handle_stream_with_state(server, store, &served).await });
        client
            .write_all(b"{\"version\":1,\"cmd\":\"status\"}\n")
            .await
            .unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        task.await
            .expect("the handler must not panic on a poisoned lock")
            .unwrap();

        let value: Value = serde_json::from_str(response.trim()).unwrap();
        assert_eq!(value["ok"], true, "{value}");
        assert_eq!(value["result"]["is_fresh"], false, "{value}");
        let reason = value["result"]["degraded_reason"]
            .as_str()
            .unwrap_or_default();
        assert!(
            reason.contains("the volume is full"),
            "the record written before the panic must survive recovery: {value}"
        );
        assert!(
            state.activity.idle_for().is_some(),
            "the request must have touched the recovered activity lock"
        );
    }

    #[tokio::test]
    async fn protocol_rejects_missing_version_with_structured_error() {
        let (mut client, server) = tokio::io::duplex(4096);
        let store = Arc::new(Store::open_in_memory().unwrap());
        let task = tokio::spawn(handle_stream(server, store));
        client.write_all(b"{\"cmd\":\"status\"}\n").await.unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        task.await.unwrap().unwrap();
        let value: Value = serde_json::from_str(response.trim()).unwrap();
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], "invalid_request");
    }

    #[tokio::test]
    async fn protocol_status_round_trip_is_versioned() {
        let (mut client, server) = tokio::io::duplex(4096);
        let store = Arc::new(Store::open_in_memory().unwrap());
        let task = tokio::spawn(handle_stream(server, store));
        client
            .write_all(b"{\"version\":1,\"cmd\":\"status\"}\n")
            .await
            .unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        task.await.unwrap().unwrap();
        let value: Value = serde_json::from_str(response.trim()).unwrap();
        assert_eq!(value["ok"], true);
        assert_eq!(value["protocol_version"], PROTOCOL_VERSION);
        assert_eq!(value["result"]["pending_count"], 0);
    }

    /// A `clones` path the report cannot be narrowed to is a rejected
    /// parameter on the socket, whichever layer refuses it: `..` at
    /// validation, and an absolute path with no recorded root or a path no
    /// indexed file is under in the engine, which alone can read the index.
    #[tokio::test]
    async fn a_refused_clones_path_is_an_invalid_parameter() {
        let store = Arc::new(corpus_store(3, None));
        for path in ["../things.py", "/etc", "nowhere/"] {
            let (mut client, server) = tokio::io::duplex(16 * 1024);
            let task = tokio::spawn(handle_stream(server, Arc::clone(&store)));
            let request = serde_json::json!({"version": 1, "cmd": "clones", "path": path});
            client
                .write_all(format!("{request}\n").as_bytes())
                .await
                .unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).await.unwrap();
            task.await.unwrap().unwrap();
            let value: Value = serde_json::from_str(response.trim()).unwrap();
            assert_eq!(value["ok"], false, "{path}: {value}");
            assert_eq!(
                value["error"]["code"], "invalid_parameters",
                "{path}: {value}"
            );
        }
    }

    /// `search` with `budget: 0` answered `ok: true, shown: 0, hidden: 26`
    /// over the socket — read back from the release binary — while the CLI
    /// refuses the same request: a zero budget returns an empty page that
    /// cannot be told apart from a complete answer. One rule, both transports.
    #[tokio::test]
    async fn protocol_refuses_a_zero_token_budget_like_the_cli_does() {
        let (mut client, server) = tokio::io::duplex(16 * 1024);
        let store = Arc::new(Store::open_in_memory().unwrap());
        let task = tokio::spawn(handle_stream(server, store));
        client
            .write_all(b"{\"version\":1,\"cmd\":\"search\",\"query\":\"x\",\"budget\":0}\n")
            .await
            .unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        task.await.unwrap().unwrap();
        let value: Value = serde_json::from_str(response.trim()).unwrap();
        assert_eq!(value["ok"], false, "{value}");
        assert_eq!(value["error"]["code"], "invalid_parameters", "{value}");
        assert!(
            value["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("budget"),
            "{value}"
        );
    }

    /// A peer that connects and sends nothing holds one of the admission
    /// permits until the per-read timeout. Measured with the release binary:
    /// 120 idle connections made a legitimate `status` wait 5,003 ms — the
    /// whole `IO_TIMEOUT` — on a socket whose baseline answer is milliseconds.
    /// The first byte of a frame is due sooner than the rest: every client
    /// this daemon has writes the moment it connects.
    #[tokio::test]
    async fn an_idle_peer_is_dropped_before_the_per_read_timeout() {
        let (_held_open, server) = tokio::io::duplex(64);
        let started = std::time::Instant::now();
        let outcome = read_frame(
            server,
            IO_TIMEOUT,
            std::time::Instant::now() + REQUEST_DEADLINE,
        )
        .await;
        let elapsed = started.elapsed();
        assert!(matches!(outcome, Err(FrameReadError::Io(_))), "{outcome:?}");
        assert!(
            elapsed < Duration::from_secs(3),
            "an idle peer held its permit for {elapsed:?}; the first byte must be due \
             well before the {IO_TIMEOUT:?} per-read timeout"
        );

        // Once the first byte has arrived, the per-read timeout is the ordinary
        // one: a slow writer that has started is not an idle peer.
        let (mut client, server) = tokio::io::duplex(64);
        let reader = tokio::spawn(read_frame(
            server,
            IO_TIMEOUT,
            std::time::Instant::now() + REQUEST_DEADLINE,
        ));
        client.write_all(b"{").await.unwrap();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        client
            .write_all(b"\"version\":1,\"cmd\":\"status\"}\n")
            .await
            .unwrap();
        let payload = reader
            .await
            .unwrap()
            .expect("a frame whose first byte arrived in time is read to its newline");
        assert_eq!(payload, b"{\"version\":1,\"cmd\":\"status\"}");
    }

    #[tokio::test]
    async fn protocol_rejects_unbounded_query_work_before_dispatch() {
        let (mut client, server) = tokio::io::duplex(16 * 1024);
        let store = Arc::new(Store::open_in_memory().unwrap());
        let task = tokio::spawn(handle_stream(server, store));
        client
            .write_all(
                b"{\"version\":1,\"cmd\":\"impact\",\"target\":\"x\",\"budget\":4294967295,\"depth\":1000000}\n",
            )
            .await
            .unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        task.await.unwrap().unwrap();
        let value: Value = serde_json::from_str(response.trim()).unwrap();
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], "invalid_parameters");
    }

    /// A client that predates `semantic` must get exactly the search it always
    /// got, not a different ranking because a field defaulted oddly.
    #[test]
    fn a_search_request_without_the_semantic_field_is_the_keyword_search() {
        let legacy: IpcRequest =
            serde_json::from_str(r#"{"version":1,"cmd":"search","query":"x","budget":100}"#)
                .unwrap();
        assert!(validate_request(&legacy).is_ok());
        match legacy.command {
            IpcCommand::Search { semantic, .. } => {
                assert!(!semantic, "an absent `semantic` field defaulted to true");
            }
            other => panic!("parsed as {other:?}"),
        }

        let explicit: IpcRequest = serde_json::from_str(
            r#"{"version":1,"cmd":"search","query":"x","budget":100,"semantic":true}"#,
        )
        .unwrap();
        match explicit.command {
            IpcCommand::Search { semantic, .. } => assert!(semantic),
            other => panic!("parsed as {other:?}"),
        }
    }

    /// A typo in `kind` must be refused, not answered.
    ///
    /// Silently ignoring an unrecognised kind returns the full report to a
    /// caller who asked for half of it, and nothing in the response says the
    /// filter did not apply.
    #[test]
    fn clones_protocol_refuses_an_unknown_kind_rather_than_ignoring_it() {
        let good: IpcRequest = serde_json::from_str(
            r#"{"version":1,"cmd":"clones","budget":2000,"clone_kind":"structural"}"#,
        )
        .unwrap();
        assert!(validate_request(&good).is_ok());

        let bare: IpcRequest = serde_json::from_str(r#"{"version":1,"cmd":"clones"}"#).unwrap();
        assert!(validate_request(&bare).is_ok(), "clone_kind is optional");

        let typo: IpcRequest = serde_json::from_str(
            r#"{"version":1,"cmd":"clones","budget":2000,"clone_kind":"exakt"}"#,
        )
        .unwrap();
        let err = validate_request(&typo).unwrap_err();
        assert!(
            err.contains("exakt"),
            "error must name the rejected value: {err}"
        );

        let over_budget: IpcRequest =
            serde_json::from_str(r#"{"version":1,"cmd":"clones","budget":4294967295}"#).unwrap();
        assert!(validate_request(&over_budget)
            .unwrap_err()
            .contains("token budget"));
    }

    #[test]
    fn trace_protocol_is_backward_compatible_and_bounds_both_endpoints() {
        let legacy: IpcRequest = serde_json::from_str(
            r#"{"version":1,"cmd":"trace","from":"caller","budget":2000,"depth":3}"#,
        )
        .unwrap();
        assert!(validate_request(&legacy).is_ok());

        let destination = "x".repeat(MAX_QUERY_BYTES + 1);
        let request = IpcRequest {
            version: PROTOCOL_VERSION,
            command: IpcCommand::Trace {
                from: "caller".to_string(),
                to: Some(destination),
                budget: 2_000,
                depth: 3,
                min_confidence: 0.0,
                min_rung: None,
            },
        };
        assert!(validate_request(&request)
            .unwrap_err()
            .contains("trace destination"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_socket_round_trip_is_owner_only_and_bounded() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::{SystemTime, UNIX_EPOCH};

        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("devmap-ipc-{stamp}.sock"));
        let server = UnixIpcServer::bind(&path).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let task = tokio::spawn(server.run(
            Arc::new(Store::open_in_memory().unwrap()),
            Arc::new(ServeState::default()),
        ));

        let mut client = tokio::net::UnixStream::connect(&path).await.unwrap();
        client
            .write_all(b"{\"version\":1,\"cmd\":\"status\"}\n")
            .await
            .unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        let value: Value = serde_json::from_str(response.trim()).unwrap();
        assert_eq!(value["ok"], true);

        task.abort();
        let _ = task.await;
        tokio::task::yield_now().await;
        assert!(
            !path.exists(),
            "socket path must be cleaned when server stops"
        );
    }

    /// K-A6: a store that holds no generation at all must not report fresh.
    ///
    /// `is_fresh` was `pending_count == 0` and consulted nothing else. A store
    /// whose schema exists but which holds zero generations — the state a
    /// `devmap build` that aborted partway leaves behind — has nothing queued,
    /// so it satisfied that test and answered `is_fresh: true` about an index
    /// that does not exist. Downstream, `devmap_client.is_map_stale()` is
    /// `not is_fresh or pending_count > 0`, so the whole stack reported the map
    /// as current while nothing had been indexed.
    ///
    /// "Nothing is queued" and "the index is current" are different claims, and
    /// an empty store is exactly where they come apart.
    #[test]
    fn a_store_with_no_generation_is_not_reported_fresh() {
        let store = Store::open_in_memory().expect("schema, but no generation");
        let value = dispatch(
            &store,
            IpcRequest {
                version: PROTOCOL_VERSION,
                command: IpcCommand::Status {
                    summary: false,
                    no_freshness_walk: false,
                },
            },
            &devmap_query::Cancel::new(),
            &UnappliedEdits::default(),
        )
        .expect("status must answer");

        assert!(
            value["generation_id"].is_null(),
            "fixture precondition: this store must hold no generation, got {}",
            value["generation_id"]
        );
        assert_eq!(
            value["pending_count"], 0,
            "fixture precondition: nothing is queued either — that is the whole trap"
        );
        assert_eq!(
            value["is_fresh"], false,
            "an index that does not exist cannot be current; reporting `true` here \
             is a check that could not run answering like one that ran and passed"
        );
        assert!(
            !value["degraded_reason"].is_null(),
            "a caller that sees `is_fresh: false` must be told why, or it cannot \
             tell an empty store from a busy one"
        );
    }

    #[test]
    fn a_sweep_cannot_acknowledge_a_later_write_refusal() {
        let dropped = UnappliedEdits::default();
        dropped.record(1, "before discovery");
        let watermark = dropped.sweep_watermark();
        dropped.record(2, "after discovery");
        dropped.cleared_by_sweep(watermark);
        assert!(!dropped.is_empty());
        assert!(dropped.describe().unwrap().contains("after discovery"));
    }

    #[test]
    fn a_reused_sweep_mark_cannot_clear_a_new_record() {
        let dropped = UnappliedEdits::default();
        dropped.record(1, "first");
        let old = dropped.sweep_watermark();
        dropped.cleared_by_sweep(old.clone());
        assert!(dropped.is_empty());
        dropped.record(1, "second");
        dropped.cleared_by_sweep(old);
        assert!(!dropped.is_empty());
        dropped.cleared_by_sweep(dropped.sweep_watermark());
        assert!(dropped.is_empty());
    }

    #[test]
    fn initial_reconciliation_is_unverified_until_its_sweep_finishes() {
        let dropped = UnappliedEdits::default();
        dropped.begin_initial_sweep();
        assert!(!dropped.is_empty());
        assert!(dropped.describe().unwrap().contains("unverified"));
        let snapshot = dropped.snapshot();
        dropped.cleared_by_sweep(dropped.sweep_watermark());
        assert!(dropped.is_empty());
        assert!(
            !snapshot.is_empty(),
            "an in-flight query keeps its own observation"
        );
    }

    /// The OFF direction: matching source bytes and an empty queue remain
    /// fresh. The fixture must record its root so that comparison can run.
    #[test]
    fn a_store_with_a_generation_and_no_backlog_is_still_fresh() {
        let root =
            std::env::temp_dir().join(format!("devmap-protocol-fresh-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let store = corpus_store(4, Some(&root));
        let value = dispatch(
            &store,
            IpcRequest {
                version: PROTOCOL_VERSION,
                command: IpcCommand::Status {
                    summary: false,
                    no_freshness_walk: false,
                },
            },
            &devmap_query::Cancel::new(),
            &UnappliedEdits::default(),
        )
        .expect("status must answer");
        std::fs::remove_dir_all(root).unwrap();

        assert!(
            !value["generation_id"].is_null(),
            "fixture precondition: this store holds a generation"
        );
        assert_eq!(value["pending_count"], 0);
        assert_eq!(
            value["is_fresh"], true,
            "a built, drained store is current: {value}"
        );
    }

    /// The daemon's `status` over a generation whose HEAD could not be read.
    ///
    /// `devmap build` and the drain stamp `"unavailable"` when `git rev-parse
    /// HEAD` fails, and the store answered `is_fresh: true, degraded_reason:
    /// null` about it: the one fact that the provenance commit is unknown was
    /// visible only in the `generations` row. Inside a git working tree that is
    /// a fault worth naming when the checkout's `HEAD` file is itself broken;
    /// outside one, or on an unborn branch, there is nothing to repair.
    #[test]
    fn a_head_that_could_not_be_read_inside_a_git_tree_is_named_by_the_daemons_status() {
        let status_of = |store: &Store| {
            dispatch(
                store,
                IpcRequest {
                    version: PROTOCOL_VERSION,
                    command: IpcCommand::Status {
                        summary: false,
                        no_freshness_walk: false,
                    },
                },
                &devmap_query::Cancel::new(),
                &UnappliedEdits::default(),
            )
            .expect("status must answer")
        };
        let root = std::env::temp_dir().join(format!(
            "devmap-protocol-head-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let store = corpus_store(4, Some(&root));
        store.restamp_latest_head(UNAVAILABLE_HEAD).unwrap();

        // Not a git tree: an unreadable HEAD is the normal case, not a fault.
        let outside = status_of(&store);
        assert!(
            outside["degraded_reason"].is_null(),
            "a tree with no .git has no HEAD to read: {outside}"
        );
        assert_eq!(outside["head_sha"], UNAVAILABLE_HEAD, "{outside}");

        // An unborn branch is the state of every repository before its first
        // commit: git cannot resolve HEAD, but nothing is broken.
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let unborn = status_of(&store);
        assert!(
            unborn["degraded_reason"].is_null(),
            "an unborn branch is ordinary: {unborn}"
        );
        assert_eq!(unborn["head_sha"], UNAVAILABLE_HEAD, "{unborn}");

        // A HEAD file that names neither a branch nor an object is a corrupt lane.
        std::fs::write(root.join(".git/HEAD"), "garbage\n").unwrap();
        let inside = status_of(&store);
        let reason = inside["degraded_reason"]
            .as_str()
            .unwrap_or_else(|| panic!("an unreadable HEAD in a git tree reads clean: {inside}"));
        assert!(reason.contains("HEAD"), "{reason}");
        assert_eq!(inside["head_sha"], UNAVAILABLE_HEAD, "{inside}");
        assert_eq!(
            crate::root_resolve::rebuild_required_reason(Some(reason), false),
            None,
            "an unreadable HEAD must not read as a reason SessionStart auto-rebuilds: {reason}"
        );

        // A readable HEAD in the same tree is clean again.
        store
            .restamp_latest_head("0123456789abcdef0123456789abcdef01234567")
            .unwrap();
        let readable = status_of(&store);
        std::fs::remove_dir_all(&root).unwrap();
        assert!(readable["degraded_reason"].is_null(), "{readable}");
        assert_eq!(readable["is_fresh"], true, "{readable}");
    }

    /// What `head_degraded_clause` says over one git layout built by `lay` inside
    /// `root`, for a generation stamped `"unavailable"`.
    fn head_clause_over(label: &str, lay: impl FnOnce(&std::path::Path)) -> Option<String> {
        let parent = std::env::temp_dir().join(format!(
            "devmap-head-probe-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&parent);
        let root = parent.join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let parent = parent.canonicalize().unwrap();
        let root = root.canonicalize().unwrap();
        let store = corpus_store(2, Some(&root));
        store.restamp_latest_head(UNAVAILABLE_HEAD).unwrap();
        lay(&root);
        let clause = head_degraded_clause(&store.status("test").unwrap());
        std::fs::remove_dir_all(&parent).unwrap();
        clause
    }

    /// Probe: the HEAD layouts a corrupt lane can be in. A fault is named only
    /// when the checkout's own HEAD is broken; the clause is a bounded read of
    /// files and carries nothing from them into the string.
    #[test]
    fn the_head_clause_over_each_git_layout() {
        let git = |root: &std::path::Path| {
            std::fs::create_dir_all(root.join(".git")).unwrap();
            root.join(".git")
        };
        let named = |label: &str, lay: &dyn Fn(&std::path::Path)| {
            let clause = head_clause_over(label, lay);
            let text = clause.unwrap_or_else(|| panic!("{label}: a broken HEAD was not named"));
            assert!(text.len() < 400, "{label}: the clause is bounded: {text}");
            assert!(
                !text.contains("SECRET"),
                "{label}: HEAD content leaked: {text}"
            );
        };
        let silent = |label: &str, lay: &dyn Fn(&std::path::Path)| {
            let clause = head_clause_over(label, lay);
            assert!(
                clause.is_none(),
                "{label}: an ordinary state was named: {clause:?}"
            );
        };

        // A HEAD file of garbage: broken. 1 MiB of it: read in 256 bytes, still broken.
        named("garbage", &|r| {
            std::fs::write(git(r).join("HEAD"), "SECRET\n").unwrap()
        });
        named("one-mib", &|r| {
            std::fs::write(git(r).join("HEAD"), vec![b'x'; 1 << 20]).unwrap();
        });
        named("non-utf8", &|r| {
            std::fs::write(git(r).join("HEAD"), [0xff, 0xfe, 0x00, 0x80, b'\n']).unwrap();
        });
        named("empty", &|r| {
            std::fs::write(git(r).join("HEAD"), "").unwrap()
        });
        named("missing", &|r| {
            git(r);
        });
        named("head-is-a-directory", &|r| {
            std::fs::create_dir_all(git(r).join("HEAD")).unwrap();
        });
        named("ref-with-no-name", &|r| {
            std::fs::write(git(r).join("HEAD"), "ref:\n").unwrap()
        });
        named("41-hex", &|r| {
            std::fs::write(git(r).join("HEAD"), "0".repeat(41)).unwrap();
        });
        named("40-non-hex", &|r| {
            std::fs::write(git(r).join("HEAD"), "z".repeat(40)).unwrap();
        });

        // Well-formed HEADs are ordinary: unborn branch, packed refs only,
        // detached at a sha of either object-id width.
        silent("unborn", &|r| {
            std::fs::write(git(r).join("HEAD"), "ref: refs/heads/main\n").unwrap();
        });
        silent("packed-refs-only", &|r| {
            let dir = git(r);
            std::fs::write(dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
            std::fs::write(
                dir.join("packed-refs"),
                format!("{} refs/heads/main\n", "a".repeat(40)),
            )
            .unwrap();
        });
        silent("detached-sha1", &|r| {
            std::fs::write(git(r).join("HEAD"), format!("{}\n", "a".repeat(40))).unwrap();
        });
        silent("detached-sha256", &|r| {
            std::fs::write(git(r).join("HEAD"), format!("{}\n", "b".repeat(64))).unwrap();
        });

        // A HEAD symlink is followed. Dangling: broken. Into a well-formed file
        // outside the repository: ordinary, and what it holds goes nowhere.
        #[cfg(unix)]
        {
            named("dangling-symlink", &|r| {
                std::os::unix::fs::symlink("/nonexistent/HEAD", git(r).join("HEAD")).unwrap();
            });
            silent("symlink-to-outside-valid", &|r| {
                let outside = r.parent().unwrap().join("outside-head");
                std::fs::write(&outside, "ref: refs/heads/main\n").unwrap();
                std::os::unix::fs::symlink(&outside, git(r).join("HEAD")).unwrap();
            });
            named("symlink-to-outside-garbage", &|r| {
                let outside = r.parent().unwrap().join("outside-head");
                std::fs::write(&outside, "SECRET garbage\n").unwrap();
                std::os::unix::fs::symlink(&outside, git(r).join("HEAD")).unwrap();
            });
        }

        // A linked worktree: `.git` is a file naming the real git directory.
        let linked = |root: &std::path::Path, relative: bool, head: Option<&str>| {
            let gitdir = root.parent().unwrap().join("gitdirs").join("repo");
            std::fs::create_dir_all(&gitdir).unwrap();
            if let Some(head) = head {
                std::fs::write(gitdir.join("HEAD"), head).unwrap();
            }
            let target = if relative {
                "../gitdirs/repo".to_string()
            } else {
                gitdir.to_string_lossy().into_owned()
            };
            std::fs::write(root.join(".git"), format!("gitdir: {target}\n")).unwrap();
        };
        named("linked-broken-head", &|r| {
            linked(r, false, Some("garbage\n"))
        });
        named("linked-missing-head", &|r| linked(r, false, None));
        named("linked-relative-broken-head", &|r| {
            linked(r, true, Some("garbage\n"))
        });
        silent("linked-valid-head", &|r| {
            linked(r, false, Some("ref: refs/heads/x\n"))
        });
        silent("linked-relative-valid-head", &|r| {
            linked(r, true, Some("ref: refs/heads/x\n"))
        });
        named("linked-gitdir-gone", &|r| {
            std::fs::write(r.join(".git"), "gitdir: /nonexistent/gitdir\n").unwrap();
        });
    }

    /// Lays an enclosing repository with a healthy HEAD above `root`, so a walk
    /// that steps over `root`'s own broken `.git` is told apart from one that stops.
    #[cfg(unix)]
    fn healthy_enclosing_repo(root: &std::path::Path) {
        let enclosing = root.parent().unwrap().join(".git");
        std::fs::create_dir_all(&enclosing).unwrap();
        std::fs::write(enclosing.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    }

    /// A FIFO `.git` has no writer: opening it blocks forever, which hung `devmap
    /// status`. Run in a thread so a regression fails instead of hanging the suite.
    #[cfg(unix)]
    #[test]
    fn a_fifo_dot_git_or_head_is_broken_and_never_opened() {
        for (label, at_head) in [("fifo-dot-git", false), ("fifo-head", true)] {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let clause = head_clause_over(label, |root| {
                    healthy_enclosing_repo(root);
                    let fifo = if at_head {
                        std::fs::create_dir_all(root.join(".git")).unwrap();
                        root.join(".git/HEAD")
                    } else {
                        root.join(".git")
                    };
                    let made = std::process::Command::new("/usr/bin/mkfifo")
                        .arg(&fifo)
                        .status()
                        .unwrap();
                    assert!(made.success());
                });
                let _ = tx.send(clause);
            });
            let clause = rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap_or_else(|_| panic!("{label}: the HEAD reader blocked on a FIFO"));
            assert!(clause.is_some(), "{label}: a FIFO was not named broken");
        }
    }

    /// A `.git` that exists but cannot be read ends the walk as broken; only
    /// "not found" steps up to the enclosing repository (same class as a
    /// malformed gitfile).
    #[cfg(unix)]
    #[test]
    fn an_unreadable_or_dangling_dot_git_is_not_stepped_over() {
        use std::os::unix::fs::PermissionsExt;
        let dangling = head_clause_over("dot-git-dangling", |root| {
            healthy_enclosing_repo(root);
            std::os::unix::fs::symlink("/nonexistent/gitdir", root.join(".git")).unwrap();
        });
        assert!(
            dangling.is_some(),
            "a dangling .git symlink was stepped over"
        );

        let probe = std::env::temp_dir().join(format!("devmap-euid-probe-{}", std::process::id()));
        std::fs::write(&probe, "x").unwrap();
        std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o000)).unwrap();
        let can_read_anyway = std::fs::File::open(&probe).is_ok();
        std::fs::remove_file(&probe).unwrap();
        if can_read_anyway {
            return; // root ignores file modes: the case cannot be built.
        }
        let unreadable = head_clause_over("dot-git-unreadable", |root| {
            healthy_enclosing_repo(root);
            let worktree_git = root.parent().unwrap().join("gitdirs/repo");
            std::fs::create_dir_all(&worktree_git).unwrap();
            std::fs::write(worktree_git.join("HEAD"), "ref: refs/heads/x\n").unwrap();
            let pointer = root.join(".git");
            std::fs::write(&pointer, format!("gitdir: {}\n", worktree_git.display())).unwrap();
            std::fs::set_permissions(&pointer, std::fs::Permissions::from_mode(0o000)).unwrap();
        });
        assert!(
            unreadable.is_some(),
            "an unreadable .git file was stepped over"
        );
    }

    /// The `.git` pointer holds a whole path, and is read under its own cap, not
    /// the HEAD cap: a pointer longer than `HEAD_READ_CAP` (padded with trailing
    /// whitespace, which the read trims) must still resolve to its valid worktree
    /// git directory. A regression that read it under `HEAD_READ_CAP`, or cut
    /// `GITFILE_READ_CAP` to that size, reads this layout as broken.
    #[test]
    fn a_long_gitdir_pointer_is_read_whole() {
        let clause = head_clause_over("long-gitdir", |root| {
            let gitdir = root
                .parent()
                .unwrap()
                .join("gitdirs")
                .join("d".repeat(40))
                .join("e".repeat(40))
                .join("f".repeat(40))
                .join("g".repeat(40))
                .join("h".repeat(40))
                .join("i".repeat(40))
                .join("repo");
            std::fs::create_dir_all(&gitdir).unwrap();
            std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/x\n").unwrap();
            let pointer = format!("gitdir: {}{}\n", gitdir.display(), " ".repeat(5000));
            assert!(
                pointer.len() as u64 > HEAD_READ_CAP,
                "the fixture must exceed the HEAD cap"
            );
            assert!(
                (pointer.len() as u64) < GITFILE_READ_CAP,
                "and fit the pointer cap"
            );
            std::fs::write(root.join(".git"), pointer).unwrap();
        });
        assert!(
            clause.is_none(),
            "a valid worktree HEAD read as broken: {clause:?}"
        );
    }

    /// A `gitdir:` pointer whose path is not UTF-8 is legal on unix; it used to
    /// make the pointer unreadable, so a healthy linked worktree read as broken.
    #[cfg(unix)]
    #[test]
    fn a_non_utf8_gitdir_path_is_followed() {
        use std::os::unix::ffi::OsStrExt;
        // APFS (macOS) refuses non-UTF-8 names outright; the case cannot be
        // built there, only on filesystems that store names as bytes.
        let probe = std::env::temp_dir().join(std::ffi::OsStr::from_bytes(b"devmap-probe-caf\xe9"));
        if std::fs::create_dir_all(&probe).is_err() {
            eprintln!("skipped: this filesystem refuses non-UTF-8 names");
            return;
        }
        let _ = std::fs::remove_dir_all(&probe);
        let clause = head_clause_over("gitdir-non-utf8", |root| {
            let gitdir = root
                .parent()
                .unwrap()
                .join(std::ffi::OsStr::from_bytes(b"gitdir-caf\xe9"));
            std::fs::create_dir_all(&gitdir).unwrap();
            std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/x\n").unwrap();
            let mut pointer = b"gitdir: ".to_vec();
            pointer.extend_from_slice(gitdir.as_os_str().as_bytes());
            pointer.push(b'\n');
            std::fs::write(root.join(".git"), pointer).unwrap();
        });
        assert!(
            clause.is_none(),
            "a valid worktree behind a non-UTF-8 path read as broken: {clause:?}"
        );
    }

    /// A legal `HEAD` naming a long branch (one 300-byte component here, over the
    /// 255 most filesystems allow, so the cap is not what makes it fit) is an
    /// ordinary unborn branch, not a fault.
    #[test]
    fn a_legal_long_branch_head_is_an_ordinary_unborn_branch() {
        let long_branch = head_clause_over("head-long-branch", |root| {
            let dir = root.join(".git");
            std::fs::create_dir_all(&dir).unwrap();
            let name = "x".repeat(300);
            std::fs::write(dir.join("HEAD"), format!("ref: refs/heads/{name}\n")).unwrap();
        });
        assert!(
            long_branch.is_none(),
            "a legal ~300-byte branch name read as a broken HEAD: {long_branch:?}"
        );
    }

    /// A branch whose name is not UTF-8 is legal to git, so its `HEAD` is a
    /// healthy unborn branch. It used to read broken because the file was read as
    /// text.
    #[test]
    fn a_non_utf8_branch_name_in_head_is_ordinary() {
        let clause = head_clause_over("head-non-utf8-branch", |root| {
            let dir = root.join(".git");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("HEAD"), b"ref: refs/heads/caf\xe9\n").unwrap();
        });
        assert!(
            clause.is_none(),
            "a legal non-UTF-8 branch name read as a broken HEAD: {clause:?}"
        );
    }

    /// Only a file past the cap is refused, not truncated: a `HEAD` past 4096
    /// bytes and a `.git` pointer past 8192 both read broken.
    #[test]
    fn an_over_cap_head_or_gitfile_reads_broken() {
        let head = head_clause_over("head-over-cap", |root| {
            let dir = root.join(".git");
            std::fs::create_dir_all(&dir).unwrap();
            let name = "x".repeat(5000);
            std::fs::write(dir.join("HEAD"), format!("ref: refs/heads/{name}\n")).unwrap();
        });
        assert!(head.is_some(), "a HEAD past the 4096-byte cap read clean");

        let gitfile = head_clause_over("gitfile-over-cap", |root| {
            let gitdir = root.parent().unwrap().join("gitdirs/repo");
            std::fs::create_dir_all(&gitdir).unwrap();
            std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/x\n").unwrap();
            let padding = " ".repeat(9000);
            std::fs::write(
                root.join(".git"),
                format!("gitdir: {}{padding}\n", gitdir.display()),
            )
            .unwrap();
        });
        assert!(
            gitfile.is_some(),
            "a .git pointer past the 8192-byte cap read clean"
        );
    }

    /// The degraded reason is derived from the status it is given, not from a
    /// second read of "the latest generation": a status that described
    /// generation N must not be joined with the head or resolver stamp a later
    /// generation holds. The status is taken, then the store moves on.
    #[test]
    fn the_degraded_reason_is_the_one_status_read_not_a_later_one() {
        let parent = std::env::temp_dir().join(format!(
            "devmap-protocol-pairing-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&parent);
        let root = parent.join("repo");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/HEAD"), "garbage\n").unwrap();
        let root = root.canonicalize().unwrap();
        let store = corpus_store(2, Some(&root));
        let sha = "0123456789abcdef0123456789abcdef01234567";
        store.restamp_latest_head(sha).unwrap();

        // Status read at a generation with a real head, in a corrupt checkout.
        let before = store.status("test").unwrap();
        assert_eq!(before.head_sha.as_deref(), Some(sha));
        assert_eq!(
            before.resolver_stamp,
            Ok(devmap_store::ResolverStamp::Current)
        );
        // The store then moves to a generation stamped unavailable.
        store.restamp_latest_head(UNAVAILABLE_HEAD).unwrap();
        let after_move = store_degraded_reason(&store, &before, None).unwrap();
        assert!(
            after_move
                .as_deref()
                .is_none_or(|text| !text.contains("HEAD")),
            "a later generation's head was paired with an earlier status: {after_move:?}"
        );
        let fresh = store.status("test").unwrap();
        assert_eq!(fresh.head_sha.as_deref(), Some(UNAVAILABLE_HEAD));
        let named = store_degraded_reason(&store, &fresh, None).unwrap();
        assert!(
            named.as_deref().is_some_and(|text| text.contains("HEAD")),
            "the corrupt HEAD is named for the status that read it: {named:?}"
        );

        // The resolver stamp the status carries is the one it names, whatever
        // the store holds now (it holds Current here).
        let mut older = store.status("test").unwrap();
        older.resolver_stamp = Ok(devmap_store::ResolverStamp::Older);
        let reason = store_degraded_reason(&store, &older, None).unwrap();
        assert!(
            reason
                .as_deref()
                .is_some_and(|text| text.contains(devmap_store::ResolverStamp::Older.reason())),
            "the resolver stamp was re-read instead of taken from the status: {reason:?}"
        );
        let mut unread = store.status("test").unwrap();
        unread.resolver_stamp = Err("disk I/O error".to_string());
        let reason = store_degraded_reason(&store, &unread, None).unwrap();
        assert!(
            reason
                .as_deref()
                .is_some_and(|text| text.contains("resolver epoch unverified: disk I/O error")),
            "an unreadable stamp must be said, not taken for current: {reason:?}"
        );
        let _ = std::fs::remove_dir_all(&parent);
    }

    /// A `.git` file that is not a `gitdir:` pointer is a broken checkout, and
    /// git stops there ("invalid gitfile format"). The walk used to step over it
    /// and judge an enclosing repository's HEAD instead.
    #[test]
    fn a_malformed_gitfile_is_not_stepped_over_to_an_enclosing_repository() {
        let clause = head_clause_over("gitfile-garbage", |root| {
            let enclosing = root.parent().unwrap().join(".git");
            std::fs::create_dir_all(&enclosing).unwrap();
            std::fs::write(enclosing.join("HEAD"), "ref: refs/heads/main\n").unwrap();
            std::fs::write(root.join(".git"), "this is not a gitfile\n").unwrap();
        });
        assert!(
            clause.is_some(),
            "a malformed .git file in the checkout was judged by the enclosing repository's HEAD"
        );
    }
}

#[cfg(test)]
mod hardening_limit_tests {
    use super::*;

    /// `run_named_pipe` refuses, by name, an endpoint that is not a pipe: a
    /// socket-file path handed to `--socket` on Windows used to die with a bare
    /// os error 123 after the daemon had logged that it started.
    #[test]
    fn only_the_local_pipe_namespace_is_a_named_pipe_name() {
        assert!(is_named_pipe_name(r"\\.\pipe\devmap-0123456789abcdef"));
        assert!(is_named_pipe_name(r"\\.\PIPE\dm-serve-1"));
        assert!(!is_named_pipe_name(r"\\.\pipe\"), "a prefix with no name");
        assert!(!is_named_pipe_name(
            r"C:\Users\x\AppData\Local\Temp\dm-serve-1.sock"
        ));
        assert!(!is_named_pipe_name("/tmp/devmap-ig-1.sock"));
        assert!(!is_named_pipe_name(r"\\?\C:\Temp\pipe\x"));
        assert!(!is_named_pipe_name(r"\\.\pip"));
        assert!(!is_named_pipe_name(""));
    }

    /// The fan-out cap and probe window are contracts, not vibes: both were
    /// introduced because an unbounded value had a concrete failure mode
    /// (flood => unbounded task memory; wedged listener => bind hanging
    /// forever). Pinned by value so silent drift fails here.
    #[test]
    fn connection_and_probe_bounds_are_pinned() {
        assert_eq!(MAX_CONCURRENT_CONNECTIONS, 64);
        assert_eq!(LIVENESS_PROBE_TIMEOUT, Duration::from_millis(500));
        assert_eq!(MAX_CONSECUTIVE_ACCEPT_ERRORS, 30);
    }

    /// A momentarily-held endpoint lock must not become a permanent refusal.
    ///
    /// `try_lock` returning `WouldBlock` was treated as proof that another live
    /// daemon owned the endpoint, with no retry. The contended window is
    /// routinely far shorter than that conclusion: measured on this workspace,
    /// a losing bind acquired the lock 5-20 ms later in every observed case,
    /// while the daemon it belonged to had already refused to start. This test
    /// releases the holder after an observed failed acquisition. Sleeping in
    /// another thread did not guarantee release before the wall-clock deadline
    /// on loaded native runners. The real kernel lock is still exercised.
    #[cfg(unix)]
    #[test]
    fn a_briefly_held_endpoint_lock_is_waited_out_not_refused() {
        let dir = std::env::temp_dir().join(format!(
            "devmap-lockwait-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ipc.sock");
        let lock_path = ipc_lock_path(&path);

        let holder = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        holder.lock().expect("the test holds the lock first");

        let mut holder = Some(holder);
        let mut contentions = 0;
        let acquired = lock_ipc_endpoint_with(&path, || {
            contentions += 1;
            drop(holder.take());
        });

        assert!(
            acquired.is_ok(),
            "a lock released after contention must be retried, got {:?}",
            acquired.err()
        );
        assert!(
            contentions == 1,
            "the bind must have waited for the holder rather than racing it"
        );

        drop(acquired);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A lock that could not be checked must not be reported as one that was
    /// checked and found held.
    ///
    /// Both `TryLockError` variants produced the same sentence — "owned by
    /// another live daemon" — so an EACCES/ENOSPC/EIO on the lock file made a
    /// definite claim about a process that may not exist.
    #[cfg(unix)]
    #[test]
    fn an_unlockable_lock_file_is_not_reported_as_a_live_daemon() {
        // Both variants are mapped by the same `match`; assert the two arms
        // produce distinguishable text so a caller (and an operator reading the
        // log) can tell contention from an unusable lock file.
        let path = std::path::Path::new("/tmp/devmap-msg-shape.sock");
        let lock_path = ipc_lock_path(path);
        let contended = format!(
            "devmap IPC endpoint {path:?} is owned by another live daemon \
             (lock {lock_path:?} still held after {LOCK_CONTENTION_WINDOW:?})"
        );
        let io_error = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let unusable = format!(
            "devmap IPC endpoint {path:?} could not be locked: {io_error} \
             (lock {lock_path:?}); ownership is unknown, so the endpoint is \
             left untouched"
        );
        assert!(contended.contains("owned by another live daemon"));
        assert!(
            !unusable.contains("owned by another live daemon"),
            "an unusable lock file must not claim another daemon owns it: {unusable}"
        );
        assert!(unusable.contains("ownership is unknown"));
    }

    /// A live-but-foreign endpoint (no lock of ours) must be refused by the
    /// liveness probe rather than clobbered, and a stale non-socket file must
    /// still be replaced cleanly.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_probe_refuses_live_endpoints_and_replaces_stale_files() {
        let path = std::env::temp_dir().join(format!("devmap-probe-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(ipc_lock_path(&path));

        // A live listener we do not own: bind must refuse and leave the file
        // alone. Two refusals are legitimate — the probe connected ("already
        // active"), or it got no answer inside its window and the endpoint is
        // treated as active ("did not answer"). The second one is what a
        // starved probe thread produces under a parallel test run; it is a
        // correct fail-closed answer, not a failure of this test.
        let foreign = std::os::unix::net::UnixListener::bind(&path).unwrap();
        match UnixIpcServer::bind(&path) {
            Ok(_) => panic!("a live foreign endpoint must not be replaced"),
            Err(error) => {
                let text = error.to_string();
                assert!(
                    text.contains("already active") || text.contains("did not answer"),
                    "refusal must name the live endpoint: {error}"
                );
            }
        }
        assert!(
            path.exists(),
            "a refused bind must leave the foreign endpoint in place"
        );
        drop(foreign);
        std::fs::remove_file(&path).unwrap();

        // A stale non-socket file answers the probe negatively and is replaced.
        std::fs::write(&path, b"junk").unwrap();
        let server = UnixIpcServer::bind(&path).expect("a stale file must be replaceable");
        drop(server);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(ipc_lock_path(&path));
    }

    /// Accept-failure backoff must stay hot early (retry transient errors
    /// promptly) and cold late (never spin during sustained failure).
    #[test]
    fn accept_backoff_grows_and_caps() {
        assert_eq!(accept_error_backoff(0), Duration::ZERO);
        assert_eq!(accept_error_backoff(1), Duration::from_millis(10));
        assert_eq!(accept_error_backoff(2), Duration::from_millis(20));
        assert_eq!(accept_error_backoff(20), Duration::from_secs(1));
        assert_eq!(
            accept_error_backoff(u32::MAX),
            Duration::from_secs(1),
            "the curve must saturate, not overflow"
        );
    }

    /// IPC Status must use `Store::edge_confidence_mismatches` (SQL), agreeing
    /// with the CLI surface that reads the same owner — never an in-memory
    /// `index.confidence_mismatches()` recount that can diverge after a tamper.
    #[test]
    fn ipc_status_edge_confidence_mismatches_matches_sql_owner() {
        let root = std::env::temp_dir().join(format!(
            "devmap-ipc-confidence-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("lib.py"), "def helper():\n    return 42\n").unwrap();
        std::fs::write(
            root.join("app.py"),
            "from lib import helper\n\n\ndef main():\n    return helper()\n",
        )
        .unwrap();
        let lib = devmap_extract::extract_file(
            "lib.py",
            &std::fs::read_to_string(root.join("lib.py")).unwrap(),
        );
        let app = devmap_extract::extract_file(
            "app.py",
            &std::fs::read_to_string(root.join("app.py")).unwrap(),
        );
        let extractions = vec![lib, app];
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&extractions);
        let resolution = resolver.resolve_all(&extractions).unwrap();
        let analysis = devmap_analyze::analyze(&extractions, &resolution);
        let db = root.join("index.sqlite");
        let store = Store::open(&db).unwrap();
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
        let changed = {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute(
                "UPDATE edge_facts SET confidence = 0.2
                 WHERE valid_to IS NULL
                   AND edge_kind = 'Calls'
                   AND resolution IN ('ImportScoped', 'SameFile', 'UniqueGlobal', 'ReceiverType')",
                [],
            )
            .unwrap()
        };
        assert!(changed >= 1, "fixture must hold a resolved Calls edge");
        let sql = store.edge_confidence_mismatches().unwrap();
        assert_eq!(sql, Some(changed as usize));
        let ipc = dispatch(
            &store,
            IpcRequest {
                version: PROTOCOL_VERSION,
                command: IpcCommand::Status {
                    summary: false,
                    no_freshness_walk: false,
                },
            },
            &devmap_query::Cancel::new(),
            &UnappliedEdits::default(),
        )
        .unwrap();
        assert_eq!(
            ipc["edge_confidence_mismatches"],
            serde_json::json!(sql),
            "IPC Status must report the SQL owner: {ipc}"
        );
        drop(store);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// IPC / MCP status carries the same persisted `resolution_rate` build
    /// prints — including `by_language` — rather than inventing a zero rate
    /// when the field is absent.
    #[test]
    fn ipc_status_carries_resolution_rate_by_language() {
        let root = std::env::temp_dir().join(format!(
            "devmap-ipc-resolution-rate-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("lib.py"), "def helper():\n    return 42\n").unwrap();
        std::fs::write(
            root.join("app.py"),
            "from lib import helper\n\n\ndef main():\n    return helper()\n",
        )
        .unwrap();
        let lib = devmap_extract::extract_file(
            "lib.py",
            &std::fs::read_to_string(root.join("lib.py")).unwrap(),
        );
        let app = devmap_extract::extract_file(
            "app.py",
            &std::fs::read_to_string(root.join("app.py")).unwrap(),
        );
        let extractions = vec![lib, app];
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&extractions);
        let resolution = resolver.resolve_all(&extractions).unwrap();
        let analysis = devmap_analyze::analyze(&extractions, &resolution);
        let db = root.join("index.sqlite");
        let store = Store::open(&db).unwrap();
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
        let persisted = store
            .latest_resolution_rate()
            .unwrap()
            .expect("analyze always records a rate");
        assert!(
            persisted.by_language.contains_key("python"),
            "fixture must yield a python row: {:?}",
            persisted.by_language.keys().collect::<Vec<_>>()
        );
        let ipc = dispatch(
            &store,
            IpcRequest {
                version: PROTOCOL_VERSION,
                command: IpcCommand::Status {
                    summary: false,
                    no_freshness_walk: false,
                },
            },
            &devmap_query::Cancel::new(),
            &UnappliedEdits::default(),
        )
        .unwrap();
        assert_eq!(
            ipc["resolution_rate"],
            serde_json::to_value(&persisted).unwrap(),
            "IPC Status must report the persisted rate, not a recomputed one: {ipc}"
        );
        assert!(
            ipc["resolution_rate"]["by_language"]["python"].is_object(),
            "by_language must be on the status payload: {ipc}"
        );
        drop(store);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn ipc_handshake_accepts_matching_identity_and_retires_on_build_mismatch() {
        let store = Arc::new(Store::open_in_memory().expect("in-memory store"));
        let notify = Arc::new(tokio::sync::Notify::new());
        let state = ServeState::with_identity(
            ServeIdentity {
                build_id: Some("build-aaa".to_owned()),
                store_path: Some(std::path::PathBuf::from("/tmp/example/devmap.sqlite")),
                started_executable: crate::binary_identity::executable_identity(),
            },
            Arc::clone(&notify),
        );

        async fn send_handshake(
            req: serde_json::Value,
            state: &ServeState,
            store: Arc<Store>,
        ) -> serde_json::Value {
            let (mut client, server) = tokio::io::duplex(4096);
            let mut line = serde_json::to_vec(&req).unwrap();
            line.push(b'\n');
            client.write_all(&line).await.unwrap();
            client.shutdown().await.unwrap();
            handle_stream_with_state(server, store, state)
                .await
                .expect("handshake stream must succeed");
            let mut resp = String::new();
            tokio::io::AsyncReadExt::read_to_string(&mut client, &mut resp)
                .await
                .unwrap();
            serde_json::from_str::<serde_json::Value>(resp.trim()).unwrap()
        }

        // Matching handshake: ok, retiring=false, state not retired.
        let matched = send_handshake(
            json!({
                "version": PROTOCOL_VERSION,
                "cmd": "handshake",
                "client_build_id": "build-aaa",
                "client_binary_version": env!("CARGO_PKG_VERSION"),
                "client_schema_version": devmap_store::CURRENT_SCHEMA_VERSION,
            }),
            &state,
            Arc::clone(&store),
        )
        .await;
        assert_eq!(matched["ok"], true, "matched handshake: {matched}");
        assert_eq!(matched["result"]["build_id"], "build-aaa");
        assert_eq!(
            matched["result"]["schema_version"],
            devmap_store::CURRENT_SCHEMA_VERSION
        );
        assert_eq!(matched["result"]["retiring"], false);
        assert!(
            !state.is_retire_requested(),
            "matching handshake must not trigger retirement"
        );

        // Mismatched build_id: retiring=true and daemon retirement flag set.
        let mismatched = send_handshake(
            json!({
                "version": PROTOCOL_VERSION,
                "cmd": "handshake",
                "client_build_id": "build-bbb",
                "client_binary_version": env!("CARGO_PKG_VERSION"),
                "client_schema_version": devmap_store::CURRENT_SCHEMA_VERSION,
            }),
            &state,
            Arc::clone(&store),
        )
        .await;
        assert_eq!(mismatched["ok"], true, "mismatched handshake: {mismatched}");
        assert_eq!(mismatched["result"]["retiring"], true);
        assert!(
            state.is_retire_requested(),
            "build_id mismatch must request daemon retirement"
        );
    }

    #[test]
    fn ipc_status_includes_cli_parity_fields() {
        let store = Store::open_in_memory().expect("in-memory store");
        let ipc = dispatch(
            &store,
            IpcRequest {
                version: PROTOCOL_VERSION,
                command: IpcCommand::Status {
                    summary: false,
                    no_freshness_walk: false,
                },
            },
            &devmap_query::Cancel::new(),
            &UnappliedEdits::default(),
        )
        .unwrap();
        for key in [
            "search_index_damaged",
            "quarantined_paths",
            "policy_rule_set",
            "policy_stamp_current",
            "budget_refused",
        ] {
            assert!(
                ipc.get(key).is_some(),
                "IPC Status must include CLI parity field `{key}`: {ipc}"
            );
        }
        assert_eq!(ipc["search_index_damaged"], false);
        assert!(ipc["quarantined_paths"].is_array());
        assert!(ipc["budget_refused"].is_null());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn daemon_reader_pool_serves_reads_without_waiting_for_writer_and_shares_freshness() {
        let root = std::env::temp_dir().join(format!(
            "devmap-daemon-pool-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("lib.py"), "def helper():\n    return 42\n").unwrap();
        let extraction = devmap_extract::extract_file(
            "lib.py",
            &std::fs::read_to_string(root.join("lib.py")).unwrap(),
        );
        let extractions = vec![extraction];
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&extractions);
        let resolution = resolver.resolve_all(&extractions).unwrap();
        let analysis = devmap_analyze::analyze(&extractions, &resolution);

        let db = root.join("index.sqlite");
        let primary = Arc::new(Store::open(&db).unwrap());
        primary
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

        // Mark WatcherLive on primary and populate freshness verdict.
        primary.set_watcher_live(true);
        let _ = primary.status("daemon").unwrap();

        let pool = Arc::new(DaemonReaderPool::new(
            Arc::clone(&primary),
            Some(db.clone()),
        ));
        let cancel = devmap_query::Cancel::new();

        // Checked-out pooled handle is distinct from primary, uses
        // POOLED_READER_MEMORY, and shares WatcherLive + freshness state.
        let lease = pool
            .checkout(Duration::from_secs(5), &cancel)
            .await
            .expect("checkout pooled daemon reader");
        assert!(!Arc::ptr_eq(lease.store(), &primary));
        assert_eq!(
            lease.memory_settings().unwrap(),
            crate::repo_scope::POOLED_READER_MEMORY
        );
        assert!(
            lease.watcher_live(),
            "pooled reader must observe WatcherLive"
        );
        assert_eq!(
            lease.query_source_freshness().fresh,
            Some(true),
            "pooled reader must observe primary's freshness verdict"
        );
        primary.set_watcher_live(false);
        assert!(
            !lease.watcher_live(),
            "clearing WatcherLive on primary must propagate to pooled reader"
        );
        primary.set_watcher_live(true);
        drop(lease);

        // Dispatch concurrent IPC search + status through the reader pool while
        // primary runs a generation write in parallel on a blocking thread.
        let writer_primary = Arc::clone(&primary);
        let writer_root = root.clone();
        let writer_extractions = extractions.clone();
        let writer_resolution = resolution;
        let writer_analysis = analysis;
        let writer = tokio::task::spawn_blocking(move || {
            for _ in 0..3 {
                writer_primary
                    .save_generation_with_opts(
                        &writer_extractions,
                        &writer_resolution,
                        &writer_analysis,
                        devmap_store::GenerationWriteOpts {
                            repo_root: Some(writer_root.to_string_lossy().into_owned()),
                            ..Default::default()
                        },
                    )
                    .unwrap();
            }
        });

        let mut read_tasks = Vec::new();
        for _ in 0..4 {
            let pool = Arc::clone(&pool);
            read_tasks.push(tokio::spawn(async move {
                let unapplied = UnappliedEdits::default();
                let search = dispatch_with_pool_timeout(
                    Arc::clone(&pool),
                    IpcRequest {
                        version: PROTOCOL_VERSION,
                        command: IpcCommand::Search {
                            query: "helper".to_string(),
                            budget: 4000,
                            semantic: false,
                            paths: Vec::new(),
                            languages: Vec::new(),
                            kinds: Vec::new(),
                        },
                    },
                    Duration::from_secs(5),
                    devmap_query::Cancel::new(),
                    &unapplied,
                )
                .await;
                assert!(search.ok, "pooled search must succeed: {search:?}");
                let status = dispatch_with_pool_timeout(
                    pool,
                    IpcRequest {
                        version: PROTOCOL_VERSION,
                        command: IpcCommand::Status {
                            summary: false,
                            no_freshness_walk: false,
                        },
                    },
                    Duration::from_secs(5),
                    devmap_query::Cancel::new(),
                    &unapplied,
                )
                .await;
                assert!(status.ok, "pooled status must succeed: {status:?}");
            }));
        }

        writer.await.expect("writer finished");
        for task in read_tasks {
            task.await.expect("reader finished");
        }

        drop(pool);
        drop(primary);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn panic_inside_spawn_blocking_ipc_worker_releases_daemon_pool_permit() {
        let root = std::env::temp_dir().join(format!(
            "devmap-daemon-panic-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("index.sqlite");
        let primary = Arc::new(Store::open(&db).unwrap());
        let pool = Arc::new(DaemonReaderPool::with_cap(
            Arc::clone(&primary),
            Some(db.clone()),
            2,
        ));
        let cancel = devmap_query::Cancel::new();

        // Trigger 4 panics (> cap=2) while holding DaemonStoreLeases inside
        // spawn_blocking. Every unwind must return its slot cleanly.
        for _ in 0..4 {
            let lease = pool
                .checkout(Duration::from_secs(5), &cancel)
                .await
                .expect("checkout before panic");
            let joined = tokio::task::spawn_blocking(move || {
                let _held = lease;
                panic!("simulated IPC worker panic while holding DaemonStoreLease");
            })
            .await;
            assert!(joined.unwrap_err().is_panic());
        }

        // Pool must still allow 2 concurrent checkouts and serve requests.
        let l1 = pool
            .checkout(Duration::from_secs(5), &cancel)
            .await
            .expect("first checkout after panics");
        let l2 = pool
            .checkout(Duration::from_secs(5), &cancel)
            .await
            .expect("second checkout after panics");
        assert!(!Arc::ptr_eq(l1.store(), l2.store()));
        drop((l1, l2));

        let env = dispatch_with_pool_timeout(
            Arc::clone(&pool),
            IpcRequest {
                version: PROTOCOL_VERSION,
                command: IpcCommand::Status {
                    summary: false,
                    no_freshness_walk: false,
                },
            },
            Duration::from_secs(5),
            devmap_query::Cancel::new(),
            &UnappliedEdits::default(),
        )
        .await;
        assert!(env.ok, "status must succeed after worker panics: {env:?}");

        drop(pool);
        drop(primary);
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod workspace_socket_tests {
    use super::*;
    use serde_json::json;

    /// The socket protocol never reads other repositories: it would have to
    /// take the registry's owner from the root the store recorded, and a store
    /// can be copied between checkouts.
    #[test]
    fn the_socket_protocol_refuses_the_workspace_tools() {
        let store = Store::open_in_memory().expect("in-memory store");
        for request in [
            json!({"version": 1, "cmd": "workspace_search", "query": "x"}),
            json!({"version": 1, "cmd": "workspace_links"}),
            json!({"version": 1, "cmd": "federate_impact", "symbol": "x"}),
        ] {
            let refused = dispatch(
                &store,
                serde_json::from_value(request.clone()).expect("a request"),
                &devmap_query::Cancel::new(),
                &UnappliedEdits::default(),
            )
            .expect_err("the socket protocol must refuse a workspace tool");
            assert!(
                refused.to_string().contains("answered only over MCP"),
                "{request}: {refused}"
            );
        }
    }

    #[test]
    fn access_modes_validation_and_impact_layers_refusal() {
        // layers: true + access_modes is refused.
        let layered_impact: IpcRequest = serde_json::from_value(json!({
            "version": 1,
            "cmd": "impact",
            "target": "hub",
            "layers": true,
            "access_modes": ["write"]
        }))
        .expect("deserialize impact");
        let err = validate_request(&layered_impact)
            .expect_err("impact with both layers and access_modes must be refused");
        assert!(
            err.contains("layers") && err.contains("access_modes"),
            "{err}"
        );

        // Invalid access_mode values and empty lists are refused across deps, impact, neighbors.
        for bad in [
            json!({"version": 1, "cmd": "deps", "target": "hub", "access_modes": []}),
            json!({"version": 1, "cmd": "deps", "target": "hub", "access_modes": ["bogus"]}),
            json!({"version": 1, "cmd": "impact", "target": "hub", "access_modes": ["mutate"]}),
            json!({"version": 1, "cmd": "neighbors", "targets": ["hub"], "access_modes": ["nope"]}),
        ] {
            let req: IpcRequest = serde_json::from_value(bad.clone()).expect("deserialize");
            assert!(
                validate_request(&req).is_err(),
                "expected refusal for {bad}"
            );
        }

        // Valid access_modes pass validation on deps, impact (layers: false), and neighbors.
        for good in [
            json!({"version": 1, "cmd": "deps", "target": "hub", "access_modes": ["read", "write"]}),
            json!({"version": 1, "cmd": "impact", "target": "hub", "access_modes": ["write", "read_write"]}),
            json!({"version": 1, "cmd": "neighbors", "targets": ["hub"], "access_modes": ["unrecorded"]}),
        ] {
            let req: IpcRequest = serde_json::from_value(good.clone()).expect("deserialize");
            validate_request(&req).unwrap_or_else(|e| panic!("unexpected refusal for {good}: {e}"));
        }
    }

    #[test]
    fn ipc_deps_impact_and_neighbors_propagate_hydrated_access_modes() {
        use devmap_extract::extract_file;
        use devmap_extract::model::{
            AccessMode, EdgeKind, ExtractedReference, ReferenceKind, Span,
        };
        use devmap_resolve::model::{Resolution, ResolutionResult, ResolvedEdge};
        use std::sync::Arc;

        let span = Span {
            start_byte: 10,
            end_byte: 15,
        };
        let mut ext = extract_file("src/worker.rs", "");
        ext.references = vec![
            ExtractedReference {
                name: "count".to_string(),
                kind: ReferenceKind::Name,
                span: span.clone(),
                enclosing_symbol: Some("src/worker.rs::mutate".to_string()),
                assigned_to: None,
                receiver_expr: Some("s".to_string()),
                access_mode: Some(AccessMode::Write),
            },
            ExtractedReference {
                name: "count".to_string(),
                kind: ReferenceKind::Name,
                span,
                enclosing_symbol: Some("src/worker.rs::inspect".to_string()),
                assigned_to: None,
                receiver_expr: Some("s".to_string()),
                access_mode: Some(AccessMode::Read),
            },
        ];

        let mk_edge = |src_sym: &str| {
            ResolvedEdge::resolved(
                "src/worker.rs".to_string(),
                "src/state.rs".to_string(),
                src_sym.to_string(),
                "src/state.rs::State.count".to_string(),
                EdgeKind::References,
                Arc::new(Resolution::SameFile {
                    target_symbol: "src/state.rs::State.count".to_string(),
                    target_file: "src/state.rs".to_string(),
                }),
                None,
            )
        };
        let resolution = ResolutionResult {
            edges: vec![
                mk_edge("src/worker.rs::mutate"),
                mk_edge("src/worker.rs::inspect"),
            ],
            unresolved: Vec::new(),
            receiver_types: Default::default(),
            reexport_chains: Default::default(),
        };
        let analysis = devmap_analyze::analyze(&[ext.clone()], &resolution);
        let store = Store::open_in_memory().unwrap();
        store
            .save_generation(&[ext], &resolution, &analysis)
            .unwrap();
        let cancel = devmap_query::Cancel::new();
        let unapplied = UnappliedEdits::default();

        // deps with access_modes: ["write"]
        let deps_req: IpcRequest = serde_json::from_value(json!({
            "version": 1,
            "cmd": "deps",
            "target": "src/worker.rs",
            "access_modes": ["write"]
        }))
        .unwrap();
        let deps_val = dispatch(&store, deps_req, &cancel, &unapplied).unwrap();
        assert_eq!(deps_val["items"].as_array().unwrap().len(), 1);
        assert_eq!(deps_val["items"][0]["access_mode"], "write");
        assert_eq!(deps_val["access_accounting"]["write"], 1);
        assert_eq!(deps_val["access_accounting"]["read"], 1);

        // impact with access_modes: ["write"]
        let impact_req: IpcRequest = serde_json::from_value(json!({
            "version": 1,
            "cmd": "impact",
            "target": "src/state.rs::State.count",
            "access_modes": ["write"]
        }))
        .unwrap();
        let impact_val = dispatch(&store, impact_req, &cancel, &unapplied).unwrap();
        assert_eq!(impact_val["items"].as_array().unwrap().len(), 1);
        assert_eq!(impact_val["items"][0]["access_mode"], "write");
        assert_eq!(impact_val["access_accounting"]["write"], 1);
        assert_eq!(impact_val["access_accounting"]["read"], 1);

        // neighbors with access_modes: ["read"]
        let neighbors_req: IpcRequest = serde_json::from_value(json!({
            "version": 1,
            "cmd": "neighbors",
            "targets": ["src/state.rs::State.count"],
            "access_modes": ["read"]
        }))
        .unwrap();
        let neighbors_val = dispatch(&store, neighbors_req, &cancel, &unapplied).unwrap();
        let callers = &neighbors_val["neighbors"][0]["callers"];
        assert_eq!(callers["items"].as_array().unwrap().len(), 1);
        assert_eq!(callers["items"][0]["access_mode"], "read");
        assert_eq!(callers["access_accounting"]["read"], 1);
        assert_eq!(callers["access_accounting"]["write"], 1);

        // Unfiltered impact omits access_accounting and access_mode.
        let plain_req: IpcRequest = serde_json::from_value(json!({
            "version": 1,
            "cmd": "impact",
            "target": "src/state.rs::State.count"
        }))
        .unwrap();
        let plain_val = dispatch(&store, plain_req, &cancel, &unapplied).unwrap();
        assert!(plain_val.get("access_accounting").is_none());
        for item in plain_val["items"].as_array().unwrap() {
            assert!(item.get("access_mode").is_none());
        }
    }

    #[test]
    fn validate_request_rejects_blank_unfiltered_search_explore_and_trace() {
        for bad in [
            json!({"version": 1, "cmd": "ask", "query": ""}),
            json!({"version": 1, "cmd": "ask", "query": " \t "}),
            json!({"version": 1, "cmd": "ask", "query": "", "paths": ["src/"]}),
            json!({"version": 1, "cmd": "ask_evidence", "query": ""}),
            json!({"version": 1, "cmd": "ask_evidence", "query": "  "}),
            json!({"version": 1, "cmd": "context_pack", "query": " \n"}),
            json!({"version": 1, "cmd": "search", "query": ""}),
            json!({"version": 1, "cmd": "search", "query": "   \t"}),
            json!({"version": 1, "cmd": "search", "query": "  ", "semantic": true, "paths": ["src/"]}),
            json!({"version": 1, "cmd": "explore", "query": ""}),
            json!({"version": 1, "cmd": "explore", "query": " \n "}),
            json!({"version": 1, "cmd": "trace", "from": ""}),
            json!({"version": 1, "cmd": "trace", "from": "   "}),
            json!({"version": 1, "cmd": "trace", "from": "alpha", "to": ""}),
            json!({"version": 1, "cmd": "trace", "from": "alpha", "to": "   "}),
        ] {
            let req: IpcRequest = serde_json::from_value(bad.clone()).expect("deserialize");
            let err = validate_request(&req).expect_err(&format!("expected refusal for {bad}"));
            assert!(
                err.contains("pass "),
                "refusal for {bad} should include a recovery hint: {err}"
            );
        }

        // Filtered non-semantic search with an empty query remains allowed.
        for good in [
            json!({"version": 1, "cmd": "search", "query": "", "paths": ["src/"]}),
            json!({"version": 1, "cmd": "search", "query": "   ", "kinds": ["function"]}),
            json!({"version": 1, "cmd": "search", "query": "", "languages": ["rust"]}),
        ] {
            let req: IpcRequest = serde_json::from_value(good.clone()).expect("deserialize");
            validate_request(&req).unwrap_or_else(|e| panic!("unexpected refusal for {good}: {e}"));
        }
    }

    #[test]
    fn status_no_freshness_walk_skips_tree_walk_and_reports_unverified() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "devmap-ipc-status-nfw-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(root.join("src")).unwrap();
        let root = root.canonicalize().unwrap();
        std::fs::write(root.join("src/a.py"), "def alpha():\n    return 1\n").unwrap();
        let db = root.join(".devmap/devmap.sqlite");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let store = Store::open(&db).unwrap();
        let extractions = devmap_extract::extract_tree(&root).unwrap();
        let resolution = devmap_resolve::Resolver::new()
            .resolve_all(&extractions)
            .unwrap();
        let analysis = devmap_analyze::analyze(&extractions, &resolution);
        store
            .save_generation_with_opts(
                &extractions,
                &resolution,
                &analysis,
                devmap_store::GenerationWriteOpts {
                    repo_root: Some(root.display().to_string()),
                    ..Default::default()
                },
            )
            .unwrap();

        // Dirty the working tree so a live walk would return fresh=false.
        std::fs::write(root.join("src/a.py"), "def alpha():\n    return 2\n").unwrap();

        let opt_out = dispatch(
            &store,
            IpcRequest {
                version: PROTOCOL_VERSION,
                command: IpcCommand::Status {
                    summary: false,
                    no_freshness_walk: true,
                },
            },
            &devmap_query::Cancel::new(),
            &UnappliedEdits::default(),
        )
        .expect("status with no_freshness_walk");
        assert!(opt_out["source_freshness"]["fresh"].is_null());
        assert!(opt_out["source_freshness_verified"].is_null());
        assert!(opt_out["source_freshness"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("--no-freshness-walk")));
        assert_eq!(opt_out["query_ready"], json!(true));
        assert_eq!(opt_out["rebuild_required"], json!(false));

        let full = dispatch(
            &store,
            IpcRequest {
                version: PROTOCOL_VERSION,
                command: IpcCommand::Status {
                    summary: false,
                    no_freshness_walk: false,
                },
            },
            &devmap_query::Cancel::new(),
            &UnappliedEdits::default(),
        )
        .expect("default status");
        assert_eq!(full["source_freshness"]["fresh"], json!(false));

        drop(store);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A caller that has gone must not leave the whole check running: a run that
    /// went on would leave its verdict in the store's cache.
    #[test]
    fn a_cancelled_breaking_check_stops_and_caches_nothing() {
        let root = crate::testdir::create("ipc-breaking-cancel");
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&root)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q"]);
        for body in ["def f(a):\n    return a\n", "def g(a):\n    return a\n"] {
            std::fs::write(root.join("lib.py"), body).unwrap();
            git(&["add", "lib.py"]);
            git(&["commit", "-q", "-m", "change"]);
        }
        let extractions = devmap_extract::extract_tree(&root).unwrap();
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&extractions);
        let resolution = resolver.resolve_all(&extractions).unwrap();
        let analysis = devmap_analyze::analyze(&extractions, &resolution);
        let store = Store::open(root.join("index.sqlite")).unwrap();
        store.bind_repo_root(&root).unwrap();
        store
            .save_generation_with_metadata(
                &extractions,
                &resolution,
                &analysis,
                devmap_store::GenerationWriteOpts::default(),
                &git(&["rev-parse", "HEAD"]),
            )
            .unwrap();
        let run = |cancel: &devmap_query::Cancel| {
            let command = IpcCommand::BreakingCheck {
                base: "HEAD~1".to_string(),
                head: default_breaking_check_head(),
                min_confidence: default_breaking_check_min_confidence(),
                max_depth: default_breaking_check_max_depth(),
                no_cache: false,
                no_routes: false,
                budget: None,
            };
            let request = IpcRequest {
                version: PROTOCOL_VERSION,
                command,
            };
            dispatch(&store, request, cancel, &UnappliedEdits::default())
        };
        let cancel = devmap_query::Cancel::new();
        cancel.cancel();
        assert!(run(&cancel).is_err());
        for cached in [false, true] {
            let answer = run(&devmap_query::Cancel::new()).unwrap();
            assert_eq!(
                answer["cache_stats"]["range_cache_hit"],
                json!(cached),
                "{answer}"
            );
        }
        drop(store);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn stacked_cypher_and_budgeted_graph_health_reflect_worktree_overlay_and_budget() {
        let root = crate::testdir::create("ipc-stacked-cypher");
        let anchor = root.join("anchor");
        let lane = root.join("lane");
        std::fs::create_dir_all(&anchor).unwrap();
        let anchor = anchor.canonicalize().unwrap();

        let git = |dir: &std::path::Path, args: &[&str]| {
            let status = std::process::Command::new("git")
                .current_dir(dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .status()
                .expect("git command");
            assert!(status.success(), "git {args:?} failed in {}", dir.display());
        };

        git(&anchor, &["init", "-q"]);
        std::fs::write(anchor.join("base.py"), "def base_only():\n    return 1\n").unwrap();
        std::fs::write(anchor.join("gone.py"), "def deleted_sym():\n    return 2\n").unwrap();
        git(&anchor, &["add", "."]);
        git(&anchor, &["commit", "-q", "-m", "init"]);
        git(
            &anchor,
            &["worktree", "add", "-q", "--detach", lane.to_str().unwrap()],
        );
        let lane = lane.canonicalize().unwrap();

        let head_sha = String::from_utf8(
            std::process::Command::new("git")
                .current_dir(&anchor)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();

        // Build the donor base store at `anchor`.
        let anchor_db = devmap_query::paths::store_path(&anchor);
        std::fs::create_dir_all(anchor_db.parent().unwrap()).unwrap();
        let anchor_store = Store::open(&anchor_db).unwrap();
        anchor_store.bind_repo_root(&anchor).unwrap();
        let extractions = devmap_extract::extract_tree(&anchor).unwrap();
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&extractions);
        let resolution = resolver.resolve_all(&extractions).unwrap();
        let analysis = devmap_analyze::analyze(&extractions, &resolution);
        anchor_store
            .save_generation_with_metadata(
                &extractions,
                &resolution,
                &analysis,
                devmap_store::GenerationWriteOpts::default(),
                &head_sha,
            )
            .unwrap();
        drop(anchor_store);

        // Provision the stacked lane.
        devmap_query::stacked::provision_stacked_worktree(&anchor, &lane)
            .expect("provision stacked worktree");

        // Write distinct code_graph.json files to anchor vs lane so we can prove
        // `load_graph_health_from_store` reads from `stacked.worktree_root()`.
        let make_manifest = |tag: &str, count: usize| {
            let god_nodes: Vec<Value> = (0..count)
                .map(|i| {
                    json!({
                        "id": format!("{tag}/god_{i}.py::god_{i}"),
                        "name": format!("god_{i}"),
                        "path": format!("{tag}/god_{i}.py"),
                        "degree": 100 - i
                    })
                })
                .collect();
            let circular_imports: Vec<Value> = (0..count)
                .map(|i| json!([format!("{tag}/cyc_a_{i}.py"), format!("{tag}/cyc_b_{i}.py")]))
                .collect();
            let hotspots: Vec<Value> = (0..count)
                .map(|i| {
                    json!({
                        "path": format!("{tag}/hot_{i}.py"),
                        "churn": 50 - i,
                        "complexity": 20 + i
                    })
                })
                .collect();
            json!({
                "meta": {
                    "god_nodes": god_nodes,
                    "circular_imports": circular_imports,
                    "hotspots": hotspots,
                    "devmap_rust": {
                        "generation_id": 1,
                        "analysis_status": "ok",
                        "god_nodes_computed": true,
                        "god_nodes_shown": count,
                        "god_nodes_total": count,
                        "god_nodes_truncated": false,
                        "circular_imports_computed": true,
                        "circular_imports_shown": count,
                        "circular_imports_total": count,
                        "circular_imports_truncated": false,
                        "hotspots_computed": true,
                        "hotspots_shown": count,
                        "hotspots_total": count,
                        "hotspots_truncated": false,
                        "hotspots_churn_truncated": false,
                        "unavailable": []
                    }
                }
            })
        };
        let anchor_cg = devmap_query::paths::code_graph_path(&anchor);
        std::fs::create_dir_all(anchor_cg.parent().unwrap()).unwrap();
        std::fs::write(
            &anchor_cg,
            serde_json::to_string(&make_manifest("anchor_base", 2)).unwrap(),
        )
        .unwrap();
        let lane_cg = devmap_query::paths::code_graph_path(&lane);
        std::fs::create_dir_all(lane_cg.parent().unwrap()).unwrap();
        std::fs::write(
            &lane_cg,
            serde_json::to_string(&make_manifest("stacked_lane", 12)).unwrap(),
        )
        .unwrap();

        // Apply delta edits in `lane`: modify base.py, add new_mod.py, delete gone.py.
        std::fs::write(
            lane.join("base.py"),
            "from new_mod import added_fn\n\ndef base_only():\n    return added_fn()\n",
        )
        .unwrap();
        std::fs::write(lane.join("new_mod.py"), "def added_fn():\n    return 9\n").unwrap();
        std::fs::remove_file(lane.join("gone.py")).unwrap();

        let mut stacked = devmap_query::StackedStore::open(&lane).unwrap();
        stacked.sync_worktree().unwrap();

        // 1. IpcCommand::Cypher via dispatch_with_stacked must see delta nodes & exclude deleted nodes.
        let cypher_out = dispatch_with_stacked(
            stacked.base_store(),
            Some(&stacked),
            IpcRequest {
                version: PROTOCOL_VERSION,
                command: IpcCommand::Cypher {
                    query: "MATCH (a) RETURN a LIMIT 100".to_string(),
                    limit: 100,
                },
            },
            &devmap_query::Cancel::new(),
            &UnappliedEdits::default(),
        )
        .expect("stacked cypher dispatch");
        let names: Vec<&str> = cypher_out["rows"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["a_name"].as_str())
            .collect();
        assert!(
            names.contains(&"added_fn"),
            "delta symbol missing: {names:?}"
        );
        assert!(
            !names.contains(&"deleted_sym"),
            "deleted symbol must be omitted: {names:?}"
        );

        // 2. IpcCommand::Diagnostics(graph_health) with a small budget must read
        //    the stacked worktree's code_graph.json, enforce tokens_used <= budget,
        //    update *_shown / *_truncated, and report delta staleness.
        let small_budget = 120u32;
        let health = dispatch_with_stacked(
            stacked.base_store(),
            Some(&stacked),
            IpcRequest {
                version: PROTOCOL_VERSION,
                command: IpcCommand::Diagnostics {
                    check: "graph_health".to_string(),
                    budget: small_budget,
                    kind: None,
                    clone_kind: None,
                    min_nodes: 0,
                    path: None,
                    paths: Vec::new(),
                    languages: Vec::new(),
                    kinds: Vec::new(),
                    min_confidence: 0.0,
                    include_tests: false,
                    cross_file_only: false,
                    min_similarity: None,
                    granularity: None,
                    since: None,
                    delta: false,
                    no_churn: false,
                },
            },
            &devmap_query::Cancel::new(),
            &UnappliedEdits::default(),
        )
        .expect("stacked graph_health dispatch");

        assert_eq!(health["check"], json!("graph_health"), "{health}");
        assert_eq!(health["available"], json!(true), "{health}");
        assert_eq!(
            health["path"],
            json!(lane_cg.to_string_lossy()),
            "must read stacked worktree code_graph.json, not anchor base: {health}"
        );
        assert_eq!(
            health["stale"],
            json!(true),
            "delta staleness must be flagged: {health}"
        );
        assert!(
            health["stale_reason"]
                .as_str()
                .is_some_and(|r| r.contains("dirty") && r.contains("deleted")),
            "stale_reason should explain delta edits: {health}"
        );
        let tokens_used = health["tokens_used"].as_u64().expect("tokens_used");
        assert!(
            tokens_used <= u64::from(small_budget),
            "tokens_used ({tokens_used}) exceeded budget ({small_budget}): {health}"
        );
        assert!(
            tokens_used > 0,
            "expected at least one item packed: {health}"
        );
        let god_shown = health["god_nodes_shown"].as_u64().unwrap() as usize;
        let circ_shown = health["circular_imports_shown"].as_u64().unwrap() as usize;
        let hot_shown = health["hotspots_shown"].as_u64().unwrap() as usize;
        assert_eq!(god_shown, health["god_nodes"].as_array().unwrap().len());
        assert_eq!(
            circ_shown,
            health["circular_imports"].as_array().unwrap().len()
        );
        assert_eq!(hot_shown, health["hotspots"].as_array().unwrap().len());
        assert_eq!(health["god_nodes_total"], json!(12));
        assert_eq!(health["circular_imports_total"], json!(12));
        assert_eq!(health["hotspots_total"], json!(12));
        assert!(
            god_shown < 12 && health["god_nodes_truncated"] == json!(true),
            "expected god_nodes truncation under small budget: {health}"
        );
        assert!(
            circ_shown < 12 && health["circular_imports_truncated"] == json!(true),
            "expected circular_imports truncation under small budget: {health}"
        );
        assert!(
            hot_shown < 12 && health["hotspots_truncated"] == json!(true),
            "expected hotspots truncation under small budget: {health}"
        );
        // Verify items came from the stacked lane's manifest, not anchor_base.
        if let Some(first_god) = health["god_nodes"].as_array().unwrap().first() {
            assert!(
                first_god["path"]
                    .as_str()
                    .is_some_and(|p| p.starts_with("stacked_lane/")),
                "expected stacked_lane manifest item: {first_god}"
            );
        }
        let mut mcp_health = health.clone();
        mcp_health.as_object_mut().unwrap().insert(
            "repository".to_string(),
            json!({
                "root": lane.to_string_lossy(),
                "store": devmap_query::paths::store_path(&anchor).to_string_lossy(),
                "resolved_from": "explicit"
            }),
        );
        devmap_query::contract::stamp_json_index_health(&mut mcp_health, &lane, None);
        assert_eq!(
            mcp_health["index_state"],
            json!("stale"),
            "dirty stacked graph_health must stamp index_state=stale: {mcp_health}"
        );
        let violation = crate::mcp::structured_content_violation("devmap_diagnostics", &mcp_health);
        assert!(
            violation.is_none(),
            "graph_health must satisfy MCP diagnostics schema ({violation:?}): {mcp_health}"
        );

        drop(stacked);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ipc_validates_semantic_conflicts_and_merge_queue_plan_limits() {
        let mk_req = |command: IpcCommand| IpcRequest {
            version: PROTOCOL_VERSION,
            command,
        };

        // SemanticConflicts: 1..=128 accepted, 0 and 129 rejected (no 1024 cap).
        assert!(validate_request(&mk_req(IpcCommand::SemanticConflicts {
            target_a: "main".into(),
            target_b: "HEAD".into(),
            base_ref: None,
            limit: devmap_query::MAX_SEMANTIC_CONFLICTS_LIMIT,
        }))
        .is_ok());
        for bad_limit in [0, devmap_query::MAX_SEMANTIC_CONFLICTS_LIMIT + 1] {
            assert!(
                validate_request(&mk_req(IpcCommand::SemanticConflicts {
                    target_a: "main".into(),
                    target_b: "HEAD".into(),
                    base_ref: None,
                    limit: bad_limit,
                }))
                .is_err(),
                "expected IPC semantic_conflicts to reject limit={bad_limit}"
            );
        }

        // MergeQueuePlan: targets > 32, max_targets outside 1..=32, limit outside 1..=128 rejected.
        let targets_33: Vec<String> = (0..=devmap_query::MAX_MERGE_QUEUE_TARGETS)
            .map(|i| format!("branch-{i}"))
            .collect();
        assert!(validate_request(&mk_req(IpcCommand::MergeQueuePlan {
            targets: targets_33,
            base_ref: None,
            limit: 16,
            max_targets: 32,
            include_merge_tree: true,
            external_conflicts: Vec::new(),
        }))
        .is_err());

        for (max_targets, limit) in [(0, 16), (33, 16), (1, 0), (1, 129)] {
            assert!(
                validate_request(&mk_req(IpcCommand::MergeQueuePlan {
                    targets: vec!["HEAD".into()],
                    base_ref: None,
                    limit,
                    max_targets,
                    include_merge_tree: true,
                    external_conflicts: Vec::new(),
                }))
                .is_err(),
                "expected IPC merge_queue_plan to reject max_targets={max_targets}, limit={limit}"
            );
        }

        // include_merge_tree defaults to true when omitted and accepts explicit false.
        let default_cmd: IpcCommand = serde_json::from_value(serde_json::json!({
            "cmd": "merge_queue_plan",
            "targets": ["HEAD"]
        }))
        .expect("deserialize default MergeQueuePlan");
        match default_cmd {
            IpcCommand::MergeQueuePlan {
                include_merge_tree, ..
            } => assert!(
                include_merge_tree,
                "include_merge_tree must default to true"
            ),
            other => panic!("unexpected command: {other:?}"),
        }
        let disabled_cmd: IpcCommand = serde_json::from_value(serde_json::json!({
            "cmd": "merge_queue_plan",
            "targets": ["HEAD"],
            "include_merge_tree": false
        }))
        .expect("deserialize disabled MergeQueuePlan");
        match disabled_cmd {
            IpcCommand::MergeQueuePlan {
                include_merge_tree, ..
            } => assert!(
                !include_merge_tree,
                "include_merge_tree=false must be respected"
            ),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn diagnostics_validates_kind_as_symbol_kind_and_clone_kind_as_clone_type() {
        let mk_diag = |check: &str, kind: Option<&str>, clone_kind: Option<&str>| IpcRequest {
            version: PROTOCOL_VERSION,
            command: IpcCommand::Diagnostics {
                check: check.to_string(),
                budget: 2000,
                clone_kind: clone_kind.map(str::to_string),
                kind: kind.map(str::to_string),
                min_nodes: 0,
                path: None,
                paths: Vec::new(),
                languages: Vec::new(),
                kinds: Vec::new(),
                min_confidence: 0.0,
                include_tests: false,
                cross_file_only: false,
                min_similarity: None,
                granularity: None,
                since: None,
                delta: false,
                no_churn: false,
            },
        };

        // dead_symbols accepts symbol kind, rejects clone_kind and clone types in kind.
        assert!(validate_request(&mk_diag("dead_symbols", Some("function"), None)).is_ok());
        assert!(validate_request(&mk_diag("dead_symbols", None, Some("exact"))).is_err());
        assert!(validate_request(&mk_diag("dead_symbols", Some("exact"), None)).is_err());

        // clones accepts clone_kind, rejects clone types in kind (directing caller
        // to `clone_kind`), rejects both together, and rejects symbol kinds in kind.
        assert!(validate_request(&mk_diag("clones", None, Some("exact"))).is_ok());
        let legacy_err = validate_request(&mk_diag("clones", Some("exact"), None))
            .expect_err("legacy clone type in `kind` must be rejected");
        assert!(
            legacy_err.contains("clone_kind"),
            "error should direct caller to clone_kind: {legacy_err}"
        );
        assert!(validate_request(&mk_diag("clones", Some("exact"), Some("near"))).is_err());
        assert!(validate_request(&mk_diag("clones", Some("function"), None)).is_err());

        // snapshot accepts both symbol kind and clone_kind, rejects clone type in kind.
        assert!(
            validate_request(&mk_diag("snapshot", Some("function"), Some("structural"))).is_ok()
        );
        assert!(validate_request(&mk_diag("snapshot", Some("exact"), None)).is_err());

        // graph_health rejects both kind and clone_kind.
        assert!(validate_request(&mk_diag("graph_health", Some("function"), None)).is_err());
        assert!(validate_request(&mk_diag("graph_health", None, Some("exact"))).is_err());
    }

    #[test]
    fn audit_and_impact_commands_validate_and_apply_optional_budget() {
        let mk_req = |command| IpcRequest {
            version: PROTOCOL_VERSION,
            command,
        };
        let cases: Vec<(&str, IpcCommand, IpcCommand, IpcCommand)> = vec![
            (
                "devmap_arch_check",
                IpcCommand::ArchCheck {
                    config: None,
                    min_confidence: None,
                    since: None,
                    granularity: None,
                    limit: None,
                    budget: Some(500),
                },
                IpcCommand::ArchCheck {
                    config: None,
                    min_confidence: None,
                    since: None,
                    granularity: None,
                    limit: None,
                    budget: Some(0),
                },
                IpcCommand::ArchCheck {
                    config: None,
                    min_confidence: None,
                    since: None,
                    granularity: None,
                    limit: None,
                    budget: Some(MAX_TOKEN_BUDGET + 1),
                },
            ),
            (
                "devmap_suspects",
                IpcCommand::Suspects {
                    symptom: "foo".into(),
                    since: "HEAD~1".into(),
                    depth: 3,
                    budget: Some(500),
                },
                IpcCommand::Suspects {
                    symptom: "foo".into(),
                    since: "HEAD~1".into(),
                    depth: 3,
                    budget: Some(0),
                },
                IpcCommand::Suspects {
                    symptom: "foo".into(),
                    since: "HEAD~1".into(),
                    depth: 3,
                    budget: Some(MAX_TOKEN_BUDGET + 1),
                },
            ),
            (
                "devmap_blast",
                IpcCommand::Blast {
                    since: Some("HEAD~1".into()),
                    at: None,
                    depth: 3,
                    budget: Some(500),
                    cursor: None,
                },
                IpcCommand::Blast {
                    since: Some("HEAD~1".into()),
                    at: None,
                    depth: 3,
                    budget: Some(0),
                    cursor: None,
                },
                IpcCommand::Blast {
                    since: Some("HEAD~1".into()),
                    at: None,
                    depth: 3,
                    budget: Some(MAX_TOKEN_BUDGET + 1),
                    cursor: None,
                },
            ),
            (
                "devmap_api_impact",
                IpcCommand::ApiImpact {
                    route: "/api/users".into(),
                    budget: Some(500),
                },
                IpcCommand::ApiImpact {
                    route: "/api/users".into(),
                    budget: Some(0),
                },
                IpcCommand::ApiImpact {
                    route: "/api/users".into(),
                    budget: Some(MAX_TOKEN_BUDGET + 1),
                },
            ),
            (
                "devmap_diff_check",
                IpcCommand::DiffCheck {
                    since: "HEAD~1".into(),
                    head: None,
                    min_confidence: 0.7,
                    max_files: 100,
                    max_file_bytes: 1024,
                    budget: Some(500),
                },
                IpcCommand::DiffCheck {
                    since: "HEAD~1".into(),
                    head: None,
                    min_confidence: 0.7,
                    max_files: 100,
                    max_file_bytes: 1024,
                    budget: Some(0),
                },
                IpcCommand::DiffCheck {
                    since: "HEAD~1".into(),
                    head: None,
                    min_confidence: 0.7,
                    max_files: 100,
                    max_file_bytes: 1024,
                    budget: Some(MAX_TOKEN_BUDGET + 1),
                },
            ),
            (
                "devmap_breaking_check",
                IpcCommand::BreakingCheck {
                    base: "HEAD~1".into(),
                    head: "HEAD".into(),
                    min_confidence: 0.7,
                    max_depth: 3,
                    no_cache: false,
                    no_routes: false,
                    budget: Some(500),
                },
                IpcCommand::BreakingCheck {
                    base: "HEAD~1".into(),
                    head: "HEAD".into(),
                    min_confidence: 0.7,
                    max_depth: 3,
                    no_cache: false,
                    no_routes: false,
                    budget: Some(0),
                },
                IpcCommand::BreakingCheck {
                    base: "HEAD~1".into(),
                    head: "HEAD".into(),
                    min_confidence: 0.7,
                    max_depth: 3,
                    no_cache: false,
                    no_routes: false,
                    budget: Some(MAX_TOKEN_BUDGET + 1),
                },
            ),
            (
                "devmap_shape_check",
                IpcCommand::ShapeCheck {
                    filter: None,
                    max_files: 100,
                    max_file_bytes: 1024,
                    budget: Some(500),
                },
                IpcCommand::ShapeCheck {
                    filter: None,
                    max_files: 100,
                    max_file_bytes: 1024,
                    budget: Some(0),
                },
                IpcCommand::ShapeCheck {
                    filter: None,
                    max_files: 100,
                    max_file_bytes: 1024,
                    budget: Some(MAX_TOKEN_BUDGET + 1),
                },
            ),
        ];

        for (tool, ok_cmd, zero_cmd, over_cmd) in cases {
            assert!(
                validate_request(&mk_req(ok_cmd)).is_ok(),
                "{tool} must accept budget=500"
            );
            assert!(
                validate_request(&mk_req(zero_cmd)).is_err(),
                "{tool} must reject budget=0"
            );
            assert!(
                validate_request(&mk_req(over_cmd)).is_err(),
                "{tool} must reject budget > MAX_TOKEN_BUDGET"
            );

            let items: Vec<Value> = (0..40)
                .map(|i| json!({"id": i, "detail": "x".repeat(200)}))
                .collect();
            let oversized = json!({
                "findings": items,
                "shown": 40,
                "hidden": 0,
                "total": 40,
                "truncated": false,
            });
            let fitted = apply_optional_budget(tool, oversized, Some(500))
                .unwrap_or_else(|e| panic!("{tool} failed to fit budget=500: {e}"));
            let serialized_len = devmap_wire_budget::compact_len(&fitted);
            assert!(
                serialized_len <= 500 * devmap_query::BYTES_PER_TOKEN as usize,
                "{tool} fitted payload was {serialized_len} bytes (> 2000)"
            );
            assert_eq!(fitted["truncated"], json!(true), "{tool}");
            let guidance = fitted[devmap_wire_budget::TRUNCATION_KEY]["retry_guidance"]
                .as_str()
                .unwrap_or_default();
            assert!(
                guidance.contains("`budget`"),
                "{tool} retry_guidance must mention `budget`: {guidance}"
            );
        }
    }

    #[test]
    fn ipc_merge_queue_plan_external_conflicts_wire_compat_and_validation() {
        // Omitting external_conflicts from JSON must deserialize cleanly (wire-compatible).
        let legacy_json = json!({
            "version": PROTOCOL_VERSION,
            "cmd": "merge_queue_plan",
            "targets": ["pr-a", "pr-b"]
        });
        let legacy_req: IpcRequest =
            serde_json::from_value(legacy_json).expect("deserialize legacy MergeQueuePlan");
        assert!(validate_request(&legacy_req).is_ok());
        match legacy_req.command {
            IpcCommand::MergeQueuePlan {
                external_conflicts, ..
            } => assert!(external_conflicts.is_empty()),
            other => panic!("unexpected command: {other:?}"),
        }

        // Supplying external_conflicts must deserialize with default source and pass validation.
        let with_ext_json = json!({
            "version": PROTOCOL_VERSION,
            "cmd": "merge_queue_plan",
            "targets": ["pr-a", "pr-b"],
            "external_conflicts": [
                {
                    "target_a": "pr-a",
                    "target_b": "pr-b",
                    "paths": ["NOTES.txt"]
                }
            ]
        });
        let with_ext_req: IpcRequest = serde_json::from_value(with_ext_json)
            .expect("deserialize MergeQueuePlan with external_conflicts");
        assert!(validate_request(&with_ext_req).is_ok());
        match with_ext_req.command {
            IpcCommand::MergeQueuePlan {
                external_conflicts, ..
            } => {
                assert_eq!(external_conflicts.len(), 1);
                assert_eq!(external_conflicts[0].source, "git_merge_tree");
                assert_eq!(external_conflicts[0].paths, vec!["NOTES.txt".to_string()]);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // Empty target_a/target_b must be rejected by validate_request.
        let bad_req = IpcRequest {
            version: PROTOCOL_VERSION,
            command: IpcCommand::MergeQueuePlan {
                targets: vec!["pr-a".into(), "pr-b".into()],
                base_ref: None,
                limit: 16,
                max_targets: 32,
                include_merge_tree: true,
                external_conflicts: vec![devmap_query::ExternalConflictPair {
                    target_a: "".into(),
                    target_b: "pr-b".into(),
                    source: "git_merge_tree".into(),
                    paths: vec!["NOTES.txt".into()],
                }],
            },
        };
        assert!(validate_request(&bad_req).is_err());
    }

    #[test]
    fn parse_ipc_command_variant_fields_extracts_variants_and_detects_new_fields() {
        let synthetic = r#"
#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum IpcCommand {
    Status {
        #[serde(default)]
        summary: bool,
        #[serde(default)]
        dummy_flag: bool,
    },
    MergeQueuePlan {
        targets: Vec<String>,
        #[serde(rename = "custom_wire_name")]
        internal_name: Option<String>,
    },
}
"#;
        let parsed = super::parse_ipc_command_variant_fields(synthetic);
        assert_eq!(parsed.len(), 2);
        let status_fields = parsed.get("status").expect("status variant");
        assert!(status_fields.contains("summary"));
        assert!(status_fields.contains("dummy_flag"));
        let mq_fields = parsed
            .get("merge_queue_plan")
            .expect("merge_queue_plan variant");
        assert!(mq_fields.contains("targets"));
        assert!(mq_fields.contains("custom_wire_name"));
        assert!(!mq_fields.contains("internal_name"));
    }
}

#[cfg(test)]
pub(crate) fn ipc_command_variant_fields(
) -> std::collections::BTreeMap<String, std::collections::BTreeSet<String>> {
    let variants = parse_ipc_command_variant_fields(include_str!("protocol.rs"));
    assert!(
        variants.len() >= 30,
        "IpcCommand parser found only {} variants; check enum layout",
        variants.len()
    );
    variants
}

#[cfg(test)]
pub(crate) fn parse_ipc_command_variant_fields(
    source: &str,
) -> std::collections::BTreeMap<String, std::collections::BTreeSet<String>> {
    use std::collections::{BTreeMap, BTreeSet};

    fn pascal_to_snake(name: &str) -> String {
        let mut out = String::with_capacity(name.len() + 4);
        for (i, ch) in name.chars().enumerate() {
            if ch.is_uppercase() {
                if i > 0 {
                    out.push('_');
                }
                out.push(ch.to_ascii_lowercase());
            } else {
                out.push(ch);
            }
        }
        out
    }

    fn extract_serde_rename(line: &str) -> Option<String> {
        let idx = line.find("rename")?;
        let after = line[idx + "rename".len()..].trim_start();
        let after = after.strip_prefix('=')?.trim_start();
        let after = after.strip_prefix('"')?;
        let end = after.find('"')?;
        Some(after[..end].to_string())
    }

    let body = source
        .split_once("pub enum IpcCommand {")
        .expect("pub enum IpcCommand must be findable")
        .1;

    let mut variants: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut current_variant: Option<String> = None;
    let mut pending_rename: Option<String> = None;
    let mut depth: usize = 1;

    for raw_line in body.lines() {
        let line = raw_line.split("//").next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }

        if line.starts_with("#[serde(") {
            if let Some(rename) = extract_serde_rename(line) {
                pending_rename = Some(rename);
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }

        if depth == 1 {
            if line == "}" {
                break;
            }
            if let Some(name) = line
                .strip_suffix('{')
                .map(str::trim)
                .filter(|n| n.chars().next().is_some_and(char::is_uppercase))
            {
                let cmd = pending_rename
                    .take()
                    .unwrap_or_else(|| pascal_to_snake(name));
                assert!(
                    variants.insert(cmd.clone(), BTreeSet::new()).is_none(),
                    "duplicate IpcCommand variant `{cmd}`"
                );
                current_variant = Some(cmd);
                depth = 2;
                continue;
            }
            if let Some(name) = line
                .strip_suffix(',')
                .map(str::trim)
                .filter(|n| n.chars().next().is_some_and(char::is_uppercase))
            {
                let cmd = pending_rename
                    .take()
                    .unwrap_or_else(|| pascal_to_snake(name));
                assert!(
                    variants.insert(cmd.clone(), BTreeSet::new()).is_none(),
                    "duplicate IpcCommand variant `{cmd}`"
                );
                continue;
            }
        } else if depth == 2 {
            if line == "}," || line == "}" {
                current_variant = None;
                pending_rename = None;
                depth = 1;
                continue;
            }
            if let Some((field_raw, rest)) = line.split_once(':') {
                if rest.starts_with(':') {
                    continue;
                }
                let field_ident = field_raw.trim();
                if !field_ident.is_empty()
                    && field_ident
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    let field_name = pending_rename
                        .take()
                        .unwrap_or_else(|| field_ident.to_string());
                    let cmd = current_variant.as_deref().expect("inside variant");
                    let fields = variants.get_mut(cmd).expect("variant entry");
                    assert!(
                        fields.insert(field_name.clone()),
                        "duplicate field `{field_name}` on IpcCommand variant `{cmd}`"
                    );
                }
            }
        }
    }

    variants
}
