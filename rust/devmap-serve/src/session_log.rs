//! Best-effort MCP query log for session-end insights.
//!
//! A code index that does not record what it withheld cannot tell its author
//! where to improve it. Every `tools/call` appends one JSON line next to the
//! store; a failure to log never fails the call, because an agent's answer
//! matters more than our telemetry.
//!
//! Path: `<store-dir>/sessions/active/<session_stem>.jsonl` (with
//! `<store-dir>/sessions/active/unattributed.jsonl` as fallback and legacy
//! `<store-dir>/sessions/live.jsonl` still readable during migration).

#[cfg(test)]
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use devmap_extract::safe_fs::SafeFile;
use serde::de::DeserializeOwned;
use serde_json::{json, Map, Value};

/// Directory that holds active ledgers and rotated session reports.
pub fn sessions_dir(db_path: &Path) -> PathBuf {
    db_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("sessions")
}

/// Legacy shared live log path, retained for backward-compatible migration.
pub fn live_log_path(db_path: &Path) -> PathBuf {
    sessions_dir(db_path).join("live.jsonl")
}

/// Directory holding per-session active ledgers and active-session registrations.
pub fn active_dir(db_path: &Path) -> PathBuf {
    sessions_dir(db_path).join("active")
}

/// Active ledger path for a specific session.
pub fn active_ledger_path(db_path: &Path, session_id: &str) -> PathBuf {
    active_dir(db_path).join(format!("{}.jsonl", session_file_stem(session_id)))
}

/// Fallback active ledger for queries that could not be attributed to one session.
pub fn unattributed_log_path(db_path: &Path) -> PathBuf {
    active_dir(db_path).join(UNATTRIBUTED_LOG_NAME)
}

/// Active-session registration file for a specific session.
pub fn active_registry_path(db_path: &Path, session_id: &str) -> PathBuf {
    active_dir(db_path).join(format!(
        "{ACTIVE_REGISTRY_PREFIX}{}.json",
        session_file_stem(session_id)
    ))
}

/// Resolve the store anchor file (`devmap.sqlite` or stacked worktree
/// `stack_lease.json`) beside `db_path`. Returns `None` when neither exists so
/// an unresolved slot never creates telemetry directories.
pub fn store_anchor_path(db_path: &Path) -> Option<PathBuf> {
    if db_path.as_os_str().is_empty() {
        return None;
    }
    if db_path.is_file() {
        return Some(db_path.to_path_buf());
    }
    let lease = db_path.parent()?.join("stack_lease.json");
    lease.is_file().then_some(lease)
}

/// Honesty flags extracted from a tool result.
#[derive(Debug, Clone, PartialEq)]
pub struct Honesty {
    pub truncated: bool,
    pub walk_incomplete: Option<Value>,
    pub empty: bool,
}

/// Classify a structured tool payload.
///
/// `truncated` / `walk_incomplete` are searched a few levels down because
/// explore answers nest them per part. `empty` is a top-level judgement only:
/// a nested empty array inside a populated result is not "the tool found
/// nothing".
pub fn classify(structured: &Value) -> Honesty {
    Honesty {
        truncated: find_true(structured, "truncated", 4),
        walk_incomplete: find_truthy(structured, "walk_incomplete", 4),
        empty: looks_empty(structured),
    }
}

/// Environment variable Claude Code sets on every MCP server it spawns.
///
/// Its value is the same identifier the host's hook payloads carry as
/// `session_id` — checked on 2026-10-06 against a live session, whose
/// `devmap mcp` process and PreToolUse marker both named it. Cursor shares one
/// server across tabs and sets nothing, so records from it stay unattributed
/// rather than guessed at.
pub const HOST_SESSION_ENV: &str = "CLAUDE_CODE_SESSION_ID";

/// The `origin` a row carries when the query ran from the `devmap` command
/// line. MCP rows carry no `origin` key, so a reader that predates the field
/// sees them unchanged and a missing key means "MCP".
pub const ORIGIN_CLI: &str = "cli";

/// Longest session identifier kept. Hosts send UUIDs; this bounds a hostile or
/// pathological one before it reaches a record or a file name.
pub const MAX_SESSION_ID_CHARS: usize = 512;

/// A session identifier as recorded: trimmed, non-empty, bounded.
pub fn normalize_session_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.chars().take(MAX_SESSION_ID_CHARS).collect())
}

/// The host session this server process serves, read once.
///
/// A stdio MCP server is spawned per host session, so the environment it was
/// started with names that session for the life of the process.
pub fn host_session_id() -> Option<&'static str> {
    static ID: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    ID.get_or_init(|| {
        std::env::var(HOST_SESSION_ENV)
            .ok()
            .and_then(|raw| normalize_session_id(&raw))
    })
    .as_deref()
}

/// Filesystem-safe, collision-free name for a session.
///
/// The readable prefix keeps a directory debuggable by eye; the FNV-1a suffix
/// is what makes two sessions sharing a 48-character prefix distinct, so a
/// truncated name can never stand for a different session. Shared by every
/// per-session marker — the hook's and this module's — so the two can never
/// disagree about which file is whose.
pub fn session_file_stem(session_id: &str) -> String {
    let digest = fnv1a64(session_id.as_bytes());
    let readable: String = session_id
        .chars()
        .take(48)
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    format!("{readable}.{digest:016x}")
}

/// FNV-1a, written out rather than taken from `DefaultHasher`.
///
/// A marker has to mean the same thing across separate processes, and
/// `DefaultHasher`'s output is explicitly not guaranteed stable across Rust
/// releases. A rebuilt binary that hashed a session differently would treat
/// every live session as new — silently version-dependent.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Directory of "this session has queried" markers, beside the live log.
///
/// Separate from the log because the log is shared by every session working in
/// the repository and is rotated when *any* of them ends: a session's queries
/// can leave `live.jsonl` while it is still running. A marker outlives that.
pub fn queried_dir(db_path: &Path) -> PathBuf {
    sessions_dir(db_path).join("queried")
}

/// Prefix on every queried marker; pruning removes only names carrying it.
const QUERIED_PREFIX: &str = "q.";

/// Newest queried markers kept. A marker is needed only while its session is
/// live, so this bounds the directory without touching any session in use.
pub const MAX_QUERIED_MARKERS: usize = 256;

/// Most directory entries one prune examines, so a directory that somehow grew
/// far past its cap is trimmed over several calls rather than in one stall.
pub const MAX_PRUNE_SCAN: usize = 512;

fn queried_marker(db_path: &Path, session_id: &str) -> PathBuf {
    queried_dir(db_path).join(format!("{QUERIED_PREFIX}{}", session_file_stem(session_id)))
}

/// Whether any query has ever been attributed to a session beside this store.
///
/// The precondition for asking [`session_has_queried`] at all: where no server
/// has ever attributed a query — a host that does not identify its sessions,
/// or a server older than attribution — "no marker" means "cannot tell", not
/// "has not queried".
pub fn attribution_seen(db_path: &Path) -> bool {
    queried_dir(db_path).is_dir()
}

/// Whether this session has made at least one DevMap query against the store.
///
/// O(1) `stat`-only check: inspects the session's `queried/` marker and
/// per-session active ledger metadata without scanning ledger contents.
pub fn session_has_queried(db_path: &Path, session_id: &str) -> bool {
    normalize_session_id(session_id).is_some_and(|id| {
        queried_marker(db_path, &id).is_file() || active_ledger_has_content(db_path, &id)
    })
}

fn active_ledger_has_content(db_path: &Path, session_id: &str) -> bool {
    let path = active_ledger_path(db_path, session_id);
    std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_file() && meta.len() > 0)
}

/// Prefix for active-session registry entries under `sessions/active/`.
const ACTIVE_REGISTRY_PREFIX: &str = "reg.";
/// Fallback ledger filename under `sessions/active/`.
const UNATTRIBUTED_LOG_NAME: &str = "unattributed.jsonl";
/// Temporary prefix used when atomically claiming an active ledger for rotation.
const CLAIM_PREFIX: &str = ".claim.";

/// Maximum concurrent active session registrations retained under `sessions/active/`.
pub const MAX_ACTIVE_SESSIONS: usize = 64;
/// Total byte cap across all files in `sessions/active/`.
pub const MAX_ACTIVE_DIR_BYTES: u64 = 64 * 1024 * 1024;
/// Age after which an unended session registration or active ledger is pruned.
pub const STALE_SESSION_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// Maximum size of a single active-session registration JSON file.
const MAX_REGISTRY_BYTES: u64 = 4096;

fn is_stale(modified: SystemTime, ttl: Duration) -> bool {
    SystemTime::now()
        .duration_since(modified)
        .is_ok_and(|age| age > ttl)
}

/// Register an active session in `sessions/active/reg.<stem>.json`.
///
/// Only writes beside an existing store (`devmap.sqlite` or `stack_lease.json`),
/// enforces safe_fs symlink checks, prunes stale entries, and caps the registry.
pub fn register_active_session(
    db_path: &Path,
    session_id: &str,
    host: &str,
) -> std::io::Result<()> {
    use devmap_extract::safe_fs::{Access, Creation};
    let Some(id) = normalize_session_id(session_id) else {
        return Ok(());
    };
    let Some(anchor) = store_anchor_path(db_path) else {
        return Ok(());
    };
    devmap_extract::safe_fs::inspect_regular(&anchor)?;
    prune_stale_active(db_path, STALE_SESSION_TTL);

    let now = now_ms();
    let payload = json!({
        "session_id": id,
        "host": host,
        "started_ms": now,
        "last_seen_ms": now,
    });
    let bytes = serde_json::to_vec(&payload)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    let path = active_registry_path(db_path, &id);
    let mut file = SafeFile::open(&path, Access::ReadWrite, Creation::IfMissing)?;
    file.rewrite(&bytes)?;
    prune_oldest(
        &active_dir(db_path),
        ACTIVE_REGISTRY_PREFIX,
        MAX_ACTIVE_SESSIONS,
    );
    Ok(())
}

/// Remove an active session registration on `SessionEnd`.
pub fn unregister_active_session(db_path: &Path, session_id: &str) -> std::io::Result<bool> {
    use devmap_extract::safe_fs::PinnedDir;
    let Some(id) = normalize_session_id(session_id) else {
        return Ok(false);
    };
    let dir = match PinnedDir::open(&active_dir(db_path), false) {
        Ok(dir) => dir,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    let name = format!("{ACTIVE_REGISTRY_PREFIX}{}.json", session_file_stem(&id));
    match dir.remove_child(std::ffi::OsStr::new(&name)) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

/// O(1) `stat` check for whether `session_id` has an active registration file.
pub fn is_active_session_registered(db_path: &Path, session_id: &str) -> bool {
    normalize_session_id(session_id).is_some_and(|id| {
        let path = active_registry_path(db_path, &id);
        std::fs::symlink_metadata(&path).is_ok_and(|meta| {
            meta.file_type().is_file()
                && meta
                    .modified()
                    .ok()
                    .is_none_or(|modified| !is_stale(modified, STALE_SESSION_TTL))
        })
    })
}

/// Resolve the single non-stale active session token for `db_path`.
///
/// Returns `Some(session_id)` if and only if exactly one non-stale active
/// session is registered for this store; returns `None` when zero or multiple
/// sessions are active so overlapping sessions never cross-attribute queries.
pub fn resolve_active_session(db_path: &Path) -> Option<String> {
    use devmap_extract::safe_fs::{Access, Creation, PinnedDir};
    let dir = PinnedDir::open(&active_dir(db_path), false).ok()?;
    let entries = std::fs::read_dir(dir.path()).ok()?;
    let mut active: Vec<std::ffi::OsString> = Vec::new();
    for entry in entries.take(MAX_PRUNE_SCAN).flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(ACTIVE_REGISTRY_PREFIX) || !name_str.ends_with(".json") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        if meta
            .modified()
            .ok()
            .is_some_and(|modified| is_stale(modified, STALE_SESSION_TTL))
        {
            continue;
        }
        active.push(name);
        if active.len() > 1 {
            return None;
        }
    }
    let only = active.pop()?;
    let mut file = dir.open_file(&only, Access::Read, Creation::Never).ok()?;
    let text = file.read_text(MAX_REGISTRY_BYTES).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value
        .get("session_id")
        .and_then(Value::as_str)
        .and_then(normalize_session_id)
}

/// Read-only count of non-stale registered active sessions for `db_path`.
pub fn active_session_count(db_path: &Path) -> usize {
    use devmap_extract::safe_fs::PinnedDir;
    let Ok(dir) = PinnedDir::open(&active_dir(db_path), false) else {
        return 0;
    };
    let Ok(entries) = std::fs::read_dir(dir.path()) else {
        return 0;
    };
    let mut count = 0usize;
    for entry in entries.take(MAX_PRUNE_SCAN).flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(ACTIVE_REGISTRY_PREFIX) || !name_str.ends_with(".json") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_file()
            && meta
                .modified()
                .ok()
                .is_none_or(|modified| !is_stale(modified, STALE_SESSION_TTL))
        {
            count += 1;
        }
    }
    count
}

/// Prune stale active-session registrations and orphaned active ledgers whose
/// `SessionEnd` never ran (for example, after a host crash).
pub fn prune_stale_active(db_path: &Path, ttl: Duration) {
    use devmap_extract::safe_fs::PinnedDir;
    let Ok(dir) = PinnedDir::open(&active_dir(db_path), false) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir.path()) else {
        return;
    };
    for entry in entries.take(MAX_PRUNE_SCAN).flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let eligible = (name_str.starts_with(ACTIVE_REGISTRY_PREFIX)
            && name_str.ends_with(".json"))
            || (name_str.ends_with(".jsonl") && name_str != UNATTRIBUTED_LOG_NAME)
            || name_str.starts_with(CLAIM_PREFIX);
        if !eligible {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta
            .modified()
            .ok()
            .is_some_and(|modified| is_stale(modified, ttl))
        {
            let _ = dir.remove_child(&name);
        }
    }
}

fn active_dir_total_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.take(MAX_PRUNE_SCAN).flatten() {
        if let Ok(meta) = entry.metadata() {
            if meta.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

/// Record that `session_id` has queried. Idempotent; exclusive creation makes
/// the first writer of a concurrent burst the only one that prunes.
///
/// Through `SafeFile` like the log beside it, so a linked `queried` directory
/// cannot become permission to create files in its target.
fn mark_queried(db_path: &Path, session_id: &str) -> std::io::Result<()> {
    use devmap_extract::safe_fs::{Access, Creation};
    let marker = queried_marker(db_path, session_id);
    if marker.is_file() {
        return Ok(());
    }
    match SafeFile::open(&marker, Access::Append, Creation::New) {
        Ok(_) => {
            prune_oldest(&queried_dir(db_path), QUERIED_PREFIX, MAX_QUERIED_MARKERS);
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

/// Keep the newest `cap` files named `prefix*` in `dir` and drop the rest.
///
/// Bounded twice: at most [`MAX_PRUNE_SCAN`] entries are examined, and only
/// names carrying `prefix` are eligible, so nothing else sharing the directory
/// can be removed. Every error is swallowed — pruning is housekeeping, and
/// housekeeping must never fail the call that triggered it.
pub fn prune_oldest(dir: &Path, prefix: &str, cap: usize) {
    if let Ok(pinned) = devmap_extract::safe_fs::PinnedDir::open(dir, false) {
        prune_oldest_in(&pinned, prefix, cap);
    }
}

/// [`prune_oldest`] over a directory already pinned by `safe_fs`: removal is
/// by name relative to the pinned handle, so a link swapped in afterwards
/// cannot redirect a delete, and a linked directory is never pinned at all.
pub fn prune_oldest_in(dir: &devmap_extract::safe_fs::PinnedDir, prefix: &str, cap: usize) {
    let Ok(entries) = std::fs::read_dir(dir.path()) else {
        return;
    };
    let mut markers: Vec<(SystemTime, std::ffi::OsString)> = Vec::new();
    for entry in entries.take(MAX_PRUNE_SCAN).flatten() {
        let name = entry.file_name();
        if !name.to_str().is_some_and(|name| name.starts_with(prefix)) {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        markers.push((modified, name));
    }
    if markers.len() <= cap {
        return;
    }
    markers.sort_by_key(|left| std::cmp::Reverse(left.0));
    for (_, name) in markers.into_iter().skip(cap) {
        let _ = dir.remove_child(&name);
    }
}

/// Append one query record. Never returns an error the caller should honour.
///
/// `session_id` is the host session the call came from ([`host_session_id`]
/// for a stdio server), recorded on the row and, when present, marked in
/// [`queried_dir`] so a hook can tell a session that has asked DevMap anything
/// from one that has not without reading the log.
pub fn append_query(
    db_path: &Path,
    session_id: Option<&str>,
    tool: &str,
    args: Option<&Value>,
    structured: Option<&Value>,
    error: Option<&str>,
    latency_ms: u64,
) {
    append_query_from(
        None, db_path, session_id, tool, args, structured, error, latency_ms,
    );
}

/// [`append_query`] for a caller that is not the MCP server. `origin` (see
/// [`ORIGIN_CLI`]) is written as an additive `origin` key; `None` writes the
/// MCP row, byte for byte as before.
#[allow(clippy::too_many_arguments)]
pub fn append_query_from(
    origin: Option<&str>,
    db_path: &Path,
    session_id: Option<&str>,
    tool: &str,
    args: Option<&Value>,
    structured: Option<&Value>,
    error: Option<&str>,
    latency_ms: u64,
) {
    let (truncated, walk_incomplete, empty) = match structured {
        Some(value) => {
            let honesty = classify(value);
            (
                json!(honesty.truncated),
                honesty.walk_incomplete.unwrap_or(Value::Null),
                json!(honesty.empty && error.is_none()),
            )
        }
        None if origin == Some(ORIGIN_CLI) => (Value::Null, Value::Null, Value::Null),
        None => (json!(false), Value::Null, json!(false)),
    };
    // Only log beside a store that actually exists (either standalone
    // `devmap.sqlite` or a stacked worktree `stack_lease.json`). An unresolved
    // slot's preview path was `store_path(cwd)`, which under a host launched
    // from `$HOME` created `~/.devmap/.../sessions/`.
    let Some(anchor) = store_anchor_path(db_path) else {
        return;
    };
    // Resolve host-agnostic session attribution: explicit session ID wins; when
    // absent (CLI subshells or non-Claude hosts), bind to the repository's
    // single active session if unambiguous, otherwise stay unattributed.
    let session_id = session_id
        .and_then(normalize_session_id)
        .or_else(|| resolve_active_session(db_path));
    let mut record = json!({
        "ts_ms": now_ms(),
        "session_id": session_id,
        "tool": tool,
        "args": sanitize_args(args),
        "ok": error.is_none(),
        "error": error,
        "truncated": truncated,
        "walk_incomplete": walk_incomplete,
        "empty": empty,
        "latency_ms": latency_ms,
    });
    if let (Some(origin), Some(object)) = (origin, record.as_object_mut()) {
        object.insert("origin".to_string(), json!(origin));
    }
    let Ok(line) = serde_json::to_string(&record) else {
        return;
    };
    let target_path = match &session_id {
        Some(id) => active_ledger_path(db_path, id),
        None => unattributed_log_path(db_path),
    };
    let result = (|| -> std::io::Result<()> {
        use devmap_extract::safe_fs::{Access, Creation, SafeFile};
        // Inspect the raw store anchor ancestry too: a linked state directory
        // must not become permission to create telemetry in its target.
        // Inspected, not opened: this runs after every query against a store
        // this process holds open, and closing a handle on it releases the
        // connection's SQLite locks — see `safe_fs::inspect_regular`.
        devmap_extract::safe_fs::inspect_regular(&anchor)?;
        let active = active_dir(db_path);
        let row_bytes = line.len() as u64 + 1;
        if line.len() > MAX_ROW_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "session log row exceeds MAX_ROW_BYTES",
            ));
        }
        let mut dir_bytes = active_dir_total_bytes(&active);
        if dir_bytes.saturating_add(row_bytes) > MAX_ACTIVE_DIR_BYTES {
            prune_stale_active(db_path, STALE_SESSION_TTL);
            dir_bytes = active_dir_total_bytes(&active);
            if dir_bytes.saturating_add(row_bytes) > MAX_ACTIVE_DIR_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "active session log directory limit reached; finish or rotate sessions",
                ));
            }
        }
        let mut file = SafeFile::open(&target_path, Access::Append, Creation::IfMissing)?;
        if file.metadata()?.len().saturating_add(row_bytes) > MAX_SESSION_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "session log limit reached; finish or rotate the session",
            ));
        }
        append_line(&mut file, &line)
    })();
    if let Err(error) = result {
        // The CLI's diagnostics go to the caller's stderr, which agents parse
        // beside --json, so a CLI row's failed write stays below INFO.
        if origin.is_some() {
            tracing::debug!("query logging skipped: {error}");
        } else {
            tracing::warn!("query logging skipped: {error}");
        }
    }
    // Independent of the log: a log at its size limit refuses the row, and the
    // session has still queried. Behind the same store-exists check above.
    if let Some(id) = &session_id {
        if let Err(error) = mark_queried(db_path, id) {
            if origin.is_some() {
                tracing::debug!("queried-session marker skipped: {error}");
            } else {
                tracing::warn!("queried-session marker skipped: {error}");
            }
        }
    }
}

/// Append one record and its terminator in a single write.
///
/// `writeln!` sends the body and the newline as two writes, and `SafeFile`
/// derefs to an unbuffered `File`, so those are two `write` calls. `O_APPEND`
/// makes each one atomic against other appenders but says nothing about the
/// pair, so a second process lands in the gap and the two records share a
/// line. That is not theoretical: eight concurrent writers tore hundreds of
/// 2000 records, and the logs this machine had accumulated held sixteen such
/// lines across two repositories.
///
/// One `write_all` of body-plus-newline closes that window. A short write on a
/// full disk could still split a record, which is why the reader counts what
/// it cannot parse instead of trusting this to be perfect.
pub fn append_line(file: &mut SafeFile, line: &str) -> std::io::Result<()> {
    let mut bytes = Vec::with_capacity(line.len() + 1);
    bytes.extend_from_slice(line.as_bytes());
    bytes.push(b'\n');
    file.write_all(&bytes)
}

/// One ledger read: the records that parsed, and how many lines did not.
#[derive(Debug, Clone)]
pub struct Ledger<T> {
    pub records: Vec<T>,
    /// Lines that were present but did not parse.
    ///
    /// Carried rather than folded away because a read that lost records must
    /// never look like a read that found none. The count is what lets a report
    /// say "93 records, 4 unreadable" instead of quietly reporting 93.
    pub malformed: u64,
}

// Hand-written so an empty read needs nothing of `T`: `derive(Default)` would
// bound it on `T: Default` for no reason, since the empty ledger holds no `T`.
impl<T> Default for Ledger<T> {
    fn default() -> Self {
        Self {
            records: Vec::new(),
            malformed: 0,
        }
    }
}

/// Parse a JSON-lines ledger, skipping and counting what will not parse.
///
/// Failing closed on the first bad line is what made one torn record fatal:
/// `session-report` returned `Err`, so the rotation that would have retired
/// the bad line never ran, the live log grew instead, and at
/// [`MAX_SESSION_BYTES`] logging would have stopped altogether. The ledger
/// could not recover from a single tear without a human deleting the file.
///
/// Skipping is therefore the recovering choice. Counting is what keeps it
/// honest.
pub fn parse_jsonl<T: DeserializeOwned>(text: &str) -> Ledger<T> {
    let mut records = Vec::new();
    let mut malformed = 0u64;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<T>(line) {
            Ok(record) => records.push(record),
            Err(_) => malformed = malformed.saturating_add(1),
        }
    }
    Ledger { records, malformed }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

const ARGS_CAP: usize = 2048;
pub const MAX_SESSION_BYTES: u64 = 8 * 1024 * 1024;

/// Longest single row the live log accepts; a longer one is refused outright.
pub const MAX_ROW_BYTES: usize = 16 * 1024;

fn sanitize_args(args: Option<&Value>) -> Value {
    let Some(value) = args else {
        return Value::Null;
    };
    let mut cloned = value.clone();
    if let Some(obj) = cloned.as_object_mut() {
        if let Some(content) = obj.remove("content") {
            obj.insert(
                "content".into(),
                json!({"_omitted": true, "bytes": content.to_string().len()}),
            );
        }
    }
    match serde_json::to_string(&cloned) {
        Ok(text) if text.len() > ARGS_CAP => json!({
            "_truncated_args": true,
            "preview": text.chars().take(ARGS_CAP).collect::<String>(),
        }),
        Ok(_) => cloned,
        Err(_) => Value::Null,
    }
}

fn looks_empty(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    for key in [
        "items",
        "definitions",
        "paths",
        "groups",
        "hits",
        "results",
        "clones",
        "links",
    ] {
        if let Some(Value::Array(items)) = obj.get(key) {
            return items.is_empty();
        }
    }
    false
}

fn find_true(value: &Value, key: &str, depth: u8) -> bool {
    matches!(find_flag(value, key, depth), Some(Value::Bool(true)))
}

fn find_truthy(value: &Value, key: &str, depth: u8) -> Option<Value> {
    match find_flag(value, key, depth) {
        Some(Value::Bool(false)) | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        other => other,
    }
}

fn find_flag(value: &Value, key: &str, depth: u8) -> Option<Value> {
    if depth == 0 {
        return None;
    }
    match value {
        Value::Object(map) => {
            if let Some(found) = map.get(key) {
                if !found.is_null() {
                    return Some(found.clone());
                }
            }
            for nested in map.values() {
                if let Some(found) = find_flag(nested, key, depth - 1) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => {
            for nested in items.iter().take(8) {
                if let Some(found) = find_flag(nested, key, depth - 1) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

/// Load all unrotated live logs (legacy `live.jsonl` plus `sessions/active/*.jsonl`)
/// as parsed records. Missing files yield an empty ledger.
///
/// Unreadable lines are reported in [`Ledger::malformed`], not returned as an
/// error: see [`parse_jsonl`] for why one torn record must not cost the whole
/// session.
pub fn read_live(db_path: &Path) -> std::io::Result<Ledger<Map<String, Value>>> {
    let mut combined = read_single_log_path(&live_log_path(db_path))?;
    let active = active_dir(db_path);
    if let Ok(pinned) = devmap_extract::safe_fs::PinnedDir::open(&active, false) {
        let mut files: Vec<(bool, String)> = Vec::new();
        if let Ok(entries) = std::fs::read_dir(pinned.path()) {
            for entry in entries.take(MAX_PRUNE_SCAN).flatten() {
                let name = entry.file_name();
                let Some(name_str) = name.to_str() else {
                    continue;
                };
                if !name_str.ends_with(".jsonl") || name_str.starts_with(CLAIM_PREFIX) {
                    continue;
                }
                let is_unattributed = name_str == UNATTRIBUTED_LOG_NAME;
                files.push((is_unattributed, name_str.to_string()));
            }
        }
        // Named session ledgers before `unattributed.jsonl`, deterministic by name,
        // then stably sorted by `ts_ms` so chronological order is preserved.
        files.sort();
        for (_, name) in files {
            let ledger = read_single_log_path(&active.join(&name))?;
            combined.records.extend(ledger.records);
            combined.malformed = combined.malformed.saturating_add(ledger.malformed);
        }
    }
    combined
        .records
        .sort_by_key(|row| row.get("ts_ms").and_then(Value::as_u64).unwrap_or(0));
    Ok(combined)
}

/// Load a specific session's active ledger. Missing file is an empty ledger.
pub fn read_active_ledger(
    db_path: &Path,
    session_id: &str,
) -> std::io::Result<Ledger<Map<String, Value>>> {
    let Some(id) = normalize_session_id(session_id) else {
        return Ok(Ledger::default());
    };
    read_single_log_path(&active_ledger_path(db_path, &id))
}

fn read_single_log_path(path: &Path) -> std::io::Result<Ledger<Map<String, Value>>> {
    use devmap_extract::safe_fs::{Access, Creation};
    let mut file = match SafeFile::open(path, Access::Read, Creation::Never) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Ledger::default()),
        Err(error) => return Err(error),
    };
    let text = file.read_text_prefix(MAX_SESSION_BYTES)?;
    Ok(parse_jsonl(&text))
}

/// Load a log in the session directory by file name (`live.jsonl`, or a
/// rotated `<stamp>.jsonl` a report has claimed). A missing file is empty.
pub fn read_log(db_path: &Path, file_name: &str) -> std::io::Result<Ledger<Map<String, Value>>> {
    if file_name == "live.jsonl" {
        return read_live(db_path);
    }
    read_single_log_path(&sessions_dir(db_path).join(file_name))
}

/// Read-only check for whether any live query log (legacy `live.jsonl` or any
/// active ledger under `sessions/active/`) is too full to be sure of taking the
/// next row.
///
/// The appender refuses a row that would carry a ledger past
/// [`MAX_SESSION_BYTES`] or the active directory past [`MAX_ACTIVE_DIR_BYTES`].
/// Opens through [`SafeFile`] / [`PinnedDir`] without creating directories or
/// files and without following symlinks. Missing, linked, or unreadable paths
/// return `None` so `status` and `doctor` never create files or fail on
/// telemetry state.
pub fn live_log_cap_warning(db_path: &Path) -> Option<String> {
    use devmap_extract::safe_fs::{Access, Creation, PinnedDir};
    let path = live_log_path(db_path);
    if let Ok(file) = SafeFile::open(&path, Access::Read, Creation::Never) {
        if let Ok(meta) = file.metadata() {
            let len = meta.len();
            if len.saturating_add(MAX_ROW_BYTES as u64 + 1) > MAX_SESSION_BYTES {
                return Some(format!(
                    "session query log {} is at {len} bytes, within one row of its \
                     {MAX_SESSION_BYTES}-byte cap, so new queries may go unrecorded; \
                     run `devmap session-report` to rotate it",
                    path.display()
                ));
            }
        }
    }
    let active = active_dir(db_path);
    let pinned = PinnedDir::open(&active, false).ok()?;
    let entries = std::fs::read_dir(pinned.path()).ok()?;
    let mut total_bytes = 0u64;
    for entry in entries.take(MAX_PRUNE_SCAN).flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if let Ok(file) = pinned.open_file(&name, Access::Read, Creation::Never) {
            if let Ok(meta) = file.metadata() {
                let len = meta.len();
                total_bytes = total_bytes.saturating_add(len);
                if name_str.ends_with(".jsonl")
                    && !name_str.starts_with(CLAIM_PREFIX)
                    && len.saturating_add(MAX_ROW_BYTES as u64 + 1) > MAX_SESSION_BYTES
                {
                    let ledger_path = active.join(name_str);
                    return Some(format!(
                        "session query log {} is at {len} bytes, within one row of its \
                         {MAX_SESSION_BYTES}-byte cap, so new queries may go unrecorded; \
                         run `devmap session-report` to rotate it",
                        ledger_path.display()
                    ));
                }
            }
        }
    }
    if total_bytes.saturating_add(MAX_ROW_BYTES as u64 + 1) > MAX_ACTIVE_DIR_BYTES {
        return Some(format!(
            "active session log directory {} is at {total_bytes} bytes, within one row of its \
             {MAX_ACTIVE_DIR_BYTES}-byte cap, so new queries may go unrecorded; \
             run `devmap session-report` to rotate active sessions",
            active.display()
        ));
    }
    None
}

fn claim_legacy_live(
    sessions: &devmap_extract::safe_fs::PinnedDir,
    dest_name: &str,
) -> std::io::Result<bool> {
    use devmap_extract::safe_fs::{through_a_racing_rename, Access, Creation};
    match through_a_racing_rename(|| {
        sessions.open_file(
            std::ffi::OsStr::new("live.jsonl"),
            Access::Read,
            Creation::Never,
        )
    }) {
        Ok(file) => file.require_owned()?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    }
    match through_a_racing_rename(|| {
        sessions.open_file(
            std::ffi::OsStr::new(dest_name),
            Access::Read,
            Creation::Never,
        )
    }) {
        Ok(file) => file.require_owned()?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    match sessions.rename_child(
        std::ffi::OsStr::new("live.jsonl"),
        std::ffi::OsStr::new(dest_name),
    ) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn claim_active_file(
    sessions: &devmap_extract::safe_fs::PinnedDir,
    active: &devmap_extract::safe_fs::PinnedDir,
    source_name: &str,
    dest_name: &str,
) -> std::io::Result<bool> {
    use devmap_extract::safe_fs::{through_a_racing_rename, Access, Creation};
    match through_a_racing_rename(|| {
        active.open_file(
            std::ffi::OsStr::new(source_name),
            Access::Read,
            Creation::Never,
        )
    }) {
        Ok(file) => file.require_owned()?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    }
    // Atomically claim inside `active/` first so at most one concurrent
    // `session-report` can win the file.
    let claim_name = format!("{CLAIM_PREFIX}{dest_name}");
    match active.rename_child(
        std::ffi::OsStr::new(source_name),
        std::ffi::OsStr::new(&claim_name),
    ) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    }
    // Move the claimed file up into `sessions/<dest_name>`. Both directories
    // are already pinned (verified non-symlink and owned).
    let claimed_path = active.path().join(&claim_name);
    let dest_path = sessions.path().join(dest_name);
    match std::fs::rename(&claimed_path, &dest_path) {
        Ok(()) => Ok(true),
        Err(error) => {
            let _ = active.rename_child(
                std::ffi::OsStr::new(&claim_name),
                std::ffi::OsStr::new(source_name),
            );
            Err(error)
        }
    }
}

/// Rotate the ending session's active ledger (or unowned ledgers when
/// `session_id` is `None`) into `sessions/<stamp>*.jsonl`.
///
/// - When `session_id` is `Some(id)`: rotates ONLY `sessions/active/<stem>.jsonl`
///   and any unrotated legacy `sessions/live.jsonl` (for first post-upgrade
///   migration). All other active sessions under `sessions/active/` are left
///   untouched.
/// - When `session_id` is `None`: rotates legacy `sessions/live.jsonl`,
///   `sessions/active/unattributed.jsonl`, and any `sessions/active/*.jsonl`
///   without a live active-session registration.
///
/// Returns the rotated file names inside `sessions/`.
pub fn rotate_session_ledgers(
    db_path: &Path,
    session_id: Option<&str>,
    stamp: &str,
) -> std::io::Result<Vec<String>> {
    use devmap_extract::safe_fs::PinnedDir;
    let sessions = match PinnedDir::open(&sessions_dir(db_path), false) {
        Ok(directory) => directory,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let active = match PinnedDir::open(&active_dir(db_path), false) {
        Ok(directory) => Some(directory),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let mut claimed: Vec<String> = Vec::new();
    let next_dest = |claimed_count: usize| {
        if claimed_count == 0 {
            format!("{stamp}.jsonl")
        } else {
            format!("{stamp}.{claimed_count}.jsonl")
        }
    };

    if let Some(id) = session_id.and_then(normalize_session_id) {
        if let Some(active_dir) = &active {
            let source = format!("{}.jsonl", session_file_stem(&id));
            let dest = next_dest(claimed.len());
            if claim_active_file(&sessions, active_dir, &source, &dest)? {
                claimed.push(dest);
            }
        }
        // Backward-compatible migration: claim any unrotated legacy `live.jsonl`.
        let legacy_dest = if claimed.is_empty() {
            format!("{stamp}.jsonl")
        } else {
            format!("{stamp}.legacy.jsonl")
        };
        if claim_legacy_live(&sessions, &legacy_dest)? {
            claimed.push(legacy_dest);
        }
        return Ok(claimed);
    }

    // `session_id` is None: drain legacy `live.jsonl`, `unattributed.jsonl`,
    // and any active ledgers that do not belong to a currently registered
    // active session.
    let dest = next_dest(claimed.len());
    if claim_legacy_live(&sessions, &dest)? {
        claimed.push(dest);
    }
    if let Some(active_dir) = &active {
        let mut registered_stems = std::collections::HashSet::new();
        let mut candidates: Vec<String> = Vec::new();
        if let Ok(entries) = std::fs::read_dir(active_dir.path()) {
            for entry in entries.take(MAX_PRUNE_SCAN).flatten() {
                let name = entry.file_name();
                let Some(name_str) = name.to_str() else {
                    continue;
                };
                if let Some(rest) = name_str
                    .strip_prefix(ACTIVE_REGISTRY_PREFIX)
                    .and_then(|s| s.strip_suffix(".json"))
                {
                    let stale = entry
                        .metadata()
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .is_some_and(|modified| is_stale(modified, STALE_SESSION_TTL));
                    if !stale {
                        registered_stems.insert(rest.to_string());
                    }
                } else if name_str.ends_with(".jsonl") && !name_str.starts_with(CLAIM_PREFIX) {
                    candidates.push(name_str.to_string());
                }
            }
        }
        candidates.sort();
        for source in candidates {
            let stem = source.strip_suffix(".jsonl").unwrap_or(&source);
            if source != UNATTRIBUTED_LOG_NAME && registered_stems.contains(stem) {
                continue;
            }
            let dest = next_dest(claimed.len());
            if claim_active_file(&sessions, active_dir, &source, &dest)? {
                claimed.push(dest);
            }
        }
    }
    Ok(claimed)
}

/// Rotate within the checked session directory. Only a missing log is a no-op.
pub fn rotate_live(db_path: &Path, stamp: &str) -> std::io::Result<bool> {
    Ok(!rotate_session_ledgers(db_path, None, stamp)?.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn classify_reads_nested_honesty_flags() {
        let value = json!({
            "definitions": [{"name": "foo"}],
            "callers": {"items": [], "truncated": true, "walk_incomplete": "depth cap"}
        });
        let honesty = classify(&value);
        assert!(honesty.truncated);
        assert_eq!(
            honesty.walk_incomplete,
            Some(Value::String("depth cap".into()))
        );
        assert!(!honesty.empty);
    }

    #[test]
    fn empty_is_top_level_only() {
        let populated = json!({"items": [{"a": 1}], "nested": {"items": []}});
        assert!(!classify(&populated).empty);
        let vacant = json!({"items": []});
        assert!(classify(&vacant).empty);
    }

    #[test]
    fn append_then_read_round_trips() {
        let dir = std::env::temp_dir().join(format!("devmap-session-log-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let db = dir.join("devmap.sqlite");
        fs::write(&db, b"store-present").unwrap();
        append_query(
            &db,
            None,
            "devmap_search",
            Some(&json!({"query": "Foo"})),
            Some(&json!({"items": [], "truncated": false})),
            None,
            4,
        );
        let ledger = read_live(&db).unwrap();
        let rows = &ledger.records;
        assert_eq!(rows.len(), 1);
        assert_eq!(ledger.malformed, 0);
        assert_eq!(rows[0]["tool"], "devmap_search");
        assert_eq!(rows[0]["empty"], true);
        assert_eq!(rows[0]["ok"], true);
        let _ = fs::remove_dir_all(&dir);
    }

    fn store_in(name: &str) -> (PathBuf, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("devmap-session-attr-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("devmap.sqlite");
        fs::write(&db, b"store-present").unwrap();
        (dir, db)
    }

    /// 73 of 75 recorded sessions carried `session_id: null`: nothing on the
    /// query path knew which host session asked. The row now says.
    #[test]
    fn a_query_row_carries_the_host_session_and_marks_it() {
        let (dir, db) = store_in("row");
        assert!(!attribution_seen(&db));
        append_query(&db, Some(" sess-1 "), "devmap_search", None, None, None, 1);
        append_query(&db, None, "devmap_search", None, None, None, 1);
        let rows = read_live(&db).unwrap().records;
        assert_eq!(rows[0]["session_id"], "sess-1");
        assert!(
            rows[1]["session_id"].is_null(),
            "an unidentified host stays unattributed, not guessed"
        );
        assert!(attribution_seen(&db));
        assert!(session_has_queried(&db, "sess-1"));
        assert!(!session_has_queried(&db, "sess-2"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// The live log is shared by every session in the repository and rotated
    /// when any of them ends. A session that queried before another one ended
    /// has still queried.
    #[test]
    fn the_queried_marker_outlives_log_rotation() {
        let (dir, db) = store_in("rotate");
        append_query(&db, Some("sess-1"), "devmap_search", None, None, None, 1);
        assert!(rotate_live(&db, "session-1").unwrap());
        assert!(read_live(&db).unwrap().records.is_empty());
        assert!(session_has_queried(&db, "sess-1"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hostile_session_ids_stay_inside_the_marker_directory() {
        let (dir, db) = store_in("hostile");
        for hostile in ["../../escape", "/etc/passwd", "a/b\\c", ".."] {
            append_query(&db, Some(hostile), "devmap_search", None, None, None, 1);
            assert!(session_has_queried(&db, hostile), "{hostile}");
        }
        for entry in fs::read_dir(queried_dir(&db)).unwrap().flatten() {
            let name = entry.file_name().into_string().unwrap();
            assert!(name.starts_with(QUERIED_PREFIX), "{name}");
            assert!(!name.contains('/') && !name.contains('\\'), "{name}");
        }
        assert!(!dir.parent().unwrap().join("escape").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pruning_keeps_the_newest_and_spares_foreign_files() {
        let (dir, _db) = store_in("prune");
        let target = dir.join("markers");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("foreign"), b"").unwrap();
        for i in 0..5 {
            fs::write(target.join(format!("q.{i}")), b"").unwrap();
        }
        prune_oldest(&target, "q.", 2);
        let left = fs::read_dir(&target).unwrap().count();
        assert_eq!(left, 3, "two markers and the foreign file");
        assert!(target.join("foreign").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preview_content_is_omitted() {
        let args = json!({"file": "a.rs", "content": "fn huge() {}"});
        let sanitized = sanitize_args(Some(&args));
        assert!(sanitized["content"]["_omitted"].as_bool().unwrap());
        assert!(sanitized.get("file").is_some());
    }

    #[test]
    fn append_does_not_create_a_log_when_the_store_file_is_absent() {
        let dir =
            std::env::temp_dir().join(format!("devmap-session-log-absent-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("codeintel").join("devmap.sqlite");
        append_query(&db, None, "devmap_status", None, None, Some("no store"), 1);
        assert!(
            !live_log_path(&db).exists(),
            "an unresolved slot must not create {} from a missing store",
            live_log_path(&db).display()
        );
        assert!(
            !sessions_dir(&db).exists(),
            "must not create the sessions directory for a store that was never opened"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_text_mode_records_null_honesty_while_mcp_keeps_booleans() {
        let (dir, db) = store_in("honesty-null");
        // Text-mode CLI (`origin: Some("cli")`, `structured: None`) writes null honesty.
        append_query_from(
            Some(ORIGIN_CLI),
            &db,
            Some("sess-cli"),
            "devmap_search",
            None,
            None,
            None,
            3,
        );
        // JSON-mode CLI (`origin: Some("cli")`, `structured: Some(...)`) writes classified booleans.
        append_query_from(
            Some(ORIGIN_CLI),
            &db,
            Some("sess-cli"),
            "devmap_search",
            None,
            Some(&json!({"items": [], "truncated": true})),
            None,
            4,
        );
        // MCP (`origin: None`, `structured: None`) keeps boolean false unchanged.
        append_query(&db, Some("sess-mcp"), "devmap_search", None, None, None, 5);

        let rows = read_live(&db).unwrap().records;
        assert_eq!(rows.len(), 3, "{rows:?}");

        assert_eq!(rows[0]["origin"], "cli");
        assert!(rows[0]["truncated"].is_null(), "{:?}", rows[0]);
        assert!(rows[0]["walk_incomplete"].is_null(), "{:?}", rows[0]);
        assert!(rows[0]["empty"].is_null(), "{:?}", rows[0]);

        assert_eq!(rows[1]["origin"], "cli");
        assert_eq!(rows[1]["truncated"], json!(true));
        assert!(rows[1]["walk_incomplete"].is_null(), "{:?}", rows[1]);
        assert_eq!(rows[1]["empty"], json!(true));

        assert!(rows[2].get("origin").is_none(), "{:?}", rows[2]);
        assert_eq!(rows[2]["truncated"], json!(false));
        assert!(rows[2]["walk_incomplete"].is_null(), "{:?}", rows[2]);
        assert_eq!(rows[2]["empty"], json!(false));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_log_cap_warning_reports_at_cap_and_handles_missing_below_cap_and_symlinks() {
        let (dir, db) = store_in("cap-warning");
        assert!(live_log_cap_warning(&db).is_none());
        assert!(
            !sessions_dir(&db).exists(),
            "cap warning probe must not create sessions/"
        );

        let log = live_log_path(&db);
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        // Room left for the longest row: no warning.
        let roomy = MAX_SESSION_BYTES - MAX_ROW_BYTES as u64 - 1;
        fs::write(&log, vec![b' '; roomy as usize]).unwrap();
        assert!(live_log_cap_warning(&db).is_none());

        // One byte short of the cap: the appender refuses every row, so this is
        // the state the warning exists for, though the cap is never reached.
        fs::write(&log, vec![b' '; (MAX_SESSION_BYTES - 1) as usize]).unwrap();
        append_query(&db, Some("sess-full"), "devmap_search", None, None, None, 1);
        assert_eq!(
            fs::metadata(&log).unwrap().len(),
            MAX_SESSION_BYTES - 1,
            "a row was taken by a log one byte short of its cap"
        );
        let warning = live_log_cap_warning(&db).expect("a log that refuses rows must warn");
        assert!(warning.contains("may go unrecorded"), "{warning}");

        // At cap: warning names path, bytes, cap, and `devmap session-report`.
        fs::write(&log, vec![b' '; MAX_SESSION_BYTES as usize]).unwrap();
        let warning = live_log_cap_warning(&db).expect("expected warning at cap");
        assert!(warning.contains(&log.display().to_string()), "{warning}");
        assert!(
            warning.contains(&MAX_SESSION_BYTES.to_string()),
            "{warning}"
        );
        assert!(warning.contains("devmap session-report"), "{warning}");

        // Symlinked live.jsonl is handled cleanly without crashing or following links.
        #[cfg(unix)]
        {
            let outside = dir.join("outside.jsonl");
            fs::write(&outside, vec![b' '; MAX_SESSION_BYTES as usize]).unwrap();
            fs::remove_file(&log).unwrap();
            std::os::unix::fs::symlink(&outside, &log).unwrap();
            assert!(live_log_cap_warning(&db).is_none());
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_query_from_stays_bounded_and_never_panics_when_capped_or_symlinked() {
        let (dir, db) = store_in("bounded-fail");
        let log = live_log_path(&db);
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(&log, vec![b' '; MAX_SESSION_BYTES as usize]).unwrap();

        let started = std::time::Instant::now();
        append_query_from(
            Some(ORIGIN_CLI),
            &db,
            Some("sess-cap"),
            "devmap_search",
            None,
            None,
            None,
            1,
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(fs::metadata(&log).unwrap().len(), MAX_SESSION_BYTES);

        #[cfg(unix)]
        {
            let outside = dir.join("outside.jsonl");
            fs::write(&outside, b"").unwrap();
            fs::remove_file(&log).unwrap();
            std::os::unix::fs::symlink(&outside, &log).unwrap();
            let started = std::time::Instant::now();
            append_query_from(
                Some(ORIGIN_CLI),
                &db,
                Some("sess-sym"),
                "devmap_search",
                None,
                None,
                None,
                1,
            );
            assert!(started.elapsed() < std::time::Duration::from_secs(2));
            assert_eq!(fs::metadata(&outside).unwrap().len(), 0);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_sessions_write_separate_ledgers_and_rotate_independently() {
        let (dir, db) = store_in("per-session");
        append_query(&db, Some("sess-a"), "devmap_search", None, None, None, 1);
        append_query(&db, Some("sess-b"), "devmap_impact", None, None, None, 2);
        append_query(&db, Some("sess-b"), "devmap_explore", None, None, None, 3);

        assert!(active_ledger_path(&db, "sess-a").is_file());
        assert!(active_ledger_path(&db, "sess-b").is_file());
        assert!(!live_log_path(&db).exists());

        let claimed_a = rotate_session_ledgers(&db, Some("sess-a"), "stamp-a").unwrap();
        assert_eq!(claimed_a, vec!["stamp-a.jsonl"]);
        assert!(!active_ledger_path(&db, "sess-a").exists());
        assert!(
            active_ledger_path(&db, "sess-b").is_file(),
            "ending sess-a must leave sess-b's active ledger untouched"
        );
        assert_eq!(read_log(&db, "stamp-a.jsonl").unwrap().records.len(), 1);
        assert_eq!(read_active_ledger(&db, "sess-b").unwrap().records.len(), 2);

        let claimed_b = rotate_session_ledgers(&db, Some("sess-b"), "stamp-b").unwrap();
        assert_eq!(claimed_b, vec!["stamp-b.jsonl"]);
        assert_eq!(read_log(&db, "stamp-b.jsonl").unwrap().records.len(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn active_session_registry_binds_single_session_and_falls_back_on_overlap() {
        let (dir, db) = store_in("registry");
        register_active_session(&db, "cursor-tok-1", "cursor").unwrap();
        assert_eq!(active_session_count(&db), 1);
        assert_eq!(resolve_active_session(&db).as_deref(), Some("cursor-tok-1"));

        // Query without explicit session_id binds to the single active session.
        append_query_from(
            Some(ORIGIN_CLI),
            &db,
            None,
            "devmap_search",
            None,
            None,
            None,
            1,
        );
        let rows = read_active_ledger(&db, "cursor-tok-1").unwrap().records;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["session_id"], "cursor-tok-1");
        assert!(session_has_queried(&db, "cursor-tok-1"));

        // Register a second overlapping session -> unattributed fallback.
        register_active_session(&db, "codex-tok-2", "codex").unwrap();
        assert_eq!(active_session_count(&db), 2);
        assert_eq!(resolve_active_session(&db), None);

        append_query(&db, None, "devmap_explore", None, None, None, 2);
        assert!(unattributed_log_path(&db).is_file());
        let unattr = read_single_log_path(&unattributed_log_path(&db))
            .unwrap()
            .records;
        assert_eq!(unattr.len(), 1);
        assert!(unattr[0]["session_id"].is_null());

        // Unregistering the first session restores single-session binding to the second.
        assert!(unregister_active_session(&db, "cursor-tok-1").unwrap());
        assert_eq!(active_session_count(&db), 1);
        assert_eq!(resolve_active_session(&db).as_deref(), Some("codex-tok-2"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stacked_worktree_with_stack_lease_logs_and_rotates_normally() {
        let dir =
            std::env::temp_dir().join(format!("devmap-session-stacked-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("devmap.sqlite");
        fs::write(dir.join("stack_lease.json"), br#"{"base":"../main"}"#).unwrap();
        assert!(!db.exists());
        assert!(store_anchor_path(&db).is_some());

        register_active_session(&db, "stacked-sess", "claude").unwrap();
        append_query(&db, None, "devmap_impact", None, None, None, 5);
        assert!(active_ledger_path(&db, "stacked-sess").is_file());
        assert!(session_has_queried(&db, "stacked-sess"));

        let claimed = rotate_session_ledgers(&db, Some("stacked-sess"), "stacked-stamp").unwrap();
        assert_eq!(claimed, vec!["stacked-stamp.jsonl"]);
        assert_eq!(
            read_log(&db, "stacked-stamp.jsonl").unwrap().records.len(),
            1
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_active_sessions_are_pruned_and_ignored() {
        let (dir, db) = store_in("stale");
        register_active_session(&db, "crashed-sess", "codex").unwrap();
        append_query(
            &db,
            Some("crashed-sess"),
            "devmap_search",
            None,
            None,
            None,
            1,
        );
        // Zero TTL treats existing files as stale immediately.
        prune_stale_active(&db, Duration::ZERO);
        assert!(!active_registry_path(&db, "crashed-sess").exists());
        assert!(!active_ledger_path(&db, "crashed-sess").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_has_queried_checks_active_ledger_without_marker() {
        let (dir, db) = store_in("ledger-stat");
        append_query(&db, Some("stat-sess"), "devmap_search", None, None, None, 1);
        // Remove the queried/ marker: the non-empty active ledger alone proves
        // the session queried via O(1) stat.
        fs::remove_dir_all(queried_dir(&db)).unwrap();
        assert!(session_has_queried(&db, "stat-sess"));
        assert!(!session_has_queried(&db, "other-sess"));
        let _ = fs::remove_dir_all(&dir);
    }
}
