//! What `devmap ask` reads out of the full-text indexes besides a match and
//! its rank: which rows hold a word, how often, and how long a row is.
//!
//! Since schema 47 `ask_fts` and `ask_body_fts` store no text
//! ([`crate::schema::V47_FULL_TEXT_INDEXES`]), so none of this can be had by
//! reading a row back and splitting it. The index holds all three itself: the
//! postings of a word, through `fts5vocab`, and the length of each row, in the
//! `_docsize` table `bm25()` uses.

use std::collections::{BTreeMap, HashMap, HashSet};

use rusqlite::{params, Connection, OptionalExtension, Result};

/// Occurrences of query words in one symbol, weighted per column, and the
/// number of words in the columns that count.
#[derive(Debug, Default)]
pub(super) struct SymbolWords {
    /// Index into the query terms -> weighted occurrences.
    pub weighted_tf: BTreeMap<usize, f64>,
    pub length: u64,
}

/// The rowids of `wanted` that `match_query` finds in `index`.
///
/// One pass over the postings between the lowest and highest rowid wanted. The
/// alternative, one lookup per wanted row, starts the match again each time.
pub(super) fn matching_rowids(
    conn: &Connection,
    index: &str,
    match_query: &str,
    wanted: &HashSet<i64>,
) -> Result<Vec<i64>> {
    let (Some(low), Some(high)) = (wanted.iter().min(), wanted.iter().max()) else {
        return Ok(Vec::new());
    };
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT rowid FROM {index} WHERE {index} MATCH ?1 AND rowid BETWEEN ?2 AND ?3"
    ))?;
    let mut rows = stmt.query(params![match_query, low, high])?;
    let mut found = Vec::new();
    while let Some(row) = rows.next()? {
        let rowid: i64 = row.get(0)?;
        if wanted.contains(&rowid) {
            found.push(rowid);
        }
    }
    Ok(found)
}

/// The number of words in each column of `index`'s row `rowid`, or `None` when
/// the index has no such row.
///
/// `_docsize.sz` is one SQLite varint per column, the documented layout
/// (<https://www.sqlite.org/fts5.html#fts5_data_structures>).
pub(super) fn column_lengths(
    conn: &Connection,
    index: &str,
    rowid: i64,
) -> Result<Option<Vec<u64>>> {
    conn.prepare_cached(&format!("SELECT sz FROM {index}_docsize WHERE id = ?1"))?
        .query_row(params![rowid], |row| {
            Ok(decode_varints(row.get_ref(0)?.as_blob()?))
        })
        .optional()
}

/// Big-endian groups of seven bits, high bit set on all but the last. A row
/// length never needs the nine-byte form, whose last byte has eight.
fn decode_varints(mut bytes: &[u8]) -> Vec<u64> {
    let mut out = Vec::new();
    let mut value = 0u64;
    while let Some((&byte, rest)) = bytes.split_first() {
        value = (value << 7) | u64::from(byte & 0x7f);
        if byte & 0x80 == 0 {
            out.push(value);
            value = 0;
        }
        bytes = rest;
    }
    out
}

/// Readers over the postings of `ask_fts` and `ask_body_fts`, as temporary
/// `fts5vocab` tables that are gone when this is dropped.
///
/// The tables live in the connection's `temp` schema, so a read-only store can
/// be asked too; the integrity check reads the indexes the same way.
pub(super) struct Postings<'c> {
    conn: &'c Connection,
    has_body: bool,
}

const NAMES_VOCAB: &str = "_devmap_ask_words";
const BODY_VOCAB: &str = "_devmap_ask_body_words";

impl<'c> Postings<'c> {
    pub(super) fn open(conn: &'c Connection, has_body: bool) -> Result<Self> {
        // Built first, so that a failure part way through still drops both.
        let postings = Self { conn, has_body };
        postings.create(NAMES_VOCAB, "ask_fts")?;
        if has_body {
            postings.create(BODY_VOCAB, "ask_body_fts")?;
        }
        Ok(postings)
    }

    fn create(&self, name: &str, index: &str) -> Result<()> {
        self.conn.execute_batch(&format!(
            "DROP TABLE IF EXISTS temp.{name};
             CREATE VIRTUAL TABLE temp.{name} USING fts5vocab(main, {index}, instance);"
        ))
    }

    /// Add every occurrence of `term` in a row `keep` accepts to `into`, with
    /// the weight `weight` gives its column (zero: the column does not count).
    pub(super) fn add_occurrences(
        &self,
        term_index: usize,
        term: &str,
        keep: impl Fn(i64) -> bool,
        weight: impl Fn(&str) -> f64,
        into: &mut HashMap<i64, SymbolWords>,
    ) -> Result<()> {
        let term = self.indexed_form(term)?;
        let vocabs: &[&str] = if self.has_body {
            &[NAMES_VOCAB, BODY_VOCAB]
        } else {
            &[NAMES_VOCAB]
        };
        for vocab in vocabs {
            let mut stmt = self.conn.prepare(&format!(
                "SELECT doc, col FROM temp.{vocab} WHERE term = ?1"
            ))?;
            let mut rows = stmt.query(params![term])?;
            while let Some(row) = rows.next()? {
                let rowid: i64 = row.get(0)?;
                if !keep(rowid) {
                    continue;
                }
                let weight = weight(row.get_ref(1)?.as_str()?);
                if weight == 0.0 {
                    continue;
                }
                *into
                    .entry(rowid)
                    .or_default()
                    .weighted_tf
                    .entry(term_index)
                    .or_insert(0.0) += weight;
            }
        }
        Ok(())
    }

    /// `term` as the index spells it. A query word is already lower case; what
    /// is left for the `unicode61` tokenizer to change is accents, and the
    /// tokenizer is the one asked rather than a second copy of its table.
    fn indexed_form(&self, term: &str) -> Result<String> {
        if term.is_ascii() {
            return Ok(term.to_ascii_lowercase());
        }
        let scratch = Connection::open_in_memory()?;
        scratch.execute_batch(
            "CREATE VIRTUAL TABLE word USING fts5(w, tokenize='unicode61');
             CREATE VIRTUAL TABLE vocab USING fts5vocab(word, row);",
        )?;
        scratch.execute("INSERT INTO word (w) VALUES (?1)", params![term])?;
        Ok(scratch
            .query_row("SELECT term FROM vocab", [], |row| row.get(0))
            .optional()?
            .unwrap_or_else(|| term.to_string()))
    }
}

impl Drop for Postings<'_> {
    fn drop(&mut self) {
        let _ = self.conn.execute_batch(&format!(
            "DROP TABLE IF EXISTS temp.{NAMES_VOCAB}; DROP TABLE IF EXISTS temp.{BODY_VOCAB};"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        for name in ["ask_fts", "ask_body_fts"] {
            conn.execute_batch(crate::schema::full_text_index_sql(name).unwrap())
                .unwrap();
        }
        conn.execute_batch(
            "INSERT INTO ask_fts (rowid, name, qualified_name, docstring)
             VALUES (1, 'cache', 'src cache cache', ''), (2, 'évict', 'src évict', 'cache')",
        )
        .unwrap();
        let long = "word ".repeat(300) + "cache cache";
        conn.execute(
            "INSERT INTO ask_body_fts (rowid, body) VALUES (1, ''), (2, ?1)",
            params![long],
        )
        .unwrap();
        conn
    }

    #[test]
    fn row_lengths_come_back_per_column_and_past_one_varint_byte() {
        let conn = index();
        assert_eq!(
            column_lengths(&conn, "ask_fts", 1).unwrap(),
            Some(vec![1, 3, 0])
        );
        assert_eq!(
            column_lengths(&conn, "ask_body_fts", 2).unwrap(),
            Some(vec![302])
        );
        assert_eq!(column_lengths(&conn, "ask_fts", 9).unwrap(), None);
    }

    #[test]
    fn occurrences_are_counted_per_column_and_accents_fold_as_the_index_folds_them() {
        let conn = index();
        let postings = Postings::open(&conn, true).unwrap();
        let weight = |column: &str| match column {
            "name" => 2.0,
            "body" => 0.5,
            _ => 1.0,
        };
        let mut words = HashMap::new();
        postings
            .add_occurrences(0, "cache", |_| true, weight, &mut words)
            .unwrap();
        postings
            .add_occurrences(1, "évict", |_| true, weight, &mut words)
            .unwrap();
        assert_eq!(words[&1].weighted_tf[&0], 4.0);
        assert_eq!(words[&2].weighted_tf[&0], 2.0);
        assert_eq!(words[&2].weighted_tf[&1], 3.0);
        drop(postings);
        let left: i64 = conn
            .query_row("SELECT COUNT(*) FROM temp.sqlite_master", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn only_wanted_rows_are_reported_as_matching() {
        let conn = index();
        let wanted = HashSet::from([2, 7]);
        assert_eq!(
            matching_rowids(&conn, "ask_fts", "\"cache\"", &wanted).unwrap(),
            vec![2]
        );
        assert!(
            matching_rowids(&conn, "ask_fts", "\"cache\"", &HashSet::new())
                .unwrap()
                .is_empty()
        );
    }
}
