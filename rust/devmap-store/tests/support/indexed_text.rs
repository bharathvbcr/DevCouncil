//! What `nodes_fts` holds, row by row, for tests that check an index row is the
//! right symbol's. Since schema 47 the index keeps no text to select, so this
//! spells each column from the words the index holds, in the order it holds
//! them. It reads a pre-47 index the same way, so the two can be compared.

use rusqlite::Connection;

/// Creates the view `temp.indexed_text (rowid_ref, name, qualified_name, path)`.
/// A view, so a connection holding a snapshot reads that snapshot through it.
pub fn attach(conn: &Connection) {
    conn.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS temp.nodes_fts_words
             USING fts5vocab(main, nodes_fts, instance);
         CREATE TEMP VIEW IF NOT EXISTS indexed_text AS
         SELECT doc AS rowid_ref,
                group_concat(term, ' ' ORDER BY offset) FILTER (WHERE col = 'name') AS name,
                group_concat(term, ' ' ORDER BY offset)
                    FILTER (WHERE col = 'qualified_name') AS qualified_name,
                group_concat(term, ' ' ORDER BY offset) FILTER (WHERE col = 'path') AS path
           FROM temp.nodes_fts_words
          GROUP BY doc;",
    )
    .unwrap();
}

/// `text` as the view spells it: its words, lower-cased, a space between.
#[allow(dead_code)]
pub fn words(text: &str) -> String {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}
