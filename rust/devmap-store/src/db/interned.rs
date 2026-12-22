//! The text dictionaries the row tables name by id since schema v46.
//!
//! `symbol_texts` holds every qualified name, callee, receiver and edge
//! endpoint once. `ledger_texts` holds each unresolved-call reason as the ids
//! of the symbol and path it quotes plus a shared shape, because on this
//! repository 113,711 of 114,388 reasons are one of 25 shapes. The compat views
//! `unresolved_rows` and `unresolved_texts` give the old columns back.

use super::{refusal, Store};
use rusqlite::{params, Connection, OptionalExtension, Result};
use std::collections::HashMap;

/// One SQLite statement bound without rusqlite's per-row `ToSql` copy.
///
/// `SQLITE_STATIC` is safe only while every bound pointer stays valid until
/// `sqlite3_step` returns. Callers pass strings owned by the resolution or by
/// the intern table for this write, never a temporary.
pub(super) struct BoundStmt {
    db: *mut rusqlite::ffi::sqlite3,
    stmt: *mut rusqlite::ffi::sqlite3_stmt,
}

impl Drop for BoundStmt {
    fn drop(&mut self) {
        unsafe { rusqlite::ffi::sqlite3_finalize(self.stmt) };
    }
}

fn sqlite_call_error(
    db: *mut rusqlite::ffi::sqlite3,
    rc: i32,
    what: &'static str,
) -> rusqlite::Error {
    let detail = unsafe {
        let ptr = rusqlite::ffi::sqlite3_errmsg(db);
        if ptr.is_null() {
            None
        } else {
            Some(std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned())
        }
    };
    let message = match detail {
        Some(text) if !text.is_empty() => format!("{what}: {text}"),
        _ => what.to_string(),
    };
    rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rc), Some(message))
}

impl BoundStmt {
    pub(super) fn prepare(tx: &Connection, sql: &str) -> Result<Self> {
        // Safety: this thread is the only one using the connection. The
        // digest worker hashes row identities and does not touch SQLite.
        // The handle is not closed here; `Drop` finalizes only the statement.
        let db = unsafe { tx.handle() };
        let sql = std::ffi::CString::new(sql)
            .map_err(|_| refusal("a ledger statement contains an embedded nul"))?;
        let mut stmt = std::ptr::null_mut();
        let rc = unsafe {
            rusqlite::ffi::sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, std::ptr::null_mut())
        };
        if rc != rusqlite::ffi::SQLITE_OK {
            return Err(sqlite_call_error(db, rc, "prepare ledger statement"));
        }
        Ok(Self { db, stmt })
    }

    pub(super) fn fail(&self, rc: i32, what: &'static str) -> rusqlite::Error {
        sqlite_call_error(self.db, rc, what)
    }

    pub(super) fn bind_i64(&self, index: i32, value: i64) -> Result<()> {
        let rc = unsafe { rusqlite::ffi::sqlite3_bind_int64(self.stmt, index, value) };
        if rc != rusqlite::ffi::SQLITE_OK {
            return Err(self.fail(rc, "bind ledger integer"));
        }
        Ok(())
    }

    pub(super) fn bind_null(&self, index: i32) -> Result<()> {
        let rc = unsafe { rusqlite::ffi::sqlite3_bind_null(self.stmt, index) };
        if rc != rusqlite::ffi::SQLITE_OK {
            return Err(self.fail(rc, "bind ledger null"));
        }
        Ok(())
    }

    pub(super) fn bind_text(&self, index: i32, text: &str) -> Result<()> {
        let rc = unsafe {
            let (ptr, len) = if text.is_empty() {
                (c"".as_ptr(), 0)
            } else {
                (
                    text.as_ptr().cast::<std::os::raw::c_char>(),
                    text.len() as rusqlite::ffi::sqlite3_uint64,
                )
            };
            rusqlite::ffi::sqlite3_bind_text64(
                self.stmt,
                index,
                ptr,
                len,
                rusqlite::ffi::SQLITE_STATIC(),
                rusqlite::ffi::SQLITE_UTF8 as std::os::raw::c_uchar,
            )
        };
        if rc != rusqlite::ffi::SQLITE_OK {
            return Err(self.fail(rc, "bind ledger text"));
        }
        Ok(())
    }

    pub(super) fn step_done(&self) -> Result<()> {
        let stepped = unsafe { rusqlite::ffi::sqlite3_step(self.stmt) };
        let reset = unsafe { rusqlite::ffi::sqlite3_reset(self.stmt) };
        if stepped != rusqlite::ffi::SQLITE_DONE {
            return Err(self.fail(stepped, "step ledger insert"));
        }
        if reset != rusqlite::ffi::SQLITE_OK {
            return Err(self.fail(reset, "reset ledger insert"));
        }
        Ok(())
    }

    pub(super) fn last_insert_rowid(&self) -> i64 {
        unsafe { rusqlite::ffi::sqlite3_last_insert_rowid(self.db) }
    }
}

/// `symbol_texts` ids for one write.
pub(super) struct SymbolTexts {
    ids: HashMap<Box<str>, i64>,
    /// Every stored text is in `ids`, so a miss is a new text.
    complete: bool,
}

impl SymbolTexts {
    /// `expect_many` reads the whole dictionary up front; otherwise a miss is a
    /// point lookup. An empty dictionary is complete either way.
    pub(super) fn open(tx: &Connection, expect_many: bool) -> Result<Self> {
        let empty: bool =
            tx.query_row("SELECT NOT EXISTS(SELECT 1 FROM symbol_texts)", [], |row| {
                row.get(0)
            })?;
        let mut symbols = Self {
            ids: HashMap::new(),
            complete: empty,
        };
        if expect_many {
            symbols.load(tx)?;
        }
        Ok(symbols)
    }

    pub(super) fn load(&mut self, tx: &Connection) -> Result<()> {
        if self.complete {
            return Ok(());
        }
        let mut stmt = tx.prepare("SELECT id, text FROM symbol_texts")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            self.ids
                .insert(row.get_ref(1)?.as_str()?.into(), row.get(0)?);
        }
        self.complete = true;
        Ok(())
    }

    pub(super) fn find(&mut self, tx: &Connection, text: &str) -> Result<Option<i64>> {
        if let Some(id) = self.ids.get(text) {
            return Ok(Some(*id));
        }
        if self.complete {
            return Ok(None);
        }
        let id: Option<i64> = tx
            .prepare_cached("SELECT id FROM symbol_texts WHERE text = ?1")?
            .query_row(params![text], |row| row.get(0))
            .optional()?;
        if let Some(id) = id {
            self.ids.insert(text.into(), id);
        }
        Ok(id)
    }

    /// Give every text an id. New ones are inserted in text order, which is the
    /// order the `UNIQUE(text)` index appends in.
    pub(super) fn intern_all<'a>(
        &mut self,
        tx: &Connection,
        texts: impl Iterator<Item = &'a str>,
    ) -> Result<()> {
        let mut fresh: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let mut last = None;
        for text in texts {
            // Rows arrive grouped by symbol, so the previous text usually repeats.
            if last == Some(text) {
                continue;
            }
            last = Some(text);
            if !fresh.contains(text) && self.find(tx, text)?.is_none() {
                fresh.insert(text);
            }
        }
        if fresh.is_empty() {
            return Ok(());
        }
        let mut fresh: Vec<&str> = fresh.into_iter().collect();
        fresh.sort_unstable();
        let insert = BoundStmt::prepare(tx, "INSERT INTO symbol_texts (text) VALUES (?1)")?;
        for text in fresh {
            insert.bind_text(1, text)?;
            insert.step_done()?;
            self.ids.insert(text.into(), insert.last_insert_rowid());
        }
        Ok(())
    }

    /// The id `intern_all` gave `text`.
    pub(super) fn id(&self, text: &str) -> Result<i64> {
        self.ids.get(text).copied().ok_or_else(|| {
            refusal(format!(
                "symbol text {text:?} was written before it was interned"
            ))
        })
    }
}

/// A reason cut at the symbol and the path it quotes. Concatenating the five
/// parts gives the text back, so nothing here can lose a byte.
struct SplitReason<'a> {
    head: &'a str,
    symbol: &'a str,
    mid: &'a str,
    path: &'a str,
    tail: &'a str,
}

/// Cut `... \"SYMBOL\" in PATH family ...`, the wording every resolver rung
/// failure shares after `{:?}` has escaped its quotes.
fn split_reason(text: &str) -> Option<SplitReason<'_>> {
    const QUOTE: &str = "\\\"";
    const IN: &str = "\\\" in ";
    let symbol_at = text.find(QUOTE)? + QUOTE.len();
    let mid_at = symbol_at + text[symbol_at..].find(QUOTE)?;
    if !text[mid_at..].starts_with(IN) {
        return None;
    }
    let path_at = mid_at + IN.len();
    let tail_at = path_at + text[path_at..].find(" family ")?;
    if mid_at == symbol_at || tail_at == path_at {
        return None;
    }
    Some(SplitReason {
        head: &text[..symbol_at],
        symbol: &text[symbol_at..mid_at],
        mid: &text[mid_at..path_at],
        path: &text[path_at..tail_at],
        tail: &text[tail_at..],
    })
}

/// `ledger_texts` ids for the reasons and classification labels of one write.
struct LedgerTexts {
    shapes: HashMap<[Box<str>; 3], i64>,
}

impl LedgerTexts {
    fn open(tx: &Connection) -> Result<Self> {
        let mut shapes = HashMap::new();
        let mut stmt = tx.prepare("SELECT id, head, mid, tail FROM ledger_text_shapes")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let part = |at: usize| -> Result<Box<str>> { Ok(row.get_ref(at)?.as_str()?.into()) };
            shapes.insert([part(1)?, part(2)?, part(3)?], row.get(0)?);
        }
        Ok(Self { shapes })
    }

    fn shape(&mut self, tx: &Connection, parts: [&str; 3]) -> Result<i64> {
        let key = parts.map(Box::<str>::from);
        if let Some(id) = self.shapes.get(&key) {
            return Ok(*id);
        }
        tx.prepare_cached("INSERT INTO ledger_text_shapes (head, mid, tail) VALUES (?1, ?2, ?3)")?
            .execute(params![parts[0], parts[1], parts[2]])?;
        let id = tx.last_insert_rowid();
        self.shapes.insert(key, id);
        Ok(id)
    }

    #[cfg(feature = "parse")]
    fn stored(tx: &Connection, symbol: i64, file: i64, shape: i64) -> Result<Option<i64>> {
        tx.prepare_cached(
            "SELECT id FROM ledger_texts WHERE symbol_id = ?1 AND file_id = ?2 AND shape_id = ?3",
        )?
        .query_row(params![symbol, file, shape], |row| row.get(0))
        .optional()
    }
}

/// Resolve each ledger text to its `ledger_texts` id, inserting the missing
/// ones.
///
/// `texts` is distinct and sorted: ids are allocated in that order, as they
/// were when the pool stored whole texts, so a build numbers them the same way.
#[cfg(feature = "parse")]
pub(super) fn intern_ledger_texts(
    tx: &Connection,
    symbols: &mut SymbolTexts,
    texts: &[&str],
) -> Result<Vec<i64>> {
    debug_assert!(texts.windows(2).all(|pair| pair[0] < pair[1]));
    let mut pool = LedgerTexts::open(tx)?;
    let pool_empty: bool =
        tx.query_row("SELECT NOT EXISTS(SELECT 1 FROM ledger_texts)", [], |row| {
            row.get(0)
        })?;
    let mut path_id = tx.prepare("SELECT id FROM paths WHERE path = ?1")?;
    let mut splits: Vec<Option<(SplitReason<'_>, i64)>> = Vec::with_capacity(texts.len());
    for text in texts {
        // A reason about a path the store does not intern stays literal.
        splits.push(match split_reason(text) {
            Some(split) => path_id
                .query_row(params![split.path], |row| row.get::<_, i64>(0))
                .optional()?
                .map(|file| (split, file)),
            None => None,
        });
    }
    symbols.intern_all(tx, splits.iter().flatten().map(|(split, _)| split.symbol))?;
    let insert = BoundStmt::prepare(
        tx,
        "INSERT INTO ledger_texts (shape_id, symbol_id, file_id) VALUES (?1, ?2, ?3)",
    )?;
    let mut ids = Vec::with_capacity(texts.len());
    for (text, split) in texts.iter().zip(&splits) {
        let mut key = None;
        if let Some((split, file)) = split {
            let shape = pool.shape(tx, [split.head, split.mid, split.tail])?;
            key = Some((symbols.id(split.symbol)?, *file, shape));
        }
        let mut id = None;
        if !pool_empty {
            if let Some((symbol, file, shape)) = key {
                id = LedgerTexts::stored(tx, symbol, file, shape)?;
            }
            // Also the literal spelling: a text first met before its path was
            // interned must keep its one id.
            if id.is_none() {
                if let Some(shape) = pool.shapes.get(&[(*text).into(), "".into(), "".into()]) {
                    id = LedgerTexts::stored(tx, 0, 0, *shape)?;
                }
            }
        }
        let id = match id {
            Some(id) => id,
            None => {
                let (symbol, file, shape) = match key {
                    Some(key) => key,
                    None => (0, 0, pool.shape(tx, [text, "", ""])?),
                };
                insert.bind_i64(1, shape)?;
                insert.bind_i64(2, symbol)?;
                insert.bind_i64(3, file)?;
                insert.step_done()?;
                insert.last_insert_rowid()
            }
        };
        ids.push(id);
    }
    Ok(ids)
}

/// Copy the v45 ledger into the v46 tables, keeping every row and text id.
pub(super) fn backfill_ledger(conn: &Connection) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO symbol_texts (text)
         SELECT source_symbol FROM unresolved_rows
         UNION SELECT callee_name FROM unresolved_rows
         UNION SELECT receiver FROM unresolved_rows WHERE receiver IS NOT NULL
         ORDER BY 1",
        [],
    )?;
    {
        let mut symbols = SymbolTexts::open(conn, true)?;
        let mut pool = LedgerTexts::open(conn)?;
        let mut path_id = conn.prepare("SELECT id FROM paths WHERE path = ?1")?;
        let insert = BoundStmt::prepare(
            conn,
            "INSERT INTO ledger_texts (shape_id, symbol_id, file_id, id) VALUES (?1, ?2, ?3, ?4)",
        )?;
        let mut stmt = conn.prepare("SELECT id, text FROM unresolved_texts ORDER BY id")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let text = row.get_ref(1)?.as_str()?;
            let split = match split_reason(text) {
                Some(split) => path_id
                    .query_row(params![split.path], |row| row.get::<_, i64>(0))
                    .optional()?
                    .map(|file| (split, file)),
                None => None,
            };
            let (shape, symbol, file) = match split {
                Some((split, file)) => {
                    symbols.intern_all(conn, std::iter::once(split.symbol))?;
                    let shape = pool.shape(conn, [split.head, split.mid, split.tail])?;
                    (shape, symbols.id(split.symbol)?, file)
                }
                None => (pool.shape(conn, [text, "", ""])?, 0, 0),
            };
            insert.bind_i64(1, shape)?;
            insert.bind_i64(2, symbol)?;
            insert.bind_i64(3, file)?;
            insert.bind_i64(4, row.get(0)?)?;
            insert.step_done()?;
        }
    }
    // An id a retired text once had must not be given to another one.
    conn.execute(
        "UPDATE sqlite_sequence SET seq = MAX(seq,
             (SELECT o.seq FROM sqlite_sequence o WHERE o.name = 'unresolved_texts'))
          WHERE name = 'ledger_texts'
            AND EXISTS (SELECT 1 FROM sqlite_sequence o WHERE o.name = 'unresolved_texts')",
        [],
    )?;
    conn.execute(
        "INSERT INTO ledger_rows
             (unresolved_id, source_file_id, source_id, callee_id, reason_id,
              classification_id, receiver_id, valid_from, valid_to)
         SELECT u.unresolved_id, u.source_file_id, s.id, c.id, u.reason_id,
                u.classification_id, r.id, u.valid_from, u.valid_to
           FROM unresolved_rows u
           JOIN symbol_texts s ON s.text = u.source_symbol
           JOIN symbol_texts c ON c.text = u.callee_name
           LEFT JOIN symbol_texts r ON r.text = u.receiver
          ORDER BY u.unresolved_id",
        [],
    )?;
    Ok(())
}

/// One open ledger row, by content.
#[cfg(feature = "parse")]
pub(super) struct LedgerRow<'a> {
    pub(super) source_file_id: u32,
    pub(super) source_symbol: &'a str,
    pub(super) callee_name: &'a str,
    pub(super) receiver: Option<&'a str>,
    pub(super) reason_id: i64,
    pub(super) classification_id: i64,
}

/// The prepared ledger insert. Every symbol must be interned first.
#[cfg(feature = "parse")]
pub(super) struct LedgerInsert(BoundStmt);

#[cfg(feature = "parse")]
impl LedgerInsert {
    pub(super) fn prepare(tx: &Connection) -> Result<Self> {
        BoundStmt::prepare(
            tx,
            "INSERT INTO ledger_rows
                 (source_file_id, source_id, callee_id, reason_id, classification_id,
                  receiver_id, valid_from, valid_to)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL)",
        )
        .map(Self)
    }

    pub(super) fn insert(
        &self,
        symbols: &SymbolTexts,
        row: &LedgerRow<'_>,
        valid_from: u32,
    ) -> Result<()> {
        self.0.bind_i64(1, i64::from(row.source_file_id))?;
        self.0.bind_i64(2, symbols.id(row.source_symbol)?)?;
        self.0.bind_i64(3, symbols.id(row.callee_name)?)?;
        self.0.bind_i64(4, row.reason_id)?;
        self.0.bind_i64(5, row.classification_id)?;
        match row.receiver {
            Some(receiver) => self.0.bind_i64(6, symbols.id(receiver)?)?,
            None => self.0.bind_null(6)?,
        }
        self.0.bind_i64(7, i64::from(valid_from))?;
        self.0.step_done()
    }
}

/// Close open ledger rows at `gen_id`.
#[cfg(feature = "parse")]
pub(super) fn close_ledger_rows(tx: &Connection, rows: &[i64], gen_id: u32) -> Result<()> {
    let mut close = tx.prepare_cached(
        "UPDATE ledger_rows SET valid_to = ?2 WHERE unresolved_id = ?1 AND valid_to IS NULL",
    )?;
    for id in rows {
        close.execute(params![id, gen_id])?;
    }
    Ok(())
}

/// Every column that names a `symbol_texts` row, by table. Retirement keeps
/// what any of them names, and refuses to leave one naming a deleted row.
pub(super) const SYMBOL_TEXT_REFERENCES: &[(&str, &str)] = &[
    ("ledger_rows", "source_id"),
    ("ledger_rows", "callee_id"),
    ("ledger_rows", "receiver_id"),
    ("ledger_texts", "symbol_id"),
];

impl Store {
    /// Delete the symbol texts nothing names, once the dictionary has grown by
    /// a quarter since it was last swept.
    ///
    /// The sweep reads every referencing table, which a one-file edit must not
    /// pay for; the threshold bounds the dictionary at 1.25 times what it
    /// needs. Ids are allocated upwards, so `MAX(id)` measures the growth.
    pub(super) fn retire_symbol_texts(tx: &Connection) -> Result<usize> {
        const MIN_GROWTH: i64 = 4096;
        let high: i64 =
            tx.query_row("SELECT COALESCE(MAX(id), 0) FROM symbol_texts", [], |row| {
                row.get(0)
            })?;
        let swept: Option<i64> = tx
            .query_row(
                "SELECT swept_at FROM symbol_text_sweep WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(swept) = swept {
            if high - swept <= (swept / 4).max(MIN_GROWTH) {
                return Ok(0);
            }
        }
        let unnamed = SYMBOL_TEXT_REFERENCES
            .iter()
            .map(|(table, column)| {
                format!("id NOT IN (SELECT {column} FROM {table} WHERE {column} IS NOT NULL)")
            })
            .collect::<Vec<_>>()
            .join(" AND ");
        let retired = tx.execute(&format!("DELETE FROM symbol_texts WHERE {unnamed}"), [])?;
        if let Some(lost) = Self::dangling_symbol_text(tx)? {
            return Err(refusal(format!("{lost}; the prune is rolled back")));
        }
        tx.execute(
            "INSERT INTO symbol_text_sweep (singleton, swept_at) VALUES (1, ?1)
             ON CONFLICT (singleton) DO UPDATE SET swept_at = excluded.swept_at",
            params![high],
        )?;
        Ok(retired)
    }

    /// The first dictionary id a row names that the dictionary does not hold.
    ///
    /// The views left-join the dictionary, so a lost symbol reads as NULL. Most
    /// columns then fail to decode, but a lost receiver would read as "no
    /// receiver", which is a different answer rather than an error.
    pub(super) fn dangling_symbol_text(conn: &Connection) -> Result<Option<String>> {
        for (table, column) in SYMBOL_TEXT_REFERENCES {
            let lost: Option<i64> = conn
                .query_row(
                    &format!(
                        "SELECT {column} FROM {table}
                          WHERE {column} <> 0
                            AND {column} NOT IN (SELECT id FROM symbol_texts) LIMIT 1"
                    ),
                    [],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(id) = lost {
                return Ok(Some(format!(
                    "`{table}.{column}` names symbol text {id}, which `symbol_texts` does not hold"
                )));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::split_reason;

    #[test]
    fn a_split_reason_concatenates_back_to_its_text() {
        let text =
            "Unresolved { reason: \"no resolution rung matched Name reference \\\"a\\\\nb\\\" \
                    in src/a family b.rs family Rust\" }";
        let split = split_reason(text).expect("the common wording splits");
        assert_eq!(split.symbol, "a\\\\nb");
        assert_eq!(split.path, "src/a");
        assert_eq!(
            [split.head, split.symbol, split.mid, split.path, split.tail].concat(),
            text
        );
    }

    #[test]
    fn wordings_without_a_quoted_symbol_and_path_stay_whole() {
        for text in [
            "unresolved",
            "AmbiguousGlobal { candidates: [(\"a\", \"b\")] }",
            "Unresolved { reason: \"relative import \\\"crate::a\\\" in docs/d.md names no file\" }",
            "Unresolved { reason: \"matched \\\"\\\" in a.rs family Rust\" }",
            "Unresolved { reason: \"matched \\\"x\\\" in  family Rust\" }",
            "Unresolved { reason: \"matched \\\"x\" }",
        ] {
            assert!(split_reason(text).is_none(), "{text}");
        }
    }
}
