//! A native Model Context Protocol server over the kernel's query engine.
//!
//! # Why this exists
//!
//! Before this module the only way an agent reached the Rust kernel was through
//! the Python seam, and `DevMapClient._request` spawns a `devmap` subprocess
//! whenever no daemon socket is live. That is a process launch, a store open and
//! a store close on every tool call — paid per question, not per session.
//!
//! This server holds the store open for the life of the connection and answers
//! from it directly, so the marginal cost of a tool call is the query.
//!
//! # The one rule this module is built around
//!
//! **There is exactly one dispatcher.** MCP tool calls are translated into the
//! same [`IpcCommand`] the socket protocol already speaks and handed to the same
//! [`crate::protocol::dispatch`], behind the same [`crate::protocol::validate_request`]
//! bounds. A second implementation of "what does `impact` mean" would drift from
//! the first, and the drift would be invisible: both would answer, and only one
//! would be right.
//!
//! The translation is deliberately not a `match` over tool names building
//! `IpcCommand` variants by hand. `IpcCommand` is `#[serde(tag = "cmd")]`, so a
//! tool's argument object with `"cmd": "<name>"` inserted *is* its wire form.
//! Deserializing through serde reuses the field defaults (`default_budget`,
//! `default_depth`), the `Option` handling and the rename rules that the socket
//! path already uses. A hand-written translation would restate those defaults,
//! and a restated default is a default that can disagree.
//!
//! # Honesty
//!
//! A tool call that could not run says so. It never returns an empty success.
//! This is the repository's Class A rule at the protocol edge: a check that
//! could not run must not report what a check that ran and passed reports,
//! because an agent reading `[]` deletes the function that list was supposed to
//! protect.
//!
//! *How* it says so is not a free choice. The specification defines two
//! mechanisms and they reach different readers: `isError: true` inside the
//! result reaches the model, which is asked to self-correct; a JSON-RPC error
//! reaches the client runtime, which is not. So a bad argument *value* is a tool
//! error, and a fault in the request itself — an unknown tool, a `tools/call`
//! that does not satisfy the `CallToolRequest` schema — is a protocol error. See
//! [`RpcError::is_tool_input_fault`], which carries that judgement from the
//! point that makes it to the point that acts on it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use devmap_store::Store;
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};

use crate::admission::Admission;
use crate::mcp_answer::AnswerShape;
use crate::protocol::{
    dispatch, dispatch_with_stacked, validate_request, IpcCommand, IpcRequest, PROTOCOL_VERSION,
};
use crate::repo_scope::{
    canonicalize_path, corrupt_store_message, infer_root_from_store, is_lane_evictable_error,
    is_lane_mutex_poisoned, open_mcp_store_classified_with, store_for_repo_path,
    target_for_repo_path, CacheLookup, CorruptContext, DamageKind, DamageMemory, DamageStamp,
    IdleSweeper, LaneCache, OpenFailure, OpenReservation, PoolCheckout, RepositoryRef,
    StoreFileIdentity, StoreLease, StoreLru, StoreOrigin, DAMAGE_MEMORY_TTL, POOLED_READER_MEMORY,
    STORE_IDLE_SWEEP,
};
use crate::root_resolve::{file_uri_to_path, RootResolveInput, TargetKind, MAX_ROOTS};

/// Checked-out execution target for an MCP tool call.
///
/// Single-repository tools always check out [`CheckedOutTarget::Store`] from the
/// SQLite connection pool. Workspace tools check out
/// [`CheckedOutTarget::WorkspaceOnly`] without opening or pooling a root SQLite
/// database, so unindexed polyrepo containers holding `.devmap/workspace.json`
/// succeed cleanly.
enum CheckedOutTarget {
    Store(StoreLease, RepositoryRef),
    WorkspaceOnly(RepositoryRef),
}

impl CheckedOutTarget {
    fn attribution(&self) -> &RepositoryRef {
        match self {
            Self::Store(_, attr) | Self::WorkspaceOnly(attr) => attr,
        }
    }
}

/// How this slot decides which store file to open.
#[derive(Debug)]
enum SlotMode {
    /// A fixed path — tests, and callers that already resolved one.
    Pinned { db_path: PathBuf },
    /// Discover from MCP roots, then cwd, then optional `--db` override.
    ///
    /// `explicit_root` is a CLI `--root` pin: it wins over MCP-root ambiguity
    /// and reports `resolved_from: "root"`. It is not the process cwd.
    Resolving {
        explicit_db: Option<PathBuf>,
        client_cwd: PathBuf,
        explicit_root: Option<PathBuf>,
        /// Filled after `roots/list` (or left `None` when the client has no
        /// roots capability). `Some(vec![])` means "asked, empty".
        mcp_roots: Mutex<Option<Vec<PathBuf>>>,
        /// True when the client advertised `capabilities.roots` on initialize.
        client_has_roots: Mutex<bool>,
        /// Last applied `devmap-roots-N` sequence number. Late replies with a
        /// smaller N are dropped.
        last_applied_seq: Mutex<u64>,
        /// Most recent `roots/list` error body, kept when the previous good
        /// list is retained. Cleared on a successful apply.
        roots_error: Mutex<Option<String>>,
    },
}

/// Which kind of repository pin governs a [`StoreSlot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PinSource {
    Root,
    Db,
}

/// The store, opened on first successful use rather than at startup.
///
/// An agent host launches this server when the session begins, which on a fresh
/// clone is *before* anything has built an index. Refusing to start there would
/// remove the whole server from the agent's tool list — the agent would not see
/// a broken index, it would see no code intelligence at all, with nothing
/// naming the reason.
///
/// Opening lazily also survives the normal case: the daemon builds the store
/// while this process is already running, so a slot that resolved "missing" once
/// at startup and cached that answer would stay wrong for the rest of the
/// session. Each call retries until one succeeds.
///
/// Global MCP registration uses [`Self::resolving`]: the store path is not baked
/// into `--db`, so one server serves whichever workspace the host has open. Because
/// that process is shared across tabs, opened stores are a bounded LRU keyed by
/// canonical path rather than a single handle, and a `repo_path` argument
/// selects among them without falling back to another repository.
pub struct StoreSlot {
    mode: SlotMode,
    opened: Arc<Mutex<StoreLru>>,
    /// Bounded, file-validated, idle-evicting cache of read-only stacked lanes.
    lanes: LaneCache,
    /// Wakes tasks waiting on a full per-path reader pool when a [`StoreLease`]
    /// returns or an entry is evicted.
    pool_notify: Arc<tokio::sync::Notify>,
    /// Maps `store_path` spellings to the resolved cache key so steady-state
    /// `cache_open` hits skip `resolve_file_alias` and pay one `metadata` stat.
    aliases: Mutex<HashMap<PathBuf, PathBuf>>,
    /// Drops stores nobody has used for `repo_scope::STORE_IDLE_TTL`; started with the
    /// first store this slot opens, ended with the slot.
    sweeper: OnceLock<Option<IdleSweeper>>,
    /// Files found damaged and not changed since; see [`DamageMemory`].
    damaged: Mutex<DamageMemory>,
    unusable_mcp_roots: Mutex<usize>,
    roots_list_seq: Mutex<u64>,
    /// The executable this server was started from, taken when the slot is
    /// built — which `devmap mcp` does before it reads a frame. See
    /// [`Self::binary_replaced`].
    started_as: crate::binary_identity::ExecutableIdentity,
    /// The tools this server lists and answers; see [`ToolSet`].
    tool_set: ToolSet,
    /// Whether a `--root`-pinned server answers the workspace tools. Off by
    /// default: every pinned registration was made under the promise that it
    /// answers for that one repository, and the workspace tools read every
    /// repository its registry lists. `devmap mcp --workspace-tools` opts in.
    /// An unpinned server is not affected.
    workspace_tools_on_pin: bool,
    /// Whether answers go out as the engine wrote them, for a program that reads
    /// them; see [`Self::with_full_answers`].
    full_answers: bool,
    #[cfg(test)]
    stat_probes: AtomicUsize,
    /// Runs once, between the identity check and the open that follows it.
    #[cfg(test)]
    before_pooled_open: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl StoreSlot {
    /// Let a `--root`-pinned server answer the workspace tools
    /// (`devmap mcp --workspace-tools`). No effect on an unpinned server, which
    /// answers them already.
    pub fn with_workspace_tools(mut self, enabled: bool) -> Self {
        self.workspace_tools_on_pin = enabled;
        self
    }

    /// Why this server refuses the workspace tools, when it does: it is pinned
    /// (with `--root`, `--db`, or `StoreSlot::new`/`ready`) and was not started
    /// with `--workspace-tools`.
    pub(crate) fn workspace_tools_refusal(&self) -> Option<String> {
        let (pin, source) = self.pinned_root()?;
        if self.workspace_tools_on_pin {
            return None;
        }
        let (flag, example) = match source {
            PinSource::Root => (
                "--root",
                format!("`devmap mcp --root {} --workspace-tools`", pin.display()),
            ),
            PinSource::Db => (
                "--db",
                "`devmap mcp --db <path> --workspace-tools`".to_string(),
            ),
        };
        Some(format!(
            "refused_by_pin: this server is pinned to {} with {flag}, and a pinned server does not \
read other repositories unless it was started with --workspace-tools. Re-register it as \
{example} to let it read the repositories that repository's own \
untracked registry lists, or call through an unpinned server.",
            pin.display(),
        ))
    }

    /// Pin this slot to one store path. Used by tests and by callers that have
    /// already decided where the index lives.
    pub fn new(db_path: impl Into<PathBuf>) -> Self {
        Self {
            mode: SlotMode::Pinned {
                db_path: db_path.into(),
            },
            opened: Arc::new(Mutex::new(StoreLru::new())),
            lanes: LaneCache::new(),
            pool_notify: Arc::new(tokio::sync::Notify::new()),
            aliases: Mutex::new(HashMap::new()),
            sweeper: OnceLock::new(),
            damaged: Mutex::new(DamageMemory::default()),
            unusable_mcp_roots: Mutex::new(0),
            roots_list_seq: Mutex::new(0),
            started_as: crate::binary_identity::executable_identity(),
            tool_set: ToolSet::default(),
            workspace_tools_on_pin: false,
            full_answers: false,
            #[cfg(test)]
            stat_probes: AtomicUsize::new(0),
            #[cfg(test)]
            before_pooled_open: Mutex::new(None),
        }
    }

    /// Discover the store from MCP roots, then client cwd, then optional `--db`.
    ///
    /// `explicit_db` is only the override path from `--db` when the flag was
    /// actually passed; `None` is the global-registration case.
    ///
    /// `explicit_root` is a CLI `--root` pin. When set it resolves that
    /// repository (`resolved_from: "root"`) even when other MCP roots also have
    /// stores, and `repo_path` must name the same canonical repository.
    pub fn resolving(
        explicit_db: Option<PathBuf>,
        client_cwd: PathBuf,
        explicit_root: Option<PathBuf>,
    ) -> Self {
        let client_cwd = canonicalize_path(&client_cwd);
        Self {
            mode: SlotMode::Resolving {
                explicit_db: explicit_db.map(|p| canonicalize_path(&p)),
                client_cwd,
                explicit_root: explicit_root.map(|p| canonicalize_path(&p)),
                mcp_roots: Mutex::new(None),
                client_has_roots: Mutex::new(false),
                last_applied_seq: Mutex::new(0),
                roots_error: Mutex::new(None),
            },
            opened: Arc::new(Mutex::new(StoreLru::new())),
            lanes: LaneCache::new(),
            pool_notify: Arc::new(tokio::sync::Notify::new()),
            aliases: Mutex::new(HashMap::new()),
            sweeper: OnceLock::new(),
            damaged: Mutex::new(DamageMemory::default()),
            unusable_mcp_roots: Mutex::new(0),
            roots_list_seq: Mutex::new(0),
            started_as: crate::binary_identity::executable_identity(),
            tool_set: ToolSet::default(),
            workspace_tools_on_pin: false,
            full_answers: false,
            #[cfg(test)]
            stat_probes: AtomicUsize::new(0),
            #[cfg(test)]
            before_pooled_open: Mutex::new(None),
        }
    }

    /// An already-open store, for tests and for callers that own one.
    pub fn ready(db_path: impl Into<PathBuf>, store: Arc<Store>) -> Self {
        let db_path = db_path.into();
        let mut cache = StoreLru::new();
        cache.insert(
            db_path.clone(),
            Arc::clone(&store),
            StoreOrigin::CallerOwned,
        );
        let mut aliases = HashMap::new();
        aliases.insert(db_path.clone(), db_path.clone());
        let canon = canonicalize_path(&db_path);
        if canon != db_path {
            aliases.insert(canon, db_path.clone());
        }
        Self {
            mode: SlotMode::Pinned {
                db_path: db_path.clone(),
            },
            opened: Arc::new(Mutex::new(cache)),
            lanes: LaneCache::new(),
            pool_notify: Arc::new(tokio::sync::Notify::new()),
            aliases: Mutex::new(aliases),
            sweeper: OnceLock::new(),
            damaged: Mutex::new(DamageMemory::default()),
            unusable_mcp_roots: Mutex::new(0),
            roots_list_seq: Mutex::new(0),
            started_as: crate::binary_identity::executable_identity(),
            tool_set: ToolSet::default(),
            workspace_tools_on_pin: false,
            full_answers: false,
            #[cfg(test)]
            stat_probes: AtomicUsize::new(0),
            #[cfg(test)]
            before_pooled_open: Mutex::new(None),
        }
    }

    /// Send answers as the engine wrote them (`devmap mcp --answers full`).
    ///
    /// The default shape is for a model that pays for every byte: it lists fewer
    /// rows for the same `budget`. A program deciding from the lists (a gate, a
    /// verifier) reads what the CLI would have told it instead.
    pub fn with_full_answers(mut self, full: bool) -> Self {
        self.full_answers = full;
        self
    }

    /// Serve `tool_set` instead of every tool.
    pub fn with_tool_set(mut self, tool_set: ToolSet) -> Self {
        self.tool_set = tool_set;
        self
    }

    /// The tools this server lists and answers.
    pub fn tool_set(&self) -> ToolSet {
        self.tool_set
    }

    /// Record whether the client advertised MCP roots on `initialize`.
    pub fn set_client_has_roots(&self, has: bool) {
        if let SlotMode::Resolving {
            client_has_roots, ..
        } = &self.mode
        {
            *crate::lock_recover(client_has_roots) = has;
        }
    }

    pub fn client_has_roots(&self) -> bool {
        match &self.mode {
            SlotMode::Resolving {
                client_has_roots, ..
            } => *crate::lock_recover(client_has_roots),
            SlotMode::Pinned { .. } => false,
        }
    }

    /// Apply a `roots/list` answer. An empty list is recorded as empty, not as
    /// "never asked", so the resolve error can say so.
    pub fn set_mcp_roots(&self, roots: Vec<PathBuf>) {
        self.set_mcp_roots_result(roots, 0, 0);
    }

    pub fn set_mcp_roots_result(&self, roots: Vec<PathBuf>, skipped: usize, overflow: usize) {
        if let SlotMode::Resolving {
            mcp_roots,
            roots_error,
            ..
        } = &self.mode
        {
            let canonical: Vec<PathBuf> = roots
                .into_iter()
                .map(|root| {
                    if root.is_dir() {
                        canonicalize_path(&root)
                    } else {
                        root
                    }
                })
                .collect();
            *crate::lock_recover(mcp_roots) = Some(canonical);
            *crate::lock_recover(&self.unusable_mcp_roots) = skipped.saturating_add(overflow);
            *crate::lock_recover(roots_error) = None;
        }
        self.record_attribution_capability();
    }

    /// Record attribution capability beside the resolved store when this server
    /// process carries a recognized host session variable.
    pub(crate) fn record_attribution_capability(&self) {
        if crate::session_log::host_session_id().is_none() {
            return;
        }
        self.record_attribution_capability_now();
    }

    /// Record attribution capability beside the resolved store unconditionally
    /// (split out for deterministic unit testing without mutating process env).
    fn record_attribution_capability_now(&self) {
        let Ok(attr) = self.resolve_path(TargetKind::RepositoryStore) else {
            return;
        };
        let anchor = attr.session_log_anchor();
        if let Err(error) = crate::session_log::record_attribution_capability(&anchor) {
            tracing::warn!("attribution capability marker skipped: {error}");
        }
    }

    /// Apply a sequenced `devmap-roots-N` result. Returns false when `seq` is
    /// stale relative to the last applied reply.
    pub fn apply_roots_list_result(
        &self,
        seq: u64,
        roots: Vec<PathBuf>,
        skipped: usize,
        overflow: usize,
    ) -> bool {
        if !self.note_roots_seq(seq) {
            return false;
        }
        self.set_mcp_roots_result(roots, skipped, overflow);
        true
    }

    /// Record a sequenced `roots/list` error without clearing a previous good list.
    pub fn apply_roots_list_error(&self, seq: u64, message: String) -> bool {
        if !self.note_roots_seq(seq) {
            return false;
        }
        if let SlotMode::Resolving { roots_error, .. } = &self.mode {
            *crate::lock_recover(roots_error) = Some(message);
        }
        true
    }

    fn note_roots_seq(&self, seq: u64) -> bool {
        let SlotMode::Resolving {
            last_applied_seq, ..
        } = &self.mode
        else {
            return false;
        };
        let mut last = crate::lock_recover(last_applied_seq);
        if seq < *last {
            return false;
        }
        *last = seq;
        true
    }

    fn roots_error_message(&self) -> Option<String> {
        match &self.mode {
            SlotMode::Resolving { roots_error, .. } => crate::lock_recover(roots_error).clone(),
            SlotMode::Pinned { .. } => None,
        }
    }

    fn pinned_root(&self) -> Option<(PathBuf, PinSource)> {
        match &self.mode {
            SlotMode::Resolving {
                explicit_root: Some(root),
                ..
            } => Some((root.clone(), PinSource::Root)),
            SlotMode::Resolving {
                explicit_root: None,
                explicit_db: Some(db_path),
                ..
            } => Some((infer_root_from_store(db_path), PinSource::Db)),
            SlotMode::Resolving {
                explicit_root: None,
                explicit_db: None,
                ..
            } => None,
            SlotMode::Pinned { db_path } => Some((infer_root_from_store(db_path), PinSource::Db)),
        }
    }

    pub fn is_resolving(&self) -> bool {
        matches!(self.mode, SlotMode::Resolving { .. })
    }

    /// Next `roots/list` request. Ids are `devmap-roots-N` so a re-query after
    /// `list_changed` is not confused with the handshake request.
    pub fn next_roots_list_request(&self) -> Value {
        let n = {
            let mut seq = crate::lock_recover(&self.roots_list_seq);
            *seq = seq.saturating_add(1);
            *seq
        };
        json!({
            "jsonrpc": "2.0",
            "id": format!("devmap-roots-{n}"),
            "method": "roots/list",
            "params": {}
        })
    }

    /// The path last opened. Unresolved resolving slots return an empty path so
    /// a session log is never derived from `store_path(cwd)`.
    pub fn db_path(&self) -> PathBuf {
        if let Some(path) = crate::lock_recover(&self.opened).last_store_path() {
            return path;
        }
        match &self.mode {
            SlotMode::Pinned { db_path } => db_path.clone(),
            SlotMode::Resolving { .. } => PathBuf::new(),
        }
    }

    fn unusable_root_count(&self) -> usize {
        *crate::lock_recover(&self.unusable_mcp_roots)
    }

    fn resolve_path(&self, kind: TargetKind) -> Result<RepositoryRef, String> {
        let target_label = match kind {
            TargetKind::RepositoryStore => "a DevMap store",
            TargetKind::WorkspaceRegistry => "a DevMap workspace registry",
        };
        match &self.mode {
            SlotMode::Pinned { db_path } => {
                let root = infer_root_from_store(db_path);
                match kind {
                    TargetKind::RepositoryStore => Ok(RepositoryRef {
                        root,
                        store: Some(canonicalize_path(db_path)),
                        resolved_from: "db",
                    }),
                    TargetKind::WorkspaceRegistry => {
                        let expected = devmap_extract::paths::workspace_path(&root);
                        if crate::root_resolve::workspace_registry_for_root(&root).is_none() {
                            return Err(format!(
                                "no workspace registry at {}: register the repositories to search \
                                 together with `devmap workspace add <path>` run in {}",
                                expected.display(),
                                root.display()
                            ));
                        }
                        Ok(RepositoryRef {
                            root,
                            store: None,
                            resolved_from: "db",
                        })
                    }
                }
            }
            SlotMode::Resolving {
                explicit_db,
                client_cwd,
                explicit_root,
                mcp_roots,
                ..
            } => {
                if let Some(root) = explicit_root {
                    let resolved_root =
                        crate::root_resolve::resolve_worktree_root_for_target(root, kind);
                    match kind {
                        TargetKind::RepositoryStore => {
                            if let Some(effective) =
                                crate::root_resolve::effective_store_for_root(&resolved_root)?
                            {
                                let store = devmap_extract::safe_fs::resolve_file_alias(&effective)
                                    .map_err(|error| format!("unsafe store path: {error}"))?;
                                if store.is_file() {
                                    return Ok(RepositoryRef {
                                        root: resolved_root,
                                        store: Some(store),
                                        resolved_from: "root",
                                    });
                                }
                            }
                            let expected = devmap_extract::paths::store_path(&resolved_root);
                            return Err(format!(
                                "could not resolve a DevMap store: --root {} has no readable store at {}. \
Pass repo_path only when it names this same repository, or run `devmap build` there.",
                                root.display(),
                                expected.display()
                            ));
                        }
                        TargetKind::WorkspaceRegistry => {
                            if crate::root_resolve::workspace_registry_for_root(&resolved_root)
                                .is_some()
                            {
                                return Ok(RepositoryRef {
                                    root: resolved_root,
                                    store: None,
                                    resolved_from: "root",
                                });
                            }
                            let expected = devmap_extract::paths::workspace_path(&resolved_root);
                            return Err(format!(
                                "could not resolve a DevMap workspace registry: --root {} has no \
workspace registry at {}. Pass repo_path only when it names this same root, or run \
`devmap workspace add <path>` there.",
                                root.display(),
                                expected.display()
                            ));
                        }
                    }
                }
                let roots = crate::lock_recover(mcp_roots).clone();
                let skipped = self.unusable_root_count();
                if let Some(err) = self.roots_error_message() {
                    if roots.as_ref().is_none_or(|r| r.is_empty()) {
                        return Err(format!(
                            "could not resolve {target_label}: MCP roots/list failed ({err}). \
Pass repo_path with an absolute repository path."
                        ));
                    }
                }
                if skipped > 0 && roots.as_ref().is_some_and(|r| r.is_empty()) {
                    return Err(format!(
                        "could not resolve {target_label}: MCP roots/list returned {skipped} \
entries that were not usable unix file paths (including any over the {MAX_ROOTS}-root cap). \
Windows-style and non-file URIs are skipped rather than reinterpreted. Pass repo_path \
with an absolute repository path."
                    ));
                }
                let input = RootResolveInput {
                    mcp_roots: roots,
                    client_cwd: client_cwd.clone(),
                    explicit_db: explicit_db.clone(),
                };
                input.resolve_with_db_override_for(kind)
            }
        }
    }

    pub fn candidate_roots(&self) -> Vec<PathBuf> {
        self.candidate_roots_for(TargetKind::RepositoryStore)
    }

    pub fn workspace_candidate_roots(&self) -> Vec<PathBuf> {
        self.candidate_roots_for(TargetKind::WorkspaceRegistry)
    }

    fn candidate_roots_for(&self, kind: TargetKind) -> Vec<PathBuf> {
        match &self.mode {
            SlotMode::Pinned { .. } => Vec::new(),
            SlotMode::Resolving {
                mcp_roots,
                client_cwd,
                explicit_db,
                explicit_root,
                ..
            } => {
                let roots = crate::lock_recover(mcp_roots).clone();
                let mut candidates = RootResolveInput {
                    mcp_roots: roots,
                    client_cwd: client_cwd.clone(),
                    explicit_db: explicit_db.clone(),
                }
                .candidate_roots_for(kind);
                // A pin is itself a candidate so status stays honest about what
                // this process could answer for, even when resolution prefers it.
                if let Some(root) = explicit_root {
                    let resolved_root =
                        crate::root_resolve::resolve_worktree_root_for_target(root, kind);
                    let matches_target = match kind {
                        TargetKind::RepositoryStore => matches!(
                            crate::root_resolve::effective_store_for_root(&resolved_root),
                            Ok(Some(_))
                        ),
                        TargetKind::WorkspaceRegistry => {
                            crate::root_resolve::workspace_registry_for_root(&resolved_root)
                                .is_some()
                        }
                    };
                    if matches_target && !candidates.iter().any(|c| c == &resolved_root) {
                        candidates.push(resolved_root);
                    }
                }
                candidates
            }
        }
    }

    #[cfg(test)]
    fn stat_probes(&self) -> usize {
        self.stat_probes.load(Ordering::SeqCst)
    }

    /// Whether `path` still names the file `identity` was taken from. A path that
    /// cannot be read does not.
    fn still_the_file(&self, path: &Path, identity: StoreFileIdentity) -> bool {
        self.probe_metadata(path).is_ok_and(|metadata| {
            metadata.is_file() && StoreFileIdentity::of(&metadata, path) == identity
        })
    }

    #[cfg(test)]
    fn run_before_pooled_open(&self) {
        let hook = crate::lock_recover(&self.before_pooled_open).take();
        if let Some(hook) = hook {
            hook();
        }
    }

    fn probe_metadata(&self, path: &Path) -> std::io::Result<std::fs::Metadata> {
        #[cfg(test)]
        self.stat_probes.fetch_add(1, Ordering::SeqCst);
        std::fs::metadata(path)
    }

    fn probe_resolve_alias(&self, path: &Path) -> std::io::Result<PathBuf> {
        #[cfg(test)]
        self.stat_probes.fetch_add(1, Ordering::SeqCst);
        devmap_extract::safe_fs::resolve_file_alias(path)
    }

    fn probe_damage_stamp(&self, key: &Path) -> Option<DamageStamp> {
        #[cfg(test)]
        self.stat_probes.fetch_add(1, Ordering::SeqCst);
        DamageStamp::of(key)
    }

    fn remember_alias(&self, store_path: &Path, key: &Path) {
        let mut aliases = crate::lock_recover(&self.aliases);
        if aliases.len() >= 64 && !aliases.contains_key(store_path) {
            aliases.clear();
        }
        aliases.insert(store_path.to_path_buf(), key.to_path_buf());
    }

    fn forget_alias(&self, store_path: &Path) {
        crate::lock_recover(&self.aliases).remove(store_path);
    }

    /// Evict an opened cached store whose SQLite connection mutex was poisoned,
    /// returning `None` so the caller reopens a fresh connection. Caller-owned
    /// entries are never evicted and are returned as `Some`.
    fn evict_if_poisoned(
        &self,
        key: &Path,
        store_path: &Path,
        store: Arc<Store>,
    ) -> Option<Arc<Store>> {
        if !store.is_poisoned() {
            return Some(store);
        }
        let mut evicted = Vec::new();
        {
            let mut cache = crate::lock_recover(&self.opened);
            evicted.extend(cache.evict_opened(key));
            if key != store_path {
                evicted.extend(cache.evict_opened(store_path));
            }
        }
        let dropped = !evicted.is_empty();
        drop(evicted);
        if dropped {
            self.forget_alias(store_path);
            None
        } else {
            Some(store)
        }
    }

    /// The open store for `store_path`, reusing a cached connection only
    /// while the file at that path is still the one it was opened on.
    ///
    /// Steady-state hits use the cached alias mapping (`self.aliases`), skip
    /// `DamageStamp::of` when `self.damaged` is empty, and perform a single
    /// `metadata` stat inside [`StoreLru::get_verified`]; a mismatch, poisoned
    /// connection, or miss falls through to alias validation, absence check, and
    /// open.
    fn cache_open(&self, store_path: &Path) -> Result<Arc<Store>, String> {
        let cached_key = crate::lock_recover(&self.aliases).get(store_path).cloned();
        if let Some(ref key) = cached_key {
            if let Some(cause) = self.known_damage(key, DamageKind::File) {
                return Err(corrupt_store_message(
                    key,
                    &cause,
                    CorruptContext::KnownUnchanged,
                ));
            }
            // Closing a connection and freeing an edge index take time; they
            // happen here, after the cache lock is released, never under it.
            let (idle, lookup) = {
                let mut cache = crate::lock_recover(&self.opened);
                let idle = cache.evict_idle();
                let lookup = cache.get_verified(key, |_| self.probe_metadata(store_path));
                (idle, lookup)
            };
            drop(idle);
            if let CacheLookup::Hit(store) = lookup {
                if let Some(healthy) = self.evict_if_poisoned(key, store_path, store) {
                    return Ok(healthy);
                }
            } else {
                self.forget_alias(store_path);
            }
        }

        let key = self
            .probe_resolve_alias(store_path)
            .map_err(|error| format!("unsafe store path: {error}"))?;
        let idle = crate::lock_recover(&self.opened).evict_idle();
        drop(idle);
        if let Some(cause) = self.known_damage(&key, DamageKind::File) {
            return Err(corrupt_store_message(
                &key,
                &cause,
                CorruptContext::KnownUnchanged,
            ));
        }
        {
            let mut candidates = Vec::with_capacity(2);
            candidates.push(key.as_path());
            if key.as_path() != store_path {
                candidates.push(store_path);
            }
            for candidate in candidates {
                let lookup = {
                    let mut cache = crate::lock_recover(&self.opened);
                    cache.get_verified(candidate, |path| self.probe_metadata(path))
                };
                if let CacheLookup::Hit(store) = lookup {
                    if let Some(healthy) = self.evict_if_poisoned(candidate, store_path, store) {
                        self.remember_alias(store_path, candidate);
                        return Ok(healthy);
                    }
                }
            }
        }
        // Identity taken before the open, never after: a file replaced between
        // the two leaves a stale identity, which costs one extra reopen on the
        // next call. Taken after, it would vouch for a file the connection
        // never opened.
        let identity = match self.probe_metadata(store_path) {
            Ok(metadata) if metadata.is_file() => StoreFileIdentity::of(&metadata, store_path),
            _ => return Err(explain_absence(store_path)),
        };
        let stamp_before = self.probe_damage_stamp(&key);
        let store = match open_mcp_store_classified_with(store_path, POOLED_READER_MEMORY) {
            Ok(store) => Arc::new(store),
            Err(failure) => {
                // Damage found while opening is remembered like damage found
                // by a query: the file is not opened again until it changes.
                if failure.corrupt {
                    self.remember_damage(store_path, DamageKind::File, stamp_before, &failure.raw);
                }
                return Err(failure.message);
            }
        };
        let mut cache = crate::lock_recover(&self.opened);
        cache.insert(
            key.clone(),
            Arc::clone(&store),
            StoreOrigin::Opened(identity),
        );
        drop(cache);
        self.remember_alias(store_path, &key);
        self.sweeper
            .get_or_init(|| IdleSweeper::start(Arc::downgrade(&self.opened), STORE_IDLE_SWEEP));
        Ok(store)
    }

    /// Try to check out an idle pooled handle (or open a new one up to the
    /// per-path pool cap) without waiting. Returns `Ok(None)` when all pooled
    /// handles for `store_path` are currently checked out.
    fn try_cache_checkout(&self, store_path: &Path) -> Result<Option<StoreLease>, String> {
        let make_lease = |store: Arc<Store>, lease: Option<(PathBuf, u64)>| match lease {
            Some((k, epoch)) => StoreLease::pooled(
                store,
                Arc::downgrade(&self.opened),
                Arc::clone(&self.pool_notify),
                k,
                epoch,
            ),
            None => StoreLease::detached(store),
        };
        let open_reserved = |key: PathBuf,
                             epoch: u64,
                             identity: StoreFileIdentity,
                             shared_caches: Arc<devmap_store::SharedGenerationCaches>|
         -> Result<StoreLease, String> {
            let reservation = OpenReservation::new(
                Arc::downgrade(&self.opened),
                Arc::clone(&self.pool_notify),
                key.clone(),
                epoch,
            );
            let stamp_before = self.probe_damage_stamp(&key);
            #[cfg(test)]
            self.run_before_pooled_open();
            let mut store = match open_mcp_store_classified_with(store_path, POOLED_READER_MEMORY) {
                Ok(store) => store,
                Err(failure) => {
                    if failure.corrupt {
                        self.remember_damage(
                            store_path,
                            DamageKind::File,
                            stamp_before,
                            &failure.raw,
                        );
                    }
                    return Err(failure.message);
                }
            };
            // The path was checked before it was opened. If the file was replaced
            // in between, this handle is on another file than the pool's: it
            // keeps its own caches and gives the reserved place back.
            if !self.still_the_file(store_path, identity) {
                return Ok(StoreLease::detached(Arc::new(store)));
            }
            store.attach_shared_caches(shared_caches);
            Ok(reservation.into_lease(Arc::new(store)))
        };

        let cached_key = crate::lock_recover(&self.aliases).get(store_path).cloned();
        if let Some(ref key) = cached_key {
            if let Some(cause) = self.known_damage(key, DamageKind::File) {
                return Err(corrupt_store_message(
                    key,
                    &cause,
                    CorruptContext::KnownUnchanged,
                ));
            }
            let (idle, checkout) = {
                let mut cache = crate::lock_recover(&self.opened);
                let idle = cache.evict_idle();
                let checkout = cache.checkout_verified(key, |_| self.probe_metadata(store_path));
                (idle, checkout)
            };
            drop(idle);
            match checkout {
                PoolCheckout::Hit {
                    store,
                    lease,
                    dropped,
                } => {
                    drop(dropped);
                    return Ok(Some(make_lease(store, lease)));
                }
                PoolCheckout::NeedOpen {
                    key,
                    epoch,
                    identity,
                    shared_caches,
                    dropped,
                } => {
                    drop(dropped);
                    return open_reserved(key, epoch, identity, shared_caches).map(Some);
                }
                PoolCheckout::Full { dropped } => {
                    drop(dropped);
                    return Ok(None);
                }
                PoolCheckout::Evicted { dropped } => {
                    drop(dropped);
                    self.forget_alias(store_path);
                }
                PoolCheckout::Miss => {
                    self.forget_alias(store_path);
                }
            }
        }

        let key = self
            .probe_resolve_alias(store_path)
            .map_err(|error| format!("unsafe store path: {error}"))?;
        let idle = crate::lock_recover(&self.opened).evict_idle();
        drop(idle);
        if let Some(cause) = self.known_damage(&key, DamageKind::File) {
            return Err(corrupt_store_message(
                &key,
                &cause,
                CorruptContext::KnownUnchanged,
            ));
        }
        {
            let mut candidates = Vec::with_capacity(2);
            candidates.push(key.as_path());
            if key.as_path() != store_path {
                candidates.push(store_path);
            }
            for candidate in candidates {
                let checkout = {
                    let mut cache = crate::lock_recover(&self.opened);
                    cache.checkout_verified(candidate, |path| self.probe_metadata(path))
                };
                match checkout {
                    PoolCheckout::Hit {
                        store,
                        lease,
                        dropped,
                    } => {
                        drop(dropped);
                        self.remember_alias(store_path, candidate);
                        return Ok(Some(make_lease(store, lease)));
                    }
                    PoolCheckout::NeedOpen {
                        key: pool_key,
                        epoch,
                        identity,
                        shared_caches,
                        dropped,
                    } => {
                        drop(dropped);
                        self.remember_alias(store_path, candidate);
                        return open_reserved(pool_key, epoch, identity, shared_caches).map(Some);
                    }
                    PoolCheckout::Full { dropped } => {
                        drop(dropped);
                        self.remember_alias(store_path, candidate);
                        return Ok(None);
                    }
                    PoolCheckout::Evicted { dropped } => {
                        drop(dropped);
                    }
                    PoolCheckout::Miss => {}
                }
            }
        }

        let identity = match self.probe_metadata(store_path) {
            Ok(metadata) if metadata.is_file() => StoreFileIdentity::of(&metadata, store_path),
            _ => return Err(explain_absence(store_path)),
        };
        let stamp_before = self.probe_damage_stamp(&key);
        #[cfg(test)]
        self.run_before_pooled_open();
        let mut store = match open_mcp_store_classified_with(store_path, POOLED_READER_MEMORY) {
            Ok(store) => store,
            Err(failure) => {
                if failure.corrupt {
                    self.remember_damage(store_path, DamageKind::File, stamp_before, &failure.raw);
                }
                return Err(failure.message);
            }
        };
        // As in `open_reserved`: a file replaced since the check is not the file
        // the pool's entry is about, so this handle joins no entry.
        let (lease_meta, shared_caches, evicted) = if self.still_the_file(store_path, identity) {
            let mut cache = crate::lock_recover(&self.opened);
            cache.attach_checked_out(key.clone(), identity)
        } else {
            (None, None, Vec::new())
        };
        drop(evicted);
        if let Some(shared) = shared_caches {
            store.attach_shared_caches(shared);
        }
        let store = Arc::new(store);
        self.remember_alias(store_path, &key);
        self.sweeper
            .get_or_init(|| IdleSweeper::start(Arc::downgrade(&self.opened), STORE_IDLE_SWEEP));
        Ok(Some(make_lease(store, lease_meta)))
    }

    /// Check out a pooled [`StoreLease`] for `store_path`, waiting up to
    /// `budget` (or until `cancel` trips) if all pooled handles are currently
    /// in flight.
    async fn cache_checkout(
        &self,
        store_path: &Path,
        budget: Duration,
        cancel: &devmap_query::Cancel,
    ) -> Result<StoreLease, String> {
        let deadline = Instant::now() + budget;
        loop {
            let notified = self.pool_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if let Some(lease) = self.try_cache_checkout(store_path)? {
                return Ok(lease);
            }
            if cancel.is_cancelled() {
                return Err("request cancelled while waiting for a pooled store handle".to_string());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(format!(
                    "timed out waiting for a pooled store handle for {}",
                    store_path.display()
                ));
            }
            let wait = remaining.min(Duration::from_millis(50));
            let _ = tokio::time::timeout(wait, notified).await;
        }
    }

    async fn checkout_reopen(
        &self,
        store_path: &Path,
        budget: Duration,
        cancel: &devmap_query::Cancel,
    ) -> Result<StoreLease, String> {
        self.cache_checkout(store_path, budget, cancel).await
    }

    fn check_pin_matches(&self, requested_root: &Path, kind: TargetKind) -> Result<(), String> {
        let Some((pin, source)) = self.pinned_root() else {
            return Ok(());
        };
        let resolved_requested =
            crate::root_resolve::resolve_worktree_root_for_target(requested_root, kind);
        let resolved_pin = crate::root_resolve::resolve_worktree_root_for_target(&pin, kind);
        if resolved_requested != resolved_pin
            && !devmap_extract::same_registered_repo(&resolved_requested, &resolved_pin)
        {
            let pin_label = match source {
                PinSource::Root => "--root pin",
                PinSource::Db => "--db pin",
            };
            return Err(format!(
                "repo_path {} does not match this server's {pin_label} {}. \
A pinned MCP registration only answers for that repository (and its registered git worktrees) — \
started with --workspace-tools, it also reads the repositories that repository's own untracked \
registry lists, through the five workspace tools only; \
pass the pin path, a registered worktree of that repository, or use an unpinned shared server \
and select with repo_path.",
                requested_root.display(),
                pin.display()
            ));
        }
        Ok(())
    }

    async fn checkout_for_call(
        &self,
        repo_path: Option<&str>,
        kind: TargetKind,
        budget: Duration,
        cancel: &devmap_query::Cancel,
    ) -> Result<CheckedOutTarget, String> {
        let attr = if let Some(raw) = repo_path {
            let requested_root = crate::root_resolve::validate_repo_path(raw)?;
            self.check_pin_matches(&requested_root, kind)?;
            target_for_repo_path(raw, kind).map_err(|err| err.to_string())?
        } else {
            self.resolve_path(kind)?
        };
        match kind {
            TargetKind::RepositoryStore => {
                let store_path = attr.store.as_deref().ok_or_else(|| {
                    format!(
                        "internal error: resolved repository {} without a SQLite store path",
                        attr.root.display()
                    )
                })?;
                let lease = self.cache_checkout(store_path, budget, cancel).await?;
                Ok(CheckedOutTarget::Store(lease, attr))
            }
            TargetKind::WorkspaceRegistry => Ok(CheckedOutTarget::WorkspaceOnly(attr)),
        }
    }

    #[cfg(test)]
    fn with_pool_cap(self, cap: usize) -> Self {
        let mut cache = crate::lock_recover(&self.opened);
        let prev = std::mem::replace(&mut *cache, StoreLru::new().with_pool_cap(cap));
        drop(cache);
        drop(prev);
        self
    }

    /// The store at exactly `store_path`, opened again if need be, with no
    /// resolution of which repository to read.
    ///
    /// A retry after damage goes through here with the path the failed attempt
    /// used, so it can only ever answer from the store the first attempt named;
    /// re-running [`Self::open_for_call`] could resolve to another repository
    /// if the client's MCP roots changed in between.
    pub fn reopen(&self, store_path: &Path) -> Result<Arc<Store>, String> {
        self.cache_open(store_path)
    }

    /// Forget the connection this slot opened for `store_path`, so the next
    /// [`Self::reopen`] opens the file afresh. Returns whether there was one.
    ///
    /// Called when a query on that connection reported `SQLITE_CORRUPT`: a
    /// handle that has seen damaged pages is not served a second time, whether
    /// the damage is in the file or only in what the handle cached of it. A
    /// store the caller handed in is never evicted (see
    /// [`StoreLru::evict_opened`]); the answer says so.
    fn evict_cached(&self, store_path: &Path) -> Eviction {
        let key = devmap_extract::safe_fs::resolve_file_alias(store_path).ok();
        let mut evicted = Vec::new();
        let caller_owned;
        {
            let mut cache = crate::lock_recover(&self.opened);
            if let Some(key) = &key {
                evicted.extend(cache.evict_opened(key));
            }
            evicted.extend(cache.evict_opened(store_path));
            caller_owned = key
                .as_deref()
                .is_some_and(|key| cache.holds_caller_owned(key))
                || cache.holds_caller_owned(store_path);
        }
        // Closed here, after the cache lock is released.
        let dropped = !evicted.is_empty();
        drop(evicted);
        self.pool_notify.notify_waiters();
        if dropped {
            self.forget_alias(store_path);
            Eviction::Dropped
        } else if caller_owned {
            Eviction::CallerOwned
        } else {
            Eviction::NotCached
        }
    }

    /// The key a verdict about `store_path` is filed under.
    fn damage_key(store_path: &Path) -> PathBuf {
        devmap_extract::safe_fs::resolve_file_alias(store_path)
            .unwrap_or_else(|_| store_path.to_path_buf())
    }

    /// The state of the file at `store_path` now, to be taken BEFORE the
    /// attempt whose failure may be remembered.
    fn damage_stamp(store_path: &Path) -> Option<DamageStamp> {
        DamageStamp::of(&Self::damage_key(store_path))
    }

    /// Record that the file at `store_path` was found damaged, with `cause`.
    ///
    /// `stamp_before` is the file's state before the attempt that failed. The
    /// verdict is kept only if the file is in that same state now: a rebuild
    /// that finished in between has replaced the file the attempt read, and
    /// remembering the old verdict would refuse the new, healthy file.
    ///
    /// A stacked lane's base is never remembered: it is an immutable snapshot
    /// whose stamp never changes, so a verdict about it could only be undone by
    /// restarting the server, and damage in a lane is attributed to the lane's
    /// own files by the lane path instead.
    pub fn remember_damage(
        &self,
        store_path: &Path,
        kind: DamageKind,
        stamp_before: Option<DamageStamp>,
        cause: &str,
    ) {
        if store_path.file_name().and_then(|name| name.to_str()) == Some("base.sqlite") {
            return;
        }
        let key = Self::damage_key(store_path);
        let now = DamageStamp::of(&key);
        if stamp_before.is_some() && stamp_before == now {
            if let Some(stamp) = now {
                crate::lock_recover(&self.damaged).remember(key, kind, stamp, cause.to_string());
            }
        }
    }

    /// The cause recorded for `key` when it was found damaged in this way on an
    /// earlier call, is the same file in the same state, and the verdict is
    /// young enough to stand.
    fn known_damage(&self, key: &Path, kind: DamageKind) -> Option<String> {
        if crate::lock_recover(&self.damaged).is_empty() {
            return None;
        }
        // Stat the file before taking the lock: the lock guards a small table,
        // and two `stat`s must not be held under it on every call.
        let current = self.probe_damage_stamp(key);
        crate::lock_recover(&self.damaged).recall(key, kind, current)
    }

    /// Open `store_path` without caching it, for a caller that will keep it
    /// only if it works.
    fn open_candidate(&self, store_path: &Path) -> Result<Candidate, OpenFailure> {
        let identity = std::fs::metadata(store_path)
            .ok()
            .filter(std::fs::Metadata::is_file)
            .map(|metadata| StoreFileIdentity::of(&metadata, store_path))
            .ok_or_else(|| OpenFailure {
                message: explain_absence(store_path),
                corrupt: false,
                raw: explain_absence(store_path),
            })?;
        let store = Arc::new(open_mcp_store_classified_with(
            store_path,
            POOLED_READER_MEMORY,
        )?);
        Ok(Candidate {
            key: Self::damage_key(store_path),
            store,
            identity,
        })
    }

    /// Whether the entry for `store_path` was handed in by the caller.
    fn holds_caller_owned(&self, store_path: &Path) -> bool {
        let cache = crate::lock_recover(&self.opened);
        cache.holds_caller_owned(&Self::damage_key(store_path))
            || cache.holds_caller_owned(store_path)
    }

    /// Replace the cached connection for the candidate's path with it.
    fn adopt(&self, candidate: Candidate) {
        let replaced = {
            let mut cache = crate::lock_recover(&self.opened);
            let replaced = cache.evict_opened(&candidate.key);
            cache.insert(
                candidate.key,
                candidate.store,
                StoreOrigin::Opened(candidate.identity),
            );
            replaced
        };
        drop(replaced);
        self.pool_notify.notify_waiters();
    }

    /// Open the store this call should read, honouring optional `repo_path`.
    pub fn open_for_call(
        &self,
        repo_path: Option<&str>,
    ) -> Result<(Arc<Store>, RepositoryRef), String> {
        let attr = if let Some(raw) = repo_path {
            let requested_root = crate::root_resolve::validate_repo_path(raw)?;
            self.check_pin_matches(&requested_root, TargetKind::RepositoryStore)?;
            store_for_repo_path(raw).map_err(|err| err.to_string())?
        } else {
            self.resolve_path(TargetKind::RepositoryStore)?
        };
        let store_path = attr.store.as_deref().ok_or_else(|| {
            format!(
                "internal error: resolved repository {} without a SQLite store path",
                attr.root.display()
            )
        })?;
        let store = self.cache_open(store_path)?;
        Ok((store, attr))
    }

    /// The store, or the reason there isn't one.
    ///
    /// The error is the message an agent sees, so it names the path and the
    /// command that fixes it. "No index" and "the symbol does not exist" are
    /// different facts and must not arrive looking alike.
    pub fn get(&self) -> Result<Arc<Store>, String> {
        self.open_for_call(None).map(|(store, _)| store)
    }

    /// The repository an MCP call without `repo_path` would answer from, or the
    /// reason there is none. The read-only HTTP pages use this and nothing
    /// else, so they can never reach a repository the slot would not.
    pub fn repository(&self) -> Result<RepositoryRef, String> {
        self.open_for_call(None).map(|(_, attribution)| attribution)
    }

    /// Why this server must not answer, when the executable it was started
    /// from has been replaced on disk since.
    ///
    /// A stdio MCP server lives as long as its host session, and a reinstall
    /// does not reach it: on 2026-10-05, 7 of 10 live `devmap mcp` processes on
    /// one machine were serving an old inode of `~/.local/bin/devmap`, some for
    /// three days, every answer computed by the kernel that predated the fix
    /// the reinstall shipped. The `serve` daemon has retired itself on this
    /// condition for a long time; this is the same predicate, asked per call.
    ///
    /// Refuses rather than exits. A host that does not respawn a stdio server
    /// would show its tools vanishing with no reason given; a refusal names the
    /// binary and the fix to the agent and the person reading its transcript.
    /// The process stays up until the host restarts it, which is also what
    /// `devmap doctor`'s stale-server warning asks for.
    pub fn binary_replaced(&self) -> Option<String> {
        if !crate::binary_identity::should_retire_for_new_binary(
            &self.started_as,
            &crate::binary_identity::executable_identity(),
        ) {
            return None;
        }
        let executable = self.started_as.display_executable();
        Some(format!(
            "binary_replaced: {executable} changed on disk after this DevMap MCP server \
(pid {}) started, so its answers would come from the kernel that was replaced. \
Restart the MCP host, or reconnect its devmap server, to load the installed binary. \
`devmap doctor` lists servers still running a replaced binary.",
            std::process::id()
        ))
    }
}

/// Why there is no store at this path — as distinct facts, not one guess.
///
/// Each arm is a different problem with a different fix, and the caller is
/// an agent that will act on whichever one it is told. `symlink_metadata`
/// rather than `metadata` so a dangling symlink reports as itself instead of
/// as a missing file.
fn explain_absence(db_path: &Path) -> String {
    let path = db_path.display();
    match std::fs::symlink_metadata(db_path) {
        Ok(meta) if meta.is_dir() => format!(
            "the devmap index path {path} is a directory, not a database file. Nothing can \
be read from it and `devmap build` will not fix it — the path is wrong, or something else \
created a directory there."
        ),
        Ok(meta) if meta.file_type().is_symlink() => format!(
            "the devmap index path {path} is a symlink that does not resolve to a readable \
file."
        ),
        Ok(_) => format!(
            "the devmap index at {path} exists but could not be read as a file — most \
likely a permissions problem on it or on a parent directory."
        ),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => format!(
            "no devmap index at {path} — run `devmap build` (or `dev map`) in this \
repository first. This is 'the index has not been built', not 'the repository is empty'."
        ),
        Err(err) => format!(
            "the devmap index at {path} could not be examined: {err}. This is not a \
statement about whether an index exists — the check itself failed."
        ),
    }
}

/// Re-exported from [`mcp_negotiation`], which owns the canonical dual-era
/// version lists and `_meta` keys shared across DevCouncil and Waylode.
pub use mcp_negotiation::{
    HANDSHAKE_PROTOCOL_VERSIONS, LATEST_HANDSHAKE_VERSION, META_CLIENT_CAPABILITIES,
    META_PROTOCOL_VERSION, MODERN_PROTOCOL_VERSIONS,
};

/// Largest single JSON-RPC frame accepted, in bytes.
///
/// Matches the socket protocol's `MAX_REQUEST_BYTES`. The `preview` tool
/// carries file content, so this cannot be small; it exists so that a peer
/// which never sends a newline cannot grow this process's heap without bound.
///
/// Public so a test measuring an amplification can state its fixture in terms of
/// the bound the server actually enforces. "Well under a megabyte" is a claim
/// about a number someone typed; `< MAX_FRAME_BYTES` is a claim about this one.
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;

/// Upper bound on one tool call's occupancy of the connection.
///
/// The same 30s the socket path allows a query. A tool call runs on a blocking
/// thread and shares the store mutex with any writer, so an unbounded call can
/// pin the connection for as long as a write holds the lock. Bounded, the agent
/// gets a structured error it can report and retry instead of a hang it can
/// only kill.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// A response's write and flush must reach the peer within this bound once it
/// holds the writer. A stopped reader must not retain every admission permit
/// indefinitely: the write that meets it fails here and marks the stream
/// failed, and every response queued behind it then fails at once.
///
/// It does not cover the wait for the writer. It used to, and on a loaded
/// machine a reply queued behind the other in-flight replies to a peer that
/// was reading perfectly well ran out of its 5s before it was written, which
/// ended the whole session (serve_stress's ten-thousand-request flood on
/// macOS). Queueing behind a peer that is making progress is backpressure,
/// already bounded by the admission ceiling; only a peer that has stopped
/// reading is a failure.
const RESPONSE_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Requests one connection may have outstanding at once.
///
/// Requests are served concurrently — they have to be, or a cancellation cannot
/// be read while the call it cancels is still running — and concurrency without
/// a ceiling is a peer choosing this process's memory and thread-pool
/// occupancy. A pipelining client that never waits for an answer got one spawned
/// task, one in-flight map entry and (for `tools/call`) one queued blocking
/// closure holding an `Arc<Store>` per frame, for as many frames as it cared to
/// write, with nothing reaping them until they finished on their own.
///
/// **Backpressure, not shedding.** At the ceiling the read loop waits for the
/// oldest task instead of refusing the new frame. Refusing was the first
/// attempt and it was wrong: `concurrent_requests_never_interleave_or_lose_an_id`
/// pipelines 200 requests and requires 200 results, which is a realistic depth
/// for an agent host draining a plan — so a shed at 64 turned a bound into
/// visible data loss for a client doing nothing wrong. Waiting costs latency and
/// loses nothing, which is the correct trade for a bound whose whole purpose is
/// to stop memory growth.
///
/// 256 sits above that 200-deep pipeline, so the ordinary case never waits, and
/// far below "unbounded". A connection parked at the ceiling delays reading —
/// including a cancellation — until one call retires, which is bounded by
/// [`CALL_TIMEOUT`]; that is the unavoidable cost of any ceiling, and 256 makes
/// it a case a real client has to work to reach.
///
/// The ceiling is *held* by [`crate::admission::Admission`], which is the one
/// implementation for all three transports and the only thing that can say what
/// a bound actually did: `peak()` is the high-water mark and `shed()` the count
/// refused, and a ceiling nobody can measure is indistinguishable from a server
/// that is merely busy. stdio takes the waiting policy — [`Admission::admit`],
/// the same one the socket transport uses — for the reason above; only the HTTP
/// transport sheds, because a 503 with `Retry-After` is something an HTTP client
/// already knows how to act on and a paused accept loop is not.
pub const MAX_IN_FLIGHT_REQUESTS: usize = 256;

/// Largest tool result this server will send, in bytes of serialized JSON.
///
/// The read side has always been bounded — [`MAX_FRAME_BYTES`] on stdio,
/// `MAX_BODY_BYTES` over HTTP, both 1 MB — and the write side was not. That
/// asymmetry is not academic: a client built the way this server is built
/// refuses to read a frame this server was willing to write, and the agent sees
/// a transport failure rather than "your budget was too large".
///
/// The number is derived, not chosen. The declared maximum token budget is
/// 100,000 and the engine charges 4 bytes per token, so the largest answer any
/// single-target tool can produce is about 400 KB; the specification asks for
/// the payload to ride twice (once as `structuredContent`, once serialized into
/// a text block for clients that read only `content`), and JSON escaping can
/// grow the text copy again, so the largest *result* those tools can produce is
/// comfortably under 2 MB. Eight leaves room for that to be wrong.
///
/// What it does not leave room for is `devmap_neighbors` at a high budget:
/// 16 targets x 2 directions x 100,000 tokens is 12.8 MB of payload and roughly
/// 26 MB of result. That call is exactly the one a caller must be *told* about
/// rather than handed, which is why the refusal below names the multiplication
/// and the parameter instead of truncating. Truncating is the one thing this
/// must not do: a cut answer is indistinguishable from a complete one.
///
/// Public for the same reason [`oversized_result_refusal`] is: this is the one
/// ceiling on anything this server writes, a batch answer included, and a test
/// asserting the ceiling has to read the same number the server enforces or the
/// guard and the assertion drift apart.
pub const MAX_RESULT_BYTES: usize = 8 * 1024 * 1024;

/// JSON-RPC 2.0's reserved codes, and the ones MCP defines on top of them.
///
/// One module rather than a constant per transport, because the specification
/// partitions the implementation-defined range and the partition is a rule about
/// the *server*, not about a transport: "`-32020` to `-32099` — reserved for the
/// MCP specification. Implementations **MUST NOT** emit any code from this
/// sub-range that is not defined by this specification and **MUST** use defined
/// codes only with their specified meanings." A second copy of `-32022` living
/// in the HTTP module is one edit away from being a second copy with a different
/// number, and the number is the entire interface.
pub mod codes {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;

    /// `HeaderMismatch`: the HTTP headers and the body describe different
    /// requests, or a required mirrored header is missing or malformed.
    pub const HEADER_MISMATCH: i64 = -32020;

    /// `UnsupportedProtocolVersion`: the revision the request declared is not
    /// one this server serves through the mechanism the request used.
    ///
    /// Carries `data: {supported, requested}` — required, not decorative. The
    /// client's documented recovery is to "select a mutually supported version
    /// from the `supported` list and retry", so a refusal without it is a dead
    /// end that reads to the client as "the server is down".
    pub const UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;

    /// Codes this server must never emit, with the reason.
    ///
    /// `-32000`..=`-32019` is the sub-range the specification retired: "New
    /// codes **MUST NOT** be allocated in this sub-range, and new
    /// implementations **SHOULD NOT** use codes from this sub-range at all."
    /// `-32020`..=`-32099` is reserved for codes the specification defines, and
    /// the three it has defined are the two above plus `-32021`
    /// (`MissingRequiredClientCapability`), which this server has no use for: it
    /// requires no client capability, so emitting it would name a requirement
    /// that does not exist.
    pub fn is_reserved_and_undefined(code: i64) -> bool {
        (-32099..=-32000).contains(&code)
            && !matches!(code, HEADER_MISMATCH | UNSUPPORTED_PROTOCOL_VERSION)
    }
}

/// A failure with the JSON-RPC code it should be reported under.
#[derive(Debug)]
pub struct RpcError {
    code: i64,
    message: String,
    /// The machine-readable half of the refusal, when the specification defines
    /// one for this code.
    ///
    /// Separate from `message` because they reach different readers and only one
    /// of them is actionable: a human reads the message, and the client runtime
    /// reads `data` to decide what to retry with. `UnsupportedProtocolVersionError`
    /// is the case that forced this field to exist — its `data.supported` *is*
    /// the recovery path, and before this the stdio transport had no way to
    /// carry it at all, so the same refusal was actionable over HTTP and a dead
    /// end over stdio.
    data: Option<Value>,
    /// Whether the model that chose these arguments could fix this itself.
    ///
    /// The specification splits tool failures in two and the split is not
    /// stylistic. A *protocol* error — unknown tool, a `tools/call` that does not
    /// satisfy the `CallToolRequest` schema — is returned as a JSON-RPC error and
    /// reaches the client runtime, which owns the tool list and can re-read it. A
    /// *tool execution* error is returned inside the result with `isError: true`
    /// and reaches the model, "to enable self-correction".
    ///
    /// Sending one as the other has a direction that matters. A model told
    /// "unknown tool 'devmap_serch'" inside a tool *result* sees a tool that ran
    /// and failed, so it retries the same non-existent name; the runtime, which
    /// is the only layer that could correct the name, never hears about it.
    tool_input: bool,
}

impl From<mcp_negotiation::NegotiationError> for RpcError {
    fn from(err: mcp_negotiation::NegotiationError) -> Self {
        match err.data {
            Some(data) => Self::with_data(err.code, err.message, data),
            None => Self::new(err.code, err.message),
        }
    }
}

impl RpcError {
    /// The JSON-RPC code, which the HTTP transport maps to a status.
    pub fn code(&self) -> i64 {
        self.code
    }

    /// The human-readable reason, which reaches the agent.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// True when this is a value the model supplied and can supply differently.
    pub fn is_tool_input_fault(&self) -> bool {
        self.tool_input
    }

    /// The structured recovery information, for the codes that define one.
    pub fn data(&self) -> Option<&Value> {
        self.data.as_ref()
    }

    /// A fault in the request itself: reported as a JSON-RPC error.
    fn new(code: i64, message: impl Into<String>) -> Self {
        debug_assert!(
            !codes::is_reserved_and_undefined(code),
            "code {code} is in the range the MCP specification reserves for itself and is not \
one of the codes it defines"
        );
        Self {
            code,
            message: message.into(),
            data: None,
            tool_input: false,
        }
    }

    /// A refusal that also carries what the client should do about it.
    fn with_data(code: i64, message: impl Into<String>, data: Value) -> Self {
        Self {
            data: Some(data),
            ..Self::new(code, message)
        }
    }

    /// A fault in the argument values: reported as `isError: true`.
    fn tool_input(code: i64, message: impl Into<String>) -> Self {
        Self {
            tool_input: true,
            ..Self::new(code, message)
        }
    }
}

/// The MCP tool name for a command tag (`search`, `deps`, `ask_evidence`, …),
/// so a caller that is not the server labels its rows in the server's own
/// vocabulary instead of inventing one.
pub fn tool_for_command(tag: &str) -> Option<&'static str> {
    TOOLS
        .iter()
        .find_map(|tool| (tool.cmd == tag).then_some(tool.name))
}

/// One declared MCP tool: its wire name, IPC command tag, and wire-budget
/// narrowing parameters.
///
/// Co-located in one struct without `Default` so adding a new MCP tool fails
/// compilation unless its narrowing parameters are declared alongside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ToolDef {
    name: &'static str,
    cmd: &'static str,
    /// Connect-time prompt grouping used by [`instructions_all`].
    category: ToolCategory,
    /// Compact connect-time prompt hint; empty when the name says enough.
    blurb: &'static str,
    narrowing_params: &'static [&'static str],
    budget_note: Option<&'static str>,
}

impl ToolDef {
    const fn budget_spec(&self) -> devmap_wire_budget::ToolBudgetSpec {
        devmap_wire_budget::ToolBudgetSpec {
            name: self.name,
            narrowing_params: self.narrowing_params,
            note: self.budget_note,
        }
    }
}

/// Look up the [`devmap_wire_budget::ToolBudgetSpec`] for a declared MCP tool
/// name or its `waylode_codeintel_*` alias.
pub fn tool_budget_spec(name: &str) -> Option<devmap_wire_budget::ToolBudgetSpec> {
    if let Some(tool) = TOOLS.iter().find(|tool| tool.name == name) {
        return Some(tool.budget_spec());
    }
    if name == EXP_CONTEXT_PACK_TOOL.0 {
        return Some(EXP_CONTEXT_PACK_BUDGET_SPEC);
    }
    if let Some(rest) = name.strip_prefix("waylode_codeintel_") {
        let canonical = format!("devmap_{rest}");
        if let Some(tool) = TOOLS.iter().find(|tool| tool.name == canonical) {
            return Some(tool.budget_spec());
        }
        if canonical == EXP_CONTEXT_PACK_TOOL.0 {
            return Some(EXP_CONTEXT_PACK_BUDGET_SPEC);
        }
    }
    None
}

/// The `devmap` CLI command corresponding to a declared MCP tool name.
///
/// Read from the shared tool manifest (`protocols/devmap/tools.v1.json`), the
/// one owner of each tool's CLI fallback; a test holds the manifest and
/// [`TOOLS`] to the same list, so every declared tool has an entry.
fn cli_command_for_tool(name: &str) -> Option<String> {
    manifest_tool(name).map(|entry| entry.cli.clone())
}

/// Logical grouping of a [`ToolDef`] in the connect-time prompt assembled by
/// [`instructions_all`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToolCategory {
    /// Index readiness check referenced in the closing fallback instruction.
    Status,
    Navigation,
    Impact,
    DiffAudit,
    Routes,
    Workspace,
}

impl ToolCategory {
    const PROMPT_ORDER: &'static [(Self, &'static str)] = &[
        (Self::Navigation, "Navigation"),
        (Self::Impact, "Impact"),
        (Self::DiffAudit, "Diff/audit"),
        (Self::Routes, "Routes"),
        (Self::Workspace, "Workspace"),
    ];
}

/// The declared tool surface, in published order.
///
/// A single array so the wire catalog, IPC dispatch, and connect-time prompt
/// cannot fall out of step: `tool_specs` builds its entries from it,
/// `to_ipc_command` resolves through it, `tool_budget_spec` derives wire-budget
/// guidance from it, and `instructions_for` assembles `INSTRUCTIONS_ALL` /
/// `INSTRUCTIONS_CORE` directly from it. Ordered, not a
/// hash map — `tools/list` output is a wire artifact and R4 forbids hash
/// iteration reaching one.
const TOOLS: &[ToolDef] = &[
    ToolDef {
        name: "devmap_status",
        cmd: "status",
        category: ToolCategory::Status,
        blurb: "",
        narrowing_params: &["summary"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_search",
        cmd: "search",
        category: ToolCategory::Navigation,
        blurb: "name",
        narrowing_params: &["budget", "paths", "languages", "kinds"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_ask",
        cmd: "ask",
        category: ToolCategory::Navigation,
        blurb: "behavior hits",
        narrowing_params: &["budget", "paths", "languages", "min_confidence"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_ask_evidence",
        cmd: "ask_evidence",
        category: ToolCategory::Navigation,
        blurb: "hits+source+tests",
        narrowing_params: &["budget", "paths", "languages", "min_confidence"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_dependencies",
        cmd: "deps",
        category: ToolCategory::Navigation,
        blurb: "outbound",
        narrowing_params: &["budget", "min_confidence", "min_rung"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_impact",
        cmd: "impact",
        category: ToolCategory::Impact,
        blurb: "callers",
        narrowing_params: &["budget", "depth", "min_rung"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_trace",
        cmd: "trace",
        category: ToolCategory::Navigation,
        blurb: "call paths",
        narrowing_params: &["budget", "depth", "min_rung"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_neighbors",
        cmd: "neighbors",
        category: ToolCategory::Impact,
        blurb: "batch callers+callees",
        narrowing_params: &["budget", "targets", "depth", "min_confidence", "min_rung"],
        budget_note: Some(
            "devmap_neighbors spends its budget once per target and once per direction, so the \
             number you passed was multiplied by up to 32; lower `budget`, or ask about fewer \
             targets.",
        ),
    },
    ToolDef {
        name: "devmap_dead_symbols",
        cmd: "dead",
        category: ToolCategory::DiffAudit,
        blurb: "unused code",
        narrowing_params: &["budget", "paths", "languages", "kinds", "min_confidence"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_skeleton",
        cmd: "skeleton",
        category: ToolCategory::Navigation,
        blurb: "outline",
        narrowing_params: &["budget"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_clones",
        cmd: "clones",
        category: ToolCategory::DiffAudit,
        blurb: "duplicate bodies",
        narrowing_params: &[
            "budget",
            "clone_kind",
            "min_nodes",
            "min_confidence",
            "path",
        ],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_bloat",
        cmd: "bloat",
        category: ToolCategory::DiffAudit,
        blurb: "",
        narrowing_params: &["budget", "min_nodes", "min_bytes", "path"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_intel",
        cmd: "intel",
        category: ToolCategory::DiffAudit,
        blurb: "",
        narrowing_params: &["budget", "section", "path"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_diagnostics",
        cmd: "diagnostics",
        category: ToolCategory::DiffAudit,
        blurb: "graph health",
        narrowing_params: &[
            "budget",
            "check",
            "kind",
            "clone_kind",
            "min_nodes",
            "path",
            "no_churn",
        ],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_preview",
        cmd: "preview",
        category: ToolCategory::Impact,
        blurb: "unsaved edit",
        narrowing_params: &["budget", "min_confidence"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_explore",
        cmd: "explore",
        category: ToolCategory::Navigation,
        blurb: "neighborhood",
        narrowing_params: &[
            "budget",
            "limit",
            "depth",
            "paths",
            "languages",
            "kinds",
            "min_confidence",
        ],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_literals",
        cmd: "literals",
        category: ToolCategory::Navigation,
        blurb: "strings",
        narrowing_params: &["budget", "exact"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_doc_drift",
        cmd: "doc_drift",
        category: ToolCategory::DiffAudit,
        blurb: "",
        narrowing_params: &["budget", "paths", "exclude"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_arch_check",
        cmd: "arch_check",
        category: ToolCategory::DiffAudit,
        blurb: "arch rules",
        narrowing_params: &["budget", "limit", "min_confidence"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_affected_tests",
        cmd: "affected",
        category: ToolCategory::Impact,
        blurb: "tests",
        narrowing_params: &["budget", "targets", "depth", "min_confidence"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_suspects",
        cmd: "suspects",
        category: ToolCategory::DiffAudit,
        blurb: "regression commits",
        narrowing_params: &["budget", "depth"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_blast",
        cmd: "blast",
        category: ToolCategory::DiffAudit,
        blurb: "diff/line impact",
        narrowing_params: &["budget", "depth"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_routes",
        cmd: "routes",
        category: ToolCategory::Routes,
        blurb: "",
        narrowing_params: &["budget", "filter"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_api_impact",
        cmd: "api_impact",
        category: ToolCategory::Routes,
        blurb: "",
        narrowing_params: &["budget", "route"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_cypher",
        cmd: "cypher",
        category: ToolCategory::DiffAudit,
        blurb: "",
        narrowing_params: &["limit"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_workspace_search",
        cmd: "workspace_search",
        category: ToolCategory::Workspace,
        blurb: "",
        narrowing_params: &["budget"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_workspace_links",
        cmd: "workspace_links",
        category: ToolCategory::Workspace,
        blurb: "",
        narrowing_params: &["limit"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_federate_impact",
        cmd: "federate_impact",
        category: ToolCategory::Workspace,
        blurb: "",
        narrowing_params: &["limit", "source_repo"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_architecture",
        cmd: "architecture",
        category: ToolCategory::Navigation,
        blurb: "layers",
        narrowing_params: &["budget", "subsystem", "layer", "depth"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_semantic_conflicts",
        cmd: "semantic_conflicts",
        category: ToolCategory::DiffAudit,
        blurb: "branch/worktree overlap",
        narrowing_params: &["limit"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_merge_queue_plan",
        cmd: "merge_queue_plan",
        category: ToolCategory::DiffAudit,
        blurb: "",
        narrowing_params: &["limit", "max_targets"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_workspace_clones",
        cmd: "workspace_clones",
        category: ToolCategory::Workspace,
        blurb: "",
        narrowing_params: &["limit", "min_nodes", "clone_kind", "cross_repo_only"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_workspace_dead",
        cmd: "workspace_dead",
        category: ToolCategory::Workspace,
        blurb: "",
        narrowing_params: &["limit", "source_repo"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_access",
        cmd: "access",
        category: ToolCategory::Impact,
        blurb: "field access",
        narrowing_params: &["budget", "depth", "limit"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_writers",
        cmd: "writers",
        category: ToolCategory::Impact,
        blurb: "field writers",
        narrowing_params: &["budget", "depth", "limit"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_diff_check",
        cmd: "diff_check",
        category: ToolCategory::DiffAudit,
        blurb: "",
        narrowing_params: &["budget", "min_confidence", "max_files", "max_file_bytes"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_breaking_check",
        cmd: "breaking_check",
        category: ToolCategory::DiffAudit,
        blurb: "",
        narrowing_params: &["budget", "min_confidence", "max_depth", "no_routes"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_shape_check",
        cmd: "shape_check",
        category: ToolCategory::Routes,
        blurb: "",
        narrowing_params: &["budget", "filter", "max_files", "max_file_bytes"],
        budget_note: None,
    },
    ToolDef {
        name: "devmap_repo_map",
        cmd: "repo_map",
        category: ToolCategory::Navigation,
        blurb: "",
        narrowing_params: &["budget", "focus_paths", "languages", "min_confidence"],
        budget_note: None,
    },
];

/// The declared tool names, in published order.
///
/// Exposed so a caller — a test, or anything else counting coverage — measures
/// against the list this server actually publishes rather than against a number
/// someone typed. "Nine tools were checked" is only a coverage claim if nine is
/// read from the same array `tools/list` is built from.
pub const TOOL_NAMES: &[&str] = &{
    let mut names = [""; TOOLS.len()];
    let mut index = 0;
    while index < TOOLS.len() {
        names[index] = TOOLS[index].name;
        index += 1;
    }
    names
};

/// The tools a server lists in `tools/list` and answers in `tools/call`.
///
/// A host that defers tool schemas still puts every tool's name, and the
/// server's instructions, in each session's prompt. Measured 2026-11-29 on
/// Claude Code 2.1.332 (benchmarks/agenttokens, PREREG.md "MCP and skills
/// trim"): the 21 tools of that build cost 339 prompt tokens more than these
/// 7, in every session, whether or not a tool was called. The workspace tools
/// have joined the full set since. Both the Dev Map plugin and standalone
/// `devmap mcp` default to [`ToolSet::Core`]; pass `--tools all` (or
/// `DEVMAP_MCP_TOOLS=all`) to serve [`ToolSet::All`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToolSet {
    /// Every tool in [`TOOL_NAMES`].
    All,
    /// [`core_tool_names`]: the core tools declared in
    /// `protocols/devmap/tools.v1.json`.
    #[default]
    Core,
}

/// The tools [`ToolSet::Core`] serves, derived directly from the `core` profile
/// in `protocols/devmap/tools.v1.json` so the manifest and server catalog
/// cannot diverge.
pub fn core_tool_names() -> &'static [&'static str] {
    static CORE: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    CORE.get_or_init(|| {
        tool_manifest()
            .tools
            .iter()
            .filter(|entry| entry.profiles.iter().any(|profile| profile == "core"))
            .map(|entry| entry.name.as_str())
            .collect()
    })
}

/// Shared DevMap tool catalog manifest (`protocols/devmap/tools.v1.json`).
#[derive(Debug, serde::Deserialize)]
struct ToolManifest {
    #[allow(dead_code)]
    schema_version: u32,
    tools: Vec<ToolManifestEntry>,
}

#[derive(Debug, serde::Deserialize)]
struct ToolManifestEntry {
    name: String,
    #[allow(dead_code)]
    ipc_cmd: String,
    cli: String,
    #[allow(dead_code)]
    profiles: Vec<String>,
    #[allow(dead_code)]
    key_params: Vec<String>,
}

fn tool_manifest() -> &'static ToolManifest {
    static MANIFEST: std::sync::OnceLock<ToolManifest> = std::sync::OnceLock::new();
    MANIFEST.get_or_init(|| {
        serde_json::from_str(include_str!("../../../protocols/devmap/tools.v1.json"))
            .expect("protocols/devmap/tools.v1.json must be valid JSON")
    })
}

const EXP_CONTEXT_PACK_TOOL: (&str, &str) = ("devmap_context_pack", "context_pack");
const EXP_CONTEXT_PACK_BUDGET_SPEC: devmap_wire_budget::ToolBudgetSpec =
    devmap_wire_budget::ToolBudgetSpec {
        name: EXP_CONTEXT_PACK_TOOL.0,
        narrowing_params: &[
            "budget",
            "paths",
            "languages",
            "max_hops",
            "max_nodes",
            "focal_count",
            "min_confidence",
        ],
        note: None,
    };

fn resolve_tool_cmd(name: &str, include_experimental: bool) -> Option<&'static str> {
    if let Some(tool) = TOOLS.iter().find(|tool| tool.name == name) {
        return Some(tool.cmd);
    }
    if include_experimental && name == EXP_CONTEXT_PACK_TOOL.0 {
        return Some(EXP_CONTEXT_PACK_TOOL.1);
    }
    None
}

fn manifest_tool(name: &str) -> Option<&'static ToolManifestEntry> {
    tool_manifest()
        .tools
        .iter()
        .find(|entry| entry.name == name)
}

impl ToolSet {
    /// Whether this set lists and answers `name`.
    pub fn serves(self, name: &str) -> bool {
        match self {
            Self::All => TOOL_NAMES.contains(&name),
            Self::Core => core_tool_names().contains(&name),
        }
    }
}

/// Default token budget corresponding to [`devmap_wire_budget::DEFAULT_MCP_RESULT_BYTES`]
/// (64 KiB / 4 bytes per token = 16,384 tokens) for audit and impact tools.
const DEFAULT_MCP_RESULT_BUDGET_TOKENS: u32 =
    (devmap_wire_budget::DEFAULT_MCP_RESULT_BYTES / devmap_query::BYTES_PER_TOKEN as usize) as u32;

fn budget_prop(default: u32) -> Value {
    json!({
        "type": "integer",
        "minimum": 1,
        "maximum": devmap_query::params::MAX_TOKEN_BUDGET,
        "default": default,
        "description": "Token budget for the answer. The response reports shown/hidden/total \
    and whether it was truncated, so a small budget yields a short answer that still says how much \
    it withheld."
    })
}

/// The budget property for the one tool that spends it more than once.
///
/// `neighbors` hands the number it is given to the traversal once per target and
/// once per direction, so with the declared maximum of
/// [`devmap_query::MAX_NEIGHBOR_TARGETS`] targets a caller receives up to 32
/// times what it asked for. That is the right *engine* behaviour — a per-target
/// budget is what makes each entry in a fan-out individually useful, and
/// trimming a shared budget across targets would silently starve the last ones —
/// but it made the shared description false for this tool alone.
///
/// A budget is the only control an agent has over how much of its context a call
/// will consume, so being wrong about it by 32x in the overrunning direction is
/// not a documentation nicety. This is the same defect the `depth` default on
/// this same tool already had: a published number that the code does not use.
fn fan_out_budget_prop(default: u32) -> Value {
    let fan_out = devmap_query::params::NEIGHBOR_FAN_OUT_MULTIPLIER;
    json!({
        "type": "integer",
        "minimum": 1,
        "maximum": devmap_query::params::MAX_TOKEN_BUDGET,
        "default": default,
        "description": format!(
            "Token budget **per target, per direction** — not for the answer as a whole. This \
    tool walks callers and callees separately for each target, and spends this budget on each walk, \
    so a call over the maximum {} targets can return up to {fan_out}x the number given ({fan_out} x \
    {default} tokens at the default). Size it by what one target's callers are worth to you, then \
    multiply by 2x the number of targets to predict the total. Every other tool here spends its \
    budget once.",
            devmap_query::MAX_NEIGHBOR_TARGETS
        )
    })
}

fn depth_prop(default: u32) -> Value {
    json!({
        "type": "integer",
        "minimum": 1,
        "maximum": devmap_query::params::MAX_TRAVERSAL_DEPTH,
        "default": default,
        "description": "Maximum traversal depth. A walk stopped by this cap sets \
    walk_incomplete in the response — an empty result from a capped walk means 'we stopped looking', \
    not 'nothing is there'."
    })
}

fn confidence_prop() -> Value {
    confidence_prop_defaulting(devmap_query::params::DEFAULT_MIN_CONFIDENCE)
}

/// The confidence property, stating a default the caller supplies.
///
/// Exists because `preview` is the one command whose serde default is not zero.
/// The default is passed in rather than restated so the declaration is read from
/// the same constant the parser applies.
fn confidence_prop_defaulting(default: f32) -> Value {
    json!({
        "type": "number",
        "minimum": 0.0,
        "maximum": 1.0,
        "default": default,
        "description": "Minimum edge confidence, in [0,1]. Non-finite values are refused rather \
    than coerced."
    })
}

/// The `tools/list` payload. Deterministic: built from literals and [`TOOLS`],
/// with no map iteration and no dependence on process or filesystem state.
/// The `min_rung` property: a named floor on the resolution ladder.
///
/// The enum is read from [`devmap_query::Rung::ALL`] rather than restated, so
/// the names a client is offered are the names `Rung::parse` accepts —
/// `check_constraints` refuses anything else before serde sees it, and
/// `validate_request` refuses it again behind that. There is no `default`:
/// absent means no floor, which is not a rung, and publishing one would make
/// `every_published_default_is_the_default_that_is_applied` compare a floored
/// answer with an unfloored one.
fn rung_prop() -> Value {
    json!({
        "type": "string",
        "enum": devmap_query::params::RUNG_LABELS,
        "description": "Admit only edges at or above this rung of the resolution ladder: \
    `deterministic` (one answer the evidence admits — same file, import binding, typed receiver), \
    `high` (adds a unique global match), `speculative` (everything, including `AmbiguousGlobal` \
    fan-out). Omit for no floor. Prefer this to a float `min_confidence`: the rung is the boundary \
    the resolver states. The answer's `rungs` histogram counts the population before the cut, so \
    `filtered_out` says how much this narrowed it. Any other name is refused, never ignored."
    })
}

/// The `access_modes` property: filter edges by symbol access mode.
///
/// Read from [`devmap_query::AccessMode::ALL`] rather than restated so the
/// schema enum and `parse_access_modes` never drift. No `default`: absent means
/// unfiltered and omits `access_accounting` for byte-compatible responses.
fn access_modes_prop() -> Value {
    let names: Vec<&str> = devmap_query::AccessMode::ALL
        .iter()
        .map(|mode| mode.label())
        .collect();
    json!({
        "type": "array",
        "items": {
            "type": "string",
            "enum": names
        },
        "minItems": 1,
        "maxItems": devmap_query::AccessMode::ALL.len(),
        "description": "Filter edges to matching symbol access modes (`read`, `write`, \
    `read_write`, `unrecorded`). Omit for unfiltered edges. When set, the response attaches \
    `access_accounting` with pre-filter counts and keeps `unrecorded` sites strictly distinct from \
    `read` (propagating `walk_incomplete` when unrecorded sites or caps prevent complete coverage)."
    })
}

/// The `paths` property of the three ranking tools.
///
/// `ranking` names what is narrowed, so `devmap_search` can say it applies
/// only with `semantic`. The bound is [`devmap_query::MAX_SCOPE_PATHS`], read
/// rather than restated, so the published `maxItems` is the one the engine
/// enforces.
fn scope_paths_prop(ranking: &str) -> Value {
    json!({
        "type": "array",
        "items": {"type": "string", "minLength": 1, "maxLength": 4096},
        "minItems": 1,
        "maxItems": devmap_query::MAX_SCOPE_PATHS,
        "description": format!(
            "Restrict {ranking} to files under these repository-relative path prefixes \
    (`frontend/`, `src/app.tsx`); an absolute path inside the repository is accepted. A prefix \
    matches at a path segment, so `frontend` does not admit `frontend2/`. Applied before ranking, so \
    term weights and the call graph are the scope's own. A prefix that matches no indexed file is \
    refused, never answered empty. The answer's `scope` reports the scoped and whole corpus sizes."
        )
    })
}

/// The `languages` property of the three ranking tools; see
/// [`scope_paths_prop`].
fn scope_languages_prop(ranking: &str) -> Value {
    json!({
        "type": "array",
        "items": {"type": "string", "minLength": 1, "maxLength": 64},
        "minItems": 1,
        "maxItems": devmap_query::MAX_SCOPE_LANGUAGES,
        "description": format!(
            "Restrict {ranking} to files in these languages, as the index labels them \
    (`go`, `python`, `typescript`, `tsx` — `.tsx` is its own label). Combined with `paths`, a file \
    must satisfy both. A language no indexed file has is refused, and the refusal lists the ones \
    there are."
        )
    })
}

/// Symbol kinds a name query may keep. Publishes canonical lowercase labels
/// from `devmap_query::params::SYMBOL_KIND_LABELS` while matching remains
/// case-insensitive at runtime.
fn scope_kinds_prop() -> Value {
    json!({
        "type": "array",
        "items": {
            "type": "string",
            "enum": devmap_query::params::SYMBOL_KIND_LABELS,
            "minLength": 1,
            "maxLength": 64
        },
        "minItems": 1,
        "maxItems": devmap_query::MAX_SCOPE_KINDS,
        "description": "Restrict the name query to these symbol kinds (`function`, `struct`, \
    `method`). Matched ignoring case and echoed in canonical spelling. One unknown entry refuses \
    the call and lists the known kinds. Combined with paths and languages, a symbol must pass all \
    three. total counts only matches that pass."
    })
}

fn singular_kind_prop(description: &str) -> Value {
    json!({
        "type": "string",
        "enum": devmap_query::params::SYMBOL_KIND_LABELS,
        "minLength": 1,
        "maxLength": 64,
        "description": description
    })
}

fn singular_filter_prop(description: &str) -> Value {
    json!({
        "type": "string",
        "minLength": 1,
        "maxLength": 4096,
        "description": description
    })
}

/// Fold `path` / `language` / `kind` into the plural lists serde knows.
fn fold_name_query_aliases(object: &mut Map<String, Value>) -> Result<(), String> {
    fold_one_alias(object, "path", "paths")?;
    fold_one_alias(object, "language", "languages")?;
    fold_one_alias(object, "kind", "kinds")?;
    Ok(())
}

fn fold_one_alias(
    object: &mut Map<String, Value>,
    singular: &str,
    plural: &str,
) -> Result<(), String> {
    let Some(value) = object.remove(singular) else {
        return Ok(());
    };
    let Value::String(text) = value else {
        return Err(format!("{singular} must be a string"));
    };
    match object.get_mut(plural) {
        None => {
            object.insert(plural.to_string(), Value::Array(vec![Value::String(text)]));
        }
        Some(Value::Array(items)) => {
            if !items
                .iter()
                .any(|item| item.as_str() == Some(text.as_str()))
            {
                items.push(Value::String(text));
            }
        }
        Some(_) => return Err(format!("{plural} must be an array of strings")),
    }
    Ok(())
}

/// The description and input schema for one command tag.
///
/// The single owner of both. `tool_specs` publishes what this returns and
/// `schema_properties` checks against what this returns, so a tool cannot
/// advertise an argument it will not accept.
fn describe(cmd: &str) -> (&'static str, Value) {
    let (description, schema) = match cmd {
        "status" => (
            "Index health for this repository: generation id, node and edge counts, how \
many files are pending, any degraded reason, and the build-time resolution_rate (per-language \
attribution coverage). Call this first when another tool returns an empty or surprising answer — \
a zero node_count means the index is not built, which is a different fact from 'the symbol does \
not exist'. When resolution_rate is null the rate was not recorded; that is not a rate of zero.",
            json!({
                "type": "object",
                "properties": {
                    "summary": {
                        "type": "boolean",
                        "default": false,
                        "description": "Omit per-file path lists inside coverage_gaps, returning only counts (total, shown: 0, truncated)."
                    },
                    "no_freshness_walk": {
                        "type": "boolean",
                        "default": false,
                        "description": "Skip the working-tree source freshness walk and return snapshot-only status with source_freshness.fresh = null."
                    }
                },
                "additionalProperties": false
            }),
        ),
        "search" => (
            "Find symbols by name. This does not find string literals; use devmap_literals \
for a value such as an event action, IPC command or config key. Pass path, language and kind \
(or paths, languages and kinds) to narrow a common name such as record or run. The answer's \
scope echoes the filters that were applied, and total counts only matches that pass them.",
            json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "maxLength": 4096,
                        "description": "Symbol name or prefix to search for."},
                    "budget": budget_prop(devmap_query::params::DEFAULT_TOKEN_BUDGET),
                    "semantic": {"type": "boolean", "default": false,
                        "description": "Rank by name similarity instead of FTS prefix matching."},
                    "path": singular_filter_prop(
                        "One repository-relative path prefix. Same as a single entry of paths."),
                    "paths": scope_paths_prop("the name query"),
                    "language": singular_filter_prop(
                        "One language, as the index labels it. Same as a single entry of languages."),
                    "languages": scope_languages_prop("the name query"),
                    "kind": singular_kind_prop(
                        "One symbol kind, ignoring case (function, struct). Same as a single entry of kinds."),
                    "kinds": scope_kinds_prop()
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        ),
        "ask" => (
            "Plain-language find over the call graph returning ranked symbol pointers without \
source bodies. Seeds with TF-IDF over symbol names plus docstrings when present, then re-ranks \
with personalized PageRank over stored call edges. Use `devmap_ask` when you only want lightweight \
ranked locations; use `devmap_ask_evidence` instead when you want verbatim source excerpts and \
related tests packed in one call, and `devmap_search` (optionally with `semantic`) for a known \
name. A query that shares no terms with any name or docstring returns nothing — not the whole \
corpus at zero. Pass `paths` / `languages` to answer from one subtree or language only. Default \
`min_confidence` is the deterministic rung; lower it to include weaker edges. When every edge \
among the seeds sits below the floor, the answer is empty with a line that says the matches were \
withheld for confidence rather than absent.",
            json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "minLength": 1, "maxLength": 4096,
                        "description": "A plain-language question or description of behaviour."},
                    "budget": budget_prop(devmap_query::params::DEFAULT_TOKEN_BUDGET),
                    "min_confidence": confidence_prop_defaulting(devmap_query::params::ASK_DEFAULT_MIN_CONFIDENCE),
                    "min_rung": rung_prop(),
                    "path": singular_filter_prop(
                        "One repository-relative path prefix. Same as a single entry of paths."),
                    "paths": scope_paths_prop("the question"),
                    "language": singular_filter_prop(
                        "One language, as the index labels it. Same as a single entry of languages."),
                    "languages": scope_languages_prop("the question")
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        ),
        "ask_evidence" => (
            "Plain-language behaviour query packed with verbatim source excerpts and related \
tests, so the first reads are already done. Prefer `devmap_ask_evidence` over `devmap_ask` when \
exploring unfamiliar behaviour and you want code + tests in one round trip; use `devmap_ask` when \
you only need lightweight ranked symbol pointers without source bodies, and `devmap_search` for a \
known name. Three quarters of `budget` go to the hits, in `devmap_ask`'s order; a hit whose lines \
an earlier hit already prints costs only its lead, so the pack holds every hit `devmap_ask` would \
at that budget and sometimes more. A quarter goes to `related_tests`: test files that reach the \
implementation hits over inbound call edges (depth 3), nearest first. The hits are grouped into \
`files` in rank order. Each unit has a `role`: `test` when its file is a test path or a test \
runner invokes it (`#[test]`, pytest `test_*`, JUnit `@Test`), else `implementation`; a file is \
`test` when its path is or all its units are. Each file lists its `units` in line order: the hit \
with its verbatim source, `qualified_name`, `calls` / `called_by` naming other hits joined by \
admitted call edges at the same `min_confidence`, and `contained_in` when its lines are already \
shown by an enclosing hit. Pass `path`/`paths` or `language`/`languages` to rank within one subtree or language; \
`related_tests` is then restricted to it too, and `scope.related_tests_outside_scope` counts what \
that left out.",
            json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "minLength": 1, "maxLength": 4096,
                        "description": "A plain-language question or description of behaviour."},
                    "budget": budget_prop(devmap_query::params::DEFAULT_TOKEN_BUDGET),
                    "min_confidence": confidence_prop_defaulting(devmap_query::params::ASK_DEFAULT_MIN_CONFIDENCE),
                    "min_rung": rung_prop(),
                    "path": singular_filter_prop(
                        "One repository-relative path prefix. Same as a single entry of paths."),
                    "paths": scope_paths_prop("the question"),
                    "language": singular_filter_prop(
                        "One language, as the index labels it. Same as a single entry of languages."),
                    "languages": scope_languages_prop("the question")
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        ),
        "context_pack" => (
            "Experimental graph-guided context packer (enabled via `DEVMAP_EXP_CONTEXT_PACK=1`). \
Combines lexical symbol/docstring matches with file-body BM25 seeding, expands a bounded k-hop \
CSR ego-graph under the confidence floor, and returns full source bodies for top focal symbols \
plus compact skeletons for graph neighbors within the token budget, along with explicit omission \
metadata.",
            json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "minLength": 1, "maxLength": 4096,
                        "description": "A plain-language question or bug description."},
                    "budget": budget_prop(devmap_query::CONTEXT_PACK_DEFAULT_BUDGET),
                    "max_hops": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": devmap_query::CONTEXT_PACK_MAX_HOPS,
                        "default": devmap_query::CONTEXT_PACK_DEFAULT_HOPS,
                        "description": "Maximum k-hop ego-graph expansion depth."
                    },
                    "max_nodes": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": devmap_query::CONTEXT_PACK_MAX_NODES,
                        "default": devmap_query::CONTEXT_PACK_DEFAULT_MAX_NODES,
                        "description": "Maximum number of graph neighbors expanded."
                    },
                    "focal_count": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": devmap_query::CONTEXT_PACK_MAX_FOCAL_COUNT,
                        "default": devmap_query::CONTEXT_PACK_DEFAULT_FOCAL_COUNT,
                        "description": "Maximum number of top focal symbols packed with full bodies."
                    },
                    "min_confidence": confidence_prop_defaulting(devmap_query::CONTEXT_PACK_DEFAULT_MIN_CONFIDENCE),
                    "min_rung": rung_prop(),
                    "path": singular_filter_prop(
                        "One repository-relative path prefix. Same as a single entry of paths."),
                    "paths": scope_paths_prop("the question"),
                    "language": singular_filter_prop(
                        "One language, as the index labels it. Same as a single entry of languages."),
                    "languages": scope_languages_prop("the question")
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        ),
        "deps" => (
            "Direct outbound edges (imports, calls, references) from one file path or symbol \
name. Use `devmap_dependencies` for immediate outbound dependencies; use `devmap_trace` instead \
for multi-hop forward call paths or paths between two symbols (`from` -> `to`), and \
`devmap_neighbors` for both callers and callees across multiple targets. An empty list is \
complete: read `note` for the inbound edges it left out.",
            json!({
                "type": "object",
                "properties": {
                    "target": {"type": "string", "maxLength": 4096,
                        "description": "File path, symbol name, or `file::symbol` to disambiguate a common name."},
                    "budget": budget_prop(devmap_query::params::DEFAULT_TOKEN_BUDGET),
                    "min_confidence": confidence_prop(),
                    "min_rung": rung_prop(),
                    "access_modes": access_modes_prop()
                },
                "required": ["target"],
                "additionalProperties": false
            }),
        ),
        "impact" => (
            "Reverse inbound blast radius for one known symbol or file, walked to a depth cap. \
Use before deleting or changing a known symbol. Use `devmap_blast` instead for a git diff \
(`since`) or file line range (`at`), `devmap_neighbors` for batch callers+callees across up to 16 \
targets, and `devmap_explore` when searching by name and you also want source definitions and \
callees. `items` mixes every hop; pass layers=true to get `blast_radius` banded by distance, \
where depth 1 is the direct callers. `unresolved_namesakes` lists call sites that name the target \
but were not bound to it (untyped receiver, module loaded by file path) — candidates to verify, \
not callers. A result carrying walk_incomplete is a partial blast radius, not a complete one. \
`layers` is refused together with `min_rung` or `access_modes`: the distance bands are walked \
without those filters, so honouring both would return two halves that describe different graphs.",
            json!({
                "type": "object",
                "properties": {
                    "target": {"type": "string", "maxLength": 4096,
                        "description": "File path, symbol name, or `file::symbol` to disambiguate a common name."},
                    "budget": budget_prop(devmap_query::params::DEFAULT_TOKEN_BUDGET),
                    "depth": depth_prop(devmap_query::params::DEFAULT_WALK_DEPTH as u32),
                    "min_confidence": confidence_prop(),
                    "min_rung": rung_prop(),
                    "access_modes": access_modes_prop(),
                    "layers": {"type": "boolean", "default": false,
                        "description": "Also band the reached symbols by hop distance \
            (`blast_radius.layers`). The budget is split between the bands and the edge list."},
                    "cursor": blast_cursor_prop(
                        "Optional pagination cursor returned in `blast_radius.next_cursor`. Requires `layers: true`."
                    )
                },
                "required": ["target"],
                "additionalProperties": false
            }),
        ),
        "trace" => (
            "Multi-hop forward call paths from a symbol, or connecting call paths between two \
symbols when `to` is supplied. Use `devmap_dependencies` instead for direct outbound edges \
(including imports and references) of a file or symbol, and `devmap_impact` for reverse (inbound) \
callers.",
            json!({
                "type": "object",
                "properties": {
                    "from": {"type": "string", "maxLength": 4096,
                        "description": "Origin symbol, file path, or `file::symbol` to disambiguate a common name."},
                    "to": {"type": "string", "maxLength": 4096,
                        "description": "Optional destination symbol, file path, or `file::symbol`; when set, returns paths between the two."},
                    "budget": budget_prop(devmap_query::params::DEFAULT_TOKEN_BUDGET),
                    "depth": depth_prop(devmap_query::params::DEFAULT_WALK_DEPTH as u32),
                    "min_confidence": confidence_prop(),
                    "min_rung": rung_prop()
                },
                "required": ["from"],
                "additionalProperties": false
            }),
        ),
        "neighbors" => (
            "Batch callers and callees for up to 16 known symbols or files in one exchange. \
Prefer this over separate `devmap_dependencies` + `devmap_impact` calls: it is one round trip and \
it detects when the index moved underneath the answer. Use `devmap_impact` instead for a layered \
reverse blast radius of one target, `devmap_blast` for a git diff or line range, and \
`devmap_explore` when searching by name and you also want source definitions.",
            json!({
                "type": "object",
                "properties": {
                    "targets": {
                        "type": "array",
                        "items": {"type": "string", "maxLength": 4096},
                        "minItems": 1,
                        "maxItems": devmap_query::MAX_NEIGHBOR_TARGETS,
                        "description": "Symbols, file paths, or `file::symbol` IDs to disambiguate common names. More than the maximum is refused, never silently trimmed."
                    },
                    // Not `budget_prop`: this is the one tool that spends the
                    // budget more than once, and the shared description says it
                    // is spent once.
                    "budget": fan_out_budget_prop(devmap_query::params::DEFAULT_TOKEN_BUDGET),
                    // 3, not 1. `IpcCommand::Neighbors::depth` carries
                    // `#[serde(default = "default_depth")]`, and that function
                    // returns 3. Declaring 1 told an agent it had asked for
                    // immediate neighbours while handing it a three-hop
                    // transitive closure — and an agent that read the schema,
                    // saw the default it wanted, and therefore omitted the
                    // field could not get the answer the schema described.
                    "depth": depth_prop(devmap_query::params::DEFAULT_WALK_DEPTH as u32),
                    "min_confidence": confidence_prop(),
                    "min_rung": rung_prop(),
                    "access_modes": access_modes_prop()
                },
                "required": ["targets"],
                "additionalProperties": false
            }),
        ),
        "dead" => (
            "Dead-symbol candidates with per-row confidence — not one flat delete list. \
0.9 means no inbound evidence after the call walk *and* a language that has earned the confident \
tier against its labelled fixture and corpus record; any other language's would-be 0.9 row is \
published at 0.4 with a reason starting `confident_tier_unproven`. `only_ambiguous_callers`, \
unresolved-namesake, `external_supertype` / `object_literal_member` (something outside the graph \
may call it by name) and `exported_unreferenced` (an export the manifest or the language proves \
module-private) rows sit at 0.4 \
(unconfirmed); each 0.4 row's `evidence` counts the unbound sites naming it and gives the first \
`first_path`/`first_line` to check. `excluded` counts, per language, the uncalled symbols never \
examined — spared by visibility (`not_examined`) or by a recorded reason (`exempt`, `by_reason`) — \
so a short list over a mostly-exported corpus is not read as no dead code. \
`NoNamesake` sites are explained gaps in the unresolved ledger, not dead findings. \
Read `walk_incomplete` before treating an empty or short list as complete; a partial \
corpus caps findings below the confident tier. `items` comes from a one-hop inbound join, which \
cannot see a subsystem whose functions only call each other; `dead_clusters` is the component \
pass that can — groups of symbols reached by nothing outside the group. An empty \
`dead_clusters` is a finding (the pass ran and found none); an absent one means it was not \
measured, and `dead_clusters_incomplete` says why when the pass refused. \
`dead_clusters_truncated` counts clusters the producer's cap left out. `unreachable_files` lists \
files wholly inside abandoned cycles (present alongside `dead_clusters`, absent when refused or \
not measured). `unwired_candidates` lists production code files with no inbound production wiring, \
with `unwired_excluded` reporting how many files each gate excluded and `unwired_incomplete` \
explaining when the unwired scan is absent or dropped on a dirty stacked worktree. Pass `path`, \
`language`, `kind` (or `paths`, `languages`, `kinds`) and `min_confidence` to filter results.",
            json!({
                "type": "object",
                "properties": {
                    "budget": budget_prop(2000),
                    "path": singular_filter_prop(
                        "One repository-relative path prefix. Same as a single entry of paths."),
                    "paths": scope_paths_prop("the dead-code query"),
                    "language": singular_filter_prop(
                        "One language, as the index labels it. Same as a single entry of languages."),
                    "languages": scope_languages_prop("the dead-code query"),
                    "kind": singular_filter_prop(
                        "One symbol kind, ignoring case. Same as a single entry of kinds."),
                    "kinds": scope_kinds_prop(),
                    "min_confidence": confidence_prop(),
                    "since": {"type": "string", "minLength": 1, "maxLength": 4096,
                        "description": "Git revision (e.g. `origin/main`, `HEAD~1`) to scope findings to touched files, or to diff against when `delta` is true."},
                    "delta": {"type": "boolean", "default": false,
                        "description": "When true (requires `since`), diff HEAD against the persisted generation for `since`, classifying findings as `new` and dropping unchanged legacy rows."}
                },
                "additionalProperties": false
            }),
        ),
        "skeleton" => (
            "Definitions in one file as signature plus span — never the body. When a \
signature was not extracted the span is still returned and the row says so. An empty file \
and a path the index does not contain are different envelopes (`presence`: `indexed`, \
`empty`, `not_in_index`).",
            json!({
                "type": "object",
                "properties": {
                    "file": {"type": "string", "maxLength": 4096,
                        "description": "Repository-relative path, or an absolute path under the indexed root."},
                    "budget": budget_prop(2000)
                },
                "required": ["file"],
                "additionalProperties": false
            }),
        ),
        "clones" => (
            "Duplicate, structurally similar, and near-duplicate code groups across symbols and sub-function AST blocks.",
            json!({
                "type": "object",
                "properties": {
                    "budget": budget_prop(2000),
                    "clone_kind": {"type": "string", "enum": ["exact", "structural", "near"],
                        "description": "Restrict to one clone kind. Omit for all."},
                    "min_nodes": {"type": "integer", "minimum": 1,
                        "description": "Ignore groups whose members are smaller than this AST node count."},
                    "path": {"type": "string", "minLength": 1, "maxLength": 4096,
                        "description": "One repository-relative file or directory (or absolute path under the \
indexed root). Same as a single entry of `paths`."},
                    "paths": scope_paths_prop("the clone query"),
                    "include_tests": {"type": "boolean", "default": false,
                        "description": "Include test files and test fixtures (excluded by default)."},
                    "cross_file_only": {"type": "boolean", "default": false,
                        "description": "Return only clone groups whose members span at least two distinct files."},
                    "min_similarity": {"type": "number", "exclusiveMinimum": 0.0, "maximum": 1.0,
                        "default": devmap_analyze::DEFAULT_NEAR_MIN_SIMILARITY,
                        "description": "Minimum AST shingle Jaccard similarity in (0.0, 1.0] for Type-3 `near` clone groups."},
                    "min_confidence": confidence_prop(),
                    "granularity": {"type": "string", "enum": ["symbols", "blocks", "all"], "default": "symbols",
                        "description": "Report whole-symbol groups (`symbols`), non-subsumed sub-function compound AST block groups (`blocks`), or both (`all`)."},
                    "since": {"type": "string", "minLength": 1, "maxLength": 4096,
                        "description": "Git revision (e.g. `origin/main`, `HEAD~1`) to scope clone groups to touched files, or to diff against when `delta` is true."},
                    "delta": {"type": "boolean", "default": false,
                        "description": "When true (requires `since`), diff HEAD clone groups against the persisted generation for `since`, returning only `new` or `expanded` groups."}
                },
                "additionalProperties": false
            }),
        ),
        "architecture" => (
            "Architectural layers, subsystem boundaries, entry points, and cross-subsystem \
dependency edges from normalized store tables (merged with live worktree delta overlays). \
Filter by subsystem prefix, layer name, hierarchy depth, and token budget.",
            json!({
                "type": "object",
                "properties": {
                    "subsystem": {"type": "string", "minLength": 1, "maxLength": 4096,
                        "description": "Restrict to one subsystem id or directory prefix (e.g. 'rust/devmap-store')."},
                    "layer": {"type": "string", "minLength": 1, "maxLength": 128,
                        "description": "Restrict to one architectural layer (e.g. 'ui', 'cli', 'api', 'service', 'core', 'data', 'infra', 'tests')."},
                    "depth": {"type": "integer", "minimum": 0, "maximum": 64,
                        "description": "Maximum directory hierarchy depth to include (0 = top-level areas)."},
                    "budget": budget_prop(2000)
                },
                "additionalProperties": false
            }),
        ),
        "bloat" => (
            "Oversized symbols and god files ranked by composite risk score combining AST size, confidence-filtered coupling, and optional git churn.",
            json!({
                "type": "object",
                "properties": {
                    "budget": budget_prop(2000),
                    "min_nodes": {"type": "integer", "minimum": 1,
                        "description": "Override the minimum AST body_nodes threshold for oversized symbols."},
                    "min_bytes": {"type": "integer", "minimum": 1,
                        "description": "Override the minimum byte-span threshold for oversized symbols."},
                    "path": {"type": "string", "minLength": 1, "maxLength": 4096,
                        "description": "Repository-relative file or directory (or absolute path under the indexed root) to narrow the report. Omit for the whole corpus."},
                    "include_tests": {"type": "boolean",
                        "description": "Include test paths in the bloat report (default: false)."}
                },
                "additionalProperties": false
            }),
        ),
        "intel" => (
            "Structural graph intelligence: deduplicated god nodes with symbol size context, confidence-filtered circular imports excluding barrel files, and churn x coupling hotspots.",
            json!({
                "type": "object",
                "properties": {
                    "budget": budget_prop(2000),
                    "section": {"type": "string", "enum": ["god_nodes", "circular_imports", "hotspots"],
                        "description": "Restrict to one intelligence section. Omit for all three."},
                    "path": {"type": "string", "minLength": 1, "maxLength": 4096,
                        "description": "Repository-relative file or directory (or absolute path under the indexed root) to narrow the report. Omit for the whole corpus."}
                },
                "additionalProperties": false
            }),
        ),
        "diagnostics" => (
            "Unified structural health facade: dead symbols (with dead clusters and exclusions), \
filtered clones, `code_graph.json` health panels (`god_nodes`, `circular_imports`, `hotspots`, \
and provenance flags), or a unified diff-scoped `snapshot`. Select one \
check via `check`. Supports full dead-symbol filters (`path`/`paths`, `language`/`languages`, \
`kind`/`kinds`, `min_confidence`), full clone filters (`clone_kind`, `min_nodes`, `path`/`paths`, \
`include_tests`, `cross_file_only`, `min_similarity`, `granularity`), `no_churn` (for `snapshot`), \
and baseline delta comparison (`since`, `delta`).",
            json!({
                "type": "object",
                "properties": {
                    "check": {"type": "string", "enum": ["dead_symbols", "clones", "graph_health", "snapshot"],
                        "description": "Which diagnostic check to run: `dead_symbols`, `clones`, `graph_health`, or unified `snapshot`."},
                    "budget": budget_prop(2000),
                    "clone_kind": {"type": "string", "enum": ["exact", "structural", "near"],
                        "description": "Clone-only filter: restrict to one clone kind. Rejected unless `check` is `clones` or `snapshot`."},
                    "kind": singular_kind_prop(
                        "Dead-symbols / snapshot filter: one symbol kind (e.g. `function`, `struct`, `method`). Same as a single entry of `kinds`. Use `clone_kind` for clone types (`exact`, `structural`, `near`)."),
                    "min_nodes": {"type": "integer", "minimum": 1,
                        "description": "Clone-only filter: ignore groups whose members are smaller than this AST node count. Rejected unless `check` is `clones` or `snapshot`."},
                    "path": {"type": "string", "minLength": 1, "maxLength": 4096,
                        "description": "Repository-relative file or directory (or absolute path under the indexed root) for `dead_symbols`, `clones`, or `snapshot`. Rejected when `check` is `graph_health`."},
                    "paths": scope_paths_prop("the diagnostics query (dead_symbols, clones, or snapshot)"),
                    "language": singular_filter_prop(
                        "Dead-symbols-only filter: one language as indexed. Same as a single entry of languages."),
                    "languages": scope_languages_prop("the dead_symbols or snapshot diagnostics check"),
                    "kinds": scope_kinds_prop(),
                    "min_confidence": confidence_prop(),
                    "include_tests": {"type": "boolean", "default": false,
                        "description": "Clone-only filter: include test files and test fixtures (excluded by default)."},
                    "cross_file_only": {"type": "boolean", "default": false,
                        "description": "Clone-only filter: return only clone groups spanning at least two distinct files."},
                    "min_similarity": {"type": "number", "exclusiveMinimum": 0.0, "maximum": 1.0,
                        "default": devmap_analyze::DEFAULT_NEAR_MIN_SIMILARITY,
                        "description": "Clone-only filter: minimum AST shingle Jaccard similarity in (0.0, 1.0] for `near` clones."},
                    "granularity": {"type": "string", "enum": ["symbols", "blocks", "all"], "default": "symbols",
                        "description": "Clone-only filter: `symbols`, `blocks`, or `all`."},
                    "since": {"type": "string", "minLength": 1, "maxLength": 4096,
                        "description": "Git revision (e.g. `origin/main`, `HEAD~1`) to scope `dead_symbols`, `clones`, or `snapshot` to touched files, or to diff against when `delta` is true."},
                    "delta": {"type": "boolean", "default": false,
                        "description": "When true (requires `since`), diff HEAD against the persisted generation for `since`."},
                    "no_churn": {"type": "boolean", "default": false,
                        "description": "Snapshot-only flag: skip git-log churn computation (hotspots_computed will be false)."}
                },
                "required": ["check"],
                "additionalProperties": false
            }),
        ),
        "preview" => (
            "Speculative edit preview: given replacement content for a file, report which \
callers the edit would break before it is written. Reads the index and the supplied content; \
writes nothing. Inspect `broken_callers.walk_incomplete`, `broken_callers.honesty`, and \
`broken_callers.unresolved_namesakes` before treating zero callers as safe.",
            json!({
                "type": "object",
                "properties": {
                    "file": {"type": "string", "maxLength": 4096,
                        "description": "Repository-relative path of the file being edited."},
                    "content": {"type": "string",
                        "description": "Proposed full replacement content for that file."},
                    "budget": budget_prop(2000),
                    // Read from the constant the parser uses, not restated.
                    // `IpcCommand::Preview::min_confidence` defaults to
                    // `PREVIEW_CALLER_MIN_CONFIDENCE`, and this is the "which
                    // callers would my edit break" tool: declaring the filter
                    // off while it silently drops every caller below the
                    // threshold turns a shortened breakage list into "this edit
                    // breaks nothing".
                    "min_confidence": confidence_prop_defaulting(
                        devmap_query::PREVIEW_CALLER_MIN_CONFIDENCE
                    )
                },
                "required": ["file", "content"],
                "additionalProperties": false
            }),
        ),
        "explore" => (
            "Definitions matching a name, each with its source, its callers, its callees and a \
layered blast radius — the whole neighbourhood in one call. Pass path, language and kind (or \
paths, languages and kinds) to narrow a common name. scope echoes the filters, and \
definitions.total counts only matches that pass them. Name search does not find string literals; \
use devmap_literals for those. Prefer `devmap_explore` over `devmap_search` followed by \
`devmap_dependencies` and `devmap_impact` when starting from a symbol name: it is one round trip, \
and the budget division across the four parts is reported in `budget`. Use `devmap_impact` \
instead for deeper inbound-only blast radius of a known target, `devmap_neighbors` for batch \
callers+callees across multiple known targets without source, and `devmap_blast` for a git diff \
or line range.",
            json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "maxLength": 4096,
                        "description": "Symbol name or fragment to explore around."},
                    "path": singular_filter_prop(
                        "One repository-relative path prefix. Same as a single entry of paths."),
                    "paths": scope_paths_prop("the name query"),
                    "language": singular_filter_prop(
                        "One language, as the index labels it. Same as a single entry of languages."),
                    "languages": scope_languages_prop("the name query"),
                    "kind": singular_kind_prop(
                        "One symbol kind, ignoring case. Same as a single entry of kinds."),
                    "kinds": scope_kinds_prop(),
                    // Bound and default both read from the parser's own
                    // constants: 20 is `protocol::default_explore_limit`, and
                    // the maximum is the value `validate_request` refuses above.
                    "limit": {"type": "integer", "minimum": 1,
                        "maximum": crate::protocol::MAX_EXPLORE_LIMIT, "default": devmap_query::params::DEFAULT_EXPLORE_LIMIT,
                        "description": "Maximum definitions to expand. Echoed in the response so a \
            short list is attributable to the cap rather than to the index."},
                    // Not `budget_prop`: this budget is divided across four
                    // parts rather than spent once, and the shared description
                    // says it is spent once.
                    "budget": {
                        "type": "integer", "minimum": 1, "maximum": devmap_query::params::MAX_TOKEN_BUDGET,
                        "default": devmap_query::Budget::EXPLORE,
                        "description": "Token budget for the whole answer, divided across \
            definitions, both edge directions and the blast radius. The division actually used is reported in \
            the response's `budget`."
                    },
                    "depth": depth_prop(devmap_query::params::DEFAULT_WALK_DEPTH as u32),
                    "min_confidence": confidence_prop(),
                    "min_rung": rung_prop(),
                    "cursor": blast_cursor_prop(
                        "Optional pagination cursor returned in `blast_radius.next_cursor` to fetch the next page of depth-band symbols."
                    )
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        ),
        "affected" => (
            "Test files reachable through the inbound blast radius of some symbols — which tests to run for a change. Ranked nearest-first, so a budget-trimmed list keeps the tests closest to the change. Targets that match nothing are named in the response rather than dropped, because a target that resolved to nothing and a target with no tests are different facts.",
            json!({
                "type": "object",
                "properties": {
                    "targets": {
                        "type": "array",
                        "items": {"type": "string", "maxLength": 4096},
                        "minItems": 1,
                        // Declared because it is enforced: `validate_request`
                        // refuses a longer list rather than trimming it.
                        "maxItems": devmap_query::MAX_NEIGHBOR_TARGETS,
                        "description": "Symbols, file paths, or `file::symbol` IDs the change touches. More than the \
            maximum is refused, never silently trimmed."
                    },
                    "budget": budget_prop(devmap_query::params::DEFAULT_TOKEN_BUDGET),
                    "depth": depth_prop(devmap_query::params::DEFAULT_WALK_DEPTH as u32),
                    "min_confidence": confidence_prop(),
                    "min_rung": rung_prop(),
                    "cursor": blast_cursor_prop(
                        "Optional pagination cursor returned in `blast_radius.next_cursor` to fetch the next page of depth-band symbols."
                    )
                },
                "required": ["targets"],
                "additionalProperties": false
            }),
        ),
        "suspects" => (
            "Which commits since a known-good revision could have caused a symptom. Runs the graph first and git second: the symptom names a symbol, the graph names everything that symbol transitively *depends on*, and the byte spans of those symbols are blamed. When the symptom is ambiguous (up to 32 matches are unioned), its cone holds 8 symbols or fewer, or no commit touched the cone, the blame recency of every line of the symptom's file is fused in: a commit found only there has evidence `unknown` and `touched` is empty. The direction is deliberate and is the opposite of `devmap_blast`: a symptom is caused by its own body or by what it calls, never by its callers. An empty `suspects` with `complete: true` is a finding; with `complete: false` it is not, and `unavailable` says what could not be examined.",
            json!({
                "type": "object",
                "properties": {
                    "symptom": {"type": "string", "maxLength": 4096,
                        "description": "A symbol name, a `file::symbol` node id, or a file path."},
                    "since": {"type": "string", "maxLength": 4096,
                        "description": "The last known-good revision. Commits after it are the \
            candidates. An empty value is refused rather than read as all of history."},
                    "depth": depth_prop(dc_regress::DEFAULT_CONE_DEPTH),
                    "budget": budget_prop(DEFAULT_MCP_RESULT_BUDGET_TOKENS)
                },
                "required": ["symptom", "since"],
                "additionalProperties": false
            }),
        ),
        "blast" => (
            "Diff or line-range blast radius: the symbols, files, modules and test files \
downstream of a git diff (`since`) or explicit file location (`at`). The mirror of \
`devmap_suspects` — this walks **inbound** call edges, because a change breaks what calls it, \
never what it calls. Use `devmap_impact` instead for one known symbol or file, `devmap_neighbors` \
for batch callers+callees, `devmap_explore` for name search + source + neighborhood, and \
`devmap_preview` for an uncommitted buffer. The post-image is always the revision the index was \
built at, since that is the only content the graph's byte offsets describe. Changed lines that \
land in no symbol — imports, top-level constants, attributes, macro invocations — are reported in \
`unattributed` and make `complete` false: a change to a module's central constant must never read \
as a change that affects nothing.",
            json!({
                "type": "object",
                "properties": {
                    "since": {"type": "string", "maxLength": 4096,
                        "description": "The revision the change is measured from; the change is \
            everything between it and the indexed head. Give this or `at`, never both."},
                    "at": {"type": "string", "maxLength": 4096,
                        "description": "An explicit location instead of a diff: `path:start-end`, \
            `path:line`, or a bare `path` for the whole file, read at the indexed head. For \"what depends on \
            the line I am looking at\". Give this or `since`, never both."},
                    "depth": depth_prop(dc_regress::DEFAULT_BLAST_DEPTH),
                    "budget": budget_prop(DEFAULT_MCP_RESULT_BUDGET_TOKENS),
                    "cursor": blast_cursor_prop(
                        "Optional pagination cursor returned in `next_cursor` to fetch the next page of impacted symbols."
                    )
                },
                // Neither is required by the schema because exactly one is:
                // JSON Schema can express that with `oneOf`, but a client that
                // does not evaluate `oneOf` would then send both and get a
                // server refusal it could not have predicted. The refusal is
                // stated in both descriptions and enforced in `dispatch`.
                "additionalProperties": false
            }),
        ),
        "routes" => (
            "HTTP routes the index holds, each with its handlers, its middleware, and the client call sites that reach it. Routes come from route nodes (Express, Go routers, Flask/FastAPI, Django, Axum); client call sites from a bounded pattern scan of the files the graph names, so read `scan.complete` before treating an empty `consumers` list as 'nothing calls this route'. `middleware` is null where no producer ran for the route's framework (Flask, FastAPI, Django, Axum) — unknown, never none — and a list in run order where one did (Express, Go), each entry's `symbol.resolution` saying whether it bound to a repository symbol. `capabilities` carries the counts behind every null. `count` is every route the graph holds; `total` is what the filter kept and `shown` what fit the budget.",
            json!({
                "type": "object",
                "properties": {
                    "filter": {"type": "string", "maxLength": 4096,
                        "description": "Only routes whose path or id contains this, or whose path \
            matches it with parameters normalised (`/users/:id` matches `/users/42`)."},
                    "budget": budget_prop(2000)
                },
                "additionalProperties": false
            }),
        ),
        "api_impact" => (
            "What changing one HTTP route reaches: the client call sites that hit it, the response keys they read that its handler does not return, its middleware, and a risk band with its reason. `found: false` means no route matched the name — a different fact from a route nothing calls, which is `found: true` with no consumers. The risk band is `unknown`, never `none`, whenever the handler source or the scan could not be read in full.",
            json!({
                "type": "object",
                "properties": {
                    "route": {"type": "string", "minLength": 1, "maxLength": 4096,
                        "description": "The route path (`/api/users/:id`) or its `VERB /path` id."},
                    "budget": budget_prop(DEFAULT_MCP_RESULT_BUDGET_TOKENS)
                },
                "required": ["route"],
                "additionalProperties": false
            }),
        ),
        "cypher" => (
            "A small openCypher subset over the call graph, for questions by edge kind that the other tools do not ask: `MATCH (a)-[r:calls|imports|routes_to|registers|…]->(b) WHERE … RETURN a, b LIMIT n`, with `contains(a.name, '…')` and `starts with(b.path, '…')` joined by `AND`. Anything outside the subset — another clause, an unknown relationship type, a WHERE term it cannot evaluate — is refused as an error, never answered with every row. The answer carries `shown` and `total`, and `limit_capped` when a LIMIT above the ceiling was cut.",
            json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "minLength": 1, "maxLength": 4096,
                        "description": "The query, e.g. `MATCH (a)-[r:registers]->(b) RETURN a, b`."},
                    "limit": {"type": "integer", "minimum": 1,
                        "maximum": devmap_query::cypher::MAX_ROW_LIMIT,
                        "default": crate::protocol::DEFAULT_CYPHER_LIMIT,
                        "description": "Rows to return when the query states no LIMIT."}
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        ),
        "access" => (
            "Static read/write access provenance for one symbol/field/global/file (`target`) or a sorted batch of up to 32 targets (`targets`): classifies inbound graph references into reads, writes, and unique writers. Always inspect `truncated`, `walk_incomplete`, and `unrecorded_sites`: an empty list when any of those is set is not proof that a symbol is read-only.",
            json!({
                "type": "object",
                "properties": {
                    "target": {"type": "string", "minLength": 1, "maxLength": 4096,
                        "description": "Single symbol, field, global, or repository-relative file path to analyze. Give `target` or `targets`, never both."},
                    "targets": {"type": "array",
                        "items": {"type": "string", "minLength": 1, "maxLength": 4096},
                        "minItems": 1,
                        "maxItems": devmap_query::access_report::MAX_ACCESS_BATCH_TARGETS,
                        "description": "Batch of 1..=32 symbols, fields, globals, or paths to analyze in one call. Give `target` or `targets`, never both."},
                    "depth": depth_prop(devmap_query::access_report::DEFAULT_ACCESS_DEPTH as u32),
                    "budget": budget_prop(devmap_query::access_report::DEFAULT_ACCESS_BUDGET),
                    "limit": {"type": "integer", "minimum": 1,
                        "maximum": devmap_query::access_report::MAX_ACCESS_LIMIT,
                        "default": devmap_query::access_report::DEFAULT_ACCESS_LIMIT,
                        "description": "Maximum number of access sites to return per list."}
                },
                "additionalProperties": false
            }),
        ),
        "diff_check" => (
            "Diff-scoped breaking-change and API route shape check since a base git revision (`<since>..HEAD` or `<since>..<head>`). Reports removed/re-declared symbols with confident broken callers and API response-shape mismatches.",
            json!({
                "type": "object",
                "properties": {
                    "since": {"type": "string", "minLength": 1, "maxLength": 4096,
                        "description": "Base git revision to compare against."},
                    "head": {"type": "string", "minLength": 1, "maxLength": 4096,
                        "description": "Optional post-image git revision (defaults to the store's indexed HEAD)."},
                    "min_confidence": {"type": "number", "minimum": 0.0, "maximum": 1.0,
                        "default": devmap_query::PREVIEW_CALLER_MIN_CONFIDENCE,
                        "description": "Minimum caller edge confidence for breaking-change caller reporting."},
                    "max_files": {"type": "integer", "minimum": 1, "maximum": 100_000, "default": 5_000,
                        "description": "Maximum files scanned for API route shape checks."},
                    "max_file_bytes": {"type": "integer", "minimum": 1, "maximum": 16_777_216, "default": 1_048_576,
                        "description": "Maximum per-file bytes scanned for API route shape checks."},
                    "budget": budget_prop(DEFAULT_MCP_RESULT_BUDGET_TOKENS)
                },
                "required": ["since"],
                "additionalProperties": false
            }),
        ),
        "breaking_check" => (
            "Generation-cached breaking-change check over a git commit range (`base..head`), unifying symbol declaration diffing, transitive caller impact with updated-in-diff separation, and API route contract checks.",
            json!({
                "type": "object",
                "properties": {
                    "base": {"type": "string", "minLength": 1, "maxLength": 4096,
                        "description": "Base git revision (branch, tag, or commit SHA)."},
                    "head": {"type": "string", "minLength": 1, "maxLength": 4096, "default": "HEAD",
                        "description": "Head git revision (defaults to HEAD)."},
                    "min_confidence": {"type": "number", "minimum": 0.0, "maximum": 1.0,
                        "default": dc_breaking_check::DEFAULT_MIN_CONFIDENCE,
                        "description": "Minimum edge confidence floor for caller impact."},
                    "max_depth": {"type": "integer", "minimum": 1,
                        "maximum": dc_breaking_check::MAX_TRANSITIVE_DEPTH,
                        "default": dc_breaking_check::DEFAULT_TRANSITIVE_DEPTH,
                        "description": "Maximum transitive caller walk depth."},
                    "no_cache": {"type": "boolean", "default": false,
                        "description": "Disable reading the generation-keyed SQLite cache."},
                    "no_routes": {"type": "boolean", "default": false,
                        "description": "Skip API route impact and response-shape checks."},
                    "budget": budget_prop(DEFAULT_MCP_RESULT_BUDGET_TOKENS)
                },
                "required": ["base"],
                "additionalProperties": false
            }),
        ),
        "shape_check" => (
            "Compare HTTP route response keys produced by handlers against keys read by client consumers across the repository, reporting mismatches and scan completeness.",
            json!({
                "type": "object",
                "properties": {
                    "filter": {"type": "string", "maxLength": 4096,
                        "description": "Only check routes matching this path or id."},
                    "max_files": {"type": "integer", "minimum": 1, "maximum": 100_000, "default": 5_000,
                        "description": "Maximum files scanned for route consumer patterns."},
                    "max_file_bytes": {"type": "integer", "minimum": 1, "maximum": 16_777_216, "default": 1_048_576,
                        "description": "Maximum per-file bytes scanned."},
                    "budget": budget_prop(DEFAULT_MCP_RESULT_BUDGET_TOKENS)
                },
                "additionalProperties": false
            }),
        ),
        "repo_map" => (
            "Whole-repository token-budgeted PageRank symbol map. Ranks every indexed symbol by \
personalized PageRank over cross-file references and calls (boosted toward `focus_paths`) and \
returns the highest-ranked signature rows that fit `budget`, which is a hard cap: \
`estimated_tokens` never exceeds it. Order is deterministic. `truncated` means the budget hid \
ranked symbols (`hidden`); `walk_incomplete` means some file did not extract completely, so the \
map may omit symbols the budget did not hide. A `focus_paths` prefix or `languages` label the \
index lacks is refused, and an unbuilt index answers `index_state: unbuilt` with no rows.",
            json!({
                "type": "object",
                "properties": {
                    "focus_paths": scope_paths_prop("the repository map personalization boost"),
                    "languages": scope_languages_prop("the repository map"),
                    "include_tests": {"type": "boolean", "default": false,
                        "description": "Include test files in the ranked symbol map (excluded by default)."},
                    "min_confidence": confidence_prop(),
                    "budget": budget_prop(devmap_query::DEFAULT_REPO_MAP_BUDGET)
                },
                "additionalProperties": false
            }),
        ),
        "writers" => (
            "Static writer set for a symbol, field, global, or file: returns deduplicated mutation sites with `file_path` and incompleteness markers (`truncated`, `walk_incomplete`, `unrecorded_sites`). An empty list when any incompleteness marker is set is not proof that a symbol is read-only.",
            json!({
                "type": "object",
                "properties": {
                    "target": {"type": "string", "minLength": 1, "maxLength": 4096,
                        "description": "Symbol, field, global, or repository-relative file path to find writers for."},
                    "depth": depth_prop(devmap_query::access_report::DEFAULT_ACCESS_DEPTH as u32),
                    "budget": budget_prop(devmap_query::access_report::DEFAULT_ACCESS_BUDGET),
                    "limit": {"type": "integer", "minimum": 1,
                        "maximum": devmap_query::access_report::MAX_ACCESS_LIMIT,
                        "default": devmap_query::access_report::DEFAULT_ACCESS_LIMIT,
                        "description": "Maximum number of writer sites to return."}
                },
                "required": ["target"],
                "additionalProperties": false
            }),
        ),
        "workspace_search" => (
            "Search every repository this repository's own workspace registry declares (`devmap workspace add` writes it), ranked across all of them. The one family of tools that reads outside the calling repository: only the repositories its registry names, each store opened read-only and guarded, roots confined to this repository's directory when Git tracks the registry. `registry_root` names whose registry was read; every item carries `repository.root`. Read `unavailable` before treating a missing repository's silence as 'no match' — a refused store, an unreadable one, or one the call's time budget did not reach is listed there with the reason, and `complete` is false. `stale` names repositories whose index is behind their tree. No registry is an error, never an empty answer.",
            json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "minLength": 1, "maxLength": 4096,
                        "description": "Symbol name or prefix, as for `devmap_search`."},
                    "budget": budget_prop(2000)
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        ),
        "workspace_links" => (
            "Candidate links between the repositories this repository's own workspace registry declares: an import in one that another declares the module for (a go.mod module path, a Python package, a package.json name) or reaches through a Cargo `path` dependency, and strings naming another repository's Metal entry point. Candidates with evidence, not resolved edges — `evidence_tiers` says what each kind proves. Every link carries `from_repository` and `to_repository` with their roots. `total` is every candidate and `shown` what `limit` kept. `unavailable` names each repository whose imports were not examined, and why.",
            json!({
                "type": "object",
                "properties": {
                    "limit": {"type": "integer", "minimum": 1,
                        "maximum": crate::workspace_tools::MAX_WORKSPACE_ROWS,
                        "default": crate::workspace_tools::DEFAULT_WORKSPACE_ROWS,
                        "description": "Links to return; `total` still counts all of them."}
                },
                "additionalProperties": false
            }),
        ),
        "federate_impact" => (
            "Where the repositories in this repository's own workspace registry use a symbol: which declare it, and the imports, calls and references to it elsewhere, each with a confidence and the evidence for it. A call is proven (0.85-0.90) only when its file imports the package or module that holds a definition; an import of the defining repository that misses the defining module is the lower `defining_repo_*` tier (0.6), and a bare name match is a namesake (0.45-0.5) — `evidence_tiers` spells them out. Every hit carries `repository.root`. Check `complete`, `all_repos_examined`, and `honesty.caveats` (along with `unavailable` and `walk_incomplete_reasons`) before treating an empty `hits` as unused.",
            json!({
                "type": "object",
                "properties": {
                    "symbol": {"type": "string", "minLength": 1, "maxLength": 4096,
                        "description": "Exported symbol, bare or qualified (`CalculateTotal`, `pkg::Foo`)."},
                    "source_repo": {"type": "string", "maxLength": 4096,
                        "description": "The registered repository to treat as the symbol's origin. \
            Absent, every registered repository is searched for definitions."},
                    "limit": {"type": "integer", "minimum": 1,
                        "maximum": crate::workspace_tools::MAX_WORKSPACE_ROWS,
                        "default": crate::workspace_tools::DEFAULT_WORKSPACE_ROWS,
                        "description": "Hits to return; `total` still counts all of them."}
                },
                "required": ["symbol"],
                "additionalProperties": false
            }),
        ),
        "semantic_conflicts" => (
            "Compare two git branches/revisions or worktree directory paths for semantic conflicts against the shared base CSR graph. Computes each target's explicit merge-base with `base_ref`, intersects `--unified=0` diff hunks with innermost indexed symbol spans, parses added and modified files on-demand into delta symbols and call edges, and checks direct overlaps (including path-level add/add collisions) plus 1-hop caller/callee adjacency. Returns `status` (`clean`, `conflicts`, or `degraded`), `verified`, `merge_base_a`/`merge_base_b`, and `has_conflicts` (`null` when degraded so callers never mistake an unverified run for a clean check).",
            json!({
                "type": "object",
                "properties": {
                    "target_a": {"type": "string", "minLength": 1, "maxLength": 4096,
                        "description": "First branch/revision name or worktree directory path."},
                    "target_b": {"type": "string", "minLength": 1, "maxLength": 4096,
                        "description": "Second branch/revision name or worktree directory path."},
                    "base_ref": {"type": "string", "maxLength": 4096,
                        "description": "Optional base commit or ref to diff against (defaults to the indexed generation's HEAD SHA)."},
                    "limit": {"type": "integer", "minimum": 1,
                        "maximum": devmap_query::MAX_SEMANTIC_CONFLICTS_LIMIT,
                        "default": devmap_query::DEFAULT_SEMANTIC_CONFLICTS_LIMIT,
                        "description": "Maximum symbol diagnostic entries returned per category."}
                },
                "required": ["target_a", "target_b"],
                "additionalProperties": false
            }),
        ),
        "merge_queue_plan" => (
            "Plan an N-by-N merge queue across up to 32 git branches/revisions or worktree directory paths against the shared base CSR graph. Computes each target's dirty node bitmap once per call, evaluates layered blast radius, classifies every conflicting pair by direct symbol overlap, path add/add collision, and 1-hop caller/callee adjacency, scores per-target merge risk, sorts lowest-risk-first with topological tie-breaking, and partitions targets into zero-conflict compatible landing batches. Returns `status` (`clean`, `conflicts`, or `degraded`), `verified`, and `has_conflicts` (`null` when degraded so callers fall back safely to `git merge-tree` and FIFO ordering).",
            json!({
                "type": "object",
                "properties": {
                    "targets": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": devmap_query::MAX_MERGE_QUEUE_TARGETS,
                        "items": {"type": "string", "minLength": 1, "maxLength": 4096},
                        "description": "List of 1 to 32 git branch/revision names or worktree directory paths to plan."
                    },
                    "base_ref": {"type": "string", "maxLength": 4096,
                        "description": "Optional base commit or ref to diff against (defaults to the indexed generation's HEAD SHA)."},
                    "limit": {"type": "integer", "minimum": 1,
                        "maximum": devmap_query::MAX_SEMANTIC_CONFLICTS_LIMIT,
                        "default": devmap_query::DEFAULT_SEMANTIC_CONFLICTS_LIMIT,
                        "description": "Maximum symbol diagnostic entries returned per conflict edge category."},
                    "max_targets": {"type": "integer", "minimum": 1,
                        "maximum": devmap_query::MAX_MERGE_QUEUE_TARGETS,
                        "default": devmap_query::DEFAULT_MERGE_QUEUE_MAX_TARGETS,
                        "description": "Maximum number of targets analyzed in one planning call (capped at 32)."},
                    "include_merge_tree": {"type": "boolean", "default": true,
                        "description": "When true (default), run a quarantined git merge-tree pass over commit-resolvable target pairs and merge textual conflicts into the conflict matrix."},
                    "external_conflicts": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "target_a": {"type": "string", "minLength": 1, "maxLength": 4096,
                                    "description": "First conflicting target identifier."},
                                "target_b": {"type": "string", "minLength": 1, "maxLength": 4096,
                                    "description": "Second conflicting target identifier."},
                                "source": {"type": "string", "minLength": 1, "maxLength": 128, "default": "git_merge_tree",
                                    "description": "Origin of the external conflict (defaults to `git_merge_tree`)."},
                                "paths": {
                                    "type": "array",
                                    "items": {"type": "string", "minLength": 1, "maxLength": 4096},
                                    "description": "Conflicting file paths reported by the external conflict detector."
                                }
                            },
                            "required": ["target_a", "target_b"],
                            "additionalProperties": false
                        },
                        "description": "Optional caller-supplied external (non-CSR) conflict pairs, such as results from git merge-tree."
                    }
                },
                "required": ["targets"],
                "additionalProperties": false
            }),
        ),
        "workspace_clones" => (
            "Find exact, structural, and near-duplicate code across whole symbols and sub-function AST blocks in every healthy repository this repository's own workspace registry declares, using persisted signatures, MinHash sketches, and block candidates without re-parsing source files. Excludes test paths by default (`include_tests: true` opts in). Every member carries `repo` and `repository.root`. Filter by `clone_kind` (`exact`, `structural`, or `near`), `granularity` (`symbols`, `blocks`, or `all`), `min_similarity`, `min_nodes`, or `cross_repo_only` (groups spanning 2+ repositories). Read `unavailable` and `walk_incomplete_reasons` before treating an empty `groups` list as clean; `signed_symbols` and `unsigned_symbols` give the denominator across queried stores.",
            json!({
                "type": "object",
                "properties": {
                    "clone_kind": {"type": "string", "enum": ["exact", "structural", "near"],
                        "description": "Filter by clone kind (`exact`, `structural`, or `near`). Omit for all."},
                    "min_nodes": {"type": "integer", "minimum": 0, "default": 0,
                        "description": "Minimum AST node count for reported clone groups."},
                    "cross_repo_only": {"type": "boolean", "default": false,
                        "description": "When true, only return clone groups with members in two or more distinct repositories."},
                    "granularity": {"type": "string", "enum": ["symbols", "blocks", "all"], "default": "symbols",
                        "description": "Report whole-symbol groups (`symbols`), non-subsumed sub-function compound AST block groups (`blocks`), or both (`all`)."},
                    "min_similarity": {"type": "number", "exclusiveMinimum": 0.0, "maximum": 1.0,
                        "default": devmap_analyze::DEFAULT_NEAR_MIN_SIMILARITY,
                        "description": "Minimum AST shingle Jaccard similarity in (0.0, 1.0] for Type-3 `near` clone groups."},
                    "include_tests": {"type": "boolean", "default": false,
                        "description": "Include test files and test fixtures (excluded by default)."},
                    "limit": {"type": "integer", "minimum": 1,
                        "maximum": crate::workspace_tools::MAX_WORKSPACE_ROWS,
                        "default": crate::workspace_tools::DEFAULT_WORKSPACE_ROWS,
                        "description": "Clone groups to return; `total` still counts all matching groups."}
                },
                "additionalProperties": false
            }),
        ),
        "workspace_dead" => (
            "Unified cross-repo dead-code analysis over a merged workspace call and import supergraph across every repository this repository's own workspace registry declares. Evaluates exported symbols (`unused_exports`, `active_exports`), internal dead symbols (`internal_dead_symbols`), single-repo and cross-repo abandoned call cycles (`dead_clusters`, `unreachable_files`), unwired production files (`unwired_candidates`, `unwired_excluded`), and excluded populations (`excluded`). Enforces graph node and time bounds (`dead_clusters_incomplete`, `unwired_incomplete`) and never marks an exported symbol `confirmed_dead` when coverage is incomplete — read `coverage_complete`, `unavailable`, and `walk_incomplete_reasons`. Pass `path`, `language`, `kind` (or `paths`, `languages`, `kinds`) and `min_confidence` to filter results.",
            json!({
                "type": "object",
                "properties": {
                    "source_repo": {"type": "string", "maxLength": 4096,
                        "description": "Optional registered repository to restrict candidate symbols and files to; every declared repository is still scanned as a consumer."},
                    "path": singular_filter_prop(
                        "One path prefix (repo-relative or `<repo>::<path>`). Same as a single entry of paths."),
                    "paths": scope_paths_prop("the workspace dead-code query"),
                    "language": singular_filter_prop(
                        "One language, as the index labels it. Same as a single entry of languages."),
                    "languages": scope_languages_prop("the workspace dead-code query"),
                    "kind": singular_filter_prop(
                        "One symbol kind, ignoring case. Same as a single entry of kinds."),
                    "kinds": scope_kinds_prop(),
                    "min_confidence": confidence_prop(),
                    "limit": {"type": "integer", "minimum": 1,
                        "maximum": crate::workspace_tools::MAX_WORKSPACE_ROWS,
                        "default": crate::workspace_tools::DEFAULT_WORKSPACE_ROWS,
                        "description": "Symbols to return across `unused_exports` and `active_exports` (and cap for `internal_dead_symbols`); `total` still counts all examined exports."}
                },
                "additionalProperties": false
            }),
        ),
        "literals" => (
            "Where a string constant is written. Matches the literal text, not a symbol name. \
By default the value contains the query anywhere, so sky-time matches --sky-time and session. \
matches session.spawn; pass exact for equality. Comparison is \
case-sensitive. Each site is the file, the 1-based line, the value, and the enclosing \
qualified symbol. A Rust module-level const's value is also reported at each use of that \
const. Budgeted: read shown, hidden and total. walk_incomplete means the page cap cut the \
read before the budget did.",
            json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "minLength": 1, "maxLength": 4096,
                        "description": "The literal text. Matched anywhere in a value unless exact is true."},
                    "exact": {"type": "boolean", "default": false,
                        "description": "Require equality instead of a substring match."},
                    "budget": budget_prop(2000)
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        ),
        "doc_drift" => (
            "Markdown documentation that references code which no longer exists or has moved. \
Deterministic, no model: links, backticked paths (with :N line suffixes) and symbol-shaped names \
in the indexed Markdown files are resolved against the latest generation and the working tree. \
Findings are missing_file, line_out_of_range, missing_anchor, symbol_moved and missing_symbol, \
each with the doc, the 1-based line and the reference. Ambiguous spans (plain words, ALL_CAPS, \
flags) are counted under skipped and never checked. Read walk_incomplete before treating an \
empty findings list as clean, and available before anything else: false means no generation \
exists and nothing was checked.",
            json!({
                "type": "object",
                "properties": {
                    "paths": {
                        "type": "array",
                        "items": {"type": "string", "maxLength": 4096},
                        "maxItems": crate::protocol::MAX_DOC_DRIFT_PREFIXES,
                        "description": "Repo-relative Markdown files or directory prefixes to scan. Omit for every indexed Markdown file."
                    },
                    "exclude": {
                        "type": "array",
                        "items": {"type": "string", "maxLength": 4096},
                        "maxItems": crate::protocol::MAX_DOC_DRIFT_PREFIXES,
                        "description": "Repo-relative prefixes to leave out."
                    },
                    "default_excludes": {"type": "boolean", "default": true,
                        "description": "Leave out docs/archive, which records what was true then, unless a path names something inside it. False scans it too. The report names the exclusion in default_excludes when it applied."},
                    "budget": budget_prop(2000)
                },
                "additionalProperties": false
            }),
        ),
        "arch_check" => (
            "Subsystem-level cycle detection, declarative and default layer boundary enforcement, and \
generation-over-generation structural diffs. Groups production files by package root (default), \
parent directory, or architectural layer (overridden by .devcouncil/boundaries.toml), \
excludes test paths and module barrel roots (__init__.py, lib.rs, mod.rs, JS/TS index.*), resolves Go \
package:* import targets, and checks high-confidence Imports, Calls, Implements, Extends, and WiredTo edges.",
            json!({
                "type": "object",
                "properties": {
                    "config": {
                        "type": "string",
                        "maxLength": 4096,
                        "description": "Optional path to a boundaries TOML config file (defaults to .devcouncil/boundaries.toml if present)."
                    },
                    "granularity": {
                        "type": "string",
                        "enum": ["package", "directory", "layer"],
                        "default": "package",
                        "description": "Subsystem grouping granularity when no boundaries.toml subsystem glob matches."
                    },
                    "min_confidence": {
                        "type": "number",
                        "minimum": 0.0,
                        "maximum": 1.0,
                        "default": 0.9,
                        "description": "Minimum edge confidence to include in subsystem cycle and boundary checks."
                    },
                    "since": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional baseline generation ID to diff against using edge_rows validity ranges."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Maximum number of subsystem cycles and boundary violations to return in each list; exact totals and `passed` verdicts are preserved."
                    },
                    "budget": budget_prop(DEFAULT_MCP_RESULT_BUDGET_TOKENS)
                },
                "additionalProperties": false
            }),
        ),
        other => unreachable!("command tag {other} has no schema"),
    };
    (description, with_repo_scope_args(schema))
}

fn repo_scope_arg_schema() -> Value {
    json!({
        "type": ["string", "null"],
        "description": "Absolute path to the git repository this call is about. \
    Cursor shares one `devmap mcp` process across workspace tabs; pass this on every call \
    and check `repository.root` in the answer.",
        "minLength": 1,
        "maxLength": 4096
    })
}

fn with_repo_scope_args(mut schema: Value) -> Value {
    let Some(object) = schema.as_object_mut() else {
        return schema;
    };
    let properties = object.entry("properties").or_insert_with(|| json!({}));
    if let Some(properties) = properties.as_object_mut() {
        properties.insert("repo_path".into(), repo_scope_arg_schema());
    }
    schema
}

/// Tool prose that a host may cache independently of `inputSchema`.
///
/// Cursor has been measured serving an empty `devmap_status` schema after a
/// binary upgrade. The argument still exists; a description that names it is
/// the one field that still reaches the model when the property list does not.
fn with_repo_path_guidance(description: &str) -> String {
    format!(
        "{description} Pass an absolute `repo_path` when several repositories are open (Cursor \
shares one process across tabs), and check `repository.root` in the answer."
    )
}

/// Optional structured recovery guidance attached to built-index misses,
/// zero-result queries, and Cypher syntax refusals.
fn recovery_schema() -> Value {
    json!({
        "type": ["object", "null"],
        "description": "Present on built-index misses or zero-result queries: `kind`, plain-language \
    `message`, optional bounded `suggestions` (up to 5 close symbols, paths, routes, or templates), \
    and optional `next_tool`.",
        "properties": {
            "kind": {"type": "string"},
            "message": {"type": "string"},
            "suggestions": {"type": "array", "items": {"type": "string"}},
            "next_tool": {"type": ["string", "null"]}
        },
        "required": ["kind", "message"]
    })
}

/// The budget envelope every ranked answer is wrapped in.
///
/// `devmap_query::Response<T>` in schema form. The fields listed as required are
/// exactly the ones that struct declares without `Option` and without
/// `skip_serializing_if`, so they are present by construction rather than by
/// habit; `walk_incomplete` is the one field that carries both, and it is
/// therefore the one field that is optional here.
///
/// `items` is left as a bare array on purpose. What varies between these tools
/// is the element type, and restating each element's fields here would be a
/// second copy of a Rust struct that nothing keeps in step — the exact drift
/// [`describe`] exists to prevent on the input side. What this schema is for is
/// the envelope: `truncated`, `walk_incomplete` and the `shown`/`hidden`/`total`
/// triple are the fields a reader has to consult before concluding that an empty
/// `items` means "nothing is there", and they are the fields a client could not
/// see declared anywhere before.
fn budgeted_envelope(items: &str) -> Value {
    let mut schema = devmap_query::contract::budgeted_envelope_schema(items);
    schema["properties"]["index_state"] = json!({"type": "string",
        "description": "Machine-readable index health state: `ready`, `missing_store`, \
    `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."});
    schema["properties"]["recovery_action"] = json!({"type": "object",
        "description": "Structured recovery command (`command`, `summary`) when \
    `index_state` is not `ready`; omitted on healthy `ready` answers."});
    schema["properties"]["recovery"] = recovery_schema();
    schema["properties"]["access_accounting"] = json!({"type": ["object", "null"],
        "description": "Present when `access_modes` was supplied: pre-filter counts for \
    `read`, `write`, `read_write`, `unrecorded`, `filtered_out`, and `truncated`."});
    if let Some(required) = schema["required"].as_array_mut() {
        required.insert(0, json!("index_state"));
    }
    schema
}

/// A ranking tool's output schema, declaring the `scope` a scoped answer
/// carries. Optional — absent from an unscoped answer — so it adds a field a
/// client can read without requiring one an older answer lacks.
fn with_scope_output(mut schema: Value) -> Value {
    schema["properties"]["scope"] = json!({
        "type": "object",
        "description": "Present when a path, language or kind filter was applied: the prefixes, \
    languages and kinds, `files` and `symbols` in that scope, and `corpus_files` / \
    `corpus_symbols` for the whole index. `total` counts only matches that pass the filters."
    });
    schema
}

/// The shape a tool's `structuredContent` is promised to have.
///
/// The single owner of that promise: [`tool_specs`] publishes what this returns
/// and [`structured_content_violation`] checks against what this returns, so the
/// declaration and the enforcement are one object. Declaring an `outputSchema`
/// is not free — "Servers **MUST** provide structured results that conform to
/// this schema" — and a promise nothing checks is the failure mode this module
/// already refuses on the input side.
///
/// Every schema here sets `additionalProperties: true` and requires only fields
/// the Rust type emits unconditionally. That is deliberate: an over-tight schema
/// would make a client reject an answer that is correct, and the point of
/// declaring one is to make the incompleteness markers visible, not to freeze
/// the payload.
fn describe_output(cmd: &str) -> Value {
    let schema = match cmd {
        "status" => devmap_query::contract::status_output_schema(
            json!({
                "node_count": {"type": "integer",
                    "description": "Zero means the index is not built. That is a different fact \
            from 'the symbol does not exist', and every other tool's empty answer should be read through it."},
                "edge_count": {"type": "integer"},
                "quarantined_count": {"type": "integer",
                    "description": "Files the indexer could not take. Their symbols are absent \
            from every answer without being reported as missing."},
                "coverage_gaps": {"type": "object",
                    "description": "The paths behind `degraded_reason`'s three numbers — \
            `discovery_refused`, `parse_failed` and `pattern_recovered` — plus `call_blind`, \
            `import_blind` and `not_parsed`, which are not failures and do not degrade the index; \
            `over_limit` (source files skipped for exceeding the size limit, with `bytes` and \
            `limit`) and `partial_parse` (files whose tree holds ERROR/MISSING nodes, with the byte \
            ranges lost), which degrade it only where the file could hold calls: \
            each a capped listing with its own `total`, `shown` and `truncated`. A file named here \
            is absent from the graph or contributes no call edges, so an empty answer about it \
            means 'not examined'."},
                "resolution_rate": {"type": ["object", "null"],
                    "description": "The same per-language attribution rate `devmap build` \
            prints, persisted on the generation. Includes `by_language`. Null when no generation \
            exists or the summary predates the field — unexplained is not zero."},
                "artifacts": {"type": "object",
                    "description": "Currency of on-disk architectural artifacts (`repo_map.json`, \
            `code_graph.json`) relative to `generation_id`, read from `<db>.artifacts.json`. Includes \
            `current`, `written_from_generation`, `store_generation`, `lag_generations`, `reason`, \
            `outputs`, and `output_generations`."},
                "candidate_roots": {"type": "array",
                    "description": "MCP roots that currently hold a DevMap store. Present so a \
            shared process can name every repository it could have answered from."},
                "workspace_roots": {"type": "array",
                    "description": "MCP roots or cwd that currently hold a `.devmap/workspace.json` \
            workspace registry. Present when at least one workspace registry is discovered, so \
            operators can distinguish indexed repositories (`candidate_roots`) from polyrepo \
            workspace roots (`workspace_roots`)."},
                "ambiguous": {"type": "boolean",
                    "description": "True when more than one repository has a store and this call \
            did not name repo_path. False when repo_path was provided — that path is authoritative."}
            }),
            &[
                "generation_id",
                "pending_count",
                "node_count",
                "edge_count",
                "quarantined_count",
                "coverage_gaps",
            ],
        ),
        "search" => with_scope_output(budgeted_envelope(
            "Ranked symbol hits: name, qualified_name, file, kind, span and source.",
        )),
        "ask" => with_scope_output(budgeted_envelope(
            "Symbols matching a plain-language question, seeded by name/docstring TF-IDF and \
re-ranked by personalized PageRank over call edges. Read `truncated` and `walk_incomplete`.",
        )),
        "context_pack" => with_repository_output(json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string"},
                "recovery_action": {"type": ["object", "null"]},
                "query": {"type": "string"},
                "token_budget": {"type": "integer"},
                "tokens_used": {"type": "integer"},
                "max_hops": {"type": "integer"},
                "max_nodes": {"type": "integer"},
                "min_confidence": {"type": "number"},
                "seed_count": {"type": "integer"},
                "focal": {"type": "array"},
                "neighbors": {"type": "array"},
                "omissions": {"type": "object"},
                "source_freshness": {"type": "object"},
                "resolution": {"type": ["string", "object"]}
            },
            "required": [
                "index_state",
                "query",
                "token_budget",
                "tokens_used",
                "focal",
                "neighbors",
                "omissions"
            ]
        })),
        "ask_evidence" => with_scope_output(json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "files": {"type": "array",
                    "description": "Files in rank order. Each: `file_path`, `role` \
        (`implementation` | `test`), `score` (its best unit's), and `units` in line order. A unit is a \
        ranked symbol hit plus `qualified_name`, `role`, optional `calls` / `called_by` (other hits, over admitted \
        call edges) and optional `contained_in` (the enclosing unit that shows its source; its own \
        `source_span` is then empty)."},
                "ranked_files": {"type": "array",
                    "description": "Where to look next: the ten best-ranked files, whether or not `budget` \
        left room for their source. Each: `file_path`, `role`, `score`, `top_symbols`. \
        `ranked_files_total` counts the whole ranking."},
                "ranked_files_total": {"type": "integer"},
                "related_tests": {"type": "object",
                    "description": "Test files reaching the implementation hits, as a budgeted \
        envelope of its own (`items`, `shown`, `hidden`, `total`, `truncated`, `walk_incomplete`). Each \
        item: `path`, `depth` (edges from the nearest hit), `symbols` reached (sampled) and \
        `reached_symbols`. A reached symbol is a test by path or because a test runner invokes it; tests \
        that are already hits are not repeated."},
                "coverage_gap": {"type": ["string", "null"],
                    "description": "Where calls the resolver could not bind touch this pack: sites inside a \
        hit (`calls` may fall short) and sites naming a symbol the related-test walk reached (`called_by` and \
        `related_tests` may). Stated once; `related_tests.walk_incomplete` says only where that walk stopped."},
                "shown": {"type": "integer", "description": "Hits present across `files`."},
                "hidden": {"type": "integer",
                    "description": "Hits the token budget withheld. Non-zero means this answer is a prefix."},
                "total": {"type": "integer", "description": "shown + hidden."},
                "truncated": {"type": "boolean"},
                "tokens_used": {"type": "integer",
                    "description": "The whole pack, after folding and including `related_tests`; never over `budget`."},
                "resolution": {"type": ["string", "object"]},
                "walk_incomplete": {"type": ["string", "null"],
                    "description": "Present only when the producer stopped early; the answer is partial by an unknown amount."},
                "recovery": recovery_schema()
            },
            "required": ["index_state", "files", "related_tests", "shown", "hidden", "total", "truncated",
                "tokens_used", "resolution"],
            "additionalProperties": true
        })),
        "deps" => budgeted_envelope("Outbound edges from the target."),
        "impact" => budgeted_envelope("Symbols that reach the target, walked in reverse."),
        "trace" => budgeted_envelope("Call paths from the origin, or between the two endpoints."),
        "dead" => devmap_query::contract::with_dead_symbol_envelope_fields(budgeted_envelope(
            "Dead-symbol reports with per-row confidence and reason: confident vs unconfirmed \
(`only_ambiguous_callers`, unresolved namesake, coverage-capped, `confident_tier_unproven`, \
`external_supertype`, `object_literal_member`, `exported_unreferenced`); unconfirmed rows carry \
`evidence`. Read `walk_incomplete` and \
`excluded` — a partial corpus is a lower bound, and an exempted one is not a clean bill. \
Candidate list to verify, not a delete list.",
        )),
        "skeleton" => json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state: `ready`, `missing_store`, \
        `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when \
        `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "source_freshness": devmap_query::contract::source_freshness_schema(),
                "file": {"type": "string"},
                "presence": {"type": "string",
                    "description": "`indexed`, `empty`, or `not_in_index` — empty and not-in-index are different facts."},
                "items": {"type": "array",
                    "description": "Signature plus span per definition; `signature_note` is set when the signature was not extracted."},
                "shown": {"type": "integer"},
                "hidden": {"type": "integer",
                    "description": "Definitions withheld by the token budget (shown + hidden == total)."},
                "total": {"type": "integer"},
                "truncated": {"type": "boolean"},
                "walk_incomplete": {"type": ["string", "null"],
                    "description": "Present when the outline may be incomplete due to partial parses, failed/fallback/skipped parses, declaration gaps, or early stops — distinct from budget truncation."},
                "recovery": recovery_schema()
            },
            "required": ["index_state", "source_freshness", "file", "presence", "items", "shown", "hidden", "total", "truncated"],
            "additionalProperties": true
        }),
        "neighbors" => devmap_query::contract::with_composite_completeness_schema(json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "neighbors": {"type": "array",
                    "description": "One entry per requested target, in the order asked."}
            },
            "required": ["index_state", "neighbors"],
            "additionalProperties": true
        })),
        "clones" => json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "groups": {"type": "object",
                    "description": "A budgeted envelope of clone groups; read its `truncated` \
        before concluding the list is complete."},
                "signed_symbols": {"type": "integer",
                    "description": "Symbols that carried a body signature and could therefore be \
        compared."},
                "unsigned_symbols": {"type": "integer",
                    "description": "Symbols that could not be compared at all. `groups` empty \
        with this large means 'we could not look', not 'there is no duplication'."},
                "lsh_buckets_skipped": {"type": "integer",
                    "description": "Number of LSH band buckets skipped because they exceeded MAX_LSH_BUCKET (256)."},
                "lsh_candidates_affected": {"type": "integer",
                    "description": "Number of distinct candidates belonging to at least one skipped LSH bucket."},
                "lsh_incomplete": {"type": "boolean",
                    "description": "True when at least one LSH bucket exceeded MAX_LSH_BUCKET (256), indicating near-clone detection may be incomplete."},
                "delta_basis": devmap_query::contract::delta_basis_schema()
            },
            "required": ["index_state", "groups", "signed_symbols", "unsigned_symbols"],
            "additionalProperties": true
        }),
        "architecture" => json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "generation_id": {"type": "integer"},
                "layers": {"type": "array",
                    "description": "Architectural layers ordered by rank with subsystem and file counts."},
                "subsystems": {"type": "array",
                    "description": "Budgeted list of subsystems with layer, hierarchy depth, entry points, and edge counts."},
                "edges": {"type": "array",
                    "description": "Cross-subsystem dependency edges with edge counts and sample file handoffs."},
                "shown": {"type": "integer"},
                "hidden": {"type": "integer"},
                "total": {"type": "integer"},
                "truncated": {"type": "boolean"},
                "total_layers": {"type": "integer"},
                "edges_shown": {"type": "integer"},
                "edges_hidden": {"type": "integer"},
                "edges_total": {"type": "integer"},
                "edges_truncated": {"type": "boolean"},
                "walk_incomplete": {"type": "string"},
                "honesty": {"type": "object"},
                "resolution": {"type": ["string", "object"]},
                "source_freshness": {"type": "object"}
            },
            "required": ["index_state", "layers", "subsystems", "edges", "shown", "hidden", "total", "truncated", "source_freshness"],
            "additionalProperties": true
        }),
        "diagnostics" => devmap_query::contract::with_composite_completeness_schema(json!({
            "type": "object",
            "properties": {
                "check": {"type": "string",
                    "description": "Which diagnostic check ran: `dead_symbols`, `clones`, or `graph_health`."},
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "items": {"type": "array",
                    "description": "Dead-symbol rows when `check` is `dead_symbols`."},
                "dead_clusters": {"type": "array",
                    "description": "Strongly connected dead clusters when `check` is `dead_symbols`."},
                "dead_clusters_truncated": {"type": "integer"},
                "dead_clusters_incomplete": {"type": "string"},
                "excluded": {"type": "object"},
                "groups": {"type": "object",
                    "description": "Budgeted clone-group envelope when `check` is `clones`."},
                "signed_symbols": {"type": "integer"},
                "unsigned_symbols": {"type": "integer"},
                "available": {"type": "boolean",
                    "description": "Whether `code_graph.json` health panels were loaded when `check` is `graph_health`."},
                "reason": {"type": ["string", "null"]},
                "path": {"type": ["string", "null"]},
                "god_nodes": {"type": "array"},
                "god_nodes_computed": {"type": "boolean"},
                "god_nodes_shown": {"type": "integer"},
                "god_nodes_total": {"type": "integer"},
                "god_nodes_truncated": {"type": "boolean"},
                "circular_imports": {"type": "array"},
                "circular_imports_computed": {"type": "boolean"},
                "circular_imports_shown": {"type": "integer"},
                "circular_imports_total": {"type": "integer"},
                "circular_imports_truncated": {"type": "boolean"},
                "hotspots": {"type": "array"},
                "hotspots_computed": {"type": "boolean"},
                "hotspots_unavailable_reason": {"type": "string"},
                "hotspots_shown": {"type": "integer"},
                "hotspots_total": {"type": "integer"},
                "hotspots_truncated": {"type": "boolean"},
                "hotspots_churn_truncated": {"type": "boolean"},
                "delta_basis": devmap_query::contract::delta_basis_schema()
            },
            "required": ["check", "index_state"],
            "additionalProperties": true
        })),
        "bloat" => devmap_query::contract::with_composite_completeness_schema(json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "oversized_symbols": {"type": "object",
                    "description": "A budgeted envelope of oversized symbols ranked by composite bloat_score with fan_in, fan_out, and optional churn."},
                "god_files": {"type": "object",
                    "description": "A budgeted envelope of god files ranked by composite bloat_score with fan_in, fan_out, and optional churn."},
                "total_symbols": {"type": "integer"},
                "measured_symbols": {"type": "integer"},
                "unmeasured_symbols": {"type": "integer",
                    "description": "Callable symbols (Function/Method) with NULL body_nodes plus unrecognized kinds."},
                "total_files": {"type": "integer"},
                "unmeasured_files": {"type": "integer"},
                "churn_computed": {"type": "boolean",
                    "description": "Whether git churn history was available and factored into bloat_score."},
                "churn_unavailable_reason": {"type": "string",
                    "description": "Reason git churn was unavailable when churn_computed is false."},
                "churn_truncated": {"type": "boolean",
                    "description": "Whether the git churn history window hit a truncation bound."}
            },
            "required": [
                "index_state",
                "oversized_symbols",
                "god_files",
                "total_symbols",
                "measured_symbols",
                "unmeasured_symbols",
                "total_files",
                "unmeasured_files",
                "churn_computed",
                "churn_unavailable_reason",
                "churn_truncated"
            ],
            "additionalProperties": true
        })),
        "intel" => devmap_query::contract::with_composite_completeness_schema(json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "god_nodes": {"type": "object",
                    "description": "A budgeted envelope of heavily coupled symbols with size context."},
                "circular_imports": {"type": "object",
                    "description": "A budgeted envelope of confidence-filtered import cycles excluding barrel files."},
                "hotspots": {"type": "object",
                    "description": "A budgeted envelope of churn x coupling hotspots."},
                "hotspots_computed": {"type": "boolean"},
                "hotspots_unavailable_reason": {"type": "string"},
                "hotspots_churn_truncated": {"type": "boolean"}
            },
            "required": [
                "index_state",
                "god_nodes",
                "circular_imports",
                "hotspots",
                "hotspots_computed",
                "hotspots_unavailable_reason",
                "hotspots_churn_truncated"
            ],
            "additionalProperties": true
        })),
        "preview" => devmap_query::contract::preview_output_schema(false),
        // Fields transcribed from `ExploreReport` in `devmap-query/src/model.rs`;
        // `required` names only what that struct always serializes.
        "explore" => devmap_query::contract::with_composite_completeness_schema(json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "query": {"type": "string"},
                "definitions": {"type": "object",
                    "description": "A budgeted envelope of matching definitions. Read its \
        `total` before concluding the list is complete: it is the measured match count for the whole \
        index, not the size of the page the budget could show."},
                "limit": {"type": "integer",
                    "description": "The cap that was applied, echoed so a short list is \
        attributable to the request rather than to the index."},
                "blast_radius": {"type": "object",
                    "description": "Layered reach. A walk stopped by the depth cap says so, so \
        an empty layer means 'we stopped looking', not 'nothing is there'."},
                "budget": {"type": "object",
                    "description": "How the token budget was divided across definitions, edges \
        and blast radius. A thin answer is attributable to the division rather than to the graph."},
                "scope": {"type": "object",
                    "description": "Present when a path, language or kind filter was applied. \
        definitions.total counts only matches that pass it."}
            },
            "required": ["index_state", "query", "definitions", "limit", "blast_radius", "budget"],
            "additionalProperties": true
        })),
        // Fields transcribed from `AffectedTestsReport`.
        "affected" => devmap_query::contract::with_composite_completeness_schema(json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "targets": {"type": "array",
                    "description": "The targets as asked, so one that matched nothing is named \
        rather than silently absent from the answer."},
                "tests": {"type": "object",
                    "description": "A budgeted envelope of test files, nearest-first. Read its \
        `resolution`, `walk_incomplete`, and `truncated` before treating the list as the complete \
        set to run."},
                "blast_radius": {"type": "object",
                    "description": "The inbound walk the test list was derived from."}
            },
            "required": ["index_state", "targets", "tests", "blast_radius"],
            "additionalProperties": true
        })),
        // Fields transcribed from `dc_regress::SuspectReport`.
        "suspects" => json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "symptom": {"type": "string",
                    "description": "The symptom as asked."},
                "resolved_targets": {"type": "array",
                    "items": {"type": "string"},
                    "description": "Exact qualified symbol ID(s) or file node(s) analyzed. \
        Empty when the analysis was refused before resolving a single target."},
                "suspects": {"type": "array",
                    "description": "Ranked most-suspect first. `evidence` is a class, not a \
        weight: `body_changed` beats `unknown` beats `moved_only`. Where symptom-file blame is \
        fused in (see the tool description), rows sort by `score` first and `evidence` second. \
        Otherwise they sort by `evidence` first and `score` second, so no amount of churn \
        promotes a pure move above a proven behaviour change. `score` is a scaled integer \
        comparable only within this report. A row whose `touched` is empty came from the \
        symptom file's blame alone, and its `nearest_distance` is omitted."},
                "cone_size": {"type": "integer",
                    "description": "Symbols the symptom transitively depends on."},
                "blamed_symbols": {"type": "integer",
                    "description": "How many of them were actually blamed."},
                "unavailable": {"type": "array",
                    "description": "Everything that could not be done, each naming what was \
        attempted and why it stopped (including `symptom_ambiguous` with candidate qualified IDs \
        when a bare symptom matches multiple symbols). Non-empty means the suspect list is a \
        lower bound or refused."},
                "complete": {"type": "boolean",
                    "description": "False whenever anything at all could not be done. An empty \
        `suspects` with `complete: true` means nothing in the window touched the cone; with \
        `complete: false` it means something was not examined. Read this before concluding \
        that no commit is responsible."}
            },
            "required": ["index_state", "symptom", "resolved_targets", "suspects", "cone_size", "blamed_symbols",
                         "unavailable", "complete"],
            "additionalProperties": true
        }),
        // Fields transcribed from `dc_regress::BlastReport`.
        "blast" => json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "change": {"type": "string",
                    "description": "The revision range or location as asked."},
                "changed_files": {"type": "array",
                    "description": "Files the change touched, with their post-image line ranges \
        and how each participated (modified, added, deleted, binary)."},
                "seeds": {"type": "array",
                    "description": "Symbols the change landed inside, most-changed first. These \
        are what the inbound walk started from. `deletion_only` marks a symbol whose evidence \
        is what was removed — the post-image shows nothing unusual there."},
                "unattributed": {"type": "array",
                    "description": "Changed lines that reached no symbol, each with its reason. \
        Module-level code — imports, top-level constants, attributes, macro invocations — has \
        no inbound edges to walk, so anything here means the impact below is a lower bound. \
        `nearest_symbol` is diagnosis, not attribution: a doc comment sits in the same position \
        as a top-level constant and guessing between them would fabricate an edge."},
                "impacted": {"type": "array",
                    "description": "Symbols the inbound walk reached, nearest first, excluding \
        the seeds themselves. `line` is where the symbol starts, when that is known."},
                "files": {"type": "array",
                    "description": "Rolled up per file, including the changed files at distance \
        zero — the file you edited is affected."},
                "modules": {"type": "array",
                    "description": "Rolled up per directory."},
                "tests": {"type": "array",
                    "description": "Test files the inbound walk reached — which tests to run. The \
        nearest ones when there are many; `tests_total` counts them all."},
                "files_total": {"type": "integer",
                    "description": "Files the walk reached, of which `files` lists the nearest."},
                "tests_total": {"type": "integer",
                    "description": "Test files the walk reached, of which `tests` lists the nearest."},
                "unavailable": {"type": "array",
                    "description": "Everything that could not be done. Non-empty means every \
        list above is a lower bound."},
                "complete": {"type": "boolean",
                    "description": "False whenever anything at all could not be done, including \
        when any changed line landed in no symbol. An empty `impacted` with `complete: false` \
        is not evidence that nothing depends on the change."}
            },
            "required": ["index_state", "change", "changed_files", "seeds", "unattributed", "impacted", "files",
                         "modules", "tests", "unavailable", "complete"],
            "additionalProperties": true
        }),
        // Fields transcribed from `api_routes::route_map` and `budget_routes`.
        "routes" => json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "routes": {"type": "array",
                    "description": "One row per route declaration: `id`, `verb`, `path`, \
        `normalized_path`, `file`, `line`, `framework`, `handlers`, `handler_keys`, `consumers`, \
        and `middleware` — null when no producer ran for the framework, else entries with `name`, \
        `expression`, `scope` (`router` | `route`) and `symbol.resolution` (`id`, `ambiguous`, \
        `unbound`, `anonymous`)."},
                "count": {"type": "integer",
                    "description": "Every route the graph holds, before any filter or budget."},
                "shown": {"type": "integer"},
                "hidden": {"type": "integer",
                    "description": "Routes the token budget withheld."},
                "total": {"type": "integer",
                    "description": "Routes after the filter: shown + hidden."},
                "truncated": {"type": "boolean"},
                "scan": {"type": "object",
                    "description": "What the client call-site scan read. With `complete` false an \
        empty `consumers` list means 'we stopped looking', not 'nothing calls this'."},
                "capabilities": {"type": "object",
                    "description": "Which fields this index could fill, and for how many routes: \
        `framework_available`, `middleware_available`, `routes_with_middleware`, \
        `routes_without_middleware_producer`."}
            },
            "required": ["index_state", "routes", "count", "shown", "hidden", "total", "truncated", "scan",
                         "capabilities"],
            "additionalProperties": true
        }),
        // Fields transcribed from `api_routes::api_impact`; `required` names
        // only what both its found and not-found answers carry.
        "api_impact" => json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "route": {"type": "string"},
                "found": {"type": "boolean",
                    "description": "False when no route matched the name — not the same as a \
        route nothing calls."},
                "consumers": {"type": "array"},
                "shape_mismatches": {"type": "array"},
                "middleware": {"type": ["array", "null"],
                    "description": "The route's middleware, or null when no producer ran for its \
        framework."},
                "risk": {"type": "string"},
                "risk_reason": {"type": "string"},
                "scan": {"type": "object"},
                "recovery": recovery_schema()
            },
            "required": ["index_state", "route", "found", "consumers", "shape_mismatches", "risk",
                         "risk_reason", "scan"],
            "additionalProperties": true
        }),
        // Fields transcribed from `cypher::run`'s success answer; a refusal
        // never reaches here, `dispatch` turns it into a tool error.
        "cypher" => json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "ok": {"type": "boolean"},
                "rows": {"type": "array",
                    "description": "`a_id`, `a_name`, `a_path`, `a_kind` and, for a relationship pattern, `rel`, `b_id`, `b_name`, `b_path`, `b_kind`, plus the edge's `confidence` (`extracted`, `inferred` or `ambiguous`), `resolution_kind` (the evidence tier behind it) and `resolution_source` (`stored`, or `reconstructed` when the tier is a labelled guess)."},
                "relationships": {"type": "array"},
                "shown": {"type": "integer"},
                "total": {"type": "integer",
                    "description": "Every matching row, before the limit."},
                "truncated": {"type": "boolean"},
                "limit_requested": {"type": "integer"},
                "limit_applied": {"type": "integer"},
                "limit_capped": {"type": "boolean",
                    "description": "True when a LIMIT above the server ceiling was cut to it."},
                "recovery": recovery_schema()
            },
            "required": ["index_state", "ok", "rows", "shown", "total", "truncated", "limit_applied"],
            "additionalProperties": true
        }),
        "workspace_search" => json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state across workspace repositories: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "items": {"type": "array",
                    "description": "Hits ranked across the workspace, each with `repo`, \
        `repository` (`name`, `root`) and the hit."},
                "shown": {"type": "integer"},
                "hidden": {"type": "integer"},
                "total": {"type": "integer",
                    "description": "Matches in every examined repository before the budget."},
                "truncated": {"type": "boolean"},
                "repos_queried": {"type": "integer"},
                "stale": {"type": "array",
                    "description": "Repositories whose store has pending unindexed changes. \
        Read from each store's generation and pending queue; the working tree is not walked \
        (see `source_freshness`)."},
                "registry_root": {"type": "string",
                    "description": "The repository whose own registry was read."},
                "registry": {"type": "string", "description": "The registry file."},
                "root_confinement": {"type": "object",
                    "description": "`confined` and `reason`: whether roots outside the registry \
        owner's directory were refused, and why."},
                "repos_total": {"type": "integer",
                    "description": "Repositories the registry declares."},
                "unavailable": {"type": "array",
                    "description": "`{repo, root, reason}` for each repository not examined. \
        Non-empty means every list here is a lower bound."},
                "all_repos_examined": {"type": "boolean",
                    "description": "True only when every declared repository was examined (`unavailable` is empty)."},
                "complete": {"type": "boolean",
                    "description": "Fail-closed completeness: true only when every declared repository was examined, no store was stale, results were not truncated, and `honesty` has no warnings."},
                "honesty": {"type": "object",
                    "description": "Typed honesty caveats backing incompleteness warnings; omitted when there are no caveats.",
                    "properties": {
                        "caveats": {"type": "array",
                            "description": "Structured caveat entries with `kind`, `category`, optional `count`, and `message`."}
                    }},
                "source_freshness": {"type": "object",
                    "description": "`fresh` is null: no working tree was walked, so an edit \
        since a repository's last build with no watcher running is not seen. `reason` says so."},
                "queued_ms": {"type": "integer",
                    "description": "Time spent waiting on the workspace fast query lane. It comes out of the call's time budget."},
                "queue_lane": {"type": "string", "enum": ["fast", "heavy"],
                    "description": "Concurrency lane that served this call (`fast` for search/links/impact, `heavy` for clones/dead)."}
            },
            "required": ["index_state", "items", "shown", "total", "truncated", "registry_root",
                         "root_confinement", "unavailable", "all_repos_examined", "complete"],
            "additionalProperties": true
        }),
        "workspace_links" => json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state across workspace repositories: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "links": {"type": "array",
                    "description": "Candidates, each with `kind`, `from_repository`, \
        `to_repository`, the file, the specifier or string, and its evidence."},
                "shown": {"type": "integer"},
                "total": {"type": "integer"},
                "truncated": {"type": "boolean"},
                "stale": {"type": "array",
                    "description": "Repositories whose store has pending unindexed changes; the \
        working tree is not walked (see `source_freshness`)."},
                "evidence_tiers": {"type": "object"},
                "registry_root": {"type": "string",
                    "description": "The repository whose own registry was read."},
                "registry": {"type": "string", "description": "The registry file."},
                "root_confinement": {"type": "object",
                    "description": "`confined` and `reason`: whether roots outside the registry \
        owner's directory were refused, and why."},
                "repos_total": {"type": "integer",
                    "description": "Repositories the registry declares."},
                "unavailable": {"type": "array",
                    "description": "`{repo, root, reason}` for each repository not examined. \
        Non-empty means every list here is a lower bound."},
                "all_repos_examined": {"type": "boolean",
                    "description": "True only when every declared repository was examined (`unavailable` is empty)."},
                "complete": {"type": "boolean",
                    "description": "Fail-closed completeness: true only when every declared repository was examined, no store was stale, results were not truncated, and `honesty` has no warnings."},
                "honesty": {"type": "object",
                    "description": "Typed honesty caveats backing incompleteness warnings; omitted when there are no caveats.",
                    "properties": {
                        "caveats": {"type": "array",
                            "description": "Structured caveat entries with `kind`, `category`, optional `count`, and `message`."}
                    }},
                "source_freshness": {"type": "object",
                    "description": "`fresh` is null: no working tree was walked, so an edit \
        since a repository's last build with no watcher running is not seen. `reason` says so."},
                "queued_ms": {"type": "integer",
                    "description": "Time spent waiting on the workspace fast query lane. It comes out of the call's time budget."},
                "queue_lane": {"type": "string", "enum": ["fast", "heavy"],
                    "description": "Concurrency lane that served this call (`fast` for search/links/impact, `heavy` for clones/dead)."}
            },
            "required": ["index_state", "links", "shown", "total", "truncated", "registry_root",
                         "root_confinement", "unavailable", "all_repos_examined", "complete"],
            "additionalProperties": true
        }),
        "semantic_conflicts" => json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "source_freshness": devmap_query::contract::source_freshness_schema(),
                "target_a": {"type": "string"},
                "target_b": {"type": "string"},
                "base_head_sha": {"type": ["string", "null"]},
                "merge_base_a": {"type": ["string", "null"]},
                "merge_base_b": {"type": ["string", "null"]},
                "status": {"type": "string", "enum": ["clean", "conflicts", "degraded"]},
                "verified": {"type": "boolean"},
                "csr_graph_available": {"type": "boolean"},
                "csr_generation": {"type": ["integer", "null"]},
                "degraded_reason": {"type": ["string", "null"]},
                "diagnostic_note": {"type": ["string", "null"]},
                "has_conflicts": {"type": ["boolean", "null"]},
                "relation": {"type": ["string", "null"]},
                "direct_dirty_node_overlap": {"type": "integer"},
                "caller_callee_linked_nodes": {"type": "integer"},
                "direct_symbols": {"type": "array"},
                "caller_callee_links": {"type": "array"},
                "diagnostics_truncated": {"type": "boolean"},
                "truncated": {"type": "boolean"}
            },
            "required": [
                "index_state", "source_freshness",
                "target_a", "target_b", "status", "verified", "csr_graph_available",
                "has_conflicts", "direct_dirty_node_overlap", "caller_callee_linked_nodes",
                "direct_symbols", "caller_callee_links", "diagnostics_truncated", "truncated"
            ],
            "additionalProperties": true
        }),
        "merge_queue_plan" => json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "source_freshness": devmap_query::contract::source_freshness_schema(),
                "status": {"type": "string", "enum": ["clean", "conflicts", "degraded"]},
                "verified": {"type": "boolean"},
                "csr_graph_available": {"type": "boolean"},
                "csr_generation": {"type": ["integer", "null"]},
                "base_head_sha": {"type": ["string", "null"]},
                "degraded_reason": {"type": ["string", "null"]},
                "diagnostic_note": {"type": ["string", "null"]},
                "has_conflicts": {"type": ["boolean", "null"]},
                "targets_requested": {"type": "integer"},
                "targets_analyzed": {"type": "integer"},
                "truncated": {"type": "boolean"},
                "targets": {"type": "array"},
                "recommended_order": {"type": "array", "items": {"type": "string"}},
                "conflict_matrix": {"type": "array"},
                "compatible_batches": {"type": "array"}
            },
            "required": [
                "index_state", "source_freshness",
                "status", "verified", "csr_graph_available", "has_conflicts",
                "targets_requested", "targets_analyzed", "truncated",
                "targets", "recommended_order", "conflict_matrix", "compatible_batches"
            ],
            "additionalProperties": true
        }),
        "access" => json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "target": {"type": "string"},
                "targets": {"type": "array",
                    "description": "Requested targets in deterministic order when invoked in batch mode."},
                "results": {"type": "array",
                    "description": "Per-target access provenance reports when invoked in batch mode."},
                "resolution": {"type": "string"},
                "reads": {"type": "array",
                    "description": "Shown read access sites, each carrying `file_path`."},
                "writes": {"type": "array",
                    "description": "Shown write access sites, each carrying `file_path`."},
                "writers": {"type": "array",
                    "description": "Shown unique writer sites, each carrying `file_path`."},
                "read_count": {"type": "integer"},
                "write_count": {"type": "integer"},
                "writer_count": {"type": "integer"},
                "shown": {"type": "integer"},
                "total": {"type": "integer"},
                "hidden": {"type": "integer"},
                "truncated": {"type": "boolean"},
                "walk_incomplete": {"type": ["string", "null"],
                    "description": "Present when the producer or stacked lane stopped early or is incomplete; null when complete."},
                "unrecorded_sites": {"type": "integer"},
                "tokens_used": {"type": "integer"}
            },
            "required": ["index_state"],
            "additionalProperties": true
        }),
        "diff_check" => devmap_query::contract::with_composite_completeness_schema(json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "change": {"type": "string"},
                "base_sha": {"type": "string"},
                "head_sha": {"type": "string"},
                "complete": {"type": "boolean"},
                "cancelled": {"type": "boolean"},
                "files_total": {"type": "integer"},
                "files_checked": {"type": "integer"},
                "files_skipped_non_source": {"type": "integer"},
                "findings": {"type": "array"},
                "degraded": {"type": "array"}
            },
            "required": ["index_state", "change", "base_sha", "head_sha", "complete", "findings", "degraded"],
            "additionalProperties": true
        })),
        "breaking_check" => json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "schema": {"type": "string"},
                "base_sha": {"type": "string"},
                "head_sha": {"type": "string"},
                "generation_id": {"type": ["integer", "null"]},
                "verdict": {"type": "string"},
                "blocking_count": {"type": "integer"},
                "advisory_count": {"type": "integer"},
                "broken_callers_count": {"type": "integer"},
                "transitive_broken_callers_count": {"type": "integer"},
                "updated_callers_count": {"type": "integer"},
                "route_mismatches_count": {"type": "integer"},
                "api_impact_high_risk_count": {"type": "integer"},
                "findings": {"type": "array"},
                "degraded": {"type": "array"},
                "cache_stats": {"type": "object"}
            },
            "required": ["index_state", "schema", "base_sha", "head_sha", "verdict", "findings", "degraded", "cache_stats"],
            "additionalProperties": true
        }),
        "shape_check" => json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "checks": {"type": "array"},
                "mismatch_count": {"type": "integer"},
                "mismatches": {"type": "array"},
                "scan": {"type": "object"}
            },
            "required": ["index_state", "checks", "mismatch_count", "mismatches", "scan"],
            "additionalProperties": true
        }),
        "repo_map" => json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state; `unbuilt` answers carry no rows."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command when `index_state` is not `ready`."},
                "focus_paths": {"type": "array", "items": {"type": "string"}},
                "budget": {"type": "integer"},
                "estimated_tokens": {"type": "integer"},
                "items": {"type": "array",
                    "description": "Ranked rows (`file_path`, `qualified_name`, `kind`, `start_line`, `end_line`, `start_byte`, `end_byte`, `signature` or `signature_note`, `rank`)."},
                "shown": {"type": "integer"},
                "hidden": {"type": "integer"},
                "total": {"type": "integer"},
                "truncated": {"type": "boolean"},
                "walk_incomplete": {"type": ["string", "null"]},
                "source_freshness": {"type": "object"},
                "resolution": {"type": ["string", "object"]}
            },
            "required": [
                "index_state", "focus_paths", "budget", "estimated_tokens", "items",
                "shown", "hidden", "total", "truncated", "source_freshness", "resolution"
            ],
            "additionalProperties": true
        }),
        "writers" => json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "target": {"type": "string"},
                "resolution": {"type": "string"},
                "writers": {"type": "array",
                    "description": "Shown unique writer sites, each carrying `file_path`."},
                "writer_count": {"type": "integer"},
                "shown": {"type": "integer"},
                "total": {"type": "integer"},
                "hidden": {"type": "integer"},
                "truncated": {"type": "boolean"},
                "walk_incomplete": {"type": ["string", "null"],
                    "description": "Present when the producer or stacked lane stopped early or is incomplete; null when complete."},
                "unrecorded_sites": {"type": "integer"},
                "tokens_used": {"type": "integer"}
            },
            "required": [
                "index_state", "target", "resolution", "writers", "writer_count",
                "shown", "total", "hidden", "truncated", "walk_incomplete",
                "unrecorded_sites", "tokens_used"
            ],
            "additionalProperties": true
        }),
        "federate_impact" => json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state across workspace repositories: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "target": {"type": "string"},
                "defining_repos": {"type": "array"},
                "hits": {"type": "array",
                    "description": "Each with `kind`, `confidence`, `evidence`, `repo` and \
        `repository` (`name`, `root`)."},
                "repos_queried": {"type": "integer"},
                "repos_degraded": {"type": "array",
                    "description": "Repositories not examined, or examined from a stale index."},
                "walk_incomplete": {"type": ["string", "null"],
                    "description": "Legacy semicolon-joined incompleteness summary derived from `honesty`; omitted when complete."},
                "walk_incomplete_reasons": {"type": "array",
                    "description": "Legacy list of incompleteness reasons derived from `honesty.caveats`."},
                "honesty": {"type": "object",
                    "description": "Typed honesty caveats backing `walk_incomplete` and `walk_incomplete_reasons`; omitted when there are no caveats.",
                    "properties": {
                        "caveats": {"type": "array",
                            "description": "Structured caveat entries with `kind`, `category`, optional `count`, and `message`."}
                    }},
                "shown": {"type": "integer"},
                "total": {"type": "integer"},
                "truncated": {"type": "boolean"},
                "evidence_tiers": {"type": "object"},
                "registry_root": {"type": "string",
                    "description": "The repository whose own registry was read."},
                "registry": {"type": "string", "description": "The registry file."},
                "root_confinement": {"type": "object",
                    "description": "`confined` and `reason`: whether roots outside the registry \
        owner's directory were refused, and why."},
                "repos_total": {"type": "integer",
                    "description": "Repositories the registry declares."},
                "unavailable": {"type": "array",
                    "description": "`{repo, root, reason}` for each repository not examined. \
        Non-empty means every list here is a lower bound."},
                "all_repos_examined": {"type": "boolean",
                    "description": "True only when every declared repository was examined (`unavailable` is empty)."},
                "complete": {"type": "boolean",
                    "description": "Fail-closed completeness: true only when every declared repository was examined, no store was stale, results were not truncated, and `honesty` has no warnings."},
                "source_freshness": {"type": "object",
                    "description": "`fresh` is null: no working tree was walked, so an edit \
        since a repository's last build with no watcher running is not seen. `reason` says so."},
                "queued_ms": {"type": "integer",
                    "description": "Time spent waiting on the workspace fast query lane. It comes out of the call's time budget."},
                "queue_lane": {"type": "string", "enum": ["fast", "heavy"],
                    "description": "Concurrency lane that served this call (`fast` for search/links/impact, `heavy` for clones/dead)."}
            },
            "required": ["index_state", "hits", "shown", "total", "truncated",
                         "registry_root", "root_confinement", "unavailable",
                         "all_repos_examined", "complete"],
            "additionalProperties": true
        }),
        "workspace_clones" => json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state across workspace repositories: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "groups": {"type": "array",
                    "description": "Clone groups, each with `kind`, `signature`, `min_nodes`, `repo_count`, `cross_repo`, optional `similarity` (for `Near` groups), optional `is_block`, and `members` carrying `repo`, `repository` (`name`, `root`), and optional `is_block`/`block_kind`."},
                "signed_symbols": {"type": "integer"},
                "unsigned_symbols": {"type": "integer"},
                "repos_queried": {"type": "integer"},
                "repos_degraded": {"type": "array"},
                "walk_incomplete": {"type": ["string", "null"]},
                "walk_incomplete_reasons": {"type": "array"},
                "shown": {"type": "integer"},
                "total": {"type": "integer"},
                "truncated": {"type": "boolean"},
                "registry_root": {"type": "string"},
                "registry": {"type": "string"},
                "root_confinement": {"type": "object"},
                "repos_total": {"type": "integer"},
                "unavailable": {"type": "array"},
                "complete": {"type": "boolean"},
                "source_freshness": {"type": "object"},
                "queued_ms": {"type": "integer",
                    "description": "Time spent waiting on the workspace heavy scan lane. It comes out of the call's time budget."},
                "queue_lane": {"type": "string", "enum": ["fast", "heavy"],
                    "description": "Concurrency lane that served this call (`fast` for search/links/impact, `heavy` for clones/dead)."}
            },
            "required": ["index_state", "groups", "signed_symbols", "unsigned_symbols", "shown", "total",
                         "truncated", "walk_incomplete", "walk_incomplete_reasons",
                         "registry_root", "root_confinement", "repos_total", "unavailable",
                         "complete", "queued_ms"],
            "additionalProperties": true
        }),
        "workspace_dead" => json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state across workspace repositories: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "unused_exports": {"type": "array",
                    "description": "Exported symbols with zero workspace consumers (`confirmed_dead` only when `coverage_complete` is true, else `unverified_unused`)."},
                "active_exports": {"type": "array",
                    "description": "Exported symbols consumed directly or through transitive re-exports, with `consumers` evidence."},
                "internal_dead_symbols": {"type": "array",
                    "description": "Non-exempt internal dead symbols collected across queried repositories."},
                "dead_clusters": {"type": "array",
                    "description": "Strongly connected dead call clusters across the unified workspace supergraph (absent when refused)."},
                "dead_clusters_truncated": {"type": "integer"},
                "dead_clusters_incomplete": {"type": "string",
                    "description": "Explanation when the supergraph component pass was refused due to node cap or time budget."},
                "unreachable_files": {"type": "array",
                    "description": "Namespaced `<repo>::<file_path>` files wholly inside abandoned cycles or peeled dead chains."},
                "unwired_candidates": {"type": "array",
                    "description": "Namespaced `<repo>::<file_path>` production files with no inbound wiring in the merged supergraph (filtered by `min_confidence`)."},
                "unwired_candidates_detailed": {"type": "array",
                    "description": "Per-file unwired candidates with calibrated `confidence` and `reason` (`direct_zero_inbound`, `peeled_dead_chain`, or `isolated_import_cycle`), filtered identically to `unwired_candidates`."},
                "unwired_excluded": {"type": "object"},
                "unwired_incomplete": {"type": "string",
                    "description": "Explanation when the supergraph unwired pass was refused due to node cap or time budget."},
                "excluded": {"type": "object",
                    "description": "Aggregated population of uncalled symbols spared by visibility or exemption reasons."},
                "examined_exports": {"type": "integer"},
                "confirmed_dead_count": {"type": "integer"},
                "unverified_unused_count": {"type": "integer"},
                "active_count": {"type": "integer"},
                "coverage_complete": {"type": "boolean"},
                "repos_queried": {"type": "integer"},
                "repos_degraded": {"type": "array"},
                "walk_incomplete": {"type": ["string", "null"]},
                "walk_incomplete_reasons": {"type": "array"},
                "shown": {"type": "integer"},
                "total": {"type": "integer"},
                "truncated": {"type": "boolean"},
                "registry_root": {"type": "string"},
                "registry": {"type": "string"},
                "root_confinement": {"type": "object"},
                "repos_total": {"type": "integer"},
                "unavailable": {"type": "array"},
                "complete": {"type": "boolean"},
                "source_freshness": {"type": "object"},
                "queued_ms": {"type": "integer",
                    "description": "Time spent waiting on the workspace heavy scan lane. It comes out of the call's time budget."},
                "queue_lane": {"type": "string", "enum": ["fast", "heavy"],
                    "description": "Concurrency lane that served this call (`fast` for search/links/impact, `heavy` for clones/dead)."}
            },
            "required": ["index_state", "unused_exports", "active_exports", "examined_exports",
                         "confirmed_dead_count", "unverified_unused_count", "active_count",
                         "coverage_complete", "shown", "total", "truncated", "walk_incomplete",
                         "walk_incomplete_reasons", "registry_root", "root_confinement",
                         "repos_total", "unavailable", "complete", "queued_ms"],
            "additionalProperties": true
        }),
        "literals" => devmap_query::contract::with_composite_completeness_schema(json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state: `ready`, `missing_store`, \
        `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when \
        `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "query": {"type": "string"},
                "exact": {"type": "boolean",
                    "description": "True when the match was equality rather than a substring."},
                "items": {"type": "array",
                    "description": "Sites: file_path, line (1-based), value, qualified_name and \
        symbol_name of the enclosing symbol. qualified_name is empty outside every symbol."},
                "shown": {"type": "integer"},
                "hidden": {"type": "integer"},
                "total": {"type": "integer",
                    "description": "Every site that matched, before the budget and the page cap."},
                "truncated": {"type": "boolean"},
                "tokens_used": {"type": "integer"},
                "walk_incomplete": {"type": ["string", "null"],
                    "description": "Set when the page cap cut the read, corpus files had parse or \
        pattern-recovery gaps, or no generation was available."},
                "recovery": recovery_schema()
            },
            "required": ["index_state", "query", "exact", "items", "shown", "hidden", "total",
                "truncated", "tokens_used"],
            "additionalProperties": true
        })),
        "doc_drift" => json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "available": {"type": "boolean",
                    "description": "False when no generation is persisted: nothing was checked."},
                "docs_scanned": {"type": "integer"},
                "docs_total": {"type": "integer",
                    "description": "Markdown documents the request matched, before the document cap."},
                "default_excludes": {"type": "array", "items": {"type": "string"},
                    "description": "Default exclusions that left documents out of this scan; empty when none did."},
                "docs_excluded_by_default": {"type": "integer"},
                "references": {"type": "integer",
                    "description": "Candidates found: checked, skipped and those that held."},
                "checked": {"type": "object",
                    "description": "Checks made, by kind: link, path, line, anchor, symbol."},
                "skipped": {"type": "object",
                    "description": "Candidates and sub-checks left unchecked, by reason."},
                "findings": {"type": "array",
                    "description": "doc, line (1-based), kind, reference, detail and, for a moved \
        symbol, current_locations. Sorted by doc then line."},
                "shown": {"type": "integer"},
                "hidden": {"type": "integer"},
                "total": {"type": "integer",
                    "description": "Every reference that drifted, before the budget."},
                "truncated": {"type": "boolean"},
                "tokens_used": {"type": "integer"},
                "walk_incomplete": {"type": ["string", "null"],
                    "description": "Set when anything was not checked for a reason other than the \
        deliberate skips: a cap, an unreadable document or target, a line too long to scan, or no \
        generation. An empty findings list is clean only when this is absent."}
            },
            "required": ["index_state", "available", "docs_scanned", "docs_total", "references", "checked",
                "skipped", "findings", "shown", "hidden", "total", "truncated", "tokens_used"],
            "additionalProperties": true
        }),
        "arch_check" => devmap_query::contract::with_composite_completeness_schema(json!({
            "type": "object",
            "properties": {
                "index_state": {"type": "string",
                    "description": "Machine-readable index health state: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."},
                "recovery_action": {"type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."},
                "available": {"type": "boolean",
                    "description": "False when no generation is persisted: nothing was checked."},
                "generation_id": {"type": "integer"},
                "granularity": {"type": "string",
                    "enum": ["package", "directory", "layer"],
                    "description": "Effective subsystem grouping granularity used for this run."},
                "min_confidence": {"type": "number"},
                "config_path": {"type": "string"},
                "subsystems_analyzed": {"type": "integer"},
                "cross_subsystem_edges_total": {"type": "integer"},
                "cross_subsystem_pairs": {"type": "integer"},
                "subsystem_cycles": {"type": "array",
                    "description": "Deterministic strongly connected components of two or more subsystems with offending cross-subsystem edges."},
                "subsystem_cycles_total": {"type": "integer"},
                "boundary_violations": {"type": "array",
                    "description": "High-confidence cross-subsystem edges violating explicit boundary rules or default layer-direction checks."},
                "boundary_violations_total": {"type": "integer"},
                "max_cycles": {"type": "integer"},
                "budget_exceeded": {"type": "boolean"},
                "passed": {"type": "boolean"},
                "diff": {"type": "object",
                    "description": "Present when `since` was passed: new/resolved cycles, violations, and added/removed cross-subsystem edges."},
                "note": {"type": "string"}
            },
            "required": ["index_state", "available", "granularity", "min_confidence", "subsystems_analyzed",
                "cross_subsystem_edges_total", "cross_subsystem_pairs",
                "subsystem_cycles", "subsystem_cycles_total",
                "boundary_violations", "boundary_violations_total",
                "budget_exceeded", "passed"],
            "additionalProperties": true
        })),
        other => unreachable!("command tag {other} has no output schema"),
    };
    with_wire_budget_output(with_repository_output(with_index_health_output(schema)))
}

fn with_index_health_output(mut schema: Value) -> Value {
    let Some(object) = schema.as_object_mut() else {
        return schema;
    };
    if let Some(properties) = object.get_mut("properties").and_then(Value::as_object_mut) {
        properties
            .entry("index_state".to_string())
            .or_insert_with(|| {
                json!({
                    "type": "string",
                    "description": "Machine-readable index health state: `ready`, `missing_store`, `unbuilt`, `stale`, `schema_mismatch`, or `degraded`."
                })
            });
        properties
            .entry("recovery_action".to_string())
            .or_insert_with(|| {
                json!({
                    "type": "object",
                    "description": "Structured recovery command (`command`, `summary`) when `index_state` is not `ready`; omitted on healthy `ready` answers."
                })
            });
    }
    match object.get_mut("required").and_then(Value::as_array_mut) {
        Some(required) => {
            if !required.iter().any(|v| v.as_str() == Some("index_state")) {
                required.insert(0, json!("index_state"));
            }
        }
        None => {
            object.insert("required".to_string(), json!(["index_state"]));
        }
    }
    schema
}

fn with_wire_budget_output(mut schema: Value) -> Value {
    let Some(object) = schema.as_object_mut() else {
        return schema;
    };
    if let Some(properties) = object.get_mut("properties").and_then(Value::as_object_mut) {
        properties.insert(
            devmap_wire_budget::TRUNCATION_KEY.into(),
            json!({
                "type": "object",
                "description": "Present when the wire budgeter trimmed one or more arrays to fit \
the response frame. Reports budget_bytes, original_bytes, cut array pointers, and retry_guidance."
            }),
        );
        properties.entry("truncated").or_insert_with(|| {
            json!({
                "type": "boolean",
                "description": "True when the response was truncated by a query or wire budget."
            })
        });
    }
    schema
}

fn with_repository_output(schema: Value) -> Value {
    devmap_query::contract::with_repository_output(schema)
}

/// Why `value` does not satisfy the `outputSchema` `tool` published, if it does
/// not.
pub fn structured_content_violation(tool: &str, value: &Value) -> Option<String> {
    let Some(cmd) = resolve_tool_cmd(tool, true) else {
        return Some(format!(
            "'{tool}' is not a tool this server declares, so there is no outputSchema to check \
this against; a result cannot be reported as conforming to a schema that does not exist"
        ));
    };
    let schema = describe_output(cmd);
    devmap_query::contract::validate_output_against_schema(tool, &schema, value)
}

pub fn tool_specs() -> Vec<Value> {
    tool_specs_in(ToolSet::All)
}

/// The canonical DevMap MCP wire contract published to
/// `backend/contracts/devmap.mcp.schema.json`.
///
/// Generated directly from [`TOOLS`], [`describe`], and the 34-field
/// [`IpcCommand::Status`] response shape so consumers (such as Waylode) verify
/// their advertised schemas and status payloads against the owner's live code.
pub fn mcp_contract_json() -> Value {
    let tools: Vec<Value> = TOOLS
        .iter()
        .map(|tool| {
            let (_description, schema) = describe(tool.cmd);
            json!({
                "name": tool.name,
                "inputSchema": schema,
            })
        })
        .collect();
    let status_required = json!([
        "index_state",
        "generation_id",
        "pending_count",
        "node_count",
        "edge_count",
        "is_fresh",
        "schema_relation",
        "reader_ready",
        "query_ready",
        "rebuild_required",
        "rebuild_reason",
        "schema_outdated",
        "schema_version",
        "expected_schema_version",
        "host_contract_version",
        "source_freshness",
        "source_freshness_verified",
        "analyzer_freshness",
        "degraded_reason",
        "head_sha",
        "search_index_damaged",
        "index_origin",
        "delta",
        "quarantined_count",
        "quarantined_paths",
        "coverage_gaps",
        "policy_rule_set",
        "policy_stamp_current",
        "budget_refused",
        "edge_resolution_source",
        "edge_confidence_mismatches",
        "resolution_rate",
        "artifacts",
        "db_path"
    ]);
    let status_properties = json!({
        "index_state": {"type": "string"},
        "recovery_action": {"type": ["object", "null"]},
        "generation_id": {"type": ["integer", "null"]},
        "pending_count": {"type": "integer"},
        "node_count": {"type": "integer"},
        "edge_count": {"type": "integer"},
        "is_fresh": {"type": "boolean"},
        "schema_relation": {"type": "string"},
        "reader_ready": {"type": "boolean"},
        "query_ready": {"type": "boolean"},
        "rebuild_required": {"type": "boolean"},
        "rebuild_reason": {"type": ["string", "null"]},
        "schema_outdated": {"type": "boolean"},
        "schema_version": {"type": "integer"},
        "expected_schema_version": {"type": "integer"},
        "host_contract_version": {"type": "integer"},
        "source_freshness": {"type": "object"},
        "source_freshness_verified": {"type": ["boolean", "null"]},
        "analyzer_freshness": {"type": ["boolean", "null"]},
        "degraded_reason": {"type": ["string", "null"]},
        "head_sha": {"type": ["string", "null"]},
        "search_index_damaged": {"type": "boolean"},
        "index_origin": {
            "type": ["object", "null"],
            "description": "Where the index was made. `kind` is `built` (from this checkout's files), `seeded` (copied from the main checkout's own index, `donor`), `imported` (copied from elsewhere) or `unrecorded`. Only `devmap build --full` turns the others into `built`."
        },
        "delta": {"type": ["object", "null"]},
        "quarantined_count": {"type": "integer"},
        "quarantined_paths": {"type": "array"},
        "coverage_gaps": {"type": "object"},
        "policy_rule_set": {"type": ["string", "null"]},
        "policy_stamp_current": {"type": ["boolean", "null"]},
        "budget_refused": {"type": ["object", "null"]},
        "edge_resolution_source": {"type": ["string", "null"]},
        "edge_confidence_mismatches": {"type": ["integer", "null"]},
        "resolution_rate": {"type": ["object", "null"]},
        "artifacts": {"type": "object"},
        "db_path": {"type": "string"}
    });
    json!({
        "schema_version": 1,
        "owner": "rust/devmap-serve/src/mcp.rs",
        "status_owner": "rust/devmap-serve/src/protocol.rs",
        "tools": tools,
        "status_output": {
            "type": "object",
            "required": status_required,
            "properties": status_properties
        }
    })
}

/// Core-profile (`DEVMAP_MCP_TOOLS=core`) description overrides for tools whose
/// full-surface [`describe`] prose references unserved MCP tools.
///
/// Every CLI fallback named here matches the canonical `cli` entry in
/// `protocols/devmap/tools.v1.json`; unit tests enforce both zero unserved
/// `devmap_*` tokens and exact manifest CLI parity.
fn core_description_override(cmd: &str) -> Option<&'static str> {
    match cmd {
        "search" => Some(
            "Find symbols by name. This does not find string literals; run `devmap literals <query>` \
for a value such as an event action, IPC command or config key. Pass path, language and kind \
(or paths, languages and kinds) to narrow a common name such as record or run. The answer's \
scope echoes the filters that were applied, and total counts only matches that pass them.",
        ),
        "ask_evidence" => Some(
            "Plain-language behaviour query packed with verbatim source excerpts and related \
tests, so the first reads are already done. Use this when exploring unfamiliar behaviour and you \
want code + tests in one round trip; run `devmap ask \"<question>\"` when you only need \
lightweight ranked symbol pointers without source bodies, and `devmap_search` for a known name. \
Three quarters of `budget` go to the ranked hits; a hit whose lines an earlier hit already prints \
costs only its lead, so the pack fits more hits within the same budget. A quarter goes to \
`related_tests`: test files that reach the implementation hits over inbound call edges (depth 3), \
nearest first. The hits are grouped into `files` in rank order. Each unit has a `role`: `test` \
when its file is a test path or a test runner invokes it (`#[test]`, pytest `test_*`, JUnit \
`@Test`), else `implementation`; a file is `test` when its path is or all its units are. Each \
file lists its `units` in line order: the hit with its verbatim source, `qualified_name`, \
`calls` / `called_by` naming other hits joined by admitted call edges at the same \
`min_confidence`, and `contained_in` when its lines are already shown by an enclosing hit. Pass \
`path`/`paths` or `language`/`languages` to rank within one subtree or language; `related_tests` \
is then restricted to it too, and `scope.related_tests_outside_scope` counts what that left out.",
        ),
        "impact" => Some(
            "Reverse inbound blast radius for one known symbol or file, walked to a depth cap. \
Use before deleting or changing a known symbol. Run `devmap blast --since <rev>` for a git diff \
or line range, `devmap neighbors <targets...>` for batch callers+callees across up to 16 \
targets, or use `devmap_explore` when searching by name and you also want source definitions and \
callees. `items` mixes every hop; pass layers=true to get `blast_radius` banded by distance, \
where depth 1 is the direct callers. `unresolved_namesakes` lists call sites that name the target \
but were not bound to it (untyped receiver, module loaded by file path) — candidates to verify, \
not callers. A result carrying walk_incomplete is a partial blast radius, not a complete one. \
`layers` is refused together with `min_rung` or `access_modes`: the distance bands are walked \
without those filters, so honouring both would return two halves that describe different graphs.",
        ),
        "trace" => Some(
            "Multi-hop forward call paths from a symbol, or connecting call paths between two \
symbols when `to` is supplied. Run `devmap deps <target>` for direct outbound edges \
(including imports and references) of a file or symbol, or use `devmap_impact` for reverse (inbound) \
callers.",
        ),
        "explore" => Some(
            "Definitions matching a name, each with its source, its callers, its callees and a \
layered blast radius — the whole neighbourhood in one call. Pass path, language and kind (or \
paths, languages and kinds) to narrow a common name. scope echoes the filters, and \
definitions.total counts only matches that pass them. Name search does not find string literals; \
run `devmap literals <query>` for those. Prefer this over separate `devmap_search`, \
`devmap_impact`, and `devmap deps <target>` calls when starting from a symbol name: it is one \
round trip, and the budget division across the four parts is reported in `budget`. Use \
`devmap_impact` for deeper inbound-only blast radius of a known target, or run \
`devmap neighbors <targets...>` for batch callers+callees without source and \
`devmap blast --since <rev>` for a git diff.",
        ),
        _ => None,
    }
}

/// The first thing a core tool's description says: the question it answers, and
/// where a text search would do better or worse.
///
/// A model reading the list is choosing between these tools and grep, and the
/// mechanics that follow do not help it choose. Shared by both profiles, so it
/// names no tool that only one of them serves.
fn leading_question(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        "search" => {
            "Where is this name defined? Returns the definitions alone, where grep also returns \
every use, comment and string; use grep for text that is not a symbol name."
        }
        "ask_evidence" => {
            "How does this behaviour work, when you do not know what it is called? grep needs the \
exact word; this does not."
        }
        "impact" => {
            "What breaks if I change this symbol? Finds its callers and their callers in turn, \
each with the line to open; grep for the name stops at the direct uses."
        }
        "trace" => {
            "How does control get from this symbol to that one? grep shows one call at a time; \
this follows the chain."
        }
        "explore" => {
            "What is this symbol, who calls it and what does it call? One call, where grep takes \
a search and a read per name."
        }
        "affected" => {
            "Which tests cover this symbol? Includes tests that reach it only through other code, \
which never mention its name for grep to find."
        }
        "dead" => "What is never called? grep cannot answer this one name at a time.",
        "clones" => {
            "Is this code copied somewhere else? Finds copies whose names were changed, which \
grep misses."
        }
        "diagnostics" => "What is structurally wrong with this code?",
        "architecture" => "How is this repository laid out, and which part depends on which?",
        _ => return None,
    })
}

fn build_tool_spec(name: &str, cmd: &str, tool_set: ToolSet) -> Value {
    let (default_description, schema) = describe(cmd);
    let description = match tool_set {
        ToolSet::All => default_description,
        ToolSet::Core => core_description_override(cmd).unwrap_or(default_description),
    };
    let description = match leading_question(cmd) {
        Some(question) => format!("{question} {description}"),
        None => description.to_string(),
    };
    json!({
        "name": name,
        "description": with_repo_path_guidance(&description),
        "inputSchema": schema,
        // Declared because this server emits `structuredContent` on
        // every successful call, and structured content a client cannot
        // validate is structured content it has to guess at. The
        // obligation this creates — "Servers MUST provide structured
        // results that conform to this schema" — is enforced in
        // `tool_success` rather than trusted.
        "outputSchema": describe_output(cmd),
        "annotations": {
            // Every tool here reads the index and returns an answer.
            // `preview` takes file content as an argument but writes
            // nothing — it is a question about a hypothetical edit, not
            // the edit. Annotating it read-only is a statement about
            // what it does, and `dispatch` is where that stays true.
            "readOnlyHint": true,
            "destructiveHint": false,
            // Not idempotent in the strict sense: the index moves as the
            // repository changes, so the same question can get a
            // different answer tomorrow. Claiming idempotence would tell
            // a client it may cache indefinitely.
            "idempotentHint": false,
            "openWorldHint": false
        }
    })
}

/// The specs of the tools `tool_set` serves, in [`TOOLS`] order.
pub fn tool_specs_in(tool_set: ToolSet) -> Vec<Value> {
    tool_specs_in_with_experimental(tool_set, false)
}

/// Like [`tool_specs_in`], optionally appending feature-flagged experimental
/// tools (e.g. `devmap_context_pack` when `DEVMAP_EXP_CONTEXT_PACK=1`).
pub fn tool_specs_in_with_experimental(
    tool_set: ToolSet,
    include_context_pack: bool,
) -> Vec<Value> {
    let mut specs: Vec<Value> = TOOLS
        .iter()
        .filter(|tool| tool_set.serves(tool.name))
        .map(|tool| build_tool_spec(tool.name, tool.cmd, tool_set))
        .collect();
    if include_context_pack {
        specs.push(build_tool_spec(
            EXP_CONTEXT_PACK_TOOL.0,
            EXP_CONTEXT_PACK_TOOL.1,
            tool_set,
        ));
    }
    specs
}

/// Translate an MCP tool call into the socket protocol's own command type.
///
/// Returns the serde error verbatim on failure. That message names the field and
/// the expected type, which is what an agent needs to correct its next call; a
/// generic "invalid arguments" would send it guessing.
///
/// Each failure is classified as a request fault or a tool-input fault (see
/// [`RpcError::is_tool_input_fault`]) at the point that knows which it is. The
/// two are carried to the client by different mechanisms, and a second switch
/// over messages further down would be a second place for that judgement to
/// live, and to drift.
pub fn to_ipc_command(name: &str, arguments: Option<&Value>) -> Result<IpcCommand, RpcError> {
    to_ipc_command_with_experimental(name, arguments, devmap_query::is_context_pack_enabled())
}

pub fn to_ipc_command_with_experimental(
    name: &str,
    arguments: Option<&Value>,
    include_context_pack: bool,
) -> Result<IpcCommand, RpcError> {
    // A request fault, not a tool-input fault: "any errors in *finding* the
    // tool ... should be reported as an MCP error response". The model cannot
    // fix a name that is not in the list it was given — the runtime that holds
    // the list can.
    let cmd = resolve_tool_cmd(name, include_context_pack)
        .ok_or_else(|| RpcError::new(codes::INVALID_PARAMS, format!("unknown tool '{name}'")))?;

    // `arguments` absent and `arguments: {}` are the same request: the tools
    // that take no arguments are called both ways by real clients.
    let mut object = match arguments {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        // Also a request fault. `CallToolRequestParams.arguments` is typed
        // `{[key: string]: unknown}`, so a string or an array here is a call
        // the runtime built wrongly, not a value the model chose wrongly.
        Some(other) => {
            return Err(RpcError::new(
                codes::INVALID_PARAMS,
                format!("tool arguments must be an object, got {}", kind_of(other)),
            ));
        }
    };

    // Unknown arguments are refused here, against the tool's own declared
    // schema, because serde will not refuse them.
    //
    // `IpcCommand` ignores fields it does not recognise — the right behaviour
    // for the socket protocol, where an older kernel must tolerate a newer
    // client's extra field. But every schema in `tool_specs` says
    // `additionalProperties: false`, and a declared constraint that nothing
    // enforces is worse than no constraint: a client that misspells `budget`
    // passes schema validation, has the typo silently dropped, and receives the
    // 2000-token default while believing it asked for more. The answer is
    // short, correct-looking, and not what was requested.
    //
    // Checked against the schema rather than a second hand-written field list,
    // so the promise and the enforcement cannot disagree.
    let (_, schema) = describe(cmd);
    let known = schema_properties(name);
    // `root` is kept as a silent runtime alias for legacy callers even though
    // `with_repo_scope_args` omits it from published `inputSchema` for parity
    // with `waylode-mcp` (`additionalProperties: false`).
    let mut unknown: Vec<&str> = object
        .keys()
        .map(String::as_str)
        .filter(|key| *key != "root" && !known.iter().any(|known| known == key))
        .collect();
    if !unknown.is_empty() {
        // Sorted: the message is compared in tests and read by an agent, and
        // `Map`'s iteration order should not decide either.
        unknown.sort_unstable();
        // A tool-input fault from here on: the tool exists and the call is
        // well-formed, so what is wrong is a value the model chose and can
        // choose again.
        return Err(RpcError::tool_input(
            codes::INVALID_PARAMS,
            format!(
                "unknown argument{} for {name}: {}. Accepted: {}",
                if unknown.len() == 1 { "" } else { "s" },
                unknown.join(", "),
                if known.is_empty() {
                    "(none — this tool takes no arguments)".to_string()
                } else {
                    known.join(", ")
                }
            ),
        ));
    }

    // `cmd` is not a declared property of any tool, so the check above already
    // refuses it. Asserted rather than assumed: if a future tool ever declared a
    // `cmd` property, a client could steer this call at a different command than
    // the tool it named — and therefore run it under another tool's annotations,
    // which is what a host uses to decide whether to ask the user first.
    debug_assert!(
        !known.iter().any(|name| name == "cmd"),
        "a tool declaring a 'cmd' property would let a client rename the command it runs"
    );

    // Many LLM tool callers serialize omitted optional parameters as explicit
    // JSON `null`. Strip `null` for non-required properties after the unknown-key
    // check (preserving `additionalProperties: false`) and before schema
    // constraints, alias folding, and serde deserialization. Required properties
    // passed as `null` are kept so they continue to be rejected.
    let required_keys: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    object.retain(|key, value| !value.is_null() || required_keys.contains(&key.as_str()));

    // Every *other* constraint the schema states is enforced here too, for the
    // same reason the unknown-key check exists: a declared constraint nothing
    // enforces is worse than no constraint, because a client-side validator
    // refuses what this server accepts and the two disagree about what a valid
    // call is. `validate_request` bounds only the upper end (budget, depth,
    // confidence range) and knows nothing of `minItems` or `minimum`, so
    // `targets: []` and `depth: 0` both passed while the published schema said
    // they could not.
    //
    // `targets: []` is the one that actually lies: it produced
    // `{"neighbors": []}` with `isError: false` and no incompleteness marker —
    // indistinguishable from "these symbols have no callers or callees".
    // Reject legacy clone types (`exact`, `structural`, `near`) passed in
    // `devmap_diagnostics`'s `kind` parameter with an actionable error naming
    // `clone_kind` before generic schema enum validation runs.
    if cmd == "diagnostics" {
        if let Some(raw_kind) = object.get("kind").and_then(Value::as_str) {
            if matches!(
                raw_kind.trim().to_ascii_lowercase().as_str(),
                "exact" | "structural" | "near"
            ) {
                return Err(RpcError::tool_input(
                    codes::INVALID_PARAMS,
                    format!(
                        "invalid diagnostics parameter `kind`={raw_kind:?}: `kind` filters symbol kind \
                         (e.g. `function`, `method`); use `clone_kind` for clone types (`exact`, `structural`, `near`)"
                    ),
                ));
            }
        }
    }

    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        for (key, value) in object.iter() {
            let Some(rules) = properties.get(key).or_else(|| {
                (key == "root")
                    .then(|| properties.get("repo_path"))
                    .flatten()
            }) else {
                continue;
            };
            if let Err(reason) = check_constraints(key, value, rules) {
                return Err(RpcError::tool_input(codes::INVALID_PARAMS, reason));
            }
        }
    }

    if let Err(reason) = take_repo_scope_args(&mut object) {
        return Err(RpcError::tool_input(codes::INVALID_PARAMS, reason));
    }

    // Singular aliases fold after the schema check, which has to see them as
    // declared properties, and before serde, which only knows the plural lists.
    if matches!(cmd, "search" | "explore" | "dead" | "workspace_dead") {
        if let Err(reason) = fold_name_query_aliases(&mut object) {
            return Err(RpcError::tool_input(codes::INVALID_PARAMS, reason));
        }
    } else if matches!(cmd, "ask" | "ask_evidence" | "context_pack") {
        if let Err(reason) = fold_one_alias(&mut object, "path", "paths")
            .and_then(|()| fold_one_alias(&mut object, "language", "languages"))
        {
            return Err(RpcError::tool_input(codes::INVALID_PARAMS, reason));
        }
    } else if cmd == "clones" {
        if let Err(reason) = fold_one_alias(&mut object, "path", "paths") {
            return Err(RpcError::tool_input(codes::INVALID_PARAMS, reason));
        }
    } else if cmd == "diagnostics" {
        if let Some(raw_kind) = object.get("kind").and_then(Value::as_str) {
            if matches!(
                raw_kind.trim().to_ascii_lowercase().as_str(),
                "exact" | "structural" | "near"
            ) {
                return Err(RpcError::tool_input(
                    codes::INVALID_PARAMS,
                    format!(
                        "invalid diagnostics parameter `kind`={raw_kind:?}: `kind` filters symbol kind \
                         (e.g. `function`, `method`); use `clone_kind` for clone types (`exact`, `structural`, `near`)"
                    ),
                ));
            }
        }
        if let Err(reason) = fold_one_alias(&mut object, "path", "paths")
            .and_then(|()| fold_one_alias(&mut object, "language", "languages"))
            .and_then(|()| fold_one_alias(&mut object, "kind", "kinds"))
        {
            return Err(RpcError::tool_input(codes::INVALID_PARAMS, reason));
        }
    }

    object.insert("cmd".to_string(), Value::String(cmd.to_string()));

    serde_json::from_value(Value::Object(object))
        .map_err(|err| RpcError::tool_input(codes::INVALID_PARAMS, err.to_string()))
}

fn repo_scope_from_args(arguments: Option<&Value>) -> Result<Option<String>, String> {
    let Some(object) = arguments.and_then(Value::as_object) else {
        return Ok(None);
    };
    repo_scope_from_map(object)
}

fn repo_scope_from_map(object: &Map<String, Value>) -> Result<Option<String>, String> {
    let as_opt = |key: &str| -> Result<Option<&str>, String> {
        match object.get(key) {
            None => Ok(None),
            Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.as_str())),
            Some(other) => Err(format!("{key} must be a string, got {}", kind_of(other))),
        }
    };
    let repo = as_opt("repo_path")?;
    let root = as_opt("root")?;
    match (repo, root) {
        (Some(a), Some(b)) if a != b => Err(format!(
            "repo_path and root both set and differ ({a} vs {b}); pass only one"
        )),
        (Some(a), _) | (None, Some(a)) => Ok(Some(a.to_string())),
        (None, None) => Ok(None),
    }
}

fn take_repo_scope_args(object: &mut Map<String, Value>) -> Result<Option<String>, String> {
    let chosen = repo_scope_from_map(object)?;
    object.remove("repo_path");
    object.remove("root");
    Ok(chosen)
}

/// The argument names a tool declares, read from the tool's own schema.
///
/// Derived from [`describe`] — the same function [`tool_specs`] publishes — so
/// the promise on the wire and the check performed here are one object. A second
/// hand-maintained list here would be a list that can disagree with the schema,
/// and the disagreement would be silent in the direction that matters: a
/// property declared but not accepted, or accepted but not declared.
fn schema_properties(tool: &str) -> Vec<String> {
    let Some(cmd) = resolve_tool_cmd(tool, true) else {
        return Vec::new();
    };
    let (_, schema) = describe(cmd);
    schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|props| props.keys().cloned().collect())
        .unwrap_or_default()
}

/// Enforce one property's declared constraints against the value supplied.
///
/// Reads the rules out of the published schema rather than restating them, so a
/// bound can only be enforced if it was advertised and can only be advertised if
/// it is enforced. Constraints absent from a property are simply not checked —
/// this validates what the schema claims, and claims nothing itself.
fn check_constraints(key: &str, value: &Value, rules: &Value) -> Result<(), String> {
    check_type(key, value, rules)?;
    if let Some(minimum) = rules.get("minimum").and_then(Value::as_f64) {
        // `as_f64` covers integers too, so one branch serves both declared
        // types. `check_type` has already refused a non-numeric value.
        if let Some(actual) = value.as_f64() {
            if actual < minimum {
                return Err(format!("{key} must be at least {minimum}, got {actual}"));
            }
        }
    }
    if let Some(exclusive_minimum) = rules.get("exclusiveMinimum").and_then(Value::as_f64) {
        if let Some(actual) = value.as_f64() {
            if actual <= exclusive_minimum {
                return Err(format!(
                    "{key} must be greater than {exclusive_minimum}, got {actual}"
                ));
            }
        }
    }
    if let Some(maximum) = rules.get("maximum").and_then(Value::as_f64) {
        if let Some(actual) = value.as_f64() {
            if actual > maximum {
                return Err(format!("{key} must be at most {maximum}, got {actual}"));
            }
        }
    }
    if let Some(items) = value.as_array() {
        if let Some(minimum) = rules.get("minItems").and_then(Value::as_u64) {
            if (items.len() as u64) < minimum {
                return Err(format!(
                    "{key} needs at least {minimum} entr{}, got {}. An empty list is refused \
rather than answered, because an answer about nothing reads exactly like an answer that found \
nothing.",
                    if minimum == 1 { "y" } else { "ies" },
                    items.len()
                ));
            }
        }
        if let Some(maximum) = rules.get("maxItems").and_then(Value::as_u64) {
            if (items.len() as u64) > maximum {
                return Err(format!(
                    "{key} accepts at most {maximum} entries, got {}",
                    items.len()
                ));
            }
        }
        if let Some(item_rules) = rules.get("items") {
            let case_insensitive = key == "kinds";
            for (index, item) in items.iter().enumerate() {
                let item_key = format!("{key}[{index}]");
                check_type(&item_key, item, item_rules)?;
                check_string_length(&item_key, item, item_rules)?;
                check_item_enum(&item_key, item, item_rules, case_insensitive)?;
            }
        }
    }
    if let Some(map) = value.as_object() {
        if let Some(prop_rules) = rules.get("properties").and_then(Value::as_object) {
            let disallow_extra =
                rules.get("additionalProperties").and_then(Value::as_bool) == Some(false);
            if disallow_extra {
                let mut unknown: Vec<&str> = map
                    .keys()
                    .map(String::as_str)
                    .filter(|k| !prop_rules.contains_key(*k))
                    .collect();
                if !unknown.is_empty() {
                    unknown.sort_unstable();
                    let mut accepted: Vec<&str> = prop_rules.keys().map(String::as_str).collect();
                    accepted.sort_unstable();
                    return Err(format!(
                        "unknown field{} in {key}: {}. Accepted: {}",
                        if unknown.len() == 1 { "" } else { "s" },
                        unknown.join(", "),
                        accepted.join(", ")
                    ));
                }
            }
            let required_fields: Vec<&str> = rules
                .get("required")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            for req in &required_fields {
                if !map.contains_key(*req) {
                    return Err(format!("{key}.{req} is required"));
                }
            }
            for (field, field_val) in map {
                if field_val.is_null() && !required_fields.contains(&field.as_str()) {
                    continue;
                }
                if let Some(field_rules) = prop_rules.get(field) {
                    let sub_key = format!("{key}.{field}");
                    check_constraints(&sub_key, field_val, field_rules)?;
                }
            }
        }
    }
    check_string_length(key, value, rules)?;
    check_item_enum(key, value, rules, key == "kind")?;
    Ok(())
}

/// Refuse a value whose JSON type is not one the property declares, naming the
/// argument. serde would refuse it too, but its message ("expected a sequence")
/// does not say which argument it is about.
fn check_type(key: &str, value: &Value, rules: &Value) -> Result<(), String> {
    let declared: Vec<&str> = match rules.get("type") {
        Some(Value::String(one)) => vec![one],
        Some(Value::Array(many)) => many.iter().filter_map(Value::as_str).collect(),
        _ => return Ok(()),
    };
    let fits = declared.iter().any(|name| match *name {
        "integer" => value.is_i64() || value.is_u64(),
        other => other == kind_of(value),
    });
    let Some(expected) = declared.first().filter(|_| !fits) else {
        return Ok(());
    };
    let article = if matches!(*expected, "array" | "integer" | "object") {
        "an"
    } else {
        "a"
    };
    // The bare value where a list was wanted is the common slip, so the
    // correction is spelled with the value the caller already has.
    let example = match (*expected, value) {
        ("array", Value::String(_)) => format!(", for example [{value}]"),
        ("integer" | "number", Value::String(text)) if text.parse::<f64>().is_ok() => {
            format!(", for example {text}")
        }
        _ => String::new(),
    };
    Err(format!(
        "`{key}` must be {article} {expected}{example}, got {}",
        devmap_query::json_value_kind_article(value)
    ))
}

fn blast_cursor_prop(description: &str) -> Value {
    json!({
        "type": "object",
        "description": description,
        "properties": {
            "depth": {
                "type": "integer",
                "minimum": 1,
                "description": "1-based depth band to resume from."
            },
            "after_symbol": {
                "type": "string",
                "maxLength": 4096,
                "description": "Exclusive lower bound: resume strictly after this symbol within `depth`."
            },
            "page_limit": {
                "type": "integer",
                "minimum": 1,
                "description": "Maximum number of symbols to include per band on this page (defaults to 50)."
            },
            "generation_id": {
                "type": "integer",
                "minimum": 0,
                "description": "Store generation ID that produced this cursor; mismatched generations fail closed."
            }
        },
        "required": ["depth"],
        "additionalProperties": false
    })
}

fn check_string_length(key: &str, value: &Value, rules: &Value) -> Result<(), String> {
    if let Some(text) = value.as_str() {
        if let Some(minimum) = rules.get("minLength").and_then(Value::as_u64) {
            if (text.len() as u64) < minimum {
                return Err(format!(
                    "{key} must be at least {minimum} characters, got {}",
                    text.len()
                ));
            }
        }
        if let Some(maximum) = rules.get("maxLength").and_then(Value::as_u64) {
            if (text.len() as u64) > maximum {
                return Err(format!(
                    "{key} is {} bytes, over the {maximum}-byte limit",
                    text.len()
                ));
            }
        }
    }
    Ok(())
}

fn check_item_enum(
    key: &str,
    value: &Value,
    rules: &Value,
    case_insensitive: bool,
) -> Result<(), String> {
    if let Some(allowed) = rules.get("enum").and_then(Value::as_array) {
        let matched = if case_insensitive {
            match value.as_str() {
                Some(text) => allowed
                    .iter()
                    .any(|entry| entry.as_str().is_some_and(|a| a.eq_ignore_ascii_case(text))),
                None => allowed.contains(value),
            }
        } else {
            allowed.contains(value)
        };
        if !matched {
            let names: Vec<String> = allowed.iter().map(|v| v.to_string()).collect();
            return Err(format!(
                "{key} must be one of {}, got {value}",
                names.join(", ")
            ));
        }
    }
    Ok(())
}

fn kind_of(value: &Value) -> &'static str {
    devmap_query::json_value_kind(value)
}

fn initialize_result(protocol_version: &str, tool_set: ToolSet) -> Value {
    json!({
        "protocolVersion": protocol_version,
        "capabilities": {
            // `listChanged: true` because this server emits
            // `notifications/tools/list_changed` after `initialized`. Hosts
            // cache `tools/list`; without the capability and the notification
            // they keep a previous binary's schemas (measured: empty
            // `devmap_status` properties after `repo_path` was added).
            "tools": {"listChanged": true}
        },
        "serverInfo": server_info(),
        "instructions": instructions_for(tool_set)
    })
}

/// Whether the client's `initialize` params advertise MCP roots.
fn client_advertises_roots(params: Option<&Value>) -> bool {
    params
        .and_then(|p| p.get("capabilities"))
        .and_then(|c| c.get("roots"))
        .is_some()
}

/// Parse a `roots/list` result into filesystem paths.
///
/// URI forms `file:///…` are accepted; anything else is skipped with a note in
/// the returned skipped count so oversized or exotic schemes cannot be mistaken
/// for an empty workspace. Parsed paths are capped at [`crate::root_resolve::MAX_ROOTS`];
/// the overflow count is the number of otherwise-usable entries that did not fit.
pub fn parse_roots_list_result(result: &Value) -> (Vec<PathBuf>, usize, usize) {
    let Some(roots) = result.get("roots").and_then(Value::as_array) else {
        return (Vec::new(), 0, 0);
    };
    let mut paths = Vec::new();
    let mut skipped = 0usize;
    let mut overflow = 0usize;
    for root in roots {
        let Some(uri) = root.get("uri").and_then(Value::as_str) else {
            skipped += 1;
            continue;
        };
        match file_uri_to_path(uri) {
            Some(path) => {
                if paths.len() < MAX_ROOTS {
                    paths.push(path);
                } else {
                    overflow += 1;
                }
            }
            None => skipped += 1,
        }
    }
    (paths, skipped, overflow)
}

/// Id used for the first `roots/list` request this server sends after initialize.
/// Subsequent re-queries after `list_changed` use `devmap-roots-N`.
pub const ROOTS_LIST_REQUEST_ID: &str = "devmap-roots-1";

fn roots_list_response_seq(id: &Value) -> Option<u64> {
    let id = id.as_str()?;
    let rest = id.strip_prefix("devmap-roots-")?;
    rest.parse().ok()
}

/// Who answered. One copy, reached two ways.
///
/// `initialize` publishes it as `serverInfo`, and [`complete`] publishes it in
/// every result's `_meta`. Both are needed and neither is redundant: the modern
/// era has no `initialize` at all, and `DiscoverResult` carries no `serverInfo`
/// field, so `_meta` is the only place a client that never handshook can learn
/// which build produced its answers.
static SERVER_BUILD_ID: OnceLock<&'static str> = OnceLock::new();

/// Register the binary's build identifier so MCP `serverInfo` announces it.
pub fn set_build_id(id: &'static str) {
    let _ = SERVER_BUILD_ID.set(id);
}

fn server_info() -> Value {
    let mut info = json!({
        "name": "devmap",
        "title": "Dev Map code intelligence",
        "version": env!("CARGO_PKG_VERSION")
    });
    if let Some(build_id) = SERVER_BUILD_ID.get() {
        if let Some(obj) = info.as_object_mut() {
            obj.insert("buildId".to_string(), json!(build_id));
        }
    }
    info
}

/// How long a client may cache `tools/list` and `server/discover`.
///
/// Five minutes is a bound, not a freshness claim. This server advertises
/// `listChanged: true` and emits `notifications/tools/list_changed` after
/// `initialized` so a host that cached a previous binary's schemas refetches
/// on connect. The TTL covers hosts that ignore the notification.
pub const CACHE_TTL_MS: u64 = 5 * 60 * 1000;

/// Invalidate a host's cached `tools/list`.
///
/// Cursor caches tool schemas across binary upgrades. Emitting this after
/// `initialized` is what makes `listChanged: true` honest rather than a
/// capability that never fires.
pub fn tools_list_changed_notification() -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "notifications/tools/list_changed"
    })
}

/// The `server/discover` payload.
///
/// The modern era's replacement for `initialize`: a client probes what this
/// server speaks without opening a session. `supportedVersions` lists only the
/// modern revisions, because those are the ones a caller selecting from this
/// list can then state in `_meta` — listing the handshake revisions would
/// advertise a negotiation that does not happen through this method.
///
/// Answered on stdio as well as over HTTP, and deliberately: the stdio binding
/// tells a client that supports both eras to probe with `server/discover`
/// *before any other request*, so refusing it there would make this server look
/// legacy to every modern client that followed the specification.
fn discover_result(tool_set: ToolSet) -> Value {
    json!({
        "supportedVersions": MODERN_PROTOCOL_VERSIONS,
        "capabilities": {"tools": {"listChanged": true}},
        "instructions": instructions_for(tool_set),
        // Required fields: `DiscoverResult` extends `CacheableResult`. Whether a
        // given client reads them is a property of that client's revision, not a
        // reason to omit them.
        "ttlMs": CACHE_TTL_MS,
        "cacheScope": "private"
    })
}

fn format_prompt_tool(def: &ToolDef) -> String {
    if def.blurb.is_empty() {
        def.name.to_string()
    } else {
        format!("{} ({})", def.name, def.blurb)
    }
}

/// Guidance handed to the model on connect. Assembled programmatically from
/// [`TOOLS`] so every served tool appears automatically without manual lists,
/// and bounded by a unit-tested token budget because hosts inject
/// `instructions` into every session prompt whether or not a tool is called.
fn instructions_all() -> &'static str {
    static INSTRUCTIONS_ALL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    INSTRUCTIONS_ALL
        .get_or_init(|| {
            let mut out = String::from(
                "DevMap queries a local code index. Pass absolute repo_path on \
every call and check repository.root (Cursor shares one process across tabs).\n\
Tools:\n",
            );
            for (category, label) in ToolCategory::PROMPT_ORDER {
                let items: Vec<String> = TOOLS
                    .iter()
                    .filter(|t| t.category == *category)
                    .map(format_prompt_tool)
                    .collect();
                if !items.is_empty() {
                    out.push_str("- ");
                    out.push_str(label);
                    out.push_str(": ");
                    out.push_str(&items.join(", "));
                    out.push_str(".\n");
                }
            }
            out.push_str(
                "Check truncated and walk_incomplete before reading empty results as absence; \
if empty or missing, inspect devmap_status and read source files directly.",
            );
            out
        })
        .as_str()
}

/// Shorter connect-time guidance for `DEVMAP_MCP_TOOLS=core`: which tool answers
/// which question. A unit test holds it to every core tool and to its byte
/// budget, so a tool added to the profile has to be given a question here.
const INSTRUCTIONS_CORE: &str =
    "DevMap answers code questions from a local index. grep finds text; \
these follow definitions and calls.\n\
- What breaks if I change X? devmap_impact. Which tests? devmap_affected_tests.\n\
- What is X, who uses it? devmap_explore. Name only: devmap_search. Call path: devmap_trace.\n\
- How does Y work? devmap_ask_evidence. Layout: devmap_architecture.\n\
- Unused, copied or unhealthy code? devmap_dead_symbols, devmap_clones, devmap_diagnostics.\n\
Pass absolute repo_path when several repositories are open; verify repository.root. Check \
truncated and walk_incomplete before reading an empty result as absence; if empty or missing, \
inspect devmap_status and read source files directly.";

fn instructions_for(tool_set: ToolSet) -> &'static str {
    match tool_set {
        ToolSet::All => instructions_all(),
        ToolSet::Core => INSTRUCTIONS_CORE,
    }
}

/// Run one JSON-RPC method against the store.
///
/// `Ok(None)` means the method was a notification that this server accepts and
/// deliberately does not answer.
async fn call_tool(
    store: &Arc<StoreSlot>,
    params: Option<Value>,
    cancel: devmap_query::Cancel,
) -> Result<Value, RpcError> {
    let params =
        params.ok_or_else(|| RpcError::new(codes::INVALID_PARAMS, "tools/call requires params"))?;
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::new(codes::INVALID_PARAMS, "tools/call requires a string 'name'"))?
        .to_string();
    // A tool that exists in the full surface (`TOOLS`) but is omitted in
    // `ToolSet::Core` is reported as an in-band tool error (`isError: true`)
    // naming the matching `devmap` CLI subcommand so the model can recover on
    // the next turn. Truly unknown tool names fall through to `to_ipc_command`
    // and still return JSON-RPC -32602 (`INVALID_PARAMS`).
    let is_exp_context_pack =
        name == EXP_CONTEXT_PACK_TOOL.0 && devmap_query::is_context_pack_enabled();
    if !is_exp_context_pack && !store.tool_set().serves(&name) {
        if let Some(cli_command) = cli_command_for_tool(&name) {
            return Ok(tool_error(format!(
                "tool '{name}' is not served by this server because it is running in core mode \
(DEVMAP_MCP_TOOLS=core). Run `{cli_command}` via the `devmap` CLI instead, or launch \
`devmap mcp --tools all` (`DEVMAP_MCP_TOOLS=all`) to expose all MCP tools."
            )));
        }
    }

    let started = Instant::now();
    let args = params.get("arguments").cloned();
    // The host session this server was spawned for; `None` where the host does
    // not identify one (Cursor shares one server across tabs).
    let session_id = crate::session_log::host_session_id();
    // First, before any store is resolved or opened: a replaced binary's answer
    // is wrong whichever repository it is about. A tool error, not a protocol
    // one, because the model is who has to act on it.
    if let Some(reason) = store.binary_replaced() {
        return Ok(tool_error(reason));
    }
    let repo_path = match repo_scope_from_args(args.as_ref()) {
        Ok(repo_path) => repo_path,
        Err(reason) => {
            crate::session_log::append_query(
                &PathBuf::new(),
                session_id,
                &name,
                args.as_ref(),
                None,
                Some(&reason),
                started.elapsed().as_millis() as u64,
            );
            return Ok(tool_error(reason));
        }
    };
    let log_err = |db_path: &Path, message: &str| {
        crate::session_log::append_query(
            db_path,
            session_id,
            &name,
            args.as_ref(),
            None,
            Some(message),
            started.elapsed().as_millis() as u64,
        );
    };

    // Argument *value* faults are reported as tool errors, not JSON-RPC errors:
    // the agent that sent them is the one that must correct them, and a tool
    // error reaches the model while a protocol error reaches only the client
    // runtime. Faults in the *request* — an unknown tool, arguments that are not
    // an object — go the other way, for the same reason read in reverse: the
    // model cannot fix them and the runtime can. The classification is made
    // where the fault is raised; this is only the routing.
    let command = match to_ipc_command(&name, params.get("arguments")) {
        Ok(command) => command,
        Err(err) if err.is_tool_input_fault() => {
            log_err(&PathBuf::new(), err.message());
            return Ok(tool_error(err.message()));
        }
        Err(err) => return Err(err),
    };

    let request = IpcRequest {
        version: PROTOCOL_VERSION,
        command,
    };
    if let Err(reason) = validate_request(&request) {
        log_err(&PathBuf::new(), &reason);
        return Ok(tool_error(reason));
    }
    // Before any store is opened: a pinned server that was not asked to read
    // other repositories refuses, as an error naming the flag — never as an
    // empty answer.
    let target_kind = if crate::workspace_tools::is_workspace_command(&request.command) {
        if let Some(reason) = store.workspace_tools_refusal() {
            log_err(&PathBuf::new(), &reason);
            return Ok(tool_error(reason));
        }
        TargetKind::WorkspaceRegistry
    } else {
        TargetKind::RepositoryStore
    };

    // The engine is synchronous and holds a mutex; running it on the runtime
    // thread would stall every other connection task for the duration. The
    // cancel flag is what actually stops the work when the timeout fires —
    // dropping a blocking task's handle only detaches it.
    // Resolved here, after validation and per call: the index may be built
    // by the daemon while this server is already running, so a missing store is
    // a retryable condition rather than a permanent one.
    // `repo_path` is honoured before the slot's MCP-root resolve, and a miss
    // is a tool error naming that path — never a fallback to another repository.
    let target = match store
        .checkout_for_call(
            repo_path.as_deref(),
            target_kind,
            CALL_TIMEOUT.saturating_sub(started.elapsed()),
            &cancel,
        )
        .await
    {
        Ok(opened) => opened,
        Err(reason) => {
            log_err(&PathBuf::new(), &reason);
            return Ok(tool_error(reason));
        }
    };
    let attribution = target.attribution().clone();
    let db_path = attribution.store.clone();
    let log_path = attribution.session_log_anchor();
    let candidates = store.candidate_roots();
    let workspace_candidates = store.workspace_candidate_roots();

    // The flag is the caller's: a stdio session holds a second handle so a
    // `notifications/cancelled` can trip it while this call is still running.
    // Dropping a blocking task's handle only detaches it; the flag is the only
    // thing that actually stops the traversal.
    let attr_root = attribution.root.clone();
    let lane_root = attr_root.clone();
    let mut outcome = run_dispatch(
        target,
        store.lanes.clone(),
        store.full_answers,
        request,
        &cancel,
        CALL_TIMEOUT.saturating_sub(started.elapsed()),
    )
    .await;

    // The one seam every tool call passes through. A query that reports
    // `SQLITE_CORRUPT` on a cached connection is never answered from that
    // connection again: the entry is evicted, the file reopened once, and the
    // call retried. A handle can see damaged pages that the file no longer has
    // (the 2026-11-09 "database disk image is malformed" answers came from such
    // a handle); a file that is damaged says so a second time, and the call then
    // fails naming the store and the next step rather than quoting SQLite alone.
    outcome = match outcome {
        Ok(Ok(Err(first))) if Store::is_database_corrupt(&first) => {
            if let Some(db_path) = &db_path {
                recover_from_damage(
                    store,
                    first,
                    db_path,
                    attr_root,
                    (&name, params.get("arguments")),
                    &cancel,
                    started,
                )
                .await
            } else {
                Ok(Ok(Err(first)))
            }
        }
        Ok(Ok(Err(first))) if is_store_mutex_poisoned(&first) => {
            if let Some(db_path) = &db_path {
                recover_from_poison(
                    store,
                    first,
                    db_path,
                    attr_root,
                    (&name, params.get("arguments")),
                    &cancel,
                    started,
                )
                .await
            } else {
                Ok(Ok(Err(first)))
            }
        }
        Ok(Ok(Err(first))) if is_lane_mutex_poisoned(&first) => {
            if let Some(db_path) = &db_path {
                recover_from_lane_poison(
                    store,
                    first,
                    db_path,
                    attr_root,
                    (&name, params.get("arguments")),
                    &cancel,
                    started,
                )
                .await
            } else {
                Ok(Ok(Err(first)))
            }
        }
        other => other,
    };

    let latency_ms = || started.elapsed().as_millis() as u64;
    match outcome {
        Ok(Ok(Ok(DispatchPayload {
            value,
            store_health,
        }))) => {
            crate::session_log::append_query(
                &log_path,
                session_id,
                &name,
                args.as_ref(),
                Some(&value),
                None,
                latency_ms(),
            );
            let explicit_budget_tokens = args
                .as_ref()
                .and_then(|v| v.get("budget"))
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok());
            Ok(tool_success_with_workspaces(
                &name,
                value,
                &attribution,
                &candidates,
                &workspace_candidates,
                repo_path.is_some(),
                store.tool_set(),
                store_health,
                explicit_budget_tokens,
            ))
        }
        Ok(Ok(Err(err))) => {
            let message = err.to_string();
            crate::session_log::append_query(
                &log_path,
                session_id,
                &name,
                args.as_ref(),
                None,
                Some(&message),
                latency_ms(),
            );
            Ok(tool_error(message))
        }
        Ok(Err(join)) => {
            if join.is_panic() {
                if let Some(db_path) = &db_path {
                    store.evict_cached(db_path);
                }
                // The lane was cached before the task ran, and the panic may
                // have unwound through one of its locks. Drop it with the
                // store, so the next call opens a lane no panic has touched.
                store.lanes.evict(&lane_root);
            }
            Err(RpcError::new(
                codes::INTERNAL_ERROR,
                format!("tool task failed: {join}"),
            ))
        }
        Err(_) => {
            cancel.cancel();
            let message = format!(
                "tool '{name}' exceeded its {}s budget and was cancelled; no partial answer is \
being reported because a partial traversal cannot be distinguished from a complete one",
                CALL_TIMEOUT.as_secs()
            );
            crate::session_log::append_query(
                &log_path,
                session_id,
                &name,
                args.as_ref(),
                None,
                Some(&message),
                latency_ms(),
            );
            Ok(tool_error(message))
        }
    }
}

/// Damage reported by a file of a stacked lane, naming the file that failed and
/// the remedy that applies to it. Carried as an error context so
/// [`Store::is_database_corrupt`] still sees the SQLite error beneath it.
#[derive(Debug)]
struct LaneDamage {
    file: PathBuf,
    remedy: &'static str,
}

impl std::fmt::Display for LaneDamage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the stacked lane file {} reported SQLITE_CORRUPT. No answer is given, because a read \
that failed is not a statement that nothing was found. {}",
            self.file.display(),
            self.remedy
        )
    }
}

/// Name the lane file behind a corrupt error.
///
/// A lane has two SQLite files. The delta tags its own failures where they
/// happen ([`devmap_store::DeltaDamaged`], added by every `DeltaStore` entry
/// point, the open included), so a corrupt error carrying that tag is the
/// delta's and anything else is the shared base snapshot's. Nothing is probed:
/// a probe that happened not to read the damaged page would blame the wrong
/// file.
fn name_lane_damage(attr_root: &Path, error: anyhow::Error) -> anyhow::Error {
    if !Store::is_database_corrupt(&error) {
        return error;
    }
    let damage = match error.downcast_ref::<devmap_store::DeltaDamaged>() {
        Some(delta) => LaneDamage {
            file: delta.path.clone(),
            remedy: "Remove that file and run `devmap seed --sync-delta` (or \
`devmap build --manifest`) in this worktree.",
        },
        None => LaneDamage {
            file: devmap_extract::paths::stack_lease_path(attr_root)
                .parent()
                .map(|state| state.join("stack").join("base.sqlite"))
                .unwrap_or_default(),
            remedy: "Run `devmap seed --stacked --from <donor checkout>` in this worktree to \
replace the lane's base snapshot.",
        },
    };
    error.context(damage)
}

/// An opened store that is not yet cached.
struct Candidate {
    key: PathBuf,
    store: Arc<Store>,
    identity: StoreFileIdentity,
}

/// What became of the cached entry a corrupt query used.
enum Eviction {
    /// This slot opened it and has dropped it.
    Dropped,
    /// The caller handed it in; it stays, and is reported on.
    CallerOwned,
    /// Nothing was cached under the path any more (an idle sweep, or a
    /// concurrent call, got there first).
    NotCached,
}

/// A query reported `SQLITE_CORRUPT`. Decide whether the connection or the file
/// is at fault, and answer or explain accordingly.
///
/// * A lane (stacked) answer does not read the cached connection at all, so no
///   entry is evicted and nothing is retried; the error names the lane file.
/// * A store the caller handed in is reported on, not reopened.
/// * Otherwise the entry is evicted, the same path reopened once and the call
///   retried. The path is the failed attempt's own, never re-resolved, so the
///   retry cannot answer from a different repository while naming the first.
/// * Damage met only in the full-text index leaves the cached handle in place
///   (it still answers every other tool); see [`recover_from_full_text_damage`].
/// * A second corrupt answer is remembered against the file's state, taken
///   before the reopen and checked again after the failure, so the next call is
///   refused with a stat and no open until the file changes or the verdict
///   expires.
async fn recover_from_damage(
    slot: &StoreSlot,
    first: anyhow::Error,
    db_path: &Path,
    attr_root: PathBuf,
    (tool, arguments): (&str, Option<&Value>),
    cancel: &devmap_query::Cancel,
    started: Instant,
) -> DispatchOutcome {
    let report = |message: String| -> DispatchOutcome { Ok(Ok(Err(anyhow::anyhow!(message)))) };
    if let Some(lane) = first.downcast_ref::<LaneDamage>() {
        return report(format!("{lane} (raw: {first:#})"));
    }
    let stamp_before = StoreSlot::damage_stamp(db_path);
    if Store::is_full_text_damage(&first) {
        return recover_from_full_text_damage(
            slot,
            first,
            db_path,
            attr_root,
            (tool, arguments),
            cancel,
            started,
            stamp_before,
        )
        .await;
    }
    match slot.evict_cached(db_path) {
        Eviction::CallerOwned => {
            return report(corrupt_store_message(
                db_path,
                &first,
                CorruptContext::CallerOwned,
            ));
        }
        Eviction::Dropped | Eviction::NotCached => {}
    }
    let engine = match slot
        .checkout_reopen(
            db_path,
            CALL_TIMEOUT.saturating_sub(started.elapsed()),
            cancel,
        )
        .await
    {
        Ok(engine) => engine,
        // Keep the first failure in the answer: the reopen failing says the
        // file is unreadable now, not what this call first saw.
        Err(reason) => {
            return report(format!(
                "{reason} (the first failure on this call was: {first:#})"
            ));
        }
    };
    let command = match to_ipc_command(tool, arguments) {
        Ok(command) => command,
        Err(err) => return report(err.message().to_string()),
    };
    let again = run_dispatch(
        CheckedOutTarget::Store(
            engine,
            RepositoryRef {
                root: attr_root,
                store: Some(db_path.to_path_buf()),
                resolved_from: "recovery",
            },
        ),
        slot.lanes.clone(),
        slot.full_answers,
        IpcRequest {
            version: PROTOCOL_VERSION,
            command,
        },
        cancel,
        CALL_TIMEOUT.saturating_sub(started.elapsed()),
    )
    .await;
    match again {
        Ok(Ok(Err(second))) if Store::is_database_corrupt(&second) => {
            if let Some(lane) = second.downcast_ref::<LaneDamage>() {
                return report(format!("{lane} (raw: {second:#})"));
            }
            slot.evict_cached(db_path);
            // The whole chain, not the outermost message: the cause is what the
            // next refusal quotes.
            let cause = format!("{second:#}");
            slot.remember_damage(db_path, DamageKind::File, stamp_before, &cause);
            report(format!(
                "{} (the first failure on this call was: {first:#})",
                corrupt_store_message(db_path, &cause, CorruptContext::Reopened)
            ))
        }
        other => other,
    }
}

/// A query met a stacked lane whose derived-cache mutex an earlier panic
/// poisoned (another call unwound mid-merge while this one was in flight; a
/// lane already poisoned when the call starts is evicted at lookup instead).
///
/// The poison belongs to that one in-memory `StackedStore`. The base store's
/// cached connection is healthy and stays cached; only the lane is dropped, a
/// fresh one is opened by the retry, and the query runs once more. Whatever
/// that second attempt returns is the answer: a panic that is deterministic
/// for this input panics again, and that failure is reported, not retried.
async fn recover_from_lane_poison(
    slot: &StoreSlot,
    first: anyhow::Error,
    db_path: &Path,
    attr_root: PathBuf,
    (tool, arguments): (&str, Option<&Value>),
    cancel: &devmap_query::Cancel,
    started: Instant,
) -> DispatchOutcome {
    slot.lanes.evict(&attr_root);
    let engine = match slot
        .cache_checkout(
            db_path,
            CALL_TIMEOUT.saturating_sub(started.elapsed()),
            cancel,
        )
        .await
    {
        Ok(engine) => engine,
        Err(reason) => {
            return Ok(Ok(Err(anyhow::anyhow!(
                "{reason} (the first failure on this call was: {first:#})"
            ))));
        }
    };
    let command = match to_ipc_command(tool, arguments) {
        Ok(command) => command,
        Err(err) => return Ok(Ok(Err(anyhow::anyhow!(err.message().to_string())))),
    };
    run_dispatch(
        CheckedOutTarget::Store(
            engine,
            RepositoryRef {
                root: attr_root,
                store: Some(db_path.to_path_buf()),
                resolved_from: "recovery",
            },
        ),
        slot.lanes.clone(),
        slot.full_answers,
        IpcRequest {
            version: PROTOCOL_VERSION,
            command,
        },
        cancel,
        CALL_TIMEOUT.saturating_sub(started.elapsed()),
    )
    .await
}

fn is_store_mutex_poisoned(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.to_string().contains("store mutex poisoned"))
}

/// A query met a poisoned SQLite connection mutex on a cached store handle.
///
/// Unlike on-disk corruption, mutex poison belongs solely to the in-memory
/// `Store` instance whose thread unwound while holding `conn`. Evict the
/// poisoned entry (unless caller-owned), reopen a fresh connection, and retry
/// the query once without recording `DamageMemory` against the file.
async fn recover_from_poison(
    slot: &StoreSlot,
    first: anyhow::Error,
    db_path: &Path,
    attr_root: PathBuf,
    (tool, arguments): (&str, Option<&Value>),
    cancel: &devmap_query::Cancel,
    started: Instant,
) -> DispatchOutcome {
    if matches!(slot.evict_cached(db_path), Eviction::CallerOwned) {
        return Ok(Ok(Err(first)));
    }
    let engine = match slot
        .checkout_reopen(
            db_path,
            CALL_TIMEOUT.saturating_sub(started.elapsed()),
            cancel,
        )
        .await
    {
        Ok(engine) => engine,
        Err(reason) => {
            return Ok(Ok(Err(anyhow::anyhow!(
                "{reason} (the first failure on this call was: {first:#})"
            ))));
        }
    };
    let command = match to_ipc_command(tool, arguments) {
        Ok(command) => command,
        Err(err) => return Ok(Ok(Err(anyhow::anyhow!(err.message().to_string())))),
    };
    run_dispatch(
        CheckedOutTarget::Store(
            engine,
            RepositoryRef {
                root: attr_root,
                store: Some(db_path.to_path_buf()),
                resolved_from: "recovery",
            },
        ),
        slot.lanes.clone(),
        slot.full_answers,
        IpcRequest {
            version: PROTOCOL_VERSION,
            command,
        },
        cancel,
        CALL_TIMEOUT.saturating_sub(started.elapsed()),
    )
    .await
}

/// What a search says when the full-text index is damaged.
fn full_text_damage_message(db_path: &Path, cause: &dyn std::fmt::Display) -> String {
    format!(
        "the full-text index of the devmap store at {} is damaged ({cause}). Search is \
refused; every other tool still answers from this store. Run `devmap repair --fts` in that \
repository to rebuild the index, which does not need a full rebuild. This refusal is \
remembered, so a repeated search is not read again: it clears when the file changes, or after \
{} seconds.",
        db_path.display(),
        DAMAGE_MEMORY_TTL.as_secs()
    )
}

/// `message`, with the failure the call first met kept beside the one that
/// replaced it.
fn with_first_failure(message: String, first: &anyhow::Error) -> String {
    format!("{message} (the first failure on this call was: {first:#})")
}

/// A query met damage in the full-text index.
///
/// The file as a whole is not lost: this connection still answers every
/// question that does not read the index, and a fresh open of such a file can
/// fail (the index's configuration is read when it connects), so the cached
/// handle is not evicted up front. A fresh handle is tried on the side; it
/// replaces the cached one only if it answers (the old handle was stale), and
/// otherwise the damage is remembered against the file's state so a repeated
/// search is refused without opening anything again.
#[allow(clippy::too_many_arguments)]
async fn recover_from_full_text_damage(
    slot: &StoreSlot,
    first: anyhow::Error,
    db_path: &Path,
    attr_root: PathBuf,
    (tool, arguments): (&str, Option<&Value>),
    cancel: &devmap_query::Cancel,
    started: Instant,
    stamp_before: Option<DamageStamp>,
) -> DispatchOutcome {
    let report = |message: String| -> DispatchOutcome { Ok(Ok(Err(anyhow::anyhow!(message)))) };
    let key = StoreSlot::damage_key(db_path);
    // A store handed in already open is reported on and left as it is.
    if slot.holds_caller_owned(db_path) {
        return report(full_text_damage_message(db_path, &format!("{first:#}")));
    }
    if let Some(cause) = slot.known_damage(&key, DamageKind::FullText) {
        return report(full_text_damage_message(db_path, &cause));
    }
    let remember = |cause: &str| {
        slot.remember_damage(db_path, DamageKind::FullText, stamp_before, cause);
    };
    let candidate = match slot.open_candidate(db_path) {
        Ok(candidate) => candidate,
        // The index is not all that is damaged: the fresh open met damage the
        // index does not account for, so this is damage to the file.
        Err(failure) if failure.corrupt => {
            slot.evict_cached(db_path);
            slot.remember_damage(db_path, DamageKind::File, stamp_before, &failure.raw);
            return report(with_first_failure(failure.message, &first));
        }
        Err(failure) => return report(with_first_failure(failure.message, &first)),
    };
    let command = match to_ipc_command(tool, arguments) {
        Ok(command) => command,
        Err(err) => return report(err.message().to_string()),
    };
    let again = run_dispatch(
        CheckedOutTarget::Store(
            StoreLease::detached(Arc::clone(&candidate.store)),
            RepositoryRef {
                root: attr_root,
                store: Some(db_path.to_path_buf()),
                resolved_from: "recovery",
            },
        ),
        slot.lanes.clone(),
        slot.full_answers,
        IpcRequest {
            version: PROTOCOL_VERSION,
            command,
        },
        cancel,
        CALL_TIMEOUT.saturating_sub(started.elapsed()),
    )
    .await;
    match again {
        Ok(Ok(Ok(value))) => {
            slot.adopt(candidate);
            Ok(Ok(Ok(value)))
        }
        Ok(Ok(Err(second))) if Store::is_full_text_damage(&second) => {
            let cause = format!("{second:#}");
            remember(&cause);
            report(with_first_failure(
                full_text_damage_message(db_path, &cause),
                &first,
            ))
        }
        // Corrupt, and not in the index: the first attempt's verdict that only
        // the index was damaged was wrong, and the fresh handle says the file is.
        Ok(Ok(Err(second))) if Store::is_database_corrupt(&second) => {
            slot.evict_cached(db_path);
            let cause = format!("{second:#}");
            slot.remember_damage(db_path, DamageKind::File, stamp_before, &cause);
            report(with_first_failure(
                corrupt_store_message(db_path, &cause, CorruptContext::Reopened),
                &first,
            ))
        }
        other => other,
    }
}

/// Fallback index health derived from the checked-out store for tools whose
/// underlying query struct does not carry `index_state`.
#[derive(Debug, Clone)]
struct StoreHealthVerdict {
    index_state: devmap_store::IndexState,
    recovery_action: Option<devmap_store::RecoveryAction>,
}

/// Output of a blocking dispatch task: the JSON payload plus an optional
/// store-derived health verdict for non-verdict tools.
#[derive(Debug)]
struct DispatchPayload {
    value: Value,
    store_health: Option<StoreHealthVerdict>,
}

/// What one engine run yields: the timeout, the task, then the query itself.
type DispatchOutcome = Result<
    Result<anyhow::Result<DispatchPayload>, tokio::task::JoinError>,
    tokio::time::error::Elapsed,
>;

/// Commands that run graph-ranking queries over the call graph.
///
/// Running these on Tokio's general blocking pool spreads large transient
/// allocations across multiple worker threads; on glibc each worker retains
/// its own malloc arena (~1.1 GiB per thread). Routing them onto one dedicated
/// single-thread blocking executor keeps allocations on a single arena and
/// keeps lightweight MCP calls from queueing behind them.
fn is_heavy_command(command: &IpcCommand) -> bool {
    matches!(
        command,
        IpcCommand::Ask { .. } | IpcCommand::AskEvidence { .. }
    )
}

/// Dedicated single-thread blocking runtime for heavy semantic/ask MCP calls.
fn heavy_blocking_runtime() -> Option<&'static tokio::runtime::Runtime> {
    static RUNTIME: std::sync::OnceLock<Option<tokio::runtime::Runtime>> =
        std::sync::OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_current_thread()
                .max_blocking_threads(1)
                .thread_keep_alive(Duration::from_secs(3600))
                .thread_name("devmap-mcp-heavy")
                .build()
                .ok()
        })
        .as_ref()
}

/// Run one request on the blocking pool under `budget`.
///
/// The cancel flag is what stops the traversal when the budget runs out;
/// dropping a blocking task's handle only detaches it.
async fn run_dispatch(
    target: CheckedOutTarget,
    lanes: LaneCache,
    full_answers: bool,
    mut request: IpcRequest,
    cancel: &devmap_query::Cancel,
    budget: Duration,
) -> DispatchOutcome {
    let worker_cancel = cancel.clone();
    let unapplied = crate::protocol::UnappliedEdits::default();
    let heavy = is_heavy_command(&request.command);
    let shape = if full_answers {
        AnswerShape::Full
    } else {
        AnswerShape::of(&mut request.command)
    };
    let task = move || {
        // The lease (when store-backed) moves into the worker so it returns to
        // the pool when the blocking task finishes, including on panic unwind.
        let target = target;
        dispatch_with_stacked_overlay(&target, &lanes, request, shape, &worker_cancel, &unapplied)
    };
    let handle = if heavy {
        if let Some(rt) = heavy_blocking_runtime() {
            rt.spawn_blocking(task)
        } else {
            tokio::task::spawn_blocking(task)
        }
    } else {
        tokio::task::spawn_blocking(task)
    };
    tokio::time::timeout(budget, handle).await
}

/// Stamp `value` with the target's index health and give it its MCP shape.
///
/// The stamp comes first because the shape drops an inner envelope's health
/// only where it repeats the outer one. `tool_success` stamps again from the
/// same verdict, which changes nothing that is already there.
fn shaped_payload(
    target: &CheckedOutTarget,
    store: &Store,
    stacked: Option<&devmap_query::stacked::StackedStore>,
    mut value: Value,
    shape: AnswerShape,
    cancel: &devmap_query::Cancel,
) -> anyhow::Result<DispatchPayload> {
    let store_health = derive_store_fallback_health(target, &value);
    devmap_query::contract::stamp_json_index_health(
        &mut value,
        &target.attribution().root,
        store_health
            .clone()
            .map(|v| (v.index_state, v.recovery_action)),
    );
    crate::mcp_answer::shape(&mut value, shape, store, stacked, cancel)?;
    Ok(DispatchPayload {
        value,
        store_health,
    })
}

fn dispatch_with_stacked_overlay(
    target: &CheckedOutTarget,
    lanes: &LaneCache,
    request: IpcRequest,
    shape: AnswerShape,
    cancel: &devmap_query::Cancel,
    unapplied: &crate::protocol::UnappliedEdits,
) -> anyhow::Result<DispatchPayload> {
    let unshaped = |value| DispatchPayload {
        value,
        store_health: None,
    };
    let is_status = matches!(request.command, IpcCommand::Status { .. });
    match target {
        CheckedOutTarget::WorkspaceOnly(attr) => {
            crate::workspace_tools::answer(&attr.root, &request.command, cancel).map(unshaped)
        }
        CheckedOutTarget::Store(engine, attr) => {
            // The lane opens its own base and delta, never the cached `engine`, and the
            // open reads both files: damage met there (a corrupt delta fails the open)
            // is attributed like damage met later, so the open is inside the naming.
            // Answered from the call's own repository, before any lane: a lane's base
            // store belongs to another worktree, and the registry is this one's.
            if crate::workspace_tools::is_workspace_command(&request.command) {
                return crate::workspace_tools::answer(&attr.root, &request.command, cancel)
                    .map(unshaped);
            }
            let attr_root = &attr.root;
            let Some(store_path) = attr.store.as_deref() else {
                anyhow::bail!(
                    "internal error: store-backed dispatch for {} has no store path",
                    attr_root.display()
                );
            };
            let stacked = match lanes.open_for_call(attr_root) {
                Ok(Some(stacked)) => stacked,
                Ok(None) => {
                    if store_path.file_name().and_then(|name| name.to_str()) == Some("base.sqlite")
                    {
                        anyhow::bail!(
                            "resolved stacked base snapshot {} for repository {}, but no stacked worktree \
                             lease was found under {}; refusing to serve base.sqlite without the worktree \
                             delta overlay. Run `devmap seed --stacked` or `devmap build --manifest` in {} \
                             to repair it.",
                            store_path.display(),
                            attr_root.display(),
                            attr_root.display(),
                            attr_root.display(),
                        );
                    }
                    let value = dispatch(engine, request, cancel, unapplied)?;
                    if is_status {
                        return Ok(unshaped(value));
                    }
                    return shaped_payload(target, engine, None, value, shape, cancel);
                }
                Err(error) => {
                    if is_lane_evictable_error(&error) {
                        lanes.evict(attr_root);
                    }
                    return Err(name_lane_damage(attr_root, error));
                }
            };
            lane_answer(&stacked, request, cancel, unapplied)
                .and_then(|value| {
                    if is_status {
                        return Ok(unshaped(value));
                    }
                    let base = stacked.base_store();
                    shaped_payload(target, base, Some(&stacked), value, shape, cancel)
                })
                .map_err(|error| {
                    if is_lane_evictable_error(&error) {
                        lanes.evict(attr_root);
                    }
                    name_lane_damage(attr_root, error)
                })
        }
    }
}

fn lane_answer(
    stacked: &devmap_query::stacked::StackedStore,
    request: IpcRequest,
    cancel: &devmap_query::Cancel,
    unapplied: &crate::protocol::UnappliedEdits,
) -> anyhow::Result<Value> {
    let st = stacked.status()?;
    let is_status = matches!(request.command, IpcCommand::Status { .. });
    // The engine merges the delta itself (`keyword_page` for search, the merged
    // edge index for every traversal), so no answer is patched afterwards.
    let mut value = dispatch_with_stacked(
        stacked.base_store(),
        Some(stacked),
        request,
        cancel,
        unapplied,
    )?;
    if is_status {
        if let Some(obj) = value.as_object_mut() {
            obj.insert("stacked".into(), serde_json::to_value(&st)?);
            let delta_pending = st.dirty_files.saturating_add(st.tombstoned_files);
            if delta_pending > 0 {
                let base_pending = obj
                    .get("pending_count")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                obj.insert(
                    "pending_count".into(),
                    json!(base_pending.saturating_add(delta_pending as u64)),
                );
            }
        }
        return Ok(value);
    }

    // One owner for what a lane answer may be missing, shared with the CLI.
    stacked.attach_incompleteness(&mut value)?;
    Ok(value)
}

/// Explicit fallback mapping from a full-surface MCP tool name to a served
/// [`ToolSet::Core`] equivalent.
fn core_tool_equivalent(name: &str) -> Option<&'static str> {
    match name {
        "devmap_ask" => Some("devmap_ask_evidence"),
        _ => None,
    }
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Rewrite any unserved `devmap_*` MCP tool names mentioned in `message` to
/// their served core equivalent or manifest CLI fallback command.
///
/// Scans on ASCII identifier boundaries so served names that share a prefix
/// with an unserved tool (for example `devmap_ask_evidence` vs `devmap_ask`)
/// and non-manifest `devmap_*` identifiers are left untouched.
fn rewrite_recovery_message(message: &str, tool_set: ToolSet) -> String {
    let bytes = message.as_bytes();
    let mut out = String::with_capacity(message.len());
    let mut i = 0;

    while i < bytes.len() {
        let at_boundary = i == 0 || !is_ident_byte(bytes[i - 1]);
        if at_boundary && message[i..].starts_with("devmap_") {
            let mut end = i + "devmap_".len();
            while end < bytes.len() && is_ident_byte(bytes[end]) {
                end += 1;
            }
            let token = &message[i..end];
            if tool_set.serves(token) {
                out.push_str(token);
            } else if let Some(mapped) =
                core_tool_equivalent(token).filter(|eq| tool_set.serves(eq))
            {
                out.push_str(mapped);
            } else if let Some(cli) = cli_command_for_tool(token) {
                let already_backticked =
                    i > 0 && bytes[i - 1] == b'`' && end < bytes.len() && bytes[end] == b'`';
                if already_backticked {
                    out.push_str(&cli);
                } else {
                    out.push('`');
                    out.push_str(&cli);
                    out.push('`');
                }
            } else {
                out.push_str(token);
            }
            i = end;
        } else {
            let ch = message[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }

    out
}

/// Normalize a single `RecoveryHint` JSON object against the active [`ToolSet`].
fn normalize_recovery_object(recovery: &mut serde_json::Map<String, Value>, tool_set: ToolSet) {
    // Only touch objects that match the `RecoveryHint` contract (`kind` + `message`).
    let is_recovery_hint = recovery.get("kind").and_then(Value::as_str).is_some()
        && recovery.get("message").and_then(Value::as_str).is_some();
    if !is_recovery_hint {
        return;
    }

    let mut cleared_cli_fallback: Option<String> = None;
    if let Some(next_tool) = recovery
        .get("next_tool")
        .and_then(Value::as_str)
        .map(str::to_owned)
    {
        if !tool_set.serves(&next_tool) {
            if let Some(mapped) = core_tool_equivalent(&next_tool).filter(|eq| tool_set.serves(eq))
            {
                recovery.insert("next_tool".into(), Value::String(mapped.to_string()));
            } else {
                recovery.remove("next_tool");
                cleared_cli_fallback = cli_command_for_tool(&next_tool);
            }
        }
    }

    if let Some(Value::String(msg)) = recovery.get_mut("message") {
        let mut rewritten = rewrite_recovery_message(msg, tool_set);
        if let Some(cli) = cleared_cli_fallback {
            if !rewritten.contains(&cli) {
                if !rewritten.is_empty() && !rewritten.ends_with(['.', '!', '?']) {
                    rewritten.push('.');
                }
                if !rewritten.is_empty() {
                    rewritten.push(' ');
                }
                rewritten.push_str(&format!("Run `{cli}` via the CLI."));
            }
        }
        *msg = rewritten;
    }
}

/// Recursively normalize top-level and nested `recovery` objects in a tool
/// response payload against the active [`ToolSet`].
fn normalize_recovery_hints(value: &mut Value, tool_set: ToolSet) {
    match value {
        Value::Object(map) => {
            if let Some(Value::Object(recovery)) = map.get_mut("recovery") {
                normalize_recovery_object(recovery, tool_set);
            }
            for (key, child) in map.iter_mut() {
                if key != "recovery" {
                    normalize_recovery_hints(child, tool_set);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                normalize_recovery_hints(item, tool_set);
            }
        }
        _ => {}
    }
}

/// A successful tool result.
///
/// The payload rides in `structuredContent` *and* as JSON text in `content`.
/// Both are required in practice: `structuredContent` is what a client parses,
/// and the text block is what a client that predates it — or one that only
/// forwards `content` to the model — actually shows. Sending only one of them
/// makes the answer invisible to half the clients in the field.
#[cfg(test)]
fn tool_success(
    name: &str,
    value: Value,
    attribution: &RepositoryRef,
    candidates: &[PathBuf],
    repo_path_provided: bool,
    tool_set: ToolSet,
) -> Value {
    tool_success_with_workspaces(
        name,
        value,
        attribution,
        candidates,
        &[],
        repo_path_provided,
        tool_set,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn tool_success_with_workspaces(
    name: &str,
    mut value: Value,
    attribution: &RepositoryRef,
    candidates: &[PathBuf],
    workspace_candidates: &[PathBuf],
    repo_path_provided: bool,
    tool_set: ToolSet,
    store_health: Option<StoreHealthVerdict>,
    explicit_budget_tokens: Option<u32>,
) -> Value {
    if let Some(object) = value.as_object_mut() {
        object.insert("repository".into(), attribution.to_json());
        if name == "devmap_status" {
            object.insert(
                "candidate_roots".into(),
                json!(candidates
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()),
            );
            if !workspace_candidates.is_empty() {
                object.insert(
                    "workspace_roots".into(),
                    json!(workspace_candidates
                        .iter()
                        .map(|path| path.display().to_string())
                        .collect::<Vec<_>>()),
                );
            }
            // Explicit repo_path is authoritative: the process may still know
            // about other stores, but this answer is not ambiguous.
            let ambiguous = !repo_path_provided && candidates.len() > 1;
            object.insert("ambiguous".into(), json!(ambiguous));
        }
    }
    // Synthesize top-level `index_state` and `recovery_action` for composite
    // and non-verdict tools before error promotion and outputSchema validation.
    synthesize_index_health(name, &mut value, attribution, store_health);
    // Normalize recovery hints against the active MCP profile before wire
    // budgeting and outputSchema validation so `content[0].text` and
    // `structuredContent` stay identical and schema-valid.
    normalize_recovery_hints(&mut value, tool_set);
    // Fit a single canonical payload through the shared wire budgeter so
    // `content[0].text` and `structuredContent` are always identical. Default
    // MCP responses are capped at `DEFAULT_MCP_RESULT_BYTES` (64 KiB, ~16k
    // tokens), while explicit `budget` arguments may raise the single-copy cap
    // up to `MAX_RESULT_BYTES / 2 - ENVELOPE_RESERVE_BYTES` so both wire copies
    // always stay inside the 8 MiB frame ceiling.
    // Decided before the budgeter takes ownership of `value`: trimming arrays
    // never removes `index_state`, so the verdict is the same either way.
    let is_error = value_has_error_index_state(&value);
    let wire_budget = MAX_RESULT_BYTES.saturating_sub(devmap_wire_budget::ENVELOPE_RESERVE_BYTES);
    let max_single_copy =
        (MAX_RESULT_BYTES / 2).saturating_sub(devmap_wire_budget::ENVELOPE_RESERVE_BYTES);
    let payload_limit = explicit_budget_tokens
        .map(|tokens| {
            (tokens as usize)
                .saturating_mul(devmap_query::BYTES_PER_TOKEN as usize)
                .max(devmap_wire_budget::DEFAULT_MCP_RESULT_BYTES)
                .min(max_single_copy)
        })
        .unwrap_or(devmap_wire_budget::DEFAULT_MCP_RESULT_BYTES);
    let budget_spec = tool_budget_spec(name);
    let fitted = match devmap_wire_budget::fit_for_tool_with_limit(
        budget_spec.as_ref(),
        true,
        value,
        wire_budget,
        payload_limit,
    ) {
        Ok(fitted) => fitted,
        Err(refusal) => return tool_error(refusal),
    };
    let structured = fitted.structured.unwrap_or(Value::Null);
    // Checked here, against the tool's own published `outputSchema`, because
    // declaring one makes conformance a MUST and a client is entitled to
    // validate. If this ever fails, the honest answer is the failure: a
    // validating client would reject the result anyway and the agent would be
    // left with a rejection and no reason, whereas this names the field.
    if let Some(violation) = structured_content_violation(name, &structured) {
        return tool_error(format!(
            "{name} produced a result that does not satisfy the outputSchema it publishes: \
{violation}. The answer is withheld rather than sent, because a client validating against the \
declared schema would reject it and could not say why. This is a server defect, not a bad \
argument — the call itself was well-formed."
        ));
    }
    let result = json!({
        "content": [{"type": "text", "text": fitted.text}],
        "structuredContent": structured,
        "isError": is_error
    });
    if let Some(refusal) = oversized_result_refusal(name, &result) {
        return tool_error(refusal);
    }
    result
}

/// Derive the store health verdict from the checked-out store for monotonic
/// merging at the MCP exit boundary.
///
/// Uses `Store::store_health()` (cached per generation and connection stamp)
/// so typed queries whose `StoreQueryEngine::exit` already probed store health
/// reuse the cached verdict without redundant SQLite probes, while raw JSON
/// builders cannot mask a stale, degraded, or unbuilt store by hardcoding
/// `"index_state": "ready"`.
fn derive_store_fallback_health(
    target: &CheckedOutTarget,
    value: &Value,
) -> Option<StoreHealthVerdict> {
    if !value.is_object() {
        return None;
    }
    let CheckedOutTarget::Store(engine, attr) = target else {
        return None;
    };
    let (index_state, recovery_action) =
        devmap_query::contract::derive_store_json_health(engine, &attr.root, value);
    Some(StoreHealthVerdict {
        index_state,
        recovery_action,
    })
}

/// Derive top-level index health from a `devmap_status` payload.
fn status_payload_index_health(
    object: &serde_json::Map<String, Value>,
    root: &Path,
) -> (
    devmap_store::IndexState,
    Option<devmap_store::RecoveryAction>,
) {
    if object.get("schema_outdated").and_then(Value::as_bool) == Some(true) {
        let found = object
            .get("schema_version")
            .and_then(Value::as_i64)
            .map(|v| v as i32);
        let expected = object
            .get("expected_schema_version")
            .and_then(Value::as_i64)
            .map(|v| v as i32);
        let recovery = match (found, expected) {
            (Some(f), Some(e)) if f > e => devmap_store::RecoveryAction::upgrade_devmap(f, e),
            (Some(f), Some(e)) => devmap_store::RecoveryAction::migrate_store(f, e),
            _ => devmap_store::RecoveryAction::for_repo_root(root),
        };
        return (devmap_store::IndexState::SchemaMismatch, Some(recovery));
    }
    if object.get("generation_id").is_none_or(Value::is_null) {
        return (
            devmap_store::IndexState::Unbuilt,
            Some(devmap_store::RecoveryAction::for_repo_root(root)),
        );
    }
    if object
        .get("degraded_reason")
        .and_then(Value::as_str)
        .is_some()
        || object.get("query_ready").and_then(Value::as_bool) == Some(false)
    {
        return (
            devmap_store::IndexState::Degraded,
            Some(devmap_store::RecoveryAction::for_repo_root(root)),
        );
    }
    if object.get("is_fresh").and_then(Value::as_bool) == Some(false)
        || object
            .get("source_freshness")
            .and_then(|sf| sf.get("fresh"))
            .and_then(Value::as_bool)
            == Some(false)
    {
        return (
            devmap_store::IndexState::Stale,
            Some(devmap_store::RecoveryAction::for_repo_root(root)),
        );
    }
    (devmap_store::IndexState::Ready, None)
}

/// Ensure every MCP tool response carries truthful top-level `index_state` and
/// (when non-ready) `recovery_action` before `value_has_error_index_state` runs.
///
/// Merges store health and payload health signals monotonically so a hardcoded
/// `"index_state": "ready"` can never mask a stale, degraded, unbuilt, or
/// schema-mismatched store.
fn synthesize_index_health(
    name: &str,
    value: &mut Value,
    attribution: &RepositoryRef,
    store_health: Option<StoreHealthVerdict>,
) {
    let Some(object) = value.as_object() else {
        return;
    };
    if name == "devmap_status" {
        if object.get("index_state").and_then(Value::as_str).is_some() {
            return;
        }
        let (state, recovery) = status_payload_index_health(object, &attribution.root);
        let recovery_value = recovery.and_then(|rec| serde_json::to_value(rec).ok());
        if let Some(object) = value.as_object_mut() {
            object.insert("index_state".into(), json!(state.as_str()));
            if !state.is_ready() {
                if let Some(rec) = recovery_value {
                    object.entry("recovery_action".to_string()).or_insert(rec);
                }
            }
        }
        return;
    }

    devmap_query::contract::stamp_json_index_health(
        value,
        &attribution.root,
        store_health.map(|v| (v.index_state, v.recovery_action)),
    );
}

/// Whether `value` (or any nested query envelope up to depth 4) carries an
/// `index_state` that requires MCP `isError: true` (`missing_store`, `unbuilt`,
/// or `schema_mismatch`).
fn value_has_error_index_state(value: &Value) -> bool {
    const MAX_DEPTH: usize = 4;

    fn walk(value: &Value, depth: usize) -> bool {
        match value {
            Value::Object(map) => {
                if map
                    .get("index_state")
                    .and_then(Value::as_str)
                    .is_some_and(|s| matches!(s, "missing_store" | "unbuilt" | "schema_mismatch"))
                {
                    return true;
                }
                if depth >= MAX_DEPTH {
                    return false;
                }
                map.values().any(|child| walk(child, depth + 1))
            }
            Value::Array(items) => {
                if depth >= MAX_DEPTH {
                    return false;
                }
                items.iter().any(|child| walk(child, depth + 1))
            }
            _ => false,
        }
    }

    walk(value, 0)
}

/// Why this result is too large to send, if it is.
///
/// Measured, not estimated: the frame is already built, so the number in the
/// refusal is the size of the thing that would have gone out rather than a
/// prediction. That matters because the message asks the caller to pick a
/// smaller budget, and a caller cannot scale down from a figure that was guessed.
///
/// Public for the same reason [`structured_content_violation`] is: the check the
/// server performs before emitting and the check a test asserts have to be one
/// function, or the guard and the behaviour drift.
pub fn oversized_result_refusal(tool: &str, result: &Value) -> Option<String> {
    let measured = match serde_json::to_vec(result) {
        Ok(bytes) => bytes.len(),
        // Unserializable is not "small enough". The result cannot be sent
        // either way, and reporting nothing here would let it reach the
        // transport to fail there with no attribution.
        Err(err) => {
            return Some(format!(
                "{tool} produced a result that could not be serialized at all ({err}), so its \
size could not be checked and it cannot be sent"
            ));
        }
    };
    if measured <= MAX_RESULT_BYTES {
        return None;
    }
    let budget_spec = tool_budget_spec(tool);
    Some(devmap_wire_budget::format_oversized_refusal(
        tool,
        budget_spec.as_ref(),
        measured,
        MAX_RESULT_BYTES,
    ))
}

/// A failed tool call.
///
/// `isError: true` with the reason in the text block, which is the shape that
/// reaches the model. The alternative — an empty success — is the defect this
/// repository keeps finding: it reads as "there is nothing", and the reader acts
/// on it.
fn tool_error(message: impl Into<String>) -> Value {
    json!({
        "content": [{"type": "text", "text": message.into()}],
        "isError": true
    })
}

fn rpc_error_frame(id: Option<Value>, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id.unwrap_or(Value::Null),
        "error": {"code": code, "message": message.into()}
    })
}

/// The same frame, carrying whatever recovery data the error was raised with.
///
/// Separate from [`rpc_error_frame`] only because most refusals have no `data`
/// to carry and an `Option` at every call site would obscure the ones that do.
/// The `data` member is omitted rather than written as `null` when there is
/// none: `null` is a value, and a client reading `error.data` would have to
/// distinguish "no recovery information" from "recovery information that is
/// literally null".
fn rpc_error_frame_from(id: Option<Value>, error: &RpcError) -> Value {
    let mut frame = rpc_error_frame(id, error.code(), error.message());
    if let (Some(data), Some(object)) = (
        error.data(),
        frame.get_mut("error").and_then(Value::as_object_mut),
    ) {
        object.insert("data".to_string(), data.clone());
    }
    frame
}
/// In-flight requests, so a cancellation notification can reach one.
///
/// Keyed by the request id rendered as JSON text: ids are legally numbers *or*
/// strings, and `1` and `"1"` are different ids that must not collide. Rendering
/// through `Value::to_string` keeps them distinct (`1` vs `"1"`) without needing
/// `Value` to be `Hash`.
type InFlight = Arc<Mutex<std::collections::HashMap<String, InFlightRequest>>>;

struct InFlightRequest {
    cancel: devmap_query::Cancel,
    cancelled_by_client: bool,
}

/// One stdio session: the store, and whatever it currently has in flight.
///
/// Exists because cancellation needs two things the old loop could not provide:
/// requests running concurrently (so a `notifications/cancelled` can be *read*
/// while the call it cancels is still running) and a handle on the running call.
/// Serially, a cancellation could only ever arrive after the answer had already
/// been written, which is why the notification was accepted and wired to
/// nothing.
struct Session {
    store: Arc<StoreSlot>,
    in_flight: InFlight,
}

impl Session {
    fn new(store: Arc<StoreSlot>) -> Self {
        Self {
            store,
            in_flight: Arc::new(Mutex::new(std::collections::HashMap::new())),
        }
    }

    /// Trip the cancel flag for `id`, if it is still running.
    ///
    /// Absent is normal, not an error: a cancellation that loses the race with
    /// completion is exactly the case the specification says to tolerate.
    fn cancel(&self, id: &Value) {
        if let Some(request) = crate::lock_recover(&self.in_flight).get_mut(&id.to_string()) {
            request.cancelled_by_client = true;
            request.cancel.cancel();
        }
    }

    /// Take a slot for `id`, or say why there is none.
    ///
    /// The bound is on concurrency, not on rate: a slot is held only while the
    /// request is actually running, so a client that waits for its answers never
    /// meets it however many questions it asks.
    fn register(&self, id: &Value, cancel: devmap_query::Cancel) -> Result<(), String> {
        let mut map = crate::lock_recover(&self.in_flight);
        // Occupied means the client reused an id that has not been answered:
        // "The request ID **MUST NOT** match the ID of any other request the
        // sender has issued and not yet received a response for." Overwriting
        // was the previous behaviour and it broke cancellation silently — the
        // first request's flag was dropped from the table, so the cancellation
        // the client later sent for that id reached the wrong call, and the
        // first request became unstoppable with nothing saying so.
        let request = InFlightRequest {
            cancel,
            cancelled_by_client: false,
        };
        if let Some(existing) = map.insert(id.to_string(), request) {
            // Put the original back: the *earlier* request is the one that owns
            // this id, and it is still running.
            map.insert(id.to_string(), existing);
            return Err(format!(
                "id {id} already names a request on this connection that has not been answered. \
Ids must be unique among a sender's outstanding requests; reusing one would make the two \
answers indistinguishable and would leave the first call uncancellable."
            ));
        }
        Ok(())
    }

    /// Give back the slot, remembering whether the client asked for silence.
    /// Internal deadlines also cancel the worker, but still owe an error reply.
    fn release(&self, id: &Value) -> bool {
        crate::lock_recover(&self.in_flight)
            .remove(&id.to_string())
            .is_some_and(|request| request.cancelled_by_client)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Aborting async request tasks does not abort their blocking workers.
        // Session teardown must tell every abandoned query to stop explicitly.
        let requests = crate::lock_recover(&self.in_flight);
        for request in requests.values() {
            request.cancel.cancel();
        }
    }
}

/// The `tools/list` payload, honouring the pagination contract.
///
/// This server returns its whole list in one page and never sets `nextCursor`,
/// so every cursor it is handed is one it did not issue. Ignoring it and
/// re-serving page one is the failure the pagination rules exist to prevent: a
/// client paging forward would receive the same nine tools believing them to be
/// the next nine, and would stop only because `nextCursor` was absent — having
/// double-counted the list without ever being told. "Invalid cursors SHOULD
/// result in an error with code -32602."
fn list_tools(params: Option<&Value>, tool_set: ToolSet) -> Result<Value, RpcError> {
    if let Some(cursor) = params.and_then(|p| p.get("cursor")) {
        return Err(RpcError::new(
            codes::INVALID_PARAMS,
            format!(
                "cursor {cursor} was not issued by this server: tools/list returns every tool \
in a single page and never sets nextCursor, so there is no page after the first. Retry \
without a cursor."
            ),
        ));
    }
    // `ListToolsResult` extends `CacheableResult`, so the hint is a required
    // field of this result rather than an HTTP-layer decoration — and it is
    // written here, once, because `server/discover` already carried it on both
    // transports while `tools/list` carried it on only one. The same connection
    // answering one cacheable method with a hint and the other without is a
    // client-visible inconsistency with no reason behind it.
    Ok(json!({
        "tools": tool_specs_in_with_experimental(tool_set, devmap_query::is_context_pack_enabled()),
        "ttlMs": CACHE_TTL_MS,
        "cacheScope": "private"
    }))
}

/// Stamp the revision's required `resultType` on a result payload.
///
/// `Result.resultType`: "Servers implementing this protocol version MUST include
/// this field." It tells a client whether what it holds is the final answer
/// (`complete`) or a request for more input (`input_required`); this server
/// never asks for more input, so every result it produces is complete.
///
/// Applied at the one place every result passes through, and to the handshake
/// eras as well as the modern one. `Result` has always been
/// `{[key: string]: unknown}`, so an older client ignores the field, and the
/// specification tells clients to read an *absent* `resultType` as `"complete"` —
/// so its presence can never mean less than its absence. Stamping per method
/// instead would be nine chances to forget one, and the one forgotten would be
/// the one a modern client rejected.
///
/// A payload that already states its own type keeps it.
///
/// The same place stamps `_meta.io.modelcontextprotocol/serverInfo`, which the
/// specification asks for on "every result's `_meta`" for the same reason this
/// function exists at all: the modern era keeps no connection state, so anything
/// a client can only learn once is something it cannot learn.
fn complete(mut result: Value) -> Value {
    let Some(object) = result.as_object_mut() else {
        return result;
    };
    object
        .entry("resultType")
        .or_insert_with(|| json!("complete"));
    // Merged, not overwritten: a result that already carries `_meta` of its own
    // keeps it, and only the key this server owns is written.
    if let Some(meta) = object
        .entry("_meta")
        .or_insert_with(|| json!({}))
        .as_object_mut()
    {
        meta.entry("io.modelcontextprotocol/serverInfo")
            .or_insert_with(server_info);
    }
    result
}

/// Methods this server will execute when the frame has no id.
///
/// JSON-RPC treats a missing id as a notification. A request method sent that
/// way still does the work, and the caller cannot be given the result. Stdio
/// drops the frame. HTTP must use this same list: a second copy is how the
/// HTTP transport kept running `tools/call` and answering `202`.
pub(crate) fn is_accepted_notification(method: &str) -> bool {
    matches!(
        method,
        "notifications/initialized"
            | "notifications/roots/list_changed"
            | "notifications/cancelled"
    )
}

/// Run one JSON-RPC method, with a cancellation flag the caller may trip.
///
/// Split from [`handle_method`] so the stdio session can hand in a flag it holds
/// a second handle on; every other caller wants the flag nobody will ever set.
///
/// A method that produces no payload of its own answers with an empty result
/// rather than "no result". Whether a frame is written at all is the transport's
/// decision and is made from the presence of an `id`, not from this — a
/// `notifications/initialized` that arrives carrying an id is a request, and a
/// request is owed a response frame whatever its method name suggests.
pub async fn handle_method_cancellable(
    store: &Arc<StoreSlot>,
    method: &str,
    params: Option<Value>,
    cancel: devmap_query::Cancel,
) -> Result<Value, RpcError> {
    // Before the method, because the answer to "is this a method I have" depends
    // on which era is asking, and because a request declaring a revision this
    // server does not serve must be refused whatever it went on to ask for.
    let decision = mcp_negotiation::decide_request(method, params.as_ref())?;

    let result = match decision {
        mcp_negotiation::RequestDecision::Initialize { protocol_version } => {
            let result = initialize_result(protocol_version, store.tool_set());
            store.set_client_has_roots(client_advertises_roots(params.as_ref()));
            store.record_attribution_capability();
            result
        }
        mcp_negotiation::RequestDecision::Discover { .. } => discover_result(store.tool_set()),
        mcp_negotiation::RequestDecision::Dispatch { .. } => match method {
            // Accepted and acted on nowhere. `notifications/cancelled` is handled by
            // the session before it ever reaches this function; reaching here means
            // there was no session, so there is nothing in flight to stop.
            "notifications/initialized" | "notifications/cancelled" => json!({}),
            // Hosts that support listChanged push this when the workspace set
            // changes. Do not clear the previous list: an empty `Some(vec![])`
            // would make the next tool call fall through to cwd before the new
            // `roots/list` answer arrives. `serve_streams` re-sends `roots/list`.
            "notifications/roots/list_changed" => json!({}),
            "ping" => json!({}),
            "tools/list" => list_tools(params.as_ref(), store.tool_set())?,
            "tools/call" => call_tool(store, params, cancel).await?,
            other => {
                return Err(RpcError::new(
                    codes::METHOD_NOT_FOUND,
                    format!("method '{other}' is not supported by this server"),
                ));
            }
        },
    };
    Ok(complete(result))
}

/// Run one JSON-RPC method against the store.
pub async fn handle_method(
    store: &Arc<StoreSlot>,
    method: &str,
    params: Option<Value>,
) -> Result<Value, RpcError> {
    handle_method_cancellable(store, method, params, devmap_query::Cancel::default()).await
}

/// Decode one frame and produce the response, or `None` for a notification.
///
/// Parsing happens in two stages, and that is the point. Decoding straight into
/// a struct made every structural fault a serde error, and every serde error was
/// reported as `-32700 Parse error` against a null id — for JSON that had parsed
/// perfectly well and whose id was sitting right there. A client correlating
/// responses to pending ids never resolved that id and waited forever.
///
/// Stage one establishes "is this JSON at all". Only stage two asks whether it
/// is a *well-formed request*, and by then the id is recoverable, so a malformed
/// request is reported as `-32600` against its own id.
async fn dispatch_value(session: &Arc<Session>, value: Value) -> Option<Value> {
    // One admission permit covers a whole frame. A batch shares one deadline,
    // rather than multiplying the individual tool timeout by its member count.
    dispatch_value_with_deadline(session, value, tokio::time::Instant::now() + CALL_TIMEOUT).await
}

async fn dispatch_value_with_deadline(
    session: &Arc<Session>,
    value: Value,
    deadline: tokio::time::Instant,
) -> Option<Value> {
    // JSON-RPC 2.0 §6: a batch is an Array of Request objects, answered with an
    // Array of the corresponding Responses. An empty Array is a single
    // `-32600`. Notifications inside a batch still get no entry, and a batch of
    // only notifications gets no response array at all.
    if let Value::Array(items) = value {
        if items.is_empty() {
            return Some(rpc_error_frame(
                None,
                codes::INVALID_REQUEST,
                "a batch must contain at least one request",
            ));
        }
        let batch_len = items.len();
        let mut responses = Vec::new();
        // The assembled answer is bounded by the same ceiling as everything else
        // this server writes, and it is measured *while* the array is built
        // rather than after.
        //
        // Every other size bound here is on the read side — `MAX_FRAME_BYTES` on
        // stdio, `MAX_BODY_BYTES` over HTTP — and `oversized_result_refusal`
        // bounds one tool result. A batch answer had none, so the amplification
        // was the ratio between the cheapest request a member can spell and the
        // largest answer it can name. `tools/list` is 45 bytes to ask and 23 KB
        // to answer, and 22,310 of them fit inside one 1 MiB frame: measured on
        // this repository's corpus, that request was answered with 523,481,842
        // bytes and took the server's RSS from 9.2 MiB to 3,635 MiB. One legal
        // frame, nothing refused, nothing logged.
        //
        // Checked as each response is appended, so the peak is one member past
        // the ceiling rather than however far the peer chose to go. Checking the
        // finished array would report the size of an allocation it had already
        // failed to prevent — the mistake `read_frame` documents having made.
        //
        // The whole batch is refused rather than cut short. A truncated array
        // leaves every dropped member's id outstanding, and a client correlating
        // answers to pending ids waits forever on them; that is strictly worse
        // than one refusal naming the ceiling, which a client can act on by
        // splitting the batch.
        let mut assembled = "[]".len();
        for item in items {
            // Sequential inside a batch: the members share one connection and
            // one store, and answering them concurrently would buy nothing
            // while making the response order depend on scheduling.
            // Through `dispatch_single`, not back through this function: a
            // batch member is a Request *object*. Recursing here treated a
            // nested array as another batch, so `[[[…]]]` came back as an
            // equally nested array of arrays wrapping one error — a frame no
            // client can match to a pending id, with the id itself buried N
            // levels down. It was also the only unbounded recursion on the
            // request path.
            if let Some(response) = dispatch_single(session, item, Some(deadline)).await {
                // Unserializable is not "small enough", for the reason
                // `oversized_result_refusal` gives: the frame cannot be written
                // either way, and treating the failure as a zero would let it
                // reach the transport to fail there with nothing attributing it.
                let measured = serde_json::to_vec(&response)
                    .map(|bytes| bytes.len())
                    .unwrap_or(MAX_RESULT_BYTES);
                // The separating comma is part of what goes on the wire.
                assembled = assembled
                    .saturating_add(measured)
                    .saturating_add(usize::from(!responses.is_empty()));
                if assembled > MAX_RESULT_BYTES {
                    return Some(rpc_error_frame(
                        None,
                        codes::INVALID_REQUEST,
                        format!(
                            "this batch's answers passed {MAX_RESULT_BYTES} bytes at member \
{} of {}, which is the most this server will write in one frame — the same ceiling it applies \
to a single tool result, and to what it will read. Nothing is being sent: cutting the array \
short would leave every remaining id outstanding, and a client waiting on an id that will \
never be answered is worse than a refusal it can act on. Send fewer requests per batch, or \
ask for less in each.",
                            responses.len() + 1,
                            batch_len
                        ),
                    ));
                }
                responses.push(response);
            }
        }
        return if responses.is_empty() {
            None
        } else {
            Some(Value::Array(responses))
        };
    }

    dispatch_single(session, value, None).await
}

/// Decode one request object. Never a batch — see [`dispatch_value`].
///
/// JSON-RPC 2.0 §6 defines a batch as "an Array of Request objects". It does not
/// nest, and keeping that fact in the type of this function is what stops a
/// nested array from being answered with a nested response.
async fn dispatch_single(
    session: &Arc<Session>,
    value: Value,
    deadline: Option<tokio::time::Instant>,
) -> Option<Value> {
    let Value::Object(object) = &value else {
        return Some(rpc_error_frame(
            None,
            codes::INVALID_REQUEST,
            if value.is_array() {
                "a batch member must be a request object; JSON-RPC 2.0 §6 batches do not nest"
                    .to_string()
            } else {
                format!(
                    "a request must be an object or a batch array, got {}",
                    kind_of(&value)
                )
            },
        ));
    };

    // A JSON-RPC *response* to a server-initiated request has `result`/`error`
    // and no `method`. The only one this server sends is `roots/list`; absorb
    // it here so it is not refused as a malformed request.
    if object.get("method").is_none()
        && (object.contains_key("result") || object.contains_key("error"))
    {
        if let Some(seq) = roots_list_response_seq(object.get("id").unwrap_or(&Value::Null)) {
            if let Some(result) = object.get("result") {
                let (paths, skipped, overflow) = parse_roots_list_result(result);
                let _ = session
                    .store
                    .apply_roots_list_result(seq, paths, skipped, overflow);
            } else {
                let message = object
                    .get("error")
                    .and_then(|err| err.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("roots/list returned an error without a message")
                    .to_string();
                let _ = session.store.apply_roots_list_error(seq, message);
            }
        }
        return None;
    }

    // Presence, not value. JSON-RPC 2.0 §4: "A Notification is a Request object
    // without an 'id' member." A frame that carries an `id` member is a request
    // and is owed a response, whatever that member turned out to contain —
    // decoding into `Option<Value>` folded "absent" and "null" together, so a
    // frame that was owed an answer got none and its client hung.
    //
    // *Whether the value is a legal id* is a separate question, answered below.
    let has_id = object.contains_key("id");
    let id = object.get("id").cloned().unwrap_or(Value::Null);

    // MCP narrows JSON-RPC's id, in identical words in every revision this
    // server speaks: "Requests MUST include a string or integer ID. Unlike base
    // JSON-RPC, the ID MUST NOT be `null`."
    //
    // The offending value is echoed rather than replaced with null. JSON-RPC's
    // own rule — "It MUST be the same as the value of the id member in the
    // Request Object" — is what lets the client resolve the call it made, and
    // the id here was read successfully; it is simply not one this protocol
    // permits. Answering `null` instead would refuse the request *and* hide
    // which request was refused, so a client with several in flight would learn
    // only that one of them had failed.
    if has_id {
        if let Some(fault) = id_fault(&id) {
            return Some(rpc_error_frame(
                Some(id),
                codes::INVALID_REQUEST,
                format!(
                    "a request id must be a string or an integer and must not be null; this one \
is {fault}. Sending it back so the call can be resolved, but it is not a legal MCP id and the \
request was not run."
                ),
            ));
        }
    }

    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return respond(
            has_id,
            rpc_error_frame(Some(id), codes::INVALID_REQUEST, "jsonrpc must be \"2.0\""),
        );
    }

    let Some(method) = object.get("method").and_then(Value::as_str) else {
        return respond(
            has_id,
            rpc_error_frame(
                Some(id),
                codes::INVALID_REQUEST,
                "request has no string 'method'",
            ),
        );
    };
    let method = method.to_string();
    let params = object.get("params").cloned();

    // Acted on here rather than in `handle_method`, because only the session
    // knows what is running.
    //
    // `!has_id` is part of the condition, not a detail of it. "Notifications
    // **MUST NOT** include an ID", so a frame that has one is not a
    // notification however its method is spelled — and this function already
    // applies that rule to every other method. `notifications/cancelled` was the
    // one exception, intercepted before the id was ever consulted, so a frame
    // carrying both an id and this method cancelled what it named *and* returned
    // nothing: the client kept an id it would never see resolved, on a
    // connection that was otherwise healthy. Carrying an id, it falls through
    // and is answered like any other request whose method produces no payload.
    if method == "notifications/cancelled" && !has_id {
        if let Some(target) = params.as_ref().and_then(|p| p.get("requestId")) {
            session.cancel(target);
        }
        return None;
    }

    // A frame with no id is a notification, and the only notifications this
    // protocol has are the three [`is_accepted_notification`] names.
    // `notifications/cancelled` was handled above; anything else that arrives
    // without an id is not a notification this server can act on, and
    // dispatching it anyway was doing real work nobody could ever see: a
    // `tools/call` sent without an id ran the full query, held the store lock
    // for up to the call timeout, and threw the answer away, because a
    // notification must not be answered. The refusal is loud on stderr — the
    // one channel stdio leaves open for it — and silent on the wire, which is
    // where the specification requires silence. HTTP uses the same predicate
    // and answers 400, because that transport has a response to put the refusal in.
    if !has_id && !is_accepted_notification(&method) {
        tracing::warn!(
            "discarded a frame with no id calling '{method}': the only notifications this \
server accepts are notifications/initialized, notifications/roots/list_changed, and \
notifications/cancelled, and a request method sent as a notification would run work whose \
result cannot be returned"
        );
        return None;
    }

    let cancel = devmap_query::Cancel::default();
    if has_id {
        // Registering is also where the concurrency bound is applied, because
        // this is the point at which a request starts costing something: past
        // here it holds a map entry, a task, and — for `tools/call` — a slot in
        // the blocking pool for up to the call timeout. Unbounded, a peer that
        // pipelines without waiting chooses how much of this process it owns.
        //
        // Refused rather than queued, and refused *by name*. A client that is
        // shedding load can back off; a client whose requests were silently
        // queued behind a thousand others cannot tell overload from a hang.
        match session.register(&id, cancel.clone()) {
            Ok(()) => {}
            // The only way this fails is a reused id, which is the client's own
            // violation and something it must fix by renumbering. Capacity is
            // not refused here: the read loop applies backpressure instead, so
            // there is no "busy" for this to report.
            Err(refusal) => {
                return respond(
                    has_id,
                    rpc_error_frame(Some(id), codes::INVALID_REQUEST, refusal),
                );
            }
        }
    }

    let operation = handle_method_cancellable(&session.store, &method, params, cancel.clone());
    let outcome = if let Some(deadline) = deadline.filter(|_| has_id) {
        // Check before polling: an immediately ready method must not start
        // after earlier batch members have spent the shared budget. Validation
        // and cancellation notifications above still run, so every request id
        // can retire and a notification can still stop an unrelated request.
        let completed = if tokio::time::Instant::now() >= deadline {
            None
        } else {
            tokio::time::timeout_at(deadline, operation).await.ok()
        };
        match completed {
            Some(outcome) => outcome,
            None => {
                // Dropping the async method detaches its blocking worker.
                // Cancel it explicitly, then use the ordinary release/reply
                // path; internal cancellation must not suppress the response.
                cancel.cancel();
                Err(RpcError::new(
                    codes::INTERNAL_ERROR,
                    "batch deadline exceeded; this request did not complete and any running \
work was cancelled. Send fewer requests per batch, or ask for less in each.",
                ))
            }
        }
    } else {
        operation.await
    };

    let cancelled_by_client = has_id && session.release(&id);

    // A cancelled request gets no response. The specification is explicit that
    // the receiver must not answer a request it was told to abandon, and an
    // answer here would also be a claim about a traversal that stopped early.
    if cancelled_by_client {
        return None;
    }

    // A request whose method legitimately produces no payload still needs a
    // response frame, or the client waits forever for an id it will never see
    // again; `handle_method_cancellable` returns an empty result for those, so
    // there is one shape here rather than two.
    match outcome {
        Ok(result) => respond(
            has_id,
            json!({"jsonrpc": "2.0", "id": id, "result": result}),
        ),
        Err(err) => respond(has_id, rpc_error_frame_from(Some(id), &err)),
    }
}

/// Why `id` is not a legal MCP request id, if it is not.
///
/// "Integer" is meant literally: `1.5` is a JSON number and not an integer, and
/// a client that sent it would be matching responses against a value its own
/// JSON layer may well have rounded. An empty string is legal — the constraint
/// is on the type, not on the content.
pub(crate) fn id_fault(id: &Value) -> Option<&'static str> {
    match id {
        Value::String(_) => None,
        Value::Number(number) if number.is_i64() || number.is_u64() => None,
        Value::Number(_) => Some("a fractional number"),
        Value::Null => Some("null"),
        other => Some(kind_of(other)),
    }
}

/// A notification is never answered, not even to report that it failed.
fn respond(has_id: bool, frame: Value) -> Option<Value> {
    has_id.then_some(frame)
}

/// Process one decoded line, returning the frame to write back.
///
/// `None` means "write nothing": the line was a notification, and answering a
/// notification is a protocol violation the client is entitled to reject.
///
/// The session this creates has nothing else in flight, so a cancellation
/// arriving through it has nothing to cancel. That is correct for a one-shot
/// call; [`serve_streams`] holds a session across the whole connection.
pub async fn handle_line(store: &Arc<StoreSlot>, line: &str) -> Option<Value> {
    let session = Arc::new(Session::new(Arc::clone(store)));
    handle_line_in(&session, line).await
}

async fn handle_line_in(session: &Arc<Session>, line: &str) -> Option<Value> {
    if line.trim().is_empty() {
        return None;
    }
    match serde_json::from_str::<Value>(line) {
        Ok(value) => dispatch_value(session, value).await,
        // Only here is `-32700` correct, and only here is a null id forced: the
        // bytes were not JSON, so there is no id to recover.
        Err(err) => Some(rpc_error_frame(None, codes::PARSE_ERROR, err.to_string())),
    }
}

/// Serve MCP over stdio until the client closes its end.
///
/// Nothing but JSON-RPC frames may reach stdout on this transport — a stray
/// `println!` corrupts the stream and the client's next parse fails on our
/// bytes. Diagnostics go to stderr, which the client ignores.
pub async fn serve_stdio(store: Arc<StoreSlot>) -> anyhow::Result<()> {
    let stdin = BufReader::with_capacity(64 * 1024, tokio::io::stdin());
    serve_streams(store, stdin, tokio::io::stdout()).await
}

/// What one read of the wire produced.
enum Frame {
    /// A complete line, as raw bytes. Not yet known to be UTF-8.
    Line(Vec<u8>),
    /// A line longer than [`MAX_FRAME_BYTES`], refused and skipped without ever
    /// being held in memory. Carries how far it got before the limit.
    TooLarge(usize),
    Eof,
}

/// Read one newline-terminated frame, refusing to buffer past the limit.
///
/// The bound is applied *while* accumulating, not after. The previous version
/// read through `BufReader::lines()`, which grows its buffer to fit, and then
/// checked the length of a `String` that had already been allocated — so the
/// check reported the size of an allocation it had failed to prevent. The socket
/// transport's `read_frame` has always done this correctly; this now matches it.
///
/// An over-long frame is drained to the next newline rather than closing the
/// connection, so one bad frame costs its own response and not the session.
async fn read_frame<R>(reader: &mut BufReader<R>) -> std::io::Result<Frame>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut buffer: Vec<u8> = Vec::new();
    let mut overflowed: Option<usize> = None;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(match overflowed {
                Some(seen) => Frame::TooLarge(seen),
                None if buffer.is_empty() => Frame::Eof,
                // A final line with no trailing newline is still a frame.
                None => Frame::Line(buffer),
            });
        }
        match available.iter().position(|byte| *byte == b'\n') {
            Some(offset) => {
                if overflowed.is_none() {
                    let seen = buffer.len().saturating_add(offset);
                    if seen > MAX_FRAME_BYTES {
                        reader.consume(offset + 1);
                        return Ok(Frame::TooLarge(seen));
                    }
                    buffer.extend_from_slice(&available[..offset]);
                }
                reader.consume(offset + 1);
                return Ok(match overflowed {
                    Some(seen) => Frame::TooLarge(seen.saturating_add(offset)),
                    None => Frame::Line(buffer),
                });
            }
            None => {
                let taken = available.len();
                if overflowed.is_none() {
                    if buffer.len() + taken > MAX_FRAME_BYTES {
                        // Stop accumulating here, before the copy. Everything
                        // from now to the newline is counted and discarded.
                        overflowed = Some(buffer.len() + taken);
                        buffer = Vec::new();
                    } else {
                        buffer.extend_from_slice(available);
                    }
                } else if let Some(seen) = overflowed.as_mut() {
                    *seen = seen.saturating_add(taken);
                }
                reader.consume(taken);
            }
        }
    }
}

/// The transport loop, over any reader and writer.
///
/// Split out from [`serve_stdio`] so tests drive it over in-memory pipes: a test
/// that has to spawn a process to exercise the protocol is a test nobody runs.
///
/// Requests run concurrently, each in its own task, with writes serialized
/// behind one lock. Serially, a single 30-second `impact` blocked every other
/// tool call on the connection, and a cancellation could not be read until the
/// call it cancelled had already been answered.
pub async fn serve_streams<R, W>(
    store: Arc<StoreSlot>,
    reader: BufReader<R>,
    writer: W,
) -> anyhow::Result<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    serve_streams_with_admission(
        store,
        reader,
        writer,
        Admission::new(MAX_IN_FLIGHT_REQUESTS),
    )
    .await
}

/// The transport loop under a caller-supplied ceiling on requests in flight.
///
/// The [`Admission`] is passed in rather than built here for the reason
/// `serve_http_on_with_admission` gives: one host process may run several
/// sessions that should share a budget, and the pool's counters — the
/// high-water mark, and how many requests were shed — are the only way to see a
/// ceiling doing its job. On this transport `shed()` must stay zero: the policy
/// is to wait (see [`MAX_IN_FLIGHT_REQUESTS`]), so a non-zero count here is a
/// bug rather than a busy server.
pub async fn serve_streams_with_admission<R, W>(
    store: Arc<StoreSlot>,
    reader: BufReader<R>,
    writer: W,
    admission: Admission,
) -> anyhow::Result<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let session = Arc::new(Session::new(store));
    let writer = Arc::new(tokio::sync::Mutex::new(ResponseWriter {
        stream: writer,
        failed: false,
    }));
    let mut reader = reader;
    // JoinSet aborts unfinished async handlers when this scope exits. Retaining
    // bare handles detached them on error and also discarded task/write faults.
    let mut tasks = tokio::task::JoinSet::<anyhow::Result<()>>::new();

    loop {
        while let Some(completed) = tasks.try_join_next() {
            completed??;
        }
        let frame = {
            // Keep this future alive while reaping: read_frame holds a partial
            // frame, so restarting it whenever a response completes loses bytes.
            let incoming = read_frame(&mut reader);
            tokio::pin!(incoming);
            loop {
                tokio::select! {
                    frame = &mut incoming => break frame?,
                    completed = tasks.join_next(), if !tasks.is_empty() => {
                        if let Some(result) = completed {
                            result??;
                        }
                    }
                }
            }
        };

        let bytes = match frame {
            Frame::Eof => break,
            Frame::TooLarge(seen) => {
                let refusal = rpc_error_frame(
                    None,
                    codes::INVALID_REQUEST,
                    // The limit is named before the observed size, deliberately.
                    // The refusal used to lead with the total, and that number
                    // was the size of an allocation this process had already
                    // made — the check ran after the buffering it claimed to
                    // prevent. It now leads with the bound that was enforced,
                    // and reports the overage as something counted while being
                    // discarded, which is what actually happens.
                    format!(
                        "request frame exceeded the limit of {MAX_FRAME_BYTES} bytes, which \
is the most this server will hold; the frame was discarded unbuffered past that point, and \
continued for {seen} bytes in total before terminating"
                    ),
                );
                write_frame(&writer, &refusal).await?;
                continue;
            }
            Frame::Line(bytes) => bytes,
        };

        // Invalid UTF-8 is one bad frame, not the end of the session. Reading
        // through `lines()` turned a single stray byte into `InvalidData`, which
        // the loop returned as an error — so one `0xFF` cost the client every
        // response for that request *and every request after it*. The socket
        // transport answers the same input with a structured refusal.
        let text = match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(err) => {
                let refusal = rpc_error_frame(
                    None,
                    codes::PARSE_ERROR,
                    format!("request frame is not valid UTF-8: {err}"),
                );
                write_frame(&writer, &refusal).await?;
                continue;
            }
        };

        // Backpressure, and nothing else. Reaping is not a bound — it only
        // removes what has already finished, and a peer writing faster than
        // tasks retire outgrows it without limit — so the permit is taken
        // *before* the spawn and held by the task until it retires. While this
        // await is held the loop is not reading the next frame, so the pressure
        // reaches the peer through the pipe rather than through this process's
        // heap.
        //
        // It waits rather than refusing on purpose: a bound that discards a
        // well-formed request from a client doing nothing wrong is data loss
        // wearing a good error message, and an agent host draining a plan
        // pipelines hundreds of requests as a matter of course. The wait is
        // bounded by the call deadline plus the response-write deadline, so a
        // permit is never held forever.
        let admitted = {
            let permit = admission.admit();
            tokio::pin!(permit);
            loop {
                tokio::select! {
                    admitted = &mut permit => break admitted,
                    completed = tasks.join_next(), if !tasks.is_empty() => {
                        if let Some(result) = completed {
                            result??;
                        }
                    }
                }
            }
        };
        let Some(admitted) = admitted else {
            // The pool is closed, which nothing here does. Ending the session
            // is the only honest answer: continuing would spawn unadmitted work
            // and put this loop back where the ceiling was added to fix it.
            break;
        };

        let incoming_method = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.get("method").and_then(Value::as_str).map(str::to_string));
        let ask_roots = incoming_method.as_deref() == Some("notifications/initialized")
            && session.store.client_has_roots();
        let reask_roots = incoming_method.as_deref() == Some("notifications/roots/list_changed")
            && session.store.client_has_roots();
        let notify_tools = incoming_method.as_deref() == Some("notifications/initialized");
        let session = Arc::clone(&session);
        let writer = Arc::clone(&writer);
        tasks.spawn(async move {
            let _admitted = admitted;
            if let Some(frame) = handle_line_in(&session, &text).await {
                // By value, so the parsed tree is gone before this task queues
                // for the writer; see `write_owned_frame`.
                write_owned_frame(&writer, frame).await?;
            }
            // After the host finishes the handshake, push tools/list_changed so
            // a cached schema from a previous binary is dropped, then ask for
            // the open workspace roots. Global `devmap mcp` has no `--db`; that
            // roots/list is how one server finds the right store. Failure to
            // answer is recorded as an empty list when the response arrives (or
            // left as "not queried" if it never does) — resolve names both cases.
            //
            // `list_changed` re-sends the same request rather than clearing the
            // previous list: collapsing to `Some(vec![])` would make the next
            // tool call fall through to cwd while the new answer is in flight.
            if notify_tools {
                let _ = write_frame(&writer, &tools_list_changed_notification()).await;
            }
            if ask_roots || reask_roots {
                let _ = write_frame(&writer, &session.store.next_roots_list_request()).await;
            }
            Ok(())
        });
    }

    while let Some(result) = tasks.join_next().await {
        result??;
    }
    Ok(())
}

struct ResponseWriter<W> {
    stream: W,
    failed: bool,
}

async fn write_frame<W>(
    writer: &tokio::sync::Mutex<ResponseWriter<W>>,
    frame: &Value,
) -> anyhow::Result<()>
where
    W: AsyncWrite + Unpin,
{
    write_frame_within(writer, frame, RESPONSE_WRITE_TIMEOUT).await
}

/// Write a response the caller no longer needs, releasing it before the wait.
///
/// A reply waits for the writer's lock behind every reply ahead of it, and on
/// stdio there may be up to the admission ceiling of them, or more when the
/// caller widened it. Borrowed, the parsed `Value` lived in the waiting task
/// next to its own serialized copy, and a `Value` costs several times the bytes
/// it encodes to: a queue of ten thousand `tools/list` answers (120 KB each)
/// held gigabytes of trees that nothing would read again. Encoded first and
/// dropped, each waiting reply holds only the bytes it will write.
async fn write_owned_frame<W>(
    writer: &tokio::sync::Mutex<ResponseWriter<W>>,
    frame: Value,
) -> anyhow::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let payload = encode_frame(&frame)?;
    drop(frame);
    write_payload_within(writer, payload, RESPONSE_WRITE_TIMEOUT).await
}

/// One frame as it goes on the wire: compact JSON and the line terminator.
fn encode_frame(frame: &Value) -> anyhow::Result<Vec<u8>> {
    let mut payload = serde_json::to_vec(frame)?;
    payload.push(b'\n');
    Ok(payload)
}

async fn write_frame_within<W>(
    writer: &tokio::sync::Mutex<ResponseWriter<W>>,
    frame: &Value,
    bound: Duration,
) -> anyhow::Result<()>
where
    W: AsyncWrite + Unpin,
{
    write_payload_within(writer, encode_frame(frame)?, bound).await
}

async fn write_payload_within<W>(
    writer: &tokio::sync::Mutex<ResponseWriter<W>>,
    payload: Vec<u8>,
    bound: Duration,
) -> anyhow::Result<()>
where
    W: AsyncWrite + Unpin,
{
    // The lock spans the write and the flush, so two concurrent responses cannot
    // interleave their bytes into one unparseable line.
    let mut writer = writer.lock().await;
    anyhow::ensure!(
        !writer.failed,
        "MCP response stream failed on an earlier frame"
    );
    // Leave this set if writing fails or times out. No concurrent handler may
    // append another reply to a partial JSON frame.
    writer.failed = true;
    tokio::time::timeout(bound, async {
        writer.stream.write_all(&payload).await?;
        // Buffered output can deadlock a request/response protocol, so flushing
        // shares the write deadline and mutex rather than extending either.
        writer.stream.flush().await?;
        Ok::<(), std::io::Error>(())
    })
    .await
    .map_err(|_| anyhow::anyhow!("MCP response write exceeded {bound:?}"))??;
    writer.failed = false;
    Ok(())
}

#[cfg(test)]
mod response_write_bounds {
    use super::{write_frame_within, ResponseWriter};
    use serde_json::json;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context, Poll};
    use std::time::{Duration, Instant};
    use tokio::io::AsyncWrite;

    /// A peer that reads every byte, a little slowly: each write takes `delay`.
    struct SlowSink {
        delay: Duration,
        sleep: Option<Pin<Box<tokio::time::Sleep>>>,
    }

    impl AsyncWrite for SlowSink {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            let delay = self.delay;
            let sleep = self
                .sleep
                .get_or_insert_with(|| Box::pin(tokio::time::sleep(delay)));
            match sleep.as_mut().poll(cx) {
                Poll::Ready(()) => {
                    self.sleep = None;
                    Poll::Ready(Ok(buf.len()))
                }
                Poll::Pending => Poll::Pending,
            }
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// A peer that has stopped reading.
    struct StoppedSink;

    impl AsyncWrite for StoppedSink {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Pending
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Pending
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    use std::future::Future;

    /// Forty replies queued behind each other to a peer that reads every one
    /// within the bound. The queue as a whole takes eight bounds; no reply may
    /// fail for having waited its turn.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_reading_peer_is_not_failed_for_the_length_of_the_queue() {
        let bound = Duration::from_millis(200);
        let writer = Arc::new(tokio::sync::Mutex::new(ResponseWriter {
            stream: SlowSink {
                delay: Duration::from_millis(40),
                sleep: None,
            },
            failed: false,
        }));
        let replies: Vec<_> = (0..40)
            .map(|id| {
                let writer = Arc::clone(&writer);
                tokio::spawn(async move {
                    write_frame_within(&writer, &json!({ "id": id }), bound).await
                })
            })
            .collect();
        for reply in replies {
            reply
                .await
                .expect("task")
                .expect("a reading peer must get every reply");
        }
    }

    /// A stopped peer still releases everyone promptly: the write that meets
    /// it fails at the bound, and the rest fail at once behind it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_stopped_peer_fails_every_queued_reply_within_about_one_bound() {
        let bound = Duration::from_millis(200);
        let writer = Arc::new(tokio::sync::Mutex::new(ResponseWriter {
            stream: StoppedSink,
            failed: false,
        }));
        let started = Instant::now();
        let replies: Vec<_> = (0..32)
            .map(|id| {
                let writer = Arc::clone(&writer);
                tokio::spawn(async move {
                    write_frame_within(&writer, &json!({ "id": id }), bound).await
                })
            })
            .collect();
        for reply in replies {
            assert!(reply.await.expect("task").is_err());
        }
        assert!(
            started.elapsed() < bound * 4,
            "queued replies to a stopped peer took {:?}",
            started.elapsed()
        );
    }
}

#[cfg(test)]
mod transport_audit_tests {
    use super::{read_frame, serve_streams, Frame, StoreSlot, MAX_FRAME_BYTES};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn audit_expired_batch_deadline_preserves_ids_and_notifications() {
        let session = Arc::new(super::Session::new(Arc::new(StoreSlot::new("unused"))));
        let other_cancel = devmap_query::Cancel::new();
        session
            .register(&serde_json::json!(99), other_cancel.clone())
            .unwrap();
        let batch = serde_json::json!([
            {"jsonrpc": "2.0", "id": 1, "method": "ping"},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 99}},
            {"jsonrpc": "2.0", "method": "tools/call", "params": {"name": "devmap_status"}},
            {"jsonrpc": "2.0", "id": "second", "method": "ping"},
            {"jsonrpc": "2.0", "id": 99, "method": "ping"},
            {"jsonrpc": "1.0", "id": 3, "method": "ping"},
            []
        ]);
        let response = super::dispatch_value_with_deadline(
            &session,
            batch,
            tokio::time::Instant::now() - Duration::from_secs(1),
        )
        .await
        .unwrap();
        let responses = response.as_array().unwrap();
        assert_eq!(responses.len(), 5, "notifications must remain unanswered");
        for (index, id) in [serde_json::json!(1), serde_json::json!("second")]
            .into_iter()
            .enumerate()
        {
            assert_eq!(responses[index]["id"], id);
            assert_eq!(
                responses[index]["error"]["code"],
                super::codes::INTERNAL_ERROR
            );
            assert!(responses[index]["error"]["message"]
                .as_str()
                .unwrap()
                .contains("batch deadline"));
        }
        assert_eq!(responses[2]["id"], 99);
        assert_eq!(responses[2]["error"]["code"], super::codes::INVALID_REQUEST);
        assert_eq!(responses[3]["id"], 3);
        assert_eq!(responses[3]["error"]["code"], super::codes::INVALID_REQUEST);
        assert!(responses[4]["id"].is_null());
        assert_eq!(responses[4]["error"]["code"], super::codes::INVALID_REQUEST);
        assert!(other_cancel.is_cancelled());
        assert!(session.release(&serde_json::json!(99)));
        assert!(session.in_flight.lock().unwrap().is_empty());
        let single = super::dispatch_value_with_deadline(
            &session,
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
            tokio::time::Instant::now() - Duration::from_secs(1),
        )
        .await
        .unwrap();
        assert_eq!(
            single["result"]["resultType"], "complete",
            "single requests retain their own deadline"
        );
    }

    #[test]
    fn audit_one_batch_deadline_cancels_the_worker_and_retires_all_ids() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (release, wait) = std::sync::mpsc::channel();
            let (started, start) = tokio::sync::oneshot::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
            });
            start.await.unwrap();
            let store = Arc::new(devmap_store::Store::open_in_memory().unwrap());
            let session = Arc::new(super::Session::new(Arc::new(StoreSlot::ready("unused", store))));
            let active = session.clone();
            let mut handler = tokio::spawn(async move {
                super::dispatch_value_with_deadline(&active, serde_json::json!([
                    {"jsonrpc": "2.0", "id": 0, "method": "ping"},
                    {"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "devmap_status"}},
                    {"jsonrpc": "2.0", "method": "notifications/initialized"},
                    {"jsonrpc": "2.0", "id": 8, "method": "tools/call", "params": {"name": "devmap_status"}},
                    {"jsonrpc": "2.0", "id": 9, "method": "ping"}
                ]), tokio::time::Instant::now() + Duration::from_millis(100)).await
            });
            let cancel = tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    if let Some(request) = session.in_flight.lock().unwrap().get("7") {
                        break request.cancel.clone();
                    }
                    tokio::task::yield_now().await;
                }
            }).await.expect("first tool must register before its deadline");
            let completed = tokio::time::timeout(Duration::from_secs(1), &mut handler).await;
            let worker_cancelled = cancel.is_cancelled();
            let all_ids_retired = session.in_flight.lock().unwrap().is_empty();
            release.send(()).unwrap();
            blocker.await.unwrap();
            let response = match completed {
                Ok(result) => result.unwrap().unwrap(),
                Err(_) => {
                    handler.await.unwrap();
                    panic!("the batch multiplied its deadline across members");
                }
            };
            assert!(worker_cancelled, "batch timeout abandoned its blocking worker");
            assert!(all_ids_retired, "batch timeout retained a pending request id");
            let responses = response.as_array().unwrap();
            assert_eq!(responses.len(), 4);
            assert_eq!(responses[0]["id"], 0);
            assert_eq!(responses[0]["result"]["resultType"], "complete");
            for (response, id) in responses[1..].iter().zip([7, 8, 9]) {
                assert_eq!(response["id"], id);
                assert_eq!(response["error"]["code"], super::codes::INTERNAL_ERROR);
                assert!(response["error"]["message"].as_str().unwrap().contains("batch deadline"));
            }
            let reuse = super::handle_line_in(&session, r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#).await.unwrap();
            assert!(reuse.get("result").is_some(), "a timed-out id must be reusable");
        });
    }

    #[tokio::test]
    async fn audit_large_fast_batches_do_not_gain_a_member_limit() {
        let session = Arc::new(super::Session::new(Arc::new(StoreSlot::new("unused"))));
        let batch = serde_json::Value::Array(
            (0..4096)
                .map(|id| serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "ping"}))
                .collect(),
        );
        let response = super::dispatch_value(&session, batch).await.unwrap();
        let responses = response.as_array().unwrap();
        assert_eq!(responses.len(), 4096);
        for (id, response) in responses.iter().enumerate() {
            assert_eq!(response["id"], id);
            assert_eq!(response["result"]["resultType"], "complete");
        }
        assert!(session.in_flight.lock().unwrap().is_empty());
    }

    #[test]
    fn audit_dropping_a_session_cancels_its_unfinished_queries() {
        let session = super::Session::new(Arc::new(StoreSlot::new("unused")));
        let cancel = devmap_query::Cancel::new();
        session
            .register(&serde_json::json!(1), cancel.clone())
            .unwrap();
        drop(session);
        assert!(
            cancel.is_cancelled(),
            "session teardown abandoned an uncancelled worker"
        );
    }

    #[test]
    fn audit_an_internal_timeout_returns_a_response_instead_of_silence() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (release, wait) = std::sync::mpsc::channel();
            let (started, start) = tokio::sync::oneshot::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(40)).unwrap();
            });
            start.await.unwrap();
            let store = Arc::new(devmap_store::Store::open_in_memory().unwrap());
            let slot = Arc::new(StoreSlot::ready("unused", store));
            let response = super::handle_line(
                &slot,
                r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"devmap_status"}}"#,
            )
            .await;
            release.send(()).unwrap();
            blocker.await.unwrap();
            let response = response.expect("an internal deadline must answer its request id");
            assert_eq!(response["id"], 7);
            assert_eq!(response["result"]["isError"], true);
            assert!(response["result"]["content"][0]["text"]
                .as_str().unwrap().contains("exceeded"));
        });
    }

    #[tokio::test]
    async fn audit_newline_chunk_cannot_exceed_the_frame_ceiling() {
        for capacity in [8_192, MAX_FRAME_BYTES + 2] {
            for size in [MAX_FRAME_BYTES, MAX_FRAME_BYTES + 1] {
                let mut bytes = vec![b'x'; size];
                bytes.extend_from_slice(b"\nnext\n");
                let mut reader = BufReader::with_capacity(capacity, bytes.as_slice());
                let frame = read_frame(&mut reader).await.unwrap();
                if size == MAX_FRAME_BYTES {
                    assert!(matches!(frame, Frame::Line(ref line) if line.len() == size));
                } else {
                    assert!(
                        matches!(frame, Frame::TooLarge(seen) if seen == size),
                        "a newline in the last chunk bypassed the ceiling at reader capacity {capacity}"
                    );
                }
                assert!(
                    matches!(read_frame(&mut reader).await.unwrap(), Frame::Line(line) if line == b"next")
                );
            }
        }
    }

    #[tokio::test]
    async fn audit_a_response_write_failure_fails_the_session() {
        let input = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n";
        let (writer, peer) = tokio::io::duplex(32);
        drop(peer);
        let outcome = serve_streams(
            Arc::new(StoreSlot::new("unused-by-ping")),
            BufReader::new(&input[..]),
            writer,
        )
        .await;
        assert!(
            outcome.is_err(),
            "a failed response write reported a successful session"
        );
    }

    #[tokio::test]
    async fn audit_no_reply_follows_a_partially_failed_frame() {
        struct FailsOnce {
            calls: usize,
            bytes: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl tokio::io::AsyncWrite for FailsOnce {
            fn poll_write(
                mut self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                buffer: &[u8],
            ) -> std::task::Poll<std::io::Result<usize>> {
                self.calls += 1;
                if self.calls == 2 {
                    return std::task::Poll::Ready(Err(std::io::Error::other("write failed")));
                }
                let written = if self.calls == 1 { 1 } else { buffer.len() };
                self.bytes
                    .fetch_add(written, std::sync::atomic::Ordering::Relaxed);
                std::task::Poll::Ready(Ok(written))
            }
            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Ok(()))
            }
            fn poll_shutdown(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Ok(()))
            }
        }
        let bytes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let writer = tokio::sync::Mutex::new(super::ResponseWriter {
            stream: FailsOnce {
                calls: 0,
                bytes: bytes.clone(),
            },
            failed: false,
        });
        let frame = serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": {}});
        assert!(super::write_frame(&writer, &frame).await.is_err());
        assert!(
            super::write_frame(&writer, &frame).await.is_err(),
            "a second response was appended to an incomplete JSON frame"
        );
        assert_eq!(bytes.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn audit_a_nonreading_peer_cannot_hold_a_session_forever() {
        let input = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n";
        let (writer, mut peer) = tokio::io::duplex(1);
        // Keep the read side open but never consume the response.
        peer.shutdown().await.unwrap();
        let outcome = tokio::time::timeout(
            Duration::from_secs(7),
            serve_streams(
                Arc::new(StoreSlot::new("unused-by-ping")),
                BufReader::new(&input[..]),
                writer,
            ),
        )
        .await;
        assert!(
            outcome.is_ok(),
            "a nonreading peer retained the session past its write deadline"
        );
        assert!(
            outcome.unwrap().is_err(),
            "an undelivered response must fail the session"
        );
    }

    #[tokio::test]
    async fn audit_reaping_responses_preserves_a_partially_read_request() {
        use tokio::io::AsyncBufReadExt;
        let (client, server) = tokio::io::duplex(65_536);
        let (input, output) = tokio::io::split(server);
        let task = tokio::spawn(serve_streams(
            Arc::new(StoreSlot::new("unused-by-ping")),
            BufReader::with_capacity(17, input),
            output,
        ));
        let (read, mut write) = tokio::io::split(client);
        let mut lines = BufReader::new(read).lines();
        tokio::time::timeout(Duration::from_secs(5), async {
            write
                .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"ping\"}\n")
                .await
                .unwrap();
            for id in 1..=100 {
                // The next frame is held inside read_frame while the previous
                // request retires. Recreating that future loses this prefix.
                write.write_all(b"{\"jsonrpc\":\"2.0\",").await.unwrap();
                let line = lines.next_line().await.unwrap().unwrap();
                let response: serde_json::Value = serde_json::from_str(&line).unwrap();
                assert_eq!(response["id"], id - 1);
                for _ in 0..3 {
                    tokio::task::yield_now().await;
                }
                write
                    .write_all(format!("\"id\":{id},\"method\":\"ping\"}}\n").as_bytes())
                    .await
                    .unwrap();
            }
            write.shutdown().await.unwrap();
            let line = lines.next_line().await.unwrap().unwrap();
            let response: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(response["id"], 100);
            assert!(lines.next_line().await.unwrap().is_none());
            task.await.unwrap().unwrap();
        })
        .await
        .expect("partial-frame stress must finish with every id accounted for");
    }

    #[test]
    fn audit_aborted_session_handlers_cancel_their_queued_workers() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (release, wait) = std::sync::mpsc::channel();
            let (started, start) = tokio::sync::oneshot::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
            });
            start.await.unwrap();
            let store = Arc::new(devmap_store::Store::open_in_memory().unwrap());
            let session = Arc::new(super::Session::new(Arc::new(StoreSlot::ready("unused", store))));
            let active = session.clone();
            let handler = tokio::spawn(async move {
                super::handle_line_in(
                    &active,
                    r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"devmap_status"}}"#,
                )
                .await
            });
            let cancel = tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    if let Some(request) = session.in_flight.lock().unwrap().get("7") {
                        break request.cancel.clone();
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("handler must register its worker");
            handler.abort();
            assert!(handler.await.unwrap_err().is_cancelled());
            drop(session);
            let cancelled = cancel.is_cancelled();
            release.send(()).unwrap();
            blocker.await.unwrap();
            assert!(cancelled, "aborted async handler left its blocking worker uncancelled");
        });
    }
}

#[cfg(test)]
mod damage_recovery_tests {
    use super::{name_lane_damage, recover_from_damage, StoreSlot};

    /// The base is the untagged remainder: a corrupt error without the delta's
    /// tag is named as the lane's base snapshot, with the base's remedy; a
    /// tagged one is the delta's. (A real-file base-damage test is impossible:
    /// the lease seal refuses a written base before SQLite can say corrupt.)
    #[test]
    fn a_corrupt_error_is_the_deltas_only_when_the_delta_tagged_it() {
        let wt = Path::new("/lane/wt");
        let untagged = format!("{:#}", name_lane_damage(wt, corrupt()));
        assert!(untagged.contains("base.sqlite"), "{untagged}");
        assert!(untagged.contains("devmap seed --stacked"), "{untagged}");

        let delta_path = PathBuf::from("/lane/wt/.devmap/codeintel/delta.sqlite");
        let tagged = corrupt().context(devmap_store::DeltaDamaged {
            path: delta_path.clone(),
        });
        let tagged = format!("{:#}", name_lane_damage(wt, tagged));
        assert!(
            tagged.contains(&delta_path.display().to_string()),
            "{tagged}"
        );
        assert!(tagged.contains("devmap seed --sync-delta"), "{tagged}");
        assert!(!tagged.contains("base.sqlite"), "{tagged}");

        let other = anyhow::anyhow!("disk full");
        assert_eq!(format!("{}", name_lane_damage(wt, other)), "disk full");
    }

    use serde_json::json;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Instant;

    fn scratch(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "devmap-recover-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root.canonicalize().unwrap()
    }

    fn plant(root: &Path) -> PathBuf {
        let store = devmap_extract::paths::store_path(root);
        std::fs::create_dir_all(store.parent().unwrap()).unwrap();
        let _ = devmap_store::Store::open(&store).expect("create store");
        store.canonicalize().unwrap()
    }

    fn corrupt() -> anyhow::Error {
        anyhow::Error::from(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
            Some("database disk image is malformed".into()),
        ))
    }

    /// A store this slot opened itself, whose file is whole, reports corrupt
    /// (a handle holding pages the file no longer has): the entry is replaced
    /// by a fresh connection and the call answers.
    #[tokio::test]
    async fn an_opened_store_that_reports_corrupt_is_replaced_and_the_call_answers() {
        let root = scratch("opened");
        let db = plant(&root);
        let slot = StoreSlot::new(&db);
        let before = slot.get().expect("opens and caches");

        let arguments = json!({});
        let outcome = recover_from_damage(
            &slot,
            corrupt(),
            &db,
            root.clone(),
            ("devmap_status", Some(&arguments)),
            &devmap_query::Cancel::new(),
            Instant::now(),
        )
        .await;
        assert!(matches!(outcome, Ok(Ok(Ok(_)))), "{outcome:?}");

        let after = slot.get().expect("cached again");
        assert!(
            !Arc::ptr_eq(&before, &after),
            "the connection that saw damage must not be served again"
        );
        // Windows cannot delete a store file while a connection holds it open.
        drop((before, after, slot));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The retry reads the path the failed attempt named, not whatever the
    /// slot would resolve now: on an unpinned server the MCP roots can change
    /// between the attempt and its retry.
    #[test]
    fn a_reopen_reads_the_named_path_not_the_resolved_repository() {
        let (root_a, root_b) = (scratch("reopen-a"), scratch("reopen-b"));
        let (a, b) = (plant(&root_a), plant(&root_b));
        let slot = StoreSlot::resolving(None, root_b.clone(), None);
        slot.set_mcp_roots(vec![root_b.clone()]);
        let resolved = slot.get().expect("resolution picks b");
        assert_eq!(resolved.path(), Some(b.as_path()));

        let named = slot.reopen(&a).expect("reopens a by path");
        assert_eq!(named.path(), Some(a.as_path()));
        // Windows cannot delete a store file while a connection holds it open.
        drop((resolved, named, slot));
        std::fs::remove_dir_all(root_a).unwrap();
        std::fs::remove_dir_all(root_b).unwrap();
    }
}

#[cfg(test)]
mod cache_open_stat_and_poison_tests {
    use super::{handle_line, StoreSlot};
    use devmap_store::Store;
    use serde_json::{json, Value};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    struct ScratchDir(PathBuf);

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            devmap_store::db::set_generation_read_pause(None);
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch(tag: &str) -> ScratchDir {
        let root = std::env::temp_dir().join(format!(
            "devmap-mcp-slot-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        ScratchDir(root)
    }

    fn build_generations(root: &Path, count: usize) -> PathBuf {
        let store_path = devmap_extract::paths::store_path(root);
        std::fs::create_dir_all(store_path.parent().unwrap()).unwrap();
        let extraction = devmap_extract::extract_file("core.py", "def helper():\n    return 1\n");
        let extractions = vec![extraction];
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&extractions);
        let resolution = resolver.resolve_all(&extractions).unwrap();
        let analysis = devmap_analyze::analyze(&extractions, &resolution);
        let store = Store::open(&store_path).expect("create store");
        for _ in 0..count {
            store
                .save_generation(&extractions, &resolution, &analysis)
                .expect("generation");
        }
        store_path
    }

    #[test]
    fn steady_state_cache_open_costs_one_stat_and_unlink_rebuild_reopens() {
        let scratch_dir = scratch("stat-count");
        // Intentionally use the non-canonical `scratch_dir.0` (e.g. `/var/...`
        // symlink on macOS) as well as canonical paths so alias caching is
        // exercised on both.
        let root = scratch_dir.0.clone();
        let store_path = build_generations(&root, 2);

        let modes: Vec<(&str, StoreSlot, Option<String>)> = vec![
            ("pinned", StoreSlot::new(store_path.clone()), None),
            ("cwd", StoreSlot::resolving(None, root.clone(), None), None),
            (
                "root_pin",
                StoreSlot::resolving(
                    None,
                    scratch("stat-elsewhere").0.clone(),
                    Some(root.clone()),
                ),
                None,
            ),
            (
                "repo_path",
                StoreSlot::resolving(None, scratch("stat-repo-cwd").0.clone(), None),
                Some(root.display().to_string()),
            ),
        ];

        for (label, slot, repo_path) in &modes {
            let (first, _) = slot.open_for_call(repo_path.as_deref()).expect("cold open");
            assert_eq!(first.latest_generation_id().unwrap(), Some(2));

            let before = slot.stat_probes();
            for _ in 0..10 {
                let (hit, _) = slot
                    .open_for_call(repo_path.as_deref())
                    .expect("steady-state hit");
                assert!(Arc::ptr_eq(&first, &hit), "{label}: must reuse handle");
            }
            let after = slot.stat_probes();
            assert_eq!(
                after - before,
                10,
                "{label}: expected 1 stat probe per steady-state hit, got {} for 10 hits",
                after - before
            );
        }

        // Unlink + rebuild at the same path must evict and reopen on every mode.
        #[cfg(unix)]
        {
            let state_dir = store_path.parent().unwrap().parent().unwrap();
            std::fs::remove_dir_all(state_dir).unwrap();
            build_generations(&root, 1);

            for (label, slot, repo_path) in &modes {
                let (reopened, _) = slot
                    .open_for_call(repo_path.as_deref())
                    .expect("reopen after unlink+rebuild");
                assert_eq!(
                    reopened.latest_generation_id().unwrap(),
                    Some(1),
                    "{label}: must see rebuilt generation"
                );
                let before = slot.stat_probes();
                for _ in 0..5 {
                    let (hit, _) = slot
                        .open_for_call(repo_path.as_deref())
                        .expect("steady hit after reopen");
                    assert!(Arc::ptr_eq(&reopened, &hit));
                }
                assert_eq!(
                    slot.stat_probes() - before,
                    5,
                    "{label}: steady-state hits after reopen must cost 1 stat each"
                );
            }
        }

        // Pinned mode unlinked without replacement preserves explain_absence.
        // Unix only, like the unlink above: the slots above and this one hold
        // the store open, and Windows refuses to delete a file SQLite holds
        // (it opens without FILE_SHARE_DELETE; os error 32), so there a store
        // cannot be unlinked under a cached handle at all.
        #[cfg(unix)]
        {
            let pinned = StoreSlot::new(&store_path);
            pinned.open_for_call(None).expect("pinned cold open");
            std::fs::remove_file(&store_path).unwrap();
            let missing_err = pinned
                .open_for_call(None)
                .err()
                .expect("unlinked pinned store must report absence");
            assert!(missing_err.contains("no devmap index"), "{missing_err}");
        }
    }

    /// Put another store, of the same generation id, in `store_path`'s place.
    #[cfg(unix)]
    fn replace_store(store_path: &Path, other: &Path) {
        std::fs::rename(other, store_path).expect("replace store");
    }

    /// The file can be replaced between the identity check and the open. The
    /// handle is then on another file than the pool's, and must not read what
    /// was decoded from the old one, whichever path opened it.
    #[cfg(unix)]
    #[test]
    fn a_handle_opened_on_a_replaced_file_does_not_join_the_old_files_caches() {
        // A second handle of a pool that already has one.
        let scratch_dir = scratch("swap-reserved");
        let other_dir = scratch("swap-reserved-other");
        let store_path = build_generations(&scratch_dir.0, 1);
        let other = build_generations(&other_dir.0, 1);
        let slot = StoreSlot::new(&store_path);
        let first = slot.try_cache_checkout(&store_path).unwrap().unwrap();
        let old_edges = first.generation_edges().unwrap().expect("edges");
        {
            let store_path = store_path.clone();
            *slot.before_pooled_open.lock().unwrap() =
                Some(Box::new(move || replace_store(&store_path, &other)));
        }
        let second = slot.try_cache_checkout(&store_path).unwrap().unwrap();
        let new_edges = second.generation_edges().unwrap().expect("edges");
        assert!(
            !Arc::ptr_eq(&old_edges, &new_edges),
            "a handle on the new file answered from the old file's edges"
        );
        drop((first, second));
        let after = slot.try_cache_checkout(&store_path).unwrap().unwrap();
        assert!(!Arc::ptr_eq(
            &old_edges,
            &after.generation_edges().unwrap().expect("edges")
        ));

        // Two first opens at once, the file replaced between them.
        let scratch_dir = scratch("swap-cold");
        let other_dir = scratch("swap-cold-other");
        let store_path = build_generations(&scratch_dir.0, 1);
        let other = build_generations(&other_dir.0, 1);
        let slot = Arc::new(StoreSlot::new(&store_path));
        let racer = Arc::new(std::sync::Mutex::new(None));
        {
            let (store_path, racer) = (store_path.clone(), Arc::clone(&racer));
            let weak = Arc::downgrade(&slot);
            *slot.before_pooled_open.lock().unwrap() = Some(Box::new(move || {
                let slot = weak.upgrade().unwrap();
                let lease = slot.try_cache_checkout(&store_path).unwrap().unwrap();
                let edges = lease.generation_edges().unwrap().expect("edges");
                *racer.lock().unwrap() = Some((lease, edges));
                replace_store(&store_path, &other);
            }));
        }
        let late = slot.try_cache_checkout(&store_path).unwrap().unwrap();
        let (_lease, old_edges) = racer.lock().unwrap().take().expect("the racer opened");
        assert!(
            !Arc::ptr_eq(
                &old_edges,
                &late.generation_edges().unwrap().expect("edges")
            ),
            "a first open on the new file answered from the old file's edges"
        );
    }

    async fn call_status(slot: &Arc<StoreSlot>) -> Option<Value> {
        let frame = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "devmap_status", "arguments": {}}
        })
        .to_string();
        handle_line(slot, &frame).await
    }

    #[tokio::test]
    async fn poisoned_cached_store_is_evicted_and_next_query_recovers() {
        let scratch_dir = scratch("poison-evict");
        let root = scratch_dir.0.canonicalize().unwrap();
        let db = build_generations(&root, 1);
        let slot = Arc::new(StoreSlot::new(&db));

        // 1. Warm the cache and verify normal status succeeds.
        let before = slot.get().expect("warm cache");
        let ok_reply = call_status(&slot).await.expect("status reply");
        assert_eq!(ok_reply["result"]["isError"], json!(false), "{ok_reply}");

        // 2. Poison the cached Store's connection mutex directly (simulating a
        //    panic inside a lock_conn reader).
        static ARMED: AtomicBool = AtomicBool::new(false);
        fn panic_when_armed() {
            if ARMED.swap(false, Ordering::SeqCst) {
                panic!("deliberate poison while holding store conn");
            }
        }
        devmap_store::db::set_generation_read_pause(Some(panic_when_armed));
        ARMED.store(true, Ordering::SeqCst);
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = before.status("poison-test");
        }));
        devmap_store::db::set_generation_read_pause(None);
        assert!(poisoned.is_err(), "hook must have panicked");
        assert!(before.is_poisoned(), "cached store mutex must be poisoned");

        // 3. The next MCP query must detect & evict the poisoned store, reopen
        //    a fresh connection, and succeed.
        let recovered_reply = call_status(&slot).await.expect("recovered status reply");
        assert_eq!(
            recovered_reply["result"]["isError"],
            json!(false),
            "next query after poison must succeed: {recovered_reply}"
        );
        let after = slot.get().expect("fresh store cached");
        assert!(
            !Arc::ptr_eq(&before, &after),
            "poisoned store handle must have been evicted"
        );
        assert!(!after.is_poisoned(), "reopened store must be healthy");

        // 4. Also verify `recover_from_poison` (the mid-call seam when poison
        //    occurs after `cache_open`) evicts, reopens, and succeeds.
        let before_mid = slot.get().expect("cached store");
        let outcome = super::recover_from_poison(
            &slot,
            anyhow::anyhow!("store mutex poisoned — refusing to continue (fail-closed)"),
            &db,
            root.clone(),
            ("devmap_status", Some(&json!({}))),
            &devmap_query::Cancel::new(),
            std::time::Instant::now(),
        )
        .await;
        assert!(matches!(outcome, Ok(Ok(Ok(_)))), "{outcome:?}");
        let after_mid = slot.get().expect("fresh store after recover_from_poison");
        assert!(!Arc::ptr_eq(&before_mid, &after_mid));
        assert!(!after_mid.is_poisoned());
    }

    /// A cached lane whose merged-edge mutex a panic poisoned must not strand
    /// the worktree: the next call retires it at lookup and answers from a
    /// fresh lane, and the mid-call seam retries once on a fresh lane too.
    #[tokio::test]
    async fn poisoned_cached_lane_is_evicted_and_next_query_recovers() {
        let (root, lane) = crate::repo_scope::tests::setup_stacked_lane_fixture("mcp-poison");
        std::fs::write(
            lane.join("src/app.rs"),
            "pub fn alpha() -> usize { 2 }\npub fn gamma() -> usize { alpha() }\n",
        )
        .unwrap();
        {
            let mut writer = devmap_query::stacked::StackedStore::open(&lane).unwrap();
            writer.sync_worktree().unwrap();
        }
        let lane = lane.canonicalize().unwrap();
        let slot = Arc::new(
            StoreSlot::resolving(None, lane.clone(), None).with_tool_set(super::ToolSet::All),
        );
        let call_deps = |slot: Arc<StoreSlot>| async move {
            let frame = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {"name": "devmap_dependencies", "arguments": {"target": "src/app.rs::gamma"}}
            })
            .to_string();
            handle_line(&slot, &frame).await.expect("reply")
        };

        // 1. A dirty lane answers an edge query and stays cached.
        let ok_reply = call_deps(Arc::clone(&slot)).await;
        assert_eq!(ok_reply["result"]["isError"], json!(false), "{ok_reply}");
        let before = slot
            .lanes
            .open_for_call(&lane)
            .unwrap()
            .expect("the lane is leased");
        assert_eq!(slot.lanes.len(), 1);
        assert!(before.has_delta_changes(), "premise: the merge path runs");

        // 2. Poison the cached lane as a panic during an edge merge would.
        before.poison_merged_edges_for_test();
        assert!(before.is_poisoned());

        // 3. The next call must not be answered from the poisoned lane.
        let recovered = call_deps(Arc::clone(&slot)).await;
        assert_eq!(
            recovered["result"]["isError"],
            json!(false),
            "next query after lane poison must succeed: {recovered}"
        );
        let after = slot.lanes.open_for_call(&lane).unwrap().expect("leased");
        assert!(!Arc::ptr_eq(&before, &after), "poisoned lane was evicted");
        assert!(!after.is_poisoned());

        // 4. The mid-call seam: poison met after the lane was looked up. The
        //    lane is dropped, the base store keeps its cached connection, and
        //    the call is retried once.
        let attribution = slot.repository().expect("resolves the lane");
        let db = attribution.store.clone().expect("store path");
        let base_before = slot.get().expect("cached base store");
        let arguments = json!({"target": "src/app.rs::gamma"});
        let outcome = super::recover_from_lane_poison(
            &slot,
            anyhow::anyhow!("StackedStore merged_edges mutex poisoned"),
            &db,
            attribution.root.clone(),
            ("devmap_dependencies", Some(&arguments)),
            &devmap_query::Cancel::new(),
            std::time::Instant::now(),
        )
        .await;
        assert!(matches!(outcome, Ok(Ok(Ok(_)))), "{outcome:?}");
        let after_mid = slot.lanes.open_for_call(&lane).unwrap().expect("leased");
        assert!(
            !Arc::ptr_eq(&after, &after_mid),
            "the retry opened a new lane"
        );
        let base_after = slot.get().expect("cached base store");
        assert!(
            Arc::ptr_eq(&base_before, &base_after),
            "a lane-only poison must not evict the healthy base store"
        );

        drop((before, after, after_mid, base_before, base_after, slot));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parameter_contracts_match_devmap_query_constants() {
        let specs = super::tool_specs();
        let find = |name: &str| {
            specs
                .iter()
                .find(|t| t["name"] == name)
                .unwrap_or_else(|| panic!("missing tool {name}"))
                .clone()
        };

        // 1. ask and ask_evidence advertise min_confidence default 1.0, min_rung enum, and singular path/language aliases.
        for tool_name in ["devmap_ask", "devmap_ask_evidence"] {
            let props = &find(tool_name)["inputSchema"]["properties"];
            assert_eq!(
                props["min_confidence"]["default"],
                json!(devmap_query::params::ASK_DEFAULT_MIN_CONFIDENCE),
                "{tool_name} min_confidence default"
            );
            assert_eq!(
                props["min_rung"]["enum"],
                json!(devmap_query::params::RUNG_LABELS),
                "{tool_name} min_rung enum"
            );
            assert!(props["path"].is_object(), "{tool_name} missing path alias");
            assert!(
                props["language"].is_object(),
                "{tool_name} missing language alias"
            );
        }

        // 2. search and explore publish SYMBOL_KIND_LABELS on kind and kinds.items.
        for tool_name in ["devmap_search", "devmap_explore"] {
            let props = &find(tool_name)["inputSchema"]["properties"];
            assert_eq!(
                props["kind"]["enum"],
                json!(devmap_query::params::SYMBOL_KIND_LABELS),
                "{tool_name} kind enum"
            );
            assert_eq!(
                props["kinds"]["items"]["enum"],
                json!(devmap_query::params::SYMBOL_KIND_LABELS),
                "{tool_name} kinds.items enum"
            );
        }

        // 3. Traversal tools expose both min_confidence and min_rung and document file::symbol.
        for (tool_name, target_key) in [
            ("devmap_dependencies", "target"),
            ("devmap_impact", "target"),
            ("devmap_trace", "from"),
            ("devmap_neighbors", "targets"),
            ("devmap_affected_tests", "targets"),
        ] {
            let props = &find(tool_name)["inputSchema"]["properties"];
            assert_eq!(
                props["min_confidence"]["default"],
                json!(devmap_query::params::DEFAULT_MIN_CONFIDENCE),
                "{tool_name} min_confidence default"
            );
            assert_eq!(
                props["min_rung"]["enum"],
                json!(devmap_query::params::RUNG_LABELS),
                "{tool_name} min_rung enum"
            );
            let desc = props[target_key]["description"]
                .as_str()
                .expect("target description");
            assert!(
                desc.contains("file::symbol"),
                "{tool_name}.{target_key} description must document file::symbol: {desc}"
            );
        }

        // 4. neighbors advertises 100,000 budget cap, 2,000 default, and 32x fan-out warning.
        let neighbors_budget = &find("devmap_neighbors")["inputSchema"]["properties"]["budget"];
        assert_eq!(
            neighbors_budget["default"],
            json!(devmap_query::params::DEFAULT_TOKEN_BUDGET)
        );
        assert_eq!(
            neighbors_budget["maximum"],
            json!(devmap_query::params::MAX_TOKEN_BUDGET)
        );
        assert!(
            neighbors_budget["description"]
                .as_str()
                .unwrap()
                .contains("32x"),
            "neighbors budget must warn about 32x fan-out: {neighbors_budget}"
        );
    }

    #[test]
    fn schema_validation_enforces_rung_and_kind_enums_and_folds_ask_aliases() {
        // Invalid min_rung fails with the exact allowed list on traversal tools.
        for (tool, args) in [
            (
                "devmap_dependencies",
                json!({"target": "foo", "min_rung": "bogus"}),
            ),
            (
                "devmap_impact",
                json!({"target": "foo", "min_rung": "bogus"}),
            ),
            ("devmap_trace", json!({"from": "foo", "min_rung": "bogus"})),
            (
                "devmap_neighbors",
                json!({"targets": ["foo"], "min_rung": "bogus"}),
            ),
        ] {
            let err = super::to_ipc_command(tool, Some(&args))
                .expect_err("invalid min_rung must be refused");
            for label in devmap_query::params::RUNG_LABELS {
                assert!(
                    err.message.contains(label),
                    "{tool} error should list {label}: {}",
                    err.message
                );
            }
        }

        // kind and kinds remain case-insensitive at runtime while rejecting unknown kinds.
        assert!(super::to_ipc_command(
            "devmap_search",
            Some(&json!({"query": "foo", "kind": "Function"}))
        )
        .is_ok());
        assert!(super::to_ipc_command(
            "devmap_search",
            Some(&json!({"query": "foo", "kinds": ["Struct", "function"]}))
        )
        .is_ok());
        let bad_kind = super::to_ipc_command(
            "devmap_search",
            Some(&json!({"query": "foo", "kinds": ["not_a_kind"]})),
        )
        .expect_err("unknown kind in kinds array must be refused");
        assert!(
            bad_kind.message.contains("function"),
            "{}",
            bad_kind.message
        );

        // Singular path and language fold on ask_evidence.
        let cmd = super::to_ipc_command(
            "devmap_ask_evidence",
            Some(&json!({"query": "where is auth", "path": "src/auth", "language": "rust"})),
        )
        .expect("ask_evidence singular aliases must succeed");
        match cmd {
            crate::protocol::IpcCommand::AskEvidence {
                paths, languages, ..
            } => {
                assert_eq!(paths, vec!["src/auth".to_string()]);
                assert_eq!(languages, vec!["rust".to_string()]);
            }
            other => panic!("expected AskEvidence, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn heavy_mcp_commands_reuse_single_dedicated_worker_and_recover_from_panic() {
        use crate::IpcCommand;
        assert!(super::is_heavy_command(&IpcCommand::Ask {
            query: "q".into(),
            budget: 1000,
            min_confidence: Some(1.0),
            min_rung: None,
            paths: vec![],
            languages: vec![],
        }));
        assert!(super::is_heavy_command(&IpcCommand::AskEvidence {
            query: "q".into(),
            budget: 1000,
            min_confidence: Some(1.0),
            min_rung: None,
            paths: vec![],
            languages: vec![],
        }));
        assert!(!super::is_heavy_command(&IpcCommand::Search {
            query: "q".into(),
            budget: 1000,
            semantic: true,
            paths: vec![],
            languages: vec![],
            kinds: vec![],
        }));
        assert!(!super::is_heavy_command(&IpcCommand::Search {
            query: "q".into(),
            budget: 1000,
            semantic: false,
            paths: vec![],
            languages: vec![],
            kinds: vec![],
        }));
        assert!(!super::is_heavy_command(&IpcCommand::Status {
            summary: false,
            no_freshness_walk: false
        }));

        let rt = super::heavy_blocking_runtime().expect("heavy blocking runtime");
        let mut thread_ids = Vec::new();
        for _ in 0..4 {
            let (tid, name) = rt
                .spawn_blocking(|| {
                    (
                        std::thread::current().id(),
                        std::thread::current().name().unwrap_or("").to_string(),
                    )
                })
                .await
                .expect("heavy task join");
            assert_eq!(name, "devmap-mcp-heavy");
            thread_ids.push(tid);
        }
        assert!(
            thread_ids.iter().all(|id| *id == thread_ids[0]),
            "all sequential heavy MCP tasks must reuse one worker thread: {thread_ids:?}"
        );

        // Verify panic recovery on the dedicated single-thread executor.
        let panicked = rt
            .spawn_blocking(|| {
                panic!("deliberate heavy worker panic");
            })
            .await;
        assert!(
            panicked
                .as_ref()
                .is_err_and(tokio::task::JoinError::is_panic),
            "panic must be surfaced as JoinError::is_panic: {panicked:?}"
        );
        let recovered = rt
            .spawn_blocking(|| 42usize)
            .await
            .expect("worker recovered");
        assert_eq!(recovered, 42);
    }

    #[tokio::test]
    async fn sequential_ask_evidence_calls_hit_store_docstring_cache() {
        let scratch_dir = scratch("ask-evidence-cache");
        let root = scratch_dir.0.canonicalize().unwrap();
        let db = build_generations(&root, 1);
        let slot = Arc::new(StoreSlot::new(&db));

        let frame = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "devmap_ask_evidence",
                "arguments": {"query": "alpha", "budget": 2000}
            }
        })
        .to_string();

        // Four sequential calls must all succeed on the same cached store.
        let first_reply = handle_line(&slot, &frame).await.expect("call 1");
        assert_eq!(
            first_reply["result"]["isError"],
            json!(false),
            "{first_reply}"
        );
        let cached_store = slot.get().expect("cached store");
        let cached_docs_before = cached_store
            .latest_docstrings_until(&mut || false)
            .unwrap()
            .expect("cached docstrings");

        let normalize_payload = |reply: &Value| -> Value {
            let text = reply["result"]["content"][0]["text"]
                .as_str()
                .expect("text content");
            let mut payload: Value = serde_json::from_str(text).expect("valid JSON payload");
            if let Some(obj) = payload.as_object_mut() {
                obj.remove("source_freshness");
                if let Some(rt) = obj.get_mut("related_tests").and_then(Value::as_object_mut) {
                    rt.remove("source_freshness");
                }
            }
            payload
        };
        let first_payload = normalize_payload(&first_reply);

        for i in 2..=4 {
            let reply = handle_line(&slot, &frame).await.expect("sequential call");
            assert_eq!(
                reply["result"]["isError"],
                json!(false),
                "call {i} failed: {reply}"
            );
            assert_eq!(normalize_payload(&reply), first_payload);
        }

        let cached_docs_after = cached_store
            .latest_docstrings_until(&mut || false)
            .unwrap()
            .expect("cached docstrings after");
        assert!(
            Arc::ptr_eq(&cached_docs_before, &cached_docs_after),
            "sequential ask_evidence calls must reuse the cached generation docstrings"
        );
    }

    #[test]
    fn tool_success_sets_is_error_for_unbuilt_missing_or_schema_mismatch() {
        for (state, expect_error) in [
            (devmap_store::IndexState::Ready, false),
            (devmap_store::IndexState::Stale, false),
            (devmap_store::IndexState::Degraded, false),
            (devmap_store::IndexState::Unbuilt, true),
            (devmap_store::IndexState::MissingStore, true),
            (devmap_store::IndexState::SchemaMismatch, true),
        ] {
            let mut payload = json!({
                "items": [],
                "total": 0,
                "shown": 0,
                "hidden": 0,
                "truncated": false,
                "tokens_used": 0,
                "resolution": "available",
                "source_freshness": { "fresh": true },
                "index_state": state.as_str(),
            });
            if !state.is_ready() {
                payload["recovery_action"] =
                    serde_json::to_value(devmap_store::RecoveryAction::build_index()).unwrap();
            }
            let attribution = super::RepositoryRef {
                root: std::path::PathBuf::from("/tmp/repo"),
                store: Some(std::path::PathBuf::from("/tmp/repo/.devmap/devmap.sqlite")),
                resolved_from: "test",
            };
            let reply = super::tool_success(
                "devmap_dependencies",
                payload,
                &attribution,
                &[],
                false,
                super::ToolSet::All,
            );
            assert_eq!(
                reply["isError"],
                json!(expect_error),
                "unexpected isError for index_state={state}: {reply}"
            );
            assert_eq!(
                reply["structuredContent"]["index_state"],
                json!(state.as_str())
            );
            if state.is_ready() {
                assert!(
                    reply["structuredContent"].get("recovery_action").is_none(),
                    "ready response must omit recovery_action"
                );
            } else {
                assert!(
                    reply["structuredContent"]["recovery_action"]["command"].is_string(),
                    "non-ready response must include recovery_action"
                );
            }
        }
    }

    #[test]
    fn derive_store_fallback_health_reports_degraded_for_damaged_fts_obsolete_extraction_and_resolver_mismatch(
    ) {
        let payload = json!({ "ok": true });
        let make_target = |db: &std::path::Path, root: &std::path::Path| {
            let slot = StoreSlot::new(db);
            let store = slot.get().expect("checkout store");
            let lease = crate::repo_scope::StoreLease::detached(store);
            let attr = super::RepositoryRef {
                root: root.to_path_buf(),
                store: Some(db.to_path_buf()),
                resolved_from: "test",
            };
            super::CheckedOutTarget::Store(lease, attr)
        };

        // 1. Healthy fresh store reports Ready with no recovery_action and reuses cache.
        let scratch_ok = scratch("fallback-health-ok");
        let root_ok = scratch_ok.0.canonicalize().unwrap();
        let db_ok = build_generations(&root_ok, 1);
        let target_ok = make_target(&db_ok, &root_ok);
        let verdict1 = super::derive_store_fallback_health(&target_ok, &payload).unwrap();
        assert_eq!(verdict1.index_state, devmap_store::IndexState::Ready);
        assert!(verdict1.recovery_action.is_none());
        let probes_after_first = match &target_ok {
            super::CheckedOutTarget::Store(lease, _) => lease.store_health_probe_calls(),
            super::CheckedOutTarget::WorkspaceOnly(_) => unreachable!(),
        };
        assert_eq!(probes_after_first, 1);
        let verdict2 = super::derive_store_fallback_health(&target_ok, &payload).unwrap();
        assert_eq!(verdict2.index_state, devmap_store::IndexState::Ready);
        let probes_after_second = match &target_ok {
            super::CheckedOutTarget::Store(lease, _) => lease.store_health_probe_calls(),
            super::CheckedOutTarget::WorkspaceOnly(_) => unreachable!(),
        };
        assert_eq!(
            probes_after_second, probes_after_first,
            "repeated MCP fallback health checks on unchanged generation must hit cache"
        );

        // Stale payload on healthy store preserves IndexState::Stale.
        let stale_payload = json!({ "source_freshness": { "fresh": false } });
        let stale_verdict =
            super::derive_store_fallback_health(&target_ok, &stale_payload).unwrap();
        assert_eq!(stale_verdict.index_state, devmap_store::IndexState::Stale);
        assert!(stale_verdict.recovery_action.is_some());

        // 2. Unbuilt store preserves IndexState::Unbuilt.
        let scratch_unbuilt = scratch("fallback-health-unbuilt");
        let root_unbuilt = scratch_unbuilt.0.canonicalize().unwrap();
        let db_unbuilt = root_unbuilt.join(".devmap").join("devmap.sqlite");
        std::fs::create_dir_all(db_unbuilt.parent().unwrap()).unwrap();
        let _ = devmap_store::Store::open(&db_unbuilt).unwrap();
        let target_unbuilt = make_target(&db_unbuilt, &root_unbuilt);
        let unbuilt_verdict =
            super::derive_store_fallback_health(&target_unbuilt, &payload).unwrap();
        assert_eq!(
            unbuilt_verdict.index_state,
            devmap_store::IndexState::Unbuilt
        );
        assert!(unbuilt_verdict.recovery_action.is_some());

        // 3. Damaged FTS index reports IndexState::Degraded with recovery_action.
        let scratch_fts = scratch("fallback-health-fts");
        let root_fts = scratch_fts.0.canonicalize().unwrap();
        let db_fts = build_generations(&root_fts, 1);
        let raw = rusqlite::Connection::open(&db_fts).unwrap();
        raw.execute("DELETE FROM nodes_fts", []).unwrap();
        drop(raw);
        let target_fts = make_target(&db_fts, &root_fts);
        let fts_verdict = super::derive_store_fallback_health(&target_fts, &payload).unwrap();
        assert_eq!(
            fts_verdict.index_state,
            devmap_store::IndexState::Degraded,
            "damaged FTS index must report Degraded in MCP fallback health"
        );
        assert!(fts_verdict.recovery_action.is_some());

        // 4. Obsolete extraction payload reports IndexState::Degraded with recovery_action.
        let scratch_ext = scratch("fallback-health-ext");
        let root_ext = scratch_ext.0.canonicalize().unwrap();
        let db_ext = build_generations(&root_ext, 1);
        let raw = rusqlite::Connection::open(&db_ext).unwrap();
        raw.execute(
            "UPDATE file_payloads SET grammar_version = 'obsolete-0'",
            [],
        )
        .unwrap();
        drop(raw);
        let target_ext = make_target(&db_ext, &root_ext);
        let ext_verdict = super::derive_store_fallback_health(&target_ext, &payload).unwrap();
        assert_eq!(
            ext_verdict.index_state,
            devmap_store::IndexState::Degraded,
            "obsolete extraction payload must report Degraded in MCP fallback health"
        );
        assert!(ext_verdict.recovery_action.is_some());

        // 5. Resolver stamp mismatch reports IndexState::Degraded with recovery_action.
        let scratch_res = scratch("fallback-health-resolver");
        let root_res = scratch_res.0.canonicalize().unwrap();
        let db_res = build_generations(&root_res, 1);
        let raw = rusqlite::Connection::open(&db_res).unwrap();
        raw.execute(
            "UPDATE generations SET analysis_json = json_set(analysis_json, '$.resolver_epoch', '0')",
            [],
        )
        .unwrap();
        drop(raw);
        let target_res = make_target(&db_res, &root_res);
        let res_verdict = super::derive_store_fallback_health(&target_res, &payload).unwrap();
        assert_eq!(
            res_verdict.index_state,
            devmap_store::IndexState::Degraded,
            "resolver stamp mismatch must report Degraded in MCP fallback health"
        );
        assert!(res_verdict.recovery_action.is_some());
    }

    #[test]
    fn output_schemas_publish_index_state_and_recovery_action() {
        let mut checked = Vec::new();
        for (name, cmd) in super::TOOLS
            .iter()
            .map(|t| (t.name, t.cmd))
            .chain(std::iter::once(super::EXP_CONTEXT_PACK_TOOL))
        {
            let schema = super::describe_output(cmd);
            let props = schema["properties"]
                .as_object()
                .expect("output schema must have properties object");
            let required = schema["required"]
                .as_array()
                .expect("output schema must have required array");
            assert!(
                props.contains_key("index_state"),
                "{name} ({cmd}) outputSchema must include index_state"
            );
            assert!(
                required.iter().any(|v| v.as_str() == Some("index_state")),
                "{name} ({cmd}) outputSchema must require index_state"
            );
            assert!(
                props.contains_key("recovery_action"),
                "{name} ({cmd}) outputSchema must include recovery_action"
            );
            assert!(
                !required
                    .iter()
                    .any(|v| v.as_str() == Some("recovery_action")),
                "{name} ({cmd}) outputSchema must keep recovery_action optional"
            );
            checked.push(cmd);
        }

        assert_eq!(
            checked.len(),
            super::TOOLS.len() + 1,
            "every single MCP tool (including experimental context_pack) must be verified"
        );
        assert!(
            checked.contains(&"semantic_conflicts"),
            "semantic_conflicts must be covered by outputSchema check"
        );
        assert!(
            checked.contains(&"merge_queue_plan"),
            "merge_queue_plan must be covered by outputSchema check"
        );

        let attribution = json!({
            "root": "/tmp/repo",
            "store": "/tmp/repo/.devmap/devmap.sqlite",
            "resolved_from": "test",
        });

        let mut sc_report = devmap_query::SemanticConflictsReport::degraded(
            "branch-a",
            "branch-b",
            None,
            "CSR graph sidecar unavailable",
        );
        sc_report.index_state = devmap_store::IndexState::Unbuilt;
        sc_report.recovery_action = Some(devmap_store::RecoveryAction::build_index());
        let mut sc_val = serde_json::to_value(&sc_report).unwrap();
        sc_val["repository"] = attribution.clone();
        assert_eq!(
            super::structured_content_violation("devmap_semantic_conflicts", &sc_val),
            None
        );

        let mut mq_report = devmap_query::MergeQueuePlanReport::degraded(
            &["branch-a".to_string(), "branch-b".to_string()],
            None,
            "CSR graph sidecar unavailable",
        );
        mq_report.index_state = devmap_store::IndexState::Unbuilt;
        mq_report.recovery_action = Some(devmap_store::RecoveryAction::build_index());
        let mut mq_val = serde_json::to_value(&mq_report).unwrap();
        mq_val["repository"] = attribution;
        assert_eq!(
            super::structured_content_violation("devmap_merge_queue_plan", &mq_val),
            None
        );
    }

    #[test]
    fn composite_tools_publish_and_validate_composite_completeness_contract() {
        let attribution = json!({
            "root": "/tmp/repo",
            "store": "/tmp/repo/.devmap/devmap.sqlite",
            "resolved_from": "test",
        });

        for (tool_name, cmd) in [
            ("devmap_neighbors", "neighbors"),
            ("devmap_bloat", "bloat"),
            ("devmap_intel", "intel"),
        ] {
            let schema = super::describe_output(cmd);
            let props = schema["properties"]
                .as_object()
                .expect("output schema must have properties object");
            let required = schema["required"]
                .as_array()
                .expect("output schema must have required array");

            for field in [
                "truncated",
                "walk_incomplete",
                "honesty",
                "source_freshness",
            ] {
                assert!(
                    props.contains_key(field),
                    "{tool_name} ({cmd}) outputSchema must declare {field}"
                );
            }
            for field in ["truncated", "source_freshness"] {
                assert!(
                    required.iter().any(|v| v.as_str() == Some(field)),
                    "{tool_name} ({cmd}) outputSchema must require {field}"
                );
            }
            for field in ["walk_incomplete", "honesty"] {
                assert!(
                    !required.iter().any(|v| v.as_str() == Some(field)),
                    "{tool_name} ({cmd}) outputSchema must keep {field} optional"
                );
            }
        }

        // Verify serialized NeighborsReport, BloatReport, and GraphIntelReport payloads
        // conform to their published MCP outputSchemas in both clean and degraded states.
        let clean_neighbors = devmap_query::NeighborsReport::from_entries(Vec::new());
        let mut clean_neighbors_val = serde_json::to_value(&clean_neighbors).unwrap();
        clean_neighbors_val["repository"] = attribution.clone();
        assert_eq!(
            super::structured_content_violation("devmap_neighbors", &clean_neighbors_val),
            None
        );
        assert_eq!(clean_neighbors_val["truncated"], json!(false));
        assert!(clean_neighbors_val["source_freshness"].is_object());
        assert!(clean_neighbors_val.get("walk_incomplete").is_none());
        assert!(clean_neighbors_val.get("honesty").is_none());

        let store = devmap_store::Store::open_in_memory().unwrap();
        let engine = devmap_query::StoreQueryEngine::new(&store);

        let bloat = engine.bloat(2000, None, None, None, false).unwrap();
        let mut bloat_val = serde_json::to_value(&bloat).unwrap();
        bloat_val["repository"] = attribution.clone();
        assert_eq!(
            super::structured_content_violation("devmap_bloat", &bloat_val),
            None
        );
        assert_eq!(bloat_val["truncated"], json!(false));
        assert!(bloat_val["source_freshness"].is_object());

        let mut degraded_intel = engine.graph_intel(2000, None, None).unwrap();
        degraded_intel.hotspots.truncated = true;
        degraded_intel
            .hotspots
            .add_honesty_caveat(devmap_query::HonestyCaveat::coverage_gap(
                devmap_query::HonestyCategory::CoverageGap,
                None,
                "git churn history window was truncated",
            ));
        degraded_intel.completeness = devmap_query::CompositeCompleteness::from_responses([
            devmap_query::ResponseCompleteness::from(&degraded_intel.god_nodes),
            devmap_query::ResponseCompleteness::from(&degraded_intel.circular_imports),
            devmap_query::ResponseCompleteness::from(&degraded_intel.hotspots),
        ]);
        let mut intel_val = serde_json::to_value(&degraded_intel).unwrap();
        intel_val["repository"] = attribution;
        assert_eq!(
            super::structured_content_violation("devmap_intel", &intel_val),
            None
        );
        assert_eq!(intel_val["truncated"], json!(true));
        assert!(intel_val["walk_incomplete"]
            .as_str()
            .is_some_and(|s| s.contains("git churn history window was truncated")));
        assert_eq!(
            intel_val["honesty"]["caveats"].as_array().map(Vec::len),
            Some(1)
        );
    }

    #[test]
    fn output_schemas_enforce_composite_completeness_gate() {
        // Every check and composite tool that embeds `CompositeCompleteness`
        // must publish top-level `truncated`, `source_freshness`,
        // `walk_incomplete`, and `honesty` via
        // `with_composite_completeness_schema`.
        const COMPOSITE_AND_CHECK_TOOLS: &[&str] = &[
            "neighbors",
            "bloat",
            "intel",
            "diagnostics",
            "preview",
            "affected",
            "diff_check",
            "arch_check",
            "explore",
            "literals",
        ];

        // Explicit, documented exemption list for non-composite utility tools
        // and single-`Response` / custom-envelope tools that do not embed
        // `CompositeCompleteness`. Adding a new tool to `TOOLS` without
        // classifying it here or in `COMPOSITE_AND_CHECK_TOOLS` fails this gate.
        const EXEMPT_NON_COMPOSITE_TOOLS: &[&str] = &[
            // Utility / metadata tool
            "status",
            // Single-`Response<T>` tools (already serialize Response completeness fields directly)
            "search",
            "ask",
            "deps",
            "impact",
            "trace",
            "dead",
            "blast",
            "routes",
            "api_impact",
            "cypher",
            // Specialized single-report / external-crate / workspace fan-out envelopes
            "ask_evidence",
            "skeleton",
            "clones",
            "doc_drift",
            "suspects",
            "workspace_search",
            "workspace_links",
            "federate_impact",
            "architecture",
            "semantic_conflicts",
            "merge_queue_plan",
            "workspace_clones",
            "workspace_dead",
            "access",
            "writers",
            "breaking_check",
            "shape_check",
            "repo_map",
            // Experimental context_pack tool
            "context_pack",
        ];

        let mut checked = Vec::new();
        for (name, cmd) in super::TOOLS
            .iter()
            .map(|t| (t.name, t.cmd))
            .chain(std::iter::once(super::EXP_CONTEXT_PACK_TOOL))
        {
            let is_composite = COMPOSITE_AND_CHECK_TOOLS.contains(&cmd);
            let is_exempt = EXEMPT_NON_COMPOSITE_TOOLS.contains(&cmd);
            assert!(
                is_composite ^ is_exempt,
                "MCP tool `{name}` (`{cmd}`) must be classified in exactly one of \
                 COMPOSITE_AND_CHECK_TOOLS or EXEMPT_NON_COMPOSITE_TOOLS \
                 (is_composite={is_composite}, is_exempt={is_exempt})"
            );

            if is_composite {
                let schema = super::describe_output(cmd);
                let props = schema["properties"]
                    .as_object()
                    .expect("output schema must have properties object");
                let required = schema["required"]
                    .as_array()
                    .expect("output schema must have required array");

                for field in [
                    "truncated",
                    "source_freshness",
                    "walk_incomplete",
                    "honesty",
                ] {
                    assert!(
                        props.contains_key(field),
                        "{name} ({cmd}) outputSchema must declare top-level `{field}` via with_composite_completeness_schema"
                    );
                }
                for req_field in ["truncated", "source_freshness"] {
                    assert!(
                        required.iter().any(|v| v.as_str() == Some(req_field)),
                        "{name} ({cmd}) outputSchema must require `{req_field}`"
                    );
                }
                for opt_field in ["walk_incomplete", "honesty"] {
                    assert!(
                        !required.iter().any(|v| v.as_str() == Some(opt_field)),
                        "{name} ({cmd}) outputSchema must keep `{opt_field}` optional so clean answers omit it"
                    );
                }
            }
            checked.push(cmd);
        }

        assert_eq!(
            checked.len(),
            super::TOOLS.len() + 1,
            "every single MCP tool (including experimental context_pack) must be classified"
        );
        for cmd in COMPOSITE_AND_CHECK_TOOLS {
            assert!(
                checked.contains(cmd),
                "stale entry `{cmd}` in COMPOSITE_AND_CHECK_TOOLS"
            );
        }
        for cmd in EXEMPT_NON_COMPOSITE_TOOLS {
            assert!(
                checked.contains(cmd),
                "stale entry `{cmd}` in EXEMPT_NON_COMPOSITE_TOOLS"
            );
        }

        // Validate live serialized payloads for all five newly covered tools against their outputSchema.
        let attribution = json!({
            "root": "/tmp/repo",
            "store": "/tmp/repo/.devmap/devmap.sqlite",
            "resolved_from": "test",
        });
        let store = devmap_store::Store::open_in_memory().unwrap();
        let engine = devmap_query::StoreQueryEngine::new(&store);

        let arch = engine
            .arch_check(&devmap_query::ArchCheckOptions::default())
            .unwrap();
        let mut arch_val = serde_json::to_value(&arch).unwrap();
        arch_val["repository"] = attribution.clone();
        assert_eq!(
            super::structured_content_violation("devmap_arch_check", &arch_val),
            None
        );

        let diff = devmap_query::DiffCheckReport::unbuilt(
            "HEAD~1",
            devmap_store::RecoveryAction::build_index(),
        );
        let mut diff_val = serde_json::to_value(&diff).unwrap();
        diff_val["repository"] = attribution.clone();
        assert_eq!(
            super::structured_content_violation("devmap_diff_check", &diff_val),
            None
        );

        let diag = engine
            .diagnostics_with_options(2000, &devmap_query::DiagnosticsOptions::default())
            .unwrap();
        let mut diag_val = serde_json::to_value(&diag).unwrap();
        diag_val["check"] = json!("snapshot");
        diag_val["repository"] = attribution.clone();
        assert_eq!(
            super::structured_content_violation("devmap_diagnostics", &diag_val),
            None
        );

        let affected = engine
            .affected_tests(&["missing_sym".to_string()], 2000, 0.0, 2)
            .unwrap();
        let mut affected_val = serde_json::to_value(&affected).unwrap();
        affected_val["repository"] = attribution.clone();
        assert_eq!(
            super::structured_content_violation("devmap_affected_tests", &affected_val),
            None
        );

        let preview = engine
            .preview("src/demo.py", "def f():\n    return 1\n", 2000, 0.5)
            .unwrap();
        let mut preview_val = serde_json::to_value(&preview).unwrap();
        preview_val["repository"] = attribution.clone();
        assert_eq!(
            super::structured_content_violation("devmap_preview", &preview_val),
            None
        );

        let explore = engine.explore("missing_sym", 5, 2000, 0.0, 2).unwrap();
        let mut explore_val = serde_json::to_value(&explore).unwrap();
        explore_val["repository"] = attribution.clone();
        assert_eq!(
            super::structured_content_violation("devmap_explore", &explore_val),
            None
        );

        let literals = engine.literals("missing_lit", false, 2000).unwrap();
        let mut literals_val = serde_json::to_value(&literals).unwrap();
        literals_val["repository"] = attribution;
        assert_eq!(
            super::structured_content_violation("devmap_literals", &literals_val),
            None
        );
    }

    #[test]
    fn value_has_error_index_state_walks_bloat_and_intel_nested_envelopes() {
        let states = [
            ("missing_store", true),
            ("unbuilt", true),
            ("schema_mismatch", true),
            ("ready", false),
            ("stale", false),
            ("degraded", false),
        ];

        for (state, expect_error) in states {
            let bloat_oversized = json!({
                "oversized_symbols": { "index_state": state, "items": [] },
                "god_files": { "index_state": "ready", "items": [] },
            });
            assert_eq!(
                super::value_has_error_index_state(&bloat_oversized),
                expect_error,
                "BloatReport.oversized_symbols index_state={state}"
            );

            let bloat_god_files = json!({
                "oversized_symbols": { "index_state": "ready", "items": [] },
                "god_files": { "index_state": state, "items": [] },
            });
            assert_eq!(
                super::value_has_error_index_state(&bloat_god_files),
                expect_error,
                "BloatReport.god_files index_state={state}"
            );

            for key in ["god_nodes", "circular_imports", "hotspots"] {
                let mut intel = json!({
                    "god_nodes": { "index_state": "ready", "items": [] },
                    "circular_imports": { "index_state": "ready", "items": [] },
                    "hotspots": { "index_state": "ready", "items": [] },
                });
                intel[key]["index_state"] = json!(state);
                assert_eq!(
                    super::value_has_error_index_state(&intel),
                    expect_error,
                    "GraphIntelReport.{key} index_state={state}"
                );
            }
        }

        // Depth bound: depth 4 is checked, depth 5 is ignored.
        let at_depth_4 = json!({ "a": { "b": { "c": { "d": { "index_state": "unbuilt" } } } } });
        let at_depth_5 =
            json!({ "a": { "b": { "c": { "d": { "e": { "index_state": "unbuilt" } } } } } });
        assert!(super::value_has_error_index_state(&at_depth_4));
        assert!(!super::value_has_error_index_state(&at_depth_5));
    }

    #[tokio::test]
    async fn unbuilt_store_all_seven_index_backed_tools_fail_closed() {
        let scratch_dir = scratch("unbuilt-seven-tools");
        let root = scratch_dir.0.canonicalize().unwrap();
        let db = root.join(".devmap").join("devmap.sqlite");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        // Open an empty store with 0 persisted generations (unbuilt).
        let _store = devmap_store::Store::open(&db).unwrap();
        let slot = Arc::new(StoreSlot::new(&db).with_tool_set(super::ToolSet::All));

        // Every tool — including status — promotes isError: true when index_state is unbuilt.
        let status_reply = call_status(&slot).await.expect("status reply");
        assert_eq!(
            status_reply["result"]["isError"],
            json!(true),
            "devmap_status must promote isError: true on unbuilt store: {status_reply}"
        );
        assert_eq!(
            status_reply["result"]["structuredContent"]["index_state"],
            json!("unbuilt"),
            "devmap_status must report index_state='unbuilt' on unbuilt store: {status_reply}"
        );

        let cases: [(&str, Value); 7] = [
            ("devmap_bloat", json!({})),
            ("devmap_intel", json!({})),
            ("devmap_arch_check", json!({})),
            ("devmap_doc_drift", json!({})),
            ("devmap_access", json!({"target": "Foo"})),
            ("devmap_writers", json!({"target": "Foo"})),
            ("devmap_diagnostics", json!({"check": "graph_health"})),
        ];

        let mut failures = Vec::new();
        for (tool, args) in cases {
            let frame = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {"name": tool, "arguments": args}
            })
            .to_string();
            let reply = handle_line(&slot, &frame)
                .await
                .unwrap_or_else(|| panic!("{tool} returned no frame"));
            let result = &reply["result"];
            if result["isError"] != json!(true) {
                failures.push(format!(
                    "{tool}: expected isError == true, got {:?}",
                    result["isError"]
                ));
            }
            let sc = &result["structuredContent"];
            if !sc.is_object() {
                failures.push(format!(
                    "{tool}: missing structuredContent object: {result}"
                ));
                continue;
            }
            if let Some(violation) = super::structured_content_violation(tool, sc) {
                failures.push(format!("{tool}: outputSchema violation: {violation}"));
            }
            if tool == "devmap_arch_check" {
                if sc["passed"] != json!(false) {
                    failures.push(format!(
                        "{tool}: expected structuredContent.passed == false, got {:?}",
                        sc["passed"]
                    ));
                }
                if sc["available"] != json!(false) {
                    failures.push(format!(
                        "{tool}: expected structuredContent.available == false, got {:?}",
                        sc["available"]
                    ));
                }
            }
        }

        assert!(
            failures.is_empty(),
            "unbuilt-store contract failures ({}):\n{}",
            failures.len(),
            failures.join("\n")
        );
    }

    #[tokio::test]
    async fn unbuilt_store_semantic_conflicts_and_merge_queue_plan_fail_closed() {
        let scratch_dir = scratch("unbuilt-conflicts-and-merge-queue");
        let root = scratch_dir.0.canonicalize().unwrap();
        let db = root.join(".devmap").join("devmap.sqlite");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let _store = devmap_store::Store::open(&db).unwrap();
        let slot = Arc::new(StoreSlot::new(&db).with_tool_set(super::ToolSet::All));

        let cases: [(&str, Value); 2] = [
            (
                "devmap_semantic_conflicts",
                json!({"target_a": "branch-a", "target_b": "branch-b"}),
            ),
            (
                "devmap_merge_queue_plan",
                json!({"targets": ["branch-a", "branch-b"]}),
            ),
        ];

        for (tool, args) in cases {
            let frame = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {"name": tool, "arguments": args}
            })
            .to_string();
            let reply = handle_line(&slot, &frame)
                .await
                .unwrap_or_else(|| panic!("{tool} returned no frame"));
            let result = &reply["result"];
            assert_eq!(
                result["isError"],
                json!(true),
                "{tool} must return isError: true on unbuilt store: {reply}"
            );
            let sc = &result["structuredContent"];
            assert_eq!(
                sc["index_state"],
                json!("unbuilt"),
                "{tool} must report index_state == unbuilt: {sc}"
            );
            assert!(
                sc["recovery_action"]["command"].is_string(),
                "{tool} must include recovery_action.command on unbuilt store: {sc}"
            );
            assert_eq!(
                sc["verified"],
                json!(false),
                "{tool} must report verified == false on unbuilt store: {sc}"
            );
            assert_eq!(
                super::structured_content_violation(tool, sc),
                None,
                "{tool} output must conform to its published outputSchema: {sc}"
            );
        }
    }

    #[test]
    fn tool_success_caps_text_mirror_and_trims_oversized_arrays_passing_schema() {
        use super::{
            oversized_result_refusal, structured_content_violation, tool_success, MAX_RESULT_BYTES,
        };
        use crate::repo_scope::RepositoryRef;

        let attribution = RepositoryRef {
            root: "/tmp/repo".into(),
            store: Some("/tmp/repo/.devmap/devmap.sqlite".into()),
            resolved_from: "explicit",
        };
        // 1. Medium payload (> 64 KiB): unified default budget trims once so
        //    `content[0].text` and `structuredContent` are identical, stay
        //    under 64 KiB, and pass schema validation.
        let medium_items: Vec<Value> = (0..100)
            .map(|i| json!({"name": format!("sym_{i}"), "source_span": "a".repeat(4000)}))
            .collect();
        let medium = json!({
            "items": medium_items,
            "shown": 100,
            "hidden": 0,
            "total": 100,
            "truncated": false,
            "tokens_used": 1000,
            "resolution": "Available",
            "index_state": "ready",
            "source_freshness": {"fresh": null, "reason": "not verified in this unit test"},
        });
        let medium_res = tool_success(
            "devmap_search",
            medium.clone(),
            &attribution,
            &[],
            true,
            super::ToolSet::All,
        );
        assert_eq!(medium_res["isError"], json!(false), "{medium_res}");
        let text = medium_res["content"][0]["text"].as_str().unwrap();
        assert!(
            text.len() <= devmap_wire_budget::DEFAULT_MCP_RESULT_BYTES,
            "default text payload was {} bytes (limit {})",
            text.len(),
            devmap_wire_budget::DEFAULT_MCP_RESULT_BYTES
        );
        let parsed_text: Value = serde_json::from_str(text).unwrap();
        let medium_sc = &medium_res["structuredContent"];
        assert_eq!(
            &parsed_text, medium_sc,
            "content[0].text and structuredContent must serialize the exact same fitted payload"
        );
        let medium_kept = medium_sc["items"].as_array().unwrap().len() as u64;
        assert!(
            medium_kept < 100,
            "medium payload over 64 KiB must be trimmed"
        );
        assert_eq!(medium_sc["shown"].as_u64().unwrap(), medium_kept);
        assert_eq!(medium_sc["hidden"].as_u64().unwrap(), 100 - medium_kept);
        assert_eq!(medium_sc["truncated"], json!(true));
        assert!(medium_sc[devmap_wire_budget::TRUNCATION_KEY].is_object());
        assert!(
            structured_content_violation("devmap_search", medium_sc).is_none(),
            "trimmed medium structuredContent must pass outputSchema validation"
        );

        // 1b. Explicit larger budget raises the unified single-copy cap while
        //     keeping `content[0].text` and `structuredContent` identical.
        let explicit_res = super::tool_success_with_workspaces(
            "devmap_search",
            medium,
            &attribution,
            &[],
            &[],
            true,
            super::ToolSet::All,
            None,
            Some(50_000),
        );
        assert_eq!(explicit_res["isError"], json!(false), "{explicit_res}");
        let explicit_text = explicit_res["content"][0]["text"].as_str().unwrap();
        assert!(
            explicit_text.len() > devmap_wire_budget::DEFAULT_MCP_RESULT_BYTES
                && explicit_text.len() <= 50_000 * devmap_query::BYTES_PER_TOKEN as usize,
            "explicit budget text was {} bytes",
            explicit_text.len()
        );
        assert_eq!(
            serde_json::from_str::<Value>(explicit_text).unwrap(),
            explicit_res["structuredContent"]
        );

        // 2. Oversized payload (> 8 MiB) with cuttable array: trimmed to fit,
        //    shown + hidden == total, passes structured_content_violation, and
        //    carries result_truncation with tool-accurate retry_guidance.
        let huge_items: Vec<Value> = (0..200)
            .map(|i| json!({"name": format!("sym_{i}"), "source_span": "x".repeat(50_000)}))
            .collect();
        let huge = json!({
            "items": huge_items,
            "shown": 200,
            "hidden": 0,
            "total": 200,
            "truncated": false,
            "tokens_used": 99_000,
            "resolution": "Available",
            "index_state": "ready",
            "source_freshness": {"fresh": null, "reason": "not verified in this unit test"},
        });
        let huge_res = tool_success(
            "devmap_search",
            huge,
            &attribution,
            &[],
            true,
            super::ToolSet::All,
        );
        assert_eq!(huge_res["isError"], json!(false), "{huge_res}");
        let sc = &huge_res["structuredContent"];
        let kept = sc["items"].as_array().unwrap().len() as u64;
        assert!(kept < 200, "oversized items must be trimmed");
        assert_eq!(sc["shown"].as_u64().unwrap(), kept);
        assert_eq!(sc["hidden"].as_u64().unwrap(), 200 - kept);
        assert_eq!(sc["truncated"], json!(true));
        let guidance = sc[devmap_wire_budget::TRUNCATION_KEY]["retry_guidance"]
            .as_str()
            .unwrap();
        assert!(guidance.contains("`budget`"), "{guidance}");
        assert!(guidance.contains("`paths`"), "{guidance}");
        assert!(
            structured_content_violation("devmap_search", sc).is_none(),
            "trimmed structuredContent must pass outputSchema validation"
        );
        assert!(oversized_result_refusal("devmap_search", &huge_res).is_none());

        // 3. Uncuttable oversized payload (> 8 MiB, giant string with no list):
        //    refused with tool-accurate narrowing parameters.
        let uncuttable_cypher = json!({
            "query": "MATCH (a)->(b) RETURN a, b",
            "rows": [],
            "shown": 0,
            "total": 0,
            "truncated": false,
            "giant": "z".repeat(MAX_RESULT_BYTES + 1024),
        });
        let refused = tool_success(
            "devmap_cypher",
            uncuttable_cypher,
            &attribution,
            &[],
            true,
            super::ToolSet::All,
        );
        assert_eq!(refused["isError"], json!(true), "{refused}");
        let msg = refused["content"][0]["text"].as_str().unwrap();
        assert!(msg.contains("`limit`"), "{msg}");
        assert!(!msg.contains("`budget`"), "{msg}");
    }

    #[test]
    fn every_mcp_tool_budget_spec_matches_declared_input_schema() {
        for tool in super::TOOLS {
            let spec = super::tool_budget_spec(tool.name)
                .unwrap_or_else(|| panic!("missing ToolBudgetSpec for {}", tool.name));
            assert_eq!(spec.name, tool.name);
            assert!(
                !spec.narrowing_params.is_empty(),
                "{} must declare at least one narrowing parameter",
                tool.name
            );

            let (_desc, schema) = super::describe(tool.cmd);
            let props = schema["properties"]
                .as_object()
                .unwrap_or_else(|| panic!("{} schema missing properties", tool.name));
            for param in spec.narrowing_params {
                assert!(
                    props.contains_key(*param),
                    "tool {} cites narrowing param `{param}` not present in its inputSchema properties: {:?}",
                    tool.name,
                    props.keys().collect::<Vec<_>>()
                );
            }

            let guidance = devmap_wire_budget::retry_guidance(Some(&spec));
            assert!(
                !guidance.contains("Ask for less"),
                "tool {} fell back to generic retry_guidance: {guidance}",
                tool.name
            );
        }

        // Verify the 6 previously omitted tools and waylode_codeintel_* alias formatting.
        for tool_name in [
            "devmap_arch_check",
            "devmap_architecture",
            "devmap_bloat",
            "devmap_diagnostics",
            "devmap_intel",
            "devmap_semantic_conflicts",
        ] {
            let spec = super::tool_budget_spec(tool_name).expect(tool_name);
            let guidance = devmap_wire_budget::retry_guidance(Some(&spec));
            assert!(
                !guidance.contains("Ask for less"),
                "{tool_name}: {guidance}"
            );
        }

        let arch_spec = super::tool_budget_spec("devmap_arch_check").unwrap();
        assert!(arch_spec.narrowing_params.contains(&"limit"));

        let oversized_payload = json!({ "giant": "x".repeat(super::MAX_RESULT_BYTES + 1024) });
        let alias_refusal =
            super::oversized_result_refusal("waylode_codeintel_neighbors", &oversized_payload)
                .expect("oversized alias refusal");
        assert!(
            alias_refusal.starts_with("waylode_codeintel_neighbors produced"),
            "{alias_refusal}"
        );
        assert!(alias_refusal.contains("per target"), "{alias_refusal}");
        assert!(alias_refusal.contains("`budget`"), "{alias_refusal}");
        assert!(alias_refusal.contains("`targets`"), "{alias_refusal}");

        let arch_alias_refusal =
            super::oversized_result_refusal("waylode_codeintel_arch_check", &oversized_payload)
                .expect("oversized arch_check alias refusal");
        assert!(
            arch_alias_refusal.starts_with("waylode_codeintel_arch_check produced"),
            "{arch_alias_refusal}"
        );
        assert!(
            arch_alias_refusal.contains("`limit`"),
            "{arch_alias_refusal}"
        );

        let (_ctx_desc, ctx_schema) = super::describe("context_pack");
        let ctx_props = ctx_schema["properties"]
            .as_object()
            .expect("context_pack schema missing properties");
        for name in ["devmap_context_pack", "waylode_codeintel_context_pack"] {
            let spec = super::tool_budget_spec(name)
                .unwrap_or_else(|| panic!("missing ToolBudgetSpec for {name}"));
            assert_eq!(spec.name, "devmap_context_pack");
            assert!(
                !spec.narrowing_params.is_empty(),
                "{name} must declare at least one narrowing parameter"
            );
            for param in spec.narrowing_params {
                assert!(
                    ctx_props.contains_key(*param),
                    "tool {name} cites narrowing param `{param}` not present in context_pack inputSchema properties: {:?}",
                    ctx_props.keys().collect::<Vec<_>>()
                );
            }
            let guidance = devmap_wire_budget::retry_guidance(Some(&spec));
            assert!(
                !guidance.contains("Ask for less"),
                "tool {name} fell back to generic retry_guidance: {guidance}"
            );
        }

        let ctx_alias_refusal =
            super::oversized_result_refusal("waylode_codeintel_context_pack", &oversized_payload)
                .expect("oversized context_pack alias refusal");
        assert!(
            ctx_alias_refusal.starts_with("waylode_codeintel_context_pack produced"),
            "{ctx_alias_refusal}"
        );
        assert!(
            ctx_alias_refusal.contains("`budget`"),
            "{ctx_alias_refusal}"
        );
        assert!(ctx_alias_refusal.contains("`paths`"), "{ctx_alias_refusal}");
    }

    #[test]
    fn seven_audit_and_impact_tools_declare_and_honor_budget_parameter() {
        use crate::protocol::{
            apply_optional_budget, validate_request, IpcRequest, PROTOCOL_VERSION,
        };
        use crate::repo_scope::RepositoryRef;

        let attribution = RepositoryRef {
            root: "/tmp/repo".into(),
            store: Some("/tmp/repo/.devmap/devmap.sqlite".into()),
            resolved_from: "explicit",
        };
        let specs = super::tool_specs();
        let big_rows: Vec<Value> = (0..40)
            .map(|i| json!({"id": i, "path": format!("src/mod_{i}.rs"), "detail": "x".repeat(200)}))
            .collect();

        let tools: [(&str, Value, Value); 7] = [
            (
                "devmap_arch_check",
                json!({"budget": 500}),
                json!({
                    "index_state": "ready",
                    "available": true,
                    "granularity": "package",
                    "min_confidence": 0.9,
                    "subsystems_analyzed": 10,
                    "cross_subsystem_edges_total": 40,
                    "cross_subsystem_pairs": 12,
                    "subsystem_cycles": big_rows,
                    "subsystem_cycles_total": 40,
                    "boundary_violations": [],
                    "boundary_violations_total": 0,
                    "budget_exceeded": false,
                    "passed": false,
                    "source_freshness": serde_json::to_value(devmap_query::SourceFreshness::verified(true, 1)).unwrap(),
                    "truncated": false,
                }),
            ),
            (
                "devmap_suspects",
                json!({"symptom": "foo", "since": "HEAD~1", "budget": 500}),
                json!({
                    "index_state": "ready",
                    "symptom": "foo",
                    "resolved_targets": ["src/lib.rs::foo"],
                    "suspects": big_rows,
                    "cone_size": 40,
                    "blamed_symbols": 40,
                    "unavailable": [],
                    "complete": true,
                }),
            ),
            (
                "devmap_blast",
                json!({"since": "HEAD~1", "budget": 500}),
                json!({
                    "index_state": "ready",
                    "change": "HEAD~1..HEAD",
                    "changed_files": [],
                    "seeds": [],
                    "unattributed": [],
                    "impacted": big_rows,
                    "files": [],
                    "modules": [],
                    "tests": [],
                    "unavailable": [],
                    "complete": true,
                }),
            ),
            (
                "devmap_api_impact",
                json!({"route": "/api/users", "budget": 500}),
                json!({
                    "index_state": "ready",
                    "route": "/api/users",
                    "found": true,
                    "consumers": big_rows,
                    "shape_mismatches": [],
                    "risk": "high",
                    "risk_reason": "multiple consumers",
                    "scan": {"complete": true, "files_scanned": 10},
                }),
            ),
            (
                "devmap_diff_check",
                json!({"since": "HEAD~1", "budget": 500}),
                json!({
                    "index_state": "ready",
                    "change": "HEAD~1..HEAD",
                    "base_sha": "abc123",
                    "head_sha": "def456",
                    "complete": true,
                    "findings": big_rows,
                    "degraded": [],
                    "source_freshness": serde_json::to_value(devmap_query::SourceFreshness::verified(true, 1)).unwrap(),
                    "truncated": false,
                }),
            ),
            (
                "devmap_breaking_check",
                json!({"base": "HEAD~1", "budget": 500}),
                json!({
                    "index_state": "ready",
                    "schema": "breaking_check.v1",
                    "base_sha": "abc123",
                    "head_sha": "def456",
                    "verdict": "breaking",
                    "findings": big_rows,
                    "degraded": [],
                    "cache_stats": {"hits": 0, "misses": 1},
                }),
            ),
            (
                "devmap_shape_check",
                json!({"budget": 500}),
                json!({
                    "index_state": "ready",
                    "checks": [],
                    "mismatch_count": 40,
                    "mismatches": big_rows,
                    "scan": {"complete": true, "files_scanned": 10},
                }),
            ),
        ];

        for (tool_name, args, sample_payload) in tools {
            // 1. Declared in tools/list inputSchema.
            let tool_spec = specs
                .iter()
                .find(|s| s["name"] == tool_name)
                .unwrap_or_else(|| panic!("{tool_name} missing from tool_specs()"));
            let budget_schema = &tool_spec["inputSchema"]["properties"]["budget"];
            assert_eq!(
                budget_schema["type"],
                json!("integer"),
                "{tool_name} must declare integer `budget` in inputSchema"
            );
            assert_eq!(budget_schema["minimum"], json!(1), "{tool_name}");
            assert_eq!(
                budget_schema["maximum"],
                json!(devmap_query::params::MAX_TOKEN_BUDGET),
                "{tool_name}"
            );

            // 2. Declared in TOOLS.narrowing_params.
            let budget_spec = super::tool_budget_spec(tool_name)
                .unwrap_or_else(|| panic!("missing ToolBudgetSpec for {tool_name}"));
            assert!(
                budget_spec.narrowing_params.contains(&"budget"),
                "{tool_name} narrowing_params must include `budget`: {:?}",
                budget_spec.narrowing_params
            );

            // 3. Deserializes and validates via to_ipc_command + validate_request.
            let cmd = super::to_ipc_command(tool_name, Some(&args))
                .unwrap_or_else(|e| panic!("{tool_name} failed to_ipc_command with budget: {e:?}"));
            validate_request(&IpcRequest {
                version: PROTOCOL_VERSION,
                command: cmd,
            })
            .unwrap_or_else(|e| panic!("{tool_name} failed validate_request with budget: {e}"));

            // 4. Budget=500 caps payload to ~2,000 bytes with result_truncation,
            //    renders identical text and structuredContent, and passes outputSchema.
            let budgeted = apply_optional_budget(tool_name, sample_payload, Some(500))
                .unwrap_or_else(|e| panic!("{tool_name} apply_optional_budget failed: {e}"));
            assert!(
                devmap_wire_budget::compact_len(&budgeted) <= 2_000,
                "{tool_name} budgeted payload exceeded 2000 bytes: {}",
                devmap_wire_budget::compact_len(&budgeted)
            );
            assert!(
                budgeted[devmap_wire_budget::TRUNCATION_KEY].is_object(),
                "{tool_name} must include result_truncation when trimmed"
            );
            let res = super::tool_success_with_workspaces(
                tool_name,
                budgeted,
                &attribution,
                &[],
                &[],
                true,
                super::ToolSet::All,
                None,
                Some(500),
            );
            assert_eq!(
                res["isError"],
                json!(false),
                "{tool_name} budgeted response must succeed and pass outputSchema: {res}"
            );
            let text = res["content"][0]["text"].as_str().unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(text).unwrap(),
                res["structuredContent"],
                "{tool_name} text and structuredContent must match"
            );
        }
    }

    #[test]
    fn status_summary_omits_coverage_gap_paths() {
        use crate::protocol::{IpcCommand, IpcRequest};

        let scratch_dir = scratch("status-summary");
        let root = scratch_dir.0.canonicalize().unwrap();
        let db = root.join("index.sqlite");
        let store = devmap_store::Store::open(&db).unwrap();
        let refused = devmap_extract::extract_file_with_budget(
            "slow.py",
            "def f():\n    return 1\n",
            std::time::Duration::ZERO,
        );
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(std::slice::from_ref(&refused));
        let resolution = resolver
            .resolve_all(std::slice::from_ref(&refused))
            .unwrap();
        let analysis = devmap_analyze::analyze(std::slice::from_ref(&refused), &resolution);
        store
            .save_generation(std::slice::from_ref(&refused), &resolution, &analysis)
            .unwrap();

        let full = crate::protocol::dispatch(
            &store,
            IpcRequest {
                version: crate::protocol::PROTOCOL_VERSION,
                command: IpcCommand::Status {
                    summary: false,
                    no_freshness_walk: false,
                },
            },
            &devmap_query::Cancel::new(),
            &crate::protocol::UnappliedEdits::default(),
        )
        .unwrap();
        assert_eq!(full["coverage_gaps"]["parse_failed"]["total"], json!(1));
        assert_eq!(full["coverage_gaps"]["parse_failed"]["shown"], json!(1));
        assert_eq!(
            full["coverage_gaps"]["parse_failed"]["paths"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        let summary = crate::protocol::dispatch(
            &store,
            IpcRequest {
                version: crate::protocol::PROTOCOL_VERSION,
                command: IpcCommand::Status {
                    summary: true,
                    no_freshness_walk: false,
                },
            },
            &devmap_query::Cancel::new(),
            &crate::protocol::UnappliedEdits::default(),
        )
        .unwrap();
        assert_eq!(summary["coverage_gaps"]["parse_failed"]["total"], json!(1));
        assert_eq!(summary["coverage_gaps"]["parse_failed"]["shown"], json!(0));
        assert_eq!(
            summary["coverage_gaps"]["parse_failed"]["truncated"],
            json!(true)
        );
        assert!(summary["coverage_gaps"]["parse_failed"]["paths"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn non_structure_fts_block_damage_records_full_text_only_and_does_not_lock_out_other_tools(
    ) {
        let scratch_dir = scratch("fts-block-no-lockout");
        let root = scratch_dir.0.canonicalize().unwrap();
        let db = devmap_extract::paths::store_path(&root);
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let source: String = (0..400)
            .map(|n| format!("def zblock_{n:04}():\n    return {n}\n\n"))
            .collect();
        std::fs::write(root.join("blocks.py"), &source).unwrap();
        let extractions = vec![devmap_extract::extract_file("blocks.py", &source)];
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&extractions);
        let resolution = resolver.resolve_all(&extractions).unwrap();
        let analysis = devmap_analyze::analyze(&extractions, &resolution);
        {
            let store = devmap_store::Store::open(&db).expect("open store");
            store
                .save_generation(&extractions, &resolution, &analysis)
                .expect("save generation");
        }
        // Corrupt a non-structure block (`id > 10`) in `nodes_fts_data`.
        {
            let conn = rusqlite::Connection::open(&db).expect("open raw sqlite");
            let target_id: i64 = conn
                .query_row(
                    "SELECT MAX(id) FROM nodes_fts_data WHERE id > 10",
                    [],
                    |row| row.get(0),
                )
                .expect("non-structure FTS block exists");
            let changed = conn
                .execute(
                    "UPDATE nodes_fts_data SET block = X'FFFFFFFFFFFFFFFF' WHERE id = ?1",
                    [target_id],
                )
                .expect("corrupt non-structure block");
            assert_eq!(changed, 1);
        }

        let slot = Arc::new(StoreSlot::new(&db).with_tool_set(super::ToolSet::All));
        let key = StoreSlot::damage_key(&db);

        // 1. Trigger `devmap_search` through full MCP tool dispatch.
        let search_frame = json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "devmap_search",
                "arguments": { "query": "zblock" }
            }
        })
        .to_string();
        let search_reply = handle_line(&slot, &search_frame)
            .await
            .expect("search reply");
        assert_eq!(
            search_reply["result"]["isError"],
            json!(true),
            "search over corrupt non-structure block must error: {search_reply}"
        );
        let search_text = search_reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(
            search_text.contains("devmap repair --fts"),
            "search error must route to FullText repair guidance: {search_text}"
        );

        // 2. Only `DamageKind::FullText` is recorded — never `DamageKind::File`.
        assert!(
            slot.known_damage(&key, crate::repo_scope::DamageKind::FullText)
                .is_some(),
            "DamageKind::FullText must be recorded"
        );
        assert!(
            slot.known_damage(&key, crate::repo_scope::DamageKind::File)
                .is_none(),
            "DamageKind::File must NOT be recorded (no 30s lockout)"
        );

        // 3. Immediate subsequent non-search MCP call (`devmap_skeleton`) succeeds.
        let skeleton_frame = json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "devmap_skeleton",
                "arguments": { "file": "blocks.py" }
            }
        })
        .to_string();
        let skeleton_reply = handle_line(&slot, &skeleton_frame)
            .await
            .expect("skeleton reply");
        assert_eq!(
            skeleton_reply["result"]["isError"],
            json!(false),
            "non-search tool must succeed immediately without 30s lockout: {skeleton_reply}"
        );
    }

    #[test]
    fn output_schemas_declare_optional_recovery_and_accept_with_or_without_it() {
        for cmd in [
            "search",
            "ask",
            "ask_evidence",
            "deps",
            "impact",
            "trace",
            "skeleton",
            "literals",
            "api_impact",
            "cypher",
        ] {
            let schema = super::describe_output(cmd);
            let props = schema["properties"]
                .as_object()
                .unwrap_or_else(|| panic!("{cmd}: expected object properties"));
            assert!(
                props.contains_key("recovery"),
                "{cmd}: outputSchema must declare optional `recovery` field"
            );
            let required = schema["required"]
                .as_array()
                .map(|arr| arr.iter().filter_map(Value::as_str).collect::<Vec<_>>())
                .unwrap_or_default();
            assert!(
                !required.contains(&"recovery"),
                "{cmd}: `recovery` must be optional, not required"
            );
        }

        // Validate structuredContent with and without `recovery`.
        let base_skeleton = json!({
            "repository": {
                "name": "demo",
                "root": "/tmp/demo",
                "store": "/tmp/demo/.devcouncil/codeintel/devmap.sqlite",
                "resolved_from": "repo_path"
            },
            "file": "src/missing.py",
            "presence": "not_in_index",
            "index_state": "ready",
            "source_freshness": {"fresh": null, "reason": "not verified in this unit test"},
            "items": [],
            "shown": 0,
            "hidden": 0,
            "total": 0,
            "truncated": false
        });
        assert_eq!(
            super::structured_content_violation("devmap_skeleton", &base_skeleton),
            None
        );
        let with_recovery = json!({
            "repository": {
                "name": "demo",
                "root": "/tmp/demo",
                "store": "/tmp/demo/.devcouncil/codeintel/devmap.sqlite",
                "resolved_from": "repo_path"
            },
            "file": "src/missing.py",
            "presence": "not_in_index",
            "index_state": "ready",
            "source_freshness": {"fresh": null, "reason": "not verified in this unit test"},
            "items": [],
            "shown": 0,
            "hidden": 0,
            "total": 0,
            "truncated": false,
            "recovery": {
                "kind": "file_not_in_index",
                "message": "'src/missing.py' is not in the index.",
                "suggestions": ["src/main.py"],
                "next_tool": "devmap_search"
            }
        });
        assert_eq!(
            super::structured_content_violation("devmap_skeleton", &with_recovery),
            None
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn pipelined_searches_run_in_parallel_without_stalling_behind_ask() {
        let scratch_dir = scratch("mcp-parallel-pool");
        let root = scratch_dir.0.canonicalize().unwrap();
        let db = build_generations(&root, 1);
        let slot = Arc::new(StoreSlot::new(&db));

        // Verify pooled handles use POOLED_READER_MEMORY (4 MiB cache, no mmap).
        let warmed = slot.get().expect("warm cache");
        assert_eq!(
            warmed.memory_settings().unwrap(),
            crate::repo_scope::POOLED_READER_MEMORY
        );

        // Check out 4 distinct leases concurrently and verify they are backed
        // by distinct Store handles (each with its own SQLite Connection).
        let cancel = devmap_query::Cancel::new();
        let mut leases = Vec::new();
        for _ in 0..crate::repo_scope::STORE_POOL_CAP {
            let super::CheckedOutTarget::Store(lease, _) = slot
                .checkout_for_call(
                    None,
                    super::TargetKind::RepositoryStore,
                    std::time::Duration::from_secs(5),
                    &cancel,
                )
                .await
                .expect("checkout pooled handle")
            else {
                panic!("expected Store checkout");
            };
            for existing in &leases {
                let existing: &crate::repo_scope::StoreLease = existing;
                assert!(
                    !Arc::ptr_eq(existing.store(), lease.store()),
                    "concurrent checkouts must receive distinct pooled Store handles"
                );
            }
            leases.push(lease);
        }
        drop(leases);

        // Now simulate one slow `devmap_ask` holding a pooled handle while 4
        // pipelined `devmap_search` calls run concurrently. Because `StoreSlot`
        // pools 4 handles, the searches complete in parallel without waiting
        // for the slow handle to be released.
        let super::CheckedOutTarget::Store(slow_ask_lease, _) = slot
            .checkout_for_call(
                None,
                super::TargetKind::RepositoryStore,
                std::time::Duration::from_secs(5),
                &cancel,
            )
            .await
            .expect("reserve slow ask handle")
        else {
            panic!("expected Store checkout");
        };

        let mut search_tasks = Vec::new();
        for i in 0..4 {
            let slot = Arc::clone(&slot);
            search_tasks.push(tokio::spawn(async move {
                let frame = json!({
                    "jsonrpc": "2.0",
                    "id": i + 10,
                    "method": "tools/call",
                    "params": {
                        "name": "devmap_search",
                        "arguments": {"query": "alpha"}
                    }
                })
                .to_string();
                handle_line(&slot, &frame).await.expect("search reply")
            }));
        }

        let replies = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let mut out = Vec::new();
            for task in search_tasks {
                out.push(task.await.expect("search task joined"));
            }
            out
        })
        .await
        .expect("4 pipelined searches must finish while slow ask holds a pooled handle");

        for reply in replies {
            assert_eq!(reply["result"]["isError"], json!(false), "{reply}");
        }
        drop(slow_ask_lease);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn panic_inside_spawn_blocking_mcp_worker_releases_pool_permit() {
        let scratch_dir = scratch("mcp-panic-permit");
        let root = scratch_dir.0.canonicalize().unwrap();
        let db = build_generations(&root, 1);
        let slot = Arc::new(StoreSlot::new(&db).with_pool_cap(2));
        let cancel = devmap_query::Cancel::new();

        // Trigger 4 worker panics (> pool_cap = 2) while holding checked-out
        // StoreLeases inside spawn_blocking. Each unwind must release its slot.
        for _ in 0..4 {
            let super::CheckedOutTarget::Store(lease, _) = slot
                .checkout_for_call(
                    None,
                    super::TargetKind::RepositoryStore,
                    std::time::Duration::from_secs(5),
                    &cancel,
                )
                .await
                .expect("checkout before panic")
            else {
                panic!("expected Store checkout");
            };
            let joined = tokio::task::spawn_blocking(move || {
                let _held = lease;
                panic!("simulated MCP worker panic while holding StoreLease");
            })
            .await;
            assert!(joined.unwrap_err().is_panic());
        }

        // Pool must still have full capacity (2 concurrent checkouts succeed)
        // and answer normal MCP queries cleanly.
        let super::CheckedOutTarget::Store(l1, _) = slot
            .checkout_for_call(
                None,
                super::TargetKind::RepositoryStore,
                std::time::Duration::from_secs(5),
                &cancel,
            )
            .await
            .expect("first checkout after panics")
        else {
            panic!("expected Store checkout");
        };
        let super::CheckedOutTarget::Store(l2, _) = slot
            .checkout_for_call(
                None,
                super::TargetKind::RepositoryStore,
                std::time::Duration::from_secs(5),
                &cancel,
            )
            .await
            .expect("second checkout after panics")
        else {
            panic!("expected Store checkout");
        };
        assert!(!Arc::ptr_eq(l1.store(), l2.store()));
        drop((l1, l2));

        let reply = call_status(&slot).await.expect("status reply");
        assert_eq!(reply["result"]["isError"], json!(false), "{reply}");
    }

    #[tokio::test]
    async fn core_mode_returns_in_band_tool_error_with_cli_hint_for_all_non_core_tools() {
        let scratch_dir = scratch("core-fallback");
        let db = scratch_dir.0.join("devmap.sqlite");
        let slot = Arc::new(StoreSlot::new(&db).with_tool_set(super::ToolSet::Core));

        let non_core: Vec<&str> = super::TOOL_NAMES
            .iter()
            .copied()
            .filter(|name| !super::core_tool_names().contains(name))
            .collect();
        assert_eq!(non_core.len(), 28, "expected 28 non-core tools");

        for tool_name in non_core {
            let expected_cli = super::cli_command_for_tool(tool_name)
                .expect("every declared tool must map to a CLI command");
            let frame = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {"name": tool_name, "arguments": {}}
            })
            .to_string();
            let reply = handle_line(&slot, &frame)
                .await
                .expect("response frame for non-core tool");
            assert!(
                reply.get("error").is_none(),
                "{tool_name} should return in-band tool error, not JSON-RPC error: {reply}"
            );
            assert_eq!(reply["result"]["isError"], json!(true), "{reply}");
            let text = reply["result"]["content"][0]["text"]
                .as_str()
                .expect("error text");
            assert!(
                text.contains(&expected_cli),
                "{tool_name} error must name `{expected_cli}`: {text}"
            );
            assert!(
                text.contains("DEVMAP_MCP_TOOLS=core"),
                "{tool_name} error must mention DEVMAP_MCP_TOOLS=core: {text}"
            );
            assert!(
                text.contains("--tools all") && text.contains("DEVMAP_MCP_TOOLS=all"),
                "{tool_name} error must name `--tools all` and `DEVMAP_MCP_TOOLS=all`: {text}"
            );
            assert!(
                !text.contains("use standalone `devmap mcp` with the full tool set"),
                "{tool_name} error must not recommend bare standalone `devmap mcp`: {text}"
            );
        }

        // Arbitrary unknown tool names still return JSON-RPC -32602.
        let unknown_frame = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {"name": "devmap_not_a_real_tool", "arguments": {}}
        })
        .to_string();
        let unknown_reply = handle_line(&slot, &unknown_frame)
            .await
            .expect("response frame for unknown tool");
        assert_eq!(
            unknown_reply["error"]["code"],
            json!(-32602),
            "truly unknown tool must still return -32602: {unknown_reply}"
        );
    }

    /// `suspects` fuses symptom-file blame into some answers, so its published
    /// text must say so and state both sort orders.
    #[test]
    fn suspects_publishes_the_fused_ranking_it_answers_with() {
        let (description, _) = super::describe("suspects");
        assert!(!description.contains("cannot have caused"), "{description}");
        for wanted in ["symptom's file", "`touched` is empty", "ambiguous"] {
            assert!(
                description.contains(wanted),
                "missing {wanted:?}: {description}"
            );
        }
        let suspects = super::describe_output("suspects");
        let rows = suspects["properties"]["suspects"]["description"]
            .as_str()
            .expect("suspects description");
        for wanted in [
            "`score` first",
            "`evidence` first",
            "`nearest_distance` is omitted",
        ] {
            assert!(rows.contains(wanted), "missing {wanted:?}: {rows}");
        }
    }

    #[test]
    fn devmap_mcp_contract_matches_live_schemas_and_status() {
        let contract = super::mcp_contract_json();
        let rendered = format!(
            "{}\n",
            serde_json::to_string_pretty(&contract).expect("serialize contract")
        );
        let contract_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../backend/contracts/devmap.mcp.schema.json");

        if std::env::var_os("DEVMAP_UPDATE_MCP_CONTRACT").is_some() {
            std::fs::write(&contract_path, &rendered)
                .unwrap_or_else(|e| panic!("writing {}: {e}", contract_path.display()));
        }

        let on_disk = std::fs::read_to_string(&contract_path).unwrap_or_else(|e| {
            panic!(
                "reading {}: {e}\nRun with DEVMAP_UPDATE_MCP_CONTRACT=1 to generate it.",
                contract_path.display()
            )
        });
        assert_eq!(
            on_disk,
            rendered,
            "{} drifted from live devmap-serve describe() output; run \
             `DEVMAP_UPDATE_MCP_CONTRACT=1 cargo test -p devmap-serve --lib \
             devmap_mcp_contract_matches_live_schemas_and_status` and update backend/contracts/CHECKSUMS.",
            contract_path.display()
        );

        // Verify the 34-field status_output contract matches live IpcCommand::Status output.
        let scratch_dir = scratch("mcp-contract-status");
        let root = scratch_dir.0.canonicalize().unwrap();
        let db = build_generations(&root, 1);
        let store = devmap_store::Store::open(&db).expect("open store");
        let live_status = crate::protocol::dispatch(
            &store,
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
        .expect("dispatch status");

        let status_props = contract["status_output"]["properties"]
            .as_object()
            .expect("status_output.properties");
        let live_obj = live_status.as_object().expect("status object");
        for key in live_obj.keys() {
            assert!(
                status_props.contains_key(key),
                "IpcCommand::Status emitted undeclared key '{key}'"
            );
        }

        let mut live_keys: Vec<String> = live_obj
            .keys()
            .filter(|key| key.as_str() != "recovery_action")
            .cloned()
            .collect();
        live_keys.sort();

        let mut contract_keys: Vec<String> = contract["status_output"]["required"]
            .as_array()
            .expect("status_output.required")
            .iter()
            .map(|v| v.as_str().expect("string key").to_string())
            .collect();
        contract_keys.sort();

        assert_eq!(
            live_keys, contract_keys,
            "IpcCommand::Status required keys must match devmap.mcp.schema.json status_output.required 1-to-1"
        );
        assert_eq!(contract_keys.len(), 34);
    }

    #[test]
    fn store_slot_records_attribution_capability_only_when_store_anchor_exists() {
        let scratch_dir = scratch("mcp-attr-cap");
        let root = scratch_dir.0.canonicalize().unwrap();
        let db = build_generations(&root, 1);

        let slot = StoreSlot::resolving(None, root.clone(), None);
        assert!(!crate::session_log::attribution_seen(&db));
        slot.record_attribution_capability_now();
        assert!(crate::session_log::attribution_seen(&db));
        assert!(!crate::session_log::session_has_queried(&db, "s-init"));
        assert!(!crate::session_log::queried_dir(&db).exists());

        // An unresolved directory with no store anchor creates no sessions/ directory.
        let empty_dir = scratch("mcp-attr-empty");
        let empty_root = empty_dir.0.canonicalize().unwrap();
        let empty_slot = StoreSlot::resolving(None, empty_root.clone(), None);
        empty_slot.record_attribution_capability_now();
        let missing_db = devmap_extract::paths::store_path(&empty_root);
        assert!(!crate::session_log::sessions_dir(&missing_db).exists());
        assert!(!crate::session_log::attribution_seen(&missing_db));
    }

    #[tokio::test]
    async fn devmap_architecture_is_core_tool_and_returns_budgeted_architecture() {
        assert!(super::TOOLS
            .iter()
            .any(|tool| tool.name == "devmap_architecture"));
        assert!(super::core_tool_names().contains(&"devmap_architecture"));

        let root = std::env::temp_dir().join(format!(
            "devmap-mcp-arch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("api")).unwrap();
        std::fs::create_dir_all(root.join("store")).unwrap();
        std::fs::write(
            root.join("store/db.ts"),
            "export function fetchRow() { return 1; }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("api/handler.ts"),
            "import { fetchRow } from '../store/db';\nexport function handle() { return fetchRow(); }\n",
        )
        .unwrap();

        let db = root.join(".devmap/codeintel/devmap.sqlite");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let extractions = vec![
            devmap_extract::extract_file(
                "store/db.ts",
                "export function fetchRow() { return 1; }\n",
            ),
            devmap_extract::extract_file(
                "api/handler.ts",
                "import { fetchRow } from '../store/db';\nexport function handle() { return fetchRow(); }\n",
            ),
        ];
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&extractions);
        let resolution = resolver.resolve_all(&extractions).unwrap();
        let analysis = devmap_analyze::analyze(&extractions, &resolution);
        let store = Store::open(&db).expect("create store");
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
            .expect("save generation");
        drop(store);

        let slot = Arc::new(StoreSlot::new(&db));
        let request = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "devmap_architecture",
                "arguments": {
                    "repo_path": root.to_string_lossy(),
                    "budget": 2000
                }
            }
        });
        let reply = super::handle_line(&slot, &request.to_string())
            .await
            .expect("architecture reply");
        assert_eq!(reply["result"]["isError"], json!(false), "{reply}");
        let sc = &reply["result"]["structuredContent"];
        assert!(sc["layers"].is_array(), "{sc}");
        assert!(sc["subsystems"].is_array(), "{sc}");
        assert_eq!(sc["edges"].as_array().map(|a| a.len()), Some(1), "{sc}");
        assert_eq!(sc["total"], json!(2), "{sc}");
        assert_eq!(sc["truncated"], json!(false), "{sc}");
        assert!(sc["source_freshness"].is_object(), "{sc}");
        assert_eq!(sc["source_freshness"]["fresh"], json!(true), "{sc}");

        // Verify layer filter works over MCP.
        let filtered_req = json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "devmap_architecture",
                "arguments": {
                    "repo_path": root.to_string_lossy(),
                    "layer": "api",
                    "depth": 0,
                    "budget": 2000
                }
            }
        });
        let filtered_reply = super::handle_line(&slot, &filtered_req.to_string())
            .await
            .expect("filtered architecture reply");
        assert_eq!(
            filtered_reply["result"]["isError"],
            json!(false),
            "{filtered_reply}"
        );
        let fsc = &filtered_reply["result"]["structuredContent"];
        assert_eq!(fsc["total"], json!(1), "{fsc}");
        assert_eq!(fsc["subsystems"][0]["subsystem_id"], json!("api"), "{fsc}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn devmap_semantic_conflicts_tool_advertised_and_detects_branch_and_worktree_conflicts() {
        let scratch_dir = scratch("mcp-semantic-conflicts");
        let root = scratch_dir.0.canonicalize().unwrap();
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();

        let callee_src = "\
pub fn helper() -> i32 {
    1
}

pub fn unrelated() -> i32 {
    99
}
";
        let caller_src = "\
use crate::callee::helper;

pub fn entry() -> i32 {
    helper() + 1
}
";
        std::fs::write(repo.join("src/callee.rs"), callee_src).unwrap();
        std::fs::write(repo.join("src/caller.rs"), caller_src).unwrap();

        let run_git = |dir: &std::path::Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(dir)
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                // Git for Windows checks a branch or a worktree out with CRLF
                // under its default autocrlf=true, not the bytes indexed here.
                .args(["-c", "core.autocrlf=false"])
                .args(args)
                .output()
                .expect("spawn git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };

        run_git(&repo, &["init", "-b", "main"]);
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "init"]);
        let head = run_git(&repo, &["rev-parse", "HEAD"]);

        let db_path = repo.join(".devcouncil/devmap/index.sqlite");
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        {
            let store = Store::open(&db_path).unwrap();
            store.bind_repo_root(&repo).unwrap();
            let exts = vec![
                devmap_extract::extract_file("src/callee.rs", callee_src),
                devmap_extract::extract_file("src/caller.rs", caller_src),
            ];
            let mut resolver = devmap_resolve::Resolver::new();
            resolver.index_extractions(&exts);
            let res = resolver.resolve_all(&exts).unwrap();
            let analysis = devmap_analyze::analyze(&exts, &res);
            store
                .save_generation_with_metadata(
                    &exts,
                    &res,
                    &analysis,
                    devmap_store::GenerationWriteOpts::default(),
                    &head,
                )
                .unwrap();
            let _ = store.write_latest_csr_sidecar().unwrap();
        }

        // Branch pair
        run_git(&repo, &["checkout", "-b", "branch-a"]);
        std::fs::write(
            repo.join("src/callee.rs"),
            callee_src.replace("1\n}", "10\n}"),
        )
        .unwrap();
        run_git(&repo, &["commit", "-am", "edit helper"]);

        run_git(&repo, &["checkout", "main"]);
        run_git(&repo, &["checkout", "-b", "branch-b"]);
        std::fs::write(
            repo.join("src/caller.rs"),
            caller_src.replace("helper() + 1", "helper() + 2"),
        )
        .unwrap();
        run_git(&repo, &["commit", "-am", "edit entry"]);
        run_git(&repo, &["checkout", "main"]);

        // Worktree pair
        let plain_root = dc_proc::plain_path(&root);
        let wt_a = plain_root.join("wt-a");
        let wt_b = plain_root.join("wt-b");
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "wt-a-br",
                wt_a.to_str().unwrap(),
                "main",
            ],
        );
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "wt-b-br",
                wt_b.to_str().unwrap(),
                "main",
            ],
        );
        std::fs::write(
            wt_a.join("src/callee.rs"),
            callee_src.replace("1\n}", "11\n}"),
        )
        .unwrap();
        std::fs::write(
            wt_b.join("src/caller.rs"),
            caller_src.replace("helper() + 1", "helper() + 3"),
        )
        .unwrap();

        let slot = Arc::new(StoreSlot::new(&db_path).with_tool_set(super::ToolSet::All));

        // 1. tools/list advertises devmap_semantic_conflicts
        let list_frame = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list",
            "params": {}
        })
        .to_string();
        let list_reply = handle_line(&slot, &list_frame).await.expect("list reply");
        let tools = list_reply["result"]["tools"]
            .as_array()
            .expect("tools array");
        assert!(
            tools
                .iter()
                .any(|t| t["name"] == json!("devmap_semantic_conflicts")),
            "devmap_semantic_conflicts must be listed in tools/list"
        );

        // 2. tools/call for branch pair
        let branch_frame = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "devmap_semantic_conflicts",
                "arguments": {
                    "target_a": "branch-a",
                    "target_b": "branch-b",
                    "base_ref": "main"
                }
            }
        })
        .to_string();
        let branch_reply = handle_line(&slot, &branch_frame)
            .await
            .expect("branch reply");
        assert_eq!(
            branch_reply["result"]["isError"],
            json!(false),
            "branch call failed: {branch_reply}"
        );
        let sc = &branch_reply["result"]["structuredContent"];
        assert_eq!(sc["csr_graph_available"], json!(true));
        assert!(
            sc["caller_callee_linked_nodes"].as_u64().unwrap_or(0) >= 1,
            "expected caller/callee conflict for branch pair: {sc}"
        );

        // 3. tools/call for worktree pair
        let wt_frame = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "devmap_semantic_conflicts",
                "arguments": {
                    "target_a": wt_a.to_str().unwrap(),
                    "target_b": wt_b.to_str().unwrap()
                }
            }
        })
        .to_string();
        let wt_reply = handle_line(&slot, &wt_frame).await.expect("wt reply");
        assert_eq!(
            wt_reply["result"]["isError"],
            json!(false),
            "worktree call failed: {wt_reply}"
        );
        let wt_sc = &wt_reply["result"]["structuredContent"];
        assert_eq!(wt_sc["csr_graph_available"], json!(true));
        assert!(
            wt_sc["caller_callee_linked_nodes"].as_u64().unwrap_or(0) >= 1,
            "expected caller/callee conflict for worktree pair: {wt_sc}"
        );
    }

    #[test]
    fn devmap_serve_catalog_and_schemas_match_shared_tool_manifest() {
        let manifest = super::tool_manifest();
        assert_eq!(manifest.schema_version, 1);

        let manifest_pairs: Vec<(&str, &str)> = manifest
            .tools
            .iter()
            .map(|t| (t.name.as_str(), t.ipc_cmd.as_str()))
            .collect();
        let serve_pairs: Vec<(&str, &str)> = super::TOOLS.iter().map(|t| (t.name, t.cmd)).collect();
        assert_eq!(
            serve_pairs.as_slice(),
            manifest_pairs.as_slice(),
            "devmap-serve TOOLS must match protocols/devmap/tools.v1.json"
        );

        let manifest_core: Vec<&str> = manifest
            .tools
            .iter()
            .filter(|t| t.profiles.iter().any(|p| p == "core"))
            .map(|t| t.name.as_str())
            .collect();
        let mut expected_core = manifest_core.clone();
        expected_core.sort_unstable();
        let mut actual_core = super::core_tool_names().to_vec();
        actual_core.sort_unstable();
        assert_eq!(
            actual_core, expected_core,
            "core_tool_names() must match the manifest core profile"
        );
        assert_eq!(
            super::core_tool_names().len(),
            11,
            "ToolSet::Core must stay at 11 tools"
        );

        let specs = super::tool_specs();
        for entry in &manifest.tools {
            assert!(
                entry.profiles.iter().any(|p| p == "all"),
                "every manifest tool must belong to the 'all' profile: {}",
                entry.name
            );
            assert!(
                !entry.cli.trim().is_empty(),
                "manifest tool {} must declare a CLI fallback",
                entry.name
            );
            let spec = specs
                .iter()
                .find(|s| s["name"] == entry.name)
                .unwrap_or_else(|| panic!("missing tool_specs entry for {}", entry.name));
            let props = spec["inputSchema"]["properties"]
                .as_object()
                .expect("inputSchema.properties must be an object");
            for param in &entry.key_params {
                assert!(
                    props.contains_key(param),
                    "tool {} inputSchema missing manifest key_param '{param}'",
                    entry.name
                );
            }
        }
    }

    #[tokio::test]
    async fn core_profile_returns_in_band_cli_fallback_for_manifest_tools_and_32602_for_unknown() {
        let scratch_dir = scratch("core-manifest-fallback");
        let root = scratch_dir.0.canonicalize().unwrap();
        let db = build_generations(&root, 1);
        let slot = Arc::new(StoreSlot::new(&db).with_tool_set(super::ToolSet::Core));

        // Known manifest tool outside core profile -> in-band isError: true with CLI fallback.
        let unlisted_frame = json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {"name": "devmap_cypher", "arguments": {"query": "MATCH (n) RETURN n"}}
        })
        .to_string();
        let reply = handle_line(&slot, &unlisted_frame)
            .await
            .expect("unlisted manifest tool reply");
        assert!(
            reply.get("error").is_none(),
            "expected in-band error: {reply}"
        );
        assert_eq!(reply["result"]["isError"], json!(true), "{reply}");
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .expect("text content");
        assert!(
            text.contains("devmap cypher"),
            "fallback must include manifest CLI command: {text}"
        );

        // Truly unknown tool not in manifest -> JSON-RPC -32602.
        let unknown_frame = json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {"name": "devmap_nonexistent", "arguments": {}}
        })
        .to_string();
        let reply = handle_line(&slot, &unknown_frame)
            .await
            .expect("unknown tool reply");
        assert_eq!(reply["error"]["code"], json!(-32602), "{reply}");
        assert!(
            reply["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("unknown tool"),
            "{reply}"
        );
    }

    #[test]
    fn mcp_schemas_expose_access_modes_and_validate_items() {
        let tools = super::tool_specs();
        for name in ["devmap_dependencies", "devmap_impact", "devmap_neighbors"] {
            let tool = tools
                .iter()
                .find(|t| t["name"] == name)
                .unwrap_or_else(|| panic!("missing tool {name}"));
            let prop = &tool["inputSchema"]["properties"]["access_modes"];
            assert_eq!(prop["type"], "array", "{name} access_modes must be array");
            assert_eq!(
                prop["items"]["enum"],
                json!(["read", "write", "read_write", "unrecorded"]),
                "{name} access_modes enum mismatch"
            );
        }
        let impact = tools.iter().find(|t| t["name"] == "devmap_impact").unwrap();
        let desc = impact["description"].as_str().unwrap_or("");
        assert!(
            desc.contains("layers") && desc.contains("access_modes"),
            "devmap_impact description must document layers + access_modes refusal: {desc}"
        );
        let neighbors = tools
            .iter()
            .find(|t| t["name"] == "devmap_neighbors")
            .unwrap();
        let budget_desc = neighbors["inputSchema"]["properties"]["budget"]["description"]
            .as_str()
            .unwrap_or("");
        assert!(
            budget_desc.contains("per target") || budget_desc.contains("each target"),
            "devmap_neighbors budget must document per-target per-direction spend: {budget_desc}"
        );
    }

    #[test]
    fn context_pack_tool_is_omitted_by_default_and_exposed_when_enabled() {
        for tool_set in [super::ToolSet::All, super::ToolSet::Core] {
            let default_specs = super::tool_specs_in_with_experimental(tool_set, false);
            assert!(
                !default_specs
                    .iter()
                    .any(|t| t["name"] == "devmap_context_pack"),
                "devmap_context_pack must be omitted when DEVMAP_EXP_CONTEXT_PACK is unset"
            );
            let exp_specs = super::tool_specs_in_with_experimental(tool_set, true);
            assert!(
                exp_specs.iter().any(|t| t["name"] == "devmap_context_pack"),
                "devmap_context_pack must be listed when DEVMAP_EXP_CONTEXT_PACK=1"
            );
        }

        let err = super::to_ipc_command_with_experimental(
            "devmap_context_pack",
            Some(&json!({"query": "how does lease work"})),
            false,
        )
        .unwrap_err();
        assert_eq!(err.code, super::codes::INVALID_PARAMS);

        let cmd = super::to_ipc_command_with_experimental(
            "devmap_context_pack",
            Some(&json!({"query": "how does lease work", "budget": 2000, "max_hops": 2})),
            true,
        )
        .unwrap();
        assert!(matches!(
            cmd,
            crate::protocol::IpcCommand::ContextPack {
                budget: 2000,
                max_hops: 2,
                ..
            }
        ));
    }

    #[test]
    fn context_pack_folds_singular_aliases_and_rejects_non_string_aliases() {
        let singular = super::to_ipc_command_with_experimental(
            "devmap_context_pack",
            Some(&json!({
                "query": "how does lease work",
                "path": "rust/devmap-serve",
                "language": "rust"
            })),
            true,
        )
        .unwrap();
        match singular {
            crate::protocol::IpcCommand::ContextPack {
                paths, languages, ..
            } => {
                assert_eq!(paths, vec!["rust/devmap-serve".to_string()]);
                assert_eq!(languages, vec!["rust".to_string()]);
            }
            other => panic!("expected ContextPack, got {other:?}"),
        }

        let merged = super::to_ipc_command_with_experimental(
            "devmap_context_pack",
            Some(&json!({
                "query": "how does lease work",
                "path": "rust/devmap-serve",
                "paths": ["rust/devmap-serve", "rust/devmap-query"],
                "language": "go",
                "languages": ["rust", "go"]
            })),
            true,
        )
        .unwrap();
        match merged {
            crate::protocol::IpcCommand::ContextPack {
                paths, languages, ..
            } => {
                assert_eq!(
                    paths,
                    vec![
                        "rust/devmap-serve".to_string(),
                        "rust/devmap-query".to_string()
                    ]
                );
                assert_eq!(languages, vec!["rust".to_string(), "go".to_string()]);
            }
            other => panic!("expected ContextPack, got {other:?}"),
        }

        let merged_new = super::to_ipc_command_with_experimental(
            "devmap_context_pack",
            Some(&json!({
                "query": "how does lease work",
                "path": "rust/devmap-cli",
                "paths": ["rust/devmap-serve"],
                "language": "python",
                "languages": ["rust"]
            })),
            true,
        )
        .unwrap();
        match merged_new {
            crate::protocol::IpcCommand::ContextPack {
                paths, languages, ..
            } => {
                assert_eq!(
                    paths,
                    vec![
                        "rust/devmap-serve".to_string(),
                        "rust/devmap-cli".to_string()
                    ]
                );
                assert_eq!(languages, vec!["rust".to_string(), "python".to_string()]);
            }
            other => panic!("expected ContextPack, got {other:?}"),
        }

        for bad_args in [
            json!({"query": "how does lease work", "path": 42}),
            json!({"query": "how does lease work", "language": ["rust"]}),
        ] {
            let err = super::to_ipc_command_with_experimental(
                "devmap_context_pack",
                Some(&bad_args),
                true,
            )
            .unwrap_err();
            assert_eq!(err.code, super::codes::INVALID_PARAMS, "{bad_args}");
        }
    }

    #[tokio::test]
    async fn pinned_subdirectory_repo_path_and_root_resolve_to_worktree_and_reject_nested_git() {
        let _scratch = scratch("pinned-subdir-root");
        let base = _scratch.0.clone();
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git_ok = |dir: &Path, args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .env("GIT_AUTHOR_NAME", "devmap")
                .env("GIT_AUTHOR_EMAIL", "devmap@example.com")
                .env("GIT_COMMITTER_NAME", "devmap")
                .env("GIT_COMMITTER_EMAIL", "devmap@example.com")
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed in {}", dir.display());
        };
        git_ok(&repo, &["init", "-b", "main"]);
        let subdir = repo.join("crates/api");
        std::fs::create_dir_all(&subdir).unwrap();
        std::fs::write(subdir.join("lib.rs"), "pub fn api_entry() {}\n").unwrap();
        git_ok(&repo, &["add", "."]);
        git_ok(&repo, &["commit", "-m", "init"]);
        let _repo_db = build_generations(&repo, 1);

        // Registered linked worktree of `repo`, with its own store and subdirectory.
        let wt = base.join("wt");
        git_ok(
            &repo,
            &["worktree", "add", "-b", "wt-branch", wt.to_str().unwrap()],
        );
        let wt_subdir = wt.join("crates/web");
        std::fs::create_dir_all(&wt_subdir).unwrap();
        let _wt_db = build_generations(&wt, 1);

        // Nested unrelated git repo inside `repo`, with its own store and subdirectory.
        let nested = repo.join("vendor/other");
        let nested_subdir = nested.join("src");
        std::fs::create_dir_all(&nested_subdir).unwrap();
        git_ok(&nested, &["init", "-b", "main"]);
        let _nested_db = build_generations(&nested, 1);

        // Unrelated outside repo.
        let outside = base.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let _outside_db = build_generations(&outside, 1);

        let repo_canon = repo.canonicalize().unwrap();
        let wt_canon = wt.canonicalize().unwrap();
        let cancel = devmap_query::Cancel::new();
        let budget = std::time::Duration::from_secs(5);

        // 1. Pinned with `--root repo`.
        let pinned_repo = StoreSlot::resolving(None, base.clone(), Some(repo.clone()));
        assert!(pinned_repo
            .resolve_path(super::TargetKind::RepositoryStore)
            .is_ok());

        let (_, attr) = pinned_repo
            .open_for_call(Some(subdir.to_str().unwrap()))
            .expect("subdirectory repo_path must match pinned repo");
        assert_eq!(attr.root, repo_canon);
        let checked = pinned_repo
            .checkout_for_call(
                Some(subdir.to_str().unwrap()),
                super::TargetKind::RepositoryStore,
                budget,
                &cancel,
            )
            .await
            .expect("checkout_for_call must accept subdirectory repo_path");
        assert_eq!(checked.attribution().root, repo_canon);

        let (_, attr) = pinned_repo
            .open_for_call(Some(wt_subdir.to_str().unwrap()))
            .expect("subdirectory of registered worktree must match pinned repo");
        assert_eq!(attr.root, wt_canon);
        let checked = pinned_repo
            .checkout_for_call(
                Some(wt_subdir.to_str().unwrap()),
                super::TargetKind::RepositoryStore,
                budget,
                &cancel,
            )
            .await
            .expect("checkout_for_call must accept registered worktree subdirectory");
        assert_eq!(checked.attribution().root, wt_canon);

        for rejected in [&nested, &nested_subdir, &outside] {
            let err = pinned_repo
                .open_for_call(Some(rejected.to_str().unwrap()))
                .err()
                .expect("nested unrelated git repo or outside dir must be rejected");
            assert!(
                err.contains("does not match this server's --root pin"),
                "expected pin mismatch for {}: {err}",
                rejected.display()
            );
            let err = pinned_repo
                .checkout_for_call(
                    Some(rejected.to_str().unwrap()),
                    super::TargetKind::RepositoryStore,
                    budget,
                    &cancel,
                )
                .await
                .err()
                .expect("checkout_for_call must reject nested unrelated git repo or outside dir");
            assert!(
                err.contains("does not match this server's --root pin"),
                "expected pin mismatch for {}: {err}",
                rejected.display()
            );
        }

        // 2. Pinned with subdirectory `--root repo/crates/api`.
        let pinned_subdir = StoreSlot::resolving(None, base.clone(), Some(subdir.clone()));
        let resolved_store = pinned_subdir
            .resolve_path(super::TargetKind::RepositoryStore)
            .expect("subdirectory --root must resolve to enclosing worktree store");
        assert_eq!(
            resolved_store
                .store
                .expect("RepositoryStore must carry store path")
                .canonicalize()
                .unwrap(),
            devmap_extract::paths::store_path(&repo)
                .canonicalize()
                .unwrap()
        );
        let (_, attr) = pinned_subdir
            .open_for_call(None)
            .expect("open_for_call(None) with subdirectory --root must succeed");
        assert_eq!(attr.root, repo_canon);
        assert_eq!(attr.resolved_from, "root");
        let checked = pinned_subdir
            .checkout_for_call(None, super::TargetKind::RepositoryStore, budget, &cancel)
            .await
            .expect("checkout_for_call(None) with subdirectory --root must succeed");
        assert_eq!(checked.attribution().root, repo_canon);
        assert_eq!(checked.attribution().resolved_from, "root");
        let (_, attr) = pinned_subdir
            .open_for_call(Some(wt_subdir.to_str().unwrap()))
            .expect("registered worktree subdir must match subdirectory --root pin");
        assert_eq!(attr.root, wt_canon);
        let err = pinned_subdir
            .open_for_call(Some(nested_subdir.to_str().unwrap()))
            .err()
            .expect("nested unrelated git repo must still be rejected with subdirectory --root");
        assert!(
            err.contains("does not match this server's --root pin"),
            "{err}"
        );
    }

    #[test]
    fn check_pin_matches_error_mentions_five_workspace_tools() {
        let workspace_tool_count = super::TOOLS
            .iter()
            .filter(|tool| tool.category == super::ToolCategory::Workspace)
            .count();
        assert_eq!(workspace_tool_count, 5);

        let base = std::env::temp_dir().join(format!(
            "devmap-pin-msg-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let repo_a = base.join("repo-a");
        let repo_b = base.join("repo-b");
        std::fs::create_dir_all(&repo_a).unwrap();
        std::fs::create_dir_all(&repo_b).unwrap();

        let slot = StoreSlot::resolving(None, base.clone(), Some(repo_a));
        let err = slot
            .check_pin_matches(&repo_b, super::TargetKind::RepositoryStore)
            .expect_err("mismatched repo must fail check_pin_matches");
        assert!(
            err.contains("the five workspace tools"),
            "pin mismatch error should mention the five workspace tools: {err}"
        );
        assert!(
            !err.contains("three workspace tools"),
            "pin mismatch error must not contain stale three workspace tools wording: {err}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn optional_null_fields_are_stripped_while_required_null_and_unknown_keys_fail() {
        // Optional parameters serialized as `null` must succeed across tools.
        assert!(super::to_ipc_command(
            "devmap_search",
            Some(&json!({
                "query": "foo",
                "kind": null,
                "budget": null,
                "path": null,
                "paths": null,
                "language": null,
                "semantic": null
            }))
        )
        .is_ok());
        assert!(super::to_ipc_command(
            "devmap_impact",
            Some(&json!({
                "target": "foo",
                "min_rung": null,
                "budget": null,
                "depth": null,
                "min_confidence": null
            }))
        )
        .is_ok());
        let trace_cmd = super::to_ipc_command(
            "devmap_trace",
            Some(&json!({
                "from": "foo",
                "to": null,
                "min_rung": null,
                "budget": null
            })),
        )
        .expect("devmap_trace with null optional fields must succeed");
        match trace_cmd {
            crate::protocol::IpcCommand::Trace { from, to, .. } => {
                assert_eq!(from, "foo");
                assert!(to.is_none());
            }
            other => panic!("expected Trace, got {other:?}"),
        }
        // Null singular alias must not collide with populated plural list.
        let search_cmd = super::to_ipc_command(
            "devmap_search",
            Some(&json!({"query": "foo", "path": null, "paths": ["src/"]})),
        )
        .expect("null path must not conflict with paths");
        match search_cmd {
            crate::protocol::IpcCommand::Search { paths, .. } => {
                assert_eq!(paths, vec!["src/".to_string()]);
            }
            other => panic!("expected Search, got {other:?}"),
        }

        // Required parameters passed as `null` must still be rejected.
        for (tool, args) in [
            ("devmap_search", json!({"query": null})),
            ("devmap_impact", json!({"target": null})),
            ("devmap_trace", json!({"from": null})),
        ] {
            let err = super::to_ipc_command(tool, Some(&args))
                .expect_err("required null parameter must be rejected");
            assert!(
                err.is_tool_input_fault(),
                "{tool} required null must be a tool-input fault: {err:?}"
            );
        }

        // Unknown keys must remain rejected even when their value is `null`.
        let err = super::to_ipc_command(
            "devmap_search",
            Some(&json!({"query": "foo", "bogus": null})),
        )
        .expect_err("unknown null argument must be rejected");
        assert!(
            err.message.contains("unknown argument"),
            "expected unknown argument error: {}",
            err.message
        );
    }

    #[test]
    fn check_constraints_enforces_item_lengths_and_exclusive_minimum() {
        // items.minLength on paths and languages.
        let empty_path = super::to_ipc_command(
            "devmap_search",
            Some(&json!({"query": "foo", "paths": [""]})),
        )
        .expect_err("empty item in paths must be rejected");
        assert!(
            empty_path.message.contains("paths[0]") && empty_path.message.contains("at least 1"),
            "{}",
            empty_path.message
        );

        let empty_lang = super::to_ipc_command(
            "devmap_search",
            Some(&json!({"query": "foo", "languages": [""]})),
        )
        .expect_err("empty item in languages must be rejected");
        assert!(
            empty_lang.message.contains("languages[0]")
                && empty_lang.message.contains("at least 1"),
            "{}",
            empty_lang.message
        );

        // items.maxLength on languages (64) and targets (4096).
        let long_lang = super::to_ipc_command(
            "devmap_search",
            Some(&json!({"query": "foo", "languages": ["a".repeat(65)]})),
        )
        .expect_err("over-long language item must be rejected");
        assert!(
            long_lang.message.contains("languages[0]") && long_lang.message.contains("64"),
            "{}",
            long_lang.message
        );

        let long_target = super::to_ipc_command(
            "devmap_neighbors",
            Some(&json!({"targets": ["a".repeat(4097)]})),
        )
        .expect_err("over-long target item must be rejected");
        assert!(
            long_target.message.contains("targets[0]") && long_target.message.contains("4096"),
            "{}",
            long_target.message
        );

        // exclusiveMinimum on devmap_clones.min_similarity (0.0).
        for bad in [0.0, -0.25] {
            let err = super::to_ipc_command("devmap_clones", Some(&json!({"min_similarity": bad})))
                .expect_err("min_similarity <= 0.0 must be rejected");
            assert!(
                err.message.contains("min_similarity") && err.message.contains("greater than 0"),
                "{}",
                err.message
            );
        }
        assert!(
            super::to_ipc_command("devmap_clones", Some(&json!({"min_similarity": 0.01}))).is_ok()
        );
    }

    #[tokio::test]
    async fn blank_search_explore_and_trace_return_is_error_with_recovery_hint() {
        let _scratch = scratch("blank-query-errors");
        let db = build_generations(&_scratch.0, 1);
        let slot = Arc::new(StoreSlot::new(&db));

        for (id, tool, arguments) in [
            (1, "devmap_search", json!({"query": ""})),
            (2, "devmap_search", json!({"query": "   \t "})),
            (3, "devmap_explore", json!({"query": ""})),
            (4, "devmap_explore", json!({"query": "  \n "})),
            (5, "devmap_trace", json!({"from": ""})),
            (6, "devmap_trace", json!({"from": "   "})),
            (7, "devmap_trace", json!({"from": "foo", "to": ""})),
            (8, "devmap_trace", json!({"from": "foo", "to": "   "})),
        ] {
            let frame = json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {"name": tool, "arguments": arguments}
            })
            .to_string();
            let reply = handle_line(&slot, &frame).await.expect("tool call reply");
            assert!(
                reply.get("error").is_none(),
                "{tool} {arguments} must return in-band tool error: {reply}"
            );
            assert_eq!(
                reply["result"]["isError"],
                json!(true),
                "{tool} {arguments} must set isError: true: {reply}"
            );
            let text = reply["result"]["content"][0]["text"]
                .as_str()
                .expect("error text");
            assert!(
                text.contains("pass "),
                "{tool} {arguments} must include a recovery hint: {text}"
            );
        }
    }

    #[test]
    fn dispatch_with_stacked_overlay_fails_closed_for_stacked_base_without_lease_but_allows_devmap_sqlite(
    ) {
        let dir = std::env::temp_dir().join(format!(
            "devmap-stacked-fail-closed-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let engine = Arc::new(Store::open_in_memory().unwrap());
        let lanes = super::LaneCache::new();
        let cancel = devmap_query::Cancel::new();
        let unapplied = crate::protocol::UnappliedEdits::default();

        // Stacked base.sqlite with no stack_lease.json under attr_root must fail closed.
        let stacked_base = dir.join(".devmap/codeintel/stack/base.sqlite");
        let stacked_target = super::CheckedOutTarget::Store(
            crate::repo_scope::StoreLease::detached(Arc::clone(&engine)),
            super::RepositoryRef {
                root: dir.clone(),
                store: Some(stacked_base.clone()),
                resolved_from: "test",
            },
        );
        let err = super::dispatch_with_stacked_overlay(
            &stacked_target,
            &lanes,
            super::IpcRequest {
                version: super::PROTOCOL_VERSION,
                command: super::IpcCommand::Status {
                    summary: false,
                    no_freshness_walk: false,
                },
            },
            super::AnswerShape::Plain,
            &cancel,
            &unapplied,
        )
        .expect_err("stacked base.sqlite without a lane lease must fail closed");
        let msg = err.to_string();
        assert!(
            msg.contains(&stacked_base.display().to_string()),
            "error must name the stacked store path: {msg}"
        );
        assert!(
            msg.contains(&dir.display().to_string()),
            "error must name the repository root: {msg}"
        );
        assert!(
            msg.contains("devmap seed --stacked"),
            "error must include actionable recovery guidance: {msg}"
        );

        // Non-stacked devmap.sqlite with no lane lease must still dispatch directly.
        let regular_store = dir.join(".devmap/codeintel/devmap.sqlite");
        let regular_target = super::CheckedOutTarget::Store(
            crate::repo_scope::StoreLease::detached(Arc::clone(&engine)),
            super::RepositoryRef {
                root: dir.clone(),
                store: Some(regular_store),
                resolved_from: "test",
            },
        );
        let ok = super::dispatch_with_stacked_overlay(
            &regular_target,
            &lanes,
            super::IpcRequest {
                version: super::PROTOCOL_VERSION,
                command: super::IpcCommand::Status {
                    summary: false,
                    no_freshness_walk: false,
                },
            },
            super::AnswerShape::Plain,
            &cancel,
            &unapplied,
        )
        .expect("non-stacked devmap.sqlite must dispatch normally when no lane lease exists");
        assert!(
            ok.value.is_object(),
            "expected status JSON object: {}",
            ok.value
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn instructions_cover_all_tools_and_respect_token_budget() {
        let all = super::instructions_for(super::ToolSet::All);
        let core = super::instructions_for(super::ToolSet::Core);

        // Every served tool in TOOLS must appear in INSTRUCTIONS_ALL.
        for name in super::TOOL_NAMES {
            assert!(
                all.contains(name),
                "INSTRUCTIONS_ALL must include served tool '{name}':\n{all}"
            );
        }
        for previously_omitted in [
            "devmap_arch_check",
            "devmap_workspace_clones",
            "devmap_workspace_dead",
        ] {
            assert!(
                all.contains(previously_omitted),
                "INSTRUCTIONS_ALL must include '{previously_omitted}'"
            );
        }

        // Every core tool in core_tool_names() must appear in INSTRUCTIONS_CORE.
        for name in super::core_tool_names() {
            assert!(
                core.contains(name),
                "INSTRUCTIONS_CORE must include core tool '{name}':\n{core}"
            );
        }

        // Enforce a strict connect-time prompt budget so tool additions cannot
        // silently bloat every session prompt.
        const MAX_ALL_BYTES: usize = 1400;
        const MAX_ALL_EST_TOKENS: usize = 350;
        const MAX_CORE_BYTES: usize = 750;

        let est_all_tokens = all.len().div_ceil(4);
        assert!(
            all.len() <= MAX_ALL_BYTES,
            "INSTRUCTIONS_ALL exceeded byte budget: {} > {MAX_ALL_BYTES}\n{all}",
            all.len()
        );
        assert!(
            est_all_tokens <= MAX_ALL_EST_TOKENS,
            "INSTRUCTIONS_ALL exceeded estimated token budget: {est_all_tokens} > {MAX_ALL_EST_TOKENS}\n{all}"
        );
        assert!(
            core.len() <= MAX_CORE_BYTES,
            "INSTRUCTIONS_CORE exceeded byte budget: {} > {MAX_CORE_BYTES}\n{core}",
            core.len()
        );
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use devmap_store::Store;
    use serde_json::{json, Value};

    use super::{handle_line, normalize_recovery_hints, StoreSlot, ToolSet};

    struct TempDirGuard(PathBuf);

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_dir(tag: &str) -> TempDirGuard {
        let root = std::env::temp_dir().join(format!(
            "devmap-mcp-recovery-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        TempDirGuard(root)
    }

    fn build_multi_hop_store(root: &Path) -> PathBuf {
        let store_path = devmap_extract::paths::store_path(root);
        std::fs::create_dir_all(store_path.parent().unwrap()).unwrap();
        let src = "\
def verify_sig(token):
    return token == 'ok'

def authenticate(token):
    return verify_sig(token)

def handle_request(token):
    return authenticate(token)
";
        let extraction = devmap_extract::extract_file("src/handlers.py", src);
        let extractions = vec![extraction];
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&extractions);
        let resolution = resolver.resolve_all(&extractions).unwrap();
        let analysis = devmap_analyze::analyze(&extractions, &resolution);
        let store = Store::open(&store_path).expect("create store");
        store
            .save_generation(&extractions, &resolution, &analysis)
            .expect("generation");
        store_path
    }

    fn extract_devmap_tokens(text: &str) -> Vec<&str> {
        let bytes = text.as_bytes();
        let mut tokens = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            let at_boundary =
                i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            if at_boundary && text[i..].starts_with("devmap_") {
                let mut end = i + "devmap_".len();
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
                {
                    end += 1;
                }
                tokens.push(&text[i..end]);
                i = end;
            } else {
                i += text[i..].chars().next().map_or(1, char::len_utf8);
            }
        }
        tokens
    }

    #[tokio::test]
    async fn trace_depth_exhaustion_recommends_depth_and_retry_succeeds_in_both_profiles() {
        let scratch_dir = temp_dir("trace-depth");
        let root = scratch_dir.0.canonicalize().unwrap();
        let db = build_multi_hop_store(&root);

        for tool_set in [ToolSet::Core, ToolSet::All] {
            let slot = Arc::new(StoreSlot::new(&db).with_tool_set(tool_set));
            let call = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "devmap_trace",
                    "arguments": {
                        "from": "handle_request",
                        "to": "verify_sig",
                        "depth": 1
                    }
                }
            })
            .to_string();
            let reply = handle_line(&slot, &call)
                .await
                .expect("trace exhaustion reply");
            assert!(reply.get("error").is_none(), "{tool_set:?}: {reply}");
            assert_eq!(
                reply["result"]["isError"],
                json!(false),
                "{tool_set:?}: {reply}"
            );

            let sc = &reply["result"]["structuredContent"];
            let reason = sc["resolution"]["Unavailable"]["reason"]
                .as_str()
                .expect("Unavailable reason");
            assert!(
                reason.contains("depth") && !reason.contains("max_depth"),
                "{tool_set:?}: resolution reason must name `depth`, not `max_depth`: {reason}"
            );

            let recovery = &sc["recovery"];
            assert_eq!(recovery["kind"], json!("path_exhausted"), "{recovery}");
            let msg = recovery["message"].as_str().expect("recovery.message");
            assert!(
                msg.contains("depth") && !msg.contains("max_depth"),
                "{tool_set:?}: recovery.message must name `depth`, not `max_depth`: {msg}"
            );
            let next_tool = recovery["next_tool"].as_str().expect("recovery.next_tool");
            assert_eq!(next_tool, "devmap_trace");

            // Retry using the recommended tool and `depth` parameter.
            let retry = json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": next_tool,
                    "arguments": {
                        "from": "handle_request",
                        "to": "verify_sig",
                        "depth": 5
                    }
                }
            })
            .to_string();
            let retry_reply = handle_line(&slot, &retry).await.expect("trace retry reply");
            assert!(
                retry_reply.get("error").is_none(),
                "{tool_set:?}: {retry_reply}"
            );
            assert_eq!(
                retry_reply["result"]["isError"],
                json!(false),
                "{tool_set:?}: {retry_reply}"
            );
            let items = retry_reply["result"]["structuredContent"]["items"]
                .as_array()
                .expect("trace retry items");
            assert!(
                !items.is_empty(),
                "{tool_set:?}: retrying with larger depth must find the path"
            );
        }
    }

    #[tokio::test]
    async fn search_empty_normalizes_recovery_hints_per_profile_and_next_tool_executes() {
        let scratch_dir = temp_dir("search-profile");
        let root = scratch_dir.0.canonicalize().unwrap();
        let db = build_multi_hop_store(&root);

        for (tool_set, expected_next_tool) in [
            (ToolSet::Core, "devmap_ask_evidence"),
            (ToolSet::All, "devmap_ask"),
        ] {
            let slot = Arc::new(StoreSlot::new(&db).with_tool_set(tool_set));
            let call = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "devmap_search",
                    "arguments": {
                        "query": "zzz_no_such_symbol_zzz"
                    }
                }
            })
            .to_string();
            let reply = handle_line(&slot, &call).await.expect("empty search reply");
            assert!(reply.get("error").is_none(), "{tool_set:?}: {reply}");
            assert_eq!(
                reply["result"]["isError"],
                json!(false),
                "{tool_set:?}: {reply}"
            );

            let sc = &reply["result"]["structuredContent"];
            let text_val: Value = serde_json::from_str(
                reply["result"]["content"][0]["text"]
                    .as_str()
                    .expect("text mirror"),
            )
            .expect("text mirror JSON");
            assert_eq!(
                &text_val, sc,
                "{tool_set:?}: content[0].text and structuredContent must stay identical"
            );

            let recovery = &sc["recovery"];
            let next_tool = recovery["next_tool"].as_str().expect("recovery.next_tool");
            assert_eq!(
                next_tool, expected_next_tool,
                "{tool_set:?}: unexpected recovery.next_tool in {recovery}"
            );
            let msg = recovery["message"].as_str().expect("recovery.message");
            match tool_set {
                ToolSet::Core => {
                    assert!(
                        msg.contains("devmap_ask_evidence"),
                        "Core recovery.message must recommend devmap_ask_evidence: {msg}"
                    );
                    assert!(
                        msg.contains("devmap literals"),
                        "Core recovery.message must substitute CLI guidance for devmap_literals: {msg}"
                    );
                    for tok in extract_devmap_tokens(msg) {
                        assert!(
                            tool_set.serves(tok),
                            "Core recovery.message must not name unserved MCP tool `{tok}`: {msg}"
                        );
                    }
                }
                ToolSet::All => {
                    assert!(
                        msg.contains("devmap_ask"),
                        "All recovery.message must retain devmap_ask: {msg}"
                    );
                    assert!(
                        msg.contains("devmap_literals"),
                        "All recovery.message must retain devmap_literals: {msg}"
                    );
                }
            }

            // Follow the emitted next_tool through handle_line and verify it succeeds cleanly.
            let followup = json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": next_tool,
                    "arguments": {
                        "query": "handle request"
                    }
                }
            })
            .to_string();
            let followup_reply = handle_line(&slot, &followup).await.expect("followup reply");
            assert!(
                followup_reply.get("error").is_none(),
                "{tool_set:?}: followup {next_tool} returned RPC error: {followup_reply}"
            );
            assert_eq!(
                followup_reply["result"]["isError"],
                json!(false),
                "{tool_set:?}: followup {next_tool} returned tool error: {followup_reply}"
            );
        }
    }

    #[test]
    fn normalize_recovery_hints_handles_nested_cli_fallbacks_and_preserves_non_recovery_fields() {
        let mut payload = json!({
            "note": "Keep devmap_ask and devmap_literals intact outside recovery.",
            "definitions": {
                "recovery": {
                    "kind": "route_not_found",
                    "message": "No route matched '/health'. Use devmap_routes to list all routes.",
                    "next_tool": "devmap_routes"
                }
            },
            "groups": [
                {
                    "recovery": {
                        "kind": "cypher_syntax_error",
                        "message": "Unsupported clause in devmap_custom_symbol",
                        "next_tool": "devmap_cypher"
                    }
                },
                {
                    "recovery": {
                        "kind": "no_search_matches",
                        "message": "Try devmap_ask_evidence or devmap_ask or devmap_literals.",
                        "next_tool": "devmap_ask"
                    }
                }
            ]
        });

        // Under ToolSet::All, all declared tools are served and nothing is rewritten.
        let mut all_payload = payload.clone();
        normalize_recovery_hints(&mut all_payload, ToolSet::All);
        assert_eq!(all_payload, payload);

        // Under ToolSet::Core, nested recoveries are normalized while non-recovery fields stay intact.
        normalize_recovery_hints(&mut payload, ToolSet::Core);
        assert_eq!(
            payload["note"],
            json!("Keep devmap_ask and devmap_literals intact outside recovery.")
        );

        let route_rec = &payload["definitions"]["recovery"];
        assert!(
            route_rec.get("next_tool").is_none(),
            "unserved tool without core equivalent must clear next_tool: {route_rec}"
        );
        let route_msg = route_rec["message"].as_str().unwrap();
        assert!(route_msg.contains("devmap routes"), "{route_msg}");
        assert!(!route_msg.contains("devmap_routes"), "{route_msg}");

        let cypher_rec = &payload["groups"][0]["recovery"];
        assert!(
            cypher_rec.get("next_tool").is_none(),
            "devmap_cypher must clear next_tool in core mode: {cypher_rec}"
        );
        let cypher_msg = cypher_rec["message"].as_str().unwrap();
        assert!(
            cypher_msg.contains("devmap_custom_symbol"),
            "non-manifest devmap_* identifier must stay intact: {cypher_msg}"
        );
        assert!(
            cypher_msg.contains("devmap cypher"),
            "cleared next_tool must append manifest CLI command when absent from message: {cypher_msg}"
        );

        let ask_rec = &payload["groups"][1]["recovery"];
        assert_eq!(ask_rec["next_tool"], json!("devmap_ask_evidence"));
        let ask_msg = ask_rec["message"].as_str().unwrap();
        assert!(
            !ask_msg.contains("devmap_ask_evidence_evidence"),
            "must not double-rewrite served prefix-sharing tool names: {ask_msg}"
        );
        assert!(ask_msg.contains("devmap_ask_evidence"), "{ask_msg}");
        assert!(ask_msg.contains("devmap literals"), "{ask_msg}");
        for tok in extract_devmap_tokens(ask_msg) {
            assert!(ToolSet::Core.serves(tok), "unserved token {tok}: {ask_msg}");
        }
    }

    fn collect_json_strings<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
        match value {
            Value::String(s) => out.push(s.as_str()),
            Value::Array(items) => {
                for item in items {
                    collect_json_strings(item, out);
                }
            }
            Value::Object(map) => {
                for child in map.values() {
                    collect_json_strings(child, out);
                }
            }
            _ => {}
        }
    }

    fn extract_backticked_devmap_cli_commands(text: &str) -> Vec<&str> {
        let mut cmds = Vec::new();
        let mut rest = text;
        while let Some(start) = rest.find('`') {
            let after_open = &rest[start + 1..];
            let Some(end) = after_open.find('`') else {
                break;
            };
            let span = &after_open[..end];
            if span.starts_with("devmap ") {
                cmds.push(span);
            }
            rest = &after_open[end + 1..];
        }
        cmds
    }

    #[test]
    fn core_tool_specs_only_reference_served_devmap_tools() {
        for include_context_pack in [false, true] {
            let specs = super::tool_specs_in_with_experimental(ToolSet::Core, include_context_pack);
            let mut violations = Vec::new();

            for spec in &specs {
                let tool_name = spec["name"].as_str().unwrap_or("<unnamed>");
                let mut prose_fields = Vec::new();
                if let Some(desc) = spec["description"].as_str() {
                    prose_fields.push(("description", vec![desc]));
                }
                let mut input_strings = Vec::new();
                collect_json_strings(&spec["inputSchema"], &mut input_strings);
                prose_fields.push(("inputSchema", input_strings));

                let mut output_strings = Vec::new();
                collect_json_strings(&spec["outputSchema"], &mut output_strings);
                prose_fields.push(("outputSchema", output_strings));

                for (field, strings) in prose_fields {
                    for s in strings {
                        for tok in extract_devmap_tokens(s) {
                            let is_manifest_tool = super::manifest_tool(tok).is_some();
                            let is_exp_tool = tok == super::EXP_CONTEXT_PACK_TOOL.0;
                            if !is_manifest_tool && !is_exp_tool {
                                continue;
                            }
                            let is_served =
                                ToolSet::Core.serves(tok) || (include_context_pack && is_exp_tool);
                            if !is_served {
                                violations.push(format!(
                                    "{tool_name}.{field} references unserved `{tok}`"
                                ));
                            }
                        }
                    }
                }
            }

            assert!(
                violations.is_empty(),
                "ToolSet::Core (include_context_pack={include_context_pack}) advertised unserved devmap_* tools:\n{}",
                violations.join("\n")
            );
        }
    }

    #[test]
    fn core_tool_descriptions_cli_fallbacks_budget_and_all_parity() {
        let core_specs = super::tool_specs_in(ToolSet::Core);
        let all_specs = super::tool_specs_in(ToolSet::All);

        let manifest_cli_commands: Vec<String> = super::tool_manifest()
            .tools
            .iter()
            .filter_map(|entry| super::cli_command_for_tool(&entry.name))
            .collect();

        // Every CLI command named in a core-mode description must match `cli_command_for_tool`
        // from `protocols/devmap/tools.v1.json`, and core descriptions must preserve repo_path
        // guidance without self-referential phrasing.
        let mut core_cli_count = 0usize;
        let mut core_desc_bytes = 0usize;
        for spec in &core_specs {
            let name = spec["name"].as_str().unwrap();
            let desc = spec["description"].as_str().unwrap();
            core_desc_bytes += desc.len();

            assert!(
                desc.contains("repo_path") && desc.contains("repository.root"),
                "{name} core description must preserve with_repo_path_guidance"
            );

            for cli_cmd in extract_backticked_devmap_cli_commands(desc) {
                core_cli_count += 1;
                assert!(
                    manifest_cli_commands.iter().any(|known| known == cli_cmd),
                    "{name} core description names CLI command `{cli_cmd}` not matching cli_command_for_tool in protocols/devmap/tools.v1.json"
                );
            }
        }
        assert!(
            core_cli_count >= 5,
            "expected core descriptions to include manifest CLI fallbacks for replaced full-surface tools"
        );

        // Prompt budget: total byte size of ToolSet::Core descriptions must be <= the ToolSet::All
        // baseline for the same 11 core tools.
        let all_core_subset_desc_bytes: usize = all_specs
            .iter()
            .filter(|spec| {
                spec["name"]
                    .as_str()
                    .is_some_and(|name| ToolSet::Core.serves(name))
            })
            .map(|spec| spec["description"].as_str().unwrap().len())
            .sum();
        assert!(
            core_desc_bytes <= all_core_subset_desc_bytes,
            "ToolSet::Core total description bytes ({core_desc_bytes}) exceeded baseline ({all_core_subset_desc_bytes})"
        );

        // Parity: ToolSet::All retains full-surface cross-references in descriptions.
        let all_desc = |tool_name: &str| -> &str {
            all_specs.iter().find(|s| s["name"] == tool_name).unwrap()["description"]
                .as_str()
                .unwrap()
        };
        assert!(all_desc("devmap_search").contains("devmap_literals"));
        assert!(all_desc("devmap_ask_evidence").contains("devmap_ask`"));
        assert!(all_desc("devmap_impact").contains("devmap_blast"));
        assert!(all_desc("devmap_impact").contains("devmap_neighbors"));
        assert!(all_desc("devmap_trace").contains("devmap_dependencies"));
        assert!(all_desc("devmap_explore").contains("devmap_literals"));
        assert!(all_desc("devmap_explore").contains("devmap_dependencies"));
        assert!(all_desc("devmap_explore").contains("devmap_neighbors"));
        assert!(all_desc("devmap_explore").contains("devmap_blast"));
    }

    #[test]
    fn mcp_rejects_out_of_range_merge_queue_and_semantic_conflicts_limits() {
        let validate_tool_call = |tool: &str, args: serde_json::Value| -> Result<(), String> {
            let cmd = super::to_ipc_command(tool, Some(&args)).map_err(|e| e.message)?;
            crate::protocol::validate_request(&crate::protocol::IpcRequest {
                version: crate::protocol::PROTOCOL_VERSION,
                command: cmd,
            })
        };

        let targets_33: Vec<String> = (0..=devmap_query::MAX_MERGE_QUEUE_TARGETS)
            .map(|i| format!("branch-{i}"))
            .collect();
        assert!(
            validate_tool_call("devmap_merge_queue_plan", json!({"targets": targets_33})).is_err()
        );
        assert!(validate_tool_call(
            "devmap_merge_queue_plan",
            json!({"targets": ["HEAD"], "max_targets": 0})
        )
        .is_err());
        assert!(validate_tool_call(
            "devmap_merge_queue_plan",
            json!({"targets": ["HEAD"], "max_targets": 33})
        )
        .is_err());
        assert!(validate_tool_call(
            "devmap_merge_queue_plan",
            json!({"targets": ["HEAD"], "limit": 0})
        )
        .is_err());
        assert!(validate_tool_call(
            "devmap_merge_queue_plan",
            json!({"targets": ["HEAD"], "limit": 129})
        )
        .is_err());

        assert!(validate_tool_call(
            "devmap_semantic_conflicts",
            json!({"target_a": "main", "target_b": "HEAD", "limit": 0})
        )
        .is_err());
        assert!(validate_tool_call(
            "devmap_semantic_conflicts",
            json!({"target_a": "main", "target_b": "HEAD", "limit": 129})
        )
        .is_err());
        assert!(validate_tool_call(
            "devmap_semantic_conflicts",
            json!({"target_a": "main", "target_b": "HEAD", "limit": 128})
        )
        .is_ok());
    }

    #[tokio::test]
    async fn default_tool_set_is_core_and_lists_eleven_core_tools() {
        assert_eq!(super::ToolSet::default(), super::ToolSet::Core);
        let dir = std::env::temp_dir().join(format!(
            "devmap-default-tool-set-core-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let db = dir.join(".devmap/devmap.sqlite");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let _store = devmap_store::Store::open(&db).unwrap();
        let slot = std::sync::Arc::new(super::StoreSlot::new(&db));
        assert_eq!(slot.tool_set(), super::ToolSet::Core);

        let parsed = super::handle_line(&slot, r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
            .await
            .expect("tools/list reply");
        let mut listed: Vec<&str> = parsed["result"]["tools"]
            .as_array()
            .expect("tools array")
            .iter()
            .map(|t| t["name"].as_str().expect("tool name"))
            .collect();
        listed.sort();
        let mut expected: Vec<&str> = super::core_tool_names().to_vec();
        expected.sort();
        assert_eq!(listed, expected);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diagnostics_kind_is_symbol_kind_and_clone_kind_filters_clones() {
        let validate_tool_call =
            |tool: &str, args: Value| -> Result<crate::protocol::IpcCommand, String> {
                let cmd = super::to_ipc_command(tool, Some(&args))
                    .map_err(|err| err.message().to_string())?;
                let req = crate::protocol::IpcRequest {
                    version: crate::protocol::PROTOCOL_VERSION,
                    command: cmd,
                };
                crate::protocol::validate_request(&req)?;
                Ok(req.command)
            };

        // dead_symbols accepts symbol kind in `kind` and folds it into `kinds`.
        let cmd = validate_tool_call(
            "devmap_diagnostics",
            json!({"check": "dead_symbols", "kind": "function"}),
        )
        .expect("dead_symbols with kind=function must succeed");
        assert!(matches!(
            cmd,
            crate::protocol::IpcCommand::Diagnostics { ref kinds, .. } if kinds == &vec!["function".to_string()]
        ));

        // dead_symbols rejects `clone_kind` and rejects clone types in `kind`.
        assert!(validate_tool_call(
            "devmap_diagnostics",
            json!({"check": "dead_symbols", "clone_kind": "exact"})
        )
        .is_err());
        assert!(validate_tool_call(
            "devmap_diagnostics",
            json!({"check": "dead_symbols", "kind": "exact"})
        )
        .is_err());

        // clones accepts `clone_kind`, rejects clone types in `kind` (directing
        // caller to `clone_kind`), and rejects passing both or passing a symbol kind.
        let cmd = validate_tool_call(
            "devmap_diagnostics",
            json!({"check": "clones", "clone_kind": "exact"}),
        )
        .expect("clones with clone_kind=exact must succeed");
        assert!(matches!(
            cmd,
            crate::protocol::IpcCommand::Diagnostics { ref clone_kind, .. } if clone_kind.as_deref() == Some("exact")
        ));

        let legacy_err = validate_tool_call(
            "devmap_diagnostics",
            json!({"check": "clones", "kind": "exact"}),
        )
        .expect_err("clones with legacy kind=exact must be rejected");
        assert!(
            legacy_err.contains("clone_kind"),
            "error should direct caller to clone_kind: {legacy_err}"
        );

        assert!(validate_tool_call(
            "devmap_diagnostics",
            json!({"check": "clones", "kind": "exact", "clone_kind": "near"})
        )
        .is_err());
        assert!(validate_tool_call(
            "devmap_diagnostics",
            json!({"check": "clones", "kind": "function"})
        )
        .is_err());

        // snapshot accepts both symbol kind in `kind` and clone type in `clone_kind`,
        // and rejects clone types in `kind`.
        let cmd = validate_tool_call(
            "devmap_diagnostics",
            json!({"check": "snapshot", "kind": "function", "clone_kind": "structural"}),
        )
        .expect("snapshot with kind=function and clone_kind=structural must succeed");
        assert!(matches!(
            cmd,
            crate::protocol::IpcCommand::Diagnostics { ref kinds, ref clone_kind, .. }
            if kinds == &vec!["function".to_string()] && clone_kind.as_deref() == Some("structural")
        ));
        assert!(validate_tool_call(
            "devmap_diagnostics",
            json!({"check": "snapshot", "kind": "exact"})
        )
        .is_err());
    }

    #[tokio::test]
    async fn unbuilt_store_synthesizes_index_state_and_is_error_for_previously_exempt_tools() {
        let dir = std::env::temp_dir().join(format!(
            "devmap-unbuilt-exempt-tools-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let db = dir.join(".devmap/devmap.sqlite");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let _store = devmap_store::Store::open(&db).unwrap();
        let slot = std::sync::Arc::new(super::StoreSlot::new(&db));

        let calls = [
            ("devmap_status", json!({})),
            ("devmap_architecture", json!({})),
            ("devmap_explore", json!({"query": "main"})),
            ("devmap_clones", json!({})),
        ];

        for (tool, args) in calls {
            let frame = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": tool,
                    "arguments": args
                }
            });
            let parsed = super::handle_line(&slot, &frame.to_string())
                .await
                .unwrap_or_else(|| panic!("{tool} returned no reply"));
            let result = &parsed["result"];
            assert_eq!(
                result["isError"],
                json!(true),
                "{tool} on unbuilt store must promote isError to true: {parsed}"
            );
            let sc = &result["structuredContent"];
            assert_eq!(
                sc["index_state"],
                json!("unbuilt"),
                "{tool} on unbuilt store must synthesize top-level index_state='unbuilt': {sc}"
            );
            assert!(
                sc["recovery_action"].is_object() && sc["recovery_action"]["command"].is_string(),
                "{tool} on unbuilt store must include non-null recovery_action: {sc}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Intentional non-MCP `IpcCommand` variants (internal socket-only commands).
    const NON_MCP_IPC_COMMANDS: &[&str] = &["handshake", "build", "cache_sync_config"];

    /// Intentional MCP-only schema aliases per command (excluding `repo_path`,
    /// which `with_repo_scope_args` adds to every tool schema). Each entry here
    /// is folded by `to_ipc_command_with_experimental` before `IpcCommand`
    /// deserialization.
    const MCP_ONLY_ALIASES: &[(&str, &[&str])] = &[
        ("search", &["path", "language", "kind"]),
        ("explore", &["path", "language", "kind"]),
        ("dead", &["path", "language", "kind"]),
        ("workspace_dead", &["path", "language", "kind"]),
        ("ask", &["path", "language"]),
        ("ask_evidence", &["path", "language"]),
        ("context_pack", &["path", "language"]),
        ("diagnostics", &["language"]),
    ];

    /// Intentional internal-only `IpcCommand` fields that must not be published
    /// in MCP `describe(cmd)` schemas.
    const INTERNAL_ONLY_IPC_FIELDS: &[(&str, &[&str])] = &[];

    fn collect_ipc_mcp_parity_mismatches(
        ipc_variants: &std::collections::BTreeMap<String, std::collections::BTreeSet<String>>,
        mcp_cmds: &[&str],
        describe_props: &dyn Fn(&str) -> std::collections::BTreeSet<String>,
    ) -> Vec<String> {
        use std::collections::{BTreeMap, BTreeSet};

        let non_mcp: BTreeSet<&str> = NON_MCP_IPC_COMMANDS.iter().copied().collect();
        let exposed: BTreeSet<&str> = mcp_cmds.iter().copied().collect();
        let mcp_aliases: BTreeMap<&str, BTreeSet<&str>> = MCP_ONLY_ALIASES
            .iter()
            .map(|(cmd, fields)| (*cmd, fields.iter().copied().collect()))
            .collect();
        let internal_only: BTreeMap<&str, BTreeSet<&str>> = INTERNAL_ONLY_IPC_FIELDS
            .iter()
            .map(|(cmd, fields)| (*cmd, fields.iter().copied().collect()))
            .collect();

        let mut mismatches = Vec::new();

        for cmd in ipc_variants.keys() {
            if !exposed.contains(cmd.as_str()) && !non_mcp.contains(cmd.as_str()) {
                mismatches.push(format!(
                    "IpcCommand variant `{cmd}` is neither exposed in MCP TOOLS nor listed in NON_MCP_IPC_COMMANDS"
                ));
            }
        }
        for cmd in &non_mcp {
            if !ipc_variants.contains_key(*cmd) {
                mismatches.push(format!(
                    "NON_MCP_IPC_COMMANDS lists `{cmd}` which does not exist in IpcCommand"
                ));
            }
            if exposed.contains(cmd) {
                mismatches.push(format!(
                    "command `{cmd}` is listed in NON_MCP_IPC_COMMANDS but is exposed in MCP TOOLS"
                ));
            }
        }

        for &cmd in mcp_cmds {
            let Some(ipc_fields) = ipc_variants.get(cmd) else {
                mismatches.push(format!(
                    "MCP command `{cmd}` has no matching IpcCommand variant"
                ));
                continue;
            };
            let mut schema_props = describe_props(cmd);
            // `repo_path` is injected into every tool schema by `with_repo_scope_args`.
            schema_props.remove("repo_path");

            let allowed_aliases = mcp_aliases.get(cmd);
            let allowed_internal = internal_only.get(cmd);

            for field in ipc_fields {
                let is_internal = allowed_internal.is_some_and(|set| set.contains(field.as_str()));
                if !schema_props.contains(field) && !is_internal {
                    mismatches.push(format!(
                        "describe(\"{cmd}\") is missing IpcCommand field `{field}`"
                    ));
                }
                if schema_props.contains(field) && is_internal {
                    mismatches.push(format!(
                        "INTERNAL_ONLY_IPC_FIELDS lists `{cmd}.{field}` but describe(\"{cmd}\") already exposes it"
                    ));
                }
            }

            for prop in &schema_props {
                let is_alias = allowed_aliases.is_some_and(|set| set.contains(prop.as_str()));
                if !ipc_fields.contains(prop) && !is_alias {
                    mismatches.push(format!(
                        "describe(\"{cmd}\") exposes property `{prop}` not present on IpcCommand::{cmd} or MCP_ONLY_ALIASES"
                    ));
                }
                if ipc_fields.contains(prop) && is_alias {
                    mismatches.push(format!(
                        "MCP_ONLY_ALIASES lists `{cmd}.{prop}` but `{prop}` is already an IpcCommand field"
                    ));
                }
            }

            if let Some(aliases) = allowed_aliases {
                for alias in aliases {
                    if !schema_props.contains(*alias) {
                        mismatches.push(format!(
                            "MCP_ONLY_ALIASES lists stale alias `{cmd}.{alias}` not present in describe(\"{cmd}\")"
                        ));
                    }
                }
            }
            if let Some(internals) = allowed_internal {
                for field in internals {
                    if !ipc_fields.contains(*field) {
                        mismatches.push(format!(
                            "INTERNAL_ONLY_IPC_FIELDS lists stale field `{cmd}.{field}` not present on IpcCommand"
                        ));
                    }
                }
            }
        }

        mismatches
    }

    /// Scans `fn describe(cmd: &str)` in `source` for duplicate JSON object keys
    /// within the same brace scope (e.g. declaring `"kind"` twice in the same
    /// `json!({ "properties": { ... } })` map).
    fn find_duplicate_json_keys_in_describe(source: &str) -> Vec<(String, String)> {
        use std::collections::BTreeSet;

        let after_sig = source
            .split_once("fn describe(cmd: &str) -> (&'static str, Value) {")
            .expect("fn describe must be findable in mcp.rs")
            .1;
        let body_end = after_sig
            .find("\n}\n")
            .expect("closing brace of fn describe must be findable");
        let body = &after_sig[..body_end];

        #[derive(Debug)]
        enum Tok {
            LBrace,
            RBrace,
            Colon,
            FatArrow,
            Str(String),
            Other,
        }

        let bytes = body.as_bytes();
        let mut i = 0;
        let mut tokens = Vec::new();
        while i < bytes.len() {
            let b = bytes[i];
            if b.is_ascii_whitespace() {
                i += 1;
                continue;
            }
            // Line comment
            if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            // Block comment
            if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
                continue;
            }
            // Raw string literal: r#"..."#
            if b == b'r' && i + 1 < bytes.len() && (bytes[i + 1] == b'#' || bytes[i + 1] == b'"') {
                let mut hashes = 0;
                let mut j = i + 1;
                while j < bytes.len() && bytes[j] == b'#' {
                    hashes += 1;
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'"' {
                    j += 1;
                    let start = j;
                    while j < bytes.len() {
                        if bytes[j] == b'"' {
                            let mut k = j + 1;
                            let mut matched = 0;
                            while matched < hashes && k < bytes.len() && bytes[k] == b'#' {
                                matched += 1;
                                k += 1;
                            }
                            if matched == hashes {
                                tokens.push(Tok::Str(body[start..j].to_string()));
                                i = k;
                                break;
                            }
                        }
                        j += 1;
                    }
                    continue;
                }
            }
            // Normal string literal
            if b == b'"' {
                i += 1;
                let mut s = String::new();
                while i < bytes.len() {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        if bytes[i + 1] == b'\n' {
                            i += 2;
                            while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
                                i += 1;
                            }
                            continue;
                        }
                        s.push(bytes[i + 1] as char);
                        i += 2;
                        continue;
                    }
                    if bytes[i] == b'"' {
                        i += 1;
                        break;
                    }
                    s.push(bytes[i] as char);
                    i += 1;
                }
                tokens.push(Tok::Str(s));
                continue;
            }
            if b == b'{' {
                tokens.push(Tok::LBrace);
                i += 1;
                continue;
            }
            if b == b'}' {
                tokens.push(Tok::RBrace);
                i += 1;
                continue;
            }
            if b == b':' {
                if i + 1 < bytes.len() && bytes[i + 1] == b':' {
                    tokens.push(Tok::Other);
                    i += 2;
                } else {
                    tokens.push(Tok::Colon);
                    i += 1;
                }
                continue;
            }
            if b == b'=' && i + 1 < bytes.len() && bytes[i + 1] == b'>' {
                tokens.push(Tok::FatArrow);
                i += 2;
                continue;
            }
            tokens.push(Tok::Other);
            i += 1;
        }

        let mut duplicates = Vec::new();
        let mut current_cmd = String::from("<unknown>");
        let mut scopes: Vec<BTreeSet<String>> = Vec::new();

        for idx in 0..tokens.len() {
            match &tokens[idx] {
                Tok::LBrace => scopes.push(BTreeSet::new()),
                Tok::RBrace => {
                    scopes.pop();
                }
                Tok::Str(s) => {
                    if matches!(tokens.get(idx + 1), Some(Tok::FatArrow)) && scopes.len() == 1 {
                        current_cmd = s.clone();
                    } else if matches!(tokens.get(idx + 1), Some(Tok::Colon)) {
                        if let Some(scope) = scopes.last_mut() {
                            if !scope.insert(s.clone()) {
                                duplicates.push((current_cmd.clone(), s.clone()));
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        duplicates
    }

    #[test]
    fn ipc_command_and_mcp_describe_schema_parity() {
        let ipc_variants = crate::protocol::ipc_command_variant_fields();
        let mut mcp_cmds: Vec<&str> = super::TOOLS.iter().map(|t| t.cmd).collect();
        mcp_cmds.push(super::EXP_CONTEXT_PACK_TOOL.1);

        let mismatches = collect_ipc_mcp_parity_mismatches(&ipc_variants, &mcp_cmds, &|cmd| {
            let (_desc, schema) = super::describe(cmd);
            schema["properties"]
                .as_object()
                .map(|props| props.keys().cloned().collect())
                .unwrap_or_default()
        });

        assert!(
            mismatches.is_empty(),
            "IpcCommand <-> MCP describe() schema parity mismatches:\n  - {}",
            mismatches.join("\n  - ")
        );
    }

    #[test]
    fn describe_schemas_have_no_duplicate_property_keys() {
        let duplicates = find_duplicate_json_keys_in_describe(include_str!("mcp.rs"));
        assert!(
            duplicates.is_empty(),
            "duplicate JSON object keys in describe(): {duplicates:?}"
        );
    }

    #[test]
    fn parity_and_duplicate_key_gates_catch_synthetic_drift() {
        // 1. Adding a dummy field to an exposed IpcCommand variant must fail parity.
        let mut ipc_variants = crate::protocol::ipc_command_variant_fields();
        ipc_variants
            .get_mut("status")
            .expect("status variant")
            .insert("dummy_unexposed_flag".to_string());
        let mut mcp_cmds: Vec<&str> = super::TOOLS.iter().map(|t| t.cmd).collect();
        mcp_cmds.push(super::EXP_CONTEXT_PACK_TOOL.1);

        let mismatches = collect_ipc_mcp_parity_mismatches(&ipc_variants, &mcp_cmds, &|cmd| {
            let (_desc, schema) = super::describe(cmd);
            schema["properties"]
                .as_object()
                .map(|props| props.keys().cloned().collect())
                .unwrap_or_default()
        });
        assert!(
            mismatches
                .iter()
                .any(|m| m.contains("status") && m.contains("dummy_unexposed_flag")),
            "expected parity gate to report missing dummy_unexposed_flag on status, got: {mismatches:?}"
        );

        // 2. Declaring a duplicate key inside a describe() schema must be caught.
        let synthetic_describe = r#"
fn describe(cmd: &str) -> (&'static str, Value) {
    let (description, schema) = match cmd {
        "example" => (
            "desc",
            json!({
                "type": "object",
                "properties": {
                    "dup_key": {"type": "string"},
                    "dup_key": {"type": "boolean"}
                },
                "additionalProperties": false
            }),
        ),
        other => unreachable!("{other}"),
    };
    (description, schema)
}
"#;
        let dups = find_duplicate_json_keys_in_describe(synthetic_describe);
        assert_eq!(dups, vec![("example".to_string(), "dup_key".to_string())]);
    }

    #[test]
    fn repaired_status_merge_queue_plan_and_diagnostics_round_trip() {
        let round_trip = |tool: &str, args: Value| -> crate::protocol::IpcCommand {
            let cmd = super::to_ipc_command(tool, Some(&args))
                .unwrap_or_else(|err| panic!("{tool} failed to_ipc_command: {}", err.message));
            let req = crate::protocol::IpcRequest {
                version: crate::protocol::PROTOCOL_VERSION,
                command: cmd,
            };
            crate::protocol::validate_request(&req)
                .unwrap_or_else(|err| panic!("{tool} failed validate_request: {err}"));
            req.command
        };

        // 1. devmap_status accepts no_freshness_walk.
        let status_cmd = round_trip(
            "devmap_status",
            json!({"summary": true, "no_freshness_walk": true}),
        );
        assert!(matches!(
            status_cmd,
            crate::protocol::IpcCommand::Status {
                summary: true,
                no_freshness_walk: true,
            }
        ));

        // 2. devmap_merge_queue_plan accepts include_merge_tree and external_conflicts.
        let mq_cmd = round_trip(
            "devmap_merge_queue_plan",
            json!({
                "targets": ["pr-1", "pr-2"],
                "include_merge_tree": false,
                "external_conflicts": [
                    {
                        "target_a": "pr-1",
                        "target_b": "pr-2",
                        "source": "git_merge_tree",
                        "paths": ["src/lib.rs"]
                    },
                    {
                        "target_a": "pr-1",
                        "target_b": "pr-2"
                    }
                ]
            }),
        );
        match mq_cmd {
            crate::protocol::IpcCommand::MergeQueuePlan {
                targets,
                include_merge_tree,
                external_conflicts,
                ..
            } => {
                assert_eq!(targets, vec!["pr-1".to_string(), "pr-2".to_string()]);
                assert!(!include_merge_tree);
                assert_eq!(external_conflicts.len(), 2);
                assert_eq!(external_conflicts[0].target_a, "pr-1");
                assert_eq!(external_conflicts[0].target_b, "pr-2");
                assert_eq!(external_conflicts[0].source, "git_merge_tree");
                assert_eq!(external_conflicts[0].paths, vec!["src/lib.rs".to_string()]);
                assert_eq!(external_conflicts[1].source, "git_merge_tree");
                assert!(external_conflicts[1].paths.is_empty());
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // 3. devmap_diagnostics publishes a single `kind` definition with
        // SYMBOL_KIND_LABELS and accurate clone_kind guidance, and round-trips
        // valid symbol kinds while still rejecting legacy clone kinds.
        let (_desc, diag_schema) = super::describe("diagnostics");
        let kind_prop = &diag_schema["properties"]["kind"];
        assert_eq!(
            kind_prop["enum"],
            json!(devmap_query::params::SYMBOL_KIND_LABELS),
            "diagnostics kind property must publish SYMBOL_KIND_LABELS via singular_kind_prop"
        );
        let kind_desc = kind_prop["description"].as_str().unwrap_or_default();
        assert!(
            kind_desc.contains("clone_kind") && !kind_desc.contains("deprecated fallback"),
            "diagnostics kind description must direct callers to clone_kind without stale fallback text: {kind_desc}"
        );

        let diag_cmd = round_trip(
            "devmap_diagnostics",
            json!({"check": "dead_symbols", "kind": "function"}),
        );
        assert!(matches!(
            diag_cmd,
            crate::protocol::IpcCommand::Diagnostics { ref kinds, .. }
                if kinds == &vec!["function".to_string()]
        ));

        let legacy_err = super::to_ipc_command(
            "devmap_diagnostics",
            Some(&json!({"check": "clones", "kind": "exact"})),
        )
        .expect_err("legacy kind=exact must still be rejected");
        assert!(
            legacy_err.message.contains("clone_kind"),
            "legacy kind error must direct caller to clone_kind: {}",
            legacy_err.message
        );
    }
}
