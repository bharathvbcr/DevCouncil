//! Ids for the shared `symbols` dictionary (schema v47).

use rusqlite::{params, Connection, OptionalExtension, Result};

/// Resolves qualified symbol names to `symbols.id` for one write transaction,
/// inserting a name the first time it is seen.
///
/// Rows arrive grouped by the symbol they belong to, so the last answer is
/// remembered apart from the map and answers most calls without hashing the
/// name again. A store whose dictionary is empty when the first name misses is
/// being filled for the first time, and from then on a miss is inserted without
/// first asking the unique index whether it is there: this transaction is the
/// only writer, and the map already holds everything it has added.
///
/// Scoped to the transaction it was first used in. The ids it hands out are
/// only as durable as that transaction, so it must not outlive one that rolled
/// back.
#[derive(Default)]
pub(super) struct SymbolIds {
    ids: std::collections::HashMap<Box<str>, i64>,
    last: Option<(Box<str>, i64)>,
    dictionary_was_empty: Option<bool>,
}

impl SymbolIds {
    pub(super) fn id(&mut self, conn: &Connection, name: &str) -> Result<i64> {
        if let Some((seen, id)) = self.last.as_ref() {
            if seen.as_ref() == name {
                return Ok(*id);
            }
        }
        let id = match self.ids.get(name) {
            Some(id) => *id,
            None => {
                let id = self.lookup_or_insert(conn, name)?;
                self.ids.insert(Box::from(name), id);
                id
            }
        };
        self.last = Some((Box::from(name), id));
        Ok(id)
    }

    fn lookup_or_insert(&mut self, conn: &Connection, name: &str) -> Result<i64> {
        let was_empty = match self.dictionary_was_empty {
            Some(known) => known,
            None => {
                let empty: bool =
                    conn.query_row("SELECT NOT EXISTS(SELECT 1 FROM symbols)", [], |row| {
                        row.get(0)
                    })?;
                self.dictionary_was_empty = Some(empty);
                empty
            }
        };
        if !was_empty {
            let found = conn
                .prepare_cached("SELECT id FROM symbols WHERE name = ?1")?
                .query_row(params![name], |row| row.get::<_, i64>(0))
                .optional()?;
            if let Some(id) = found {
                return Ok(id);
            }
        }
        conn.prepare_cached("INSERT INTO symbols (name) VALUES (?1)")?
            .execute(params![name])?;
        Ok(conn.last_insert_rowid())
    }
}
