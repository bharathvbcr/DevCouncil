//! SQLite-backed delta reuse persistence and reconstruction.
//!
//! Replaces the external `resolution-delta-*/` `.bin.zst` sidecars and legacy
//! per-file `resolution-reuse-*/` `.json.zst` blobs with transactional SQLite
//! tables (`delta_resolution_meta` and `delta_file_state`) inside `devmap.sqlite`.
//!
//! - On full builds, `save_generation_timed_with_policy` populates
//!   `delta_resolution_meta` and all per-file rows in `delta_file_state`.
//! - On incremental/delta builds, only changed/invalidated files are updated in
//!   `delta_file_state` (and deleted files removed), eliminating full-corpus
//!   sidecar re-serialization and write amplification.
//! - Compatibility is keyed on `(generation_id, extraction_schema_version,
//!   resolution_reuse_epoch, analyzer_version, codec_version, limits)` rather
//!   than `binary_identity`, so compatible binary rebuilds keep reusing cached
//!   state.

use std::collections::BTreeMap;
#[cfg(feature = "parse")]
use std::collections::HashMap;
#[cfg(feature = "parse")]
use std::io::Read as _;
#[cfg(feature = "parse")]
use std::sync::Arc;

#[cfg(feature = "parse")]
use super::Store;
#[cfg(feature = "parse")]
use super::{lock_conn, refusal};
#[cfg(feature = "parse")]
use devmap_analyze::AnalysisStatus;
#[cfg(feature = "parse")]
use devmap_extract::model::{Confidence, EdgeKind, Extraction};
#[cfg(feature = "parse")]
use devmap_resolve::model::{
    Evidence, LangFamily, Resolution, ResolutionKind, ResolutionSource, UnresolvedClass,
    UnresolvedKind,
};
#[cfg(feature = "parse")]
use devmap_resolve::resolver::{
    ResolutionBudgetUsage, ResolutionEdgesSnapshot, ResolutionMetaSnapshot, ReuseBudgetReceipt,
    RESOLUTION_REUSE_EPOCH,
};
#[cfg(feature = "parse")]
use devmap_resolve::{
    LimitPolicy, ResolutionLimits, ResolutionResult, ResolvedEdge, Resolver, UnresolvedReference,
};
#[cfg(feature = "parse")]
use rayon::prelude::*;
#[cfg(feature = "parse")]
use rusqlite::{params, OptionalExtension, Transaction};

#[cfg(feature = "parse")]
const DELTA_ZSTD_LEVEL: i32 = 3;

/// Magic header for uncompressed sorted delta-varint `u64` dependency blobs.
#[cfg(feature = "parse")]
const DEPS_DELTA_VARINT_MAGIC: &[u8; 4] = b"DDV1";

/// Magic header for zstd-compressed raw little-endian `u64` dependency blobs.
#[cfg(feature = "parse")]
const DEPS_ZST_RAW_MAGIC: &[u8; 4] = b"DZB1";

/// Magic header for zstd-compressed sorted delta-varint `u64` dependency blobs.
#[cfg(feature = "parse")]
const DEPS_ZST_DELTA_MAGIC: &[u8; 4] = b"DZV1";

/// Pre-encoded delta reuse payload passed into [`crate::GenerationWriteOpts`]
/// so `save_generation_timed_with_policy` can persist delta metadata atomically
/// alongside the committed generation without keeping `Resolver` alive during
/// Stage 3/4.
#[derive(Debug, Clone)]
pub struct DeltaGenerationPersist {
    /// Zstd-compressed [`Resolver::write_snapshot`] bytes.
    pub resolver_snapshot_blob: Vec<u8>,
    /// Zstd-compressed bincode bytes of `SeamIndexState`.
    pub seam_state_blob: Vec<u8>,
    /// JSON-serialized [`ReuseBudgetReceipt`] describing the active limits.
    pub limits_json: String,
    /// JSON-serialized [`ResolutionBudgetUsage`].
    pub usage_json: String,
    /// Per-file resolver index bucket dependencies to upsert into
    /// `delta_file_state`. On full builds this covers every resolved file; on
    /// delta builds this covers only the changed/invalidated files.
    pub affected_file_deps: BTreeMap<String, Vec<u64>>,
    /// When `true`, replace all rows in `delta_file_state` (cold/full build).
    /// When `false`, update only rows in `affected_file_deps` and delete rows
    /// in `deleted_paths`.
    pub full_replace_file_state: bool,
}

#[cfg(feature = "parse")]
fn write_varint_u64(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let mut byte = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            break;
        }
    }
}

#[cfg(feature = "parse")]
fn read_varint_u64(bytes: &[u8], pos: &mut usize) -> Result<u64, String> {
    let mut out: u64 = 0;
    let mut shift: u32 = 0;
    loop {
        if *pos >= bytes.len() {
            return Err("truncated varint in delta_file_state.deps_blob".to_string());
        }
        let byte = bytes[*pos];
        *pos += 1;
        if shift >= 64 || (shift == 63 && (byte & 0x7f) > 1) {
            return Err("varint overflow in delta_file_state.deps_blob".to_string());
        }
        out |= u64::from(byte & 0x7f) << shift;
        if (byte & 0x80) == 0 {
            return Ok(out);
        }
        shift += 7;
    }
}

#[cfg(feature = "parse")]
fn encode_deps_blob(deps: &[u64]) -> Result<Vec<u8>, String> {
    if deps.is_empty() {
        return Ok(Vec::new());
    }
    let is_sorted = deps.windows(2).all(|w| w[0] <= w[1]);
    if is_sorted {
        // Sorted 28-bit dependency buckets delta-varint encode to ~2.7 bytes
        // per entry with negligible additional gain from per-row zstd, while
        // encoding and decoding ~10x faster than per-file zstd streams.
        let mut out = Vec::with_capacity(4 + deps.len().saturating_mul(3));
        out.extend_from_slice(DEPS_DELTA_VARINT_MAGIC);
        let mut prev: u64 = 0;
        for &bucket in deps {
            write_varint_u64(bucket - prev, &mut out);
            prev = bucket;
        }
        return Ok(out);
    }
    let mut raw = Vec::with_capacity(deps.len().saturating_mul(8));
    for &bucket in deps {
        raw.extend_from_slice(&bucket.to_le_bytes());
    }
    let mut out = Vec::with_capacity(4 + raw.len() / 2);
    out.extend_from_slice(DEPS_ZST_RAW_MAGIC);
    let mut encoder = zstd::stream::Encoder::new(out, DELTA_ZSTD_LEVEL)
        .map_err(|e| format!("zstd encoder init for deps_blob failed: {e}"))?;
    std::io::Write::write_all(&mut encoder, &raw)
        .map_err(|e| format!("zstd write for deps_blob failed: {e}"))?;
    encoder
        .finish()
        .map_err(|e| format!("zstd finish for deps_blob failed: {e}"))
}

#[cfg(feature = "parse")]
fn decode_delta_varint_u64s(raw: &[u8]) -> Result<Vec<u64>, String> {
    let mut out = Vec::with_capacity(raw.len() / 2);
    let mut pos = 0;
    let mut prev: u64 = 0;
    while pos < raw.len() {
        let delta = read_varint_u64(raw, &mut pos)?;
        prev = prev
            .checked_add(delta)
            .ok_or_else(|| "delta overflow in delta_file_state.deps_blob".to_string())?;
        out.push(prev);
    }
    Ok(out)
}

#[cfg(feature = "parse")]
fn decode_deps_blob(bytes: &[u8]) -> Result<Vec<u64>, String> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if bytes.len() >= 4 && &bytes[..4] == DEPS_DELTA_VARINT_MAGIC {
        return decode_delta_varint_u64s(&bytes[4..]);
    }
    if bytes.len() >= 4 && &bytes[..4] == DEPS_ZST_DELTA_MAGIC {
        let mut decoder = zstd::stream::Decoder::new(&bytes[4..])
            .map_err(|e| format!("zstd decoder init for delta deps_blob failed: {e}"))?;
        let mut raw = Vec::new();
        decoder
            .read_to_end(&mut raw)
            .map_err(|e| format!("zstd decode for delta deps_blob failed: {e}"))?;
        return decode_delta_varint_u64s(&raw);
    }
    if bytes.len() >= 4 && &bytes[..4] == DEPS_ZST_RAW_MAGIC {
        let mut decoder = zstd::stream::Decoder::new(&bytes[4..])
            .map_err(|e| format!("zstd decoder init for raw deps_blob failed: {e}"))?;
        let mut raw = Vec::new();
        decoder
            .read_to_end(&mut raw)
            .map_err(|e| format!("zstd decode for raw deps_blob failed: {e}"))?;
        return decode_raw_le_u64s(&raw);
    }
    decode_raw_le_u64s(bytes)
}

#[cfg(feature = "parse")]
fn decode_raw_le_u64s(bytes: &[u8]) -> Result<Vec<u64>, String> {
    if !bytes.len().is_multiple_of(8) {
        return Err(format!(
            "corrupt delta_file_state.deps_blob length {} (not a multiple of 8)",
            bytes.len()
        ));
    }
    let mut out = Vec::with_capacity(bytes.len() / 8);
    for &chunk in bytes.as_chunks::<8>().0 {
        out.push(u64::from_le_bytes(chunk));
    }
    Ok(out)
}

#[cfg(feature = "parse")]
fn encode_zst_bincode<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, String> {
    let mut encoder = zstd::stream::Encoder::new(Vec::new(), DELTA_ZSTD_LEVEL)
        .map_err(|e| format!("zstd encoder init failed: {e}"))?;
    encoder
        .include_checksum(true)
        .map_err(|e| format!("zstd checksum enable failed: {e}"))?;
    devmap_resolve::resolver::bincodec::to_writer(&mut encoder, value)
        .map_err(|e| format!("bincode encode failed: {e}"))?;
    encoder
        .finish()
        .map_err(|e| format!("zstd encoder finish failed: {e}"))
}

#[cfg(feature = "parse")]
fn decode_zst_bincode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, String> {
    let decoder =
        zstd::stream::Decoder::new(bytes).map_err(|e| format!("zstd decoder init failed: {e}"))?;
    devmap_resolve::resolver::bincodec::from_reader(decoder)
        .map_err(|e| format!("bincode decode failed: {e}"))
}

/// Compress a [`Resolver`] snapshot into a checksummed zstd byte buffer
/// suitable for storing in `delta_resolution_meta.resolver_snapshot_blob`.
#[cfg(feature = "parse")]
pub fn encode_resolver_snapshot_zst(resolver: &Resolver) -> Result<Vec<u8>, String> {
    let mut encoder = zstd::stream::Encoder::new(Vec::new(), DELTA_ZSTD_LEVEL)
        .map_err(|e| format!("zstd encoder init failed: {e}"))?;
    encoder
        .include_checksum(true)
        .map_err(|e| format!("zstd checksum enable failed: {e}"))?;
    resolver.write_snapshot(&mut encoder)?;
    encoder
        .finish()
        .map_err(|e| format!("zstd encoder finish failed: {e}"))
}

/// Compress a `SeamIndexState` into a checksummed zstd byte buffer for
/// `delta_resolution_meta.seam_state_blob`.
#[cfg(feature = "parse")]
pub fn encode_seam_state_zst(
    seam_state: &devmap_resolve::resolver::SeamIndexState,
) -> Result<Vec<u8>, String> {
    encode_zst_bincode(seam_state)
}

/// Serialize active [`ResolutionLimits`] to JSON matching [`ReuseBudgetReceipt`].
#[cfg(feature = "parse")]
pub fn serialize_delta_limits_json(limits: &ResolutionLimits) -> Result<String, String> {
    let receipt = ReuseBudgetReceipt {
        candidate_visits: limits.candidate_visits,
        retained_candidate_bytes: limits.retained_candidate_bytes,
        ambiguity_evidence_bytes: limits.ambiguity_evidence_bytes,
        degraded_candidates: limits.degraded_candidates,
        refuse: matches!(limits.on_exceed, LimitPolicy::Refuse),
        usage: ResolutionBudgetUsage::default(),
    };
    serde_json::to_string(&receipt).map_err(|e| format!("serialize delta limits failed: {e}"))
}

/// Serialize [`ResolutionBudgetUsage`] to JSON for `delta_resolution_meta.usage_json`.
#[cfg(feature = "parse")]
pub fn serialize_delta_usage_json(usage: ResolutionBudgetUsage) -> Result<String, String> {
    serde_json::to_string(&usage).map_err(|e| format!("serialize delta usage failed: {e}"))
}

#[cfg(feature = "parse")]
fn limits_match_receipt(receipt: &ReuseBudgetReceipt, limits: &ResolutionLimits) -> bool {
    receipt.candidate_visits == limits.candidate_visits
        && receipt.retained_candidate_bytes == limits.retained_candidate_bytes
        && receipt.ambiguity_evidence_bytes == limits.ambiguity_evidence_bytes
        && receipt.degraded_candidates == limits.degraded_candidates
        && receipt.refuse == matches!(limits.on_exceed, LimitPolicy::Refuse)
}

#[cfg(feature = "parse")]
fn previous_resolution_was_capped_or_degraded(status: &AnalysisStatus) -> bool {
    match status {
        AnalysisStatus::Partial { reason } => {
            reason.contains("resolution was capped by a budget")
                || reason.contains("DEVMAP_DISABLE_RUNG")
        }
        _ => false,
    }
}

#[cfg(feature = "parse")]
impl Store {
    /// Persist or clear SQLite delta reuse metadata inside the active
    /// generation commit transaction.
    pub(super) fn persist_delta_state_in_tx(
        tx: &Transaction<'_>,
        gen_id: u32,
        path_ids: &mut std::collections::HashMap<String, u32>,
        resolution: &ResolutionResult,
        delta_state: Option<&DeltaGenerationPersist>,
        deleted_paths: &[String],
    ) -> rusqlite::Result<()> {
        if !Self::relation_is_table(tx, "delta_resolution_meta")?
            || !Self::relation_is_table(tx, "delta_file_state")?
        {
            tx.execute_batch(crate::schema::DELTA_REUSE_TABLES)?;
        }

        let Some(delta) = delta_state else {
            tx.execute("DELETE FROM delta_resolution_meta", [])?;
            tx.execute("DELETE FROM delta_file_state", [])?;
            return Ok(());
        };

        let wired_to_edges: Vec<&ResolvedEdge> = resolution
            .edges
            .iter()
            .filter(|e| e.edge_kind == EdgeKind::WiredTo)
            .collect();
        let wired_to_blob = encode_zst_bincode(&wired_to_edges).map_err(refusal)?;

        tx.execute(
            "INSERT INTO delta_resolution_meta (
                singleton,
                generation_id,
                extraction_schema_version,
                resolution_reuse_epoch,
                analyzer_version,
                codec_version,
                limits_json,
                usage_json,
                seam_state_blob,
                resolver_snapshot_blob,
                wired_to_edges_blob
             ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(singleton) DO UPDATE SET
                generation_id = excluded.generation_id,
                extraction_schema_version = excluded.extraction_schema_version,
                resolution_reuse_epoch = excluded.resolution_reuse_epoch,
                analyzer_version = excluded.analyzer_version,
                codec_version = excluded.codec_version,
                limits_json = excluded.limits_json,
                usage_json = excluded.usage_json,
                seam_state_blob = excluded.seam_state_blob,
                resolver_snapshot_blob = excluded.resolver_snapshot_blob,
                wired_to_edges_blob = excluded.wired_to_edges_blob",
            params![
                i64::from(gen_id),
                devmap_extract::cache::EXTRACTION_SCHEMA_VERSION,
                RESOLUTION_REUSE_EPOCH,
                devmap_extract::cache::ANALYZER_VERSION,
                i64::from(devmap_resolve::resolver::bincodec::BINCODEC_FORMAT_VERSION),
                delta.limits_json.as_str(),
                delta.usage_json.as_str(),
                delta.seam_state_blob.as_slice(),
                delta.resolver_snapshot_blob.as_slice(),
                wired_to_blob.as_slice(),
            ],
        )?;

        if delta.full_replace_file_state {
            tx.execute("DELETE FROM delta_file_state", [])?;
        } else if !deleted_paths.is_empty() {
            let mut del_stmt = tx.prepare(
                "DELETE FROM delta_file_state
                  WHERE file_id = (SELECT id FROM paths WHERE path = ?1)",
            )?;
            for path in deleted_paths {
                del_stmt.execute(params![path])?;
            }
        }

        if delta.affected_file_deps.is_empty() {
            return Ok(());
        }

        let work: Vec<(&str, &[u64])> = delta
            .affected_file_deps
            .iter()
            .map(|(path, deps)| (path.as_str(), deps.as_slice()))
            .collect();

        let encoded: Result<Vec<(&str, Vec<u8>)>, String> = work
            .into_par_iter()
            .map(|(path, deps)| {
                let deps_blob = encode_deps_blob(deps)?;
                Ok((path, deps_blob))
            })
            .collect();
        let encoded = encoded.map_err(refusal)?;

        // Write empty blobs into `edges_blob` and `unresolved_blob` to preserve
        // existing table columns without a schema bump; incremental loads
        // reconstruct edges and unresolved rows directly from canonical
        // `edge_rows` and `unresolved_rows`.
        let empty_blob: &[u8] = &[];
        let mut upsert_stmt = tx.prepare(
            "INSERT INTO delta_file_state
                (file_id, generation_id, deps_blob, edges_blob, unresolved_blob)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(file_id) DO UPDATE SET
                generation_id = excluded.generation_id,
                deps_blob = excluded.deps_blob,
                edges_blob = excluded.edges_blob,
                unresolved_blob = excluded.unresolved_blob",
        )?;
        for (path, deps_blob) in encoded {
            let file_id = Self::ensure_path_id_cached(tx, path_ids, path)?;
            upsert_stmt.execute(params![
                file_id,
                i64::from(gen_id),
                deps_blob.as_slice(),
                empty_blob,
                empty_blob,
            ])?;
        }
        Ok(())
    }

    /// Check whether SQLite delta reuse metadata in this store is present,
    /// bound to the latest generation, and compatible with `limits` and the
    /// active schema/epoch/analyzer/codec versions.
    ///
    /// Deliberately does NOT check `binary_identity` so compatible binary
    /// upgrades keep reusing cached SQLite delta state.
    pub fn check_delta_state_eligible(&self, limits: &ResolutionLimits) -> Result<(), String> {
        if !self
            .latest_generation_payload_is_current()
            .map_err(|e| e.to_string())?
        {
            return Err(
                "stored generation extraction schema or grammar identity is not current"
                    .to_string(),
            );
        }
        if self
            .latest_analysis_status()
            .map_err(|e| e.to_string())?
            .is_some_and(|status| previous_resolution_was_capped_or_degraded(&status))
        {
            return Err("previous generation was capped or degraded".to_string());
        }

        let conn = lock_conn(&self.conn).map_err(|e| e.to_string())?;
        let Some((snapshot, latest_gen)) =
            Self::latest_snapshot(&conn).map_err(|e| e.to_string())?
        else {
            return Err("store has no committed generation".to_string());
        };
        if !Self::relation_is_table(&snapshot, "delta_resolution_meta")
            .map_err(|e| e.to_string())?
            || !Self::relation_is_table(&snapshot, "delta_file_state").map_err(|e| e.to_string())?
        {
            return Err("delta reuse tables absent (pre-migration store)".to_string());
        }

        let row: Option<(i64, String, String, String, i64, String)> = snapshot
            .query_row(
                "SELECT generation_id, extraction_schema_version, resolution_reuse_epoch,
                        analyzer_version, codec_version, limits_json
                   FROM delta_resolution_meta
                  WHERE singleton = 1",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| e.to_string())?;

        let Some((gen_id, ext_ver, epoch, analyzer_ver, codec_ver, limits_json)) = row else {
            return Err("no persisted SQLite delta metadata for latest generation".to_string());
        };
        if gen_id != i64::from(latest_gen) {
            return Err(format!(
                "delta metadata bound to generation {gen_id}, expected {latest_gen}"
            ));
        }
        if ext_ver != devmap_extract::cache::EXTRACTION_SCHEMA_VERSION {
            return Err(format!(
                "delta extraction schema mismatch: saved={ext_ver}, expected={}",
                devmap_extract::cache::EXTRACTION_SCHEMA_VERSION
            ));
        }
        if epoch != RESOLUTION_REUSE_EPOCH {
            return Err(format!(
                "delta resolution reuse epoch mismatch: saved={epoch}, expected={RESOLUTION_REUSE_EPOCH}"
            ));
        }
        if analyzer_ver != devmap_extract::cache::ANALYZER_VERSION {
            return Err(format!(
                "delta analyzer version mismatch: saved={analyzer_ver}, expected={}",
                devmap_extract::cache::ANALYZER_VERSION
            ));
        }
        if codec_ver != i64::from(devmap_resolve::resolver::bincodec::BINCODEC_FORMAT_VERSION) {
            return Err(format!(
                "delta codec version mismatch: saved={codec_ver}, expected={}",
                devmap_resolve::resolver::bincodec::BINCODEC_FORMAT_VERSION
            ));
        }
        let receipt: ReuseBudgetReceipt = serde_json::from_str(&limits_json)
            .map_err(|e| format!("delta limits_json malformed: {e}"))?;
        if !limits_match_receipt(&receipt, limits) {
            return Err("resolution limits changed since last full resolve".to_string());
        }
        let delta_rows: i64 = snapshot
            .query_row("SELECT COUNT(*) FROM delta_file_state", [], |row| {
                row.get(0)
            })
            .map_err(|e| e.to_string())?;
        let gen_files: i64 = snapshot
            .query_row(
                "SELECT COUNT(*) FROM generation_files WHERE generation_id = ?1",
                [i64::from(latest_gen)],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        if delta_rows != gen_files {
            return Err(format!(
                "delta_file_state row count ({delta_rows}) disagrees with generation {latest_gen} file count ({gen_files})"
            ));
        }
        Ok(())
    }

    /// Load and verify the persisted [`Resolver`] snapshot from SQLite
    /// `delta_resolution_meta`.
    pub fn load_delta_resolver(
        &self,
        manifests: &devmap_extract::ProjectManifests,
    ) -> Result<Resolver, String> {
        let blob: Vec<u8> = {
            let conn = lock_conn(&self.conn).map_err(|e| e.to_string())?;
            conn.query_row(
                "SELECT resolver_snapshot_blob FROM delta_resolution_meta WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .map_err(|e| format!("read delta resolver snapshot from SQLite: {e}"))?
        };
        let decoder = zstd::stream::Decoder::new(blob.as_slice())
            .map_err(|e| format!("zstd decoder init for delta resolver: {e}"))?;
        Resolver::read_snapshot(decoder, manifests)
    }

    /// Load lightweight [`ResolutionMetaSnapshot`] (`file_index_deps`,
    /// `seam_state`, `usage`) from SQLite without touching heavy edge blobs.
    pub fn load_delta_resolution_meta(&self) -> Result<ResolutionMetaSnapshot, String> {
        type RawMetaRows = (Vec<u8>, String, Vec<(String, Vec<u8>)>);
        let (seam_blob, usage_json, raw_deps): RawMetaRows = {
            let conn = lock_conn(&self.conn).map_err(|e| e.to_string())?;
            let (seam_blob, usage_json): (Vec<u8>, String) = conn
                .query_row(
                    "SELECT seam_state_blob, usage_json FROM delta_resolution_meta WHERE singleton = 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(|e| format!("read delta resolution meta from SQLite: {e}"))?;
            let mut stmt = conn
                .prepare(
                    "SELECT p.path, d.deps_blob
                       FROM delta_file_state d
                       JOIN paths p ON p.id = d.file_id",
                )
                .map_err(|e| format!("prepare delta_file_state deps query: {e}"))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
                })
                .map_err(|e| format!("query delta_file_state deps: {e}"))?;
            let mut raw = Vec::new();
            for row in rows {
                raw.push(row.map_err(|e| e.to_string())?);
            }
            (seam_blob, usage_json, raw)
        };

        let seam_state: devmap_resolve::resolver::SeamIndexState = decode_zst_bincode(&seam_blob)?;
        let usage: ResolutionBudgetUsage = serde_json::from_str(&usage_json)
            .map_err(|e| format!("decode delta usage_json: {e}"))?;
        let decoded_deps: Result<Vec<(String, Vec<u64>)>, String> = raw_deps
            .into_par_iter()
            .map(|(path, deps_blob)| Ok((path, decode_deps_blob(&deps_blob)?)))
            .collect();
        let file_index_deps: BTreeMap<String, Vec<u64>> = decoded_deps?.into_iter().collect();
        Ok(ResolutionMetaSnapshot {
            file_index_deps,
            seam_state,
            usage,
        })
    }

    /// Reconstruct [`ResolutionEdgesSnapshot`] (non-`WiredTo` edges and
    /// unresolved references in deterministic `source_file` order) from the
    /// canonical `edge_rows` and `unresolved_rows` tables (`valid_to IS NULL`),
    /// plus the previous generation's `WiredTo` edges from
    /// `delta_resolution_meta.wired_to_edges_blob`.
    pub fn load_delta_resolution_edges(
        &self,
    ) -> Result<(ResolutionEdgesSnapshot, Vec<ResolvedEdge>), String> {
        struct RawUnresolvedRow {
            source_symbol: String,
            callee_name: String,
            reason_id: u32,
            class_id: u32,
            receiver: Option<String>,
        }

        let (
            wired_to_blob,
            ranked_paths,
            mut edge_buckets,
            raw_unres_buckets,
            text_by_id,
            used_reason_ids,
            used_class_ids,
            total_edges,
            total_unres,
        ) = {
            let conn = lock_conn(&self.conn).map_err(|e| e.to_string())?;
            // Fail closed if `delta_file_state` contains non-empty legacy or
            // tampered `edges_blob` / `unresolved_blob` payloads, triggering a
            // clean full rebuild that compacts them to empty blobs.
            let has_non_empty_dup_blobs: i64 = conn
                .query_row(
                    "SELECT EXISTS(
                         SELECT 1 FROM delta_file_state
                          WHERE LENGTH(edges_blob) > 0 OR LENGTH(unresolved_blob) > 0
                     )",
                    [],
                    |row| row.get(0),
                )
                .map_err(|e| format!("check delta_file_state blob invariants: {e}"))?;
            if has_non_empty_dup_blobs != 0 {
                return Err(
                    "delta_file_state contains non-empty legacy or corrupt edges_blob/unresolved_blob"
                        .to_string(),
                );
            }
            let (meta_gen_id, wired_to_blob): (i64, Vec<u8>) = conn
                .query_row(
                    "SELECT generation_id, wired_to_edges_blob FROM delta_resolution_meta WHERE singleton = 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(|e| format!("read delta wired_to_edges_blob from SQLite: {e}"))?;
            let expected_edge_count: i64 = conn
                .query_row(
                    "SELECT edge_count FROM generation_status_summary WHERE generation_id = ?1",
                    params![meta_gen_id],
                    |row| row.get(0),
                )
                .map_err(|e| {
                    format!("read generation_status_summary.edge_count for delta integrity: {e}")
                })?;

            // Load `paths` once and assign dense lexicographical ranks so we
            // can bucket edges and unresolved rows directly by `source_file`
            // order in O(1) without HashMap lookups or full-corpus String sorts.
            let mut raw_paths: Vec<(usize, String)> = Vec::new();
            let mut max_path_id: usize = 0;
            {
                let mut stmt = conn
                    .prepare("SELECT id, path FROM paths")
                    .map_err(|e| format!("prepare paths lookup: {e}"))?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(|e| format!("query paths lookup: {e}"))?;
                for row in rows {
                    let (id, path) = row.map_err(|e| e.to_string())?;
                    let uid = usize::try_from(id).map_err(|_| format!("negative paths.id={id}"))?;
                    if uid > max_path_id {
                        max_path_id = uid;
                    }
                    raw_paths.push((uid, path));
                }
            }
            raw_paths.sort_unstable_by(|a, b| a.1.cmp(&b.1));
            let num_paths = raw_paths.len();
            let mut path_rank_by_id: Vec<u32> = vec![u32::MAX; max_path_id + 1];
            let mut ranked_paths: Vec<String> = Vec::with_capacity(num_paths);
            for (rank, (uid, path)) in raw_paths.into_iter().enumerate() {
                path_rank_by_id[uid] = rank as u32;
                ranked_paths.push(path);
            }
            let lookup_path_rank = |id: i64, table: &str| -> Result<usize, String> {
                let uid = usize::try_from(id)
                    .map_err(|_| format!("invalid paths.id={id} for {table}"))?;
                let rank = path_rank_by_id.get(uid).copied().unwrap_or(u32::MAX);
                if rank == u32::MAX {
                    return Err(format!("missing paths.id={id} for {table}"));
                }
                Ok(rank as usize)
            };

            // Reconstruct non-WiredTo live edges from `edge_rows`, bucketed
            // directly by `source_file` lexicographical rank.
            // Share one `Arc<Resolution>` per non-fanout `ResolutionKind` to
            // avoid ~596K per-row allocations; allocate a distinct `Arc` for
            // each `Dispatch`/`AmbiguousGlobal`/`LanguageServerDispatch` edge
            // so `devmap-analyze`'s `seen_fanouts` pointer check matches cold
            // builds.
            let mut single_arcs: HashMap<ResolutionKind, Arc<Resolution>> = HashMap::new();
            let mut edge_buckets: Vec<Vec<ResolvedEdge>> =
                (0..num_paths).map(|_| Vec::new()).collect();
            let mut total_edges: usize = 0;
            let mut wired_to_rows: usize = 0;
            {
                let mut stmt = conn
                    .prepare(
                        "SELECT source_file_id, target_file_id, source_symbol, target_symbol,
                                edge_kind, confidence, resolution, candidate_total
                           FROM edge_rows
                          WHERE valid_to IS NULL",
                    )
                    .map_err(|e| format!("prepare canonical edge_rows scan: {e}"))?;
                let mut rows = stmt
                    .query([])
                    .map_err(|e| format!("query canonical edge_rows scan: {e}"))?;
                while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                    let edge_kind_str = row
                        .get_ref(4)
                        .map_err(|e| e.to_string())?
                        .as_str()
                        .map_err(|e| e.to_string())?;
                    if edge_kind_str == "WiredTo" {
                        wired_to_rows += 1;
                        continue;
                    }
                    let src_id: i64 = row.get(0).map_err(|e| e.to_string())?;
                    let tgt_id: i64 = row.get(1).map_err(|e| e.to_string())?;
                    let src_rank = lookup_path_rank(src_id, "edge_rows")?;
                    let tgt_rank = lookup_path_rank(tgt_id, "edge_rows")?;
                    let source_file = ranked_paths[src_rank].clone();
                    let target_file = ranked_paths[tgt_rank].clone();
                    let source_symbol: String = row.get(2).map_err(|e| e.to_string())?;
                    let target_symbol: String = row.get(3).map_err(|e| e.to_string())?;
                    let edge_kind = crate::edge_index::edge_kind_from_stored(edge_kind_str)
                        .map_err(|e| e.to_string())?;
                    let confidence: f64 = row.get(5).map_err(|e| e.to_string())?;
                    let res_label = row
                        .get_ref(6)
                        .map_err(|e| e.to_string())?
                        .as_str_or_null()
                        .map_err(|e| e.to_string())?;
                    let candidate_total: Option<i64> = row.get(7).map_err(|e| e.to_string())?;

                    let (evidence, resolution) = match res_label {
                        Some(label) => {
                            let kind = crate::edge_index::resolution_kind_from_stored(label)
                                .map_err(|e| e.to_string())?;
                            let ev = Some(Evidence {
                                kind,
                                source: ResolutionSource::Resolver,
                            });
                            let res = if matches!(
                                kind,
                                ResolutionKind::Dispatch
                                    | ResolutionKind::AmbiguousGlobal
                                    | ResolutionKind::LanguageServerDispatch
                            ) {
                                Arc::new(reconstruct_edge_resolution(kind, candidate_total))
                            } else {
                                Arc::clone(single_arcs.entry(kind).or_insert_with(|| {
                                    Arc::new(reconstruct_edge_resolution(kind, None))
                                }))
                            };
                            (ev, Some(res))
                        }
                        None => (None, None),
                    };

                    edge_buckets[src_rank].push(ResolvedEdge {
                        source_file,
                        target_file,
                        source_symbol,
                        target_symbol,
                        edge_kind,
                        confidence: Confidence(confidence as f32),
                        resolution,
                        evidence,
                        details: None,
                        access_mode: None,
                    });
                    total_edges += 1;
                }
            }
            let live_edge_count = i64::try_from(total_edges + wired_to_rows).unwrap_or(i64::MAX);
            if live_edge_count != expected_edge_count {
                return Err(format!(
                    "canonical edge_rows live count ({live_edge_count}) disagrees with generation_status_summary.edge_count ({expected_edge_count})"
                ));
            }

            // Load `unresolved_texts` into a dense Vec indexed by `id` so we
            // can parse referenced texts in parallel on Rayon after releasing
            // the SQLite lock.
            let max_text_id: usize = conn
                .query_row(
                    "SELECT COALESCE(MAX(id), 0) FROM unresolved_texts",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(|e| format!("query max unresolved_texts id: {e}"))
                .and_then(|n| {
                    usize::try_from(n).map_err(|_| format!("negative max unresolved_texts.id={n}"))
                })?;
            let mut text_by_id: Vec<Option<String>> = vec![None; max_text_id + 1];
            {
                let mut stmt = conn
                    .prepare("SELECT id, text FROM unresolved_texts")
                    .map_err(|e| format!("prepare unresolved_texts lookup: {e}"))?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(|e| format!("query unresolved_texts lookup: {e}"))?;
                for row in rows {
                    let (id, text) = row.map_err(|e| e.to_string())?;
                    let uid = usize::try_from(id)
                        .map_err(|_| format!("negative unresolved_texts.id={id}"))?;
                    if uid < text_by_id.len() {
                        text_by_id[uid] = Some(text);
                    }
                }
            }

            let mut used_reason_ids: Vec<bool> = vec![false; max_text_id + 1];
            let mut used_class_ids: Vec<bool> = vec![false; max_text_id + 1];
            let mut raw_unres_buckets: Vec<Vec<RawUnresolvedRow>> =
                (0..num_paths).map(|_| Vec::new()).collect();
            let mut total_unres: usize = 0;
            {
                let mut stmt = conn
                    .prepare(
                        "SELECT source_file_id, source_symbol, callee_name,
                                reason_id, classification_id, receiver
                           FROM unresolved_rows
                          WHERE valid_to IS NULL",
                    )
                    .map_err(|e| format!("prepare canonical unresolved_rows scan: {e}"))?;
                let mut rows = stmt
                    .query([])
                    .map_err(|e| format!("query canonical unresolved_rows scan: {e}"))?;
                while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                    let src_id: i64 = row.get(0).map_err(|e| e.to_string())?;
                    let src_rank = lookup_path_rank(src_id, "unresolved_rows")?;
                    let source_symbol: String = row.get(1).map_err(|e| e.to_string())?;
                    let callee_name: String = row.get(2).map_err(|e| e.to_string())?;
                    let reason_id: i64 = row.get(3).map_err(|e| e.to_string())?;
                    let class_id: i64 = row.get(4).map_err(|e| e.to_string())?;
                    let receiver: Option<String> = row.get(5).map_err(|e| e.to_string())?;

                    let r_uid = usize::try_from(reason_id)
                        .map_err(|_| format!("invalid reason_id={reason_id}"))?;
                    let c_uid = usize::try_from(class_id)
                        .map_err(|_| format!("invalid classification_id={class_id}"))?;
                    if r_uid >= text_by_id.len() || text_by_id[r_uid].is_none() {
                        return Err(format!(
                            "missing unresolved_texts.id={reason_id} for reason"
                        ));
                    }
                    if c_uid >= text_by_id.len() || text_by_id[c_uid].is_none() {
                        return Err(format!(
                            "missing unresolved_texts.id={class_id} for classification"
                        ));
                    }
                    used_reason_ids[r_uid] = true;
                    used_class_ids[c_uid] = true;

                    raw_unres_buckets[src_rank].push(RawUnresolvedRow {
                        source_symbol,
                        callee_name,
                        reason_id: r_uid as u32,
                        class_id: c_uid as u32,
                        receiver,
                    });
                    total_unres += 1;
                }
            }

            (
                wired_to_blob,
                ranked_paths,
                edge_buckets,
                raw_unres_buckets,
                text_by_id,
                used_reason_ids,
                used_class_ids,
                total_edges,
                total_unres,
            )
        };

        // Decode `wired_to_edges_blob`, parse distinct unresolved texts, and
        // sort per-file edge/unresolved buckets in parallel on Rayon after
        // releasing the SQLite lock.
        let (wired_to_res, (edges, unresolved_res)) = rayon::join(
            || decode_zst_bincode::<Vec<ResolvedEdge>>(&wired_to_blob),
            || {
                rayon::join(
                    || {
                        edge_buckets.par_iter_mut().for_each(|bucket| {
                            if bucket.len() > 1 {
                                bucket.sort_unstable_by(|left, right| {
                                    left.source_symbol
                                        .cmp(&right.source_symbol)
                                        .then_with(|| left.target_file.cmp(&right.target_file))
                                        .then_with(|| left.target_symbol.cmp(&right.target_symbol))
                                        .then_with(|| {
                                            edge_kind_debug_name(left.edge_kind)
                                                .cmp(edge_kind_debug_name(right.edge_kind))
                                        })
                                        .then_with(|| {
                                            left.confidence
                                                .0
                                                .to_bits()
                                                .cmp(&right.confidence.0.to_bits())
                                        })
                                        .then_with(|| {
                                            let l = left
                                                .resolution
                                                .as_deref()
                                                .map(|r| r.kind().label());
                                            let r = right
                                                .resolution
                                                .as_deref()
                                                .map(|r| r.kind().label());
                                            l.cmp(&r)
                                        })
                                });
                                // Preserve exact multiset multiplicity from canonical `edge_rows`
                                // across `ResolutionEdgesSnapshot::apply_delta` (`merge_sorted_edges`
                                // deduplicates consecutive rows where `edges_equal` is true, which
                                // includes `details`). Rows whose canonical tuple repeats within the
                                // same file receive a synthetic disambiguating `details` tag so none
                                // are silently dropped.
                                let mut dup_run: usize = 0;
                                for i in 1..bucket.len() {
                                    let same = bucket[i - 1].source_symbol
                                        == bucket[i].source_symbol
                                        && bucket[i - 1].target_file == bucket[i].target_file
                                        && bucket[i - 1].target_symbol == bucket[i].target_symbol
                                        && bucket[i - 1].edge_kind == bucket[i].edge_kind
                                        && bucket[i - 1].confidence.0.to_bits()
                                            == bucket[i].confidence.0.to_bits()
                                        && bucket[i - 1].resolution == bucket[i].resolution;
                                    if same {
                                        dup_run += 1;
                                        bucket[i].details = Some(format!("#{dup_run}"));
                                    } else {
                                        dup_run = 0;
                                    }
                                }
                            }
                        });
                        let mut flat = Vec::with_capacity(total_edges);
                        for mut bucket in edge_buckets {
                            flat.append(&mut bucket);
                        }
                        flat
                    },
                    || -> Result<Vec<UnresolvedReference>, String> {
                        let parsed_reasons: Vec<Option<(Arc<Resolution>, UnresolvedKind)>> =
                            used_reason_ids
                                .into_par_iter()
                                .enumerate()
                                .map(
                                    |(id, used)| -> Result<
                                        Option<(Arc<Resolution>, UnresolvedKind)>,
                                        String,
                                    > {
                                        if !used {
                                            return Ok(None);
                                        }
                                        let text = text_by_id[id].as_deref().ok_or_else(|| {
                                            format!("missing unresolved_texts.id={id} for reason")
                                        })?;
                                        let res = Arc::new(parse_resolution_debug(text)?);
                                        let kind = infer_unresolved_kind(&res);
                                        Ok(Some((res, kind)))
                                    },
                                )
                                .collect::<Result<Vec<_>, String>>()?;

                        let parsed_classes: Vec<Option<UnresolvedClass>> = used_class_ids
                            .into_par_iter()
                            .enumerate()
                            .map(|(id, used)| -> Result<Option<UnresolvedClass>, String> {
                                if !used {
                                    return Ok(None);
                                }
                                let text = text_by_id[id].as_deref().ok_or_else(|| {
                                    format!("missing unresolved_texts.id={id} for classification")
                                })?;
                                Ok(Some(parse_unresolved_class(text)?))
                            })
                            .collect::<Result<Vec<_>, String>>()?;

                        let mut unres_buckets: Vec<Vec<UnresolvedReference>> = raw_unres_buckets
                            .into_par_iter()
                            .enumerate()
                            .map(|(rank, raw_bucket)| {
                                if raw_bucket.is_empty() {
                                    return Vec::new();
                                }
                                let source_file = &ranked_paths[rank];
                                let mut bucket: Vec<UnresolvedReference> =
                                    Vec::with_capacity(raw_bucket.len());
                                for r in raw_bucket {
                                    let (res, kind) = parsed_reasons[r.reason_id as usize]
                                        .as_ref()
                                        .expect("validated reason_id");
                                    let class = parsed_classes[r.class_id as usize]
                                        .as_ref()
                                        .expect("validated class_id")
                                        .clone();
                                    bucket.push(UnresolvedReference {
                                        source_file: source_file.clone(),
                                        source_symbol: r.source_symbol,
                                        callee_name: r.callee_name,
                                        kind: *kind,
                                        resolution: Arc::clone(res),
                                        class,
                                        receiver: r.receiver,
                                        site: None,
                                    });
                                }
                                if bucket.len() > 1 {
                                    bucket.sort_unstable_by(|left, right| {
                                        (&left.source_symbol, &left.callee_name)
                                            .cmp(&(&right.source_symbol, &right.callee_name))
                                    });
                                }
                                bucket
                            })
                            .collect();

                        let mut flat = Vec::with_capacity(total_unres);
                        for bucket in &mut unres_buckets {
                            flat.append(bucket);
                        }
                        Ok(flat)
                    },
                )
            },
        );

        let wired_to = wired_to_res?;
        let unresolved = unresolved_res?;
        Ok((ResolutionEdgesSnapshot { edges, unresolved }, wired_to))
    }

    /// Load the latest generation's extractions from SQLite `file_payloads`
    /// for incremental analysis.
    pub fn load_delta_analysis_extractions(&self) -> Result<Vec<Extraction>, String> {
        self.latest_extractions().map_err(|e| e.to_string())
    }

    /// Count how many per-file rows currently exist in `delta_file_state` (for
    /// migration and incremental-write tests).
    pub fn delta_file_state_count(&self) -> rusqlite::Result<usize> {
        let conn = lock_conn(&self.conn)?;
        if !Self::relation_is_table(&conn, "delta_file_state")? {
            return Ok(0);
        }
        let count: i64 =
            conn.query_row("SELECT COUNT(*) FROM delta_file_state", [], |r| r.get(0))?;
        Ok(usize::try_from(count).unwrap_or(0))
    }

    /// Count how many rows in `delta_file_state` were last updated at
    /// `generation_id` (proves incremental builds only touch affected file rows).
    pub fn delta_file_state_count_at_generation(
        &self,
        generation_id: u32,
    ) -> rusqlite::Result<usize> {
        let conn = lock_conn(&self.conn)?;
        if !Self::relation_is_table(&conn, "delta_file_state")? {
            return Ok(0);
        }
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM delta_file_state WHERE generation_id = ?1",
            params![i64::from(generation_id)],
            |r| r.get(0),
        )?;
        Ok(usize::try_from(count).unwrap_or(0))
    }
}

#[cfg(feature = "parse")]
fn edge_kind_debug_name(kind: EdgeKind) -> &'static str {
    match kind {
        EdgeKind::Imports => "Imports",
        EdgeKind::Calls => "Calls",
        EdgeKind::Contains => "Contains",
        EdgeKind::Defines => "Defines",
        EdgeKind::Instantiates => "Instantiates",
        EdgeKind::Extends => "Extends",
        EdgeKind::Implements => "Implements",
        EdgeKind::SubscribesTo => "SubscribesTo",
        EdgeKind::HandlesRoute => "HandlesRoute",
        EdgeKind::Registers => "Registers",
        EdgeKind::WiredTo => "WiredTo",
        EdgeKind::MemberOf => "MemberOf",
        EdgeKind::DependsOn => "DependsOn",
        EdgeKind::TaintFlow => "TaintFlow",
        EdgeKind::References => "References",
    }
}

#[cfg(feature = "parse")]
fn reconstruct_edge_resolution(kind: ResolutionKind, candidate_total: Option<i64>) -> Resolution {
    let dummy_candidates = |n: Option<i64>| -> Arc<[(String, String)]> {
        let len = n.and_then(|v| usize::try_from(v).ok()).unwrap_or(0);
        let items: Vec<(String, String)> =
            (0..len).map(|_| (String::new(), String::new())).collect();
        Arc::from(items)
    };
    match kind {
        ResolutionKind::SameFile => Resolution::SameFile {
            target_symbol: String::new(),
            target_file: String::new(),
        },
        ResolutionKind::SamePackage => Resolution::SamePackage {
            target_symbol: String::new(),
            target_file: String::new(),
            package_name: String::new(),
        },
        ResolutionKind::ImportScoped => Resolution::ImportScoped {
            target_symbol: String::new(),
            target_file: String::new(),
            imported_from: String::new(),
        },
        ResolutionKind::ReceiverType => Resolution::ReceiverType {
            target_symbol: String::new(),
            target_file: String::new(),
            receiver_type: String::new(),
        },
        ResolutionKind::LanguageServer => Resolution::LanguageServer {
            target_symbol: String::new(),
            target_file: String::new(),
            server: String::new(),
            server_version: String::new(),
        },
        ResolutionKind::UniqueGlobal => Resolution::UniqueGlobal {
            target_symbol: String::new(),
            target_file: String::new(),
            family: LangFamily::Generic,
        },
        ResolutionKind::Structural => Resolution::Structural {
            target_symbol: String::new(),
            target_file: String::new(),
        },
        ResolutionKind::Dispatch => Resolution::Dispatch {
            candidates: dummy_candidates(candidate_total),
            via_file: String::new(),
            via_symbol: String::new(),
        },
        ResolutionKind::AmbiguousGlobal => Resolution::AmbiguousGlobal {
            candidates: dummy_candidates(candidate_total),
            family: LangFamily::Generic,
        },
        ResolutionKind::LanguageServerDispatch => Resolution::LanguageServerDispatch {
            candidates: dummy_candidates(candidate_total),
            server: String::new(),
            server_version: String::new(),
        },
        ResolutionKind::Unresolved => Resolution::Unresolved {
            reason: String::new(),
        },
    }
}

#[cfg(feature = "parse")]
fn parse_unresolved_class(label: &str) -> Result<UnresolvedClass, String> {
    match label {
        "builtin" => Ok(UnresolvedClass::Builtin),
        "host_global" => Ok(UnresolvedClass::HostGlobal {
            environment: String::new(),
        }),
        "local_binding" => Ok(UnresolvedClass::LocalBinding),
        "external" => Ok(UnresolvedClass::External {
            module: String::new(),
        }),
        "uninferred_receiver" => Ok(UnresolvedClass::UninferredReceiver),
        "unresolved_member" => Ok(UnresolvedClass::UnresolvedMember),
        "no_namesake" => Ok(UnresolvedClass::NoNamesake),
        "module_path" => Ok(UnresolvedClass::ModulePath),
        "unresolved" => Ok(UnresolvedClass::Unresolved),
        other => Err(format!("unknown unresolved_rows classification {other:?}")),
    }
}

#[cfg(feature = "parse")]
fn infer_unresolved_kind(resolution: &Resolution) -> UnresolvedKind {
    match resolution {
        Resolution::Unresolved { reason } => {
            if reason.starts_with("relative import ") {
                UnresolvedKind::Import
            } else if reason.starts_with("route middleware ")
                || reason.starts_with("route handler ")
            {
                UnresolvedKind::Route
            } else if reason.starts_with("no resolution rung matched ")
                && reason.contains(" reference ")
            {
                UnresolvedKind::Reference
            } else {
                UnresolvedKind::Call
            }
        }
        _ => UnresolvedKind::Call,
    }
}

#[cfg(feature = "parse")]
fn parse_lang_family(name: &str) -> Result<LangFamily, String> {
    match name {
        "Python" => Ok(LangFamily::Python),
        "JsTs" => Ok(LangFamily::JsTs),
        "Go" => Ok(LangFamily::Go),
        "Rust" => Ok(LangFamily::Rust),
        "CStyle" => Ok(LangFamily::CStyle),
        "Java" => Ok(LangFamily::Java),
        "CSharp" => Ok(LangFamily::CSharp),
        "Swift" => Ok(LangFamily::Swift),
        "Kotlin" => Ok(LangFamily::Kotlin),
        "Ruby" => Ok(LangFamily::Ruby),
        "Php" => Ok(LangFamily::Php),
        "Scala" => Ok(LangFamily::Scala),
        "Lua" => Ok(LangFamily::Lua),
        "R" => Ok(LangFamily::R),
        "Dart" => Ok(LangFamily::Dart),
        "Erlang" => Ok(LangFamily::Erlang),
        "Nix" => Ok(LangFamily::Nix),
        "Pascal" => Ok(LangFamily::Pascal),
        "Shell" => Ok(LangFamily::Shell),
        "Solidity" => Ok(LangFamily::Solidity),
        "Sql" => Ok(LangFamily::Sql),
        "Hcl" => Ok(LangFamily::Hcl),
        "Protobuf" => Ok(LangFamily::Protobuf),
        "Powershell" => Ok(LangFamily::Powershell),
        "Generic" => Ok(LangFamily::Generic),
        other => Err(format!("unknown LangFamily {other:?} in unresolved_texts")),
    }
}

/// Parse a Rust `{:?}`-escaped string literal starting at `input[0] == '"'`,
/// returning the unescaped string and the remaining slice after the closing `"`.
#[cfg(feature = "parse")]
fn parse_rust_debug_str(input: &str) -> Result<(String, &str), String> {
    let mut chars = input.char_indices();
    match chars.next() {
        Some((_, '"')) => {}
        _ => return Err(format!("expected '\"' at start of Debug string: {input:?}")),
    }
    let mut out = String::new();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '"' => return Ok((out, &input[idx + 1..])),
            '\\' => {
                let Some((_, esc)) = chars.next() else {
                    return Err("truncated escape in Debug string".to_string());
                };
                match esc {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    '\'' => out.push('\''),
                    '0' => out.push('\0'),
                    'u' => {
                        match chars.next() {
                            Some((_, '{')) => {}
                            _ => return Err("expected '{' after \\u in Debug string".to_string()),
                        }
                        let mut hex = String::new();
                        loop {
                            match chars.next() {
                                Some((_, '}')) => break,
                                Some((_, c)) => hex.push(c),
                                None => {
                                    return Err("unterminated \\u{...} in Debug string".to_string())
                                }
                            }
                        }
                        let code = u32::from_str_radix(&hex, 16)
                            .map_err(|e| format!("invalid \\u{{{hex}}} escape: {e}"))?;
                        let decoded = char::from_u32(code)
                            .ok_or_else(|| format!("invalid unicode scalar \\u{{{hex}}}"))?;
                        out.push(decoded);
                    }
                    other => {
                        return Err(format!("unsupported escape \\{other} in Debug string"));
                    }
                }
            }
            other => out.push(other),
        }
    }
    Err("unterminated Debug string literal".to_string())
}

#[cfg(feature = "parse")]
type CandidateList = Arc<[(String, String)]>;

#[cfg(feature = "parse")]
fn parse_candidates_list(input: &str) -> Result<(CandidateList, &str), String> {
    let mut rest = input
        .strip_prefix('[')
        .ok_or_else(|| format!("expected '[' for candidates list: {input:?}"))?;
    let mut out = Vec::new();
    loop {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix(']') {
            return Ok((Arc::from(out), after));
        }
        rest = rest
            .strip_prefix('(')
            .ok_or_else(|| format!("expected '(' in candidates list: {rest:?}"))?;
        let (file, after_file) = parse_rust_debug_str(rest)?;
        let after_comma = after_file.strip_prefix(", ").ok_or_else(|| {
            format!("expected ', ' between candidate tuple elements: {after_file:?}")
        })?;
        let (sym, after_sym) = parse_rust_debug_str(after_comma)?;
        rest = after_sym
            .strip_prefix(')')
            .ok_or_else(|| format!("expected ')' after candidate tuple: {after_sym:?}"))?;
        out.push((file, sym));
        if let Some(after_sep) = rest.strip_prefix(", ") {
            rest = after_sep;
        }
    }
}

/// Losslessly parse the `format!("{:?}", resolution)` text persisted in
/// `unresolved_texts.text` back into a [`Resolution`].
#[cfg(feature = "parse")]
fn parse_resolution_debug(text: &str) -> Result<Resolution, String> {
    if let Some(rest) = text.strip_prefix("Unresolved { reason: ") {
        let (reason, tail) = parse_rust_debug_str(rest)?;
        if tail == " }" {
            return Ok(Resolution::Unresolved { reason });
        }
        return Err(format!(
            "unexpected trailing text in Unresolved Debug format: {tail:?}"
        ));
    }
    if let Some(rest) = text.strip_prefix("AmbiguousGlobal { candidates: ") {
        let (candidates, tail) = parse_candidates_list(rest)?;
        let tail = tail
            .strip_prefix(", family: ")
            .ok_or_else(|| format!("expected ', family: ' in AmbiguousGlobal: {tail:?}"))?;
        let family_str = tail
            .strip_suffix(" }")
            .ok_or_else(|| format!("expected ' }}' at end of AmbiguousGlobal: {tail:?}"))?;
        let family = parse_lang_family(family_str)?;
        return Ok(Resolution::AmbiguousGlobal { candidates, family });
    }
    if let Some(rest) = text.strip_prefix("CappedGlobal { candidates: ") {
        let (candidates, tail) = parse_candidates_list(rest)?;
        let tail = tail
            .strip_prefix(", total: ")
            .ok_or_else(|| format!("expected ', total: ' in CappedGlobal: {tail:?}"))?;
        let (total, tail) = if let Some(after_none) = tail.strip_prefix("None") {
            (None, after_none)
        } else if let Some(after_some) = tail.strip_prefix("Some(") {
            let end = after_some
                .find(')')
                .ok_or_else(|| format!("unterminated Some(...) in CappedGlobal: {after_some:?}"))?;
            let n: usize = after_some[..end]
                .parse()
                .map_err(|e| format!("invalid total in CappedGlobal: {e}"))?;
            (Some(n), &after_some[end + 1..])
        } else {
            return Err(format!("invalid total field in CappedGlobal: {tail:?}"));
        };
        let tail = tail
            .strip_prefix(", limit: ")
            .ok_or_else(|| format!("expected ', limit: ' in CappedGlobal: {tail:?}"))?;
        let (limit, tail) = parse_rust_debug_str(tail)?;
        let tail = tail
            .strip_prefix(", family: ")
            .ok_or_else(|| format!("expected ', family: ' in CappedGlobal: {tail:?}"))?;
        let family_str = tail
            .strip_suffix(" }")
            .ok_or_else(|| format!("expected ' }}' at end of CappedGlobal: {tail:?}"))?;
        let family = parse_lang_family(family_str)?;
        return Ok(Resolution::CappedGlobal {
            candidates,
            total,
            limit: Arc::from(limit),
            family,
        });
    }
    if let Some(rest) = text.strip_prefix("Dispatch { candidates: ") {
        let (candidates, tail) = parse_candidates_list(rest)?;
        let tail = tail
            .strip_prefix(", via_file: ")
            .ok_or_else(|| format!("expected ', via_file: ' in Dispatch: {tail:?}"))?;
        let (via_file, tail) = parse_rust_debug_str(tail)?;
        let tail = tail
            .strip_prefix(", via_symbol: ")
            .ok_or_else(|| format!("expected ', via_symbol: ' in Dispatch: {tail:?}"))?;
        let (via_symbol, tail) = parse_rust_debug_str(tail)?;
        if tail == " }" {
            return Ok(Resolution::Dispatch {
                candidates,
                via_file,
                via_symbol,
            });
        }
        return Err(format!(
            "unexpected trailing text in Dispatch Debug format: {tail:?}"
        ));
    }
    if let Some(rest) = text.strip_prefix("LanguageServerDispatch { candidates: ") {
        let (candidates, tail) = parse_candidates_list(rest)?;
        let tail = tail
            .strip_prefix(", server: ")
            .ok_or_else(|| format!("expected ', server: ' in LanguageServerDispatch: {tail:?}"))?;
        let (server, tail) = parse_rust_debug_str(tail)?;
        let tail = tail.strip_prefix(", server_version: ").ok_or_else(|| {
            format!("expected ', server_version: ' in LanguageServerDispatch: {tail:?}")
        })?;
        let (server_version, tail) = parse_rust_debug_str(tail)?;
        if tail == " }" {
            return Ok(Resolution::LanguageServerDispatch {
                candidates,
                server,
                server_version,
            });
        }
        return Err(format!(
            "unexpected trailing text in LanguageServerDispatch Debug format: {tail:?}"
        ));
    }
    Err(format!(
        "unsupported Resolution Debug format in unresolved_texts: {text:?}"
    ))
}

#[cfg(all(test, feature = "parse"))]
mod tests {
    use super::*;

    #[test]
    fn deps_blob_roundtrips_sorted_unsorted_empty_and_legacy_raw() {
        assert_eq!(
            decode_deps_blob(&encode_deps_blob(&[]).unwrap()).unwrap(),
            Vec::<u64>::new()
        );

        let sorted = vec![1, 2, 100, 100, 1_000_000, u64::MAX - 5, u64::MAX];
        let enc_sorted = encode_deps_blob(&sorted).unwrap();
        assert_eq!(&enc_sorted[..4], DEPS_DELTA_VARINT_MAGIC);
        assert_eq!(decode_deps_blob(&enc_sorted).unwrap(), sorted);

        let unsorted = vec![500, 10, 999999, 42];
        let enc_unsorted = encode_deps_blob(&unsorted).unwrap();
        assert_eq!(&enc_unsorted[..4], DEPS_ZST_RAW_MAGIC);
        assert_eq!(decode_deps_blob(&enc_unsorted).unwrap(), unsorted);

        // Legacy uncompressed raw little-endian bytes still decode cleanly.
        let mut legacy = Vec::new();
        for &v in &unsorted {
            legacy.extend_from_slice(&v.to_le_bytes());
        }
        assert_eq!(decode_deps_blob(&legacy).unwrap(), unsorted);
    }

    #[test]
    fn resolution_debug_roundtrips_losslessly() {
        let cases = vec![
            Resolution::Unresolved {
                reason: "simple reason".to_string(),
            },
            Resolution::Unresolved {
                reason:
                    "quotes \"here\", backslash \\, newline\n, tab\t, unicode \u{0007} \u{2603}"
                        .to_string(),
            },
            Resolution::AmbiguousGlobal {
                candidates: Arc::from([
                    ("src/a.py".to_string(), "src/a.py::foo".to_string()),
                    ("src/b.py".to_string(), "src/b.py::foo".to_string()),
                ]),
                family: LangFamily::Python,
            },
            Resolution::CappedGlobal {
                candidates: Arc::from([("pkg/x.go".to_string(), "pkg/x.go::Run".to_string())]),
                total: Some(128),
                limit: Arc::from("candidate_visits"),
                family: LangFamily::Go,
            },
            Resolution::CappedGlobal {
                candidates: Arc::from([]),
                total: None,
                limit: Arc::from("degraded_candidates"),
                family: LangFamily::JsTs,
            },
            Resolution::Dispatch {
                candidates: Arc::from([("src/a.rs".to_string(), "src/a.rs::Foo.run".to_string())]),
                via_file: "src/trait.rs".to_string(),
                via_symbol: "src/trait.rs::Runner.run".to_string(),
            },
            Resolution::LanguageServerDispatch {
                candidates: Arc::from([("src/a.ts".to_string(), "src/a.ts::Impl.go".to_string())]),
                server: "tsserver".to_string(),
                server_version: "5.4.0".to_string(),
            },
        ];
        for case in cases {
            let formatted = format!("{case:?}");
            let parsed = parse_resolution_debug(&formatted)
                .unwrap_or_else(|e| panic!("failed to parse {formatted:?}: {e}"));
            assert_eq!(parsed, case);
            assert_eq!(format!("{parsed:?}"), formatted);
        }
    }

    #[test]
    fn unresolved_kind_inference_matches_resolver_prefixes() {
        assert_eq!(
            infer_unresolved_kind(&Resolution::Unresolved {
                reason: "relative import \"./foo\" in src/a.ts resolved to no indexed file"
                    .to_string()
            }),
            UnresolvedKind::Import
        );
        assert_eq!(
            infer_unresolved_kind(&Resolution::Unresolved {
                reason: "route handler \"index\" in src/app.ts bound to none of 0 same-family candidates"
                    .to_string()
            }),
            UnresolvedKind::Route
        );
        assert_eq!(
            infer_unresolved_kind(&Resolution::Unresolved {
                reason:
                    "route middleware \"auth\" in src/app.ts comes from external module \"express\""
                        .to_string()
            }),
            UnresolvedKind::Route
        );
        assert_eq!(
            infer_unresolved_kind(&Resolution::Unresolved {
                reason:
                    "no resolution rung matched Type reference \"Widget\" in src/a.ts family JsTs"
                        .to_string()
            }),
            UnresolvedKind::Reference
        );
        assert_eq!(
            infer_unresolved_kind(&Resolution::Unresolved {
                reason: "implicit receiver method is overridden by an indexed subtype".to_string()
            }),
            UnresolvedKind::Call
        );
    }
}
