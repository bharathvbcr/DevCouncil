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
use std::path::{Path, PathBuf};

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
use devmap_extract::model::{EdgeKind, Extraction};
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
use sha2::{Digest, Sha256};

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
const DELTA_ZSTD_LEVEL: i32 = 1;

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
    /// Stage a local `resolver-snapshot.bin.zst` sidecar beside this store's
    /// SQLite file when `delta_state` carries a non-empty snapshot.
    pub(super) fn stage_delta_resolver_sidecar(
        &self,
        delta_state: Option<&DeltaGenerationPersist>,
    ) -> Result<Option<StagedResolverSidecar>, String> {
        let Some(delta) = delta_state else {
            return Ok(None);
        };
        if delta.resolver_snapshot_blob.is_empty() {
            return Ok(None);
        }
        let Some(sidecar_path) = self.resolver_snapshot_sidecar_path() else {
            return Ok(None);
        };
        StagedResolverSidecar::stage(sidecar_path, &delta.resolver_snapshot_blob).map(Some)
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
    pub(super) fn persist_delta_state_in_tx(
        tx: &Transaction<'_>,
        gen_id: u32,
        path_ids: &mut std::collections::HashMap<String, u32>,
        resolution: &ResolutionResult,
        delta_state: Option<&DeltaGenerationPersist>,
        resolver_snapshot_sha256: Option<&str>,
        deleted_paths: &[String],
    ) -> rusqlite::Result<()> {
        if !Self::relation_is_table(tx, "delta_resolution_meta")?
            || !Self::relation_is_table(tx, "delta_file_state")?
        {
            tx.execute_batch(crate::schema::DELTA_REUSE_TABLES)?;
        }

        let (Some(delta), Some(snapshot_sha256)) = (delta_state, resolver_snapshot_sha256) else {
            tx.execute("DELETE FROM delta_resolution_meta", [])?;
            tx.execute("DELETE FROM delta_file_state", [])?;
            return Ok(());
        };

        let limits_json_with_digest =
            attach_resolver_snapshot_sha256(&delta.limits_json, snapshot_sha256)
                .map_err(refusal)?;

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
            let lookup: std::collections::HashMap<u64, u32> = dict
                .iter()
                .enumerate()
                .filter_map(|(i, &b)| u32::try_from(i).ok().map(|idx| (b, idx)))
                .collect();
            (dict, lookup)
        };
        let packed_seam_blob =
            pack_seam_and_deps_dict(&delta.seam_state_blob, &deps_dict).map_err(refusal)?;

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
                limits_json_with_digest.as_str(),
                delta.usage_json.as_str(),
                packed_seam_blob.as_slice(),
                &[][..],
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

        // Group edges (excluding WiredTo) and unresolved references by source_file
        // only for the target files being written in this transaction.
        let mut edges_by_file: std::collections::HashMap<&str, Vec<&ResolvedEdge>> =
            std::collections::HashMap::with_capacity(delta.affected_file_deps.len());
        let mut unresolved_by_file: std::collections::HashMap<&str, Vec<&UnresolvedReference>> =
            std::collections::HashMap::with_capacity(delta.affected_file_deps.len());
        for path in delta.affected_file_deps.keys() {
            edges_by_file.insert(path.as_str(), Vec::new());
            unresolved_by_file.insert(path.as_str(), Vec::new());
        }
        for edge in &resolution.edges {
            if edge.edge_kind == EdgeKind::WiredTo {
                continue;
            }
            if let Some(bucket) = edges_by_file.get_mut(edge.source_file.as_str()) {
                bucket.push(edge);
            }
        }
        for unresolved in &resolution.unresolved {
            if let Some(bucket) = unresolved_by_file.get_mut(unresolved.source_file.as_str()) {
                bucket.push(unresolved);
            }
        }

        let work: Vec<(&str, &[u64])> = delta
            .affected_file_deps
            .iter()
            .map(|(path, deps)| (path.as_str(), deps.as_slice()))
            .collect();

        type EncodedFileRow<'a> = (&'a str, Vec<u8>, Vec<u8>, Vec<u8>);
        let encoded: Result<Vec<EncodedFileRow<'_>>, String> = work
            .into_par_iter()
            .map(|(path, deps)| {
                let deps_blob = encode_deps_blob(deps, &deps_dict_lookup)?;
                let file_edges = edges_by_file.get(path).map_or(&[][..], Vec::as_slice);
                let file_unresolved = unresolved_by_file.get(path).map_or(&[][..], Vec::as_slice);
                let edges_blob = encode_zst_bincode(&file_edges)?;
                let unresolved_blob = encode_zst_bincode(&file_unresolved)?;
                Ok((path, deps_blob, edges_blob, unresolved_blob))
            })
            .collect();
        let encoded = encoded.map_err(refusal)?;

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
        for (path, deps_blob, edges_blob, unresolved_blob) in encoded {
            let file_id = Self::ensure_path_id_cached(tx, path_ids, path)?;
            upsert_stmt.execute(params![
                file_id,
                i64::from(gen_id),
                deps_blob.as_slice(),
                edges_blob.as_slice(),
                unresolved_blob.as_slice(),
            ])?;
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
            if !Self::relation_is_table(&snapshot, "delta_resolution_meta")
                .map_err(|e| e.to_string())?
                || !Self::relation_is_table(&snapshot, "delta_file_state")
                    .map_err(|e| e.to_string())?
            {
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

            let Some((gen_id, ext_ver, epoch, analyzer_ver, codec_ver, limits_json, blob_len)) =
                row
            else {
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

    /// Load and digest-verify the persisted [`Resolver`] snapshot from the
    /// local `resolver-snapshot.bin.zst` sidecar bound to
    /// `delta_resolution_meta`.
    pub fn load_delta_resolver(
        &self,
        manifests: &devmap_extract::ProjectManifests,
    ) -> Result<Resolver, String> {
        let sidecar_path = self
            .resolver_snapshot_sidecar_path()
            .ok_or_else(|| "in-memory store has no resolver snapshot sidecar".to_string())?;

        let expected_sha256: String = {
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
            digest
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
        let resolver = {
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
        Ok(resolver)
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

        let (seam_slice, deps_dict) = unpack_seam_and_deps_dict(&seam_blob)?;
        let seam_state: devmap_resolve::resolver::SeamIndexState = decode_zst_bincode(seam_slice)?;
        let usage: ResolutionBudgetUsage = serde_json::from_str(&usage_json)
            .map_err(|e| format!("decode delta usage_json: {e}"))?;
        let mut file_index_deps = BTreeMap::new();
        for (path, deps_blob) in raw_deps {
            file_index_deps.insert(path, decode_deps_blob(&deps_blob, &deps_dict)?);
        }
        Ok(ResolutionMetaSnapshot {
            file_index_deps,
            seam_state,
            usage,
        })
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
            let wired_to_blob: Vec<u8> = conn
                .query_row(
                    "SELECT wired_to_edges_blob FROM delta_resolution_meta WHERE singleton = 1",
                    [],
                    |row| row.get(0),
                )
                .map_err(|e| format!("read delta wired_to_edges_blob from SQLite: {e}"))?;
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
