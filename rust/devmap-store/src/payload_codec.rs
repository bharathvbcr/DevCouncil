//! The stored form of a payload's extraction document (schema 29).
//!
//! `file_payloads.extraction_json` held the extraction's JSON as `TEXT`, ~100 KB
//! a row and 190 MB of a 445 MB store. From schema 29 it holds one zstd frame
//! as a `BLOB` instead. The column keeps its name, and so does the
//! `generation_files` view over it, so what a reader asks for has not changed;
//! only the storage class of the answer has.
//!
//! # One rule for telling the two forms apart
//!
//! SQLite's storage class: `BLOB` is a zstd frame, `TEXT` is JSON as v28 wrote
//! it. No marker byte or length prefix is added, because the class already
//! cannot be confused (a `TEXT` value is never a `BLOB`, whatever its bytes)
//! and a frame carries its own magic. A store opened by a writer holds no `TEXT`
//! row (the open compresses the stragglers), but a reader accepts either, since
//! a hand-built or foreign row that was never compressed is a valid document and
//! not a fault.
//!
//! # What identity means
//!
//! [`crate::db::payload_digest`] covers the JSON *text*, and the writer takes it
//! before compressing. Decompressing returns the very bytes that were
//! compressed, so a payload's identity, and the digest a v28 store already
//! stamped on it, do not change; compression is a storage detail beneath
//! identity and not part of it.
//!
//! # Refusals
//!
//! A frame that will not decompress, that declares no size, that declares more
//! than [`MAX_DOCUMENT_BYTES`], or that decodes to something other than UTF-8 is
//! a refusal naming what was being read, never an empty or partial document: the
//! caller's `what` is the path or the content identity the payload belongs to.
//! The size is read from the frame header and checked *before* anything is
//! allocated, and the decoder is then given exactly that many bytes of room, so
//! a hostile store cannot make a reader allocate more than the cap by lying in
//! the header (the decoder refuses a frame whose real size differs from the
//! one it declared) or by chaining frames (the second frame has no room).

use std::borrow::Cow;
use std::cell::RefCell;

use devmap_extract::model::{WiringAnnotation, WiringKind};
use rusqlite::types::ValueRef;

use crate::db::refusal;

/// zstd level for a stored document.
///
/// Schema 46 pairs level 6 with [`EXTRACTION_ZSTD_DICT`] (a static raw-content
/// dictionary of recurring `Extraction` JSON keys, kinds, and punctuation) to
/// cut per-file extraction blobs by ~30–45% while keeping single-file edit
/// compression under a few milliseconds.
pub(crate) const ZSTD_LEVEL: i32 = 6;

/// Four-byte magic prefix for dictionary-compressed zstd frames written under
/// schema 46 (`DMD1` = DevMap Dictionary v1). Cannot collide with standard
/// zstd frame magic (`0x28 0xB5 0x2F 0xFD`), so readers transparently decode
/// both schema 46 dictionary frames and legacy v29..v45 plain zstd frames.
pub(crate) const DICT_FRAME_MAGIC: &[u8; 4] = b"DMD1";

/// Static raw-content zstd dictionary tailored to `Extraction` JSON documents.
///
/// Ordered from least-recent to most-recent tokens (zstd uses the tail of a
/// raw-content dictionary as the closest match window). Changing these bytes
/// requires bumping [`DICT_FRAME_MAGIC`] and keeping the old dictionary for
/// reads.
pub(crate) const EXTRACTION_ZSTD_DICT: &[u8] = concat!(
    "{\"file_path\":\"\",\"language\":\"\",\"content_hash\":0,\"parse_outcome\":",
    "{\"Ok\":{}},\"engine\":\"TreeSitter\",\"symbols\":[{\"name\":\"\",\"qualified_name\":",
    "\"\",\"kind\":\"Function\",\"Method\",\"Class\",\"Struct\",\"Interface\",\"Trait\",",
    "\"Enum\",\"Variable\",\"Constant\",\"Field\",\"Module\",\"TypeAlias\",\"Property\",",
    "\"span\":{\"start_byte\":0,\"end_byte\":0,\"start_line\":1,\"end_line\":1},",
    "\"is_exported\":true,\"is_exported\":false,\"visibility\":\"Public\",\"Private\",",
    "\"Internal\",\"Protected\",\"docstring\":null,\"signature\":null,\"decorators\":[],",
    "\"body_exact\":null,\"body_structural\":null,\"body_nodes\":null,\"body_sketch\":null,",
    "\"parameters\":[{\"name\":\"\",\"type_annotation\":null,\"default_value\":null}],",
    "\"return_type\":null,\"type_params\":[],\"supertypes\":[],\"implements\":[]}],",
    "\"imports\":[{\"source\":\"\",\"specifier\":\"\",\"imported_names\":[],\"alias\":null,",
    "\"is_default\":false,\"is_wildcard\":false,\"is_type_only\":false,\"is_reexport\":false,",
    "\"span\":{\"start_byte\":0,\"end_byte\":0}}],",
    "\"calls\":[{\"caller_symbol\":\"\",\"callee_name\":\"\",\"receiver_expr\":null,",
    "\"receiver_kind\":null,\"receiver_dom_type\":null,\"arg_count\":0,\"is_method\":false,",
    "\"is_constructor\":false,\"is_chained\":false,\"span\":{\"start_byte\":0,\"end_byte\":0}}],",
    "\"references\":[{\"source_symbol\":\"\",\"target_name\":\"\",\"kind\":\"Name\",",
    "\"Type\",\"HeritageInterface\",\"TypeQualifier\",\"ValueChain\",\"receiver\":null,",
    "\"span\":{\"start_byte\":0,\"end_byte\":0}}],",
    "\"literals\":[{\"value\":\"\",\"line\":1,\"span_start\":0,\"qualified_name\":\"\",\"symbol_name\":\"\"}],",
    "\"clone_blocks\":[{\"owner_name\":\"\",\"owner_qualified_name\":\"\",\"block_kind\":\"block\",",
    "\"span_start\":0,\"span_end\":0,\"body_exact\":0,\"body_structural\":0,\"body_nodes\":0,",
    "\"body_sketch\":[]}],",
    "\"local_bindings\":[{\"name\":\"\",\"scope_start\":0,\"scope_end\":0,\"declared_type\":null,",
    "\"inferred_type\":null,\"element_of\":null,\"init_call\":null,\"is_param\":false}],",
    "\"wiring\":[{\"kind\":\"RuntimeEntryPoint\",\"reason\":\"\",\"symbol\":\"\",\"path\":\"\"}],",
    "\"routes\":[],\"dynamic_dispatch\":[],\"structural_types\":[],\"source_code\":null,",
    "\"go_package\":null,\"rust_crate\":null,\"module_path\":null,\"exports\":[],",
    "\"javascript\",\"typescript\",\"python\",\"rust\",\"go\",\"java\",\"kotlin\",\"swift\",\"c\",\"cpp\",",
    "\"start_byte\":,\"end_byte\":,\"span\":{\"start_byte\":,\"end_byte\":},\"qualified_name\":\"",
    "\",\"name\":\"\",\"callee_name\":\"\",\"caller_symbol\":\"\",\"receiver_expr\":\"",
    "\",\"is_exported\":,\"kind\":\"\",\"value\":\"\",\"line\":,\"span_start\":"
).as_bytes();

/// The most a stored document may decompress to, and so the most a writer will
/// store and a reader will allocate for one.
///
/// A source file over 1 MiB is refused by discovery, and the largest
/// extraction measured on this repository's own store is 2.1 MB, thirty times
/// under this. The cap exists for the hostile store: the allocation a reader makes is
/// bounded by it however the header was forged.
pub(crate) const MAX_DOCUMENT_BYTES: usize = 64 * 1024 * 1024;

thread_local! {
    // A zstd context is a few hundred KB to set up and the writer compresses
    // one document per changed file on a pool of threads, so each thread keeps
    // its own rather than building one per call.
    static COMPRESSOR: RefCell<Option<zstd::bulk::Compressor<'static>>> =
        const { RefCell::new(None) };
    static DICT_COMPRESSOR: RefCell<Option<zstd::bulk::Compressor<'static>>> =
        const { RefCell::new(None) };
    static DECOMPRESSOR: RefCell<Option<zstd::bulk::Decompressor<'static>>> =
        const { RefCell::new(None) };
    static DICT_DECOMPRESSOR: RefCell<Option<zstd::bulk::Decompressor<'static>>> =
        const { RefCell::new(None) };
}

/// Compress one extraction document for storage using the schema 46 static
/// extraction JSON dictionary (`DMD1` prefix + checksummed zstd frame).
pub(crate) fn compress_document(json: &str) -> rusqlite::Result<Vec<u8>> {
    if json.len() > MAX_DOCUMENT_BYTES {
        return Err(refusal(format!(
            "an extraction document of {} bytes is over the {MAX_DOCUMENT_BYTES}-byte limit the \
             store will keep; refusing to write what a reader would refuse",
            json.len()
        )));
    }
    DICT_COMPRESSOR.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            let mut compressor =
                zstd::bulk::Compressor::with_dictionary(ZSTD_LEVEL, EXTRACTION_ZSTD_DICT).map_err(
                    |error| refusal(format!("zstd dictionary could not start: {error}")),
                )?;
            // Four bytes a document buy detection of a flipped bit: without
            // them a damaged frame can decode to different, well-formed bytes
            // and reach the JSON parser as though it were what was written.
            compressor
                .set_parameter(zstd::zstd_safe::CParameter::ChecksumFlag(true))
                .map_err(|error| refusal(format!("zstd could not start: {error}")))?;
            *slot = Some(compressor);
        }
        let compressed = slot
            .as_mut()
            .expect("the dictionary compressor was just created")
            .compress(json.as_bytes())
            .map_err(|error| refusal(format!("zstd could not compress a document: {error}")))?;
        let mut out = Vec::with_capacity(DICT_FRAME_MAGIC.len() + compressed.len());
        out.extend_from_slice(DICT_FRAME_MAGIC);
        out.extend_from_slice(&compressed);
        Ok(out)
    })
}

/// Compress an arbitrary binary blob (e.g., columnar clone blocks, literals,
/// unresolved summaries, or CSR snapshots) with checksummed zstd at
/// [`ZSTD_LEVEL`].
pub(crate) fn compress_compact_blob(raw: &[u8]) -> rusqlite::Result<Vec<u8>> {
    if raw.len() > MAX_DOCUMENT_BYTES {
        return Err(refusal(format!(
            "compact blob of {} bytes exceeds the {MAX_DOCUMENT_BYTES}-byte limit",
            raw.len()
        )));
    }
    COMPRESSOR.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            let mut compressor = zstd::bulk::Compressor::new(ZSTD_LEVEL)
                .map_err(|error| refusal(format!("zstd could not start: {error}")))?;
            compressor
                .set_parameter(zstd::zstd_safe::CParameter::ChecksumFlag(true))
                .map_err(|error| refusal(format!("zstd could not start: {error}")))?;
            *slot = Some(compressor);
        }
        slot.as_mut()
            .expect("the compressor was just created")
            .compress(raw)
            .map_err(|error| refusal(format!("zstd could not compress compact blob: {error}")))
    })
}

/// Decompress a checksummed zstd compact blob written by [`compress_compact_blob`].
pub(crate) fn inflate_compact_blob(frame: &[u8], what: &str) -> rusqlite::Result<Vec<u8>> {
    let declared = match zstd::zstd_safe::get_frame_content_size(frame) {
        Ok(Some(declared)) => declared,
        Ok(None) => {
            return Err(refusal(format!(
                "compact blob for {what} is a zstd frame that does not declare its size"
            )))
        }
        Err(_) => {
            return Err(refusal(format!(
                "compact blob for {what} is not a valid zstd frame ({} bytes)",
                frame.len()
            )))
        }
    };
    let declared = usize::try_from(declared)
        .ok()
        .filter(|declared| *declared <= MAX_DOCUMENT_BYTES)
        .ok_or_else(|| {
            refusal(format!(
                "compact blob for {what} declares {declared} bytes decompressed, over the \
                 {MAX_DOCUMENT_BYTES}-byte limit"
            ))
        })?;
    let bytes = DECOMPRESSOR.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = Some(
                zstd::bulk::Decompressor::new()
                    .map_err(|error| refusal(format!("zstd could not start: {error}")))?,
            );
        }
        slot.as_mut()
            .expect("the decompressor was just created")
            .decompress(frame, declared)
            .map_err(|error| {
                refusal(format!(
                    "compact blob for {what} did not decompress ({} bytes): {error}",
                    frame.len()
                ))
            })
    })?;
    if bytes.len() != declared {
        return Err(refusal(format!(
            "compact blob for {what} decompressed to {} bytes, not the {declared} declared",
            bytes.len()
        )));
    }
    Ok(bytes)
}

/// Decompress a stored frame (either a schema 46 `DMD1` dictionary frame or a
/// legacy v29..v45 plain zstd frame). `what` names the payload for the refusal.
pub(crate) fn inflate_document(frame: &[u8], what: &str) -> rusqlite::Result<String> {
    let (use_dict, zstd_frame) = if let Some(rest) = frame.strip_prefix(DICT_FRAME_MAGIC) {
        (true, rest)
    } else {
        (false, frame)
    };
    let declared = match zstd::zstd_safe::get_frame_content_size(zstd_frame) {
        Ok(Some(declared)) => declared,
        Ok(None) => {
            return Err(refusal(format!(
                "stored extraction for {what} is a zstd frame that does not declare its size; \
                 this store never writes one, so it is not this store's"
            )))
        }
        Err(_) => {
            return Err(refusal(format!(
                "stored extraction for {what} is a BLOB but not a zstd frame ({} bytes)",
                frame.len()
            )))
        }
    };
    let declared = usize::try_from(declared)
        .ok()
        .filter(|declared| *declared <= MAX_DOCUMENT_BYTES)
        .ok_or_else(|| {
            refusal(format!(
                "stored extraction for {what} declares {declared} bytes decompressed, over the \
                 {MAX_DOCUMENT_BYTES}-byte limit; refusing to allocate for it"
            ))
        })?;
    let bytes = if use_dict {
        DICT_DECOMPRESSOR.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.is_none() {
                *slot = Some(
                    zstd::bulk::Decompressor::with_dictionary(EXTRACTION_ZSTD_DICT).map_err(
                        |error| refusal(format!("zstd dictionary decompressor failed: {error}")),
                    )?,
                );
            }
            slot.as_mut()
                .expect("the dictionary decompressor was just created")
                .decompress(zstd_frame, declared)
                .map_err(|error| {
                    refusal(format!(
                        "stored extraction for {what} did not decompress (a damaged or truncated \
                         frame of {} bytes): {error}",
                        frame.len()
                    ))
                })
        })?
    } else {
        DECOMPRESSOR.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.is_none() {
                *slot = Some(
                    zstd::bulk::Decompressor::new()
                        .map_err(|error| refusal(format!("zstd could not start: {error}")))?,
                );
            }
            slot.as_mut()
                .expect("the decompressor was just created")
                .decompress(zstd_frame, declared)
                .map_err(|error| {
                    refusal(format!(
                        "stored extraction for {what} did not decompress (a damaged or truncated \
                         frame of {} bytes): {error}",
                        frame.len()
                    ))
                })
        })?
    };
    if bytes.len() != declared {
        return Err(refusal(format!(
            "stored extraction for {what} decompressed to {} bytes, not the {declared} its frame \
             declares",
            bytes.len()
        )));
    }
    String::from_utf8(bytes).map_err(|error| {
        refusal(format!(
            "stored extraction for {what} is not UTF-8: {error}"
        ))
    })
}

/// Compress one JSON document into a checksummed zstd frame, for a file kept
/// outside the store: the resolution-reuse cache's per-file blobs.
///
/// The same codec, level and size cap as a stored extraction. Kept as a thin
/// wrapper over [`compress_document`] so the store's own frames are written by
/// exactly the code they always were.
pub fn compress_json_frame(json: &str) -> Result<Vec<u8>, String> {
    compress_document(json).map_err(|error| error.to_string())
}

/// Decompress a frame written by [`compress_json_frame`], refusing a frame that
/// is damaged, truncated, undeclared in size or larger than the cap.
///
/// The refusal text is [`inflate_document`]'s, which calls the payload a
/// "stored extraction"; `what` names the file, so the message still says which.
pub fn inflate_json_frame(frame: &[u8], what: &str) -> Result<String, String> {
    inflate_document(frame, what).map_err(|error| error.to_string())
}

/// The JSON of a stored extraction, as the column holds it.
///
/// Borrowed when the row is `TEXT`, decompressed when it is a `BLOB`.
pub(crate) fn decode_value<'a>(value: ValueRef<'a>, what: &str) -> rusqlite::Result<Cow<'a, str>> {
    match value {
        ValueRef::Text(text) => std::str::from_utf8(text)
            .map(Cow::Borrowed)
            .map_err(|error| {
                refusal(format!(
                    "stored extraction for {what} is not UTF-8: {error}"
                ))
            }),
        ValueRef::Blob(frame) => inflate_document(frame, what).map(Cow::Owned),
        other => Err(refusal(format!(
            "stored extraction for {what} is {:?}, neither TEXT nor a compressed BLOB",
            other.data_type()
        ))),
    }
}

/// A stored extraction taken off the connection but not yet decoded.
///
/// Both the cached-read path of an incremental build and
/// [`Store::latest_extractions_until`](crate::Store::latest_extractions_until)
/// decode stored documents on rayon, holding the connection mutex for the
/// SELECT alone; [`Store::latest_extraction_for_path`](crate::Store::latest_extraction_for_path)
/// and [`Store::latest_test_entry_symbols`](crate::Store::latest_test_entry_symbols)
/// do the same per file. Taking the bytes under the guard and decoding after it
/// is released keeps zstd decompression and JSON parsing off the mutex, so
/// CPU-bound reads do not stall concurrent queries on the shared `Store`.
pub(crate) enum StoredDocument {
    Text(String),
    Frame(Vec<u8>),
}

impl StoredDocument {
    pub(crate) fn from_value(value: ValueRef<'_>, what: &str) -> rusqlite::Result<Self> {
        match value {
            ValueRef::Text(text) => {
                String::from_utf8(text.to_vec())
                    .map(Self::Text)
                    .map_err(|error| {
                        refusal(format!(
                            "stored extraction for {what} is not UTF-8: {error}"
                        ))
                    })
            }
            ValueRef::Blob(frame) => Ok(Self::Frame(frame.to_vec())),
            other => Err(refusal(format!(
                "stored extraction for {what} is {:?}, neither TEXT nor a compressed BLOB",
                other.data_type()
            ))),
        }
    }

    pub(crate) fn into_json(self, what: &str) -> rusqlite::Result<String> {
        match self {
            Self::Text(text) => Ok(text),
            Self::Frame(frame) => inflate_document(&frame, what),
        }
    }
}

/// The `RuntimeEntryPoint` annotations of an extraction, as the JSON array
/// `file_payloads.entry_wiring_json` stores.
///
/// What `affected_tests` needs of a payload, promoted out of the compressed
/// document so that the query on its hot path reads a few bytes and
/// decompresses nothing. The filter by *test-harness reason* stays in the
/// reader, where it was: it is a judgement the extractor can change, and a
/// stored verdict would go stale where a stored annotation does not.
///
/// The writer calls this with the extraction in hand and the migration with the
/// one it just decoded, so both agree by construction.
pub(crate) fn entry_wiring_json(wiring: &[WiringAnnotation]) -> rusqlite::Result<String> {
    let entries: Vec<&WiringAnnotation> = wiring
        .iter()
        .filter(|annotation| annotation.kind == WiringKind::RuntimeEntryPoint)
        .collect();
    serde_json::to_string(&entries)
        .map_err(|error| refusal(format!("entry wiring could not be serialized: {error}")))
}

/// [`entry_wiring_json`] of a stored extraction's JSON text. `what` names the
/// payload for the refusal.
pub(crate) fn entry_wiring_of_document(json: &str, what: &str) -> rusqlite::Result<String> {
    #[derive(serde::Deserialize)]
    struct Wiring {
        #[serde(default)]
        wiring: Vec<WiringAnnotation>,
    }
    let parsed: Wiring = serde_json::from_str(json)
        .map_err(|error| refusal(format!("stored extraction for {what} is invalid: {error}")))?;
    entry_wiring_json(&parsed.wiring)
}

/// Magic header for compressed per-payload clone block blobs (`payload_clone_blobs`).
const CLONE_BLOCKS_MAGIC: &[u8; 4] = b"DMCB";
const CLONE_BLOCKS_VERSION: u8 = 1;

/// One clone block row for compact per-payload blob encoding/decoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredCloneBlockRow {
    pub(crate) owner_name: String,
    pub(crate) owner_qualified_name: String,
    pub(crate) block_kind: String,
    pub(crate) span_start: i64,
    pub(crate) span_end: i64,
    pub(crate) body_exact: i64,
    pub(crate) body_structural: i64,
    pub(crate) body_nodes: i64,
    pub(crate) body_sketch: Option<Vec<u8>>,
}

/// Encode a file payload's clone blocks into a deduplicated, zstd-compressed
/// binary blob (`payload_clone_blobs.blocks_blob`).
pub(crate) fn encode_clone_blocks_blob(rows: &[StoredCloneBlockRow]) -> rusqlite::Result<Vec<u8>> {
    use std::collections::HashMap;

    fn intern_str<'a>(
        s: &'a str,
        strings: &mut Vec<&'a str>,
        intern: &mut HashMap<&'a str, u32>,
    ) -> rusqlite::Result<u32> {
        if let Some(&id) = intern.get(s) {
            return Ok(id);
        }
        let id = u32::try_from(strings.len())
            .map_err(|_| refusal("clone blocks string table exceeds u32::MAX".to_string()))?;
        strings.push(s);
        intern.insert(s, id);
        Ok(id)
    }

    let mut strings: Vec<&str> = Vec::new();
    let mut intern: HashMap<&str, u32> = HashMap::new();

    let mut encoded_indices: Vec<(u32, u32, u32)> = Vec::with_capacity(rows.len());
    for row in rows {
        let owner_id = intern_str(&row.owner_name, &mut strings, &mut intern)?;
        let qn_id = intern_str(&row.owner_qualified_name, &mut strings, &mut intern)?;
        let kind_id = intern_str(&row.block_kind, &mut strings, &mut intern)?;
        encoded_indices.push((owner_id, qn_id, kind_id));
    }

    let mut raw = Vec::with_capacity(16 + strings.len() * 24 + rows.len() * 64);
    raw.extend_from_slice(CLONE_BLOCKS_MAGIC);
    raw.push(CLONE_BLOCKS_VERSION);
    let str_count = u32::try_from(strings.len())
        .map_err(|_| refusal("clone blocks string count exceeds u32::MAX".to_string()))?;
    raw.extend_from_slice(&str_count.to_le_bytes());
    for s in &strings {
        let bytes = s.as_bytes();
        let len = u32::try_from(bytes.len())
            .map_err(|_| refusal("clone block string exceeds u32::MAX".to_string()))?;
        raw.extend_from_slice(&len.to_le_bytes());
        raw.extend_from_slice(bytes);
    }

    let row_count = u32::try_from(rows.len())
        .map_err(|_| refusal("clone blocks row count exceeds u32::MAX".to_string()))?;
    raw.extend_from_slice(&row_count.to_le_bytes());
    for (row, &(owner_id, qn_id, kind_id)) in rows.iter().zip(encoded_indices.iter()) {
        raw.extend_from_slice(&owner_id.to_le_bytes());
        raw.extend_from_slice(&qn_id.to_le_bytes());
        raw.extend_from_slice(&kind_id.to_le_bytes());
        raw.extend_from_slice(&row.span_start.to_le_bytes());
        raw.extend_from_slice(&row.span_end.to_le_bytes());
        raw.extend_from_slice(&row.body_exact.to_le_bytes());
        raw.extend_from_slice(&row.body_structural.to_le_bytes());
        raw.extend_from_slice(&row.body_nodes.to_le_bytes());
        match &row.body_sketch {
            Some(bytes) => {
                let slen = u16::try_from(bytes.len())
                    .map_err(|_| refusal("clone block sketch exceeds u16::MAX".to_string()))?;
                raw.extend_from_slice(&slen.to_le_bytes());
                raw.extend_from_slice(bytes);
            }
            None => {
                raw.extend_from_slice(&0u16.to_le_bytes());
            }
        }
    }

    compress_compact_blob(&raw)
}

/// Decode a compressed `payload_clone_blobs.blocks_blob` back into rows in
/// their original `ord_in_file` order.
pub(crate) fn decode_clone_blocks_blob(
    blob: &[u8],
    what: &str,
) -> rusqlite::Result<Vec<StoredCloneBlockRow>> {
    let raw = inflate_compact_blob(blob, what)?;
    let mut pos = 0usize;
    let take = |pos: &mut usize, n: usize| -> rusqlite::Result<&[u8]> {
        let end = pos
            .checked_add(n)
            .filter(|&e| e <= raw.len())
            .ok_or_else(|| refusal(format!("clone blocks blob for {what} is truncated")))?;
        let slice = &raw[*pos..end];
        *pos = end;
        Ok(slice)
    };
    let read_u32 = |pos: &mut usize| -> rusqlite::Result<u32> {
        let b = take(pos, 4)?;
        Ok(u32::from_le_bytes(b.try_into().unwrap()))
    };
    let read_i64 = |pos: &mut usize| -> rusqlite::Result<i64> {
        let b = take(pos, 8)?;
        Ok(i64::from_le_bytes(b.try_into().unwrap()))
    };
    let read_u16 = |pos: &mut usize| -> rusqlite::Result<u16> {
        let b = take(pos, 2)?;
        Ok(u16::from_le_bytes(b.try_into().unwrap()))
    };

    let magic = take(&mut pos, 4)?;
    if magic != CLONE_BLOCKS_MAGIC {
        return Err(refusal(format!(
            "clone blocks blob for {what} has invalid magic"
        )));
    }
    let version = take(&mut pos, 1)?[0];
    if version != CLONE_BLOCKS_VERSION {
        return Err(refusal(format!(
            "clone blocks blob for {what} has unsupported version {version}"
        )));
    }

    let str_count = read_u32(&mut pos)? as usize;
    let mut strings = Vec::with_capacity(str_count.min(4096));
    for _ in 0..str_count {
        let len = read_u32(&mut pos)? as usize;
        let bytes = take(&mut pos, len)?;
        let s = std::str::from_utf8(bytes).map_err(|e| {
            refusal(format!(
                "clone blocks blob for {what} has invalid UTF-8: {e}"
            ))
        })?;
        strings.push(s.to_string());
    }

    let row_count = read_u32(&mut pos)? as usize;
    let mut out = Vec::with_capacity(row_count.min(4096));
    for _ in 0..row_count {
        let owner_id = read_u32(&mut pos)? as usize;
        let qn_id = read_u32(&mut pos)? as usize;
        let kind_id = read_u32(&mut pos)? as usize;
        let owner_name = strings
            .get(owner_id)
            .ok_or_else(|| {
                refusal(format!(
                    "clone blocks blob for {what} owner_id out of bounds"
                ))
            })?
            .clone();
        let owner_qualified_name = strings
            .get(qn_id)
            .ok_or_else(|| refusal(format!("clone blocks blob for {what} qn_id out of bounds")))?
            .clone();
        let block_kind = strings
            .get(kind_id)
            .ok_or_else(|| {
                refusal(format!(
                    "clone blocks blob for {what} kind_id out of bounds"
                ))
            })?
            .clone();
        let span_start = read_i64(&mut pos)?;
        let span_end = read_i64(&mut pos)?;
        let body_exact = read_i64(&mut pos)?;
        let body_structural = read_i64(&mut pos)?;
        let body_nodes = read_i64(&mut pos)?;
        let sketch_len = read_u16(&mut pos)? as usize;
        let body_sketch = if sketch_len == 0 {
            None
        } else {
            Some(take(&mut pos, sketch_len)?.to_vec())
        };
        out.push(StoredCloneBlockRow {
            owner_name,
            owner_qualified_name,
            block_kind,
            span_start,
            span_end,
            body_exact,
            body_structural,
            body_nodes,
            body_sketch,
        });
    }
    if pos != raw.len() {
        return Err(refusal(format!(
            "clone blocks blob for {what} has {} trailing unread bytes",
            raw.len() - pos
        )));
    }
    Ok(out)
}
