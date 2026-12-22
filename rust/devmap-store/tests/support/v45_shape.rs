//! The schema-45 names of the relations v46 turned into views, for tests that
//! plant rows under them or reduce a store to v45.

/// Lets the connection it runs on `INSERT` into the v46 compat views.
///
/// `TEMP` triggers belong to the connection and never reach the store file,
/// which would refuse them (`Store::reject_triggers`).
#[allow(dead_code)]
pub const PLANT_BY_V45_NAMES: &str = "
CREATE TEMP TRIGGER plant_unresolved_texts INSTEAD OF INSERT ON main.unresolved_texts
BEGIN
    INSERT OR IGNORE INTO ledger_text_shapes (head, mid, tail) VALUES (NEW.text, '', '');
    INSERT INTO ledger_texts (id, shape_id, symbol_id, file_id)
        SELECT NEW.id, h.id, 0, 0 FROM ledger_text_shapes h
         WHERE h.head = NEW.text AND h.mid = '' AND h.tail = ''
           AND NOT EXISTS (SELECT 1 FROM ledger_texts t
                            WHERE t.symbol_id = 0 AND t.file_id = 0 AND t.shape_id = h.id);
END;
CREATE TEMP TRIGGER plant_unresolved_rows INSTEAD OF INSERT ON main.unresolved_rows
BEGIN
    INSERT OR IGNORE INTO symbol_texts (text)
        SELECT NEW.source_symbol UNION SELECT NEW.callee_name
         UNION SELECT NEW.receiver WHERE NEW.receiver IS NOT NULL;
    INSERT INTO ledger_rows
        (unresolved_id, source_file_id, source_id, callee_id, reason_id, classification_id,
         receiver_id, valid_from, valid_to)
    VALUES (NEW.unresolved_id, NEW.source_file_id,
            (SELECT id FROM symbol_texts WHERE text = NEW.source_symbol),
            (SELECT id FROM symbol_texts WHERE text = NEW.callee_name),
            NEW.reason_id, NEW.classification_id,
            (SELECT id FROM symbol_texts WHERE text = NEW.receiver),
            NEW.valid_from, NEW.valid_to);
END;
";

/// Undo `Store::migrate_to_v46`: the v45 tables back under their own names,
/// with the rows and ids the views report.
#[allow(dead_code)]
pub const REDUCE_V46_TO_V45: &str = "
CREATE TABLE unresolved_texts_v45 (
    id   INTEGER PRIMARY KEY AUTOINCREMENT,
    text TEXT NOT NULL UNIQUE
);
INSERT INTO unresolved_texts_v45 (id, text) SELECT id, text FROM unresolved_texts ORDER BY id;
CREATE TABLE unresolved_rows_v45 (
    unresolved_id     INTEGER PRIMARY KEY,
    source_file_id    INTEGER NOT NULL REFERENCES paths(id),
    source_symbol     TEXT NOT NULL,
    callee_name       TEXT NOT NULL,
    reason_id         INTEGER NOT NULL REFERENCES unresolved_texts_v45(id),
    classification_id INTEGER NOT NULL REFERENCES unresolved_texts_v45(id),
    receiver          TEXT,
    valid_from        INTEGER NOT NULL,
    valid_to          INTEGER,
    CHECK (valid_to IS NULL OR valid_to > valid_from)
);
INSERT INTO unresolved_rows_v45 SELECT * FROM unresolved_rows ORDER BY unresolved_id;

DROP VIEW generation_unresolved;
DROP VIEW unresolved_rows;
DROP VIEW unresolved_texts;
DROP TABLE ledger_rows;
DROP TABLE ledger_texts;
DROP TABLE ledger_text_shapes;
DROP TABLE symbol_text_sweep;
DROP TABLE symbol_texts;

ALTER TABLE unresolved_texts_v45 RENAME TO unresolved_texts;
ALTER TABLE unresolved_rows_v45 RENAME TO unresolved_rows;
CREATE INDEX idx_unresolved_rows_closed
    ON unresolved_rows(valid_to) WHERE valid_to IS NOT NULL;
CREATE INDEX idx_unresolved_rows_callee ON unresolved_rows(callee_name);
CREATE INDEX idx_unresolved_rows_live_source ON unresolved_rows(source_file_id);
CREATE INDEX idx_unresolved_rows_source_symbol
    ON unresolved_rows(source_symbol) WHERE valid_to IS NULL;
CREATE VIEW generation_unresolved AS
SELECT g.id             AS generation_id,
       u.unresolved_id  AS ordinal,
       p.path           AS source_file,
       u.source_symbol  AS source_symbol,
       u.callee_name    AS callee_name,
       r.text           AS reason,
       c.text           AS classification,
       u.receiver       AS receiver
  FROM unresolved_rows u
  JOIN generations g
    ON g.id >= u.valid_from
   AND (u.valid_to IS NULL OR g.id < u.valid_to)
  JOIN paths p            ON p.id = u.source_file_id
  JOIN unresolved_texts r ON r.id = u.reason_id
  JOIN unresolved_texts c ON c.id = u.classification_id;
PRAGMA user_version = 45;
";
