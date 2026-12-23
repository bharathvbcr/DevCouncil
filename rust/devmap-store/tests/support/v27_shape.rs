//! The schema-27 shape of the relations v28 moved onto payloads and ranges,
//! rebuilt from a store this build created.
//!
//! A reduced store's `extraction_json` still holds the zstd frames v29 wrote
//! (SQL cannot decompress them back). Walking it up exercises exactly what a
//! store re-stamped down from v29 meets: the digest backfill reads the frames
//! through the codec, and the v29 rung re-adds `entry_wiring_json` and fills it
//! from the stored documents.
//!
//! Two test targets reduce a store to an earlier rung by hand
//! (`migration_ladder` for every rung, `store_hardening_without_grammars` for
//! the payload split), and both start from a store this build created, which is
//! v28. Each needs the same first step -- put the flat per-generation tables
//! back -- so it is written once.

/// v40's `payload_route_sites` table, `idx_payload_nodes_name`, and
/// `file_payloads.route_sites_bytes` column.
#[allow(dead_code)]
pub const REDUCE_V40_TO_V39: &str = "DROP TABLE IF EXISTS payload_route_sites;
     DROP INDEX IF EXISTS idx_payload_nodes_name;
     ALTER TABLE file_payloads DROP COLUMN route_sites_bytes;";

/// v39's three generation-scoped package boundary tables.
#[allow(dead_code)]
pub const REDUCE_V39_TO_V38: &str = "DROP TABLE IF EXISTS generation_package_deps;
DROP TABLE IF EXISTS generation_package_members;
DROP TABLE IF EXISTS generation_packages;";

/// v34's `payload_routes` table.
#[allow(dead_code)]
pub const REDUCE_V34_TO_V33: &str = "DROP TABLE IF EXISTS payload_routes;";

/// v33's two generation-keyed precomputed tables and partial indexes.
#[allow(dead_code)]
pub const REDUCE_V33_TO_V32: &str = "DROP INDEX IF EXISTS idx_file_payloads_unconverted;
     DROP INDEX IF EXISTS idx_edge_rows_confidence_mismatch;
     DROP INDEX IF EXISTS idx_edge_rows_missing_resolution;
     DROP TABLE IF EXISTS generation_edge_snapshots;
     DROP TABLE IF EXISTS generation_status_summary;";

/// v32's `ask_fts` virtual table.
#[allow(dead_code)]
pub const REDUCE_V32_TO_V31: &str = "DROP TABLE IF EXISTS ask_fts;";

/// v30's one column on `generations`.
pub const REDUCE_V30_TO_V29: &str = "ALTER TABLE generations DROP COLUMN policy_rule_set;";

/// v29's one column. A store this build created is reduced with [`REDUCE_V30_TO_V29`],
/// this, and then [`REDUCE_V28_TO_V27`]: the columns come off in the reverse of the order
/// the ladder adds them, which is also what makes a re-walked store's column
/// order the fresh store's.
pub const REDUCE_V29_TO_V28: &str = "ALTER TABLE file_payloads DROP COLUMN entry_wiring_json;";

/// Materialise `generation_nodes`, `generation_literals`,
/// `generation_file_rows` and `generation_file_digests` back into the flat
/// tables v27 stored, `file_payloads` without its `payload_digest` and under
/// the identity index v27 had, with the dense per-generation ordinal and generation-scoped
/// full-text rowid v27 used, and restore `nodes_fts_map`. Drops v28's own
/// tables and views.
///
/// `generation_files` is dropped for the length of the swap and put back as
/// `CREATE_SCHEMA_V3` defines it: it names `generation_file_rows`, which SQLite
/// re-parses when a table is renamed into that name.
pub const REDUCE_V28_TO_V27: &str = "DROP INDEX idx_file_payloads_digest_identity;
     ALTER TABLE file_payloads DROP COLUMN payload_digest;
     CREATE UNIQUE INDEX idx_file_payloads_identity
         ON file_payloads(file_id, content_hash, language,
                          COALESCE(grammar_version, ''), COALESCE(analyzer_version, ''));
     CREATE TABLE gn_flat AS
         SELECT generation_id,
                ROW_NUMBER() OVER (PARTITION BY generation_id ORDER BY ordinal) - 1
                    AS ordinal,
                file_id, name, qualified_name, kind, span_start, span_end,
                is_exported, body_exact, body_structural, body_nodes
           FROM generation_nodes;
     CREATE TABLE gl_flat AS SELECT * FROM generation_literals;
     CREATE TABLE gfr_flat AS SELECT * FROM generation_file_rows;
     CREATE TABLE gfd_flat AS SELECT * FROM generation_file_digests;
     DROP VIEW generation_files;
     DROP VIEW generation_nodes;
     DROP VIEW nodes_fts_map;
     DROP VIEW generation_literals;
     DROP VIEW generation_file_rows;
     DROP VIEW generation_file_digests;
     DROP TABLE nodes_fts;
     DROP TABLE payload_nodes;
     DROP TABLE payload_literals;
     DROP TABLE file_rows;
     DROP TABLE digest_rows;
     ALTER TABLE gn_flat RENAME TO generation_nodes;
     ALTER TABLE gl_flat RENAME TO generation_literals;
     ALTER TABLE gfr_flat RENAME TO generation_file_rows;
     ALTER TABLE gfd_flat RENAME TO generation_file_digests;
     CREATE VIEW generation_files AS
     SELECT m.generation_id      AS generation_id,
            m.file_id            AS file_id,
            p.language           AS language,
            p.content_hash       AS content_hash,
            p.parse_outcome_json AS parse_outcome_json,
            p.engine_json        AS engine_json,
            p.extraction_json    AS extraction_json,
            p.grammar_version    AS grammar_version,
            p.analyzer_version   AS analyzer_version
       FROM generation_file_rows m
       JOIN file_payloads p ON p.payload_id = m.payload_id;
     CREATE TABLE nodes_fts_map (
         rowid_ref     INTEGER NOT NULL,
         generation_id INTEGER NOT NULL,
         PRIMARY KEY (generation_id, rowid_ref)
     ) WITHOUT ROWID;
     CREATE VIRTUAL TABLE nodes_fts USING fts5(
         name, qualified_name, path, tokenize='unicode61'
     );
     INSERT INTO nodes_fts_map (rowid_ref, generation_id)
         SELECT (generation_id << 32) | ordinal, generation_id
           FROM generation_nodes;
     INSERT INTO nodes_fts (rowid, name, qualified_name, path)
         SELECT (n.generation_id << 32) | n.ordinal, n.name, n.qualified_name, p.path
           FROM generation_nodes n JOIN paths p ON p.id = n.file_id;";

/// The third part of v47 undone: `generation_dead_symbols` and
/// `payload_clone_blocks` back as tables holding their own text, and the
/// attribution runs gone — they are compressed, so SQL cannot spell them out
/// again, and a generation without bucket rows is one its readers answer from
/// the ledger. A test that needs bucket rows writes them itself.
macro_rules! reduce_v47_generation_copies {
    () => {
        "CREATE TABLE dead_flat AS SELECT * FROM generation_dead_symbols;
         DROP VIEW generation_dead_symbols;
         DROP TABLE dead_reports;
         DROP TABLE dead_lists;
         DROP TABLE dead_labels;
         CREATE TABLE generation_dead_symbols (
             generation_id    INTEGER NOT NULL,
             ordinal          INTEGER NOT NULL,
             file_path        TEXT NOT NULL,
             symbol_name      TEXT NOT NULL,
             confidence       REAL NOT NULL,
             is_exempt        INTEGER NOT NULL,
             exemption_reason TEXT, evidence_sites INTEGER, evidence_path TEXT,
             evidence_byte INTEGER, test_reachability TEXT, test_caller_count INTEGER,
             PRIMARY KEY (generation_id, ordinal)
         ) WITHOUT ROWID;
         INSERT INTO generation_dead_symbols
         SELECT generation_id, ordinal, file_path, symbol_name, confidence, is_exempt,
                exemption_reason, evidence_sites, evidence_path, evidence_byte,
                test_reachability, test_caller_count
           FROM dead_flat;
         DROP TABLE dead_flat;
         CREATE TABLE blocks_flat AS SELECT * FROM payload_clone_blocks;
         DROP VIEW payload_clone_blocks;
         DROP TABLE clone_block_sites;
         DROP TABLE clone_block_kinds;
         CREATE TABLE payload_clone_blocks (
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
         INSERT INTO payload_clone_blocks SELECT * FROM blocks_flat;
         DROP TABLE blocks_flat;
         DROP TABLE attribution_chunks;
"
    };
}

/// The edge and literal half of the v47 reduction, as a literal so that
/// [`REDUCE_V47_TO_V46`] can hold it and a test that walks further down without
/// touching the ledger can run it alone.
macro_rules! reduce_v47_edges_and_literals {
    () => {
        "CREATE TABLE edge_flat AS SELECT * FROM edge_rows;
         DROP VIEW edge_rows;
         DROP VIEW generation_edges;
         DROP TABLE edge_ranges;
         DROP TABLE edge_terms;
         CREATE TABLE edge_rows (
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
         INSERT INTO edge_rows
             (edge_id, source_file_id, target_file_id, source_symbol, target_symbol,
              edge_kind, confidence, resolution, candidate_total, valid_from, valid_to)
         SELECT edge_id, source_file_id, target_file_id, source_symbol, target_symbol,
                edge_kind, confidence, resolution, candidate_total, valid_from, valid_to
           FROM edge_flat ORDER BY edge_id;
         DROP TABLE edge_flat;
         CREATE INDEX idx_edge_rows_source ON edge_rows(source_file_id);
         CREATE INDEX idx_edge_rows_target ON edge_rows(target_file_id);
         CREATE INDEX idx_edge_rows_closed
             ON edge_rows(valid_to) WHERE valid_to IS NOT NULL;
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
         CREATE TABLE literal_flat AS SELECT * FROM payload_literals;
         DROP VIEW payload_literals;
         DROP TABLE literal_sites;
         CREATE TABLE payload_literals (
             payload_id     INTEGER NOT NULL REFERENCES file_payloads(payload_id),
             line           INTEGER NOT NULL,
             span_start     INTEGER NOT NULL,
             value          TEXT NOT NULL,
             qualified_name TEXT NOT NULL,
             symbol_name    TEXT NOT NULL,
             PRIMARY KEY (payload_id, span_start, value, qualified_name)
         ) WITHOUT ROWID;
         INSERT INTO payload_literals
             (payload_id, line, span_start, value, qualified_name, symbol_name)
         SELECT payload_id, line, span_start, value, qualified_name, symbol_name
           FROM literal_flat;
         DROP TABLE literal_flat;
         CREATE INDEX idx_payload_literals_value ON payload_literals (value);
"
    };
}

/// `edge_rows` and `payload_literals` back as tables holding their own text,
/// without the `edge_ranges`, `edge_terms` and `literal_sites` tables v47 put
/// behind them, after the dead lists and clone blocks were put back the same
/// way. The older reductions rebuild or drop those relations as tables, so
/// every walk below v47 starts here. `symbols` stays: the ledger
/// half of the reduction is what drops it.
#[allow(dead_code)]
pub const REDUCE_V47_EDGES_AND_LITERALS: &str = concat!(
    reduce_v47_generation_copies!(),
    reduce_v47_edges_and_literals!()
);

/// v47 undone: edges and literal sites back in the tables v18 and v28 made,
/// with names and labels as text, their indexes back over those tables and the
/// v33 predicates over the `resolution` text; then the symbol dictionary, the
/// ledger's backing table and the two views over it put back into the shape v31
/// left — `unresolved_rows` a table holding `source_symbol` as text, every
/// reason a whole sentence in `unresolved_texts`, and the four indexes and the
/// v22 view over it.
///
/// Edges and literals go first: they are read back through `edge_rows` and
/// `payload_literals`, which need `symbols` until the last of it is copied
/// out. The sentences are refilled from the same expansion
/// `generation_unresolved` applies, so the reduced store reads exactly the
/// ledger the v47 one did.
#[allow(dead_code)]
pub const REDUCE_V47_TO_V46: &str = concat!(
    reduce_v47_generation_copies!(),
    reduce_v47_edges_and_literals!(),
    "         INSERT OR IGNORE INTO unresolved_texts (text)
         SELECT DISTINCT replace(replace(substr(r.text, 2), char(1),
                                         '\\\"' || u.callee_name || '\\\"'),
                                 char(2), p.path)
           FROM unresolved_ledger u
           JOIN paths p            ON p.id = u.source_file_id
           JOIN unresolved_texts r ON r.id = u.reason_id
          WHERE substr(r.text, 1, 1) = char(1);
         CREATE TABLE unresolved_rows_v46 (
             unresolved_id     INTEGER PRIMARY KEY,
             source_file_id    INTEGER NOT NULL REFERENCES paths(id),
             source_symbol     TEXT NOT NULL,
             callee_name       TEXT NOT NULL,
             reason_id         INTEGER NOT NULL REFERENCES unresolved_texts(id),
             classification_id INTEGER NOT NULL REFERENCES unresolved_texts(id),
             receiver          TEXT,
             valid_from        INTEGER NOT NULL,
             valid_to          INTEGER,
             CHECK (valid_to IS NULL OR valid_to > valid_from)
         );
         INSERT INTO unresolved_rows_v46
             (unresolved_id, source_file_id, source_symbol, callee_name,
              reason_id, classification_id, receiver, valid_from, valid_to)
         SELECT u.unresolved_id, u.source_file_id, s.name, u.callee_name,
                CASE WHEN substr(r.text, 1, 1) = char(1)
                     THEN (SELECT x.id FROM unresolved_texts x
                            WHERE x.text = replace(replace(substr(r.text, 2), char(1),
                                                           '\\\"' || u.callee_name || '\\\"'),
                                                   char(2), p.path))
                     ELSE u.reason_id
                END,
                u.classification_id, u.receiver, u.valid_from, u.valid_to
           FROM unresolved_ledger u
           JOIN paths p            ON p.id = u.source_file_id
           JOIN symbols s          ON s.id = u.source_symbol_id
           JOIN unresolved_texts r ON r.id = u.reason_id;
         DROP VIEW generation_unresolved;
         DROP VIEW unresolved_rows;
         DROP TABLE unresolved_ledger;
         DROP TABLE symbols;
         DELETE FROM sqlite_sequence WHERE name = 'symbols';
         ALTER TABLE unresolved_rows_v46 RENAME TO unresolved_rows;
         DELETE FROM unresolved_texts WHERE substr(text, 1, 1) = char(1);
         CREATE INDEX idx_unresolved_rows_closed
             ON unresolved_rows(valid_to) WHERE valid_to IS NOT NULL;
         CREATE INDEX idx_unresolved_rows_callee
             ON unresolved_rows(callee_name);
         CREATE INDEX idx_unresolved_rows_live_source
             ON unresolved_rows(source_file_id);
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
           JOIN unresolved_texts c ON c.id = u.classification_id;"
);
