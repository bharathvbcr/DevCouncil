//! Ids for the shared `symbols` dictionary and the `edge_terms` label pool
//! (schema v47).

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
#[cfg(feature = "parse")]
#[derive(Default)]
pub(super) struct SymbolIds {
    ids: std::collections::HashMap<Box<str>, i64>,
    last: Option<(Box<str>, i64)>,
    dictionary_was_empty: Option<bool>,
}

#[cfg(feature = "parse")]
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

/// The `edge_terms` pool, both ways, for one transaction or snapshot: a label
/// to its id for a writer, an id to its label for a reader that scans
/// `edge_ranges` and spells the labels out itself.
///
/// The pool is a few dozen rows, so it is read whole the first time it is
/// asked. A label it does not hold is given the next id at or above
/// [`crate::schema::FIRST_UNPINNED_EDGE_TERM_ID`]: the ids below are the ones
/// the schema pins, which the partial-index predicate over
/// `edge_ranges.resolution_id` and the views name by number.
#[derive(Default)]
pub(crate) struct EdgeTermIds {
    loaded: bool,
    ids: std::collections::HashMap<Box<str>, i64>,
    texts: std::collections::HashMap<i64, Box<str>>,
    highest: i64,
}

impl EdgeTermIds {
    pub(crate) fn load(&mut self, conn: &Connection) -> Result<()> {
        if self.loaded {
            return Ok(());
        }
        let mut stmt = conn.prepare("SELECT id, text FROM edge_terms")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let text: Box<str> = row.get(1)?;
            self.highest = self.highest.max(id);
            self.ids.insert(text.clone(), id);
            self.texts.insert(id, text);
        }
        self.loaded = true;
        Ok(())
    }

    #[cfg(feature = "parse")]
    pub(crate) fn id(&mut self, conn: &Connection, text: &str) -> Result<i64> {
        self.load(conn)?;
        if let Some(id) = self.ids.get(text) {
            return Ok(*id);
        }
        let id = self
            .highest
            .max(crate::schema::FIRST_UNPINNED_EDGE_TERM_ID - 1)
            + 1;
        conn.prepare_cached("INSERT INTO edge_terms (id, text) VALUES (?1, ?2)")?
            .execute(params![id, text])?;
        self.highest = id;
        self.ids.insert(Box::from(text), id);
        self.texts.insert(id, Box::from(text));
        Ok(id)
    }

    /// The label `id` stands for. [`Self::load`] first.
    ///
    /// An id the pool does not hold is refused: read as "no label" it would
    /// make a labelled edge compare equal to one stored without a resolution.
    pub(crate) fn text(&self, id: i64) -> Result<&str> {
        self.texts
            .get(&id)
            .map(|text| text.as_ref())
            .ok_or_else(|| {
                crate::db::refusal(format!(
                    "an edge row names edge_terms id {id}, which the store does not hold"
                ))
            })
    }
}

/// Names for `symbols.id`s, for a reader that scans rows holding ids.
///
/// A scan of edges or literal sites meets each name many times over — 286,251
/// edges on DevCouncil name 68,968 symbols — so the dictionary is asked once
/// per id and the answer kept, where a join or a view column would look the
/// name up again for every row.
#[derive(Default)]
pub(crate) struct SymbolNames {
    names: std::collections::HashMap<i64, Box<str>>,
}

impl SymbolNames {
    /// Make `id`'s name available to [`Self::get`]. Refuses an id the
    /// dictionary does not hold rather than dropping the row that names it.
    pub(crate) fn ensure(&mut self, conn: &Connection, id: i64) -> Result<()> {
        if self.names.contains_key(&id) {
            return Ok(());
        }
        let name: Option<Box<str>> = conn
            .prepare_cached("SELECT name FROM symbols WHERE id = ?1")?
            .query_row(params![id], |row| row.get(0))
            .optional()?;
        match name {
            Some(name) => {
                self.names.insert(id, name);
                Ok(())
            }
            None => Err(crate::db::refusal(format!(
                "a stored row names symbols id {id}, which the store does not hold"
            ))),
        }
    }

    /// The name of an id [`Self::ensure`] has seen.
    pub(crate) fn get(&self, id: i64) -> Result<&str> {
        self.names
            .get(&id)
            .map(|name| name.as_ref())
            .ok_or_else(|| {
                crate::db::refusal(format!("symbols id {id} was read before it was resolved"))
            })
    }
}

/// The short name stored as the last `tail` characters of `qualified_name`:
/// what the views cut out with `substr(name, -tail)`.
pub(crate) fn name_tail(qualified_name: &str, tail: Option<i64>) -> &str {
    let tail = usize::try_from(tail.unwrap_or(0)).unwrap_or(0);
    let start = qualified_name
        .char_indices()
        .rev()
        .take(tail)
        .last()
        .map_or(qualified_name.len(), |(at, _)| at);
    &qualified_name[start..]
}

/// Ids of a pool of short texts (`dead_labels`, `clone_block_kinds`) for one
/// write transaction, inserting a text the first time it is used.
#[cfg(feature = "parse")]
pub(super) struct TextPool {
    table: &'static str,
    ids: std::collections::HashMap<Box<str>, i64>,
}

#[cfg(feature = "parse")]
impl TextPool {
    pub(super) fn load(conn: &Connection, table: &'static str) -> Result<Self> {
        let ids = conn
            .prepare_cached(&format!("SELECT text, id FROM {table}"))?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_>>()?;
        Ok(Self { table, ids })
    }

    pub(super) fn id(&mut self, conn: &Connection, text: &str) -> Result<i64> {
        if let Some(id) = self.ids.get(text) {
            return Ok(*id);
        }
        conn.prepare_cached(&format!("INSERT INTO {} (text) VALUES (?1)", self.table))?
            .execute(params![text])?;
        let id = conn.last_insert_rowid();
        self.ids.insert(Box::from(text), id);
        Ok(id)
    }

    /// [`Self::id`] of a text that may be absent.
    pub(super) fn optional_id(
        &mut self,
        conn: &Connection,
        text: Option<&str>,
    ) -> Result<Option<i64>> {
        text.map(|text| self.id(conn, text)).transpose()
    }
}
