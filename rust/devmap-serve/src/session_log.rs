//! Best-effort MCP query log for session-end insights.
//!
//! A code index that does not record what it withheld cannot tell its author
//! where to improve it. Every `tools/call` appends one JSON line next to the
//! store; a failure to log never fails the call, because an agent's answer
//! matters more than our telemetry.
//!
//! Path: `<store-dir>/sessions/live.jsonl`.

#[cfg(test)]
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_extract::safe_fs::SafeFile;
use serde::de::DeserializeOwned;
use serde_json::{json, Map, Value};

/// Directory that holds the live log and the rotated session reports.
pub fn sessions_dir(db_path: &Path) -> PathBuf {
    db_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("sessions")
}

pub fn live_log_path(db_path: &Path) -> PathBuf {
    sessions_dir(db_path).join("live.jsonl")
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

/// Ordered list of runtime-verified host session environment variables.
///
/// Only variables verified against a live host belong here so DevMap never
/// guesses at an unverified name. Claude Code exports `CLAUDE_CODE_SESSION_ID`;
/// Codex is omitted until it exposes a verified host session variable.
pub const HOST_SESSION_ENVS: &[&str] = &[HOST_SESSION_ENV];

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

/// Resolve the first non-empty host session identifier from [`HOST_SESSION_ENVS`]
/// using `lookup`.
pub fn resolve_host_session_id<F>(mut lookup: F) -> Option<String>
where
    F: FnMut(&str) -> Option<String>,
{
    HOST_SESSION_ENVS
        .iter()
        .find_map(|var| lookup(var).and_then(|raw| normalize_session_id(&raw)))
}

/// Read the host session identifier directly from the current process
/// environment without caching.
pub fn host_session_id_from_env() -> Option<String> {
    resolve_host_session_id(|var| std::env::var(var).ok())
}

/// The host session this server process serves, read once.
///
/// A stdio MCP server is spawned per host session, so the environment it was
/// started with names that session for the life of the process.
pub fn host_session_id() -> Option<&'static str> {
    static ID: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    ID.get_or_init(host_session_id_from_env).as_deref()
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

/// Marker updated whenever an unattributed query (`session_id: None`) is
/// recorded beside this store.
///
/// Kept directly under `sessions/` rather than `sessions/queried/` so
/// [`attribution_seen`] remains a single directory check on `queried/` and
/// per-session markers stay isolated from unattributed CLI/MCP activity.
pub fn unattributed_marker_path(db_path: &Path) -> PathBuf {
    sessions_dir(db_path).join("unattributed.last")
}

/// Last modification time of the unattributed query marker, if present and
/// safely readable (non-symlinked). Never creates directories or files.
pub fn unattributed_last_modified(db_path: &Path) -> Option<SystemTime> {
    use devmap_extract::safe_fs::{Access, Creation};
    let file = SafeFile::open(
        &unattributed_marker_path(db_path),
        Access::Read,
        Creation::Never,
    )
    .ok()?;
    file.metadata().ok()?.modified().ok()
}

/// Touch the unattributed query marker through `SafeFile` so its mtime
/// reflects the latest unattributed query.
fn touch_unattributed(db_path: &Path) -> std::io::Result<()> {
    use devmap_extract::safe_fs::{Access, Creation};
    let marker = unattributed_marker_path(db_path);
    let file = SafeFile::open(&marker, Access::ReadWrite, Creation::IfMissing)?;
    file.set_modified(SystemTime::now())
}

/// The existing anchor file beside which query telemetry may be recorded:
/// `devmap.sqlite`, a stacked worktree's `stack_lease.json`, or a store-free
/// polyrepo's `.devmap/workspace.json` (whose parent is `<root>/.devmap`,
/// writing telemetry to `<root>/.devmap/sessions/live.jsonl`).
fn store_anchor_path(db_path: &Path) -> Option<PathBuf> {
    if db_path.is_file() {
        return Some(db_path.to_path_buf());
    }
    let lease = db_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("stack_lease.json");
    lease.is_file().then_some(lease)
}

/// Marker recording that a host capable of session attribution has connected
/// beside this store (via MCP `initialize` or `SessionStart`), without
/// recording a fake query.
///
/// Kept directly under `sessions/` rather than `sessions/queried/` so
/// [`session_has_queried`] and `queried/` pruning remain strictly about actual
/// queries.
pub fn attribution_capable_path(db_path: &Path) -> PathBuf {
    sessions_dir(db_path).join("attribution.capable")
}

/// Whether a store anchor (`devmap.sqlite` or `stack_lease.json`) exists at
/// `db_path`. Read-only; never creates directories or files.
pub fn has_store_anchor(db_path: &Path) -> bool {
    store_anchor_path(db_path).is_some()
}

/// Record that a host capable of session attribution has connected beside this
/// store, without recording a fake query.
///
/// Returns `Ok(true)` when the capability marker is present or was created,
/// and `Ok(false)` when no store anchor exists at `db_path` so unresolved
/// workspaces never create stray state directories.
pub fn record_attribution_capability(db_path: &Path) -> std::io::Result<bool> {
    use devmap_extract::safe_fs::{Access, Creation};
    let Some(anchor) = store_anchor_path(db_path) else {
        return Ok(false);
    };
    devmap_extract::safe_fs::inspect_regular(&anchor)?;
    let marker = attribution_capable_path(db_path);
    if marker.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
        return Ok(true);
    }
    match SafeFile::open(&marker, Access::Append, Creation::New) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(true),
        Err(error) => Err(error),
    }
}

/// Whether session attribution has been observed beside this store — either
/// because a host capable of attribution recorded [`attribution_capable_path`]
/// at startup or because a prior attributed query created `sessions/queried/`.
///
/// The precondition for asking [`session_has_queried`] at all: where no
/// attribution-capable host or server has ever been seen beside this store — a
/// host that does not identify its sessions, or a server older than
/// attribution — "no marker" means "cannot tell", not "has not queried".
pub fn attribution_seen(db_path: &Path) -> bool {
    queried_dir(db_path).is_dir()
        || attribution_capable_path(db_path)
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_file())
}

/// Whether this session has made at least one DevMap query against the store.
pub fn session_has_queried(db_path: &Path, session_id: &str) -> bool {
    normalize_session_id(session_id).is_some_and(|id| queried_marker(db_path, &id).is_file())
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
    let session_id = session_id.and_then(normalize_session_id);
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
    // Only log beside a store that actually exists (standalone SQLite store or
    // stacked worktree lease). An unresolved slot's preview path was
    // `store_path(cwd)`, which under a host launched from `$HOME` created
    // `~/.devmap/.../sessions/live.jsonl`.
    let Some(anchor) = store_anchor_path(db_path) else {
        return;
    };
    let result = (|| -> std::io::Result<()> {
        use devmap_extract::safe_fs::{Access, Creation, SafeFile};
        // Inspect the raw store ancestry too: a linked state directory must
        // not become permission to create telemetry in its target. Inspected,
        // not opened: this runs after every query against a store this process
        // holds open, and closing a handle on it releases the connection's
        // SQLite locks — see `safe_fs::inspect_regular`.
        devmap_extract::safe_fs::inspect_regular(&anchor)?;
        let mut file =
            SafeFile::open(&live_log_path(db_path), Access::Append, Creation::IfMissing)?;
        if line.len() > MAX_ROW_BYTES
            || file.metadata()?.len().saturating_add(line.len() as u64 + 1) > MAX_SESSION_BYTES
        {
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
    } else if let Err(error) = touch_unattributed(db_path) {
        if origin.is_some() {
            tracing::debug!("unattributed-query marker skipped: {error}");
        } else {
            tracing::warn!("unattributed-query marker skipped: {error}");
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

/// Load the live log as parsed records. Missing file is an empty session.
///
/// Unreadable lines are reported in [`Ledger::malformed`], not returned as an
/// error: see [`parse_jsonl`] for why one torn record must not cost the whole
/// session.
pub fn read_live(db_path: &Path) -> std::io::Result<Ledger<Map<String, Value>>> {
    read_log(db_path, "live.jsonl")
}

/// Load a log in the session directory by file name (`live.jsonl`, or a
/// rotated `<stamp>.jsonl` a report has claimed). A missing file is empty.
pub fn read_log(db_path: &Path, file_name: &str) -> std::io::Result<Ledger<Map<String, Value>>> {
    use devmap_extract::safe_fs::{through_a_racing_rename, Access, Creation};
    let path = sessions_dir(db_path).join(file_name);
    // A report reads the log it has just claimed. On Windows a racer whose own
    // rename of that file is still being refused holds it for an instant, under
    // whatever name it now has, and the open is refused (os error 32). The log
    // is already rotated by then, so failing here loses its report for good.
    let mut file = match through_a_racing_rename(|| {
        SafeFile::open(&path, Access::Read, Creation::Never)
    }) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Ledger::default()),
        Err(error) => return Err(error),
    };
    let text = file.read_text_prefix(MAX_SESSION_BYTES)?;
    Ok(parse_jsonl(&text))
}

/// Read-only check for whether the live query log is too full to be sure of
/// taking the next row.
///
/// The appender refuses a row that would carry the log past
/// [`MAX_SESSION_BYTES`], so the log stops short of the cap and never reaches
/// it: the warning fires once there is no longer room for a row of
/// [`MAX_ROW_BYTES`], which is when queries can start going unrecorded.
///
/// Opens through [`SafeFile`] without creating directories or files and without
/// following symlinks. Missing, linked, or unreadable paths return `None` so
/// `status` and `doctor` never create files or fail on telemetry state.
pub fn live_log_cap_warning(db_path: &Path) -> Option<String> {
    use devmap_extract::safe_fs::{Access, Creation};
    let path = live_log_path(db_path);
    let file = SafeFile::open(&path, Access::Read, Creation::Never).ok()?;
    let len = file.metadata().ok()?.len();
    (len.saturating_add(MAX_ROW_BYTES as u64 + 1) > MAX_SESSION_BYTES).then(|| {
        format!(
            "session query log {} is at {len} bytes, within one row of its \
             {MAX_SESSION_BYTES}-byte cap, so new queries may go unrecorded; \
             run `devmap session-report` to rotate it",
            path.display()
        )
    })
}

/// Rotate within the checked session directory. Only a missing log is a no-op.
pub fn rotate_live(db_path: &Path, stamp: &str) -> std::io::Result<bool> {
    use devmap_extract::safe_fs::{through_a_racing_rename, Access, Creation, PinnedDir};
    let directory = match PinnedDir::open(&sessions_dir(db_path), false) {
        Ok(directory) => directory,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    // Both checks open a name a concurrent report may be renaming this
    // instant. On Windows an open that meets a rename in flight is refused
    // (os error 32), which overlapping SessionEnd reports turned into a failed
    // report; it is waited out, and a log a racer claimed reads as NotFound.
    match through_a_racing_rename(|| {
        directory.open_file(
            std::ffi::OsStr::new("live.jsonl"),
            Access::Read,
            Creation::Never,
        )
    }) {
        Ok(file) => file.require_owned()?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    }
    let name = format!("{stamp}.jsonl");
    match through_a_racing_rename(|| {
        directory.open_file(std::ffi::OsStr::new(&name), Access::Read, Creation::Never)
    }) {
        Ok(file) => file.require_owned()?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    // rename_child validates both names as single path components.
    // The log can be claimed by a concurrent report between the check above
    // and this rename; losing that race is "nothing left to rotate".
    match directory.rename_child(
        std::ffi::OsStr::new("live.jsonl"),
        std::ffi::OsStr::new(&name),
    ) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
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
    fn append_query_logs_under_devmap_sessions_for_store_free_workspace_registry() {
        let root =
            std::env::temp_dir().join(format!("devmap-session-ws-anchor-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let registry = root.join(".devmap").join("workspace.json");
        fs::create_dir_all(registry.parent().unwrap()).unwrap();
        fs::write(&registry, b"{}").unwrap();

        append_query(
            &registry,
            Some("ws-sess-1"),
            "devmap_workspace_search",
            Some(&json!({"query": "shared_helper"})),
            Some(&json!({"items": [{"repo": "lib"}], "truncated": false})),
            None,
            7,
        );

        let expected_log = root.join(".devmap").join("sessions").join("live.jsonl");
        assert!(
            expected_log.is_file(),
            "expected workspace telemetry at {}",
            expected_log.display()
        );
        let ledger = read_live(&registry).unwrap();
        assert_eq!(ledger.records.len(), 1);
        assert_eq!(ledger.records[0]["tool"], "devmap_workspace_search");
        assert_eq!(ledger.records[0]["session_id"], "ws-sess-1");
        assert!(session_has_queried(&registry, "ws-sess-1"));
        let _ = fs::remove_dir_all(&root);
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
    fn append_logs_and_marks_in_stacked_worktree_with_stack_lease() {
        let dir =
            std::env::temp_dir().join(format!("devmap-session-log-lease-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("devmap.sqlite");
        fs::write(dir.join("stack_lease.json"), br#"{"base":"../base"}"#).unwrap();
        assert!(!db.exists());

        append_query(&db, Some("wt-sess"), "devmap_search", None, None, None, 2);
        append_query_from(
            Some(ORIGIN_CLI),
            &db,
            None,
            "devmap_explore",
            None,
            None,
            None,
            3,
        );

        let rows = read_live(&db).unwrap().records;
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(session_has_queried(&db, "wt-sess"));
        assert!(unattributed_last_modified(&db).is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unattributed_query_touches_marker_without_setting_attribution_seen() {
        let (dir, db) = store_in("unattr-marker");
        assert!(unattributed_last_modified(&db).is_none());
        assert!(!attribution_seen(&db));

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
        let first = unattributed_last_modified(&db).expect("unattributed marker should exist");
        assert!(!attribution_seen(&db));

        // Backdate the marker and confirm a subsequent unattributed query updates its mtime.
        let earlier = first - std::time::Duration::from_secs(60);
        fs::OpenOptions::new()
            .write(true)
            .open(unattributed_marker_path(&db))
            .unwrap()
            .set_modified(earlier)
            .unwrap();
        assert_eq!(unattributed_last_modified(&db).unwrap(), earlier);

        append_query_from(
            Some(ORIGIN_CLI),
            &db,
            None,
            "devmap_explore",
            None,
            None,
            None,
            1,
        );
        let updated = unattributed_last_modified(&db).unwrap();
        assert!(updated > earlier, "expected {updated:?} > {earlier:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn record_attribution_capability_enables_attribution_without_fake_query() {
        let (dir, db) = store_in("attr-capable");
        assert!(!attribution_seen(&db));
        assert!(!session_has_queried(&db, "s-1"));

        assert!(record_attribution_capability(&db).unwrap());
        assert!(attribution_seen(&db));
        assert!(attribution_capable_path(&db).is_file());
        assert!(
            !session_has_queried(&db, "s-1"),
            "capability marker must never count as an actual query"
        );
        assert!(
            !queried_dir(&db).exists(),
            "capability marker must not create sessions/queried/"
        );
        assert!(
            !live_log_path(&db).exists(),
            "capability marker must not create live.jsonl"
        );
        // Idempotent on repeat startup.
        assert!(record_attribution_capability(&db).unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn record_attribution_capability_skips_missing_store_and_refuses_symlinks() {
        let dir = std::env::temp_dir().join(format!(
            "devmap-session-log-cap-guard-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let missing_db = dir.join("codeintel").join("devmap.sqlite");
        assert!(!has_store_anchor(&missing_db));
        assert!(!record_attribution_capability(&missing_db).unwrap());
        assert!(!sessions_dir(&missing_db).exists());
        assert!(!attribution_seen(&missing_db));

        // Works beside a stacked worktree's stack_lease.json.
        let wt_dir = dir.join("worktree");
        fs::create_dir_all(&wt_dir).unwrap();
        let wt_db = wt_dir.join("devmap.sqlite");
        fs::write(wt_dir.join("stack_lease.json"), br#"{"base":"../base"}"#).unwrap();
        assert!(has_store_anchor(&wt_db));
        assert!(record_attribution_capability(&wt_db).unwrap());
        assert!(attribution_seen(&wt_db));

        #[cfg(unix)]
        {
            let linked_root = dir.join("linked");
            let outside = dir.join("outside");
            fs::create_dir_all(&linked_root).unwrap();
            fs::create_dir_all(&outside).unwrap();
            let linked_db = linked_root.join("devmap.sqlite");
            fs::write(&linked_db, b"").unwrap();
            std::os::unix::fs::symlink(&outside, sessions_dir(&linked_db)).unwrap();
            assert!(record_attribution_capability(&linked_db).is_err());
            assert!(!outside.join("attribution.capable").exists());
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_host_session_id_normalizes_ordered_env_vars() {
        assert_eq!(
            resolve_host_session_id(|var| {
                (var == HOST_SESSION_ENV).then(|| "  claude-sess-1  ".to_string())
            })
            .as_deref(),
            Some("claude-sess-1")
        );
        assert_eq!(
            resolve_host_session_id(|var| { (var == HOST_SESSION_ENV).then(|| "   ".to_string()) }),
            None
        );
        assert_eq!(resolve_host_session_id(|_| None), None);
    }
}
