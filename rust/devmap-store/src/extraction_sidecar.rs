//! Optional, rebuildable zstd-dictionary sidecar cache (`extraction-payloads.zst`)
//! for stripped [`Extraction`] payloads.
//!
//! At schema 48, `file_payloads.extraction_json` remains a valid dictionary-less
//! zstd-1 JSON frame so all schema-48 readers (`Waylode/GitPulse`, `Manvi`,
//! `Jarvis`, `Vani`) continue opening `devmap.sqlite` without changes. For
//! file-backed stores, `file_payloads.extraction_json` stores a minimal sentinel
//! frame (`{"_devmap_sidecar":1}`), while the stripped extraction payload (with
//! relationalized `symbols`, `clone_blocks`, and `literals` removed and compact
//! `symbol_extras` and `cfg_test_literal_offsets` retained) is stored in
//! `extraction-payloads.zst` beside `devmap.sqlite`, compressed with a trained
//! zstd dictionary and keyed by `(payload_id, payload_digest)`.
//!
//! # Container Format (`DMEXT001`)
//!
//! ```text
//! Header (32 bytes):
//!   magic:        [u8; 8] = b"DMEXT001"
//!   version:      u32 LE  = 1
//!   flags:        u32 LE  = 0
//!   dict_len:     u32 LE
//!   entry_count:  u32 LE
//!   index_offset: u64 LE
//! Dictionary:
//!   dict_bytes:   [u8; dict_len]
//! Frames (concatenated starting at 32 + dict_len):
//!   zstd frames compressed with `dict_bytes` and checksums enabled
//! Index table (starting at `index_offset`, 40 bytes per entry, sorted by key):
//!   payload_id:       i64 LE
//!   payload_digest:   [u8; 16]
//!   frame_offset:     u64 LE
//!   frame_len:        u32 LE
//!   uncompressed_len: u32 LE
//! Footer (32 bytes at EOF):
//!   sha256: [u8; 32] over bytes [0 .. EOF - 32]
//! ```

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

use devmap_extract::model::{
    BodySignature, ExtractedCloneBlock, ExtractedLiteral, ExtractedSymbol, Extraction, Span,
    SymbolKind, SHINGLE_SKETCH_LEN,
};
use rayon::prelude::*;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::db::refusal;
use crate::payload_codec::{compress_document, MAX_DOCUMENT_BYTES};

/// File name of the optional extraction payload sidecar beside `devmap.sqlite`.
pub const EXTRACTION_PAYLOADS_SIDECAR_NAME: &str = "extraction-payloads.zst";

/// Prefix for atomic temp files written beside `extraction-payloads.zst`.
const SIDECAR_TEMP_PREFIX: &str = "extraction-payloads.zst.tmp.";

/// Minimal valid JSON sentinel stored (zstd-1 compressed, dictionary-less) in
/// `file_payloads.extraction_json` when the stripped payload lives in
/// `extraction-payloads.zst`.
pub const SIDECAR_SENTINEL_JSON: &str = r#"{"_devmap_sidecar":1}"#;

const SIDECAR_MAGIC: &[u8; 8] = b"DMEXT001";
const SIDECAR_VERSION: u32 = 1;
const HEADER_LEN: usize = 32;
const INDEX_ENTRY_LEN: usize = 40;
const FOOTER_LEN: usize = 32;
const MAX_DICT_BYTES: usize = 1024 * 1024;
const TRAINED_DICT_BYTES: usize = 112 * 1024;
const SIDECAR_ZSTD_LEVEL: i32 = 6;
const MIN_TRAIN_SAMPLES: usize = 8;
const MIN_TRAIN_BYTES: usize = 16 * 1024;
const MAX_TRAIN_SAMPLES: usize = 256;
const MAX_TRAIN_TOTAL_BYTES: usize = 4 * 1024 * 1024;

static SIDECAR_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
static SENTINEL_FRAME: OnceLock<Vec<u8>> = OnceLock::new();

/// Static fallback raw dictionary containing frequent DevMap extraction JSON
/// keys and punctuation for tiny stores with too few samples to train a corpus
/// dictionary.
const FALLBACK_DEV_JSON_DICT: &[u8] = br#"{"extraction":{"file_path":"","language":"rust","content_hash":0,"engine":"TreeSitter","parse_outcome":"Clean","symbols":[],"imports":[],"calls":[],"exports":[],"references":[],"diagnostics":[],"routes":[],"wiring":[],"local_bindings":[],"scope_locals":[]},"symbol_extras":[],"cfg_test_literal_offsets":[]}{"name":"","kind":"Call","span":{"start_byte":0,"end_byte":0},"enclosing_symbol":"","receiver_expr":"","assigned_to":"","access_mode":"read","callee_name":"","callee_path":"","start_byte":0,"scope":"","declared_type":"","initializer":"","held_by":"","raw_import":"","module_specifier":"","imported_names":[],"local_names":[],"alias":null,"is_type_only":false,"o":0,"d":"","s":"","p":"","r":"","n":"","t":true}"#;

/// Resolve the local extraction payloads sidecar path for a store at `db_path`.
///
/// For `.devcouncil/codeintel/devmap.sqlite`, this returns
/// `.devcouncil/codeintel/extraction-payloads.zst`.
pub fn extraction_payloads_sidecar_path(db_path: &Path) -> Option<PathBuf> {
    let parent = db_path.parent()?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    Some(parent.join(EXTRACTION_PAYLOADS_SIDECAR_NAME))
}

/// Cached dictionary-less zstd-1 frame containing [`SIDECAR_SENTINEL_JSON`].
pub(crate) fn sidecar_sentinel_frame() -> rusqlite::Result<&'static [u8]> {
    if let Some(frame) = SENTINEL_FRAME.get() {
        return Ok(frame.as_slice());
    }
    let frame = compress_document(SIDECAR_SENTINEL_JSON)?;
    Ok(SENTINEL_FRAME.get_or_init(|| frame).as_slice())
}

/// Whether `json` is the compact sidecar sentinel written into
/// `file_payloads.extraction_json`.
pub(crate) fn is_sidecar_sentinel_json(json: &str) -> bool {
    json == SIDECAR_SENTINEL_JSON
}

/// Whether a raw SQLite `extraction_json` value (either a zstd-1 sentinel BLOB
/// or an unconverted TEXT sentinel) represents a sidecar-backed payload.
pub(crate) fn is_sidecar_sentinel_value(
    val: rusqlite::types::ValueRef<'_>,
    sentinel_frame: &[u8],
) -> bool {
    match val {
        rusqlite::types::ValueRef::Blob(b) => b == sentinel_frame,
        rusqlite::types::ValueRef::Text(t) => t == SIDECAR_SENTINEL_JSON.as_bytes(),
        _ => false,
    }
}

/// Extract the `entry_wiring_json` array from a stripped sidecar payload JSON
/// (where `wiring` sits under the nested `extraction` object).
pub(crate) fn entry_wiring_of_stripped_json(
    stripped_json: &str,
    what: &str,
) -> rusqlite::Result<String> {
    #[derive(Deserialize)]
    struct Envelope {
        extraction: Inner,
    }
    #[derive(Deserialize)]
    struct Inner {
        #[serde(default)]
        wiring: Vec<devmap_extract::model::WiringAnnotation>,
    }
    let env: Envelope = serde_json::from_str(stripped_json).map_err(|error| {
        crate::db::refusal(format!(
            "stored sidecar extraction for {what} is not valid JSON: {error}"
        ))
    })?;
    let entry: Vec<devmap_extract::model::WiringAnnotation> = env
        .extraction
        .wiring
        .into_iter()
        .filter(|ann| ann.kind == devmap_extract::model::WiringKind::RuntimeEntryPoint)
        .collect();
    serde_json::to_string(&entry).map_err(|error| {
        crate::db::refusal(format!(
            "entry wiring for {what} failed to serialize: {error}"
        ))
    })
}

/// Non-relationalized fields of an [`ExtractedSymbol`] retained in the sidecar
/// so full [`Extraction`] structs rehydrate losslessly from `payload_nodes`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SymbolExtra {
    #[serde(rename = "o")]
    pub ord: usize,
    #[serde(rename = "d", default, skip_serializing_if = "Option::is_none")]
    pub docstring: Option<String>,
    #[serde(rename = "s", default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(rename = "p", default, skip_serializing_if = "Option::is_none")]
    pub parent_symbol: Option<String>,
    #[serde(rename = "r", default, skip_serializing_if = "Option::is_none")]
    pub return_type: Option<String>,
    #[serde(rename = "n", default, skip_serializing_if = "Option::is_none")]
    pub php_namespace: Option<String>,
    #[serde(rename = "t", default, skip_serializing_if = "std::ops::Not::not")]
    pub is_test_scoped: bool,
}

/// Stripped extraction document stored inside `extraction-payloads.zst`.
///
/// `extraction.symbols`, `extraction.clone_blocks`, and `extraction.literals`
/// are emptied before serialization; they are rehydrated from `payload_nodes`,
/// `clone_block_rows`, and `literal_rows` combined with `symbol_extras` and
/// `cfg_test_literal_offsets`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StrippedExtractionPayload {
    pub extraction: Extraction,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub symbol_extras: Vec<SymbolExtra>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cfg_test_literal_offsets: Vec<usize>,
}

/// Build a [`StrippedExtractionPayload`] from a durable [`Extraction`] (with
/// `source_code` already cleared and secret literals withheld).
#[cfg(feature = "parse")]
pub(crate) fn strip_durable_extraction(mut durable: Extraction) -> StrippedExtractionPayload {
    durable.source_code = None;
    let mut symbol_extras = Vec::new();
    for (ord, sym) in durable.symbols.iter().enumerate() {
        if sym.docstring.is_some()
            || sym.signature.is_some()
            || sym.parent_symbol.is_some()
            || sym.return_type.is_some()
            || sym.php_namespace.is_some()
            || sym.is_test_scoped
        {
            symbol_extras.push(SymbolExtra {
                ord,
                docstring: sym.docstring.clone(),
                signature: sym.signature.clone(),
                parent_symbol: sym.parent_symbol.clone(),
                return_type: sym.return_type.clone(),
                php_namespace: sym.php_namespace.clone(),
                is_test_scoped: sym.is_test_scoped,
            });
        }
    }
    let mut cfg_test_literal_offsets: Vec<usize> = durable
        .literals
        .iter()
        .filter(|lit| {
            lit.in_cfg_test && !lit.value.is_empty() && !lit.value.as_bytes().contains(&0)
        })
        .map(|lit| lit.start_byte)
        .collect();
    cfg_test_literal_offsets.sort_unstable();
    cfg_test_literal_offsets.dedup();

    durable.symbols.clear();
    durable.clone_blocks.clear();
    durable.literals.clear();

    StrippedExtractionPayload {
        extraction: durable,
        symbol_extras,
        cfg_test_literal_offsets,
    }
}

/// Compute the 16-byte `payload_digest` for a stripped payload plus the
/// relationalized fields of `extraction` so any change in symbols, clone
/// blocks, or literals produces a distinct digest without serializing the full
/// unstripped extraction JSON.
#[cfg(feature = "parse")]
pub(crate) fn stripped_payload_digest(
    parse_outcome_json: &str,
    engine_json: &str,
    stripped_json: &str,
    extraction: &Extraction,
) -> [u8; 16] {
    let mut hasher = Sha256::new();
    for document in [parse_outcome_json, engine_json, stripped_json] {
        hasher.update((document.len() as u64).to_le_bytes());
        hasher.update(document.as_bytes());
    }
    hasher.update((extraction.symbols.len() as u64).to_le_bytes());
    for sym in &extraction.symbols {
        hasher.update((sym.name.len() as u64).to_le_bytes());
        hasher.update(sym.name.as_bytes());
        hasher.update((sym.qualified_name.len() as u64).to_le_bytes());
        hasher.update(sym.qualified_name.as_bytes());
        hasher.update(sym.kind.as_str().as_bytes());
        hasher.update((sym.span.start_byte as u64).to_le_bytes());
        hasher.update((sym.span.end_byte as u64).to_le_bytes());
        hasher.update([sym.is_exported as u8]);
        if let Some(sig) = sym.body_signature {
            hasher.update([1u8]);
            hasher.update(sig.exact.to_le_bytes());
            hasher.update(sig.structural.to_le_bytes());
            hasher.update(sig.nodes.to_le_bytes());
            if let Some(sketch) = sig.sketch {
                hasher.update([1u8]);
                for v in sketch {
                    hasher.update(v.to_le_bytes());
                }
            } else {
                hasher.update([0u8]);
            }
        } else {
            hasher.update([0u8]);
        }
    }
    hasher.update((extraction.clone_blocks.len() as u64).to_le_bytes());
    for block in &extraction.clone_blocks {
        hasher.update((block.owner_qualified_name.len() as u64).to_le_bytes());
        hasher.update(block.owner_qualified_name.as_bytes());
        hasher.update((block.block_kind.len() as u64).to_le_bytes());
        hasher.update(block.block_kind.as_bytes());
        hasher.update((block.span.start_byte as u64).to_le_bytes());
        hasher.update((block.span.end_byte as u64).to_le_bytes());
        hasher.update(block.exact.to_le_bytes());
        hasher.update(block.structural.to_le_bytes());
        hasher.update(block.nodes.to_le_bytes());
    }
    hasher.update((extraction.literals.len() as u64).to_le_bytes());
    for lit in &extraction.literals {
        hasher.update((lit.start_byte as u64).to_le_bytes());
        hasher.update(lit.line.to_le_bytes());
        hasher.update((lit.value.len() as u64).to_le_bytes());
        hasher.update(lit.value.as_bytes());
    }
    let mut digest = [0u8; 16];
    digest.copy_from_slice(&hasher.finalize()[..16]);
    digest
}

fn decode_sketch(blob: Option<Vec<u8>>) -> Option<[u32; SHINGLE_SKETCH_LEN]> {
    let bytes = blob?;
    if bytes.len() != SHINGLE_SKETCH_LEN * 4 {
        return None;
    }
    let mut out = [0u32; SHINGLE_SKETCH_LEN];
    for (slot, chunk) in out.iter_mut().zip(bytes.as_chunks::<4>().0) {
        *slot = u32::from_le_bytes(*chunk);
    }
    Some(out)
}

/// Relational rows fetched from SQLite under the connection guard so
/// rehydration can run off-lock on Rayon.
#[derive(Debug, Default)]
pub(crate) struct RelationalPayloadRows {
    pub symbols: Vec<ExtractedSymbol>,
    pub clone_blocks: Vec<ExtractedCloneBlock>,
    pub literals: Vec<ExtractedLiteral>,
}

/// Fetch `payload_nodes`, `clone_block_rows`, and `literal_rows` for
/// `payload_id`. When `symbols_only` is `true`, skips `clone_block_rows` and
/// `literal_rows` (used by `load_delta_analysis_extractions_projected` for
/// liveness-only files).
pub(crate) fn fetch_relational_rows(
    conn: &Connection,
    payload_id: i64,
    symbols_only: bool,
) -> rusqlite::Result<RelationalPayloadRows> {
    let mut symbols = Vec::new();
    {
        let mut stmt = conn.prepare_cached(
            "SELECT name, qualified_name, kind, span_start, span_end, is_exported,
                    body_exact, body_structural, body_nodes, body_sketch
               FROM payload_nodes
              WHERE payload_id = ?1
              ORDER BY ord_in_file ASC",
        )?;
        let rows = stmt.query_map(params![payload_id], |row| {
            let name: String = row.get(0)?;
            let qualified_name: String = row.get(1)?;
            let kind_str: String = row.get(2)?;
            let span_start: i64 = row.get(3)?;
            let span_end: i64 = row.get(4)?;
            let is_exported: i32 = row.get(5)?;
            let body_exact: Option<i64> = row.get(6)?;
            let body_structural: Option<i64> = row.get(7)?;
            let body_nodes: Option<i64> = row.get(8)?;
            let body_sketch: Option<Vec<u8>> = row.get(9)?;
            let kind = SymbolKind::from_persisted(&kind_str).ok_or_else(|| {
                refusal(format!(
                    "payload_nodes row for payload {payload_id} has unknown symbol kind {kind_str:?}"
                ))
            })?;
            let body_signature = match (body_exact, body_structural, body_nodes) {
                (Some(exact), Some(structural), Some(nodes)) => Some(BodySignature {
                    exact: exact as u64,
                    structural: structural as u64,
                    nodes: u32::try_from(nodes).unwrap_or(0),
                    sketch: decode_sketch(body_sketch),
                }),
                _ => None,
            };
            Ok(ExtractedSymbol {
                name,
                qualified_name,
                kind,
                span: Span {
                    start_byte: usize::try_from(span_start).unwrap_or(0),
                    end_byte: usize::try_from(span_end).unwrap_or(0),
                },
                is_exported: is_exported != 0,
                docstring: None,
                signature: None,
                parent_symbol: None,
                body_signature,
                declaration_hash: None,
                return_type: None,
                php_namespace: None,
                is_test_scoped: false,
            })
        })?;
        for row in rows {
            symbols.push(row?);
        }
    }

    if symbols_only {
        return Ok(RelationalPayloadRows {
            symbols,
            clone_blocks: Vec::new(),
            literals: Vec::new(),
        });
    }

    let mut clone_blocks = Vec::new();
    {
        let mut stmt = conn.prepare_cached(
            "SELECT tn.text, to_.text, cb.block_kind, cb.span_start, cb.span_end,
                    cb.body_exact, cb.body_structural, cb.body_nodes, cb.body_sketch
               FROM clone_block_rows cb
               JOIN symbol_texts tn ON tn.id = cb.name_id
               JOIN symbol_texts to_ ON to_.id = cb.owner_id
              WHERE cb.payload_id = ?1
              ORDER BY cb.ord_in_file ASC",
        )?;
        let rows = stmt.query_map(params![payload_id], |row| {
            let owner_name: String = row.get(0)?;
            let owner_qualified_name: String = row.get(1)?;
            let block_kind: String = row.get(2)?;
            let span_start: i64 = row.get(3)?;
            let span_end: i64 = row.get(4)?;
            let body_exact: i64 = row.get(5)?;
            let body_structural: i64 = row.get(6)?;
            let body_nodes: i64 = row.get(7)?;
            let body_sketch: Option<Vec<u8>> = row.get(8)?;
            Ok(ExtractedCloneBlock {
                owner_name,
                owner_qualified_name,
                block_kind,
                span: Span {
                    start_byte: usize::try_from(span_start).unwrap_or(0),
                    end_byte: usize::try_from(span_end).unwrap_or(0),
                },
                exact: body_exact as u64,
                structural: body_structural as u64,
                nodes: u32::try_from(body_nodes).unwrap_or(0),
                sketch: decode_sketch(body_sketch),
            })
        })?;
        for row in rows {
            clone_blocks.push(row?);
        }
    }

    let mut literals = Vec::new();
    {
        let mut stmt = conn.prepare_cached(
            "SELECT lv.text, lr.span_start, lr.line, to_.text, tn.text
               FROM literal_rows lr
               JOIN literal_values lv ON lv.id = lr.value_id
               JOIN symbol_texts to_ ON to_.id = lr.owner_id
               JOIN symbol_texts tn ON tn.id = lr.name_id
              WHERE lr.payload_id = ?1
              ORDER BY lr.span_start ASC, lr.line ASC, lr.value_id ASC",
        )?;
        let rows = stmt.query_map(params![payload_id], |row| {
            let value: String = row.get(0)?;
            let span_start: i64 = row.get(1)?;
            let line: i64 = row.get(2)?;
            let enclosing_qualified_name: String = row.get(3)?;
            let enclosing_name: String = row.get(4)?;
            Ok(ExtractedLiteral {
                value,
                start_byte: usize::try_from(span_start).unwrap_or(0),
                line: u32::try_from(line).unwrap_or(0),
                enclosing_qualified_name,
                enclosing_name,
                in_cfg_test: false,
            })
        })?;
        for row in rows {
            literals.push(row?);
        }
    }

    Ok(RelationalPayloadRows {
        symbols,
        clone_blocks,
        literals,
    })
}

/// Metadata from `file_payloads` used to synthesize a valid [`Extraction`]
/// from relational SQLite tables when `extraction-payloads.zst` is absent
/// (for example on a store unpacked by `devmap cache pull`).
#[derive(Debug, Clone)]
pub(crate) struct RelationalPayloadMeta {
    pub language: String,
    pub content_hash: u64,
    pub parse_outcome_json: String,
    pub engine_json: String,
    pub entry_wiring_json: Option<String>,
}

/// Rehydrate a minimal, valid [`Extraction`] solely from SQLite relational
/// tables when the optional `extraction-payloads.zst` sidecar is absent or
/// missing an entry.
pub(crate) fn rehydrate_relational_only(
    path: &str,
    meta: RelationalPayloadMeta,
    rows: RelationalPayloadRows,
) -> rusqlite::Result<Extraction> {
    let engine: devmap_extract::model::ExtractionEngine = serde_json::from_str(&meta.engine_json)
        .map_err(|error| {
        crate::db::refusal(format!("stored engine_json for {path} is invalid: {error}"))
    })?;
    let parse_outcome: devmap_extract::model::ParseOutcome =
        serde_json::from_str(&meta.parse_outcome_json).map_err(|error| {
            crate::db::refusal(format!(
                "stored parse_outcome_json for {path} is invalid: {error}"
            ))
        })?;
    let wiring: Vec<devmap_extract::model::WiringAnnotation> = meta
        .entry_wiring_json
        .as_deref()
        .and_then(|json| serde_json::from_str(json).ok())
        .unwrap_or_default();
    let base: Extraction = serde_json::from_value(serde_json::json!({
        "file_path": path,
        "language": meta.language,
        "content_hash": meta.content_hash,
        "engine": engine,
        "parse_outcome": parse_outcome,
        "symbols": [],
        "imports": [],
        "calls": [],
        "wiring": wiring,
    }))
    .map_err(|error| {
        crate::db::refusal(format!(
            "failed to synthesize relational extraction for {path}: {error}"
        ))
    })?;
    let stripped = StrippedExtractionPayload {
        extraction: base,
        symbol_extras: Vec::new(),
        cfg_test_literal_offsets: Vec::new(),
    };
    Ok(rehydrate_from_rows(stripped, rows))
}

/// Rehydrate a full [`Extraction`] from a [`StrippedExtractionPayload`] and its
/// relational SQLite rows.
pub(crate) fn rehydrate_from_rows(
    mut stripped: StrippedExtractionPayload,
    mut rows: RelationalPayloadRows,
) -> Extraction {
    for extra in stripped.symbol_extras {
        if let Some(sym) = rows.symbols.get_mut(extra.ord) {
            sym.docstring = extra.docstring;
            sym.signature = extra.signature;
            sym.parent_symbol = extra.parent_symbol;
            sym.return_type = extra.return_type;
            sym.php_namespace = extra.php_namespace;
            sym.is_test_scoped = extra.is_test_scoped;
        }
    }
    if !stripped.cfg_test_literal_offsets.is_empty() {
        for lit in &mut rows.literals {
            if stripped
                .cfg_test_literal_offsets
                .binary_search(&lit.start_byte)
                .is_ok()
            {
                lit.in_cfg_test = true;
            }
        }
    }
    stripped.extraction.symbols = rows.symbols;
    stripped.extraction.clone_blocks = rows.clone_blocks;
    stripped.extraction.literals = rows.literals;
    stripped.extraction
}

/// Parse a 16-byte `payload_digest` slice from SQLite.
pub(crate) fn parse_payload_digest(bytes: &[u8]) -> Option<[u8; 16]> {
    bytes.try_into().ok()
}

/// Key identifying one stripped payload entry in `extraction-payloads.zst`.
pub(crate) type SidecarKey = (i64, [u8; 16]);

#[derive(Debug, Clone, Copy)]
struct IndexEntry {
    frame_offset: u64,
    frame_len: u32,
    uncompressed_len: u32,
}

/// Verified, read-only handle to an `extraction-payloads.zst` sidecar file.
pub(crate) struct SidecarReader {
    path: PathBuf,
    dict_bytes: Vec<u8>,
    index: HashMap<SidecarKey, IndexEntry>,
    trained_dict: bool,
}

impl SidecarReader {
    /// Open and SHA-256-verify an `extraction-payloads.zst` sidecar file.
    ///
    /// Returns `None` if the file is missing, a symlink, truncated, malformed,
    /// or fails SHA-256 verification.
    pub(crate) fn open(path: &Path) -> Option<Self> {
        let meta = fs::symlink_metadata(path).ok()?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return None;
        }
        let file_len = meta.len();
        if file_len < (HEADER_LEN + FOOTER_LEN) as u64 {
            return None;
        }

        let mut file = File::open(path).ok()?;
        let body_len = file_len - FOOTER_LEN as u64;

        // Stream-hash [0 .. body_len] and verify the 32-byte SHA-256 footer.
        let mut header = [0u8; HEADER_LEN];
        file.read_exact(&mut header).ok()?;
        if &header[0..8] != SIDECAR_MAGIC {
            return None;
        }
        let version = u32::from_le_bytes(header[8..12].try_into().ok()?);
        if version != SIDECAR_VERSION {
            return None;
        }
        let flags = u32::from_le_bytes(header[12..16].try_into().ok()?);
        let dict_len = u32::from_le_bytes(header[16..20].try_into().ok()?) as usize;
        let entry_count = u32::from_le_bytes(header[20..24].try_into().ok()?) as usize;
        let index_offset = u64::from_le_bytes(header[24..32].try_into().ok()?);

        if dict_len > MAX_DICT_BYTES {
            return None;
        }
        let frames_start = (HEADER_LEN + dict_len) as u64;
        let index_bytes_len = (entry_count as u64).checked_mul(INDEX_ENTRY_LEN as u64)?;
        let expected_body_len = index_offset.checked_add(index_bytes_len)?;
        if index_offset < frames_start || expected_body_len != body_len {
            return None;
        }

        let mut hasher = Sha256::new();
        hasher.update(header);

        let mut dict_bytes = vec![0u8; dict_len];
        file.read_exact(&mut dict_bytes).ok()?;
        hasher.update(&dict_bytes);

        // Hash the compressed frame region in 64 KiB chunks.
        let mut remaining = index_offset - frames_start;
        let mut buf = [0u8; 64 * 1024];
        while remaining > 0 {
            let to_read = remaining.min(buf.len() as u64) as usize;
            file.read_exact(&mut buf[..to_read]).ok()?;
            hasher.update(&buf[..to_read]);
            remaining -= to_read as u64;
        }

        // Read and hash the index table.
        let mut index_buf = vec![0u8; index_bytes_len as usize];
        file.read_exact(&mut index_buf).ok()?;
        hasher.update(&index_buf);

        let mut expected_sha256 = [0u8; FOOTER_LEN];
        file.read_exact(&mut expected_sha256).ok()?;
        let actual_sha256: [u8; 32] = hasher.finalize().into();
        if actual_sha256 != expected_sha256 {
            return None;
        }

        let mut index = HashMap::with_capacity(entry_count);
        for chunk in index_buf.as_chunks::<INDEX_ENTRY_LEN>().0 {
            let payload_id = i64::from_le_bytes(chunk[0..8].try_into().ok()?);
            let mut digest = [0u8; 16];
            digest.copy_from_slice(&chunk[8..24]);
            let frame_offset = u64::from_le_bytes(chunk[24..32].try_into().ok()?);
            let frame_len = u32::from_le_bytes(chunk[32..36].try_into().ok()?);
            let uncompressed_len = u32::from_le_bytes(chunk[36..40].try_into().ok()?);
            let frame_end = frame_offset.checked_add(u64::from(frame_len))?;
            if frame_offset < frames_start
                || frame_end > index_offset
                || uncompressed_len as usize > MAX_DOCUMENT_BYTES
            {
                return None;
            }
            index.insert(
                (payload_id, digest),
                IndexEntry {
                    frame_offset,
                    frame_len,
                    uncompressed_len,
                },
            );
        }

        Some(Self {
            path: path.to_path_buf(),
            dict_bytes,
            index,
            trained_dict: (flags & 1) != 0,
        })
    }

    #[cfg(feature = "parse")]
    pub(crate) fn contains(&self, key: &SidecarKey) -> bool {
        self.index.contains_key(key)
    }

    pub(crate) fn len(&self) -> usize {
        self.index.len()
    }

    pub(crate) fn has_stale_entries(&self, live_keys: &HashSet<SidecarKey>) -> bool {
        self.index.keys().any(|key| !live_keys.contains(key))
    }

    pub(crate) fn dict_bytes(&self) -> &[u8] {
        &self.dict_bytes
    }

    pub(crate) fn has_trained_dict(&self) -> bool {
        self.trained_dict
    }

    /// Read and decompress the stripped JSON payload for `(payload_id, digest)`.
    ///
    /// Returns `None` if the entry is absent or fails decompression/bounds checks.
    pub(crate) fn get_stripped_json(&self, key: SidecarKey) -> Option<String> {
        let entry = *self.index.get(&key)?;
        let raw_frame = self.read_raw_frame(entry)?;
        let mut decompressor = zstd::bulk::Decompressor::with_dictionary(&self.dict_bytes).ok()?;
        let bytes = decompressor
            .decompress(&raw_frame, entry.uncompressed_len as usize)
            .ok()?;
        if bytes.len() != entry.uncompressed_len as usize {
            return None;
        }
        String::from_utf8(bytes).ok()
    }

    fn read_raw_frame(&self, entry: IndexEntry) -> Option<Vec<u8>> {
        let mut file = File::open(&self.path).ok()?;
        file.seek(SeekFrom::Start(entry.frame_offset)).ok()?;
        let mut buf = vec![0u8; entry.frame_len as usize];
        file.read_exact(&mut buf).ok()?;
        Some(buf)
    }
}

/// Cached verified sidecar handle on [`crate::Store`], invalidated whenever
/// the file length or modification timestamp changes.
pub(crate) struct CachedExtractionSidecar {
    len: u64,
    mtime: Option<SystemTime>,
    reader: Arc<SidecarReader>,
}

impl CachedExtractionSidecar {
    pub(crate) fn load_or_refresh(
        slot: &mut Option<Self>,
        path: &Path,
    ) -> Option<Arc<SidecarReader>> {
        let meta = match fs::symlink_metadata(path) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => meta,
            _ => {
                *slot = None;
                return None;
            }
        };
        let len = meta.len();
        let mtime = meta.modified().ok();
        if let Some(cached) = slot.as_ref() {
            if cached.len == len && cached.mtime == mtime {
                return Some(Arc::clone(&cached.reader));
            }
        }
        match SidecarReader::open(path) {
            Some(reader) => {
                let reader = Arc::new(reader);
                *slot = Some(Self {
                    len,
                    mtime,
                    reader: Arc::clone(&reader),
                });
                Some(reader)
            }
            None => {
                *slot = None;
                None
            }
        }
    }
}

/// Train a zstd dictionary from stripped payload JSON samples, falling back to
/// [`FALLBACK_DEV_JSON_DICT`] when the corpus is too small to train.
///
/// Returns `(dict_bytes, is_trained)`.
fn train_dictionary(samples: &[&[u8]]) -> (Vec<u8>, bool) {
    let total_bytes: usize = samples.iter().map(|s| s.len()).sum();
    if samples.len() < MIN_TRAIN_SAMPLES || total_bytes < MIN_TRAIN_BYTES {
        return (FALLBACK_DEV_JSON_DICT.to_vec(), false);
    }

    let step = (samples.len() / MAX_TRAIN_SAMPLES).max(1);
    let mut chosen: Vec<&[u8]> = Vec::with_capacity(samples.len().min(MAX_TRAIN_SAMPLES));
    let mut chosen_bytes = 0usize;
    for sample in samples.iter().step_by(step) {
        if sample.is_empty() {
            continue;
        }
        if chosen_bytes + sample.len() > MAX_TRAIN_TOTAL_BYTES && chosen.len() >= MIN_TRAIN_SAMPLES
        {
            break;
        }
        chosen.push(sample);
        chosen_bytes += sample.len();
        if chosen.len() >= MAX_TRAIN_SAMPLES {
            break;
        }
    }
    if chosen.len() < MIN_TRAIN_SAMPLES || chosen_bytes < MIN_TRAIN_BYTES {
        return (FALLBACK_DEV_JSON_DICT.to_vec(), false);
    }

    match zstd::dict::from_samples(&chosen, TRAINED_DICT_BYTES) {
        Ok(dict) if !dict.is_empty() && dict.len() <= MAX_DICT_BYTES => (dict, true),
        _ => (FALLBACK_DEV_JSON_DICT.to_vec(), false),
    }
}

fn compress_with_dict(dict_bytes: &[u8], payload: &[u8]) -> rusqlite::Result<Vec<u8>> {
    if payload.len() > MAX_DOCUMENT_BYTES {
        return Err(refusal(format!(
            "stripped extraction payload of {} bytes exceeds {MAX_DOCUMENT_BYTES}-byte limit",
            payload.len()
        )));
    }
    let mut compressor = zstd::bulk::Compressor::with_dictionary(SIDECAR_ZSTD_LEVEL, dict_bytes)
        .map_err(|e| refusal(format!("zstd dictionary compressor init failed: {e}")))?;
    compressor
        .set_parameter(zstd::zstd_safe::CParameter::ChecksumFlag(true))
        .map_err(|e| refusal(format!("zstd checksum parameter failed: {e}")))?;
    compressor
        .compress(payload)
        .map_err(|e| refusal(format!("zstd dictionary compress failed: {e}")))
}

/// Remove orphaned `extraction-payloads.zst.tmp.<pid>.<seq>` files in `dir`
/// left behind by a previous process.
pub(crate) fn sweep_orphan_sidecar_temps(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let my_pid = std::process::id();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(rest) = name_str.strip_prefix(SIDECAR_TEMP_PREFIX) else {
            continue;
        };
        let Some((pid_str, _)) = rest.split_once('.') else {
            continue;
        };
        if let Ok(pid) = pid_str.parse::<u32>() {
            if pid != my_pid {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

/// Merge `new_entries` (`(payload_id, payload_digest, stripped_json_bytes)`)
/// with any existing verified `extraction-payloads.zst` at `sidecar_path`
/// (optionally filtering retained entries to `live_keys` for GC) and write the
/// result atomically via temp file + `sync_data` + `rename`.
///
/// Returns the number of stale entries removed if `live_keys` was provided.
pub(crate) fn merge_and_write_sidecar(
    sidecar_path: &Path,
    new_entries: Vec<(i64, [u8; 16], Vec<u8>)>,
    live_keys: Option<&HashSet<SidecarKey>>,
) -> rusqlite::Result<usize> {
    let parent = sidecar_path.parent().unwrap_or_else(|| Path::new("."));
    sweep_orphan_sidecar_temps(parent);

    let existing = SidecarReader::open(sidecar_path);
    let new_map: HashMap<SidecarKey, Vec<u8>> = new_entries
        .into_iter()
        .map(|(id, digest, bytes)| ((id, digest), bytes))
        .collect();

    let mut removed_stale = 0usize;
    let preserved_keys: Vec<(SidecarKey, IndexEntry)> = match existing.as_ref() {
        Some(reader) => {
            let mut out = Vec::with_capacity(reader.len());
            for (&key, &entry) in &reader.index {
                if new_map.contains_key(&key) {
                    continue;
                }
                if let Some(live) = live_keys {
                    if !live.contains(&key) {
                        removed_stale += 1;
                        continue;
                    }
                }
                out.push((key, entry));
            }
            out
        }
        None => Vec::new(),
    };

    if preserved_keys.is_empty() && new_map.is_empty() {
        if sidecar_path.exists() {
            let _ = fs::remove_file(sidecar_path);
        }
        return Ok(removed_stale);
    }

    // Decide whether we can reuse the existing trained dictionary and copy
    // preserved compressed frames directly (fast incremental path) or whether
    // we should train a fresh dictionary over all entries.
    let can_reuse_dict = existing.as_ref().is_some_and(|reader| {
        if reader.has_trained_dict() {
            // Retrain only if the new batch is at least as large as the
            // preserved set (e.g. major repo churn or initial population).
            new_map.len() < preserved_keys.len().max(MIN_TRAIN_SAMPLES)
        } else {
            // Existing used the fallback dict; retrain as soon as we have
            // enough total entries to train a real dictionary.
            preserved_keys.len() + new_map.len() < MIN_TRAIN_SAMPLES
        }
    });

    type EncodedFrame = (SidecarKey, Vec<u8>, u32);
    let (dict_bytes, is_trained, mut frames): (Vec<u8>, bool, Vec<EncodedFrame>) = if can_reuse_dict
    {
        let reader = existing.as_ref().expect("checked above");
        let dict = reader.dict_bytes().to_vec();
        let is_trained = reader.has_trained_dict();

        let mut out = Vec::with_capacity(preserved_keys.len() + new_map.len());
        if !preserved_keys.is_empty() {
            let mut src_file = File::open(&reader.path).map_err(|e| {
                refusal(format!(
                    "open existing extraction sidecar {}: {e}",
                    reader.path.display()
                ))
            })?;
            let mut sorted_preserved = preserved_keys;
            sorted_preserved.sort_by_key(|(_, entry)| entry.frame_offset);
            for (key, entry) in sorted_preserved {
                src_file
                    .seek(SeekFrom::Start(entry.frame_offset))
                    .map_err(|e| refusal(format!("seek extraction sidecar: {e}")))?;
                let mut raw = vec![0u8; entry.frame_len as usize];
                src_file
                    .read_exact(&mut raw)
                    .map_err(|e| refusal(format!("read extraction sidecar frame: {e}")))?;
                out.push((key, raw, entry.uncompressed_len));
            }
        }

        let compressed_new: rusqlite::Result<Vec<(SidecarKey, Vec<u8>, u32)>> = new_map
            .into_par_iter()
            .map(|(key, plain)| {
                let ulen = u32::try_from(plain.len())
                    .map_err(|_| refusal("stripped extraction payload exceeds u32 length"))?;
                let frame = compress_with_dict(&dict, &plain)?;
                Ok((key, frame, ulen))
            })
            .collect();
        out.extend(compressed_new?);
        (dict, is_trained, out)
    } else {
        // Collect all plaintext payloads (preserved + new), train a corpus
        // dictionary, and compress all frames in parallel.
        let mut all_plain: Vec<(SidecarKey, Vec<u8>)> =
            Vec::with_capacity(preserved_keys.len() + new_map.len());
        if let Some(reader) = existing.as_ref() {
            for (key, _) in preserved_keys {
                if let Some(json) = reader.get_stripped_json(key) {
                    all_plain.push((key, json.into_bytes()));
                }
            }
        }
        all_plain.extend(new_map);

        if all_plain.is_empty() {
            if sidecar_path.exists() {
                let _ = fs::remove_file(sidecar_path);
            }
            return Ok(removed_stale);
        }

        let sample_refs: Vec<&[u8]> = all_plain.iter().map(|(_, b)| b.as_slice()).collect();
        let (dict, is_trained) = train_dictionary(&sample_refs);

        let compressed: rusqlite::Result<Vec<(SidecarKey, Vec<u8>, u32)>> = all_plain
            .into_par_iter()
            .map(|(key, plain)| {
                let ulen = u32::try_from(plain.len())
                    .map_err(|_| refusal("stripped extraction payload exceeds u32 length"))?;
                let frame = compress_with_dict(&dict, &plain)?;
                Ok((key, frame, ulen))
            })
            .collect();
        (dict, is_trained, compressed?)
    };

    // Sort deterministically by (payload_id, payload_digest).
    frames.sort_by_key(|a| a.0);

    let entry_count = u32::try_from(frames.len())
        .map_err(|_| refusal("extraction sidecar entry count exceeds u32"))?;
    let dict_len = u32::try_from(dict_bytes.len())
        .map_err(|_| refusal("extraction sidecar dictionary exceeds u32"))?;
    let flags: u32 = if is_trained { 1 } else { 0 };

    let mut frame_offset = (HEADER_LEN + dict_bytes.len()) as u64;
    let mut index_entries: Vec<(SidecarKey, u64, u32, u32)> = Vec::with_capacity(frames.len());
    for (key, frame, ulen) in &frames {
        let flen = u32::try_from(frame.len())
            .map_err(|_| refusal("extraction sidecar frame exceeds u32"))?;
        index_entries.push((*key, frame_offset, flen, *ulen));
        frame_offset = frame_offset
            .checked_add(u64::from(flen))
            .ok_or_else(|| refusal("extraction sidecar file offset overflow"))?;
    }
    let index_offset = frame_offset;

    let mut header = [0u8; HEADER_LEN];
    header[0..8].copy_from_slice(SIDECAR_MAGIC);
    header[8..12].copy_from_slice(&SIDECAR_VERSION.to_le_bytes());
    header[12..16].copy_from_slice(&flags.to_le_bytes());
    header[16..20].copy_from_slice(&dict_len.to_le_bytes());
    header[20..24].copy_from_slice(&entry_count.to_le_bytes());
    header[24..32].copy_from_slice(&index_offset.to_le_bytes());

    let seq = SIDECAR_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp_path = parent.join(format!("{SIDECAR_TEMP_PREFIX}{}.{seq}", std::process::id()));

    let write_res = (|| -> std::io::Result<()> {
        let file = File::create(&temp_path)?;
        let mut writer = std::io::BufWriter::with_capacity(256 * 1024, file);
        let mut hasher = Sha256::new();

        writer.write_all(&header)?;
        hasher.update(header);

        writer.write_all(&dict_bytes)?;
        hasher.update(&dict_bytes);

        for (_, frame, _) in &frames {
            writer.write_all(frame)?;
            hasher.update(frame);
        }

        let mut entry_buf = [0u8; INDEX_ENTRY_LEN];
        for ((payload_id, digest), offset, flen, ulen) in &index_entries {
            entry_buf[0..8].copy_from_slice(&payload_id.to_le_bytes());
            entry_buf[8..24].copy_from_slice(digest);
            entry_buf[24..32].copy_from_slice(&offset.to_le_bytes());
            entry_buf[32..36].copy_from_slice(&flen.to_le_bytes());
            entry_buf[36..40].copy_from_slice(&ulen.to_le_bytes());
            writer.write_all(&entry_buf)?;
            hasher.update(entry_buf);
        }

        let sha256: [u8; 32] = hasher.finalize().into();
        writer.write_all(&sha256)?;
        writer.flush()?;
        let file = writer.into_inner().map_err(|e| e.into_error())?;
        file.sync_data()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&temp_path);
        return Err(refusal(format!(
            "failed to write extraction sidecar {}: {err}",
            sidecar_path.display()
        )));
    }

    if let Err(err) = fs::rename(&temp_path, sidecar_path) {
        let _ = fs::remove_file(&temp_path);
        return Err(refusal(format!(
            "failed to atomically replace extraction sidecar {}: {err}",
            sidecar_path.display()
        )));
    }

    Ok(removed_stale)
}
