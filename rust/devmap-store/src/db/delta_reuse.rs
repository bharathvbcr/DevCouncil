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
//! - `deps_blob` and `delta_bucket_deps` hold a file's reads of what *another*
//!   file's edit can change (`devmap_resolve::resolver::cross_file_buckets`).
//!   Its reads of its own rows are left out: those rows move only when the file
//!   is indexed again, and then it is resolved again whatever it had read.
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
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(feature = "parse")]
use super::resolver_store::{
    apply_indexed_resolver_patch, commit_temp_resolver_state_file, generate_resolver_state_token,
    open_lazy_resolver, remove_resolver_state_sidecar_files, resolver_state_sidecar_path,
    stamp_temp_resolver_state_generation, verify_indexed_resolver_sidecar,
    write_exported_shards_to_temp_file, TempResolverStateFile,
};
use super::Store;
#[cfg(feature = "parse")]
use super::{lock_conn, refusal};
#[cfg(feature = "parse")]
use devmap_analyze::AnalysisStatus;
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
    FileSeamEntry, ResolutionBudgetUsage, ResolutionEdgesSnapshot, ResolutionMetaSnapshot,
    ResolverDeltaPatch, ResolverExportedShards, ReuseBudgetReceipt, SeamIndexState,
    RESOLUTION_REUSE_EPOCH,
};
#[cfg(feature = "parse")]
use devmap_resolve::{LimitPolicy, ResolutionLimits, ResolvedEdge, Resolver, UnresolvedReference};
#[cfg(feature = "parse")]
use rayon::prelude::*;
#[cfg(feature = "parse")]
use rusqlite::{params, params_from_iter, OptionalExtension, Transaction};

/// Legacy local-only resolver snapshot sidecar filename (`resolver-snapshot.bin.zst`),
/// retained for cleanup of pre-indexed stores and cache pack exclusion. The
/// live resolver state is `resolver-state.sqlite`, which worktree seeds clone
/// and check by token and generation.
pub const RESOLVER_SNAPSHOT_SIDECAR_NAME: &str = "resolver-snapshot.bin.zst";

/// Resolve the legacy resolver snapshot sidecar path for a store at `db_path`.
pub fn resolver_snapshot_sidecar_path(db_path: &Path) -> Option<PathBuf> {
    let parent = db_path.parent()?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    Some(parent.join(RESOLVER_SNAPSHOT_SIDECAR_NAME))
}

/// Whether the `resolver-state.sqlite` beside the store file at `db_path` is
/// the one that store names: the token in `delta_resolution_meta.limits_json`
/// and that row's generation both match the sidecar's `resolver_meta`. For a
/// store no other process has open, such as one staged for a seed; a store
/// that cannot be read names none.
#[cfg(feature = "parse")]
pub fn store_names_its_resolver_state(db_path: &Path) -> bool {
    let Some(sidecar) = resolver_state_sidecar_path(db_path) else {
        return false;
    };
    let recorded = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .and_then(|conn| {
        conn.query_row(
            "SELECT limits_json, generation_id FROM delta_resolution_meta WHERE singleton = 1",
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
    })
    .ok()
    .and_then(|(limits, generation)| {
        let token = parse_delta_limits_record(&limits)
            .ok()?
            .resolver_state_token?;
        Some((token, u32::try_from(generation).ok()?))
    });
    recorded.is_some_and(|(token, generation)| {
        !token.is_empty() && verify_indexed_resolver_sidecar(&sidecar, &token, generation).is_ok()
    })
}

impl Store {
    /// Path to the legacy resolver snapshot sidecar beside this store's SQLite
    /// file, or `None` for in-memory stores.
    pub fn resolver_snapshot_sidecar_path(&self) -> Option<PathBuf> {
        self.db_path
            .as_deref()
            .and_then(resolver_snapshot_sidecar_path)
    }

    /// Path to the indexed `resolver-state.sqlite` sidecar beside this store's
    /// SQLite file, or `None` for in-memory stores.
    pub fn resolver_state_sidecar_path(&self) -> Option<PathBuf> {
        self.db_path
            .as_deref()
            .and_then(super::resolver_store::resolver_state_sidecar_path)
    }
}

#[cfg(feature = "parse")]
const DELTA_ZSTD_LEVEL: i32 = 1;

#[cfg(feature = "parse")]
const BUCKET_QUERY_CHUNK_SIZE: usize = 500;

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

#[cfg(feature = "parse")]
const ZSTD_FRAME_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

#[cfg(feature = "parse")]
const DEPS_DICT_BLOB_MAGIC: [u8; 4] = *b"DMDP";

#[cfg(feature = "parse")]
const SEAM_WITH_DEPS_DICT_MAGIC: [u8; 8] = *b"DMSD0001";

#[cfg(feature = "parse")]
static DELTA_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Allocate a unique temporary file path inside `std::env::temp_dir()`.
#[cfg(feature = "parse")]
pub(crate) fn unique_temp_path(prefix: &str, suffix: &str) -> PathBuf {
    let pid = std::process::id();
    let seq = DELTA_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(".{prefix}.{pid}.{seq}.{suffix}"))
}

/// Hint the system allocator on Linux/glibc to return freed heap pages
/// (including non-main-arena pages from short-lived streaming reader threads)
/// back to the OS at Stage 4 sub-phase boundaries.
#[cfg(all(feature = "parse", target_os = "linux", target_env = "gnu"))]
pub fn release_freed_heap_pages() {
    extern "C" {
        fn malloc_trim(pad: usize) -> i32;
    }
    unsafe {
        let _ = malloc_trim(0);
    }
}

#[cfg(all(feature = "parse", not(all(target_os = "linux", target_env = "gnu"))))]
pub fn release_freed_heap_pages() {}

/// RAII temporary file in `std::env::temp_dir()` holding a pre-encoded blob
/// (such as the compressed `resolver_snapshot_blob`) so large buffers do not
/// stay resident in RAM across Stage 3/4.
///
/// Unlinks the backing file automatically on [`Drop`].
#[derive(Debug)]
pub struct TempBlobFile {
    path: PathBuf,
}

impl TempBlobFile {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn read_all(&self) -> Result<Vec<u8>, String> {
        std::fs::read(&self.path)
            .map_err(|e| format!("read temp blob {}: {e}", self.path.display()))
    }
}

impl Drop for TempBlobFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// RAII temporary zstd sidecar holding pre-encoded per-file `(file_path,
/// deps_blob, unresolved_blob)` chunks produced by Stage 2 streaming resolution
/// for `delta_file_state`.
///
/// Unlinks the backing file automatically on [`Drop`].
#[derive(Debug)]
pub struct StreamedDeltaFileState {
    path: PathBuf,
}

impl StreamedDeltaFileState {
    #[cfg(feature = "parse")]
    pub(crate) fn from_path(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Stream framed chunks of `(file_path, deps_blob, unresolved_blob)` from
    /// the temporary zstd sidecar without loading all rows into memory at once,
    /// pipelining decompression on a background thread.
    #[cfg(feature = "parse")]
    pub(crate) fn for_each_chunk<F>(&self, mut on_chunk: F) -> Result<(), String>
    where
        F: FnMut(Vec<(String, Vec<u8>, Vec<u8>)>) -> Result<(), String>,
    {
        use std::io::Read;
        let file = std::fs::File::open(&self.path).map_err(|e| {
            format!(
                "open streamed delta file state {}: {e}",
                self.path.display()
            )
        })?;
        let decoder = zstd::stream::Decoder::new(file).map_err(|e| {
            format!(
                "zstd decoder init for streamed delta file state {}: {e}",
                self.path.display()
            )
        })?;
        let path = &self.path;
        let (tx, rx) =
            std::sync::mpsc::sync_channel::<Result<Vec<(String, Vec<u8>, Vec<u8>)>, String>>(0);
        let res = std::thread::scope(|scope| {
            scope.spawn(move || {
                let mut decoder = decoder;
                let mut len_buf = [0u8; 4];
                let mut payload = Vec::new();
                loop {
                    if let Err(e) = decoder.read_exact(&mut len_buf) {
                        let _ = tx.send(Err(format!(
                            "read chunk length from streamed delta file state {}: {e}",
                            path.display()
                        )));
                        return;
                    }
                    let len = u32::from_le_bytes(len_buf) as usize;
                    if len == 0 {
                        return;
                    }
                    payload.resize(len, 0);
                    if let Err(e) = decoder.read_exact(&mut payload) {
                        let _ = tx.send(Err(format!(
                            "read chunk payload from streamed delta file state {}: {e}",
                            path.display()
                        )));
                        return;
                    }
                    match devmap_resolve::resolver::bincodec::from_bytes::<
                        Vec<(String, Vec<u8>, Vec<u8>)>,
                    >(&payload)
                    {
                        Ok(decoded) => {
                            if tx.send(Ok(decoded)).is_err() {
                                return;
                            }
                        }
                        Err(e) => {
                            let _ = tx.send(Err(format!(
                                "decode chunk from streamed delta file state {}: {e}",
                                path.display()
                            )));
                            return;
                        }
                    }
                }
            });
            for item in rx {
                let decoded = item?;
                on_chunk(decoded)?;
            }
            Ok(())
        });
        release_freed_heap_pages();
        res
    }
}

impl Drop for StreamedDeltaFileState {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Pre-encoded delta reuse payload passed into [`crate::GenerationWriteOpts`]
/// so `save_generation_timed_with_policy` can persist delta metadata atomically
/// alongside the committed generation without keeping `Resolver` alive during
/// Stage 3/4.
#[derive(Debug, Clone)]
pub struct DeltaGenerationPersist {
    /// Optional pre-written temporary `resolver-state.sqlite` sidecar for cold
    /// builds so `Resolver` can be dropped before Stage 3/4.
    pub resolver_state_file: Option<std::sync::Arc<super::resolver_store::TempResolverStateFile>>,
    /// Optional pre-exported sharded resolver state for cold builds when the
    /// caller did not pass a pre-written `resolver_state_file`.
    #[cfg(feature = "parse")]
    pub resolver_exported_shards: Option<ResolverExportedShards>,
    /// Bounded incremental resolver shard patch to apply in-place to
    /// `resolver-state.sqlite` on narrow delta builds (`None` on cold builds or
    /// when the resolver was unmutated).
    #[cfg(feature = "parse")]
    pub resolver_delta_patch: Option<ResolverDeltaPatch>,
    /// Per-file seam entries to upsert (`Some(entry)`) or remove (`None`) in
    /// `delta_seam_file_state`. On cold builds (`full_replace_file_state == true`)
    /// this covers every file with seam declarations/sites; on delta builds it
    /// covers only changed/deleted files.
    #[cfg(feature = "parse")]
    pub seam_file_entries: BTreeMap<String, Option<FileSeamEntry>>,
    /// JSON-serialized [`ReuseBudgetReceipt`] describing the active limits.
    pub limits_json: String,
    /// JSON-serialized [`ResolutionBudgetUsage`].
    pub usage_json: String,
    /// Per-file resolver index bucket dependencies to upsert into
    /// `delta_file_state` and `delta_bucket_deps`. On full builds this covers
    /// every resolved file; on delta builds this covers only the
    /// changed/invalidated files.
    pub affected_file_deps: BTreeMap<String, Vec<u64>>,
    /// When `true`, replace all rows in `delta_file_state`,
    /// `delta_bucket_deps`, and `delta_seam_file_state` (cold/full build).
    /// When `false`, update only rows in `affected_file_deps` /
    /// `seam_file_entries` and delete rows in `deleted_paths`.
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resolver_state_token: Option<String>,
}

#[cfg(feature = "parse")]
pub(crate) fn encode_raw_deps_blob(deps: &[u64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(deps.len().saturating_mul(8));
    for &bucket in deps {
        out.extend_from_slice(&bucket.to_le_bytes());
    }
    out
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
    if bytes.starts_with(&ZSTD_FRAME_MAGIC) {
        let decompressed = zstd::stream::decode_all(bytes)
            .map_err(|e| format!("zstd decode for delta_file_state.deps_blob failed: {e}"))?;
        return decode_raw_le_u64s(&decompressed);
    }
    decode_raw_le_u64s(bytes)
}

#[cfg(feature = "parse")]
pub(crate) fn encode_zst_bincode<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, String> {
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
fn attach_resolver_state_token(limits_json: &str, token: &str) -> Result<String, String> {
    let mut record: DeltaLimitsRecord = serde_json::from_str(limits_json)
        .map_err(|e| format!("parse delta limits_json failed: {e}"))?;
    record.resolver_snapshot_sha256 = None;
    record.resolver_state_token = Some(token.to_string());
    serde_json::to_string(&record)
        .map_err(|e| format!("serialize delta limits_json with resolver state token failed: {e}"))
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
            && Self::relation_is_table(conn, "delta_patch_prior_payloads")?
            && Self::relation_is_table(conn, "delta_seam_file_state")?)
    }

    /// Resolve or stage a temporary `resolver-state.sqlite` sidecar for cold
    /// builds when `sidecars.resolver_state_file` or
    /// `delta.resolver_exported_shards` is provided.
    pub(super) fn prepare_cold_resolver_state(
        &self,
        delta_state: Option<&DeltaGenerationPersist>,
        resolver_state_file: Option<&std::sync::Arc<TempResolverStateFile>>,
    ) -> Result<Option<std::sync::Arc<TempResolverStateFile>>, String> {
        let Some(delta) = delta_state else {
            return Ok(None);
        };
        if self.resolver_state_sidecar_path().is_none() {
            return Ok(None);
        }
        if let Some(temp_file) = resolver_state_file.or(delta.resolver_state_file.as_ref()) {
            return Ok(Some(std::sync::Arc::clone(temp_file)));
        }
        if let Some(exported) = delta.resolver_exported_shards.as_ref() {
            let temp =
                write_exported_shards_to_temp_file(exported.clone(), self.db_path.as_deref())?;
            return Ok(Some(std::sync::Arc::new(temp)));
        }
        Ok(None)
    }

    /// Best-effort removal of any stale `resolver-state.sqlite` (and legacy
    /// `resolver-snapshot.bin.zst`) sidecar when a generation commits without
    /// delta reuse metadata.
    pub(super) fn remove_delta_resolver_sidecar_if_present(&self) {
        if let Some(db_path) = self.db_path.as_deref() {
            remove_resolver_state_sidecar_files(db_path);
        }
        if let Some(path) = self.resolver_snapshot_sidecar_path() {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Atomically move a freshly staged cold `resolver-state.sqlite` sidecar
    /// into place after `devmap.sqlite` commits, and sweep any legacy
    /// `resolver-snapshot.bin.zst` file.
    pub(super) fn commit_cold_resolver_state(
        &self,
        temp_file: &TempResolverStateFile,
    ) -> Result<(), String> {
        let Some(final_path) = self.resolver_state_sidecar_path() else {
            return Ok(());
        };
        commit_temp_resolver_state_file(temp_file, &final_path)?;
        if let Some(legacy) = self.resolver_snapshot_sidecar_path() {
            let _ = std::fs::remove_file(legacy);
        }
        Ok(())
    }

    /// Persist or clear SQLite delta reuse metadata inside the active
    /// generation commit transaction, and stamp/patch `resolver-state.sqlite`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn persist_delta_state_in_tx<R: ResolutionView + Sync>(
        tx: &Transaction<'_>,
        gen_id: u32,
        path_ids: &mut HashMap<String, u32>,
        resolution: &R,
        delta_state: Option<&DeltaGenerationPersist>,
        db_path: Option<&Path>,
        cold_resolver_state: Option<&TempResolverStateFile>,
        streamed_file_state: Option<&StreamedDeltaFileState>,
        deleted_paths: &[String],
    ) -> rusqlite::Result<()> {
        if !Self::all_delta_tables_present(tx)? {
            tx.execute_batch(crate::schema::DELTA_REUSE_TABLES)?;
        }

        let sidecar_path = db_path.and_then(resolver_state_sidecar_path);
        let Some(delta) = delta_state else {
            tx.execute("DELETE FROM delta_resolution_meta", [])?;
            tx.execute("DELETE FROM delta_file_state", [])?;
            tx.execute("DELETE FROM delta_bucket_deps", [])?;
            tx.execute("DELETE FROM delta_resolver_patches", [])?;
            tx.execute("DELETE FROM delta_patch_meta", [])?;
            tx.execute("DELETE FROM delta_patch_prior_payloads", [])?;
            tx.execute("DELETE FROM delta_seam_file_state", [])?;
            return Ok(());
        };
        let Some(sidecar_path) = sidecar_path else {
            tx.execute("DELETE FROM delta_resolution_meta", [])?;
            tx.execute("DELETE FROM delta_file_state", [])?;
            tx.execute("DELETE FROM delta_bucket_deps", [])?;
            tx.execute("DELETE FROM delta_resolver_patches", [])?;
            tx.execute("DELETE FROM delta_patch_meta", [])?;
            tx.execute("DELETE FROM delta_patch_prior_payloads", [])?;
            tx.execute("DELETE FROM delta_seam_file_state", [])?;
            return Ok(());
        };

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

        let wired_to_edges: Vec<WireResolvedEdge<'_>> = resolution
            .edges_iter()
            .filter(|e| e.edge_kind == EdgeKind::WiredTo)
            .map(WireResolvedEdge::from)
            .collect();
        let wired_to_blob = encode_zst_bincode(&wired_to_edges).map_err(refusal)?;
        drop(wired_to_edges);

        if let Some(temp_file) = cold_resolver_state {
            // Cold/full build: bind `delta_resolution_meta` to the staged
            // `resolver-state.sqlite` token and pack only the `deps_dict`
            // (with an empty seam slice) into `seam_state_blob`.
            let packed_deps_dict_only =
                pack_seam_and_deps_dict(&[], &deps_dict).map_err(refusal)?;
            let limits_json_with_token =
                attach_resolver_state_token(&delta.limits_json, temp_file.token())
                    .map_err(refusal)?;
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
                    limits_json_with_token.as_str(),
                    delta.usage_json.as_str(),
                    packed_deps_dict_only.as_slice(),
                    &[][..],
                    wired_to_blob.as_slice(),
                ],
            )?;
            tx.execute("DELETE FROM delta_resolver_patches", [])?;
            tx.execute("DELETE FROM delta_patch_meta", [])?;
            tx.execute("DELETE FROM delta_patch_prior_payloads", [])?;
            stamp_temp_resolver_state_generation(temp_file, gen_id).map_err(refusal)?;
        } else {
            // Incremental delta build: rotate the sidecar token, apply the
            // bounded `ResolverDeltaPatch` directly to `resolver-state.sqlite`,
            // and update `delta_resolution_meta` in place without touching
            // `seam_state_blob`.
            let existing_limits_json: String = tx
                .query_row(
                    "SELECT limits_json FROM delta_resolution_meta WHERE singleton = 1",
                    [],
                    |row| row.get(0),
                )
                .map_err(|e| {
                    refusal(format!(
                        "cannot apply delta resolver patch without existing delta_resolution_meta: {e}"
                    ))
                })?;
            let existing_record =
                parse_delta_limits_record(&existing_limits_json).map_err(refusal)?;
            let expected_token = existing_record.resolver_state_token.ok_or_else(|| {
                refusal("existing delta_resolution_meta missing resolver_state_token")
            })?;
            let new_token = if delta.resolver_delta_patch.is_some() {
                generate_resolver_state_token()
            } else {
                expected_token.clone()
            };
            let new_limits_json =
                attach_resolver_state_token(&delta.limits_json, &new_token).map_err(refusal)?;

            apply_indexed_resolver_patch(
                &sidecar_path,
                &expected_token,
                &new_token,
                gen_id,
                delta.resolver_delta_patch.as_ref(),
            )
            .map_err(refusal)?;

            let updated = tx.execute(
                "UPDATE delta_resolution_meta SET
                    generation_id = ?1,
                    extraction_schema_version = ?2,
                    resolution_reuse_epoch = ?3,
                    analyzer_version = ?4,
                    codec_version = ?5,
                    limits_json = ?6,
                    usage_json = ?7,
                    wired_to_edges_blob = ?8
                  WHERE singleton = 1",
                params![
                    i64::from(gen_id),
                    devmap_extract::cache::EXTRACTION_SCHEMA_VERSION,
                    RESOLUTION_REUSE_EPOCH,
                    devmap_extract::cache::ANALYZER_VERSION,
                    i64::from(devmap_resolve::resolver::bincodec::BINCODEC_FORMAT_VERSION),
                    new_limits_json.as_str(),
                    delta.usage_json.as_str(),
                    wired_to_blob.as_slice(),
                ],
            )?;
            if updated != 1 {
                return Err(refusal(
                    "delta_resolution_meta singleton row missing during delta update",
                ));
            }
            tx.execute("DELETE FROM delta_resolver_patches", [])?;
            tx.execute("DELETE FROM delta_patch_meta", [])?;
            tx.execute("DELETE FROM delta_patch_prior_payloads", [])?;
        }

        // Persist per-file seam state into `delta_seam_file_state`.
        if delta.full_replace_file_state {
            tx.execute("DELETE FROM delta_seam_file_state", [])?;
        } else if !deleted_paths.is_empty() {
            let mut del_seam_stmt = tx.prepare(
                "DELETE FROM delta_seam_file_state
                  WHERE file_id = (SELECT id FROM paths WHERE path = ?1)",
            )?;
            for path in deleted_paths {
                del_seam_stmt.execute(params![path])?;
            }
        }
        if !delta.seam_file_entries.is_empty() {
            let entries: Vec<(&String, &Option<FileSeamEntry>)> =
                delta.seam_file_entries.iter().collect();
            type EncodedSeamRow<'a> = (&'a str, Option<Vec<u8>>);
            let encoded_seams: Result<Vec<EncodedSeamRow<'_>>, String> = entries
                .par_iter()
                .map(|&(path, opt_entry)| {
                    let blob = match opt_entry {
                        Some(entry) => Some(encode_zst_bincode(entry)?),
                        None => None,
                    };
                    Ok((path.as_str(), blob))
                })
                .collect();
            let encoded_seams = encoded_seams.map_err(refusal)?;
            let mut upsert_seam = tx.prepare(
                "INSERT INTO delta_seam_file_state (file_id, seam_blob)
                 VALUES (?1, ?2)
                 ON CONFLICT(file_id) DO UPDATE SET seam_blob = excluded.seam_blob",
            )?;
            let mut delete_seam =
                tx.prepare("DELETE FROM delta_seam_file_state WHERE file_id = ?1")?;
            for (path, opt_blob) in encoded_seams {
                match opt_blob {
                    Some(blob) => {
                        let file_id = Self::ensure_path_id_cached(tx, path_ids, path)?;
                        upsert_seam.execute(params![file_id, blob.as_slice()])?;
                    }
                    None => {
                        if let Some(&file_id) = path_ids.get(path) {
                            delete_seam.execute(params![file_id])?;
                        } else if let Some(file_id) = tx
                            .query_row("SELECT id FROM paths WHERE path = ?1", params![path], |r| {
                                r.get::<_, u32>(0)
                            })
                            .optional()?
                        {
                            delete_seam.execute(params![file_id])?;
                        }
                    }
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

        if let Some(streamed) = streamed_file_state {
            let mut edges_by_file: std::collections::HashMap<
                &str,
                Vec<devmap_resolve::EdgeRef<'_>>,
            > = std::collections::HashMap::new();
            for edge in resolution.edges_iter() {
                if edge.edge_kind == EdgeKind::WiredTo {
                    continue;
                }
                edges_by_file
                    .entry(edge.source_file)
                    .or_default()
                    .push(edge);
            }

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

            type EncodedDeltaRow = (String, Vec<u8>, Vec<u8>, Vec<u8>);
            let mut pairs: Vec<(i64, u32)> = Vec::new();
            let mut sql_err: Option<rusqlite::Error> = None;
            let stream_res = streamed.for_each_chunk(|chunk| {
                let encoded: Result<Vec<EncodedDeltaRow>, String> = chunk
                    .into_par_iter()
                    .map(|(path, deps_blob, unresolved_blob)| {
                        let file_edges = edges_by_file
                            .get(path.as_str())
                            .map_or(&[][..], Vec::as_slice);
                        let owned_edges: Vec<ResolvedEdge> = file_edges
                            .iter()
                            .map(|e| ResolvedEdge {
                                source_file: e.source_file.to_string(),
                                target_file: e.target_file.to_string(),
                                source_symbol: e.source_symbol.to_string(),
                                target_symbol: e.target_symbol.to_string(),
                                edge_kind: e.edge_kind,
                                confidence: e.confidence,
                                resolution: e.resolution.map(|r| std::sync::Arc::new(r.clone())),
                                evidence: e.evidence,
                                details: e.details.map(str::to_string),
                                access_mode: e.access_mode,
                            })
                            .collect();
                        let edges_blob = encode_zst_bincode(&owned_edges)?;
                        Ok((path, deps_blob, edges_blob, unresolved_blob))
                    })
                    .collect();
                let encoded = encoded?;
                for (path, deps_blob, edges_blob, unresolved_blob) in encoded {
                    let file_id = match Self::ensure_path_id_cached(tx, path_ids, &path) {
                        Ok(id) => id,
                        Err(err) => {
                            sql_err = Some(err);
                            return Err("sqlite path_id error".to_string());
                        }
                    };
                    if let Err(err) = upsert_stmt.execute(params![
                        file_id,
                        i64::from(gen_id),
                        deps_blob.as_slice(),
                        edges_blob.as_slice(),
                        unresolved_blob.as_slice(),
                    ]) {
                        sql_err = Some(err);
                        return Err("sqlite upsert error".to_string());
                    }
                    for bucket in decode_deps_blob(&deps_blob, &deps_dict)? {
                        pairs.push((bucket as i64, file_id));
                    }
                }
                Ok(())
            });
            if let Some(err) = sql_err {
                return Err(err);
            }
            stream_res.map_err(refusal)?;
            pairs.sort_unstable();
            pairs.dedup();
            let mut ins_bucket_stmt =
                tx.prepare("INSERT INTO delta_bucket_deps (bucket_id, file_id) VALUES (?1, ?2)")?;
            for (bucket_id, file_id) in pairs {
                ins_bucket_stmt.execute(params![bucket_id, file_id])?;
            }
            return Ok(());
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
                        let deps_blob = encode_deps_blob(deps, &deps_dict_lookup)?;
                        let edge_indices = edges_by_file.get(path).map_or(&[][..], Vec::as_slice);
                        let file_edges: Vec<WireResolvedEdge<'_>> = edge_indices
                            .iter()
                            .map(|&idx| WireResolvedEdge::from(resolution.edge_at(idx)))
                            .collect();
                        let unres_indices =
                            unresolved_by_file.get(path).map_or(&[][..], Vec::as_slice);
                        let file_unresolved: Vec<WireUnresolvedReference<'_>> = unres_indices
                            .iter()
                            .map(|&idx| {
                                WireUnresolvedReference::from(resolution.unresolved_at(idx))
                            })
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
                        let deps_blob = encode_deps_blob(deps, &deps_dict_lookup)?;
                        let edge_indices = edges_by_file.get(path).map_or(&[][..], Vec::as_slice);
                        let file_edges: Vec<WireResolvedEdge<'_>> = edge_indices
                            .iter()
                            .map(|&idx| WireResolvedEdge::from(resolution.edge_at(idx)))
                            .collect();
                        let unres_indices =
                            unresolved_by_file.get(path).map_or(&[][..], Vec::as_slice);
                        let file_unresolved: Vec<WireUnresolvedReference<'_>> = unres_indices
                            .iter()
                            .map(|&idx| {
                                WireUnresolvedReference::from(resolution.unresolved_at(idx))
                            })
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
                        edges_blob.as_slice(),
                        unresolved_blob.as_slice(),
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
            .resolver_state_sidecar_path()
            .ok_or_else(|| "in-memory store has no resolver state sidecar".to_string())?;

        let (expected_token, expected_gen): (String, u32) = {
            let conn = lock_conn(&self.conn).map_err(|e| e.to_string())?;
            let Some((snapshot, latest_gen)) =
                Self::latest_snapshot(&conn).map_err(|e| e.to_string())?
            else {
                return Err("store has no committed generation".to_string());
            };
            if !Self::all_delta_tables_present(&snapshot).map_err(|e| e.to_string())? {
                return Err("delta reuse tables absent (pre-migration store)".to_string());
            }

            type DeltaMetaRow = (i64, String, String, String, i64, String, i64, Vec<u8>, i64);
            let row: Option<DeltaMetaRow> = snapshot
                .query_row(
                    "SELECT generation_id, extraction_schema_version, resolution_reuse_epoch,
                            analyzer_version, codec_version, limits_json,
                            length(resolver_snapshot_blob),
                            substr(seam_state_blob, 1, 16),
                            length(seam_state_blob)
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
                            row.get(7)?,
                            row.get(8)?,
                        ))
                    },
                )
                .optional()
                .map_err(|e| e.to_string())?;

            let Some((
                base_gen_id,
                ext_ver,
                epoch,
                analyzer_ver,
                codec_ver,
                limits_json,
                blob_len,
                seam_prefix,
                seam_total_len,
            )) = row
            else {
                return Err("no persisted SQLite delta metadata for latest generation".to_string());
            };

            if base_gen_id != i64::from(latest_gen) {
                return Err(format!(
                    "delta metadata bound to generation {base_gen_id}, expected {latest_gen}"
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
            if seam_prefix.starts_with(&SEAM_WITH_DEPS_DICT_MAGIC) {
                let total_len = usize::try_from(seam_total_len).unwrap_or(0);
                if seam_prefix.len() < 16 || total_len < 16 {
                    return Err("truncated seam_state_blob header".to_string());
                }
                let seam_len = u32::from_le_bytes(seam_prefix[8..12].try_into().unwrap()) as usize;
                if seam_len == 0 {
                    let dict_len =
                        u32::from_le_bytes(seam_prefix[12..16].try_into().unwrap()) as usize;
                    let expected_len = dict_len
                        .checked_mul(8)
                        .and_then(|b| b.checked_add(16))
                        .ok_or_else(|| "deps dictionary length overflow".to_string())?;
                    if total_len != expected_len {
                        return Err(format!(
                            "corrupt seam_state_blob deps dictionary length: expected {expected_len} bytes, found {total_len}"
                        ));
                    }
                } else {
                    let full_seam_blob: Vec<u8> = snapshot
                        .query_row(
                            "SELECT seam_state_blob FROM delta_resolution_meta WHERE singleton = 1",
                            [],
                            |row| row.get(0),
                        )
                        .map_err(|e| e.to_string())?;
                    let _ = unpack_seam_and_deps_dict(&full_seam_blob)?;
                }
            }
            let record = parse_delta_limits_record(&limits_json)?;
            if !limits_match_record(&record, limits) {
                return Err("resolution limits changed since last full resolve".to_string());
            }
            let expected_token = record.resolver_state_token.ok_or_else(|| {
                "delta metadata missing resolver_state_token (legacy snapshot format)".to_string()
            })?;
            if expected_token.is_empty() {
                return Err("delta metadata resolver_state_token is empty".to_string());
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
            if Self::relation_is_table(&snapshot, "digest_rows").map_err(|e| e.to_string())?
                && !Self::fts_watermark_matches(
                    &snapshot,
                    self.db_path.as_deref(),
                    latest_gen,
                    false,
                )
                .unwrap_or(false)
            {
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
                        "SELECT COUNT(*) FROM edge_ranges WHERE valid_to IS NULL",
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
                        "SELECT COUNT(*) FROM unresolved_ledger WHERE valid_to IS NULL",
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
            (expected_token, latest_gen)
        };

        verify_indexed_resolver_sidecar(&sidecar_path, &expected_token, expected_gen)?;
        Ok(())
    }

    /// Open a lazily loaded [`Resolver`] backed by the indexed
    /// `resolver-state.sqlite` sidecar bound to `delta_resolution_meta`.
    pub fn load_delta_resolver(
        &self,
        manifests: &devmap_extract::ProjectManifests,
    ) -> Result<Resolver, String> {
        let sidecar_path = self
            .resolver_state_sidecar_path()
            .ok_or_else(|| "in-memory store has no resolver state sidecar".to_string())?;

        let (expected_token, expected_gen): (String, u32) = {
            let conn = lock_conn(&self.conn).map_err(|e| e.to_string())?;
            let (gen_id, limits_json, blob_len): (i64, String, i64) = conn
                .query_row(
                    "SELECT generation_id, limits_json, length(resolver_snapshot_blob)
                       FROM delta_resolution_meta
                      WHERE singleton = 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .map_err(|e| format!("read delta resolver metadata from SQLite: {e}"))?;
            if blob_len != 0 {
                return Err(format!(
                    "delta_resolution_meta.resolver_snapshot_blob must be empty (found {blob_len} bytes)"
                ));
            }
            let record = parse_delta_limits_record(&limits_json)?;
            let token = record
                .resolver_state_token
                .ok_or_else(|| "delta metadata missing resolver_state_token".to_string())?;
            let gen_u32 = u32::try_from(gen_id)
                .map_err(|_| format!("invalid delta generation_id {gen_id}"))?;
            (token, gen_u32)
        };

        open_lazy_resolver(&sidecar_path, &expected_token, expected_gen, manifests)
    }

    /// Load lightweight [`ResolutionMetaSnapshot`] (`seam_state`, `usage`) from
    /// per-file `delta_seam_file_state` rows and resolve invalidated file paths
    /// Returns `true` if any path in `paths` currently has a persisted row in
    /// `delta_seam_file_state`.
    pub fn has_any_seam_state_for_paths(&self, paths: &BTreeSet<String>) -> Result<bool, String> {
        if paths.is_empty() {
            return Ok(false);
        }
        let conn = lock_conn(&self.conn).map_err(|e| e.to_string())?;
        if !Self::relation_is_table(&conn, "delta_seam_file_state").map_err(|e| e.to_string())? {
            return Ok(false);
        }
        let path_vec: Vec<&str> = paths.iter().map(String::as_str).collect();
        for chunk in path_vec.chunks(BUCKET_QUERY_CHUNK_SIZE) {
            let placeholders = (1..=chunk.len())
                .map(|idx| format!("?{idx}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT 1
                   FROM delta_seam_file_state s
                   JOIN paths p ON p.id = s.file_id
                  WHERE p.path IN ({placeholders})
                  LIMIT 1"
            );
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| format!("prepare delta_seam_file_state existence check: {e}"))?;
            let found: Option<i64> = stmt
                .query_row(params_from_iter(chunk.iter()), |row| row.get(0))
                .optional()
                .map_err(|e| format!("query delta_seam_file_state existence check: {e}"))?;
            if found.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Load [`ResolutionMetaSnapshot`] (seam state and budget usage) from
    /// SQLite's `delta_resolution_meta` and `delta_seam_file_state` tables,
    /// and compute the invalidated file set for `mutated_buckets` via targeted
    /// indexed queries against `delta_bucket_deps`, without scanning
    /// `delta_file_state.deps_blob` or decoding any monolithic `seam_state_blob`.
    pub fn load_delta_resolution_meta(
        &self,
        mutated_buckets: &BTreeSet<u64>,
        changed_or_deleted: &BTreeSet<String>,
    ) -> Result<(ResolutionMetaSnapshot, Vec<String>), String> {
        self.load_delta_resolution_meta_opts(mutated_buckets, changed_or_deleted, true)
    }

    /// Variant of [`Self::load_delta_resolution_meta`] that skips reading and
    /// decoding `delta_seam_file_state` when `load_seams` is `false`.
    pub fn load_delta_resolution_meta_opts(
        &self,
        mutated_buckets: &BTreeSet<u64>,
        changed_or_deleted: &BTreeSet<String>,
        load_seams: bool,
    ) -> Result<(ResolutionMetaSnapshot, Vec<String>), String> {
        type RawSeamRows = Vec<(String, Vec<u8>)>;
        let (usage_json, raw_seam_blobs, invalidated_paths): (String, RawSeamRows, Vec<String>) = {
            let conn = lock_conn(&self.conn).map_err(|e| e.to_string())?;
            let usage_json: String = conn
                .query_row(
                    "SELECT usage_json FROM delta_resolution_meta WHERE singleton = 1",
                    [],
                    |row| row.get(0),
                )
                .map_err(|e| format!("read delta resolution meta from SQLite: {e}"))?;

            let mut raw_seams = Vec::new();
            if load_seams {
                let mut seam_stmt = conn
                    .prepare(
                        "SELECT p.path, s.seam_blob
                           FROM delta_seam_file_state s
                           JOIN paths p ON p.id = s.file_id
                          ORDER BY p.path",
                    )
                    .map_err(|e| format!("prepare delta_seam_file_state query: {e}"))?;
                let seam_rows = seam_stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
                    })
                    .map_err(|e| format!("query delta_seam_file_state: {e}"))?;
                for row in seam_rows {
                    raw_seams.push(row.map_err(|e| e.to_string())?);
                }
            }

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
            (usage_json, raw_seams, invalidated.into_iter().collect())
        };

        let decoded_entries: Result<Vec<(String, FileSeamEntry)>, String> = raw_seam_blobs
            .into_par_iter()
            .map(|(path, blob)| Ok((path, decode_zst_bincode::<FileSeamEntry>(&blob)?)))
            .collect();
        let mut seam_state = SeamIndexState::default();
        for (path, entry) in decoded_entries? {
            seam_state.insert_file_entry(&path, entry);
        }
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

    /// Read the latest `wired_to_edges_blob`, preferring `delta_patch_meta`
    /// (populated by narrow patched builds and post-patch unmutated builds)
    /// and falling back to `delta_resolution_meta` when absent or on legacy
    /// stores without `delta_patch_meta`.
    fn read_latest_wired_to_edges_blob(conn: &rusqlite::Connection) -> Result<Vec<u8>, String> {
        let patch_wired_to: Option<Vec<u8>> =
            if Self::relation_is_table(conn, "delta_patch_meta").map_err(|e| e.to_string())? {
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
        match patch_wired_to {
            Some(blob) => Ok(blob),
            None => conn
                .query_row(
                    "SELECT wired_to_edges_blob FROM delta_resolution_meta WHERE singleton = 1",
                    [],
                    |row| row.get(0),
                )
                .map_err(|e| format!("read delta wired_to_edges_blob from SQLite: {e}")),
        }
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
            let wired_to_blob = Self::read_latest_wired_to_edges_blob(&conn)?;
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

        self.delta_file_state_rows_decoded
            .fetch_add(raw_rows.len() as u64, std::sync::atomic::Ordering::Relaxed);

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
            let wired_to_blob = Self::read_latest_wired_to_edges_blob(&conn)?;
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

    /// Load [`ResolutionEdgesSnapshot`] ONLY for `paths` (in deterministic
    /// `source_file` order) plus the previous generation's `WiredTo` edges
    /// from SQLite, without touching unaffected rows in `delta_file_state`.
    pub fn load_delta_resolution_edges_for_paths(
        &self,
        paths: &BTreeSet<String>,
    ) -> Result<(ResolutionEdgesSnapshot, Vec<ResolvedEdge>), String> {
        type RawEdgeBlobs = Vec<(String, Vec<u8>, Vec<u8>)>;
        let (wired_to_blob, mut raw_rows): (Vec<u8>, RawEdgeBlobs) = {
            let conn = lock_conn(&self.conn).map_err(|e| e.to_string())?;
            let wired_to_blob = Self::read_latest_wired_to_edges_blob(&conn)?;
            let mut raw = Vec::with_capacity(paths.len());
            if !paths.is_empty() {
                let path_vec: Vec<&str> = paths.iter().map(String::as_str).collect();
                const CHUNK_SIZE: usize = 500;
                for chunk in path_vec.chunks(CHUNK_SIZE) {
                    let placeholders = std::iter::repeat_n("?", chunk.len())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let sql = format!(
                        "SELECT p.path, d.edges_blob, d.unresolved_blob
                           FROM delta_file_state d
                           JOIN paths p ON p.id = d.file_id
                          WHERE p.path IN ({placeholders})"
                    );
                    let mut stmt = conn
                        .prepare(&sql)
                        .map_err(|e| format!("prepare scoped delta_file_state edges query: {e}"))?;
                    let rows = stmt
                        .query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, Vec<u8>>(1)?,
                                row.get::<_, Vec<u8>>(2)?,
                            ))
                        })
                        .map_err(|e| format!("query scoped delta_file_state edges: {e}"))?;
                    for row in rows {
                        raw.push(row.map_err(|e| e.to_string())?);
                    }
                }
            }
            (wired_to_blob, raw)
        };

        raw_rows.sort_by(|a, b| a.0.cmp(&b.0));
        self.delta_file_state_rows_decoded
            .fetch_add(raw_rows.len() as u64, std::sync::atomic::Ordering::Relaxed);

        let wired_to: Vec<ResolvedEdge> = decode_zst_bincode(&wired_to_blob)?;
        if raw_rows.is_empty() {
            return Ok((
                ResolutionEdgesSnapshot {
                    edges: Vec::new(),
                    unresolved: Vec::new(),
                },
                wired_to,
            ));
        }
        type DecodedFileEdges = (Vec<ResolvedEdge>, Vec<UnresolvedReference>);
        let decoded: Result<Vec<DecodedFileEdges>, String> = if raw_rows.len() == 1 {
            let (_, edges_blob, unresolved_blob) = raw_rows.into_iter().next().unwrap();
            let file_edges: Vec<ResolvedEdge> = decode_zst_bincode(&edges_blob)?;
            let file_unresolved: Vec<UnresolvedReference> = decode_zst_bincode(&unresolved_blob)?;
            Ok(vec![(file_edges, file_unresolved)])
        } else {
            raw_rows
                .into_par_iter()
                .map(|(_, edges_blob, unresolved_blob)| {
                    let file_edges: Vec<ResolvedEdge> = decode_zst_bincode(&edges_blob)?;
                    let file_unresolved: Vec<UnresolvedReference> =
                        decode_zst_bincode(&unresolved_blob)?;
                    Ok((file_edges, file_unresolved))
                })
                .collect()
        };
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

    /// Release as much non-essential SQLite page cache memory as possible.
    pub fn shrink_memory(&self) {
        if let Ok(conn) = lock_conn(&self.conn) {
            let _ = conn.execute_batch("PRAGMA shrink_memory;");
        }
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
