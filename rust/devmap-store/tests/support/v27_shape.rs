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

/// v40's compact store changes: normalized literals, normalized clone blocks,
/// CSR-only edges (dropping `edge_rows` / `generation_edges`), contentless FTS5,
/// and `store_metadata`. Restores the v39 schema shape (`edge_rows` is created
/// empty here; `migration_ladder` unpacks `generation_edge_snapshots` into it).
#[allow(dead_code)]
pub const REDUCE_V40_TO_V39: &str = "
DROP TABLE IF EXISTS store_metadata;
CREATE TABLE payload_literals (
    payload_id     INTEGER NOT NULL REFERENCES file_payloads(payload_id),
    line           INTEGER NOT NULL,
    span_start     INTEGER NOT NULL,
    value          TEXT NOT NULL,
    qualified_name TEXT,
    symbol_name    TEXT,
    PRIMARY KEY (payload_id, span_start, value)
) WITHOUT ROWID;
INSERT INTO payload_literals (payload_id, line, span_start, value, qualified_name, symbol_name)
SELECT pl.payload_id, pl.line, pl.span_start, pl.value, ls.qualified_name, ls.symbol_name
  FROM payload_literals_norm pl
  LEFT JOIN literal_symbols ls ON ls.symbol_id = pl.symbol_id;
CREATE INDEX idx_payload_literals_value ON payload_literals(value);
CREATE VIEW generation_literals AS
SELECT r.valid_from AS generation_id,
       r.file_id    AS file_id,
       l.line       AS line,
       l.span_start AS span_start,
       l.value      AS value,
       l.qualified_name AS qualified_name,
       l.symbol_name    AS symbol_name
  FROM file_rows r
  JOIN payload_literals l ON l.payload_id = r.payload_id
 WHERE r.valid_to IS NULL;
DROP TABLE payload_literals_norm;
DROP TABLE literal_symbols;
CREATE TABLE payload_clone_blocks_v39 (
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
INSERT INTO payload_clone_blocks_v39 (
    payload_id, ord_in_file, owner_name, owner_qualified_name, block_kind,
    span_start, span_end, body_exact, body_structural, body_nodes, body_sketch
)
SELECT pcb.payload_id, pcb.ord_in_file, o.owner_name, o.owner_qualified_name, k.block_kind,
       pcb.span_start, pcb.span_end, pcb.body_exact, pcb.body_structural, pcb.body_nodes, pcb.body_sketch
  FROM payload_clone_blocks pcb
  JOIN clone_block_owners o ON o.owner_id = pcb.owner_id
  JOIN clone_block_kinds k ON k.kind_id = pcb.kind_id;
DROP TABLE payload_clone_blocks;
ALTER TABLE payload_clone_blocks_v39 RENAME TO payload_clone_blocks;
DROP TABLE clone_block_owners;
DROP TABLE clone_block_kinds;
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
    valid_to        INTEGER
);
CREATE INDEX idx_edge_rows_source ON edge_rows(source_file_id, valid_from);
CREATE INDEX idx_edge_rows_target ON edge_rows(target_file_id, valid_from);
CREATE INDEX idx_edge_rows_closed ON edge_rows(valid_to) WHERE valid_to IS NOT NULL;
CREATE INDEX idx_edge_rows_confidence_mismatch ON edge_rows(valid_from)
 WHERE resolution IS NOT NULL AND CAST(ROUND(confidence * 1000) AS INTEGER) < 0;
CREATE INDEX idx_edge_rows_missing_resolution ON edge_rows(valid_from)
 WHERE resolution IS NULL;
CREATE VIEW generation_edges AS
SELECT g.id              AS generation_id,
       e.edge_id         AS ordinal,
       e.source_file_id  AS source_file_id,
       e.target_file_id  AS target_file_id,
       e.source_symbol   AS source_symbol,
       e.target_symbol   AS target_symbol,
       e.edge_kind       AS edge_kind,
       e.confidence      AS confidence,
       e.resolution      AS resolution,
       e.candidate_total AS candidate_total
  FROM generations g
  JOIN edge_rows e
    ON e.valid_from <= g.id
   AND (e.valid_to IS NULL OR g.id < e.valid_to);
DROP TABLE IF EXISTS nodes_fts;
CREATE VIRTUAL TABLE nodes_fts USING fts5(
    name, qualified_name, path, tokenize='unicode61'
);
INSERT INTO nodes_fts (rowid, name, qualified_name, path)
SELECT (n.payload_id << 24) | n.ord_in_file, n.name, n.qualified_name, p.path
  FROM payload_nodes n
  JOIN file_payloads fp ON fp.payload_id = n.payload_id
  JOIN paths p ON p.id = fp.file_id;
DROP TABLE IF EXISTS ask_fts;
CREATE VIRTUAL TABLE ask_fts USING fts5(
    name,
    qualified_name,
    docstring,
    tokenize='unicode61',
    detail=column
);";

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
