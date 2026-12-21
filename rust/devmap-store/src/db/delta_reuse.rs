//! SQLite-backed delta reuse persistence and reconstruction.
//!
//! Replaces the external `resolution-delta-*/` `.bin.zst` sidecars and legacy
//! per-file `resolution-reuse-*/` `.json.zst` blobs with transactional SQLite
//! tables (`delta_resolution_meta`, `delta_file_state`, `delta_bucket_deps`,
//! `delta_resolver_patches`, `delta_patch_meta`, and
//! `delta_patch_prior_payloads`) inside `devmap.sqlite`.
//!
//! - On full builds, `save_generation_timed_with_policy` populates
//!   `delta_resolution_meta`, all per-file rows in `delta_file_state`, and the
//!   inverted `(bucket_id, file_id)` index in `delta_bucket_deps`, while
//!   clearing any pending `delta_resolver_patches`.
//! - On narrow incremental/delta builds below
//!   [`DELTA_RESOLVER_PATCH_COMPACT_THRESHOLD`], only changed/invalidated files
//!   are updated in `delta_file_state` and `delta_bucket_deps`, and a small
//!   patch row is appended to `delta_resolver_patches` (with tiny mutable meta
//!   in `delta_patch_meta`) instead of re-encoding and overwriting the
//!   multi-megabyte `delta_resolution_meta.resolver_snapshot_blob`.
//! - On delta load, `load_delta_resolver` replays pending
//!   `delta_resolver_patches` via `Resolver::update_extractions_delta` using
//!   cached `file_payloads` rows, and `load_delta_resolution_meta` queries only
//!   `mutated_buckets` in `delta_bucket_deps` without scanning
//!   `delta_file_state.deps_blob`.
//! - Once pending patches reach [`DELTA_RESOLVER_PATCH_COMPACT_THRESHOLD`],
//!   the updated `Resolver` is compacted back into
//!   `delta_resolution_meta.resolver_snapshot_blob` and the patch tables are
//!   cleared.
//! - Compatibility is keyed on `(generation_id, extraction_schema_version,
//!   resolution_reuse_epoch, analyzer_version, codec_version, limits)` rather
//!   than `binary_identity`, so compatible binary rebuilds keep reusing cached
//!   state.

use std::collections::BTreeMap;
#[cfg(feature = "parse")]
use std::collections::{BTreeSet, HashMap, HashSet};
#[cfg(feature = "parse")]
use std::path::Path;

#[cfg(feature = "parse")]
use super::Store;
#[cfg(feature = "parse")]
use super::{lock_conn, refusal};
#[cfg(feature = "parse")]
use devmap_analyze::AnalysisStatus;
#[cfg(feature = "parse")]
use devmap_extract::cache::CacheKey;
#[cfg(feature = "parse")]
use devmap_extract::detect_language;
#[cfg(feature = "parse")]
use devmap_extract::intern::CorpusInterner;
#[cfg(feature = "parse")]
use devmap_extract::model::{Confidence, EdgeKind, Extraction};
#[cfg(feature = "parse")]
use devmap_resolve::interned::{
    EdgeRef, InternedResolutionResult, InternedResolvedEdge, InternedUnresolvedReference,
    ResolutionPool, ResolutionView, UnresolvedClassRef, UnresolvedRef,
};
#[cfg(feature = "parse")]
use devmap_resolve::model::{AccessMode, Evidence, Resolution, UnresolvedKind};
#[cfg(feature = "parse")]
use devmap_resolve::resolver::{
    DeltaIndexOutcome, ResolutionBudgetUsage, ResolutionEdgesSnapshot, ResolutionMetaSnapshot,
    ReuseBudgetReceipt, RESOLUTION_REUSE_EPOCH,
};
#[cfg(feature = "parse")]
use devmap_resolve::{LimitPolicy, ResolutionLimits, ResolvedEdge, Resolver, UnresolvedReference};
#[cfg(feature = "parse")]
use rayon::prelude::*;
#[cfg(feature = "parse")]
use rusqlite::{params, params_from_iter, OptionalExtension, Transaction};

/// Number of incremental edits accumulated in `delta_resolver_patches` before
/// compacting the updated [`Resolver`] back into
/// `delta_resolution_meta.resolver_snapshot_blob`.
pub const DELTA_RESOLVER_PATCH_COMPACT_THRESHOLD: usize = 16;

#[cfg(feature = "parse")]
const DELTA_ZSTD_LEVEL: i32 = 1;

#[cfg(feature = "parse")]
const BUCKET_QUERY_CHUNK_SIZE: usize = 500;

/// Compact per-edit metadata recorded in `delta_resolver_patches` when a narrow
/// delta build skips rewriting `delta_resolution_meta.resolver_snapshot_blob`.
#[derive(Debug, Clone)]
pub struct DeltaResolverPatchPersist {
    /// Changed file paths for this incremental edit.
    pub changed_paths: Vec<String>,
    /// Content hashes of each changed file *before* this edit, used to load
    /// prior extractions during patch replay.
    pub prior_hashes: BTreeMap<String, u64>,
}

#[cfg(feature = "parse")]
const DELTA_STREAM_BATCH_FILES: usize = 256;

/// Zero-copy wire wrapper matching [`ResolvedEdge`] field order and Serde
/// attributes for byte-for-byte identical `bincodec` serialization.
#[cfg(feature = "parse")]
#[derive(serde::Serialize)]
struct WireResolvedEdge<'a> {
    source_file: &'a str,
    target_file: &'a str,
    source_symbol: &'a str,
    target_symbol: &'a str,
    edge_kind: EdgeKind,
    confidence: Confidence,
    resolution: Option<&'a Resolution>,
    evidence: Option<Evidence>,
    details: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    access_mode: Option<AccessMode>,
}

#[cfg(feature = "parse")]
impl<'a> From<EdgeRef<'a>> for WireResolvedEdge<'a> {
    #[inline]
    fn from(edge: EdgeRef<'a>) -> Self {
        Self {
            source_file: edge.source_file,
            target_file: edge.target_file,
            source_symbol: edge.source_symbol,
            target_symbol: edge.target_symbol,
            edge_kind: edge.edge_kind,
            confidence: edge.confidence,
            resolution: edge.resolution,
            evidence: edge.evidence,
            details: edge.details,
            access_mode: edge.access_mode,
        }
    }
}

/// Zero-copy wire wrapper matching [`devmap_resolve::model::UnresolvedClass`]
/// variant order for byte-for-byte identical `bincodec` serialization.
#[cfg(feature = "parse")]
#[derive(serde::Serialize)]
enum WireUnresolvedClass<'a> {
    Builtin,
    HostGlobal { environment: &'a str },
    LocalBinding,
    External { module: &'a str },
    UninferredReceiver,
    UnresolvedMember,
    NoNamesake,
    ModulePath,
    Unresolved,
}

#[cfg(feature = "parse")]
impl<'a> From<UnresolvedClassRef<'a>> for WireUnresolvedClass<'a> {
    #[inline]
    fn from(class: UnresolvedClassRef<'a>) -> Self {
        match class {
            UnresolvedClassRef::Builtin => Self::Builtin,
            UnresolvedClassRef::HostGlobal { environment } => Self::HostGlobal { environment },
            UnresolvedClassRef::LocalBinding => Self::LocalBinding,
            UnresolvedClassRef::External { module } => Self::External { module },
            UnresolvedClassRef::UninferredReceiver => Self::UninferredReceiver,
            UnresolvedClassRef::UnresolvedMember => Self::UnresolvedMember,
            UnresolvedClassRef::NoNamesake => Self::NoNamesake,
            UnresolvedClassRef::ModulePath => Self::ModulePath,
            UnresolvedClassRef::Unresolved => Self::Unresolved,
        }
    }
}

/// Zero-copy wire wrapper matching [`UnresolvedReference`] field order
/// (`site` is `#[serde(skip)]` on `UnresolvedReference`).
#[cfg(feature = "parse")]
#[derive(serde::Serialize)]
struct WireUnresolvedReference<'a> {
    source_file: &'a str,
    source_symbol: &'a str,
    callee_name: &'a str,
    kind: UnresolvedKind,
    resolution: &'a Resolution,
    class: WireUnresolvedClass<'a>,
    receiver: Option<&'a str>,
}

#[cfg(feature = "parse")]
impl<'a> From<UnresolvedRef<'a>> for WireUnresolvedReference<'a> {
    #[inline]
    fn from(u: UnresolvedRef<'a>) -> Self {
        Self {
            source_file: u.source_file,
            source_symbol: u.source_symbol,
            callee_name: u.callee_name,
            kind: u.kind,
            resolution: u.resolution,
            class: WireUnresolvedClass::from(u.class),
            receiver: u.receiver,
        }
    }
}

/// Pre-encoded delta reuse payload passed into [`crate::GenerationWriteOpts`]
/// so `save_generation_timed_with_policy` can persist delta metadata atomically
/// alongside the committed generation without keeping `Resolver` alive during
/// Stage 3/4.
#[derive(Debug, Clone)]
pub struct DeltaGenerationPersist {
    /// Zstd-compressed [`Resolver::write_snapshot`] bytes.
    /// `Some(blob)` on full builds and compaction builds (updates
    /// `delta_resolution_meta.resolver_snapshot_blob` and clears
    /// `delta_resolver_patches`). `None` on narrow delta builds that append a
    /// `resolver_patch` without rewriting the base snapshot blob.
    pub resolver_snapshot_blob: Option<Vec<u8>>,
    /// Compact resolver patch to append to `delta_resolver_patches` when
    /// `resolver_snapshot_blob` is `None`.
    pub resolver_patch: Option<DeltaResolverPatchPersist>,
    /// Zstd-compressed bincode bytes of `SeamIndexState`.
    pub seam_state_blob: Vec<u8>,
    /// JSON-serialized [`ReuseBudgetReceipt`] describing the active limits.
    pub limits_json: String,
    /// JSON-serialized [`ResolutionBudgetUsage`].
    pub usage_json: String,
    /// Per-file resolver index bucket dependencies to upsert into
    /// `delta_file_state` and `delta_bucket_deps`. On full builds this covers
    /// every resolved file; on delta builds this covers only the
    /// changed/invalidated files.
    pub affected_file_deps: BTreeMap<String, Vec<u64>>,
    /// When `true`, replace all rows in `delta_file_state` and
    /// `delta_bucket_deps` (cold/full build).
    /// When `false`, update only rows in `affected_file_deps` and delete rows
    /// in `deleted_paths`.
    pub full_replace_file_state: bool,
}

#[cfg(feature = "parse")]
fn encode_deps_blob(deps: &[u64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(deps.len().saturating_mul(8));
    for &bucket in deps {
        out.extend_from_slice(&bucket.to_le_bytes());
    }
    out
}

#[cfg(feature = "parse")]
fn decode_deps_blob(bytes: &[u8]) -> Result<Vec<u64>, String> {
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
    fn all_delta_tables_present(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
        Ok(Self::relation_is_table(conn, "delta_resolution_meta")?
            && Self::relation_is_table(conn, "delta_file_state")?
            && Self::relation_is_table(conn, "delta_bucket_deps")?
            && Self::relation_is_table(conn, "delta_resolver_patches")?
            && Self::relation_is_table(conn, "delta_patch_meta")?
            && Self::relation_is_table(conn, "delta_patch_prior_payloads")?)
    }

    /// Persist or clear SQLite delta reuse metadata inside the active
    /// generation commit transaction.
    pub(super) fn persist_delta_state_in_tx<R: ResolutionView + Sync>(
        tx: &Transaction<'_>,
        gen_id: u32,
        path_ids: &mut HashMap<String, u32>,
        resolution: &R,
        delta_state: Option<&DeltaGenerationPersist>,
        deleted_paths: &[String],
    ) -> rusqlite::Result<()> {
        if !Self::all_delta_tables_present(tx)? {
            tx.execute_batch(crate::schema::DELTA_REUSE_TABLES)?;
        }

        let Some(delta) = delta_state else {
            tx.execute("DELETE FROM delta_resolution_meta", [])?;
            tx.execute("DELETE FROM delta_file_state", [])?;
            tx.execute("DELETE FROM delta_bucket_deps", [])?;
            tx.execute("DELETE FROM delta_resolver_patches", [])?;
            tx.execute("DELETE FROM delta_patch_meta", [])?;
            tx.execute("DELETE FROM delta_patch_prior_payloads", [])?;
            return Ok(());
        };

        let wired_to_edges: Vec<WireResolvedEdge<'_>> = resolution
            .edges_iter()
            .filter(|e| e.edge_kind == EdgeKind::WiredTo)
            .map(WireResolvedEdge::from)
            .collect();
        let wired_to_blob = encode_zst_bincode(&wired_to_edges).map_err(refusal)?;

        if let Some(resolver_snapshot_blob) = delta.resolver_snapshot_blob.as_deref() {
            // Full build or compaction: update the singleton base snapshot and
            // clear any accumulated resolver patch rows.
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
                    resolver_snapshot_blob,
                    wired_to_blob.as_slice(),
                ],
            )?;
            tx.execute("DELETE FROM delta_resolver_patches", [])?;
            tx.execute("DELETE FROM delta_patch_meta", [])?;
            tx.execute("DELETE FROM delta_patch_prior_payloads", [])?;
        } else if let Some(patch) = &delta.resolver_patch {
            // Narrow delta edit: leave `delta_resolution_meta` untouched so
            // SQLite never rewrites the multi-megabyte `resolver_snapshot_blob`
            // row into the WAL or freelist.
            let changed_paths_json = serde_json::to_string(&patch.changed_paths).map_err(|e| {
                refusal(format!(
                    "serialize delta_resolver_patches changed_paths: {e}"
                ))
            })?;
            let prior_hashes_json = serde_json::to_string(&patch.prior_hashes).map_err(|e| {
                refusal(format!(
                    "serialize delta_resolver_patches prior_hashes: {e}"
                ))
            })?;
            tx.execute(
                "INSERT INTO delta_resolver_patches
                    (generation_id, changed_paths_json, prior_hashes_json)
                 VALUES (?1, ?2, ?3)",
                params![i64::from(gen_id), changed_paths_json, prior_hashes_json],
            )?;
            tx.execute(
                "INSERT INTO delta_patch_meta (
                    singleton,
                    generation_id,
                    usage_json,
                    seam_state_blob,
                    wired_to_edges_blob
                 ) VALUES (1, ?1, ?2, ?3, ?4)
                 ON CONFLICT(singleton) DO UPDATE SET
                    generation_id = excluded.generation_id,
                    usage_json = excluded.usage_json,
                    seam_state_blob = excluded.seam_state_blob,
                    wired_to_edges_blob = excluded.wired_to_edges_blob",
                params![
                    i64::from(gen_id),
                    delta.usage_json.as_str(),
                    delta.seam_state_blob.as_slice(),
                    wired_to_blob.as_slice(),
                ],
            )?;
        } else {
            return Err(refusal(
                "DeltaGenerationPersist must supply either resolver_snapshot_blob or resolver_patch",
            ));
        }

        if delta.full_replace_file_state {
            tx.execute("DELETE FROM delta_file_state", [])?;
            tx.execute("DELETE FROM delta_bucket_deps", [])?;
        } else if !deleted_paths.is_empty() {
            let mut read_old_stmt = tx.prepare(
                "SELECT d.file_id, d.deps_blob
                   FROM delta_file_state d
                   JOIN paths p ON p.id = d.file_id
                  WHERE p.path = ?1",
            )?;
            let mut del_bucket_stmt =
                tx.prepare("DELETE FROM delta_bucket_deps WHERE bucket_id = ?1 AND file_id = ?2")?;
            let mut del_state_stmt =
                tx.prepare("DELETE FROM delta_file_state WHERE file_id = ?1")?;
            for path in deleted_paths {
                let row: Option<(i64, Vec<u8>)> = read_old_stmt
                    .query_row(params![path], |r| Ok((r.get(0)?, r.get(1)?)))
                    .optional()?;
                if let Some((file_id, old_deps_blob)) = row {
                    if let Ok(old_deps) = decode_deps_blob(&old_deps_blob) {
                        for bucket in old_deps {
                            del_bucket_stmt.execute(params![bucket as i64, file_id])?;
                        }
                    }
                    del_state_stmt.execute(params![file_id])?;
                }
            }
        }

        if delta.affected_file_deps.is_empty() {
            return Ok(());
        }

        // Group edge indices (excluding WiredTo) and unresolved indices by
        // source_file only for the target files being written in this transaction.
        let mut edges_by_file: HashMap<&str, Vec<usize>> =
            HashMap::with_capacity(delta.affected_file_deps.len());
        let mut unresolved_by_file: HashMap<&str, Vec<usize>> =
            HashMap::with_capacity(delta.affected_file_deps.len());
        for path in delta.affected_file_deps.keys() {
            edges_by_file.insert(path.as_str(), Vec::new());
            unresolved_by_file.insert(path.as_str(), Vec::new());
        }
        for (idx, edge) in resolution.edges_iter().enumerate() {
            if edge.edge_kind == EdgeKind::WiredTo {
                continue;
            }
            if let Some(bucket) = edges_by_file.get_mut(edge.source_file) {
                bucket.push(idx);
            }
        }
        for (idx, unresolved) in resolution.unresolved_iter().enumerate() {
            if let Some(bucket) = unresolved_by_file.get_mut(unresolved.source_file) {
                bucket.push(idx);
            }
        }

        let work: Vec<(&str, &[u64])> = delta
            .affected_file_deps
            .iter()
            .map(|(path, deps)| (path.as_str(), deps.as_slice()))
            .collect();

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

        type EncodedFileRow<'a> = (&'a str, &'a [u64], Vec<u8>, Vec<u8>, Vec<u8>);
        if delta.full_replace_file_state {
            // Full build: stream-encode in bounded batches, collect `(bucket_id, file_id)`
            // pairs, sort in primary key order, and bulk-insert sequentially into the
            // WITHOUT ROWID B-tree for minimal page splits and bounded storage overhead.
            let total_pairs: usize = work.iter().map(|(_, deps)| deps.len()).sum();
            let mut pairs: Vec<(i64, u32)> = Vec::with_capacity(total_pairs);
            for batch in work.chunks(DELTA_STREAM_BATCH_FILES) {
                let encoded: Result<Vec<EncodedFileRow<'_>>, String> = batch
                    .par_iter()
                    .map(|&(path, deps)| {
                        let deps_blob = encode_deps_blob(deps);
                        let edge_indices = edges_by_file.get(path).map_or(&[][..], Vec::as_slice);
                        let file_edges: Vec<WireResolvedEdge<'_>> = edge_indices
                            .iter()
                            .map(|&idx| WireResolvedEdge::from(resolution.edge_at(idx)))
                            .collect();
                        let unres_indices =
                            unresolved_by_file.get(path).map_or(&[][..], Vec::as_slice);
                        let file_unresolved: Vec<WireUnresolvedReference<'_>> = unres_indices
                            .iter()
                            .map(|&idx| WireUnresolvedReference::from(resolution.unresolved_at(idx)))
                            .collect();
                        let edges_blob = encode_zst_bincode(&file_edges)?;
                        let unresolved_blob = encode_zst_bincode(&file_unresolved)?;
                        Ok((path, deps, deps_blob, edges_blob, unresolved_blob))
                    })
                    .collect();
                let encoded = encoded.map_err(refusal)?;
                for (path, deps, deps_blob, edges_blob, unresolved_blob) in encoded {
                    let file_id = Self::ensure_path_id_cached(tx, path_ids, path)?;
                    upsert_stmt.execute(params![
                        file_id,
                        i64::from(gen_id),
                        deps_blob.as_slice(),
                        edges_blob.as_slice(),
                        unresolved_blob.as_slice(),
                    ])?;
                    for &bucket in deps {
                        pairs.push((bucket as i64, file_id));
                    }
                }
            }
            pairs.sort_unstable();
            pairs.dedup();
            let mut ins_bucket_stmt =
                tx.prepare("INSERT INTO delta_bucket_deps (bucket_id, file_id) VALUES (?1, ?2)")?;
            for (bucket_id, file_id) in pairs {
                ins_bucket_stmt.execute(params![bucket_id, file_id])?;
            }
        } else {
            // Incremental build: stream-encode in bounded batches, read ONLY each
            // affected file's previous `deps_blob` via PK lookup, and apply the
            // minimal bucket diff to `delta_bucket_deps`.
            let mut old_deps_stmt =
                tx.prepare("SELECT deps_blob FROM delta_file_state WHERE file_id = ?1")?;
            let mut del_bucket_stmt =
                tx.prepare("DELETE FROM delta_bucket_deps WHERE bucket_id = ?1 AND file_id = ?2")?;
            let mut ins_bucket_stmt = tx.prepare(
                "INSERT OR IGNORE INTO delta_bucket_deps (bucket_id, file_id) VALUES (?1, ?2)",
            )?;
            for batch in work.chunks(DELTA_STREAM_BATCH_FILES) {
                let encoded: Result<Vec<EncodedFileRow<'_>>, String> = batch
                    .par_iter()
                    .map(|&(path, deps)| {
                        let deps_blob = encode_deps_blob(deps);
                        let edge_indices = edges_by_file.get(path).map_or(&[][..], Vec::as_slice);
                        let file_edges: Vec<WireResolvedEdge<'_>> = edge_indices
                            .iter()
                            .map(|&idx| WireResolvedEdge::from(resolution.edge_at(idx)))
                            .collect();
                        let unres_indices =
                            unresolved_by_file.get(path).map_or(&[][..], Vec::as_slice);
                        let file_unresolved: Vec<WireUnresolvedReference<'_>> = unres_indices
                            .iter()
                            .map(|&idx| WireUnresolvedReference::from(resolution.unresolved_at(idx)))
                            .collect();
                        let edges_blob = encode_zst_bincode(&file_edges)?;
                        let unresolved_blob = encode_zst_bincode(&file_unresolved)?;
                        Ok((path, deps, deps_blob, edges_blob, unresolved_blob))
                    })
                    .collect();
                let encoded = encoded.map_err(refusal)?;
                for (path, new_deps, deps_blob, edges_blob, unresolved_blob) in encoded {
                    let file_id = Self::ensure_path_id_cached(tx, path_ids, path)?;
                    let old_deps: Vec<u64> = old_deps_stmt
                        .query_row(params![file_id], |r| r.get::<_, Vec<u8>>(0))
                        .optional()?
                        .map(|blob| decode_deps_blob(&blob).map_err(refusal))
                        .transpose()?
                        .unwrap_or_default();

                    let old_set: HashSet<u64> = old_deps.iter().copied().collect();
                    let new_set: HashSet<u64> = new_deps.iter().copied().collect();
                    for &bucket in &old_set {
                        if !new_set.contains(&bucket) {
                            del_bucket_stmt.execute(params![bucket as i64, file_id])?;
                        }
                    }
                    for &bucket in &new_set {
                        if !old_set.contains(&bucket) {
                            ins_bucket_stmt.execute(params![bucket as i64, file_id])?;
                        }
                    }

                    upsert_stmt.execute(params![
                        file_id,
                        i64::from(gen_id),
                        deps_blob.as_slice(),
                        edges_blob.as_slice(),
                        unresolved_blob.as_slice(),
                    ])?;
                }
            }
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
        if !Self::all_delta_tables_present(&snapshot).map_err(|e| e.to_string())? {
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

        let Some((base_gen_id, ext_ver, epoch, analyzer_ver, codec_ver, limits_json)) = row else {
            return Err("no persisted SQLite delta metadata for latest generation".to_string());
        };

        // Reconcile base snapshot generation against any pending
        // `delta_resolver_patches` + `delta_patch_meta`.
        let (patch_count, min_patch_gen, max_patch_gen): (i64, Option<i64>, Option<i64>) = snapshot
            .query_row(
                "SELECT COUNT(*), MIN(generation_id), MAX(generation_id)
                   FROM delta_resolver_patches",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .map_err(|e| e.to_string())?;
        let patch_meta_gen: Option<i64> = snapshot
            .query_row(
                "SELECT generation_id FROM delta_patch_meta WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;

        let effective_gen = if patch_count > 0 {
            let Some(meta_gen) = patch_meta_gen else {
                return Err(
                    "delta_resolver_patches present without matching delta_patch_meta".to_string(),
                );
            };
            let Some(min_g) = min_patch_gen else {
                return Err("delta_resolver_patches missing generation_id".to_string());
            };
            let Some(max_g) = max_patch_gen else {
                return Err("delta_resolver_patches missing generation_id".to_string());
            };
            if min_g <= base_gen_id || max_g != meta_gen {
                return Err(format!(
                    "delta_resolver_patches generation range ({min_g}..={max_g}) inconsistent with base ({base_gen_id}) and patch meta ({meta_gen})"
                ));
            }
            meta_gen
        } else {
            if patch_meta_gen.is_some() {
                return Err("delta_patch_meta present with zero delta_resolver_patches".to_string());
            }
            base_gen_id
        };

        if effective_gen != i64::from(latest_gen) {
            return Err(format!(
                "delta metadata bound to generation {effective_gen}, expected {latest_gen}"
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
        // Pre-migration stores opened by a newer writer gain an empty
        // `delta_bucket_deps` table while `delta_file_state` still holds prior
        // rows. Detect that in O(1) and fall back cleanly to a full build.
        let has_deps_blobs: bool = snapshot
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM delta_file_state WHERE length(deps_blob) > 0)",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|e| e.to_string())?
            != 0;
        if has_deps_blobs {
            let has_bucket_rows: bool = snapshot
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM delta_bucket_deps)",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(|e| e.to_string())?
                != 0;
            if !has_bucket_rows {
                return Err(
                    "delta_bucket_deps is empty while delta_file_state has deps (pre-migration store)"
                        .to_string(),
                );
            }
        }
        Ok(())
    }

    /// Load a cached extraction for `(path, content_hash)` from `file_payloads`
    /// / `extraction_cache`, falling back to `delta_patch_prior_payloads` if
    /// the prior generation was already pruned.
    fn load_patch_prior_extraction(
        &self,
        path: &str,
        content_hash: u64,
    ) -> Result<Option<Extraction>, String> {
        let language = detect_language(Path::new(path));
        let key = CacheKey::for_content_hash(language, content_hash);
        if let Some(ext) = self
            .try_get_cached_extraction_for_path(path, &key)
            .map_err(|e| format!("read cached prior extraction for {path}: {e}"))?
            .filter(|ext| ext.file_path == path)
        {
            return Ok(Some(ext));
        }
        let archived: Option<crate::payload_codec::StoredDocument> = {
            let conn = lock_conn(&self.conn).map_err(|e| e.to_string())?;
            if !Self::relation_is_table(&conn, "delta_patch_prior_payloads")
                .map_err(|e| e.to_string())?
            {
                return Ok(None);
            }
            let what = format!("delta_patch_prior_payloads({path}, {content_hash:#018x})");
            conn.query_row(
                "SELECT extraction_blob
                   FROM delta_patch_prior_payloads
                  WHERE path = ?1 AND content_hash = ?2",
                params![path, content_hash as i64],
                |row| crate::payload_codec::StoredDocument::from_value(row.get_ref(0)?, &what),
            )
            .optional()
            .map_err(|e| format!("read archived prior extraction for {path}: {e}"))?
        };
        let Some(doc) = archived else {
            return Ok(None);
        };
        let json = doc
            .into_json(&format!("delta_patch_prior_payloads({path})"))
            .map_err(|e| format!("decompress archived prior extraction for {path}: {e}"))?;
        let ext: Extraction = serde_json::from_str(&json)
            .map_err(|e| format!("parse archived prior extraction for {path}: {e}"))?;
        Ok((ext.file_path == path).then_some(ext))
    }

    /// Load the latest generation's extraction for `path` directly from
    /// `file_rows JOIN file_payloads`.
    fn load_latest_extraction_for_path(&self, path: &str) -> Result<Option<Extraction>, String> {
        let doc: Option<crate::payload_codec::StoredDocument> = {
            let conn = lock_conn(&self.conn).map_err(|e| e.to_string())?;
            let what = format!("latest file_payloads({path})");
            conn.query_row(
                "SELECT fp.extraction_json
                   FROM file_rows fr
                   JOIN paths p ON p.id = fr.file_id
                   JOIN file_payloads fp ON fp.payload_id = fr.payload_id
                  WHERE p.path = ?1 AND fr.valid_to IS NULL",
                params![path],
                |row| crate::payload_codec::StoredDocument::from_value(row.get_ref(0)?, &what),
            )
            .optional()
            .map_err(|e| format!("read latest extraction for {path}: {e}"))?
        };
        let Some(doc) = doc else {
            return Ok(None);
        };
        let json = doc
            .into_json(&format!("latest file_payloads({path})"))
            .map_err(|e| format!("decompress latest extraction for {path}: {e}"))?;
        let ext: Extraction = serde_json::from_str(&json)
            .map_err(|e| format!("parse latest extraction for {path}: {e}"))?;
        Ok((ext.file_path == path).then_some(ext))
    }

    /// Load and verify the persisted [`Resolver`] snapshot from SQLite
    /// `delta_resolution_meta`, replaying any pending rows from
    /// `delta_resolver_patches` via [`Resolver::update_extractions_delta`].
    pub fn load_delta_resolver(
        &self,
        manifests: &devmap_extract::ProjectManifests,
    ) -> Result<Resolver, String> {
        let (blob, raw_patches): (Vec<u8>, Vec<(String, String)>) = {
            let conn = lock_conn(&self.conn).map_err(|e| e.to_string())?;
            let blob: Vec<u8> = conn
                .query_row(
                    "SELECT resolver_snapshot_blob FROM delta_resolution_meta WHERE singleton = 1",
                    [],
                    |row| row.get(0),
                )
                .map_err(|e| format!("read delta resolver snapshot from SQLite: {e}"))?;
            let patches = if Self::relation_is_table(&conn, "delta_resolver_patches")
                .map_err(|e| e.to_string())?
            {
                let mut stmt = conn
                    .prepare(
                        "SELECT changed_paths_json, prior_hashes_json
                           FROM delta_resolver_patches
                          ORDER BY patch_seq ASC",
                    )
                    .map_err(|e| format!("prepare delta_resolver_patches query: {e}"))?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(|e| format!("query delta_resolver_patches: {e}"))?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row.map_err(|e| e.to_string())?);
                }
                out
            } else {
                Vec::new()
            };
            (blob, patches)
        };

        let decoder = zstd::stream::Decoder::new(blob.as_slice())
            .map_err(|e| format!("zstd decoder init for delta resolver: {e}"))?;
        let mut resolver = Resolver::read_snapshot(decoder, manifests)?;

        if raw_patches.is_empty() {
            return Ok(resolver);
        }

        // Collapse pending patches into `(earliest_prior_hash, latest_extraction)`
        // per touched path so repeated edits to the same file replay in one
        // `update_extractions_delta` call.
        let mut earliest_prior_hashes: BTreeMap<String, u64> = BTreeMap::new();
        let mut touched_paths: BTreeSet<String> = BTreeSet::new();
        for (changed_json, prior_json) in raw_patches {
            let changed_paths: Vec<String> = serde_json::from_str(&changed_json)
                .map_err(|e| format!("decode delta_resolver_patches.changed_paths_json: {e}"))?;
            let prior_hashes: BTreeMap<String, u64> = serde_json::from_str(&prior_json)
                .map_err(|e| format!("decode delta_resolver_patches.prior_hashes_json: {e}"))?;
            for path in changed_paths {
                let Some(&prior_hash) = prior_hashes.get(&path) else {
                    return Err(format!(
                        "delta_resolver_patches row missing prior hash for {path}"
                    ));
                };
                earliest_prior_hashes
                    .entry(path.clone())
                    .or_insert(prior_hash);
                touched_paths.insert(path);
            }
        }

        let mut changed_extractions = Vec::with_capacity(touched_paths.len());
        let mut prior_extractions = Vec::with_capacity(touched_paths.len());
        for path in touched_paths {
            let prior_hash = earliest_prior_hashes[&path];
            let Some(prior_ext) = self.load_patch_prior_extraction(&path, prior_hash)? else {
                return Err(format!(
                    "missing cached prior extraction for patch replay of {path}"
                ));
            };
            let Some(current_ext) = self.load_latest_extraction_for_path(&path)? else {
                return Err(format!(
                    "missing latest extraction for patch replay of {path}"
                ));
            };
            if prior_ext.content_hash == current_ext.content_hash {
                // File was edited and reverted back to the exact base snapshot
                // content; no resolver mutation required.
                continue;
            }
            prior_extractions.push(prior_ext);
            changed_extractions.push(current_ext);
        }

        if !changed_extractions.is_empty() {
            match resolver.update_extractions_delta(&changed_extractions, &prior_extractions, &[]) {
                DeltaIndexOutcome::Applied { .. } => {}
                DeltaIndexOutcome::FallbackRequired(reason) => {
                    return Err(format!(
                        "delta_resolver_patches replay requires full rebuild: {reason}"
                    ));
                }
            }
        }

        Ok(resolver)
    }

    /// Load lightweight [`ResolutionMetaSnapshot`] (`seam_state`, `usage`) and
    /// resolve invalidated file paths for `mutated_buckets` via targeted
    /// indexed queries against `delta_bucket_deps`, without scanning
    /// `delta_file_state.deps_blob`.
    pub fn load_delta_resolution_meta(
        &self,
        mutated_buckets: &BTreeSet<u64>,
        changed_or_deleted: &BTreeSet<String>,
    ) -> Result<(ResolutionMetaSnapshot, Vec<String>), String> {
        let (seam_blob, base_seam_blob, usage_json, invalidated_paths): (
            Vec<u8>,
            Option<Vec<u8>>,
            String,
            Vec<String>,
        ) = {
            let conn = lock_conn(&self.conn).map_err(|e| e.to_string())?;
            let patch_meta: Option<(Vec<u8>, String)> =
                if Self::relation_is_table(&conn, "delta_patch_meta").map_err(|e| e.to_string())? {
                    conn.query_row(
                    "SELECT seam_state_blob, usage_json FROM delta_patch_meta WHERE singleton = 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|e| format!("read delta_patch_meta from SQLite: {e}"))?
                } else {
                    None
                };

            let (seam_blob, base_seam_blob, usage_json) = if let Some((p_seam, p_usage)) =
                patch_meta
            {
                let base_seam: Vec<u8> = conn
                    .query_row(
                        "SELECT seam_state_blob FROM delta_resolution_meta WHERE singleton = 1",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(|e| format!("read base seam_state_blob from SQLite: {e}"))?;
                (p_seam, Some(base_seam), p_usage)
            } else {
                let (b_seam, b_usage): (Vec<u8>, String) = conn
                    .query_row(
                        "SELECT seam_state_blob, usage_json FROM delta_resolution_meta WHERE singleton = 1",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .map_err(|e| format!("read delta resolution meta from SQLite: {e}"))?;
                (b_seam, None, b_usage)
            };

            let mut invalidated = BTreeSet::new();
            if !mutated_buckets.is_empty() {
                if !Self::relation_is_table(&conn, "delta_bucket_deps")
                    .map_err(|e| e.to_string())?
                {
                    return Err("delta_bucket_deps table absent".to_string());
                }
                let bucket_ids: Vec<i64> = mutated_buckets.iter().map(|&b| b as i64).collect();
                for chunk in bucket_ids.chunks(BUCKET_QUERY_CHUNK_SIZE) {
                    let placeholders = (1..=chunk.len())
                        .map(|idx| format!("?{idx}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let sql = format!(
                        "SELECT DISTINCT p.path
                           FROM delta_bucket_deps b
                           JOIN paths p ON p.id = b.file_id
                          WHERE b.bucket_id IN ({placeholders})"
                    );
                    let mut stmt = conn
                        .prepare(&sql)
                        .map_err(|e| format!("prepare delta_bucket_deps query: {e}"))?;
                    let rows = stmt
                        .query_map(params_from_iter(chunk.iter()), |row| {
                            row.get::<_, String>(0)
                        })
                        .map_err(|e| format!("query delta_bucket_deps: {e}"))?;
                    for row in rows {
                        let path = row.map_err(|e| e.to_string())?;
                        if !changed_or_deleted.contains(&path) {
                            invalidated.insert(path);
                        }
                    }
                }
            }
            (
                seam_blob,
                base_seam_blob,
                usage_json,
                invalidated.into_iter().collect(),
            )
        };

        if let Some(base_seam) = base_seam_blob {
            let _: devmap_resolve::resolver::SeamIndexState = decode_zst_bincode(&base_seam)?;
        }
        let seam_state: devmap_resolve::resolver::SeamIndexState = decode_zst_bincode(&seam_blob)?;
        let usage: ResolutionBudgetUsage = serde_json::from_str(&usage_json)
            .map_err(|e| format!("decode delta usage_json: {e}"))?;
        Ok((
            ResolutionMetaSnapshot {
                file_index_deps: BTreeMap::new(),
                seam_state,
                usage,
            },
            invalidated_paths,
        ))
    }

    /// Load [`ResolutionEdgesSnapshot`] (non-`WiredTo` edges and unresolved
    /// references in deterministic `source_file` order) plus the previous
    /// generation's `WiredTo` edges from SQLite, decoding per-file blobs in
    /// parallel on Rayon after releasing the SQLite connection lock.
    pub fn load_delta_resolution_edges(
        &self,
    ) -> Result<(ResolutionEdgesSnapshot, Vec<ResolvedEdge>), String> {
        type RawEdgeBlobs = Vec<(Vec<u8>, Vec<u8>)>;
        let (wired_to_blob, raw_rows): (Vec<u8>, RawEdgeBlobs) = {
            let conn = lock_conn(&self.conn).map_err(|e| e.to_string())?;
            let patch_wired_to: Option<Vec<u8>> =
                if Self::relation_is_table(&conn, "delta_patch_meta").map_err(|e| e.to_string())? {
                    conn.query_row(
                        "SELECT wired_to_edges_blob FROM delta_patch_meta WHERE singleton = 1",
                        [],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| format!("read delta_patch_meta wired_to_edges_blob: {e}"))?
                } else {
                    None
                };
            let wired_to_blob: Vec<u8> = match patch_wired_to {
                Some(blob) => blob,
                None => conn
                    .query_row(
                        "SELECT wired_to_edges_blob FROM delta_resolution_meta WHERE singleton = 1",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(|e| format!("read delta wired_to_edges_blob from SQLite: {e}"))?,
            };
            let mut stmt = conn
                .prepare(
                    "SELECT d.edges_blob, d.unresolved_blob
                       FROM delta_file_state d
                       JOIN paths p ON p.id = d.file_id
                      ORDER BY p.path",
                )
                .map_err(|e| format!("prepare delta_file_state edges query: {e}"))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
                })
                .map_err(|e| format!("query delta_file_state edges: {e}"))?;
            let mut raw = Vec::new();
            for row in rows {
                raw.push(row.map_err(|e| e.to_string())?);
            }
            (wired_to_blob, raw)
        };

        let wired_to: Vec<ResolvedEdge> = decode_zst_bincode(&wired_to_blob)?;
        type DecodedFileEdges = (Vec<ResolvedEdge>, Vec<UnresolvedReference>);
        let decoded: Result<Vec<DecodedFileEdges>, String> = raw_rows
            .into_par_iter()
            .map(|(edges_blob, unresolved_blob)| {
                let file_edges: Vec<ResolvedEdge> = decode_zst_bincode(&edges_blob)?;
                let file_unresolved: Vec<UnresolvedReference> =
                    decode_zst_bincode(&unresolved_blob)?;
                Ok((file_edges, file_unresolved))
            })
            .collect();
        let decoded = decoded?;

        let total_edges: usize = decoded.iter().map(|(e, _)| e.len()).sum();
        let total_unresolved: usize = decoded.iter().map(|(_, u)| u.len()).sum();
        let mut edges = Vec::with_capacity(total_edges);
        let mut unresolved = Vec::with_capacity(total_unresolved);
        for (file_edges, file_unresolved) in decoded {
            edges.extend(file_edges);
            unresolved.extend(file_unresolved);
        }
        Ok((ResolutionEdgesSnapshot { edges, unresolved }, wired_to))
    }

    /// Stream non-`WiredTo` edges and unresolved references from SQLite
    /// `delta_file_state` in bounded 256-file batches, skipping any path in
    /// `exclude_paths`, and intern them directly into an
    /// [`InternedResolutionResult`] so owned `Vec<ResolvedEdge>` /
    /// `Vec<UnresolvedReference>` never accumulate for the full corpus.
    pub fn load_delta_resolution_edges_interned(
        &self,
        exclude_paths: &std::collections::HashSet<String>,
    ) -> Result<(InternedResolutionResult, Vec<ResolvedEdge>), String> {
        let (wired_to_blob, ordered_file_ids): (Vec<u8>, Vec<i64>) = {
            let conn = lock_conn(&self.conn).map_err(|e| e.to_string())?;
            let wired_to_blob: Vec<u8> = conn
                .query_row(
                    "SELECT wired_to_edges_blob FROM delta_resolution_meta WHERE singleton = 1",
                    [],
                    |row| row.get(0),
                )
                .map_err(|e| format!("read delta wired_to_edges_blob from SQLite: {e}"))?;
            let mut stmt = conn
                .prepare(
                    "SELECT d.file_id, p.path
                       FROM delta_file_state d
                       JOIN paths p ON p.id = d.file_id
                      ORDER BY p.path",
                )
                .map_err(|e| format!("prepare delta_file_state file list query: {e}"))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|e| format!("query delta_file_state file list: {e}"))?;
            let mut ids = Vec::new();
            for row in rows {
                let (file_id, path) = row.map_err(|e| e.to_string())?;
                if !exclude_paths.contains(&path) {
                    ids.push(file_id);
                }
            }
            (wired_to_blob, ids)
        };

        let wired_to: Vec<ResolvedEdge> = decode_zst_bincode(&wired_to_blob)?;
        let mut interner = CorpusInterner::new();
        let mut pool = ResolutionPool::new();
        let mut interned_edges: Vec<InternedResolvedEdge> = Vec::new();
        let mut interned_unresolved: Vec<InternedUnresolvedReference> = Vec::new();

        for chunk in ordered_file_ids.chunks(DELTA_STREAM_BATCH_FILES) {
            let raw_batch: Vec<(Vec<u8>, Vec<u8>)> = {
                let conn = lock_conn(&self.conn).map_err(|e| e.to_string())?;
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT edges_blob, unresolved_blob
                           FROM delta_file_state
                          WHERE file_id = ?1",
                    )
                    .map_err(|e| format!("prepare delta_file_state batch query: {e}"))?;
                let mut out = Vec::with_capacity(chunk.len());
                for &file_id in chunk {
                    let row = stmt
                        .query_row(params![file_id], |r| {
                            Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?))
                        })
                        .map_err(|e| format!("read delta_file_state row {file_id}: {e}"))?;
                    out.push(row);
                }
                out
            };

            type DecodedFileEdges = (Vec<ResolvedEdge>, Vec<UnresolvedReference>);
            let decoded: Result<Vec<DecodedFileEdges>, String> = raw_batch
                .into_par_iter()
                .map(|(edges_blob, unresolved_blob)| {
                    let file_edges: Vec<ResolvedEdge> = decode_zst_bincode(&edges_blob)?;
                    let file_unresolved: Vec<UnresolvedReference> =
                        decode_zst_bincode(&unresolved_blob)?;
                    Ok((file_edges, file_unresolved))
                })
                .collect();
            for (file_edges, file_unresolved) in decoded? {
                interned_edges.reserve(file_edges.len());
                for edge in &file_edges {
                    interned_edges.push(InternedResolvedEdge::from_resolved(
                        edge,
                        &mut interner,
                        &mut pool,
                    ));
                }
                interned_unresolved.reserve(file_unresolved.len());
                for u in &file_unresolved {
                    interned_unresolved.push(InternedUnresolvedReference::from_unresolved(
                        u,
                        &mut interner,
                        &mut pool,
                    ));
                }
            }
        }

        let result = InternedResolutionResult {
            interner,
            edges: interned_edges,
            unresolved: interned_unresolved,
            receiver_types: BTreeMap::new(),
            reexport_chains: BTreeMap::new(),
        };
        Ok((result, wired_to))
    }

    /// Load the latest generation's extractions from SQLite `file_payloads`
    /// for incremental analysis.
    pub fn load_delta_analysis_extractions(&self) -> Result<Vec<Extraction>, String> {
        self.latest_extractions().map_err(|e| e.to_string())
    }

    /// Stream the latest generation's extractions from SQLite `file_payloads`
    /// in bounded 256-file batches, accumulating [`devmap_analyze::CloneCoverage`]
    /// and projecting unchanged files via [`Extraction::into_liveness_projection`]
    /// before releasing the batch so full `Extraction` structs never reside in
    /// memory simultaneously. Paths in `keep_full_paths` retain their full
    /// unprojected `Extraction` for incremental diffing and persistence.
    pub fn load_delta_analysis_extractions_projected(
        &self,
        keep_full_paths: &std::collections::BTreeSet<String>,
    ) -> Result<(Vec<Extraction>, devmap_analyze::CloneCoverage), String> {
        let ordered_payloads: Vec<(i64, String)> = {
            let conn = lock_conn(&self.conn).map_err(|e| e.to_string())?;
            let Some((snapshot, gen)) = Self::latest_snapshot(&conn).map_err(|e| e.to_string())?
            else {
                return Ok((Vec::new(), devmap_analyze::CloneCoverage::default()));
            };
            let mut stmt = snapshot
                .prepare(
                    "SELECT r.payload_id, p.path
                       FROM file_rows r
                       JOIN paths p ON p.id = r.file_id
                      WHERE r.valid_from <= ?1
                        AND (r.valid_to IS NULL OR r.valid_to > ?1)
                      ORDER BY p.path",
                )
                .map_err(|e| format!("prepare delta projected payload list: {e}"))?;
            let rows = stmt
                .query_map(params![gen], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|e| format!("query delta projected payload list: {e}"))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| e.to_string())?);
            }
            out
        };

        let mut projected = Vec::with_capacity(ordered_payloads.len());
        let mut signed_symbols: usize = 0;
        let mut unsigned_symbols: usize = 0;

        for chunk in ordered_payloads.chunks(DELTA_STREAM_BATCH_FILES) {
            let raw_batch: Vec<(crate::payload_codec::StoredDocument, String)> = {
                let conn = lock_conn(&self.conn).map_err(|e| e.to_string())?;
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT extraction_json FROM file_payloads WHERE payload_id = ?1",
                    )
                    .map_err(|e| format!("prepare delta projected payload fetch: {e}"))?;
                let mut out = Vec::with_capacity(chunk.len());
                for (payload_id, path) in chunk {
                    let doc = stmt
                        .query_row(params![payload_id], |row| {
                            crate::payload_codec::StoredDocument::from_value(row.get_ref(0)?, path)
                        })
                        .map_err(|e| format!("read payload {payload_id} for {path}: {e}"))?;
                    out.push((doc, path.clone()));
                }
                out
            };

            let decoded: Result<Vec<(Extraction, usize, usize)>, String> = raw_batch
                .into_par_iter()
                .map(|(doc, path)| {
                    let json = doc.into_json(&path).map_err(|e| e.to_string())?;
                    let ext: Extraction = serde_json::from_str(&json)
                        .map_err(|e| format!("decode extraction JSON for {path}: {e}"))?;
                    let mut signed = 0usize;
                    let mut unsigned = 0usize;
                    for sym in &ext.symbols {
                        if sym.body_signature.is_some() {
                            signed += 1;
                        } else {
                            unsigned += 1;
                        }
                    }
                    let kept = if keep_full_paths.contains(&path) {
                        ext
                    } else {
                        ext.into_liveness_projection()
                    };
                    Ok((kept, signed, unsigned))
                })
                .collect();
            for (ext, signed, unsigned) in decoded? {
                signed_symbols += signed;
                unsigned_symbols += unsigned;
                projected.push(ext);
            }
        }

        let coverage = devmap_analyze::CloneCoverage {
            signed_symbols,
            unsigned_symbols,
        };
        Ok((projected, coverage))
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

    /// Count how many pending resolver patch rows currently exist in
    /// `delta_resolver_patches`.
    pub fn delta_resolver_patch_count(&self) -> rusqlite::Result<usize> {
        let conn = lock_conn(&self.conn)?;
        if !Self::relation_is_table(&conn, "delta_resolver_patches")? {
            return Ok(0);
        }
        let count: i64 =
            conn.query_row("SELECT COUNT(*) FROM delta_resolver_patches", [], |r| {
                r.get(0)
            })?;
        Ok(usize::try_from(count).unwrap_or(0))
    }

    /// Count how many `(bucket_id, file_id)` rows currently exist in
    /// `delta_bucket_deps`.
    pub fn delta_bucket_deps_count(&self) -> rusqlite::Result<usize> {
        let conn = lock_conn(&self.conn)?;
        if !Self::relation_is_table(&conn, "delta_bucket_deps")? {
            return Ok(0);
        }
        let count: i64 =
            conn.query_row("SELECT COUNT(*) FROM delta_bucket_deps", [], |r| r.get(0))?;
        Ok(usize::try_from(count).unwrap_or(0))
    }
}

#[cfg(all(test, feature = "parse"))]
mod tests {
    use super::*;
    use devmap_resolve::model::{SiteBytes, UnresolvedClass};
    use std::sync::Arc;

    #[test]
    fn wire_resolved_edge_matches_owned_bincode_bytes() {
        let res = Arc::new(Resolution::SameFile {
            target_symbol: "callee".to_string(),
            target_file: "src/a.rs".to_string(),
        });
        let mut edge_none = ResolvedEdge::resolved(
            "src/a.rs".to_string(),
            "src/a.rs".to_string(),
            "caller".to_string(),
            "callee".to_string(),
            EdgeKind::Calls,
            Arc::clone(&res),
            Some("detail".to_string()),
        );
        edge_none.access_mode = None;

        let mut edge_some = ResolvedEdge::resolved(
            "src/a.rs".to_string(),
            "src/b.rs".to_string(),
            "reader".to_string(),
            "FIELD".to_string(),
            EdgeKind::References,
            Arc::clone(&res),
            None,
        );
        edge_some.access_mode = Some(AccessMode::Read);

        let owned = vec![edge_none.clone(), edge_some.clone()];
        let wire: Vec<WireResolvedEdge<'_>> = owned
            .iter()
            .map(|e| WireResolvedEdge::from(EdgeRef::from_resolved(e)))
            .collect();

        let owned_bytes = encode_zst_bincode(&owned).expect("encode owned");
        let wire_bytes = encode_zst_bincode(&wire).expect("encode wire");
        assert_eq!(owned_bytes, wire_bytes);

        let decoded: Vec<ResolvedEdge> = decode_zst_bincode(&wire_bytes).expect("decode wire");
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].access_mode, None);
        assert_eq!(decoded[1].access_mode, Some(AccessMode::Read));
        assert_eq!(decoded[0].details.as_deref(), Some("detail"));
    }

    #[test]
    fn wire_unresolved_reference_matches_owned_bincode_bytes() {
        let res = Arc::new(Resolution::Unresolved {
            reason: "no match".to_string(),
        });
        let classes = [
            UnresolvedClass::Builtin,
            UnresolvedClass::HostGlobal {
                environment: "node".to_string(),
            },
            UnresolvedClass::LocalBinding,
            UnresolvedClass::External {
                module: "lodash".to_string(),
            },
            UnresolvedClass::UninferredReceiver,
            UnresolvedClass::UnresolvedMember,
            UnresolvedClass::NoNamesake,
            UnresolvedClass::ModulePath,
            UnresolvedClass::Unresolved,
        ];
        let owned: Vec<UnresolvedReference> = classes
            .into_iter()
            .enumerate()
            .map(|(i, class)| UnresolvedReference {
                source_file: format!("src/f{i}.ts"),
                source_symbol: "fnA".to_string(),
                callee_name: "missing".to_string(),
                kind: UnresolvedKind::Call,
                resolution: Arc::clone(&res),
                class,
                receiver: if i % 2 == 0 {
                    Some("obj".to_string())
                } else {
                    None
                },
                site: Some(SiteBytes { start: 10, end: 20 }),
            })
            .collect();
        let wire: Vec<WireUnresolvedReference<'_>> = owned
            .iter()
            .map(|u| WireUnresolvedReference::from(UnresolvedRef::from_unresolved(u)))
            .collect();

        let owned_bytes = encode_zst_bincode(&owned).expect("encode owned");
        let wire_bytes = encode_zst_bincode(&wire).expect("encode wire");
        assert_eq!(owned_bytes, wire_bytes);

        let decoded: Vec<UnresolvedReference> =
            decode_zst_bincode(&wire_bytes).expect("decode wire");
        assert_eq!(decoded.len(), owned.len());
        for (a, b) in owned.iter().zip(decoded.iter()) {
            assert_eq!(a.source_file, b.source_file);
            assert_eq!(a.class, b.class);
            assert_eq!(a.receiver, b.receiver);
            assert_eq!(b.site, None);
        }
    }
}
