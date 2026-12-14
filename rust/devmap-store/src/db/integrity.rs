//! Recognising a store file whose pages are damaged.
//!
//! Damage inside the full-text index's shadow tables made every remedy the
//! store named fail with the same "database disk image is malformed", while a
//! plain `build` compared hashes, found nothing changed and exited 0 over a
//! store whose search errored. The store now reports it (`status`, through
//! [`Store::search_index_damage`]) and `build` refuses to write to it. Setting a
//! damaged file aside and building again was tried and parked: see
//! `docs/devmap/design/auto-quarantine-parked.md`.

use super::{FtsDamage, Store};

impl Store {
    /// Whether `error`, or anything it wraps, is SQLite's `SQLITE_CORRUPT`.
    ///
    /// By error *code*, never by message: `fts_failure` and `refusal` re-wrap
    /// an error into text, and a substring match on that text would call a
    /// refusal that merely quotes the words "database disk image is malformed"
    /// a damaged file. `SQLITE_NOTADB` is deliberately not included: a file
    /// that is not a database at all may be a file the caller pointed `--db`
    /// at by mistake, and calling that damage is not this function's call.
    pub fn is_database_corrupt(error: &anyhow::Error) -> bool {
        error.chain().any(|cause| {
            cause
                .downcast_ref::<rusqlite::Error>()
                .is_some_and(Self::sqlite_error_is_corrupt)
        })
    }

    /// Whether the damage is confined to the full-text index: the error is the
    /// re-worded read of `nodes_fts` (see [`FtsDamage`]). A store with this
    /// damage still answers every question that does not read the index, so a
    /// caller must not treat the whole file as lost.
    pub fn is_full_text_damage(error: &anyhow::Error) -> bool {
        error.chain().any(|cause| {
            cause
                .downcast_ref::<rusqlite::Error>()
                .is_some_and(Self::sqlite_error_is_full_text_damage)
        })
    }

    /// [`Self::is_full_text_damage`] for an error not yet wrapped, such as the
    /// one a failed search returns.
    pub fn sqlite_error_is_full_text_damage(error: &rusqlite::Error) -> bool {
        matches!(
            error,
            rusqlite::Error::ToSqlConversionFailure(inner)
                if inner.downcast_ref::<FtsDamage>().is_some()
        )
    }

    /// The five FTS5 shadow tables backing `ask_fts` (schema v32), the BM25
    /// seeding index. Checked and rebuilt alongside `devmap.fts.sqlite` when present.
    pub(super) const ASK_FTS_SHADOW_TABLES: [&str; 5] = [
        "ask_fts_data",
        "ask_fts_idx",
        "ask_fts_content",
        "ask_fts_docsize",
        "ask_fts_config",
    ];

    /// Whether `conn`'s schema has the `ask_fts` index (schema v32 and later).
    pub(super) fn has_ask_fts(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
        use rusqlite::OptionalExtension;
        Ok(conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'ask_fts'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .is_some())
    }

    /// Deep, read-only integrity check of the in-primary `ask_fts` index and its
    /// five shadow tables when the schema has them (`nodes_fts` lives in the
    /// sibling `devmap.fts.sqlite` sidecar and is verified by `db/fts.rs`).
    ///
    /// Returns `Ok(None)` when healthy, `Ok(Some(detail))` when FTS5 corruption
    /// is detected (B-tree / overflow page damage, unreadable `ask_fts_config`,
    /// or corrupt non-structure `ask_fts_data` segment blocks), and `Err(e)`
    /// for non-corruption SQLite errors (such as `SQLITE_BUSY` or `SQLITE_IOERR`).
    pub(super) fn check_full_text_index_integrity(
        conn: &rusqlite::Connection,
    ) -> rusqlite::Result<Option<String>> {
        use rusqlite::OptionalExtension;

        let is_corrupt = |error: &rusqlite::Error| {
            error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseCorrupt)
        };

        let has_ask_fts = Self::has_ask_fts(conn)?;
        if !has_ask_fts {
            return Ok(None);
        }

        // 1. Construct the virtual table (reads `ask_fts_config`) and scan its
        //    row count.
        match conn.query_row("SELECT COUNT(*) FROM ask_fts", [], |row| {
            row.get::<_, i64>(0)
        }) {
            Ok(_) => {}
            Err(error) if is_corrupt(&error) => {
                return Ok(Some(format!("`ask_fts` could not be read: {error}")));
            }
            Err(error) => return Err(error),
        }

        // 2. Verify B-tree structure, cell payloads, and overflow pages on each
        //    present shadow table using SQLite's targeted per-table integrity check.
        for table in Self::ASK_FTS_SHADOW_TABLES {
            let present = conn
                .query_row(
                    "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    [table],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?;
            if present.is_none() {
                continue;
            }
            let check = (|| -> rusqlite::Result<Option<String>> {
                let mut stmt = conn.prepare(&format!("PRAGMA integrity_check(\"{table}\")"))?;
                let mut rows = stmt.query([])?;
                while let Some(row) = rows.next()? {
                    let message: String = row.get(0)?;
                    if !message.eq_ignore_ascii_case("ok") {
                        return Ok(Some(format!("`{table}` failed integrity check: {message}")));
                    }
                }
                Ok(None)
            })();
            match check {
                Ok(Some(detail)) => return Ok(Some(detail)),
                Ok(None) => {}
                Err(error) if is_corrupt(&error) => {
                    return Ok(Some(format!("`{table}` could not be read: {error}")));
                }
                Err(error) => return Err(error),
            }
        }

        // 3. Walk every FTS5 inverted-index segment block in `ask_fts` via a
        //    temporary `fts5vocab` virtual table.
        struct TempVocabGuard<'a>(&'a rusqlite::Connection);
        impl Drop for TempVocabGuard<'_> {
            fn drop(&mut self) {
                let _ = self
                    .0
                    .execute_batch("DROP TABLE IF EXISTS temp._devmap_fts5_probe");
            }
        }
        let _vocab_guard = TempVocabGuard(conn);
        let vocab_probe = (|| -> rusqlite::Result<()> {
            conn.execute_batch("DROP TABLE IF EXISTS temp._devmap_fts5_probe")?;
            conn.execute_batch(
                "CREATE VIRTUAL TABLE temp._devmap_fts5_probe \
                 USING fts5vocab(main, ask_fts, row)",
            )?;
            let _: i64 =
                conn.query_row("SELECT COUNT(*) FROM temp._devmap_fts5_probe", [], |row| {
                    row.get(0)
                })?;
            Ok(())
        })();
        match vocab_probe {
            Ok(()) => {}
            Err(error) if is_corrupt(&error) => {
                return Ok(Some(format!(
                    "`ask_fts` segment blocks could not be read: {error}"
                )));
            }
            Err(error) => return Err(error),
        }
        Ok(None)
    }

    /// Whether reading the in-primary `ask_fts` index ALONE fails with
    /// `SQLITE_CORRUPT` or fails targeted per-table / segment-block integrity
    /// verification.
    pub(super) fn full_text_index_unreadable(conn: &rusqlite::Connection) -> bool {
        matches!(Self::check_full_text_index_integrity(conn), Ok(Some(_)))
    }

    /// The verdict on a corrupt error from a statement that reads `ask_fts`
    /// among other tables: index damage (typed, with the repair) only if the
    /// index alone cannot be read, otherwise the error unchanged, which is
    /// damage to the file as a whole. Any error that is not corruption passes
    /// through.
    pub(super) fn fts_verdict(
        conn: &rusqlite::Connection,
        error: rusqlite::Error,
    ) -> rusqlite::Error {
        if error.sqlite_error_code() != Some(rusqlite::ErrorCode::DatabaseCorrupt) {
            return error;
        }
        if Self::full_text_index_unreadable(conn) {
            super::fts_failure(error)
        } else {
            error
        }
    }

    /// Validate the schema of a connection just opened, telling a store whose
    /// only fault is its in-primary `ask_fts` index from every other fault.
    pub(super) fn validate_schema_naming_index_damage(
        conn: &rusqlite::Connection,
    ) -> rusqlite::Result<Option<rusqlite::Error>> {
        match Self::validate_schema(conn) {
            Ok(()) => Ok(None),
            Err(error)
                if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseCorrupt)
                    || error
                        .to_string()
                        .contains("vtable constructor failed: ask_fts") =>
            {
                if Self::full_text_index_unreadable(conn)
                    && Self::validate_schema_without_full_text(conn).is_ok()
                {
                    Ok(Some(super::fts_failure(error)))
                } else {
                    Err(error)
                }
            }
            Err(error) => Err(error),
        }
    }
    /// [`Self::is_database_corrupt`] for an error not yet wrapped.
    ///
    /// A corrupt or out-of-sync read of the full-text index sidecar arrives
    /// re-worded as a [`FtsDamage`]; it is damage by construction, so it
    /// answers here too.
    pub fn sqlite_error_is_corrupt(error: &rusqlite::Error) -> bool {
        error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseCorrupt)
            || matches!(
                error,
                rusqlite::Error::ToSqlConversionFailure(inner)
                    if inner.downcast_ref::<FtsDamage>().is_some()
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corruption_is_recognised_by_code_and_not_by_the_words() {
        let corrupt = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
            Some("database disk image is malformed".into()),
        );
        assert!(Store::is_database_corrupt(
            &anyhow::Error::from(corrupt).context("while building")
        ));
        // A refusal that merely quotes the message is not damage.
        let quoted = anyhow::anyhow!("note: database disk image is malformed (quoted from a log)");
        assert!(!Store::is_database_corrupt(&quoted));
        let busy = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            None,
        );
        assert!(!Store::is_database_corrupt(&anyhow::Error::from(busy)));
        // A corrupt read of the full-text index is re-worded for the reader and
        // is still damage, through the anyhow chain a tool call carries.
        let corrupt = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
            Some("database disk image is malformed".into()),
        );
        let reworded = crate::db::fts_failure(corrupt);
        assert!(Store::sqlite_error_is_corrupt(&reworded));
        assert!(Store::is_database_corrupt(
            &anyhow::Error::from(reworded).context("devmap_search")
        ));
        // Any other error passes through fts_failure unchanged and is not damage.
        let busy = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            None,
        );
        assert!(!Store::sqlite_error_is_corrupt(&crate::db::fts_failure(
            busy
        )));
        // A file that is not a database at all is not called damage on this evidence.
        let not_a_db = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_NOTADB),
            None,
        );
        assert!(!Store::is_database_corrupt(&anyhow::Error::from(not_a_db)));
    }
}
