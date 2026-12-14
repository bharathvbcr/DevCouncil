//! Sibling FTS5 sidecar database (`devmap.fts.sqlite`) lifecycle, sync, query,
//! health check, and repair.
//!
//! Storing `nodes_fts` in its own database structurally isolates full-text
//! search page corruption from the canonical code-graph store (`devmap.sqlite`):
//!
//! - Opening `devmap.sqlite` never touches `devmap.fts.sqlite`, so non-search
//!   CLI and MCP tools remain unaffected by any byte or page corruption in the
//!   search index.
//! - Any `SQLITE_CORRUPT`, `SQLITE_NOTADB`, missing file, schema fault, epoch
//!   mismatch, or generation drift from the FTS sidecar connection is
//!   classified directly as typed [`FtsDamage`] without heuristic `COUNT(*)`
//!   fallback probes.
//! - `devmap repair --fts` unlinks `devmap.fts.sqlite` and its WAL sidecars,
//!   creates a fresh sidecar, and repopulates `nodes_fts` from `payload_nodes`
//!   without modifying `devmap.sqlite`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use devmap_extract::paths::fts_path_for_store;
use rusqlite::types::ToSql;
use rusqlite::{params, params_from_iter, Connection, OpenFlags, OptionalExtension, Result};

use super::{fts_damage_error, fts_damage_reason, fts_failure, fts_match_query, refusal, Store};
use crate::schema::{
    CREATE_FTS_SIDECAR_SCHEMA, FTS_SIDECAR_SCHEMA_VERSION, MAX_NODES_PER_PAYLOAD, NODE_ORD_BITS,
};

const FTS_CHUNK_SIZE: usize = 50;

const FTS_50_SQL: &str = concat!(
    "INSERT INTO nodes_fts (rowid, name, qualified_name, path) VALUES ",
    "(?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), ",
    "(?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), ",
    "(?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), ",
    "(?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), ",
    "(?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), ",
    "(?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), ",
    "(?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), ",
    "(?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), ",
    "(?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), ",
    "(?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?), (?, ?, ?, ?)"
);

/// Cached connection to the sibling FTS5 sidecar database.
pub(super) struct FtsConn {
    pub(super) conn: Connection,
    #[cfg(unix)]
    pub(super) identity: Option<(u64, u64)>,
    pub(super) read_only: bool,
}

#[cfg(unix)]
pub(super) fn file_dev_ino(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path)
        .ok()
        .filter(|m| m.is_file())
        .map(|m| (m.dev(), m.ino()))
}

#[cfg(not(unix))]
pub(super) fn file_dev_ino(_path: &Path) -> Option<(u64, u64)> {
    None
}

/// Remove `fts_path` and its SQLite sidecars (`-wal`, `-shm`, `-journal`).
pub(crate) fn remove_fts_sidecar_files(fts_path: &Path) -> std::io::Result<()> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let target = if suffix.is_empty() {
            fts_path.to_path_buf()
        } else {
            crate::seed::sidecar(fts_path, suffix)
        };
        match std::fs::remove_file(&target) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Classify any SQLite error from the FTS sidecar connection as typed
/// [`FtsDamage`] unless it is a transient lock/busy error.
fn classify_fts_error(fts_label: &str, error: rusqlite::Error) -> rusqlite::Error {
    if Store::sqlite_error_is_full_text_damage(&error) {
        return error;
    }
    match error.sqlite_error_code() {
        Some(
            rusqlite::ErrorCode::DatabaseBusy
            | rusqlite::ErrorCode::DatabaseLocked
            | rusqlite::ErrorCode::OperationInterrupted,
        ) => error,
        Some(rusqlite::ErrorCode::DatabaseCorrupt) => fts_failure(error),
        _ => fts_damage_error(
            format!("the full-text index sidecar ({fts_label}) could not be read: {error}"),
            Some(error),
        ),
    }
}

/// Read `(store_epoch, latest_generation_id)` from the primary store connection.
pub(super) fn primary_watermark(primary_conn: &Connection) -> Result<(String, i64)> {
    let epoch: String = primary_conn.query_row(
        "SELECT epoch FROM pending_state WHERE singleton = 1",
        [],
        |row| row.get(0),
    )?;
    let latest_gen: i64 =
        primary_conn.query_row("SELECT COALESCE(MAX(id), 0) FROM generations", [], |row| {
            row.get(0)
        })?;
    Ok((epoch, latest_gen))
}

/// Validate `fts_meta` in `fts_conn` against the primary store's `(epoch, gen)`.
/// When `exact_gen` is `false` (reader snapshots), a sidecar whose generation
/// is ahead of the reader's pinned snapshot (`fts_gen >= expected_gen`) with
/// the same `store_epoch` is accepted because a concurrent writer may have
/// committed a newer generation while this reader held an older snapshot;
/// every search joins against the pinned generation's `file_rows`.
fn validate_fts_meta(
    fts_conn: &Connection,
    fts_label: &str,
    expected_epoch: &str,
    expected_gen: i64,
    exact_gen: bool,
) -> Result<()> {
    let version: i32 = fts_conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|e| classify_fts_error(fts_label, e))?;
    if version != FTS_SIDECAR_SCHEMA_VERSION {
        return Err(fts_damage_error(
            format!(
                "the full-text index sidecar ({fts_label}) has schema version {version} \
                 (expected {FTS_SIDECAR_SCHEMA_VERSION})"
            ),
            None,
        ));
    }
    let meta: Option<(String, i64)> = fts_conn
        .query_row(
            "SELECT store_epoch, generation_id FROM fts_meta WHERE singleton = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|e| classify_fts_error(fts_label, e))?;
    let Some((stored_epoch, stored_gen)) = meta else {
        return Err(fts_damage_error(
            format!("the full-text index sidecar ({fts_label}) is missing its metadata watermark"),
            None,
        ));
    };
    if stored_epoch != expected_epoch {
        return Err(fts_damage_error(
            format!(
                "the full-text index sidecar ({fts_label}) belongs to a different store \
                 (sidecar epoch {stored_epoch}, store epoch {expected_epoch})"
            ),
            None,
        ));
    }
    let gen_mismatch = if exact_gen {
        stored_gen != expected_gen
    } else {
        stored_gen < expected_gen
    };
    if gen_mismatch {
        return Err(fts_damage_error(
            format!(
                "the full-text index sidecar ({fts_label}) is out of sync with the primary store \
                 (sidecar generation {stored_gen}, store generation {expected_gen})"
            ),
            None,
        ));
    }
    Ok(())
}

fn configure_fts_write_conn(conn: &Connection) -> Result<()> {
    Store::harden_connection(conn)?;
    conn.busy_timeout(Store::BUSY_TIMEOUT)?;
    conn.pragma_update(None, "page_size", Store::PAGE_SIZE)?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    Ok(())
}

fn insert_fts_rows_batch(tx: &Connection, rows: &[(i64, String, String, String)]) -> Result<()> {
    let (chunks, remainder) = rows.as_chunks::<FTS_CHUNK_SIZE>();
    for chunk in chunks {
        let mut params_vec: Vec<&dyn ToSql> = Vec::with_capacity(FTS_CHUNK_SIZE * 4);
        for (rowid, name, qn, path) in chunk {
            params_vec.push(rowid);
            params_vec.push(name);
            params_vec.push(qn);
            params_vec.push(path);
        }
        tx.prepare_cached(FTS_50_SQL)?
            .execute(params_from_iter(params_vec.iter()))?;
    }
    if !remainder.is_empty() {
        let mut single_stmt = tx.prepare_cached(
            "INSERT INTO nodes_fts (rowid, name, qualified_name, path) VALUES (?1, ?2, ?3, ?4)",
        )?;
        for (rowid, name, qn, path) in remainder {
            single_stmt.execute(params![rowid, name, qn, path])?;
        }
    }
    Ok(())
}

impl Store {
    /// Path to the sibling FTS5 sidecar database for this store, if file-backed.
    pub fn fts_path(&self) -> Option<PathBuf> {
        self.db_path.as_deref().map(fts_path_for_store)
    }

    /// Create an initialized in-memory FTS sidecar connection (used by
    /// [`Store::open_in_memory`]).
    pub(super) fn create_in_memory_fts(store_epoch: &str, latest_gen: i64) -> Result<FtsConn> {
        let conn = Connection::open_in_memory()?;
        Self::harden_connection(&conn)?;
        conn.execute_batch(CREATE_FTS_SIDECAR_SCHEMA)?;
        conn.pragma_update(None, "user_version", FTS_SIDECAR_SCHEMA_VERSION)?;
        conn.execute(
            "INSERT INTO fts_meta (singleton, store_epoch, generation_id) VALUES (1, ?1, ?2)",
            params![store_epoch, latest_gen],
        )?;
        Ok(FtsConn {
            conn,
            #[cfg(unix)]
            identity: None,
            read_only: false,
        })
    }

    /// Open `fts_path` strictly read-only, never creating or migrating it.
    fn open_fts_conn_read_only(&self, fts_path: &Path) -> Result<FtsConn> {
        let label = fts_path.display().to_string();
        match std::fs::metadata(fts_path) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => {
                return Err(fts_damage_error(
                    format!("the full-text index sidecar ({label}) is not a regular file"),
                    None,
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(fts_damage_error(
                    format!("the full-text index sidecar ({label}) is missing"),
                    None,
                ));
            }
            Err(err) => {
                return Err(fts_damage_error(
                    format!("the full-text index sidecar ({label}) cannot be inspected: {err}"),
                    None,
                ));
            }
        }

        let open_res = if self.immutable {
            Self::open_immutable(fts_path)
        } else {
            Connection::open_with_flags(
                fts_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .and_then(|conn| {
                Self::harden_connection(&conn)?;
                conn.busy_timeout(Self::BUSY_TIMEOUT)?;
                // Trigger first read so directory_refused_the_wal is detected here.
                match conn.query_row("PRAGMA user_version", [], |row| row.get::<_, i32>(0)) {
                    Ok(_) => Ok(conn),
                    Err(err) if Self::directory_refused_the_wal(&err) => {
                        let imm = Self::open_immutable(fts_path)?;
                        imm.busy_timeout(Self::BUSY_TIMEOUT)?;
                        Ok(imm)
                    }
                    Err(err) => Err(err),
                }
            })
        };

        let conn = open_res.map_err(|e| classify_fts_error(&label, e))?;
        Self::reject_triggers(&conn).map_err(|e| classify_fts_error(&label, e))?;

        Ok(FtsConn {
            conn,
            #[cfg(unix)]
            identity: file_dev_ino(fts_path),
            read_only: true,
        })
    }

    /// Execute a read-only operation against the FTS sidecar connection after
    /// verifying that the sidecar is present, unmodified on disk (reopening if
    /// replaced by `devmap repair --fts`), and aligned with `primary_conn`'s
    /// `(store_epoch, latest_gen)`.
    pub(super) fn with_fts_read<T>(
        &self,
        primary_conn: &Connection,
        f: impl FnOnce(&Connection, &str) -> Result<T>,
    ) -> Result<T> {
        let (expected_epoch, expected_gen) = primary_watermark(primary_conn)?;
        let mut guard = self.fts_conn.lock().map_err(|_| {
            refusal("FTS sidecar mutex poisoned — refusing to continue (fail-closed)")
        })?;

        let label = match &self.db_path {
            Some(db_path) => {
                let fts_path = fts_path_for_store(db_path);
                let label = fts_path.display().to_string();
                let needs_reopen = match guard.as_ref() {
                    None => true,
                    Some(cached) => {
                        #[cfg(unix)]
                        {
                            file_dev_ino(&fts_path) != cached.identity
                        }
                        #[cfg(not(unix))]
                        {
                            !fts_path.is_file()
                        }
                    }
                };
                if needs_reopen {
                    *guard = None;
                    // Clear reachable memo when sidecar file changed.
                    if let Ok(mut cache) = self.fts_reachable.lock() {
                        *cache = None;
                    }
                    *guard = Some(self.open_fts_conn_read_only(&fts_path)?);
                }
                label
            }
            None => {
                if guard.is_none() {
                    return Err(fts_damage_error(
                        "the in-memory full-text index sidecar is missing",
                        None,
                    ));
                }
                ":memory:".to_string()
            }
        };

        let fts_conn = &guard.as_ref().expect("fts_conn initialized above").conn;
        // Brief bounded retry only when the sidecar's epoch matches but its
        // generation lags the primary store: a concurrent writer commits
        // `devmap.sqlite` first and `devmap.fts.sqlite` immediately after, so
        // a reader landing inside that small window should wait briefly for
        // the sidecar commit instead of falsely reporting crash drift.
        let mut last_meta_err =
            validate_fts_meta(fts_conn, &label, &expected_epoch, expected_gen, false);
        if last_meta_err.is_err() && !self.immutable && self.db_path.is_some() {
            let is_lagging_same_epoch = fts_conn
                .query_row(
                    "SELECT store_epoch, generation_id FROM fts_meta WHERE singleton = 1",
                    [],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                )
                .ok()
                .is_some_and(|(ep, fg)| ep == expected_epoch && fg < expected_gen);
            if is_lagging_same_epoch {
                for delay_ms in [2u64, 5, 10, 20, 40, 80, 100] {
                    std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                    // Re-check if the sidecar file was replaced (e.g. rebuild).
                    if let Some(db_path) = &self.db_path {
                        let fts_path = fts_path_for_store(db_path);
                        #[cfg(unix)]
                        let replaced = guard
                            .as_ref()
                            .is_some_and(|c| file_dev_ino(&fts_path) != c.identity);
                        #[cfg(not(unix))]
                        let replaced = false;
                        if replaced {
                            *guard = None;
                            *guard = Some(self.open_fts_conn_read_only(&fts_path)?);
                        }
                    }
                    let fts_conn = &guard.as_ref().expect("fts_conn initialized above").conn;
                    last_meta_err =
                        validate_fts_meta(fts_conn, &label, &expected_epoch, expected_gen, false);
                    if last_meta_err.is_ok() {
                        break;
                    }
                }
            }
        }
        last_meta_err?;
        let fts_conn = &guard.as_ref().expect("fts_conn initialized above").conn;
        f(fts_conn, &label).map_err(|e| classify_fts_error(&label, e))
    }
}

/// An active read-only WAL snapshot on `devmap.fts.sqlite`, acquired BEFORE
/// `devmap.sqlite`'s read snapshot so a concurrent prune (which deletes from
/// `devmap.sqlite` first and `devmap.fts.sqlite` second) can never remove
/// `nodes_fts` rows for a generation still visible in `devmap.sqlite`.
pub(super) struct FtsReadSnapshot<'a> {
    guard: std::sync::MutexGuard<'a, Option<FtsConn>>,
    label: String,
    stored_epoch: String,
    stored_gen: i64,
    in_tx: bool,
}

impl Drop for FtsReadSnapshot<'_> {
    fn drop(&mut self) {
        if self.in_tx {
            if let Some(fts) = self.guard.as_ref() {
                let _ = fts.conn.execute_batch("ROLLBACK");
            }
            self.in_tx = false;
        }
    }
}

impl FtsReadSnapshot<'_> {
    fn conn(&self) -> &Connection {
        &self.guard.as_ref().expect("fts_conn initialized").conn
    }

    pub(super) fn is_lagging_same_epoch(&self, expected_epoch: &str, expected_gen: i64) -> bool {
        self.stored_epoch == expected_epoch && self.stored_gen < expected_gen
    }

    pub(super) fn validate_against(&self, expected_epoch: &str, expected_gen: i64) -> Result<()> {
        if self.stored_epoch != expected_epoch {
            return Err(fts_damage_error(
                format!(
                    "the full-text index sidecar ({}) belongs to a different store \
                     (sidecar epoch {}, store epoch {expected_epoch})",
                    self.label, self.stored_epoch
                ),
                None,
            ));
        }
        if self.stored_gen < expected_gen {
            return Err(fts_damage_error(
                format!(
                    "the full-text index sidecar ({}) is out of sync with the primary store \
                     (sidecar generation {}, store generation {expected_gen})",
                    self.label, self.stored_gen
                ),
                None,
            ));
        }
        Ok(())
    }

    /// Query `nodes_fts` in the pinned sidecar snapshot for `(rowid, bm25_score)`
    /// matching `match_query`, ordered by `bm25(nodes_fts), rowid`.
    pub(super) fn match_ranked(&self, match_query: &str) -> Result<Vec<(i64, f64)>> {
        let fts_conn = self.conn();
        let res = (|| {
            let mut stmt = fts_conn.prepare_cached(
                "SELECT rowid, bm25(nodes_fts)
                   FROM nodes_fts
                  WHERE nodes_fts MATCH ?1
                  ORDER BY bm25(nodes_fts), rowid",
            )?;
            let rows = stmt.query_map(params![match_query], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?))
            })?;
            rows.collect::<Result<Vec<_>>>()
        })();
        res.map_err(|e| classify_fts_error(&self.label, e))
    }

    /// Query `nodes_fts` in the pinned sidecar snapshot for
    /// `(rowid, name, qualified_name, path)` matching `match_query`, ordered by `rowid`.
    pub(super) fn match_tuples(
        &self,
        match_query: &str,
    ) -> Result<Vec<(i64, String, String, String)>> {
        let fts_conn = self.conn();
        let res = (|| {
            let mut stmt = fts_conn.prepare_cached(
                "SELECT rowid, name, qualified_name, path
                   FROM nodes_fts
                  WHERE nodes_fts MATCH ?1
                  ORDER BY rowid",
            )?;
            let rows = stmt.query_map(params![match_query], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?;
            rows.collect::<Result<Vec<_>>>()
        })();
        res.map_err(|e| classify_fts_error(&self.label, e))
    }

    /// Check whether at least one symbol row of `generation` is present in the
    /// pinned `nodes_fts` snapshot.
    pub(super) fn has_any_for_generation(
        &self,
        primary_conn: &Connection,
        generation: u32,
    ) -> Result<bool> {
        let payload_ids: Vec<i64> = {
            let mut stmt = primary_conn.prepare_cached(
                "SELECT DISTINCT r.payload_id
                   FROM generations g
                   JOIN file_rows r
                     ON g.id >= r.valid_from AND (r.valid_to IS NULL OR g.id < r.valid_to)
                   JOIN payload_nodes n ON n.payload_id = r.payload_id
                  WHERE g.id = ?1",
            )?;
            let rows = stmt.query_map(params![generation], |row| row.get(0))?;
            rows.collect::<Result<Vec<_>>>()?
        };
        if payload_ids.is_empty() {
            return Ok(true);
        }
        let fts_conn = self.conn();
        let res = (|| {
            let mut stmt = fts_conn.prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM nodes_fts WHERE rowid >= ?1 AND rowid < ?2)",
            )?;
            for payload_id in payload_ids {
                let low = payload_id << NODE_ORD_BITS;
                let high = low + i64::from(MAX_NODES_PER_PAYLOAD);
                let found: bool = stmt.query_row(params![low, high], |row| {
                    row.get::<_, i64>(0).map(|v| v != 0)
                })?;
                if found {
                    return Ok(true);
                }
            }
            Ok(false)
        })();
        res.map_err(|e| classify_fts_error(&self.label, e))
    }
}

impl Store {
    /// Pin a read-only WAL snapshot on `devmap.fts.sqlite` by starting a
    /// `BEGIN DEFERRED` read transaction and reading `PRAGMA user_version` and
    /// `fts_meta`. Must be called BEFORE acquiring `devmap.sqlite`'s read
    /// snapshot so concurrent prunes cannot delete FTS rows visible to the
    /// primary snapshot.
    pub(super) fn pin_fts_snapshot(&self) -> Result<FtsReadSnapshot<'_>> {
        let mut guard = self.fts_conn.lock().map_err(|_| {
            refusal("FTS sidecar mutex poisoned — refusing to continue (fail-closed)")
        })?;

        let label = match &self.db_path {
            Some(db_path) => {
                let fts_path = fts_path_for_store(db_path);
                let label = fts_path.display().to_string();
                let needs_reopen = match guard.as_ref() {
                    None => true,
                    Some(cached) => {
                        #[cfg(unix)]
                        {
                            file_dev_ino(&fts_path) != cached.identity
                        }
                        #[cfg(not(unix))]
                        {
                            !fts_path.is_file()
                        }
                    }
                };
                if needs_reopen {
                    *guard = None;
                    if let Ok(mut cache) = self.fts_reachable.lock() {
                        *cache = None;
                    }
                    *guard = Some(self.open_fts_conn_read_only(&fts_path)?);
                }
                label
            }
            None => {
                if guard.is_none() {
                    return Err(fts_damage_error(
                        "the in-memory full-text index sidecar is missing",
                        None,
                    ));
                }
                ":memory:".to_string()
            }
        };

        let begin_res = guard
            .as_ref()
            .expect("fts_conn initialized above")
            .conn
            .execute_batch("BEGIN DEFERRED")
            .map_err(|e| classify_fts_error(&label, e));
        begin_res?;

        let mut snap = FtsReadSnapshot {
            guard,
            label,
            stored_epoch: String::new(),
            stored_gen: 0,
            in_tx: true,
        };

        let (stored_epoch, stored_gen) = {
            let fts_conn = snap.conn();
            let version: i32 = fts_conn
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .map_err(|e| classify_fts_error(&snap.label, e))?;
            if version != FTS_SIDECAR_SCHEMA_VERSION {
                return Err(fts_damage_error(
                    format!(
                        "the full-text index sidecar ({}) has schema version {version} \
                         (expected {FTS_SIDECAR_SCHEMA_VERSION})",
                        snap.label
                    ),
                    None,
                ));
            }
            let meta: Option<(String, i64)> = fts_conn
                .query_row(
                    "SELECT store_epoch, generation_id FROM fts_meta WHERE singleton = 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|e| classify_fts_error(&snap.label, e))?;
            let Some((stored_epoch, stored_gen)) = meta else {
                return Err(fts_damage_error(
                    format!(
                        "the full-text index sidecar ({}) is missing its metadata watermark",
                        snap.label
                    ),
                    None,
                ));
            };
            (stored_epoch, stored_gen)
        };

        snap.stored_epoch = stored_epoch;
        snap.stored_gen = stored_gen;
        Ok(snap)
    }

    /// Strictly read-only health check of `devmap.fts.sqlite` for `status`,
    /// `build`, and `doctor`.
    /// Check the health of the sibling FTS5 sidecar against the latest
    /// generation (read-only). Returns `Ok(None)` when healthy (or when there
    /// are no indexed nodes yet), or `Ok(Some(reason))` when missing, corrupt,
    /// or out of sync.
    pub fn fts_health(&self) -> Result<Option<String>> {
        let conn = super::lock_conn(&self.conn)?;
        let Some(generation) = conn
            .query_row("SELECT MAX(id) FROM generations", [], |r| {
                r.get::<_, Option<u32>>(0)
            })
            .optional()?
            .flatten()
        else {
            return Ok(None);
        };
        let node_count: usize = conn.query_row(
            "SELECT COUNT(*) FROM generation_nodes WHERE generation_id = ?1",
            params![generation],
            |r| r.get::<_, i64>(0),
        )? as usize;
        self.check_fts_health_locked(&conn, generation, node_count, true)
    }

    pub(super) fn check_fts_health_locked(
        &self,
        snapshot: &Connection,
        generation: u32,
        node_count: usize,
        whole: bool,
    ) -> Result<Option<String>> {
        if node_count == 0 {
            return Ok(None);
        }

        // Probe one symbol of the generation from `payload_nodes` in the primary
        // store first: if the primary store itself is corrupt, refuse immediately
        // instead of attributing the fault solely to the FTS sidecar.
        let probe: Option<String> = snapshot
            .query_row(
                "SELECT n.name
                   FROM generations g
                   JOIN file_rows r
                     ON g.id >= r.valid_from AND (r.valid_to IS NULL OR g.id < r.valid_to)
                   JOIN payload_nodes n ON n.payload_id = r.payload_id
                  WHERE g.id = ?1
                  ORDER BY n.payload_id, n.ord_in_file LIMIT 1",
                params![generation],
                |row| row.get(0),
            )
            .optional()?;

        // Check sidecar B-tree integrity before querying FTS5 virtual tables.
        let quick_check = self.with_fts_read(snapshot, |fts_conn, label| {
            let mut stmt = fts_conn.prepare("PRAGMA quick_check")?;
            let results: Vec<String> = stmt
                .query_map([], |row| row.get(0))?
                .collect::<Result<Vec<_>>>()?;
            if results.len() == 1 && results[0].eq_ignore_ascii_case("ok") {
                Ok(None)
            } else {
                Ok(Some(fts_damage_reason(&format!(
                    "the full-text index sidecar ({label}) failed integrity check: {}",
                    results.join("; ")
                ))))
            }
        });
        match quick_check {
            Ok(Some(reason)) => return Ok(Some(reason)),
            Ok(None) => {}
            Err(err) if Self::sqlite_error_is_full_text_damage(&err) => {
                return Ok(Some(err.to_string()));
            }
            Err(err) => return Err(err),
        }

        // Probe one symbol of the generation through MATCH to catch FTS5
        // internal segment/structure corruption (which passes B-tree quick_check
        // because the corrupted blob is stored inside a valid B-tree cell).
        let gen_payloads: HashMap<i64, usize> = {
            let mut stmt = snapshot.prepare_cached(
                "SELECT r.payload_id, COUNT(*)
                   FROM generations g
                   JOIN file_rows r
                     ON g.id >= r.valid_from AND (r.valid_to IS NULL OR g.id < r.valid_to)
                   JOIN payload_nodes n ON n.payload_id = r.payload_id
                  WHERE g.id = ?1
                  GROUP BY r.payload_id",
            )?;
            let rows = stmt.query_map(params![generation], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)? as usize))
            })?;
            let mut map = HashMap::new();
            for row in rows {
                let (pid, cnt) = row?;
                map.insert(pid, cnt);
            }
            map
        };

        let probe_hits = match &probe {
            Some(name) => {
                let match_query = fts_match_query(name)?;
                match self.with_fts_read(snapshot, |fts_conn, _label| {
                    let mut stmt = fts_conn
                        .prepare_cached("SELECT rowid FROM nodes_fts WHERE nodes_fts MATCH ?1")?;
                    let rows = stmt.query_map(params![match_query], |row| row.get::<_, i64>(0))?;
                    let mut hits = 0usize;
                    for row in rows {
                        let rowid = row?;
                        let pid = rowid >> NODE_ORD_BITS;
                        if gen_payloads.contains_key(&pid) {
                            hits += 1;
                        }
                    }
                    Ok(hits)
                }) {
                    Ok(hits) => Some(hits),
                    Err(err) if Self::sqlite_error_is_full_text_damage(&err) => {
                        return Ok(Some(err.to_string()));
                    }
                    Err(err) => return Err(err),
                }
            }
            None => None,
        };

        if !whole {
            return match (&probe, probe_hits) {
                (Some(name), Some(0)) => Ok(Some(fts_damage_reason(&format!(
                    "the full-text index holds generation {generation}'s rows but finds none \
                     of them: a search for its symbol {name:?} matched nothing"
                )))),
                _ => Ok(None),
            };
        }

        let memo = self
            .fts_reachable
            .lock()
            .ok()
            .and_then(|cache| *cache)
            .filter(|(cached, _)| *cached == generation)
            .map(|(_, reachable)| reachable);

        let reachable = match memo {
            Some(reachable) => reachable,
            None => {
                let counted = self.with_fts_read(snapshot, |fts_conn, _label| {
                    let mut stmt = fts_conn.prepare(
                        "SELECT (rowid >> 24) AS pid, COUNT(*) FROM nodes_fts GROUP BY (rowid >> 24)",
                    )?;
                    let rows = stmt.query_map([], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)? as usize))
                    })?;
                    let mut reachable = 0usize;
                    for row in rows {
                        let (pid, cnt) = row?;
                        if let Some(&expected) = gen_payloads.get(&pid) {
                            reachable += cnt.min(expected);
                        }
                    }
                    Ok(reachable)
                });
                let reachable = match counted {
                    Ok(count) => count,
                    Err(err) if Self::sqlite_error_is_full_text_damage(&err) => {
                        return Ok(Some(err.to_string()));
                    }
                    Err(err) => return Err(err),
                };
                if let Ok(mut cache) = self.fts_reachable.lock() {
                    *cache = Some((generation, reachable));
                }
                reachable
            }
        };

        if reachable < node_count {
            return Ok(Some(fts_damage_reason(&format!(
                "the full-text index reaches {reachable} of {node_count} symbols of \
                 generation {generation}, so searches answer with a subset and report it \
                 as the whole"
            ))));
        }
        if let (Some(name), Some(0)) = (&probe, probe_hits) {
            return Ok(Some(fts_damage_reason(&format!(
                "the full-text index holds generation {generation}'s rows but finds none \
                 of them: a search for its symbol {name:?} matched nothing"
            ))));
        }
        Ok(None)
    }

    /// Unlink any existing `devmap.fts.sqlite` (and its WAL/SHM/journal
    /// sidecars), create a clean FTS sidecar, and repopulate it from
    /// `payload_nodes` in `primary_conn` without modifying `primary_conn`.
    pub(super) fn rebuild_fts_from_primary_locked(&self, primary_conn: &Connection) -> Result<()> {
        let (store_epoch, latest_gen) = primary_watermark(primary_conn)?;
        let rows: Vec<(i64, String, String, String)> = {
            let mut stmt = primary_conn.prepare(
                "SELECT n.payload_id, n.ord_in_file, n.name, n.qualified_name, p.path
                   FROM payload_nodes n
                   JOIN file_payloads fp ON fp.payload_id = n.payload_id
                   JOIN paths p ON p.id = fp.file_id
                  ORDER BY n.payload_id, n.ord_in_file",
            )?;
            let mapped = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, u32>(1)? as usize,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })?;
            let mut collected = Vec::new();
            for item in mapped {
                let (payload_id, ord, name, qn, path) = item?;
                let fts_rowid = Self::fts_rowid(payload_id, ord)?;
                collected.push((fts_rowid, name, qn, path));
            }
            collected
        };

        let mut guard = self.fts_conn.lock().map_err(|_| {
            refusal("FTS sidecar mutex poisoned — refusing to continue (fail-closed)")
        })?;
        // Drop any open handle to the old (possibly damaged) sidecar before unlinking.
        *guard = None;

        if let Some(db_path) = &self.db_path {
            let fts_path = fts_path_for_store(db_path);
            remove_fts_sidecar_files(&fts_path).map_err(|err| {
                refusal(format!(
                    "could not remove old FTS sidecar {}: {err}",
                    fts_path.display()
                ))
            })?;
            let mut conn = Connection::open(&fts_path)?;
            configure_fts_write_conn(&conn)?;
            conn.execute_batch(CREATE_FTS_SIDECAR_SCHEMA)?;
            conn.pragma_update(None, "user_version", FTS_SIDECAR_SCHEMA_VERSION)?;
            let tx = conn.transaction()?;
            insert_fts_rows_batch(&tx, &rows)?;
            tx.execute(
                "INSERT INTO fts_meta (singleton, store_epoch, generation_id)
                 VALUES (1, ?1, ?2)
                 ON CONFLICT (singleton) DO UPDATE SET
                   store_epoch = excluded.store_epoch,
                   generation_id = excluded.generation_id",
                params![store_epoch, latest_gen],
            )?;
            tx.commit()?;
            if !self.read_only {
                let identity = file_dev_ino(&fts_path);
                *guard = Some(FtsConn {
                    conn,
                    #[cfg(unix)]
                    identity,
                    read_only: false,
                });
            }
        } else {
            let mut conn = Connection::open_in_memory()?;
            Self::harden_connection(&conn)?;
            conn.execute_batch(CREATE_FTS_SIDECAR_SCHEMA)?;
            conn.pragma_update(None, "user_version", FTS_SIDECAR_SCHEMA_VERSION)?;
            let tx = conn.transaction()?;
            insert_fts_rows_batch(&tx, &rows)?;
            tx.execute(
                "INSERT INTO fts_meta (singleton, store_epoch, generation_id) VALUES (1, ?1, ?2)",
                params![store_epoch, latest_gen],
            )?;
            tx.commit()?;
            *guard = Some(FtsConn {
                conn,
                #[cfg(unix)]
                identity: None,
                read_only: false,
            });
        }

        if let Ok(mut cache) = self.fts_reachable.lock() {
            *cache = None;
        }
        Ok(())
    }

    /// Populate a fresh or just-migrated `devmap.fts.sqlite` from an open
    /// primary connection during `Store::open`.
    pub(super) fn populate_fts_sidecar_for_path(
        db_path: &Path,
        primary_conn: &Connection,
    ) -> Result<FtsConn> {
        let (store_epoch, latest_gen) = primary_watermark(primary_conn)?;
        let rows: Vec<(i64, String, String, String)> = {
            let mut stmt = primary_conn.prepare(
                "SELECT n.payload_id, n.ord_in_file, n.name, n.qualified_name, p.path
                   FROM payload_nodes n
                   JOIN file_payloads fp ON fp.payload_id = n.payload_id
                   JOIN paths p ON p.id = fp.file_id
                  ORDER BY n.payload_id, n.ord_in_file",
            )?;
            let mapped = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, u32>(1)? as usize,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })?;
            let mut collected = Vec::new();
            for item in mapped {
                let (payload_id, ord, name, qn, path) = item?;
                let fts_rowid = Self::fts_rowid(payload_id, ord)?;
                collected.push((fts_rowid, name, qn, path));
            }
            collected
        };

        let fts_path = fts_path_for_store(db_path);
        remove_fts_sidecar_files(&fts_path).map_err(|err| {
            refusal(format!(
                "could not clear stale FTS sidecar {}: {err}",
                fts_path.display()
            ))
        })?;
        let mut conn = Connection::open(&fts_path)?;
        configure_fts_write_conn(&conn)?;
        conn.execute_batch(CREATE_FTS_SIDECAR_SCHEMA)?;
        conn.pragma_update(None, "user_version", FTS_SIDECAR_SCHEMA_VERSION)?;
        let tx = conn.transaction()?;
        insert_fts_rows_batch(&tx, &rows)?;
        tx.execute(
            "INSERT INTO fts_meta (singleton, store_epoch, generation_id)
             VALUES (1, ?1, ?2)
             ON CONFLICT (singleton) DO UPDATE SET
               store_epoch = excluded.store_epoch,
               generation_id = excluded.generation_id",
            params![store_epoch, latest_gen],
        )?;
        tx.commit()?;
        Ok(FtsConn {
            conn,
            #[cfg(unix)]
            identity: file_dev_ino(&fts_path),
            read_only: false,
        })
    }

    /// Synchronize `devmap.fts.sqlite` immediately after `devmap.sqlite` has
    /// committed generation `gen_id` under the writer lock.
    ///
    /// If the sidecar is present, readable, and aligned with `(store_epoch,
    /// prev_gen)`, applies only the incremental deletes and inserts and advances
    /// `fts_meta.generation_id` to `gen_id`. Otherwise reconciles by rebuilding
    /// the sidecar cleanly from `devmap.sqlite`.
    #[cfg(feature = "parse")]
    pub(super) fn sync_fts_after_generation_locked(
        &self,
        primary_conn: &Connection,
        store_epoch: &str,
        prev_gen: Option<u32>,
        gen_id: u32,
        deleted_payloads: &[i64],
        inserted_rows: &[(i64, String, String, String)],
    ) -> Result<()> {
        let expected_prev = i64::from(prev_gen.unwrap_or(0));

        let incremental_ok = (|| -> Result<bool> {
            let mut guard = self.fts_conn.lock().map_err(|_| {
                refusal("FTS sidecar mutex poisoned — refusing to continue (fail-closed)")
            })?;
            if let Some(db_path) = &self.db_path {
                let fts_path = fts_path_for_store(db_path);
                if !fts_path.is_file() {
                    return Ok(false);
                }
                let needs_open = match guard.as_ref() {
                    None => true,
                    Some(cached) if cached.read_only => true,
                    Some(cached) => {
                        #[cfg(unix)]
                        {
                            file_dev_ino(&fts_path) != cached.identity
                        }
                        #[cfg(not(unix))]
                        {
                            false
                        }
                    }
                };
                if needs_open {
                    *guard = None;
                    let Ok(conn) = Connection::open(&fts_path) else {
                        return Ok(false);
                    };
                    if configure_fts_write_conn(&conn).is_err() {
                        return Ok(false);
                    }
                    *guard = Some(FtsConn {
                        conn,
                        #[cfg(unix)]
                        identity: file_dev_ino(&fts_path),
                        read_only: false,
                    });
                }
            } else if guard.is_none() {
                return Ok(false);
            }

            let fts_conn = &mut guard.as_mut().expect("fts_conn present").conn;
            if validate_fts_meta(
                fts_conn,
                "devmap.fts.sqlite",
                store_epoch,
                expected_prev,
                true,
            )
            .is_err()
            {
                return Ok(false);
            }
            let tx = fts_conn.transaction()?;
            if !deleted_payloads.is_empty() {
                let mut del_stmt =
                    tx.prepare_cached("DELETE FROM nodes_fts WHERE rowid >= ?1 AND rowid < ?2")?;
                let mut seen = std::collections::HashSet::new();
                for &payload_id in deleted_payloads {
                    if seen.insert(payload_id) {
                        let low = payload_id << NODE_ORD_BITS;
                        let high = low + i64::from(MAX_NODES_PER_PAYLOAD);
                        del_stmt.execute(params![low, high])?;
                    }
                }
            }
            if !inserted_rows.is_empty() {
                insert_fts_rows_batch(&tx, inserted_rows)?;
            }
            tx.execute(
                "UPDATE fts_meta SET generation_id = ?1 WHERE singleton = 1",
                params![i64::from(gen_id)],
            )?;
            tx.commit()?;
            Ok(true)
        })();

        match incremental_ok {
            Ok(true) => {}
            Ok(false) | Err(_) => {
                // Reconcile missing/stale/mismatched sidecar from primary store.
                self.rebuild_fts_from_primary_locked(primary_conn)?;
            }
        }
        if let Ok(mut cache) = self.fts_reachable.lock() {
            *cache = None;
        }
        Ok(())
    }

    /// Delete FTS entries for payloads retired by `prune_generations` and
    /// optimize the FTS5 segments if any rows were removed.
    pub(super) fn delete_fts_payloads_locked(
        &self,
        primary_conn: &Connection,
        payload_ids: &[i64],
    ) -> Result<usize> {
        if payload_ids.is_empty() {
            return Ok(0);
        }
        let (store_epoch, latest_gen) = primary_watermark(primary_conn)?;
        let mut guard = self.fts_conn.lock().map_err(|_| {
            refusal("FTS sidecar mutex poisoned — refusing to continue (fail-closed)")
        })?;
        if let Some(db_path) = &self.db_path {
            let fts_path = fts_path_for_store(db_path);
            if !fts_path.is_file() {
                return Ok(0);
            }
            let needs_open = match guard.as_ref() {
                None => true,
                Some(cached) if cached.read_only => true,
                Some(cached) => {
                    #[cfg(unix)]
                    {
                        file_dev_ino(&fts_path) != cached.identity
                    }
                    #[cfg(not(unix))]
                    {
                        false
                    }
                }
            };
            if needs_open {
                *guard = None;
                let conn = Connection::open(&fts_path)?;
                configure_fts_write_conn(&conn)?;
                *guard = Some(FtsConn {
                    conn,
                    #[cfg(unix)]
                    identity: file_dev_ino(&fts_path),
                    read_only: false,
                });
            }
        }
        let Some(fts_entry) = guard.as_mut() else {
            return Ok(0);
        };
        if validate_fts_meta(
            &fts_entry.conn,
            "devmap.fts.sqlite",
            &store_epoch,
            latest_gen,
            true,
        )
        .is_err()
        {
            // Sidecar is already stale or mismatched; leave reconciliation to
            // repair_fts or next build rather than mutating a mismatched file.
            return Ok(0);
        }
        let tx = fts_entry.conn.transaction()?;
        let mut removed = 0usize;
        {
            let mut del_stmt =
                tx.prepare_cached("DELETE FROM nodes_fts WHERE rowid >= ?1 AND rowid < ?2")?;
            for &payload_id in payload_ids {
                let low = payload_id << NODE_ORD_BITS;
                let high = low + i64::from(MAX_NODES_PER_PAYLOAD);
                removed += del_stmt.execute(params![low, high])?;
            }
        }
        if removed > 0 {
            tx.execute("INSERT INTO nodes_fts(nodes_fts) VALUES('optimize')", [])?;
        }
        tx.commit()?;
        Ok(removed)
    }

    /// Checkpoint the FTS sidecar's WAL if it is present and writable.
    pub(super) fn checkpoint_fts_wal(&self) {
        let Ok(guard) = self.fts_conn.lock() else {
            return;
        };
        if let Some(entry) = guard.as_ref() {
            if !entry.read_only {
                let _ = entry
                    .conn
                    .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
            }
        }
    }

    /// Switch a writable promoted FTS sidecar (e.g. materialized from an
    /// immutable `base.fts.sqlite` snapshot) into WAL journal mode.
    pub fn enable_wal_on_fts_sidecar(fts_path: &Path) -> Result<()> {
        let conn = Connection::open(fts_path)?;
        conn.execute_batch("PRAGMA trusted_schema = OFF;")?;
        let _: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
        conn.close().map_err(|(_, e)| e)?;
        Ok(())
    }
}
