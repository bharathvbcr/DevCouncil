//! The schema-45 names of the relations v47 and v48 turned into views, for tests
//! that plant rows under them or reduce a store to v45.

/// Lets the connection it runs on `INSERT` into the v47 and v48 compat views.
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
CREATE TEMP TRIGGER plant_edge_rows INSTEAD OF INSERT ON main.edge_rows
BEGIN
    INSERT OR IGNORE INTO symbol_texts (text)
        SELECT NEW.source_symbol UNION SELECT NEW.target_symbol;
    INSERT INTO edge_facts
        (edge_id, source_file_id, target_file_id, source_id, target_id, edge_kind, confidence,
         resolution, candidate_total, valid_from, valid_to)
    VALUES (NEW.edge_id, NEW.source_file_id, NEW.target_file_id,
            (SELECT id FROM symbol_texts WHERE text = NEW.source_symbol),
            (SELECT id FROM symbol_texts WHERE text = NEW.target_symbol),
            NEW.edge_kind, NEW.confidence, NEW.resolution, NEW.candidate_total,
            NEW.valid_from, NEW.valid_to);
END;
CREATE TEMP TRIGGER plant_payload_literals INSTEAD OF INSERT ON main.payload_literals
BEGIN
    INSERT OR IGNORE INTO literal_values (text) VALUES (NEW.value);
    INSERT OR IGNORE INTO symbol_texts (text)
        SELECT NEW.qualified_name UNION SELECT NEW.symbol_name;
    INSERT INTO literal_rows (payload_id, span_start, value_id, owner_id, name_id, line)
    VALUES (NEW.payload_id, NEW.span_start,
            (SELECT id FROM literal_values WHERE text = NEW.value),
            (SELECT id FROM symbol_texts WHERE text = NEW.qualified_name),
            (SELECT id FROM symbol_texts WHERE text = NEW.symbol_name), NEW.line);
END;
CREATE TEMP TRIGGER plant_dead_symbols INSTEAD OF INSERT ON main.generation_dead_symbols
BEGIN
    INSERT OR IGNORE INTO paths (path) VALUES (NEW.file_path);
    INSERT OR IGNORE INTO dead_labels (text)
        SELECT NEW.exemption_reason WHERE NEW.exemption_reason IS NOT NULL
         UNION SELECT NEW.evidence_path WHERE NEW.evidence_path IS NOT NULL
         UNION SELECT NEW.test_reachability WHERE NEW.test_reachability IS NOT NULL;
    INSERT OR IGNORE INTO dead_lists VALUES (NEW.generation_id, NEW.generation_id);
    INSERT INTO dead_reports
    VALUES ((SELECT list_id FROM dead_lists WHERE generation_id = NEW.generation_id), NEW.ordinal,
            (SELECT id FROM paths WHERE path = NEW.file_path),
            NEW.symbol_name, NEW.confidence, NEW.is_exempt,
            (SELECT id FROM dead_labels WHERE text = NEW.exemption_reason), NEW.evidence_sites,
            (SELECT id FROM dead_labels WHERE text = NEW.evidence_path), NEW.evidence_byte,
            (SELECT id FROM dead_labels WHERE text = NEW.test_reachability),
            NEW.test_caller_count);
END;
";

macro_rules! v50_to_v49 {
    () => {
        "
        PRAGMA foreign_keys = OFF;
        DROP VIEW IF EXISTS generation_unresolved;
        DROP VIEW IF EXISTS unresolved_texts;
        DROP INDEX IF EXISTS idx_ledger_texts_key;
        CREATE TABLE ledger_texts_v49 (
            id        INTEGER PRIMARY KEY AUTOINCREMENT,
            shape_id  INTEGER NOT NULL REFERENCES ledger_text_shapes(id),
            symbol_id INTEGER NOT NULL,
            file_id   INTEGER NOT NULL,
            UNIQUE (symbol_id, file_id, shape_id)
        );
        INSERT INTO ledger_texts_v49 (id, shape_id, symbol_id, file_id)
        SELECT id, shape_id, symbol_id, file_id
          FROM ledger_texts
         ORDER BY id;
        DROP TABLE ledger_texts;
        ALTER TABLE ledger_texts_v49 RENAME TO ledger_texts;
        CREATE VIEW unresolved_texts AS
        SELECT t.id AS id,
               CASE WHEN t.symbol_id = 0 THEN h.head
                    ELSE h.head || (SELECT s.text FROM symbol_texts s WHERE s.id = t.symbol_id)
                         || h.mid || (SELECT p.path FROM paths p WHERE p.id = t.file_id) || h.tail
               END AS text
          FROM ledger_texts t
          LEFT JOIN ledger_text_shapes h ON h.id = t.shape_id;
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
        PRAGMA user_version = 49;
"
    };
}

macro_rules! v49_to_v48 {
    () => {
        "
        CREATE TABLE generation_god_nodes_v48 (
            generation_id INTEGER NOT NULL,
            file_id       INTEGER NOT NULL,
            id            TEXT NOT NULL,
            degree        INTEGER NOT NULL,
            fan_in        INTEGER NOT NULL,
            fan_out       INTEGER NOT NULL,
            body_nodes    INTEGER,
            byte_span     INTEGER
        );
        INSERT INTO generation_god_nodes_v48
            (generation_id, file_id, id, degree, fan_in, fan_out, body_nodes, byte_span)
        SELECT generation_id, file_id, id, degree, fan_in, fan_out, body_nodes, byte_span
          FROM generation_god_nodes;
        DROP VIEW generation_god_nodes;
        DROP INDEX idx_generation_god_nodes_rank;
        DROP INDEX idx_generation_god_nodes_file;
        ALTER TABLE generation_god_nodes_v48 RENAME TO generation_god_nodes;
        CREATE INDEX IF NOT EXISTS idx_generation_god_nodes_rank
            ON generation_god_nodes(generation_id, degree DESC);
        CREATE INDEX IF NOT EXISTS idx_generation_god_nodes_file
            ON generation_god_nodes(generation_id, file_id);
        DROP TABLE god_node_reports;
        DROP TABLE god_node_lists;
        ALTER TABLE payload_nodes DROP COLUMN is_test_scoped;
        PRAGMA user_version = 48;
"
    };
}

macro_rules! v48_to_v47 {
    () => {
        "
        CREATE TABLE dead_symbols_v47 (
            generation_id     INTEGER NOT NULL,
            ordinal           INTEGER NOT NULL,
            file_path         TEXT NOT NULL,
            symbol_name       TEXT NOT NULL,
            confidence        REAL NOT NULL,
            is_exempt         INTEGER NOT NULL,
            exemption_reason  TEXT,
            evidence_sites    INTEGER,
            evidence_path     TEXT,
            evidence_byte     INTEGER,
            test_reachability TEXT,
            test_caller_count INTEGER,
            PRIMARY KEY (generation_id, ordinal)
        ) WITHOUT ROWID;
        INSERT INTO dead_symbols_v47 SELECT * FROM generation_dead_symbols ORDER BY 1, 2;
        DROP VIEW generation_dead_symbols;
        ALTER TABLE dead_symbols_v47 RENAME TO generation_dead_symbols;
        DROP TABLE dead_reports;
        DROP TABLE dead_lists;
        DROP TABLE dead_labels;
        DROP TABLE attribution_chunks;
        PRAGMA user_version = 47;
"
    };
}

macro_rules! v47_to_v45 {
    () => {
        "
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
CREATE TABLE edge_rows_v45 (
    edge_id         INTEGER PRIMARY KEY,
    source_file_id  INTEGER NOT NULL REFERENCES paths(id),
    target_file_id  INTEGER NOT NULL REFERENCES paths(id),
    source_symbol   TEXT NOT NULL,
    target_symbol   TEXT NOT NULL,
    edge_kind       TEXT NOT NULL,
    confidence      REAL NOT NULL,
    resolution      TEXT,
    candidate_total INTEGER,
    valid_from      INTEGER NOT NULL,
    valid_to        INTEGER,
    CHECK (valid_to IS NULL OR valid_to > valid_from)
);
INSERT INTO edge_rows_v45 SELECT * FROM edge_rows ORDER BY edge_id;
CREATE TABLE payload_literals_v45 (
    payload_id     INTEGER NOT NULL REFERENCES file_payloads(payload_id),
    line           INTEGER NOT NULL,
    span_start     INTEGER NOT NULL,
    value          TEXT NOT NULL,
    qualified_name TEXT NOT NULL,
    symbol_name    TEXT NOT NULL,
    PRIMARY KEY (payload_id, span_start, value, qualified_name)
) WITHOUT ROWID;
INSERT INTO payload_literals_v45 SELECT * FROM payload_literals;
CREATE TABLE payload_clone_blocks_v45 (
    payload_id           INTEGER NOT NULL REFERENCES file_payloads(payload_id),
    ord_in_file          INTEGER NOT NULL CHECK (ord_in_file >= 0),
    owner_name           TEXT NOT NULL,
    owner_qualified_name TEXT NOT NULL,
    block_kind           TEXT NOT NULL,
    span_start           INTEGER NOT NULL,
    span_end             INTEGER NOT NULL,
    body_exact           INTEGER NOT NULL,
    body_structural      INTEGER NOT NULL,
    body_nodes           INTEGER NOT NULL,
    body_sketch          BLOB,
    PRIMARY KEY (payload_id, ord_in_file)
) WITHOUT ROWID;
INSERT INTO payload_clone_blocks_v45 SELECT * FROM payload_clone_blocks;

DROP VIEW generation_edges;
DROP VIEW edge_rows;
DROP TABLE edge_facts;
DROP VIEW generation_literals;
DROP VIEW payload_literals;
DROP TABLE literal_rows;
DROP TABLE literal_values;
DROP VIEW payload_clone_blocks;
DROP TABLE clone_block_rows;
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
ALTER TABLE edge_rows_v45 RENAME TO edge_rows;
CREATE INDEX idx_edge_rows_source ON edge_rows(source_file_id);
CREATE INDEX idx_edge_rows_target ON edge_rows(target_file_id);
CREATE INDEX idx_edge_rows_closed ON edge_rows(valid_to) WHERE valid_to IS NOT NULL;
CREATE INDEX idx_edge_rows_confidence_mismatch
    ON edge_rows(valid_from)
 WHERE valid_to IS NULL AND resolution IS NOT NULL
   AND CAST(ROUND(confidence * 1000) AS INTEGER) != CASE resolution
       WHEN 'SameFile' THEN 1000
       WHEN 'SamePackage' THEN 1000
       WHEN 'ImportScoped' THEN 1000
       WHEN 'ReceiverType' THEN 1000
       WHEN 'LanguageServer' THEN 900
       WHEN 'UniqueGlobal' THEN 900
       WHEN 'AmbiguousGlobal' THEN 200
       WHEN 'LanguageServerDispatch' THEN 200
       WHEN 'Dispatch' THEN 400
       WHEN 'Unresolved' THEN 200
       WHEN 'Structural' THEN 1000
       ELSE -1 END;

CREATE INDEX idx_edge_rows_missing_resolution
    ON edge_rows(valid_from)
 WHERE valid_to IS NULL AND resolution IS NULL;
CREATE VIEW generation_edges AS
SELECT g.id            AS generation_id,
       e.edge_id       AS ordinal,
       e.source_file_id  AS source_file_id,
       e.target_file_id  AS target_file_id,
       e.source_symbol   AS source_symbol,
       e.target_symbol   AS target_symbol,
       e.edge_kind       AS edge_kind,
       e.confidence      AS confidence,
       e.resolution      AS resolution,
       e.candidate_total AS candidate_total
  FROM edge_rows e
  JOIN generations g
    ON g.id >= e.valid_from
   AND (e.valid_to IS NULL OR g.id < e.valid_to);
ALTER TABLE payload_literals_v45 RENAME TO payload_literals;
CREATE INDEX idx_payload_literals_value ON payload_literals (value);
ALTER TABLE payload_clone_blocks_v45 RENAME TO payload_clone_blocks;
CREATE VIEW generation_literals AS
SELECT g.id          AS generation_id,
       r.file_id     AS file_id,
       l.line        AS line,
       l.span_start  AS span_start,
       l.value       AS value,
       l.qualified_name AS qualified_name,
       l.symbol_name AS symbol_name
  FROM file_rows r
  JOIN generations g
    ON g.id >= r.valid_from
   AND (r.valid_to IS NULL OR g.id < r.valid_to)
  JOIN payload_literals l ON l.payload_id = r.payload_id;
CREATE TABLE delta_bucket_deps (
    bucket_id INTEGER NOT NULL,
    file_id INTEGER NOT NULL,
    PRIMARY KEY (bucket_id, file_id)
) WITHOUT ROWID;
PRAGMA user_version = 45;
"
    };
}

/// Undo `Store::migrate_to_v50`: restore `ledger_texts`'s `AUTOINCREMENT`
/// primary key and inline `UNIQUE` constraint and drop `idx_ledger_texts_key`.
#[allow(dead_code)]
pub const REDUCE_V50_TO_V49: &str = v50_to_v49!();

/// Undo `Store::migrate_to_v49`: materialise `generation_god_nodes` back into
/// the v48 table and indexes, drop `god_node_reports` and `god_node_lists`, and
/// drop `payload_nodes.is_test_scoped`.
#[allow(dead_code)]
pub const REDUCE_V49_TO_V48: &str = v49_to_v48!();

/// Undo `Store::migrate_to_v48`, except for the attribution buckets: SQL cannot
/// open a compressed run, so the v47 table stays empty, as it is in a store that
/// has none.
#[allow(dead_code)]
pub const REDUCE_V48_TO_V47: &str = v48_to_v47!();

/// Undo `Store::migrate_to_v47`: the v45 tables back under their own names,
/// with the rows and ids the views report.
#[allow(dead_code)]
pub const REDUCE_V47_TO_V45: &str = v47_to_v45!();

/// All of the above, for a store at the current schema.
#[allow(dead_code)]
pub const REDUCE_TO_V45: &str = concat!(v50_to_v49!(), v49_to_v48!(), v48_to_v47!(), v47_to_v45!());
