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
use std::path::{Path, PathBuf};
#[cfg(feature = "parse")]
use std::sync::Arc;

#[cfg(feature = "parse")]
use std::io::{BufReader, Read, Write};
#[cfg(feature = "parse")]
use std::sync::atomic::{AtomicU64, Ordering};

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
    ResolutionPool, ResolutionView,
};
#[cfg(all(test, feature = "parse"))]
use devmap_resolve::interned::{UnresolvedClassRef, UnresolvedRef};
#[cfg(feature = "parse")]
use devmap_resolve::model::{
    AccessMode, Evidence, LangFamily, Resolution, ResolutionKind, ResolutionSource,
    UnresolvedClass, UnresolvedKind,
};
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
#[cfg(feature = "parse")]
use sha2::{Digest, Sha256};

/// Number of incremental edits accumulated in `delta_resolver_patches` before
/// compacting the updated [`Resolver`] back into the local
/// `resolver-snapshot.bin.zst` sidecar.
pub const DELTA_RESOLVER_PATCH_COMPACT_THRESHOLD: usize = 16;

/// Local-only resolver snapshot sidecar stored beside `devmap.sqlite` (e.g.
/// `.devcouncil/codeintel/resolver-snapshot.bin.zst`). Excluded from worktree
/// seeds and remote cache archives.
pub const RESOLVER_SNAPSHOT_SIDECAR_NAME: &str = "resolver-snapshot.bin.zst";

/// Resolve the local resolver snapshot sidecar path for a store at `db_path`.
///
/// For `.devcouncil/codeintel/devmap.sqlite`, this returns
/// `.devcouncil/codeintel/resolver-snapshot.bin.zst`.
pub fn resolver_snapshot_sidecar_path(db_path: &Path) -> Option<PathBuf> {
    let parent = db_path.parent()?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    Some(parent.join(RESOLVER_SNAPSHOT_SIDECAR_NAME))
}

impl Store {
    /// Path to the local resolver snapshot sidecar beside this store's SQLite
    /// file, or `None` for in-memory stores.
    pub fn resolver_snapshot_sidecar_path(&self) -> Option<PathBuf> {
        self.db_path
            .as_deref()
            .and_then(resolver_snapshot_sidecar_path)
    }
}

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
#[cfg(all(test, feature = "parse"))]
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

#[cfg(all(test, feature = "parse"))]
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
#[cfg(all(test, feature = "parse"))]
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

#[cfg(all(test, feature = "parse"))]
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

#[cfg(feature = "parse")]
const ZSTD_FRAME_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

#[cfg(feature = "parse")]
const DEPS_DICT_BLOB_MAGIC: [u8; 4] = *b"DMDP";

#[cfg(feature = "parse")]
const SEAM_WITH_DEPS_DICT_MAGIC: [u8; 8] = *b"DMSD0001";

#[cfg(feature = "parse")]
const RESOLVER_SIDECAR_TEMP_PREFIX: &str = "resolver-snapshot.bin.zst.tmp.";

#[cfg(feature = "parse")]
static RESOLVER_SIDECAR_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Pre-encoded delta reuse payload passed into [`crate::GenerationWriteOpts`]
/// so `save_generation_timed_with_policy` can persist delta metadata atomically
/// alongside the committed generation without keeping `Resolver` alive during
/// Stage 3/4.
#[derive(Debug, Clone)]
pub struct DeltaGenerationPersist {
    /// Zstd-compressed [`Resolver::write_snapshot`] bytes persisted to the
    /// local `resolver-snapshot.bin.zst` sidecar (never stored in SQLite).
    /// `Some(blob)` on full builds and compaction builds (updates the sidecar
    /// and clears `delta_resolver_patches`). `None` on narrow delta builds that
    /// append a `resolver_patch` without rewriting the sidecar.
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
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct DeltaLimitsRecord {
    candidate_visits: u64,
    retained_candidate_bytes: u64,
    ambiguity_evidence_bytes: u64,
    degraded_candidates: usize,
    refuse: bool,
    usage: ResolutionBudgetUsage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resolver_snapshot_sha256: Option<String>,
}

#[cfg(feature = "parse")]
fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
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
fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(feature = "parse")]
fn sha256_bytes_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    encode_hex_lower(&digest)
}

#[cfg(feature = "parse")]
fn sha256_regular_file_hex(path: &Path) -> Result<String, String> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| {
        format!(
            "resolver snapshot sidecar missing or unreadable at {}: {e}",
            path.display()
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!(
            "resolver snapshot sidecar at {} is not a regular file",
            path.display()
        ));
    }
    let file = std::fs::File::open(path).map_err(|e| {
        format!(
            "failed to open resolver snapshot sidecar {}: {e}",
            path.display()
        )
    })?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf).map_err(|e| {
            format!(
                "failed to read resolver snapshot sidecar {}: {e}",
                path.display()
            )
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(encode_hex_lower(&hasher.finalize()))
}

#[cfg(feature = "parse")]
struct HashingReader<R> {
    inner: R,
    hasher: Sha256,
}

#[cfg(feature = "parse")]
impl<R: Read> HashingReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
        }
    }

    fn drain_and_finalize_hex(mut self) -> std::io::Result<String> {
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = self.read(&mut buf)?;
            if n == 0 {
                break;
            }
        }
        Ok(encode_hex_lower(&self.hasher.finalize()))
    }
}

#[cfg(feature = "parse")]
impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.hasher.update(&buf[..n]);
        }
        Ok(n)
    }
}

/// Remove orphaned `resolver-snapshot.bin.zst.tmp.<pid>.<seq>` files in `dir`
/// whose owning process is no longer alive.
#[cfg(feature = "parse")]
fn sweep_orphaned_resolver_sidecar_temps(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let own = std::process::id();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(rest) = file_name
            .to_str()
            .and_then(|n| n.strip_prefix(RESOLVER_SIDECAR_TEMP_PREFIX))
        else {
            continue;
        };
        let pid_digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let Ok(pid) = rest[..pid_digits].parse::<u32>() else {
            continue;
        };
        if pid == own || crate::seed::process_is_alive(pid) {
            continue;
        }
        let path = entry.path();
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if !meta.is_dir() {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

/// RAII-guarded staged resolver snapshot sidecar file. Removes the temporary
/// file on drop unless [`Self::commit`] atomically renames it into place.
#[cfg(feature = "parse")]
pub(super) struct StagedResolverSidecar {
    temp_path: Option<PathBuf>,
    final_path: PathBuf,
    sha256_hex: String,
}

#[cfg(feature = "parse")]
impl StagedResolverSidecar {
    pub(super) fn stage(final_path: PathBuf, bytes: &[u8]) -> Result<Self, String> {
        let parent = final_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(|e| {
            format!(
                "create resolver snapshot sidecar directory {}: {e}",
                parent.display()
            )
        })?;
        sweep_orphaned_resolver_sidecar_temps(parent);

        let sha256_hex = sha256_bytes_hex(bytes);
        let pid = std::process::id();
        let seq = RESOLVER_SIDECAR_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let temp_path = parent.join(format!("{RESOLVER_SIDECAR_TEMP_PREFIX}{pid}.{seq}"));

        // Guard cleans up `temp_path` on any write/flush/rename failure or unwind.
        let staged = Self {
            temp_path: Some(temp_path.clone()),
            final_path,
            sha256_hex,
        };

        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .map_err(|e| {
                format!(
                    "create temporary resolver snapshot sidecar {}: {e}",
                    temp_path.display()
                )
            })?;
        file.write_all(bytes).map_err(|e| {
            format!(
                "write temporary resolver snapshot sidecar {}: {e}",
                temp_path.display()
            )
        })?;
        file.flush().map_err(|e| {
            format!(
                "flush temporary resolver snapshot sidecar {}: {e}",
                temp_path.display()
            )
        })?;
        drop(file);

        Ok(staged)
    }

    pub(super) fn sha256_hex(&self) -> &str {
        &self.sha256_hex
    }

    pub(super) fn commit(mut self) -> Result<(), String> {
        let Some(temp_path) = self.temp_path.as_ref() else {
            return Ok(());
        };
        std::fs::rename(temp_path, &self.final_path).map_err(|e| {
            format!(
                "atomically rename resolver snapshot sidecar {} -> {}: {e}",
                temp_path.display(),
                self.final_path.display()
            )
        })?;
        self.temp_path = None;
        Ok(())
    }
}

#[cfg(feature = "parse")]
impl Drop for StagedResolverSidecar {
    fn drop(&mut self) {
        if let Some(path) = self.temp_path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(feature = "parse")]
fn write_varint_u32(out: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        out.push((v as u8 & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[cfg(feature = "parse")]
fn read_varint_u32(bytes: &[u8], cursor: &mut usize) -> Result<u32, String> {
    let mut result: u32 = 0;
    let mut shift: u32 = 0;
    loop {
        let Some(&b) = bytes.get(*cursor) else {
            return Err("truncated varint in delta_file_state.deps_blob".to_string());
        };
        *cursor += 1;
        if shift >= 35 || (shift == 28 && (b & 0x7f) > 0x0f) {
            return Err("overflow varint in delta_file_state.deps_blob".to_string());
        }
        result |= u32::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            return Ok(result);
        }
        shift += 7;
    }
}

#[cfg(feature = "parse")]
fn build_deps_dictionary(
    affected_file_deps: &BTreeMap<String, Vec<u64>>,
) -> (Vec<u64>, std::collections::HashMap<u64, u32>) {
    let mut counts: std::collections::HashMap<u64, u32> = std::collections::HashMap::new();
    for deps in affected_file_deps.values() {
        for &bucket in deps {
            *counts.entry(bucket).or_insert(0) += 1;
        }
    }
    // Only intern buckets appearing in >= 2 files; single-file buckets are
    // cheaper stored inline as 8-byte literals.
    let mut frequent: Vec<(u64, u32)> = counts
        .into_iter()
        .filter(|&(_, count)| count >= 2)
        .collect();
    frequent.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut dict = Vec::with_capacity(frequent.len());
    let mut lookup = std::collections::HashMap::with_capacity(frequent.len());
    for (bucket, _) in frequent {
        if let Ok(idx) = u32::try_from(dict.len()) {
            dict.push(bucket);
            lookup.insert(bucket, idx);
        } else {
            break;
        }
    }
    (dict, lookup)
}

#[cfg(feature = "parse")]
fn pack_seam_and_deps_dict(seam_blob: &[u8], dict: &[u64]) -> Result<Vec<u8>, String> {
    let seam_len = u32::try_from(seam_blob.len())
        .map_err(|_| "seam_state_blob exceeds u32::MAX".to_string())?;
    let dict_len =
        u32::try_from(dict.len()).map_err(|_| "deps dictionary exceeds u32::MAX".to_string())?;
    let total = SEAM_WITH_DEPS_DICT_MAGIC
        .len()
        .saturating_add(8)
        .saturating_add(seam_blob.len())
        .saturating_add(dict.len().saturating_mul(8));
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&SEAM_WITH_DEPS_DICT_MAGIC);
    out.extend_from_slice(&seam_len.to_le_bytes());
    out.extend_from_slice(seam_blob);
    out.extend_from_slice(&dict_len.to_le_bytes());
    for &bucket in dict {
        out.extend_from_slice(&bucket.to_le_bytes());
    }
    Ok(out)
}

#[cfg(feature = "parse")]
fn unpack_seam_and_deps_dict(blob: &[u8]) -> Result<(&[u8], Vec<u64>), String> {
    if !blob.starts_with(&SEAM_WITH_DEPS_DICT_MAGIC) {
        return Ok((blob, Vec::new()));
    }
    let mut cursor = SEAM_WITH_DEPS_DICT_MAGIC.len();
    if blob.len() < cursor + 4 {
        return Err("truncated seam_state_blob header".to_string());
    }
    let seam_len = u32::from_le_bytes(blob[cursor..cursor + 4].try_into().unwrap()) as usize;
    cursor += 4;
    if blob.len() < cursor + seam_len + 4 {
        return Err("truncated seam_state_blob payload".to_string());
    }
    let seam_slice = &blob[cursor..cursor + seam_len];
    cursor += seam_len;
    let dict_len = u32::from_le_bytes(blob[cursor..cursor + 4].try_into().unwrap()) as usize;
    cursor += 4;
    let dict_bytes = dict_len
        .checked_mul(8)
        .ok_or_else(|| "deps dictionary length overflow".to_string())?;
    if blob.len() != cursor + dict_bytes {
        return Err(format!(
            "corrupt seam_state_blob deps dictionary length: expected {} bytes, found {}",
            cursor + dict_bytes,
            blob.len()
        ));
    }
    let mut dict = Vec::with_capacity(dict_len);
    for &chunk in blob[cursor..].as_chunks::<8>().0 {
        dict.push(u64::from_le_bytes(chunk));
    }
    Ok((seam_slice, dict))
}

#[cfg(feature = "parse")]
struct BitWriter<'a> {
    out: &'a mut Vec<u8>,
    buf: u64,
    bits: u8,
}

#[cfg(feature = "parse")]
impl<'a> BitWriter<'a> {
    fn new(out: &'a mut Vec<u8>) -> Self {
        Self {
            out,
            buf: 0,
            bits: 0,
        }
    }

    #[inline]
    fn flush_bytes(&mut self) {
        while self.bits >= 8 {
            self.out.push((self.buf & 0xff) as u8);
            self.buf >>= 8;
            self.bits -= 8;
        }
    }

    #[inline]
    fn write_zeros(&mut self, mut count: u64) {
        while count > 0 {
            let space = u64::from(64 - self.bits);
            let chunk = count.min(space);
            self.bits += chunk as u8;
            count -= chunk;
            self.flush_bytes();
        }
    }

    #[inline]
    fn write_bits(&mut self, val: u64, count: u8) {
        debug_assert!(count <= 63);
        let mut remaining = count;
        let mut v = val;
        while remaining > 0 {
            let space = 64 - self.bits;
            let take = remaining.min(space);
            let mask = if take == 64 {
                u64::MAX
            } else {
                (1u64 << take) - 1
            };
            self.buf |= (v & mask) << self.bits;
            self.bits += take;
            v >>= take;
            remaining -= take;
            self.flush_bytes();
        }
    }

    fn finish(mut self) {
        self.flush_bytes();
        if self.bits > 0 {
            self.out.push((self.buf & 0xff) as u8);
        }
    }
}

#[cfg(feature = "parse")]
struct BitReader<'a> {
    bytes: &'a [u8],
    byte_pos: usize,
    bit_pos: u8,
}

#[cfg(feature = "parse")]
impl<'a> BitReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            byte_pos: 0,
            bit_pos: 0,
        }
    }

    #[inline]
    fn read_bit(&mut self) -> Result<u8, String> {
        if self.byte_pos >= self.bytes.len() {
            return Err("truncated Golomb-Rice deps_blob bitstream".to_string());
        }
        let bit = (self.bytes[self.byte_pos] >> self.bit_pos) & 1;
        self.bit_pos += 1;
        if self.bit_pos == 8 {
            self.bit_pos = 0;
            self.byte_pos += 1;
        }
        Ok(bit)
    }

    #[inline]
    fn read_unary(&mut self) -> Result<u64, String> {
        let mut q = 0u64;
        loop {
            if self.read_bit()? == 1 {
                return Ok(q);
            }
            q = q
                .checked_add(1)
                .ok_or_else(|| "Golomb-Rice unary quotient overflow".to_string())?;
        }
    }

    #[inline]
    fn read_bits(&mut self, count: u8) -> Result<u64, String> {
        debug_assert!(count <= 63);
        let mut out = 0u64;
        let mut filled = 0u8;
        while filled < count {
            if self.byte_pos >= self.bytes.len() {
                return Err("truncated Golomb-Rice deps_blob remainder".to_string());
            }
            let avail = 8 - self.bit_pos;
            let take = (count - filled).min(avail);
            let mask = ((1u16 << take) - 1) as u8;
            let chunk = (self.bytes[self.byte_pos] >> self.bit_pos) & mask;
            out |= u64::from(chunk) << filled;
            filled += take;
            self.bit_pos += take;
            if self.bit_pos == 8 {
                self.bit_pos = 0;
                self.byte_pos += 1;
            }
        }
        Ok(out)
    }

    fn finish(self) -> Result<(), String> {
        if self.bit_pos > 0 {
            if self.byte_pos >= self.bytes.len() {
                return Err("truncated Golomb-Rice trailing byte".to_string());
            }
            if (self.bytes[self.byte_pos] >> self.bit_pos) != 0 {
                return Err("non-zero padding bits in Golomb-Rice deps_blob".to_string());
            }
            if self.byte_pos + 1 != self.bytes.len() {
                return Err("trailing bytes in Golomb-Rice deps_blob".to_string());
            }
        } else if self.byte_pos != self.bytes.len() {
            return Err("trailing bytes in Golomb-Rice deps_blob".to_string());
        }
        Ok(())
    }
}

#[cfg(feature = "parse")]
fn encode_deps_blob(
    deps: &[u64],
    dict_lookup: &std::collections::HashMap<u64, u32>,
) -> Result<Vec<u8>, String> {
    if deps.is_empty() {
        return Ok(Vec::new());
    }
    let mut indices = Vec::with_capacity(deps.len());
    let mut literals = Vec::new();
    for &bucket in deps {
        if let Some(&idx) = dict_lookup.get(&bucket) {
            indices.push(idx);
        } else {
            literals.push(bucket);
        }
    }
    indices.sort_unstable();
    literals.sort_unstable();

    let mut out = Vec::with_capacity(
        DEPS_DICT_BLOB_MAGIC.len() + indices.len().saturating_mul(2) + literals.len() * 7 + 16,
    );
    out.extend_from_slice(&DEPS_DICT_BLOB_MAGIC);
    write_varint_u32(
        &mut out,
        u32::try_from(indices.len()).map_err(|_| "deps index count overflow".to_string())?,
    );
    let mut prev_idx = 0u32;
    for (i, &idx) in indices.iter().enumerate() {
        let delta = if i == 0 { idx } else { idx - prev_idx };
        write_varint_u32(&mut out, delta);
        prev_idx = idx;
    }
    write_varint_u32(
        &mut out,
        u32::try_from(literals.len()).map_err(|_| "deps literal count overflow".to_string())?,
    );
    if !literals.is_empty() {
        let log2_n = (usize::BITS - 1 - literals.len().leading_zeros()) as u8;
        let k: u8 = 64u8.saturating_sub(log2_n).clamp(1, 63);
        out.push(k);
        let mask = (1u64 << k) - 1;
        let mut bw = BitWriter::new(&mut out);
        let mut prev = 0u64;
        for &bucket in &literals {
            let delta = bucket - prev;
            prev = bucket;
            let q = delta >> k;
            let r = delta & mask;
            bw.write_zeros(q);
            bw.write_bits(1, 1);
            bw.write_bits(r, k);
        }
        bw.finish();
    }
    Ok(out)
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
fn decode_deps_blob(bytes: &[u8], dict: &[u64]) -> Result<Vec<u64>, String> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if bytes.starts_with(&DEPS_DICT_BLOB_MAGIC) {
        let payload = &bytes[DEPS_DICT_BLOB_MAGIC.len()..];
        let mut cursor = 0usize;
        let idx_count = read_varint_u32(payload, &mut cursor)? as usize;
        let mut out = Vec::with_capacity(idx_count);
        let mut acc_idx = 0u32;
        for i in 0..idx_count {
            let delta = read_varint_u32(payload, &mut cursor)?;
            acc_idx = if i == 0 {
                delta
            } else {
                acc_idx
                    .checked_add(delta)
                    .ok_or_else(|| "delta_file_state.deps_blob index overflow".to_string())?
            };
            let &bucket = dict.get(acc_idx as usize).ok_or_else(|| {
                format!(
                    "delta_file_state.deps_blob index {acc_idx} out of range (dict len {})",
                    dict.len()
                )
            })?;
            out.push(bucket);
        }
        let lit_count = read_varint_u32(payload, &mut cursor)? as usize;
        if lit_count == 0 {
            if cursor != payload.len() {
                return Err(format!(
                    "corrupt delta_file_state.deps_blob trailing bytes: expected {}, found {}",
                    cursor,
                    payload.len()
                ));
            }
        } else {
            if cursor >= payload.len() {
                return Err("truncated delta_file_state.deps_blob Golomb-Rice header".to_string());
            }
            let k = payload[cursor];
            cursor += 1;
            if k == 0 || k > 63 {
                return Err(format!(
                    "invalid Golomb-Rice parameter k={k} in delta_file_state.deps_blob"
                ));
            }
            let max_q_exclusive = 1u64 << (64 - k);
            let mut br = BitReader::new(&payload[cursor..]);
            out.reserve(lit_count);
            let mut acc = 0u64;
            for _ in 0..lit_count {
                let q = br.read_unary()?;
                if q >= max_q_exclusive {
                    return Err("Golomb-Rice quotient overflow in deps_blob".to_string());
                }
                let r = br.read_bits(k)?;
                let delta = (q << k) | r;
                acc = acc
                    .checked_add(delta)
                    .ok_or_else(|| "delta_file_state.deps_blob literal overflow".to_string())?;
                out.push(acc);
            }
            br.finish()?;
        }
        out.sort_unstable();
        return Ok(out);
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
    if bytes.starts_with(&ZSTD_FRAME_MAGIC) {
        let decompressed = zstd::stream::decode_all(bytes)
            .map_err(|e| format!("zstd decode for delta_file_state.deps_blob failed: {e}"))?;
        return decode_raw_le_u64s(&decompressed);
    }
    decode_raw_le_u64s(bytes)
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
/// suitable for writing to `resolver-snapshot.bin.zst`.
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
fn attach_resolver_snapshot_sha256(limits_json: &str, sha256_hex: &str) -> Result<String, String> {
    let mut record: DeltaLimitsRecord = serde_json::from_str(limits_json)
        .map_err(|e| format!("parse delta limits_json failed: {e}"))?;
    record.resolver_snapshot_sha256 = Some(sha256_hex.to_string());
    serde_json::to_string(&record)
        .map_err(|e| format!("serialize delta limits_json with sidecar digest failed: {e}"))
}

#[cfg(feature = "parse")]
fn parse_delta_limits_record(limits_json: &str) -> Result<DeltaLimitsRecord, String> {
    serde_json::from_str(limits_json).map_err(|e| format!("delta limits_json malformed: {e}"))
}

#[cfg(feature = "parse")]
fn limits_match_record(record: &DeltaLimitsRecord, limits: &ResolutionLimits) -> bool {
    record.candidate_visits == limits.candidate_visits
        && record.retained_candidate_bytes == limits.retained_candidate_bytes
        && record.ambiguity_evidence_bytes == limits.ambiguity_evidence_bytes
        && record.degraded_candidates == limits.degraded_candidates
        && record.refuse == matches!(limits.on_exceed, LimitPolicy::Refuse)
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

    /// Stage a local `resolver-snapshot.bin.zst` sidecar beside this store's
    /// SQLite file when `delta_state` carries a non-empty snapshot.
    pub(super) fn stage_delta_resolver_sidecar(
        &self,
        delta_state: Option<&DeltaGenerationPersist>,
    ) -> Result<Option<StagedResolverSidecar>, String> {
        let Some(delta) = delta_state else {
            return Ok(None);
        };
        let Some(blob) = delta.resolver_snapshot_blob.as_deref() else {
            return Ok(None);
        };
        if blob.is_empty() {
            return Ok(None);
        }
        let Some(sidecar_path) = self.resolver_snapshot_sidecar_path() else {
            return Ok(None);
        };
        StagedResolverSidecar::stage(sidecar_path, blob).map(Some)
    }

    /// Best-effort removal of any stale local `resolver-snapshot.bin.zst`
    /// sidecar when a generation commits without delta reuse metadata.
    pub(super) fn remove_delta_resolver_sidecar_if_present(&self) {
        if let Some(path) = self.resolver_snapshot_sidecar_path() {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Persist or clear SQLite delta reuse metadata inside the active
    /// generation commit transaction.
    ///
    /// `delta_resolution_meta.resolver_snapshot_blob` always stores an empty
    /// blob (`x''`); the snapshot payload lives in the local
    /// `resolver-snapshot.bin.zst` sidecar bound via its SHA-256 digest in
    /// `limits_json`.
    pub(super) fn persist_delta_state_in_tx<R: ResolutionView + Sync>(
        tx: &Transaction<'_>,
        gen_id: u32,
        path_ids: &mut HashMap<String, u32>,
        resolution: &R,
        delta_state: Option<&DeltaGenerationPersist>,
        resolver_snapshot_sha256: Option<&str>,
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
        if delta.resolver_snapshot_blob.is_some() && resolver_snapshot_sha256.is_none() {
            tx.execute("DELETE FROM delta_resolution_meta", [])?;
            tx.execute("DELETE FROM delta_file_state", [])?;
            tx.execute("DELETE FROM delta_bucket_deps", [])?;
            tx.execute("DELETE FROM delta_resolver_patches", [])?;
            tx.execute("DELETE FROM delta_patch_meta", [])?;
            tx.execute("DELETE FROM delta_patch_prior_payloads", [])?;
            return Ok(());
        }

        let (deps_dict, deps_dict_lookup) = if delta.full_replace_file_state {
            build_deps_dictionary(&delta.affected_file_deps)
        } else {
            let existing_seam: Option<Vec<u8>> = tx
                .query_row(
                    "SELECT seam_state_blob FROM delta_resolution_meta WHERE singleton = 1",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            let dict = match existing_seam {
                Some(blob) => unpack_seam_and_deps_dict(&blob).map_err(refusal)?.1,
                None => Vec::new(),
            };
            let lookup: HashMap<u64, u32> = dict
                .iter()
                .enumerate()
                .filter_map(|(i, &b)| u32::try_from(i).ok().map(|idx| (b, idx)))
                .collect();
            (dict, lookup)
        };
        let packed_seam_blob =
            pack_seam_and_deps_dict(&delta.seam_state_blob, &deps_dict).map_err(refusal)?;

        let wired_to_edges: Vec<WireResolvedEdge<'_>> = resolution
            .edges_iter()
            .filter(|e| e.edge_kind == EdgeKind::WiredTo)
            .map(WireResolvedEdge::from)
            .collect();
        let wired_to_blob = encode_zst_bincode(&wired_to_edges).map_err(refusal)?;

        if delta.resolver_snapshot_blob.is_some() {
            let snapshot_sha256 = resolver_snapshot_sha256
                .ok_or_else(|| refusal("missing resolver_snapshot_sha256 for staged sidecar"))?;
            let limits_json_with_digest =
                attach_resolver_snapshot_sha256(&delta.limits_json, snapshot_sha256)
                    .map_err(refusal)?;
            // Full build or compaction: update the singleton base metadata with
            // empty SQLite blob (bytes live in the digest-bound sidecar) and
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
                    limits_json_with_digest.as_str(),
                    delta.usage_json.as_str(),
                    packed_seam_blob.as_slice(),
                    &[][..],
                    wired_to_blob.as_slice(),
                ],
            )?;
            tx.execute("DELETE FROM delta_resolver_patches", [])?;
            tx.execute("DELETE FROM delta_patch_meta", [])?;
            tx.execute("DELETE FROM delta_patch_prior_payloads", [])?;
        } else if let Some(patch) = &delta.resolver_patch {
            // Narrow delta edit: leave `delta_resolution_meta` and the sidecar
            // untouched, appending a compact patch row instead.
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
                    packed_seam_blob.as_slice(),
                    wired_to_blob.as_slice(),
                ],
            )?;
        } else {
            // Unmutated resolver (PR #903): preserve the existing sidecar,
            // `resolver_snapshot_blob`, and `limits_json` (which carries the
            // sidecar digest), updating only the generation metadata, seam
            // state, and wired_to edges.
            let patch_count: i64 =
                tx.query_row("SELECT COUNT(*) FROM delta_resolver_patches", [], |row| {
                    row.get(0)
                })?;
            if patch_count > 0 {
                tx.execute(
                    "INSERT INTO delta_patch_meta
                        (singleton, generation_id, usage_json, seam_state_blob, wired_to_edges_blob)
                     VALUES (1, ?1, ?2, ?3, ?4)
                     ON CONFLICT(singleton) DO UPDATE SET
                        generation_id = excluded.generation_id,
                        usage_json = excluded.usage_json,
                        seam_state_blob = excluded.seam_state_blob,
                        wired_to_edges_blob = excluded.wired_to_edges_blob",
                    params![
                        i64::from(gen_id),
                        delta.usage_json.as_str(),
                        packed_seam_blob.as_slice(),
                        wired_to_blob.as_slice(),
                    ],
                )?;
            } else {
                let updated = tx.execute(
                    "UPDATE delta_resolution_meta SET
                        generation_id = ?1,
                        extraction_schema_version = ?2,
                        resolution_reuse_epoch = ?3,
                        analyzer_version = ?4,
                        codec_version = ?5,
                        usage_json = ?6,
                        seam_state_blob = ?7,
                        wired_to_edges_blob = ?8
                      WHERE singleton = 1",
                    params![
                        i64::from(gen_id),
                        devmap_extract::cache::EXTRACTION_SCHEMA_VERSION,
                        RESOLUTION_REUSE_EPOCH,
                        devmap_extract::cache::ANALYZER_VERSION,
                        i64::from(devmap_resolve::resolver::bincodec::BINCODEC_FORMAT_VERSION),
                        delta.usage_json.as_str(),
                        packed_seam_blob.as_slice(),
                        wired_to_blob.as_slice(),
                    ],
                )?;
                if updated != 1 {
                    return Err(refusal(
                        "cannot preserve resolver_snapshot_blob when delta_resolution_meta row is absent",
                    ));
                }
            }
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
                    if let Ok(old_deps) = decode_deps_blob(&old_deps_blob, &deps_dict) {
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

        let work: Vec<(&str, &[u64])> = delta
            .affected_file_deps
            .iter()
            .map(|(path, deps)| (path.as_str(), deps.as_slice()))
            .collect();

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

        type EncodedFileRow<'a> = (&'a str, &'a [u64], Vec<u8>);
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
                        let deps_blob = encode_deps_blob(deps, &deps_dict_lookup)?;
                        Ok((path, deps, deps_blob))
                    })
                    .collect();
                let encoded = encoded.map_err(refusal)?;
                for (path, deps, deps_blob) in encoded {
                    let file_id = Self::ensure_path_id_cached(tx, path_ids, path)?;
                    upsert_stmt.execute(params![
                        file_id,
                        i64::from(gen_id),
                        deps_blob.as_slice(),
                        empty_blob,
                        empty_blob,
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
                        let deps_blob = encode_deps_blob(deps, &deps_dict_lookup)?;
                        Ok((path, deps, deps_blob))
                    })
                    .collect();
                let encoded = encoded.map_err(refusal)?;
                for (path, new_deps, deps_blob) in encoded {
                    let file_id = Self::ensure_path_id_cached(tx, path_ids, path)?;
                    let old_deps: Vec<u64> = old_deps_stmt
                        .query_row(params![file_id], |r| r.get::<_, Vec<u8>>(0))
                        .optional()?
                        .map(|blob| decode_deps_blob(&blob, &deps_dict).map_err(refusal))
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
                        empty_blob,
                        empty_blob,
                    ])?;
                }
            }
        }
        Ok(())
    }

    /// Check whether SQLite delta reuse metadata and its local
    /// `resolver-snapshot.bin.zst` sidecar are present, bound to the latest
    /// generation, digest-verified, and compatible with `limits` and the active
    /// schema/epoch/analyzer/codec versions.
    ///
    /// Deliberately does NOT check `binary_identity` so compatible binary
    /// upgrades keep reusing cached delta state.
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

        let sidecar_path = self
            .resolver_snapshot_sidecar_path()
            .ok_or_else(|| "in-memory store has no resolver snapshot sidecar".to_string())?;

        let expected_sha256: String = {
            let conn = lock_conn(&self.conn).map_err(|e| e.to_string())?;
            let Some((snapshot, latest_gen)) =
                Self::latest_snapshot(&conn).map_err(|e| e.to_string())?
            else {
                return Err("store has no committed generation".to_string());
            };
            if !Self::all_delta_tables_present(&snapshot).map_err(|e| e.to_string())? {
                return Err("delta reuse tables absent (pre-migration store)".to_string());
            }

            let row: Option<(i64, String, String, String, i64, String, i64)> = snapshot
                .query_row(
                    "SELECT generation_id, extraction_schema_version, resolution_reuse_epoch,
                            analyzer_version, codec_version, limits_json,
                            length(resolver_snapshot_blob)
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
                            row.get(6)?,
                        ))
                    },
                )
                .optional()
                .map_err(|e| e.to_string())?;

            let Some((base_gen_id, ext_ver, epoch, analyzer_ver, codec_ver, limits_json, blob_len)) =
                row
            else {
                return Err("no persisted SQLite delta metadata for latest generation".to_string());
            };

            // Reconcile base snapshot generation against any pending
            // `delta_resolver_patches` + `delta_patch_meta`.
            let (patch_count, min_patch_gen, max_patch_gen): (i64, Option<i64>, Option<i64>) =
                snapshot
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
                        "delta_resolver_patches present without matching delta_patch_meta"
                            .to_string(),
                    );
                };
                let Some(min_g) = min_patch_gen else {
                    return Err("delta_resolver_patches missing generation_id".to_string());
                };
                let Some(max_g) = max_patch_gen else {
                    return Err("delta_resolver_patches missing generation_id".to_string());
                };
                if min_g <= base_gen_id || max_g > meta_gen {
                    return Err(format!(
                        "delta_resolver_patches generation range ({min_g}..={max_g}) inconsistent with base ({base_gen_id}) and patch meta ({meta_gen})"
                    ));
                }
                meta_gen
            } else {
                if patch_meta_gen.is_some() {
                    return Err(
                        "delta_patch_meta present with zero delta_resolver_patches".to_string()
                    );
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
            if blob_len != 0 {
                return Err(format!(
                    "delta_resolution_meta.resolver_snapshot_blob must be empty (found {blob_len} bytes)"
                ));
            }
            let record = parse_delta_limits_record(&limits_json)?;
            if !limits_match_record(&record, limits) {
                return Err("resolution limits changed since last full resolve".to_string());
            }
            let expected_sha256 = record.resolver_snapshot_sha256.ok_or_else(|| {
                "delta metadata missing resolver_snapshot_sha256 sidecar digest".to_string()
            })?;
            if !is_valid_sha256_hex(&expected_sha256) {
                return Err("delta metadata resolver_snapshot_sha256 is malformed".to_string());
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
            if Self::relation_is_table(&snapshot, "digest_rows").map_err(|e| e.to_string())? {
                let (digest_edges, digest_unresolved): (i64, i64) = snapshot
                    .query_row(
                        "SELECT COALESCE(SUM(edge_rows), 0), COALESCE(SUM(unresolved_rows), 0)
                           FROM digest_rows
                          WHERE valid_to IS NULL",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .map_err(|e| e.to_string())?;
                let live_edges: i64 = snapshot
                    .query_row(
                        "SELECT COUNT(*) FROM edge_rows WHERE valid_to IS NULL",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(|e| e.to_string())?;
                if live_edges != digest_edges {
                    return Err(format!(
                        "live edge_rows count ({live_edges}) disagrees with open digest_rows sum ({digest_edges})"
                    ));
                }
                let live_unresolved: i64 = snapshot
                    .query_row(
                        "SELECT COUNT(*) FROM unresolved_rows WHERE valid_to IS NULL",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(|e| e.to_string())?;
                if live_unresolved != digest_unresolved {
                    return Err(format!(
                        "live unresolved_rows count ({live_unresolved}) disagrees with open digest_rows sum ({digest_unresolved})"
                    ));
                }
            }
            expected_sha256
        };

        let actual_sha256 = sha256_regular_file_hex(&sidecar_path)?;
        if actual_sha256 != expected_sha256 {
            return Err(format!(
                "resolver snapshot sidecar SHA-256 mismatch at {}: expected {expected_sha256}, got {actual_sha256}",
                sidecar_path.display()
            ));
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

    /// Load and digest-verify the persisted [`Resolver`] snapshot from the
    /// local `resolver-snapshot.bin.zst` sidecar bound to
    /// `delta_resolution_meta`, replaying any pending rows from
    /// `delta_resolver_patches` via [`Resolver::update_extractions_delta`].
    pub fn load_delta_resolver(
        &self,
        manifests: &devmap_extract::ProjectManifests,
    ) -> Result<Resolver, String> {
        let sidecar_path = self
            .resolver_snapshot_sidecar_path()
            .ok_or_else(|| "in-memory store has no resolver snapshot sidecar".to_string())?;

        let (expected_sha256, raw_patches): (String, Vec<(String, String)>) = {
            let conn = lock_conn(&self.conn).map_err(|e| e.to_string())?;
            let (limits_json, blob_len): (String, i64) = conn
                .query_row(
                    "SELECT limits_json, length(resolver_snapshot_blob)
                       FROM delta_resolution_meta
                      WHERE singleton = 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(|e| format!("read delta resolver metadata from SQLite: {e}"))?;
            if blob_len != 0 {
                return Err(format!(
                    "delta_resolution_meta.resolver_snapshot_blob must be empty (found {blob_len} bytes)"
                ));
            }
            let record = parse_delta_limits_record(&limits_json)?;
            let digest = record.resolver_snapshot_sha256.ok_or_else(|| {
                "delta metadata missing resolver_snapshot_sha256 sidecar digest".to_string()
            })?;
            if !is_valid_sha256_hex(&digest) {
                return Err("delta metadata resolver_snapshot_sha256 is malformed".to_string());
            }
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
            (digest, patches)
        };

        let meta = std::fs::symlink_metadata(&sidecar_path).map_err(|e| {
            format!(
                "resolver snapshot sidecar missing or unreadable at {}: {e}",
                sidecar_path.display()
            )
        })?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(format!(
                "resolver snapshot sidecar at {} is not a regular file",
                sidecar_path.display()
            ));
        }

        let file = std::fs::File::open(&sidecar_path).map_err(|e| {
            format!(
                "open resolver snapshot sidecar {}: {e}",
                sidecar_path.display()
            )
        })?;
        let mut hashing = HashingReader::new(BufReader::with_capacity(64 * 1024, file));
        let mut resolver = {
            let decoder = zstd::stream::Decoder::new(&mut hashing)
                .map_err(|e| format!("zstd decoder init for delta resolver: {e}"))?;
            Resolver::read_snapshot(decoder, manifests)?
        };
        let actual_sha256 = hashing.drain_and_finalize_hex().map_err(|e| {
            format!(
                "finalize SHA-256 for resolver snapshot sidecar {}: {e}",
                sidecar_path.display()
            )
        })?;
        if actual_sha256 != expected_sha256 {
            return Err(format!(
                "resolver snapshot sidecar SHA-256 mismatch at {}: expected {expected_sha256}, got {actual_sha256}",
                sidecar_path.display()
            ));
        }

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
            let (base_slice, _) = unpack_seam_and_deps_dict(&base_seam)?;
            let _: devmap_resolve::resolver::SeamIndexState = decode_zst_bincode(base_slice)?;
        }
        let (seam_slice, _deps_dict) = unpack_seam_and_deps_dict(&seam_blob)?;
        let seam_state: devmap_resolve::resolver::SeamIndexState = decode_zst_bincode(seam_slice)?;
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
            let patch_meta: Option<(i64, Vec<u8>)> = if Self::relation_is_table(
                &conn,
                "delta_patch_meta",
            )
            .map_err(|e| e.to_string())?
            {
                conn.query_row(
                        "SELECT generation_id, wired_to_edges_blob FROM delta_patch_meta WHERE singleton = 1",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()
                    .map_err(|e| format!("read delta_patch_meta wired_to_edges_blob: {e}"))?
            } else {
                None
            };
            let (meta_gen_id, wired_to_blob): (i64, Vec<u8>) = match patch_meta {
                Some(pair) => pair,
                None => conn
                    .query_row(
                        "SELECT generation_id, wired_to_edges_blob FROM delta_resolution_meta WHERE singleton = 1",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .map_err(|e| format!("read delta wired_to_edges_blob from SQLite: {e}"))?,
            };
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

    /// Reconstruct non-`WiredTo` edges and unresolved references from canonical
    /// `edge_rows` and `unresolved_rows`, skipping any path in `exclude_paths`,
    /// and intern them into an [`InternedResolutionResult`].
    pub fn load_delta_resolution_edges_interned(
        &self,
        exclude_paths: &std::collections::HashSet<String>,
    ) -> Result<(InternedResolutionResult, Vec<ResolvedEdge>), String> {
        let (snapshot, wired_to) = self.load_delta_resolution_edges()?;
        let mut interner = CorpusInterner::new();
        let mut pool = ResolutionPool::new();
        let mut interned_edges = Vec::with_capacity(snapshot.edges.len());
        for edge in &snapshot.edges {
            if !exclude_paths.contains(&edge.source_file) {
                interned_edges.push(InternedResolvedEdge::from_resolved(
                    edge,
                    &mut interner,
                    &mut pool,
                ));
            }
        }
        let mut interned_unresolved = Vec::with_capacity(snapshot.unresolved.len());
        for u in &snapshot.unresolved {
            if !exclude_paths.contains(&u.source_file) {
                interned_unresolved.push(InternedUnresolvedReference::from_unresolved(
                    u,
                    &mut interner,
                    &mut pool,
                ));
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

    /// Reconstruct [`ResolutionEdgesSnapshot`] ONLY for `paths` (in
    /// deterministic `source_file` order) from canonical `edge_rows` and
    /// `unresolved_rows` (`valid_to IS NULL`), plus the previous generation's
    /// `WiredTo` edges from SQLite, without scanning unaffected files.
    pub fn load_delta_resolution_edges_for_paths(
        &self,
        paths: &BTreeSet<String>,
    ) -> Result<(ResolutionEdgesSnapshot, Vec<ResolvedEdge>), String> {
        struct RawScopedEdge {
            src_rank: usize,
            target_file_id: i64,
            source_symbol: String,
            target_symbol: String,
            edge_kind: EdgeKind,
            confidence: f64,
            evidence: Option<Evidence>,
            resolution: Option<Arc<Resolution>>,
        }
        struct RawScopedUnresolved {
            src_rank: usize,
            source_symbol: String,
            callee_name: String,
            reason_id: i64,
            class_id: i64,
            receiver: Option<String>,
        }

        let (
            wired_to_blob,
            matched_paths,
            raw_edges,
            target_path_by_id,
            raw_unresolved,
            text_by_id,
        ) = {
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

            let mut matched: Vec<(String, i64)> = Vec::with_capacity(paths.len());
            if !paths.is_empty() {
                let path_vec: Vec<&str> = paths.iter().map(String::as_str).collect();
                const CHUNK_SIZE: usize = 500;
                for chunk in path_vec.chunks(CHUNK_SIZE) {
                    let placeholders = std::iter::repeat_n("?", chunk.len())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let sql = format!(
                        "SELECT p.path, d.file_id, LENGTH(d.edges_blob), LENGTH(d.unresolved_blob)
                           FROM delta_file_state d
                           JOIN paths p ON p.id = d.file_id
                          WHERE p.path IN ({placeholders})"
                    );
                    let mut stmt = conn
                        .prepare(&sql)
                        .map_err(|e| format!("prepare scoped delta_file_state lookup: {e}"))?;
                    let rows = stmt
                        .query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, i64>(1)?,
                                row.get::<_, i64>(2)?,
                                row.get::<_, i64>(3)?,
                            ))
                        })
                        .map_err(|e| format!("query scoped delta_file_state lookup: {e}"))?;
                    for row in rows {
                        let (path, file_id, edges_len, unres_len) =
                            row.map_err(|e| e.to_string())?;
                        if edges_len > 0 || unres_len > 0 {
                            return Err(
                                "delta_file_state contains non-empty legacy or corrupt edges_blob/unresolved_blob"
                                    .to_string(),
                            );
                        }
                        matched.push((path, file_id));
                    }
                }
            }
            matched.sort_by(|a, b| a.0.cmp(&b.0));

            if matched.is_empty() {
                (
                    wired_to_blob,
                    Vec::new(),
                    Vec::new(),
                    HashMap::new(),
                    Vec::new(),
                    HashMap::new(),
                )
            } else {
                let mut rank_by_file_id: HashMap<i64, usize> =
                    HashMap::with_capacity(matched.len());
                let mut target_path_by_id: HashMap<i64, String> =
                    HashMap::with_capacity(matched.len());
                let mut file_ids: Vec<i64> = Vec::with_capacity(matched.len());
                let mut matched_paths: Vec<String> = Vec::with_capacity(matched.len());
                for (rank, (path, file_id)) in matched.into_iter().enumerate() {
                    rank_by_file_id.insert(file_id, rank);
                    target_path_by_id.insert(file_id, path.clone());
                    file_ids.push(file_id);
                    matched_paths.push(path);
                }

                let mut single_arcs: HashMap<ResolutionKind, Arc<Resolution>> = HashMap::new();
                let mut raw_edges: Vec<RawScopedEdge> = Vec::new();
                let mut missing_target_ids: BTreeSet<i64> = BTreeSet::new();
                const CHUNK_SIZE: usize = 500;
                for chunk in file_ids.chunks(CHUNK_SIZE) {
                    let placeholders = std::iter::repeat_n("?", chunk.len())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let sql = format!(
                        "SELECT source_file_id, target_file_id, source_symbol, target_symbol,
                                edge_kind, confidence, resolution, candidate_total
                           FROM edge_rows
                          WHERE valid_to IS NULL
                            AND source_file_id IN ({placeholders})"
                    );
                    let mut stmt = conn
                        .prepare(&sql)
                        .map_err(|e| format!("prepare scoped canonical edge_rows query: {e}"))?;
                    let mut rows = stmt
                        .query(rusqlite::params_from_iter(chunk.iter()))
                        .map_err(|e| format!("query scoped canonical edge_rows: {e}"))?;
                    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                        let edge_kind_str = row
                            .get_ref(4)
                            .map_err(|e| e.to_string())?
                            .as_str()
                            .map_err(|e| e.to_string())?;
                        if edge_kind_str == "WiredTo" {
                            continue;
                        }
                        let src_id: i64 = row.get(0).map_err(|e| e.to_string())?;
                        let tgt_id: i64 = row.get(1).map_err(|e| e.to_string())?;
                        let src_rank = *rank_by_file_id
                            .get(&src_id)
                            .ok_or_else(|| format!("unexpected source_file_id={src_id}"))?;
                        if !target_path_by_id.contains_key(&tgt_id) {
                            missing_target_ids.insert(tgt_id);
                        }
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
                        raw_edges.push(RawScopedEdge {
                            src_rank,
                            target_file_id: tgt_id,
                            source_symbol,
                            target_symbol,
                            edge_kind,
                            confidence,
                            evidence,
                            resolution,
                        });
                    }
                }

                if !missing_target_ids.is_empty() {
                    let tgt_vec: Vec<i64> = missing_target_ids.into_iter().collect();
                    for chunk in tgt_vec.chunks(CHUNK_SIZE) {
                        let placeholders = std::iter::repeat_n("?", chunk.len())
                            .collect::<Vec<_>>()
                            .join(", ");
                        let sql =
                            format!("SELECT id, path FROM paths WHERE id IN ({placeholders})");
                        let mut stmt = conn
                            .prepare(&sql)
                            .map_err(|e| format!("prepare scoped target paths query: {e}"))?;
                        let rows = stmt
                            .query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
                                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                            })
                            .map_err(|e| format!("query scoped target paths: {e}"))?;
                        for row in rows {
                            let (id, path) = row.map_err(|e| e.to_string())?;
                            target_path_by_id.insert(id, path);
                        }
                    }
                }

                let mut raw_unresolved: Vec<RawScopedUnresolved> = Vec::new();
                let mut needed_text_ids: BTreeSet<i64> = BTreeSet::new();
                for chunk in file_ids.chunks(CHUNK_SIZE) {
                    let placeholders = std::iter::repeat_n("?", chunk.len())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let sql = format!(
                        "SELECT source_file_id, source_symbol, callee_name,
                                reason_id, classification_id, receiver
                           FROM unresolved_rows
                          WHERE valid_to IS NULL
                            AND source_file_id IN ({placeholders})"
                    );
                    let mut stmt = conn.prepare(&sql).map_err(|e| {
                        format!("prepare scoped canonical unresolved_rows query: {e}")
                    })?;
                    let mut rows = stmt
                        .query(rusqlite::params_from_iter(chunk.iter()))
                        .map_err(|e| format!("query scoped canonical unresolved_rows: {e}"))?;
                    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                        let src_id: i64 = row.get(0).map_err(|e| e.to_string())?;
                        let src_rank = *rank_by_file_id.get(&src_id).ok_or_else(|| {
                            format!("unexpected unresolved source_file_id={src_id}")
                        })?;
                        let source_symbol: String = row.get(1).map_err(|e| e.to_string())?;
                        let callee_name: String = row.get(2).map_err(|e| e.to_string())?;
                        let reason_id: i64 = row.get(3).map_err(|e| e.to_string())?;
                        let class_id: i64 = row.get(4).map_err(|e| e.to_string())?;
                        let receiver: Option<String> = row.get(5).map_err(|e| e.to_string())?;
                        needed_text_ids.insert(reason_id);
                        needed_text_ids.insert(class_id);
                        raw_unresolved.push(RawScopedUnresolved {
                            src_rank,
                            source_symbol,
                            callee_name,
                            reason_id,
                            class_id,
                            receiver,
                        });
                    }
                }

                let mut text_by_id: HashMap<i64, String> =
                    HashMap::with_capacity(needed_text_ids.len());
                if !needed_text_ids.is_empty() {
                    let text_vec: Vec<i64> = needed_text_ids.into_iter().collect();
                    for chunk in text_vec.chunks(CHUNK_SIZE) {
                        let placeholders = std::iter::repeat_n("?", chunk.len())
                            .collect::<Vec<_>>()
                            .join(", ");
                        let sql = format!(
                            "SELECT id, text FROM unresolved_texts WHERE id IN ({placeholders})"
                        );
                        let mut stmt = conn
                            .prepare(&sql)
                            .map_err(|e| format!("prepare scoped unresolved_texts query: {e}"))?;
                        let rows = stmt
                            .query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
                                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                            })
                            .map_err(|e| format!("query scoped unresolved_texts: {e}"))?;
                        for row in rows {
                            let (id, text) = row.map_err(|e| e.to_string())?;
                            text_by_id.insert(id, text);
                        }
                    }
                }

                (
                    wired_to_blob,
                    matched_paths,
                    raw_edges,
                    target_path_by_id,
                    raw_unresolved,
                    text_by_id,
                )
            }
        };

        self.delta_file_state_rows_decoded.fetch_add(
            matched_paths.len() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );

        let wired_to: Vec<ResolvedEdge> = decode_zst_bincode(&wired_to_blob)?;
        if matched_paths.is_empty() {
            return Ok((
                ResolutionEdgesSnapshot {
                    edges: Vec::new(),
                    unresolved: Vec::new(),
                },
                wired_to,
            ));
        }

        let mut edge_buckets: Vec<Vec<ResolvedEdge>> =
            (0..matched_paths.len()).map(|_| Vec::new()).collect();
        let total_edges = raw_edges.len();
        for e in raw_edges {
            let target_file = target_path_by_id
                .get(&e.target_file_id)
                .ok_or_else(|| format!("missing paths.id={} for edge_rows", e.target_file_id))?
                .clone();
            edge_buckets[e.src_rank].push(ResolvedEdge {
                source_file: matched_paths[e.src_rank].clone(),
                target_file,
                source_symbol: e.source_symbol,
                target_symbol: e.target_symbol,
                edge_kind: e.edge_kind,
                confidence: Confidence(e.confidence as f32),
                resolution: e.resolution,
                evidence: e.evidence,
                details: None,
                access_mode: None,
            });
        }
        for bucket in &mut edge_buckets {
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
                            let l = left.resolution.as_deref().map(|r| r.kind().label());
                            let r = right.resolution.as_deref().map(|r| r.kind().label());
                            l.cmp(&r)
                        })
                });
                let mut dup_run: usize = 0;
                for i in 1..bucket.len() {
                    let same = bucket[i - 1].source_symbol == bucket[i].source_symbol
                        && bucket[i - 1].target_file == bucket[i].target_file
                        && bucket[i - 1].target_symbol == bucket[i].target_symbol
                        && bucket[i - 1].edge_kind == bucket[i].edge_kind
                        && bucket[i - 1].confidence.0.to_bits() == bucket[i].confidence.0.to_bits()
                        && bucket[i - 1].resolution == bucket[i].resolution;
                    if same {
                        dup_run += 1;
                        bucket[i].details = Some(format!("#{dup_run}"));
                    } else {
                        dup_run = 0;
                    }
                }
            }
        }
        let mut edges = Vec::with_capacity(total_edges);
        for mut bucket in edge_buckets {
            edges.append(&mut bucket);
        }

        let mut parsed_reasons: HashMap<i64, (Arc<Resolution>, UnresolvedKind)> = HashMap::new();
        let mut parsed_classes: HashMap<i64, UnresolvedClass> = HashMap::new();
        let mut unres_buckets: Vec<Vec<UnresolvedReference>> =
            (0..matched_paths.len()).map(|_| Vec::new()).collect();
        let total_unres = raw_unresolved.len();
        for r in raw_unresolved {
            let (res, kind) = if let Some(cached) = parsed_reasons.get(&r.reason_id) {
                (Arc::clone(&cached.0), cached.1)
            } else {
                let text = text_by_id.get(&r.reason_id).ok_or_else(|| {
                    format!("missing unresolved_texts.id={} for reason", r.reason_id)
                })?;
                let parsed = Arc::new(parse_resolution_debug(text)?);
                let kind = infer_unresolved_kind(&parsed);
                parsed_reasons.insert(r.reason_id, (Arc::clone(&parsed), kind));
                (parsed, kind)
            };
            let class = if let Some(cached) = parsed_classes.get(&r.class_id) {
                cached.clone()
            } else {
                let text = text_by_id.get(&r.class_id).ok_or_else(|| {
                    format!(
                        "missing unresolved_texts.id={} for classification",
                        r.class_id
                    )
                })?;
                let parsed = parse_unresolved_class(text)?;
                parsed_classes.insert(r.class_id, parsed.clone());
                parsed
            };
            unres_buckets[r.src_rank].push(UnresolvedReference {
                source_file: matched_paths[r.src_rank].clone(),
                source_symbol: r.source_symbol,
                callee_name: r.callee_name,
                kind,
                resolution: res,
                class,
                receiver: r.receiver,
                site: None,
            });
        }
        let mut unresolved = Vec::with_capacity(total_unres);
        for mut bucket in unres_buckets {
            if bucket.len() > 1 {
                bucket.sort_unstable_by(|left, right| {
                    (&left.source_symbol, &left.callee_name)
                        .cmp(&(&right.source_symbol, &right.callee_name))
                });
            }
            unresolved.append(&mut bucket);
        }
        Ok((ResolutionEdgesSnapshot { edges, unresolved }, wired_to))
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
    use devmap_resolve::model::SiteBytes;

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

    #[test]
    fn deps_blob_roundtrips_dmdp_delta_varint_and_legacy_raw() {
        let empty_dict: Vec<u64> = Vec::new();
        let empty_lookup: HashMap<u64, u32> = HashMap::new();
        assert_eq!(
            decode_deps_blob(&encode_deps_blob(&[], &empty_lookup).unwrap(), &empty_dict).unwrap(),
            Vec::<u64>::new()
        );

        let dict = vec![100u64, 1_000_000u64];
        let lookup: HashMap<u64, u32> = dict
            .iter()
            .enumerate()
            .map(|(i, &b)| (b, i as u32))
            .collect();
        let sorted = vec![1, 2, 100, 100, 1_000_000, u64::MAX - 5, u64::MAX];
        let enc_dmdp = encode_deps_blob(&sorted, &lookup).unwrap();
        assert_eq!(&enc_dmdp[..4], &DEPS_DICT_BLOB_MAGIC);
        assert_eq!(decode_deps_blob(&enc_dmdp, &dict).unwrap(), sorted);

        // Legacy DDV1 delta-varint bytes still decode cleanly.
        let mut ddv1 = Vec::from(DEPS_DELTA_VARINT_MAGIC.as_slice());
        ddv1.extend_from_slice(&[1, 1, 98]); // [1, 2, 100]
        assert_eq!(
            decode_deps_blob(&ddv1, &empty_dict).unwrap(),
            vec![1, 2, 100]
        );

        // Legacy uncompressed raw little-endian bytes still decode cleanly.
        let unsorted: Vec<u64> = vec![500, 10, 999999, 42];
        let mut legacy = Vec::new();
        for &v in &unsorted {
            legacy.extend_from_slice(&v.to_le_bytes());
        }
        assert_eq!(decode_deps_blob(&legacy, &empty_dict).unwrap(), unsorted);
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
