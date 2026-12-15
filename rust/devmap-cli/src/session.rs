//! Session-end insights: what DevMap was asked, what it withheld, what to build next.
//!
//! SessionEnd hooks share a short budget, so this command only reads the live
//! query log and a status snapshot. It never builds an index.

use anyhow::Context;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use devmap_serve::session_log;

/// Known questions an agent asks that the DevMap MCP server does not answer as
/// a tool: `(capability, the tool it would be, note)`.
///
/// Each entry names the tool so the list can be checked against the registry
/// the server publishes — `tests::no_missing_capability_is_a_served_tool`. The
/// list said `detect_changes`, `cypher` and `route_map` were missing while
/// `devmap_blast` already answered the first, and it cited a retired Python
/// `dev map --pdg` as the PDG's home for weeks after `devmap pdg` landed; a
/// list nothing checks drifts in exactly that direction.
///
/// What is still CLI-only, and why it stays so (decided 2026-10-06 with
/// `GAP-P7-DEVMAP-MCP-CLI`): `pdg` reads one Python file from disk rather than
/// the index and its sinks are a heuristic list — a security review's
/// question, not graph navigation; `shape-check` sweeps every route, which is
/// an audit pass, while the per-route answer an agent changing a route needs
/// is already in `devmap_api_impact`.
const MISSING_CAPABILITIES: &[(&str, &str, &str)] = &[
    (
        "rename",
        "devmap_rename",
        "graph-backed coordinated rename; workaround: `devmap_search` + `devmap_preview`",
    ),
    (
        "pdg_query",
        "devmap_pdg",
        "per-function control/data dependence graphs; CLI-only: `devmap pdg FILE` (Python files)",
    ),
    (
        "taint_explain",
        "devmap_pdg",
        "statements reaching a known sink; CLI-only: `devmap pdg FILE --taint` (Python, heuristic sinks)",
    ),
    (
        "shape_check",
        "devmap_shape_check",
        "repo-wide handler-vs-consumer key comparison; CLI-only: `devmap shape-check`; per route, \
         `devmap_api_impact` carries the mismatches",
    ),
    (
        "clusters_processes",
        "devmap_clusters",
        "precomputed execution-flow resources; workaround: subsystems in repo_map.json + `devmap_explore`",
    ),
];

pub fn gaps_path(db: &Path) -> PathBuf {
    session_log::sessions_dir(db).join("gaps.jsonl")
}

/// Most bytes one gap entry may occupy.
///
/// A gap's `reason` is prose an agent writes, so it is the field with no
/// natural bound. Capped here rather than at the caller because this is the
/// only writer, and a ledger one entry can fill is a ledger the next agent
/// cannot append to.
const MAX_GAP_BYTES: usize = 8 * 1024;

/// Append one gap to the ledger the agent guide tells every agent to keep.
///
/// **The instruction had no writer behind it.** `CLAUDE.md` has said "record a
/// gap in `.devcouncil/codeintel/sessions/gaps.jsonl`" for as long as it has
/// existed; [`gaps_path`] names the file and `read_gaps` reads it, and nothing
/// in the kernel, the CLI or the MCP surface ever appended to it. An agent
/// following the guide reached for a shell redirect, and the harness refuses
/// `.devcouncil/` as a protected path — correctly, because the store beside it
/// is what every later answer is read from. So the documented process could not
/// be carried out at all: the gaps it asks for went into session scratch files
/// that nothing reads, and `session-report` kept reporting a ledger that only
/// ever grew by hand.
///
/// Written through the owner instead. The kernel already owns this directory,
/// and a tool writing its own state is the arrangement that protection exists
/// to preserve rather than the one it exists to stop.
///
/// Appends rather than rewrites, so two agents recording at once interleave
/// whole lines instead of truncating each other — the same reason the query log
/// is opened [`Access::Append`](devmap_extract::safe_fs::Access::Append).
pub fn record_gap(
    db: &Path,
    tool: &str,
    gap_id: &str,
    reason: &str,
    repo_path: Option<&str>,
    resolved: bool,
) -> anyhow::Result<Value> {
    use devmap_extract::safe_fs::{Access, Creation, SafeFile};

    // Each field is what a reader keys on, so an empty one is a row that names
    // nothing. Refused rather than written, because a ledger of blanks reads
    // exactly like a ledger nobody kept.
    for (label, value) in [("--tool", tool), ("--gap-id", gap_id), ("--reason", reason)] {
        if value.trim().is_empty() {
            anyhow::bail!("{label} must not be empty: a gap that names nothing records nothing");
        }
    }

    let mut entry = Map::new();
    entry.insert(
        "ts_ms".into(),
        json!(SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)),
    );
    entry.insert("tool".into(), json!(tool.trim()));
    entry.insert("gap_id".into(), json!(gap_id.trim()));
    entry.insert("reason".into(), json!(reason.trim()));
    if let Some(repo_path) = repo_path.filter(|path| !path.trim().is_empty()) {
        entry.insert("repo_path".into(), json!(repo_path.trim()));
    }
    if resolved {
        entry.insert("resolved".into(), json!(true));
    }
    let value = Value::Object(entry);

    let line = serde_json::to_string(&value)?;
    if line.len() > MAX_GAP_BYTES {
        anyhow::bail!(
            "gap entry is {} bytes, over the {MAX_GAP_BYTES}-byte limit; \
             shorten --reason or link the detail from it",
            line.len()
        );
    }

    let path = gaps_path(db);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = SafeFile::open(&path, Access::Append, Creation::IfMissing)?;
    if file.metadata()?.len().saturating_add(line.len() as u64 + 1) > session_log::MAX_SESSION_BYTES
    {
        anyhow::bail!(
            "gap ledger is at its {} byte limit; rotate {} before recording more",
            session_log::MAX_SESSION_BYTES,
            path.display()
        );
    }
    session_log::append_line(&mut file, &line)?;
    Ok(json!({ "recorded": value, "path": path.display().to_string() }))
}

/// Write a report from the live log (or print the previous one).
pub fn run(
    db: &Path,
    last: bool,
    session_id: Option<&str>,
    json_out: bool,
) -> anyhow::Result<Value> {
    if last {
        return print_last(db, json_out);
    }
    // The report claims the live log before it reads it: rotation is an atomic
    // rename, so of several overlapping reports exactly one owns each row.
    // Reading first and rotating after let two reports count the same rows,
    // and dropped any row appended between the read and the rename. Claiming
    // first also retires a log that cannot be summarised (over the read limit,
    // not UTF-8), which would otherwise stay live forever: the appender refuses
    // to add to it past the cap and the reader refuses to read it. The rows
    // keep their own file either way.
    let stamp = stamp_now();
    session_log::rotate_live(db, &stamp)
        .with_context(|| format!("claim the live log as {stamp}.jsonl"))?;
    let report =
        build_report(db, &format!("{stamp}.jsonl"), &stamp, session_id).map_err(|error| {
            error.context(format!(
            "the live log was rotated to {stamp}.jsonl but could not be summarised, so the next \
             session starts clean"
        ))
        })?;
    let dir = session_log::sessions_dir(db);
    let json_path = dir.join(format!("{stamp}.json"));
    let md_path = dir.join(format!("{stamp}.md"));
    let rendered = serde_json::to_vec_pretty(&report)?;
    devmap_extract::safe_fs::preflight_write(&json_path)?;
    devmap_extract::safe_fs::preflight_write(&md_path)?;
    // Stamps are unique, so an existing record is never ours to replace: an
    // empty report over a full one is the loss this guards against.
    anyhow::ensure!(
        !json_path.exists() && !md_path.exists(),
        "refusing to replace the existing session record {}",
        json_path.display()
    );
    devmap_query::write_atomic(&json_path, &rendered)?;
    devmap_query::write_atomic(&md_path, render_markdown(&report).as_bytes())?;
    if json_out {
        return Ok(report);
    }
    // SessionStart/SessionEnd stdout is the only channel the host keeps.
    // Keep it short: the files hold the rest.
    outln!("{}", brief(&report));
    let _ = writeln!(
        std::io::stderr(),
        "wrote {} and {}",
        json_path.display(),
        md_path.display()
    );
    Ok(report)
}

fn print_last(db: &Path, json_out: bool) -> anyhow::Result<Value> {
    let Some(report) = newest_report(db)? else {
        if json_out {
            return Ok(json!({"found": false}));
        }
        return Ok(json!({"found": false}));
    };
    if json_out {
        return Ok(report);
    }
    outln!("{}", brief(&report));
    Ok(report)
}

fn newest_report(db: &Path) -> anyhow::Result<Option<Value>> {
    use devmap_extract::safe_fs::{Access, Creation, PinnedDir};
    let dir = session_log::sessions_dir(db);
    let directory = match PinnedDir::open(&dir, false) {
        Ok(directory) => directory,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut newest = None;
    for (index, entry) in fs::read_dir(&dir)?.enumerate() {
        anyhow::ensure!(
            index < 4096,
            "session report inventory exceeds 4096 entries"
        );
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json")
            || path.file_name().and_then(|n| n.to_str()) == Some("gaps.json")
        {
            continue;
        }
        let file = directory.open_file(&entry.file_name(), Access::Read, Creation::Never)?;
        let modified = file.metadata()?.modified()?;
        if newest.as_ref().is_none_or(|(time, _)| modified > *time) {
            newest = Some((modified, entry.file_name()));
        }
    }
    let Some((_, name)) = newest else {
        return Ok(None);
    };
    let text = directory
        .open_file(&name, Access::Read, Creation::Never)?
        .read_text(session_log::MAX_SESSION_BYTES)?;
    Ok(Some(serde_json::from_str(&text)?))
}

fn build_report(
    db: &Path,
    log_name: &str,
    stamp: &str,
    session_id: Option<&str>,
) -> anyhow::Result<Value> {
    let live = session_log::read_log(db, log_name)?;
    let gap_ledger = read_gaps(db)?;
    let queries = live.records;
    let (gaps, resolved_gaps) = open_gaps(gap_ledger.records);
    // Records that were written but cannot be read back. Reported next to the
    // counts they are missing from, so a degraded report is visibly degraded.
    let unreadable = live.malformed.saturating_add(gap_ledger.malformed);
    let mut truncated = 0u64;
    let mut walk_incomplete = 0u64;
    let mut empty = 0u64;
    let mut errors = 0u64;
    let mut by_origin: Map<String, Value> = Map::new();
    let mut tools: Map<String, Value> = Map::new();
    for row in &queries {
        let origin = row.get("origin").and_then(Value::as_str).unwrap_or("mcp");
        bump(&mut by_origin, origin);
        let tool = row
            .get("tool")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let entry = tools.entry(tool).or_insert_with(|| {
            json!({
                "count": 0,
                "truncated": 0,
                "walk_incomplete": 0,
                "empty": 0,
                "errors": 0,
                "by_origin": {},
            })
        });
        if let Some(obj) = entry.as_object_mut() {
            bump(obj, "count");
            if let Some(tool_origins) = obj.get_mut("by_origin").and_then(Value::as_object_mut) {
                bump(tool_origins, origin);
            }
            if row.get("truncated") == Some(&Value::Bool(true)) {
                bump(obj, "truncated");
                truncated += 1;
            }
            if row
                .get("walk_incomplete")
                .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
            {
                bump(obj, "walk_incomplete");
                walk_incomplete += 1;
            }
            if row.get("empty") == Some(&Value::Bool(true)) {
                bump(obj, "empty");
                empty += 1;
            }
            if row.get("ok") == Some(&Value::Bool(false)) {
                bump(obj, "errors");
                errors += 1;
            }
        }
    }
    let issues = notable_queries(&queries);
    // The live log is shared by every session in the repository, so
    // `query_count` is the log's, not the ending session's. Per-session counts
    // come from the id each row carries; a row from a host that names no
    // session is counted as unattributed rather than credited to anyone.
    let mut by_session: Map<String, Value> = Map::new();
    let mut unattributed = 0u64;
    for row in &queries {
        match row.get("session_id").and_then(Value::as_str) {
            Some(id) => bump(&mut by_session, id),
            None => unattributed += 1,
        }
    }
    let session_query_count =
        session_id.map(|id| by_session.get(id).and_then(Value::as_u64).unwrap_or(0));
    let session_queried_before_rotation = match (session_id, session_query_count) {
        (Some(id), Some(0)) => session_log::session_has_queried(db, id),
        _ => false,
    };
    Ok(json!({
        "stamp": stamp,
        "session_id": session_id,
        "store": db.display().to_string(),
        "query_count": queries.len(),
        "session_query_count": session_query_count,
        "session_queried_before_rotation": session_queried_before_rotation,
        "queries_by_session": by_session,
        "queries_by_origin": by_origin,
        "unattributed_query_count": unattributed,
        "unreadable_lines": unreadable,
        "unreadable_query_lines": live.malformed,
        "unreadable_gap_lines": gap_ledger.malformed,
        "truncated": truncated,
        "walk_incomplete": walk_incomplete,
        "empty": empty,
        "errors": errors,
        "tools": tools,
        "issues": issues,
        "gaps": gaps,
        "resolved_gaps": resolved_gaps,
        "missing_capabilities": MISSING_CAPABILITIES.iter().map(|(name, tool, note)| json!({
            "capability": name,
            "tool": tool,
            "note": note,
        })).collect::<Vec<_>>(),
        "queries": queries,
    }))
}

fn notable_queries(queries: &[Map<String, Value>]) -> Vec<Value> {
    queries
        .iter()
        .filter(|row| {
            row.get("truncated") == Some(&Value::Bool(true))
                || row.get("empty") == Some(&Value::Bool(true))
                || row.get("ok") == Some(&Value::Bool(false))
                || row
                    .get("walk_incomplete")
                    .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
        })
        .map(|row| Value::Object(row.clone()))
        .collect()
}

/// The key a gap is opened and closed under: its `gap_id`.
///
/// A row with no usable `gap_id` (the writer refuses to write one, but a ledger
/// that was appended to by hand holds some) is keyed by when it was written, as
/// `unkeyed@<ts_ms>`, so it can be closed by recording that key as the
/// `--gap-id`. A row with no timestamp either is keyed by its position and
/// stays open: nothing can name it, so nothing can close it.
fn gap_key(row: &Value, index: usize) -> String {
    let id = row
        .get("gap_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty());
    if let Some(id) = id {
        return id.to_string();
    }
    match row.get("ts_ms").and_then(Value::as_u64) {
        Some(ts) => format!("unkeyed@{ts}"),
        None => format!("unkeyed#{index}"),
    }
}

/// Collapse the append-only gap ledger to the gaps that are still open.
///
/// The ledger is a history: a gap is recorded, later recorded again with
/// `resolved: true`, and may be recorded open again if it recurs. Reporting every
/// line made `session-report` list work that had been closed — the report said
/// "35 recorded gaps" of which a third were fixed — so the latest line for each
/// key decides, and a key whose latest line is `resolved` is counted, not shown.
/// Returns the open rows in the order their keys first appeared, each as its
/// latest line, and how many keys are closed.
fn open_gaps(rows: Vec<Value>) -> (Vec<Value>, usize) {
    use std::collections::HashMap;
    let mut order: Vec<String> = Vec::new();
    let mut latest: HashMap<String, Value> = HashMap::new();
    for (index, mut row) in rows.into_iter().enumerate() {
        let key = gap_key(&row, index);
        if key.starts_with("unkeyed") {
            if let Some(object) = row.as_object_mut() {
                // Shown so a person can close it: the key is not in the row.
                object.insert("gap_key".into(), json!(key));
            }
        }
        if latest.insert(key.clone(), row).is_none() {
            order.push(key);
        }
    }
    let mut open = Vec::new();
    let mut resolved = 0usize;
    for key in order {
        let Some(row) = latest.remove(&key) else {
            continue;
        };
        if row.get("resolved") == Some(&Value::Bool(true)) {
            resolved += 1;
        } else {
            open.push(row);
        }
    }
    (open, resolved)
}

/// Read the gap ledger, counting rather than failing on an unreadable line.
///
/// Several agents append here concurrently, so this ledger can tear the same
/// way the live log did; one bad line must not cost the report the other
/// entries. See [`session_log::parse_jsonl`].
fn read_gaps(db: &Path) -> anyhow::Result<session_log::Ledger<Value>> {
    use devmap_extract::safe_fs::{Access, Creation, SafeFile};
    let mut file = match SafeFile::open(&gaps_path(db), Access::Read, Creation::Never) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(session_log::Ledger::default())
        }
        Err(error) => return Err(error.into()),
    };
    let text = file.read_text_prefix(session_log::MAX_SESSION_BYTES)?;
    Ok(session_log::parse_jsonl(&text))
}

fn bump(obj: &mut Map<String, Value>, key: &str) {
    let next = obj.get(key).and_then(Value::as_u64).unwrap_or(0) + 1;
    obj.insert(key.into(), json!(next));
}

/// A name no other report in this store shares.
///
/// Seconds alone collided: two SessionEnds in one second wrote the same
/// `<stamp>.json`, and the later, empty one replaced the earlier report of
/// nine queries. Sub-second time, the pid (another process) and a per-process
/// counter (another report in this one) make the name unique without a lock.
fn stamp_now() -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static SEQUENCE: AtomicU32 = AtomicU32::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format!(
        "session-{}-{:03}-{}-{}",
        now.as_secs(),
        now.subsec_millis(),
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )
}

fn brief(report: &Value) -> String {
    let queries = report
        .get("query_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let session_queries = report.get("session_query_count").and_then(Value::as_u64);
    let queried_before_rotation = report
        .get("session_queried_before_rotation")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let truncated = report.get("truncated").and_then(Value::as_u64).unwrap_or(0);
    let incomplete = report
        .get("walk_incomplete")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let empty = report.get("empty").and_then(Value::as_u64).unwrap_or(0);
    let errors = report.get("errors").and_then(Value::as_u64).unwrap_or(0);
    let gaps = report
        .get("gaps")
        .and_then(Value::as_array)
        .map(|a| a.len())
        .unwrap_or(0);
    let unreadable = report
        .get("unreadable_lines")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    // Stays inside the first sentence: the SessionStart hook keeps only that
    // much, and a report that dropped records has to say so where it is read.
    let lost = if unreadable == 0 {
        String::new()
    } else {
        format!(", {unreadable} unreadable lines")
    };
    if queries == 0 && gaps == 0 {
        if unreadable > 0 {
            return format!(
                "DevMap session: 0 readable queries{lost}. The log was written but could not be \
parsed back; it rotates with this report, so the next session starts clean."
            );
        }
        if queried_before_rotation {
            return "DevMap session: 0 queries in this log (session_query_count: 0; session \
queried DevMap before a concurrent log rotation)."
                .to_string();
        }
        if let Some(sq) = session_queries {
            return format!(
                "DevMap session: no queries logged (session_query_count: {sq}). Prefer \
`devmap_*` MCP tools over GitNexus."
            );
        }
        return "DevMap session: no queries logged. Prefer `devmap_*` MCP tools over GitNexus."
            .to_string();
    }
    let session_clause = match session_queries {
        Some(sq) if queried_before_rotation => {
            format!(" (session_query_count: {sq}; session queried before log rotation)")
        }
        Some(sq) => format!(" (session_query_count: {sq})"),
        None => String::new(),
    };
    format!(
        "DevMap session: {queries} queries{session_clause}, {truncated} truncated, {incomplete} walk_incomplete, \
{empty} empty, {errors} errors, {gaps} open gaps{lost}. Read truncated/walk_incomplete before \
treating an empty list as 'does not exist'. Do not fall back to GitNexus — record a gap instead."
    )
}

fn format_origin_counts(origins: &Map<String, Value>) -> String {
    origins
        .iter()
        .map(|(origin, count)| format!("{origin}: {}", count.as_u64().unwrap_or(0)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn render_markdown(report: &Value) -> String {
    let mut out = String::new();
    let queried_before_rotation = report
        .get("session_queried_before_rotation")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    out.push_str("# DevMap session insights\n\n");
    out.push_str(&format!("{}\n\n", brief(report)));
    out.push_str(&format!(
        "- stamp: {}\n- store: {}\n- session_id: {}\n",
        report.get("stamp").and_then(Value::as_str).unwrap_or("-"),
        report.get("store").and_then(Value::as_str).unwrap_or("-"),
        report
            .get("session_id")
            .and_then(Value::as_str)
            .unwrap_or("-"),
    ));
    if let Some(sq) = report.get("session_query_count").and_then(Value::as_u64) {
        if queried_before_rotation {
            out.push_str(&format!(
                "- session_query_count: {sq} (queried before concurrent log rotation)\n"
            ));
        } else {
            out.push_str(&format!("- session_query_count: {sq}\n"));
        }
    }
    if let Some(by_origin) = report
        .get("queries_by_origin")
        .and_then(Value::as_object)
        .filter(|map| !map.is_empty())
    {
        out.push_str(&format!(
            "- queries_by_origin: {}\n",
            format_origin_counts(by_origin)
        ));
    }
    out.push('\n');
    out.push_str("## Tools\n\n");
    if let Some(tools) = report.get("tools").and_then(Value::as_object) {
        if tools.is_empty() {
            if queried_before_rotation {
                out.push_str(
                    "Queries from this session were rotated by a concurrent session report.\n\n",
                );
            } else {
                out.push_str("No queries this session.\n\n");
            }
        } else {
            out.push_str(
                "| tool | count | origins | truncated | walk_incomplete | empty | errors |\n",
            );
            out.push_str("|---|---:|---|---:|---:|---:|---:|\n");
            for (name, stats) in tools {
                let origins = stats
                    .get("by_origin")
                    .and_then(Value::as_object)
                    .filter(|map| !map.is_empty())
                    .map(format_origin_counts)
                    .unwrap_or_else(|| "-".to_string());
                out.push_str(&format!(
                    "| `{name}` | {} | {origins} | {} | {} | {} | {} |\n",
                    stats.get("count").and_then(Value::as_u64).unwrap_or(0),
                    stats.get("truncated").and_then(Value::as_u64).unwrap_or(0),
                    stats
                        .get("walk_incomplete")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                    stats.get("empty").and_then(Value::as_u64).unwrap_or(0),
                    stats.get("errors").and_then(Value::as_u64).unwrap_or(0),
                ));
            }
            out.push('\n');
        }
    }
    out.push_str("## Issues worth fixing\n\n");
    match report.get("issues").and_then(Value::as_array) {
        Some(issues) if !issues.is_empty() => {
            for issue in issues {
                let tool = issue.get("tool").and_then(Value::as_str).unwrap_or("?");
                let mut flags = Vec::new();
                if issue.get("truncated") == Some(&Value::Bool(true)) {
                    flags.push("truncated");
                }
                if issue
                    .get("walk_incomplete")
                    .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
                {
                    flags.push("walk_incomplete");
                }
                if issue.get("empty") == Some(&Value::Bool(true)) {
                    flags.push("empty");
                }
                if issue.get("ok") == Some(&Value::Bool(false)) {
                    flags.push("error");
                }
                out.push_str(&format!(
                    "- `{tool}` [{}] args={} err={}\n",
                    flags.join(", "),
                    issue.get("args").unwrap_or(&Value::Null),
                    issue.get("error").unwrap_or(&Value::Null),
                ));
            }
            out.push('\n');
        }
        _ => out.push_str("None recorded.\n\n"),
    }
    out.push_str("## Open agent-recorded gaps\n\n");
    match report.get("gaps").and_then(Value::as_array) {
        Some(gaps) if !gaps.is_empty() => {
            for gap in gaps {
                out.push_str(&format!("- {}\n", gap));
            }
            out.push('\n');
        }
        _ => out.push_str("None open.\n\n"),
    }
    if let Some(resolved) = report
        .get("resolved_gaps")
        .and_then(Value::as_u64)
        .filter(|count| *count > 0)
    {
        out.push_str(&format!("{resolved} recorded gaps are resolved.\n\n"));
    }
    out.push_str("## Questions DevMap answers only on the CLI, or not yet\n\n");
    if let Some(caps) = report.get("missing_capabilities").and_then(Value::as_array) {
        for cap in caps {
            out.push_str(&format!(
                "- `{}`: {}\n",
                cap.get("capability").and_then(Value::as_str).unwrap_or("?"),
                cap.get("note").and_then(Value::as_str).unwrap_or(""),
            ));
        }
    }
    out.push('\n');
    out
}

/// Most directory entries inspected when scanning `sessions/*.json` in doctor.
const DOCTOR_SESSION_DIR_SCAN_CAP: usize = 4096;

/// Most recent `sessions/*.json` reports parsed by doctor.
const DOCTOR_SESSION_REPORT_CAP: usize = 20;

/// Read-only check over recent `sessions/*.json` reports for `devmap doctor`.
///
/// Opens `sessions/` through [`PinnedDir`] with `create = false` so doctor
/// never creates directories or files and never follows symlinks. Caps both
/// directory scanning ([`DOCTOR_SESSION_DIR_SCAN_CAP`]) and report parsing
/// ([`DOCTOR_SESSION_REPORT_CAP`]).
pub(crate) fn zero_query_sessions_warning(db: &Path) -> Option<String> {
    use devmap_extract::safe_fs::{Access, Creation, PinnedDir};
    let dir = session_log::sessions_dir(db);
    let directory = PinnedDir::open(&dir, false).ok()?;
    let entries = fs::read_dir(directory.path()).ok()?;
    let mut candidates: Vec<(SystemTime, std::ffi::OsString)> = Vec::new();
    for entry in entries.take(DOCTOR_SESSION_DIR_SCAN_CAP).flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.ends_with(".json") || name_str == "gaps.json" {
            continue;
        }
        let Ok(file) = directory.open_file(&name, Access::Read, Creation::Never) else {
            continue;
        };
        let modified = file
            .metadata()
            .and_then(|meta| meta.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        candidates.push((modified, name));
    }
    if candidates.is_empty() {
        return None;
    }
    candidates.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    candidates.truncate(DOCTOR_SESSION_REPORT_CAP);

    let mut inspected = 0usize;
    let mut zero_query = 0usize;
    for (_, name) in candidates {
        let Ok(mut file) = directory.open_file(&name, Access::Read, Creation::Never) else {
            continue;
        };
        let Ok(text) = file.read_text(session_log::MAX_SESSION_BYTES) else {
            continue;
        };
        let Ok(report) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        inspected += 1;
        if report_is_zero_query(&report) {
            zero_query += 1;
        }
    }
    (zero_query > 0).then(|| {
        let attribution_note = if !session_log::attribution_seen(db) {
            "; session attribution has not been seen on this store (`attribution_seen` is false, \
             so `UserPromptSubmit` nudges are suppressed — check `session_attribution_warning`)"
        } else {
            ""
        };
        format!(
            "{zero_query} of the {inspected} most recent DevMap session report(s) recorded zero \
             DevMap queries; verify Claude hooks (`profile_hooks_warning`) and ensure agents use \
             `devmap_*` MCP tools or `devmap` CLI queries{attribution_note}"
        )
    })
}

fn report_is_zero_query(report: &Value) -> bool {
    if report
        .get("session_queried_before_rotation")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return false;
    }
    let unreadable = report
        .get("unreadable_lines")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if unreadable > 0 {
        return false;
    }
    let unattributed = report
        .get("unattributed_query_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if unattributed > 0 {
        return false;
    }
    if let Some(session_queries) = report.get("session_query_count").and_then(Value::as_u64) {
        return session_queries == 0;
    }
    report.get("query_count").and_then(Value::as_u64) == Some(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The list of missing capabilities is checked against the registry the
    /// MCP server publishes, in both directions that have gone wrong.
    ///
    /// No entry may name a tool the server serves — `detect_changes` sat here
    /// beside a live `devmap_blast`. And the capabilities this list used to
    /// carry and the server now answers must stay answered, by the tool the
    /// session report's readers were told to wait for: removing one of those
    /// tools would otherwise leave nothing saying the gap reopened.
    #[test]
    fn no_missing_capability_is_a_served_tool() {
        let served = devmap_serve::mcp::TOOL_NAMES;
        for (capability, tool, _) in MISSING_CAPABILITIES {
            assert!(
                tool.starts_with("devmap_"),
                "{capability}: name the MCP tool it would be, not a CLI command: {tool}"
            );
            assert!(
                !served.contains(tool),
                "{capability} is listed as missing, but the MCP server serves {tool}"
            );
        }
        for (capability, tool) in [
            ("detect_changes", "devmap_blast"),
            ("cypher", "devmap_cypher"),
            ("route_map", "devmap_routes"),
            ("api_impact", "devmap_api_impact"),
        ] {
            assert!(
                served.contains(&tool),
                "{capability} left this list because {tool} answers it; {tool} is gone, so \
                 the capability is missing again and belongs back in MISSING_CAPABILITIES"
            );
        }
    }

    /// A store path in its own directory, so parallel tests cannot collide.
    fn scratch_db(label: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static SEQUENCE: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "devmap-gap-record-{label}-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root.join("store.sqlite")
    }

    fn ledger_lines(db: &Path) -> Vec<Value> {
        fs::read_to_string(gaps_path(db))
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).expect("each line is one JSON object"))
            .collect()
    }

    /// The writer exists and what it writes is what `read_gaps` reads back.
    ///
    /// The ledger had a reader and no writer for as long as the guide has asked
    /// agents to keep it, so this is the first test that the two halves agree
    /// on a format at all.
    #[test]
    fn a_recorded_gap_is_one_line_the_reader_accepts() {
        let db = scratch_db("roundtrip");
        record_gap(
            &db,
            "devmap_dead_symbols",
            "GAP-X",
            "nothing came back",
            None,
            false,
        )
        .unwrap();
        let ledger = read_gaps(&db).unwrap();
        let rows = &ledger.records;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(ledger.malformed, 0, "a fresh entry is readable: {rows:?}");
        assert_eq!(rows[0]["gap_id"], json!("GAP-X"));
        assert_eq!(rows[0]["tool"], json!("devmap_dead_symbols"));
        assert_eq!(rows[0]["reason"], json!("nothing came back"));
        assert!(
            rows[0]["ts_ms"].as_u64().is_some_and(|ms| ms > 0),
            "an entry carries when it was recorded: {rows:?}"
        );
        assert!(
            rows[0].get("resolved").is_none(),
            "an open gap says nothing about being resolved: {rows:?}"
        );
        let _ = fs::remove_dir_all(gaps_path(&db).parent().unwrap().parent().unwrap());
    }

    /// Appending, not rewriting: the second entry must not cost the first.
    #[test]
    fn recording_twice_keeps_both() {
        let db = scratch_db("append");
        record_gap(&db, "t", "GAP-1", "first", None, false).unwrap();
        record_gap(&db, "t", "GAP-2", "second", Some("/elsewhere"), true).unwrap();
        let rows = ledger_lines(&db);
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(rows[0]["gap_id"], json!("GAP-1"));
        assert_eq!(rows[1]["gap_id"], json!("GAP-2"));
        assert_eq!(rows[1]["repo_path"], json!("/elsewhere"));
        assert_eq!(rows[1]["resolved"], json!(true));
        let _ = fs::remove_dir_all(gaps_path(&db).parent().unwrap().parent().unwrap());
    }

    /// A row whose key fields are blank records nothing, and reads exactly like
    /// a ledger nobody kept — so it is refused before the file is touched.
    #[test]
    fn a_gap_naming_nothing_is_refused_and_writes_no_line() {
        let db = scratch_db("blank");
        for (tool, id, reason) in [("", "GAP", "why"), ("t", "   ", "why"), ("t", "GAP", "\t")] {
            assert!(
                record_gap(&db, tool, id, reason, None, false).is_err(),
                "({tool:?}, {id:?}, {reason:?}) was accepted"
            );
        }
        assert!(
            !gaps_path(&db).exists(),
            "a refused entry must not leave a ledger behind"
        );
        let _ = fs::remove_dir_all(gaps_path(&db).parent().unwrap().parent().unwrap());
    }

    fn open_ids(db: &Path) -> Vec<String> {
        let report = build_report(db, "live.jsonl", "session-test", None).unwrap();
        report["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| gap_key(row, 0))
            .collect()
    }

    /// The ledger is a history; the report is what is still open. Before this
    /// the report listed every line, so a gap closed with `--resolved` kept
    /// showing, and a gap recorded twice (opened, then resolved) showed twice.
    #[test]
    fn a_resolved_gap_is_counted_and_not_listed() {
        let db = scratch_db("resolved");
        record_gap(&db, "t", "GAP-OPEN", "still broken", None, false).unwrap();
        record_gap(&db, "t", "GAP-DONE", "was broken", None, false).unwrap();
        record_gap(&db, "t", "GAP-DONE", "fixed in abc123", None, true).unwrap();

        let report = build_report(&db, "live.jsonl", "session-test", None).unwrap();
        assert_eq!(open_ids(&db), vec!["GAP-OPEN".to_string()], "{report}");
        assert_eq!(report["resolved_gaps"], json!(1), "{report}");
        let text = brief(&report);
        assert!(text.contains("1 open gaps"), "{text}");
        let markdown = render_markdown(&report);
        assert!(!markdown.contains("GAP-DONE"), "{markdown}");
        assert!(
            markdown.contains("1 recorded gaps are resolved"),
            "{markdown}"
        );
        let _ = fs::remove_dir_all(gaps_path(&db).parent().unwrap().parent().unwrap());
    }

    /// The live log is shared by every session in the repository. The report
    /// for the session that ended counts that session's queries, and does not
    /// credit a row whose host named no session to anyone.
    #[test]
    fn the_report_counts_the_ending_sessions_queries_apart_from_the_logs() {
        let db = scratch_db("by-session");
        fs::write(&db, b"store-present").unwrap();
        for session in [Some("ended"), Some("ended"), Some("other"), None] {
            session_log::append_query(&db, session, "devmap_search", None, None, None, 1);
        }
        let report = build_report(&db, "live.jsonl", "session-test", Some("ended")).unwrap();
        assert_eq!(report["session_id"], json!("ended"), "{report}");
        assert_eq!(report["query_count"], json!(4), "{report}");
        assert_eq!(report["session_query_count"], json!(2), "{report}");
        assert_eq!(report["queries_by_session"]["other"], json!(1), "{report}");
        assert_eq!(report["unattributed_query_count"], json!(1), "{report}");
        let _ = fs::remove_dir_all(db.parent().unwrap());
    }

    /// The latest line decides, so a gap that recurs after being closed is open
    /// again, and the recurrence carries the new reason.
    #[test]
    fn a_gap_recorded_again_after_resolution_is_open_with_its_new_reason() {
        let db = scratch_db("reopen");
        record_gap(&db, "t", "GAP-R", "first", None, false).unwrap();
        record_gap(&db, "t", "GAP-R", "fixed", None, true).unwrap();
        record_gap(&db, "t", "GAP-R", "it came back", None, false).unwrap();
        let report = build_report(&db, "live.jsonl", "session-test", None).unwrap();
        let gaps = report["gaps"].as_array().unwrap();
        assert_eq!(gaps.len(), 1, "{report}");
        assert_eq!(gaps[0]["reason"], json!("it came back"));
        assert_eq!(report["resolved_gaps"], json!(0), "{report}");
        let _ = fs::remove_dir_all(gaps_path(&db).parent().unwrap().parent().unwrap());
    }

    /// A line with no `gap_id` — only a hand-written ledger has one, since the
    /// writer refuses them — stays visible as open rather than being dropped,
    /// names the key that closes it, and is closed by recording that key.
    #[test]
    fn a_line_without_a_gap_id_is_shown_and_can_be_closed_by_its_key() {
        let db = scratch_db("unkeyed");
        let path = gaps_path(&db);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "{\"ts_ms\":1789109200000,\"tool\":\"devmap_status\",\"reason\":\"old\"}\n\
             {\"tool\":\"t\",\"gap_id\":\"  \",\"reason\":\"blank id, no timestamp\"}\n",
        )
        .unwrap();

        let report = build_report(&db, "live.jsonl", "session-test", None).unwrap();
        let gaps = report["gaps"].as_array().unwrap();
        assert_eq!(gaps.len(), 2, "an id-less line must not vanish: {report}");
        assert_eq!(gaps[0]["gap_key"], json!("unkeyed@1789109200000"));
        assert_eq!(gaps[1]["gap_key"], json!("unkeyed#1"));

        record_gap(&db, "t", "unkeyed@1789109200000", "stale", None, true).unwrap();
        let report = build_report(&db, "live.jsonl", "session-test", None).unwrap();
        assert_eq!(report["gaps"].as_array().unwrap().len(), 1, "{report}");
        assert_eq!(report["resolved_gaps"], json!(1), "{report}");
        let _ = fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    /// One oversized entry must not be able to fill the ledger the next agent
    /// has to append to.
    #[test]
    fn an_oversized_gap_is_refused_and_the_ledger_stays_appendable() {
        let db = scratch_db("oversized");
        record_gap(&db, "t", "GAP-SMALL", "fits", None, false).unwrap();
        let huge = "x".repeat(MAX_GAP_BYTES + 1);
        assert!(record_gap(&db, "t", "GAP-HUGE", &huge, None, false).is_err());
        record_gap(&db, "t", "GAP-AFTER", "still works", None, false).unwrap();
        let rows = ledger_lines(&db);
        assert_eq!(
            rows.iter().map(|r| r["gap_id"].clone()).collect::<Vec<_>>(),
            vec![json!("GAP-SMALL"), json!("GAP-AFTER")],
            "the refused entry left no partial line: {rows:?}"
        );
        let _ = fs::remove_dir_all(gaps_path(&db).parent().unwrap().parent().unwrap());
    }

    /// A reason spanning lines would otherwise split one entry into several,
    /// and every line after the first would fail to parse as JSON.
    #[test]
    fn a_multi_line_reason_stays_one_entry() {
        let db = scratch_db("newlines");
        record_gap(
            &db,
            "t",
            "GAP-NL",
            "line one\nline two\r\nline three",
            None,
            false,
        )
        .unwrap();
        let rows = ledger_lines(&db);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["reason"], json!("line one\nline two\r\nline three"));
        let _ = fs::remove_dir_all(gaps_path(&db).parent().unwrap().parent().unwrap());
    }

    #[test]
    #[cfg(unix)]
    fn linked_session_reports_and_gaps_are_refused() {
        for case in ["report", "gaps"] {
            let root = std::env::temp_dir()
                .join(format!("devmap-session-read-{case}-{}", std::process::id()));
            fs::create_dir_all(root.join("sessions")).unwrap();
            let victim = root.join("outside");
            fs::write(&victim, "{\"private\":\"outside sentinel\"}\n").unwrap();
            let leaf = if case == "report" {
                "report.json"
            } else {
                "gaps.jsonl"
            };
            std::os::unix::fs::symlink(&victim, root.join("sessions").join(leaf)).unwrap();
            let db = root.join("store.sqlite");
            let refused = if case == "report" {
                newest_report(&db).is_err()
            } else {
                build_report(&db, "live.jsonl", "session-test", None).is_err()
            };
            fs::remove_dir_all(root).unwrap();
            assert!(refused, "linked {case} source was accepted");
        }
    }

    /// The table is read by agents as a list of what to work around, so a note
    /// that names a retired Python command, or lists a capability another
    /// command covers, sends them to something that is not there.
    #[test]
    fn the_capability_table_names_no_python_surface_and_omits_what_blast_covers() {
        for (name, _tool, note) in MISSING_CAPABILITIES {
            assert_ne!(*name, "detect_changes", "`devmap blast` covers it");
            assert!(!note.contains("Python `dev"), "{name}: {note}");
        }
    }

    fn store_with_live_log(case: &str, rows: &[&str]) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "devmap-session-stamp-{case}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("sessions")).unwrap();
        fs::write(
            root.join("sessions").join("live.jsonl"),
            rows.iter()
                .map(|row| format!("{row}\n"))
                .collect::<String>(),
        )
        .unwrap();
        (root.clone(), root.join("store.sqlite"))
    }

    fn reports_in(root: &Path) -> Vec<Value> {
        let mut reports: Vec<Value> = fs::read_dir(root.join("sessions"))
            .unwrap()
            .flatten()
            .filter(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with("session-") && name.ends_with(".json")
            })
            .map(|entry| serde_json::from_slice(&fs::read(entry.path()).unwrap()).unwrap())
            .collect();
        reports.sort_by_key(|report| report["query_count"].as_u64());
        reports
    }

    /// Two reports in one second used to share `session-<secs>`: the second,
    /// finding the log already rotated, replaced the first's nine queries with
    /// an empty report.
    #[test]
    fn two_reports_in_one_second_keep_both_records() {
        let row = r#"{"tool":"devmap_search","session_id":"a"}"#;
        let (root, db) = store_with_live_log("same-second", &[row, row, row]);
        run(&db, false, Some("a"), true).unwrap();
        run(&db, false, Some("b"), true).unwrap();
        let reports = reports_in(&root);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(reports.len(), 2, "one record per report: {reports:?}");
        assert_eq!(reports[0]["query_count"], json!(0));
        assert_eq!(
            reports[1]["query_count"],
            json!(3),
            "the full record survives the empty one"
        );
    }

    /// Overlapping SessionEnds of different sessions each leave a record, and
    /// the log's rows are counted by exactly one of them.
    #[test]
    fn concurrent_reports_each_leave_a_record() {
        let row = r#"{"tool":"devmap_search","session_id":"a"}"#;
        let (root, db) = store_with_live_log("concurrent", &[row, row, row, row]);
        let handles: Vec<_> = (0..8)
            .map(|n| {
                let db = db.clone();
                std::thread::spawn(move || run(&db, false, Some(&format!("s{n}")), true))
            })
            .collect();
        for handle in handles {
            handle.join().unwrap().unwrap();
        }
        let reports = reports_in(&root);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(reports.len(), 8, "one record per ending session");
        let counted: u64 = reports
            .iter()
            .map(|report| report["query_count"].as_u64().unwrap())
            .sum();
        assert_eq!(counted, 4, "rows are reported once, not dropped or doubled");
    }

    #[test]
    fn stamps_never_repeat_within_a_process() {
        let stamps: std::collections::HashSet<String> = (0..1000).map(|_| stamp_now()).collect();
        assert_eq!(stamps.len(), 1000);
    }

    #[test]
    fn brief_names_counts() {
        let report = json!({
            "query_count": 4,
            "truncated": 1,
            "walk_incomplete": 1,
            "empty": 2,
            "errors": 0,
            "gaps": []
        });
        let text = brief(&report);
        assert!(text.contains("4 queries"), "{text}");
        assert!(text.contains("1 truncated"), "{text}");
        assert!(text.contains("GitNexus"), "{text}");
    }

    #[test]
    fn empty_session_still_points_at_devmap() {
        let report = json!({
            "query_count": 0,
            "truncated": 0,
            "walk_incomplete": 0,
            "empty": 0,
            "errors": 0,
            "gaps": []
        });
        assert!(brief(&report).contains("no queries"));
    }

    #[test]
    fn report_counts_cli_and_mcp_origins_and_renders_split() {
        let db = scratch_db("origins");
        fs::write(&db, b"store-present").unwrap();

        // 1 MCP row (no origin key) + 2 CLI rows (one text-mode null honesty, one json honesty)
        session_log::append_query(
            &db,
            Some("s1"),
            "devmap_search",
            None,
            Some(&json!({"items": [{"name": "a"}]})),
            None,
            2,
        );
        session_log::append_query_from(
            Some(session_log::ORIGIN_CLI),
            &db,
            Some("s1"),
            "devmap_search",
            None,
            None,
            None,
            3,
        );
        session_log::append_query_from(
            Some(session_log::ORIGIN_CLI),
            &db,
            Some("s1"),
            "devmap_impact",
            None,
            Some(&json!({"edges": [], "truncated": true})),
            None,
            4,
        );

        let report = build_report(&db, "live.jsonl", "session-origins", Some("s1")).unwrap();
        assert_eq!(report["query_count"], json!(3), "{report}");
        assert_eq!(report["session_query_count"], json!(3), "{report}");
        assert_eq!(
            report["queries_by_origin"],
            json!({"cli": 2, "mcp": 1}),
            "{report}"
        );
        assert_eq!(
            report["tools"]["devmap_search"]["by_origin"],
            json!({"cli": 1, "mcp": 1}),
            "{report}"
        );
        assert_eq!(
            report["tools"]["devmap_impact"]["by_origin"],
            json!({"cli": 1}),
            "{report}"
        );
        // Text-mode null honesty must not inflate truncated/walk_incomplete/empty.
        assert_eq!(report["truncated"], json!(1), "{report}");
        assert_eq!(report["empty"], json!(0), "{report}");

        let markdown = render_markdown(&report);
        assert!(
            markdown.contains("- queries_by_origin: cli: 2, mcp: 1"),
            "{markdown}"
        );
        assert!(
            markdown.contains("| `devmap_search` | 2 | cli: 1, mcp: 1 |"),
            "{markdown}"
        );
        assert!(
            markdown.contains("| `devmap_impact` | 1 | cli: 1 |"),
            "{markdown}"
        );

        // Empty report uses origin-neutral prose.
        let empty_db = scratch_db("origins-empty");
        let empty_report =
            build_report(&empty_db, "live.jsonl", "session-empty", Some("s1")).unwrap();
        assert_eq!(empty_report["queries_by_origin"], json!({}));
        let empty_md = render_markdown(&empty_report);
        assert!(empty_md.contains("No queries this session."), "{empty_md}");
        assert!(
            !empty_md.contains("No MCP queries this session."),
            "{empty_md}"
        );

        let _ = fs::remove_dir_all(db.parent().unwrap());
        let _ = fs::remove_dir_all(empty_db.parent().unwrap());
    }

    #[test]
    fn concurrent_session_report_shows_zero_session_query_count_in_json_brief_and_markdown() {
        let db = scratch_db("concurrent-zero");
        fs::write(&db, b"store-present").unwrap();
        session_log::append_query(&db, Some("sess-a"), "devmap_search", None, None, None, 1);
        session_log::append_query(&db, Some("sess-a"), "devmap_impact", None, None, None, 1);

        let report = build_report(&db, "live.jsonl", "session-b", Some("sess-b")).unwrap();
        assert_eq!(report["query_count"], json!(2), "{report}");
        assert_eq!(report["session_query_count"], json!(0), "{report}");
        assert_eq!(
            report["session_queried_before_rotation"],
            json!(false),
            "{report}"
        );

        let text = brief(&report);
        assert!(text.contains("session_query_count: 0"), "{text}");
        let markdown = render_markdown(&report);
        assert!(
            markdown.contains("- session_query_count: 0\n"),
            "{markdown}"
        );
        let _ = fs::remove_dir_all(db.parent().unwrap());
    }

    #[test]
    fn rotated_live_log_recognizes_queried_marker_and_avoids_false_zero() {
        let db = scratch_db("rotated-marker");
        fs::write(&db, b"store-present").unwrap();
        session_log::append_query(&db, Some("sess-a"), "devmap_search", None, None, None, 1);

        // Concurrent SessionEnd rotates live.jsonl before sess-a ends.
        assert!(session_log::rotate_live(&db, "session-other").unwrap());

        let report = build_report(&db, "live.jsonl", "session-a", Some("sess-a")).unwrap();
        assert_eq!(report["query_count"], json!(0), "{report}");
        assert_eq!(report["session_query_count"], json!(0), "{report}");
        assert_eq!(
            report["session_queried_before_rotation"],
            json!(true),
            "{report}"
        );
        assert!(!report_is_zero_query(&report));

        let text = brief(&report);
        assert!(!text.contains("no queries logged"), "{text}");
        assert!(text.contains("before a concurrent log rotation"), "{text}");
        let markdown = render_markdown(&report);
        assert!(
            markdown.contains("queried before concurrent log rotation"),
            "{markdown}"
        );
        let _ = fs::remove_dir_all(db.parent().unwrap());
    }

    #[test]
    fn zero_query_sessions_warning_is_read_only_and_ignores_post_rotation_sessions() {
        let db = scratch_db("doctor-telemetry");
        // Missing sessions/ directory -> None and must not create sessions/.
        assert!(zero_query_sessions_warning(&db).is_none());
        assert!(!session_log::sessions_dir(&db).exists());

        let dir = session_log::sessions_dir(&db);
        fs::create_dir_all(&dir).unwrap();
        // A session that queried before concurrent rotation is not a zero-query session.
        fs::write(
            dir.join("session-1.json"),
            json!({
                "query_count": 0,
                "session_query_count": 0,
                "session_queried_before_rotation": true,
                "unreadable_lines": 0
            })
            .to_string(),
        )
        .unwrap();
        assert!(zero_query_sessions_warning(&db).is_none());

        // A true zero-query session triggers a warning.
        fs::write(
            dir.join("session-2.json"),
            json!({
                "query_count": 3,
                "session_query_count": 0,
                "session_queried_before_rotation": false,
                "unreadable_lines": 0
            })
            .to_string(),
        )
        .unwrap();
        let warning = zero_query_sessions_warning(&db).expect("expected telemetry warning");
        assert!(warning.contains("1 of the 2"), "{warning}");
        assert!(warning.contains("zero DevMap queries"), "{warning}");
        assert!(
            warning.contains("attribution_seen"),
            "expected attribution gap note when attribution_seen is false: {warning}"
        );

        // Once attribution capability is recorded, the attribution gap note disappears.
        fs::write(&db, b"").unwrap();
        assert!(session_log::record_attribution_capability(&db).unwrap());
        let after_cap = zero_query_sessions_warning(&db).expect("expected telemetry warning");
        assert!(after_cap.contains("1 of the 2"), "{after_cap}");
        assert!(
            !after_cap.contains("attribution_seen"),
            "unexpected attribution gap note after attribution_seen became true: {after_cap}"
        );
        let _ = fs::remove_dir_all(db.parent().unwrap());
    }

    #[test]
    fn report_is_zero_query_treats_unattributed_queries_as_activity() {
        let db = scratch_db("doctor-telemetry-unattributed");
        let dir = session_log::sessions_dir(&db);
        fs::create_dir_all(&dir).unwrap();

        // Unattributed queries (e.g. Cursor, Codex, or CLI-first without CLAUDE_CODE_SESSION_ID)
        // count as session activity even when session_query_count is 0.
        let unattributed_report = json!({
            "query_count": 2,
            "session_query_count": 0,
            "unattributed_query_count": 2,
            "session_queried_before_rotation": false,
            "unreadable_lines": 0
        });
        assert!(!report_is_zero_query(&unattributed_report));
        fs::write(
            dir.join("session-unattributed.json"),
            unattributed_report.to_string(),
        )
        .unwrap();
        assert!(zero_query_sessions_warning(&db).is_none());

        // A session with 0 attributed and 0 unattributed queries is still a zero-query session,
        // even when another attributed session logged queries in the same window.
        let zero_with_explicit_unattributed = json!({
            "query_count": 3,
            "session_query_count": 0,
            "unattributed_query_count": 0,
            "session_queried_before_rotation": false,
            "unreadable_lines": 0
        });
        assert!(report_is_zero_query(&zero_with_explicit_unattributed));

        // Older reports omitting unattributed_query_count default to 0 and still trigger.
        let zero_without_unattributed_field = json!({
            "query_count": 3,
            "session_query_count": 0,
            "session_queried_before_rotation": false,
            "unreadable_lines": 0
        });
        assert!(report_is_zero_query(&zero_without_unattributed_field));

        fs::write(
            dir.join("session-zero-explicit.json"),
            zero_with_explicit_unattributed.to_string(),
        )
        .unwrap();
        fs::write(
            dir.join("session-zero-legacy.json"),
            zero_without_unattributed_field.to_string(),
        )
        .unwrap();
        let warning = zero_query_sessions_warning(&db).expect("expected telemetry warning");
        assert!(warning.contains("2 of the 3"), "{warning}");
        assert!(warning.contains("zero DevMap queries"), "{warning}");

        let _ = fs::remove_dir_all(db.parent().unwrap());
    }
}
