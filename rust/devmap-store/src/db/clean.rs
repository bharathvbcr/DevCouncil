//! Taking out of a store what an earlier extractor put into it.
//!
//! An extraction rule that withholds more only reaches what is extracted after
//! it. The generations kept from before hold the text as it was, the shared
//! dictionaries hold it for as long as nobody sweeps them, the full-text
//! indexes hold its words until their segments are merged, and the file holds
//! its bytes in every page that was freed and not used again. So a store
//! written across such a change is cleaned once: everything but the latest
//! generation goes, the dictionaries are swept, the indexes merged, and the
//! file is rewritten without its free space.
//!
//! Whether that has happened is a property of the file, not of the run that
//! noticed the change: a copy made for a new worktree and an unpacked archive
//! bring their past with them. It is kept in SQLite's `application_id`, which
//! this store used for nothing and every reader ignores, so it needs no schema
//! number of its own.

use super::{lock_conn, Store};
use rusqlite::{Connection, Result};
use std::path::Path;

/// The first extraction number that stores no text a later rule withholds.
/// Raise it together with `EXTRACTION_SCHEMA_VERSION` when a rule withholds
/// more than the one before.
const CLEAN_SINCE_EXTRACTION: i32 = 155;

impl Store {
    const BEING_READ: &str = "another process is reading the store";

    /// Stamp a store as holding nothing written before
    /// [`CLEAN_SINCE_EXTRACTION`].
    pub(super) fn stamp_clean(conn: &Connection) -> Result<()> {
        conn.pragma_update(None, "application_id", CLEAN_SINCE_EXTRACTION)
    }

    fn is_stamped_clean(conn: &Connection) -> Result<bool> {
        let stamp: i32 = conn.query_row("PRAGMA application_id", [], |row| row.get(0))?;
        Ok(stamp >= CLEAN_SINCE_EXTRACTION)
    }

    /// Whether this store may still hold text that an earlier extractor stored
    /// and the current one withholds.
    ///
    /// The stamp alone would vouch for a store that an earlier version wrote to
    /// after it was cleaned, so the payloads are asked too.
    pub fn may_hold_older_text(&self) -> Result<bool> {
        let conn = lock_conn(&self.conn)?;
        Ok(!Self::is_stamped_clean(&conn)?
            || Self::holds_payloads_of_an_older_extractor(&conn, false)?)
    }

    /// Take out what earlier extractors stored, or say why that has to wait.
    ///
    /// The caller holds the writer lock. The store is stamped clean after the
    /// last step and not before, so a run that stops partway is repeated by
    /// the next build.
    pub fn take_out_older_text(&self) -> Result<Option<String>> {
        {
            let conn = lock_conn(&self.conn)?;
            if Self::holds_payloads_of_an_older_extractor(&conn, true)? {
                return Ok(Some(
                    "the latest index was made by an earlier extractor".to_string(),
                ));
            }
            let size: i64 = conn.query_row(
                "SELECT page_count * page_size FROM pragma_page_count, pragma_page_size",
                [],
                |row| row.get(0),
            )?;
            let need = crate::disk_space::rewrite_needs(size.unsigned_abs());
            let free = self
                .db_path
                .as_deref()
                .and_then(Path::parent)
                .and_then(crate::disk_space::free_bytes);
            if let Some(free) = free.filter(|free| *free < need) {
                return Ok(Some(format!(
                    "rewriting the store asks for {} MiB of free space on its disk; {} MiB are free",
                    need.div_ceil(1 << 20),
                    free >> 20
                )));
            }
            // Asked before the rewrite too, which would be for nothing.
            if Self::truncate_wal(&conn, Self::CHECKPOINT_BUSY_TIMEOUT)?.0 != 0 {
                return Ok(Some(Self::BEING_READ.to_string()));
            }
        }
        self.prune_generations(1, &[], true)?;
        self.prune_extraction_cache()?;
        let conn = lock_conn(&self.conn)?;
        // Declarations and verdicts read out of other commits, by whichever
        // extractor ran then. Both are recomputed when they are next asked for.
        conn.execute_batch(
            "DELETE FROM breaking_file_decl_cache; DELETE FROM breaking_range_verdict_cache;",
        )?;
        conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        conn.execute_batch("VACUUM")?;
        // Until the log is folded in, the file on disk is still the old one.
        if Self::truncate_wal(&conn, Self::CHECKPOINT_BUSY_TIMEOUT)?.0 != 0 {
            return Ok(Some(Self::BEING_READ.to_string()));
        }
        #[cfg(feature = "parse")]
        if let Some(dir) = self.db_path.as_deref().and_then(Path::parent) {
            super::sweep_orphaned_build_temps(dir);
        }
        Self::stamp_clean(&conn)?;
        Ok(None)
    }

    /// Whether a stored file, or with `latest_only` one of the latest
    /// generation, was extracted before [`CLEAN_SINCE_EXTRACTION`]. An identity
    /// that names no number is older.
    fn holds_payloads_of_an_older_extractor(conn: &Connection, latest_only: bool) -> Result<bool> {
        let mut identities = conn.prepare(if latest_only {
            "SELECT DISTINCT p.analyzer_version FROM file_rows r
               JOIN file_payloads p ON p.payload_id = r.payload_id
              WHERE r.valid_to IS NULL"
        } else {
            "SELECT DISTINCT analyzer_version FROM file_payloads"
        })?;
        let mut rows = identities.query([])?;
        while let Some(row) = rows.next()? {
            let number = row.get::<_, Option<String>>(0)?.and_then(|identity| {
                let identity = identity
                    .strip_suffix(crate::strip::STRIPPED)
                    .unwrap_or(&identity);
                let (_, number) = identity.rsplit_once(":extract-v")?;
                number.parse::<i32>().ok()
            });
            if number.is_none_or(|number| number < CLEAN_SINCE_EXTRACTION) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
