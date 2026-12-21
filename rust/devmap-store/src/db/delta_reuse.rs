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
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(feature = "parse")]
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
const DELTA_ZSTD_LEVEL: i32 = 1;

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
pub(crate) fn release_freed_heap_pages() {
    extern "C" {
        fn malloc_trim(pad: usize) -> i32;
    }
    unsafe {
        let _ = malloc_trim(0);
    }
}

#[cfg(all(feature = "parse", not(all(target_os = "linux", target_env = "gnu"))))]
pub(crate) fn release_freed_heap_pages() {}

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
    #[cfg(feature = "parse")]
    pub(crate) fn from_path(path: PathBuf) -> Self {
        Self { path }
    }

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
pub(crate) fn encode_deps_blob(deps: &[u64]) -> Vec<u8> {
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

/// Stream-compress a [`Resolver`] snapshot directly into a checksummed zstd
/// temporary file in `std::env::temp_dir()` so the ~58 MiB compressed blob does
/// not remain resident in heap memory across Stage 3/4.
#[cfg(feature = "parse")]
pub fn encode_resolver_snapshot_zst_to_temp_file(
    resolver: &Resolver,
) -> Result<TempBlobFile, String> {
    use std::io::Write;
    let path = unique_temp_path("devmap-resolver-snapshot", "bin.zst.tmp");
    let write_res = (|| -> Result<(), String> {
        let file = std::fs::File::create(&path)
            .map_err(|e| format!("create resolver snapshot temp {}: {e}", path.display()))?;
        let buf = std::io::BufWriter::with_capacity(64 * 1024, file);
        let mut encoder = zstd::stream::Encoder::new(buf, DELTA_ZSTD_LEVEL)
            .map_err(|e| format!("zstd encoder init failed: {e}"))?;
        encoder
            .include_checksum(true)
            .map_err(|e| format!("zstd checksum enable failed: {e}"))?;
        resolver.write_snapshot(&mut encoder)?;
        let mut buf = encoder
            .finish()
            .map_err(|e| format!("zstd encoder finish failed: {e}"))?;
        buf.flush()
            .map_err(|e| format!("flush resolver snapshot temp {}: {e}", path.display()))?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&path);
        return Err(err);
    }
    Ok(TempBlobFile::from_path(path))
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
    #[allow(clippy::too_many_arguments)]
    pub(super) fn persist_delta_state_in_tx(
        tx: &Transaction<'_>,
        gen_id: u32,
        path_ids: &mut std::collections::HashMap<String, u32>,
        resolution: &ResolutionResult,
        delta_state: Option<&DeltaGenerationPersist>,
        resolver_snapshot_file: Option<&TempBlobFile>,
        streamed_file_state: Option<&StreamedDeltaFileState>,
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
        drop(wired_to_edges);

        let resolver_snapshot_owned: Option<Vec<u8>> =
            if let Some(temp_file) = resolver_snapshot_file {
                Some(temp_file.read_all().map_err(refusal)?)
            } else {
                None
            };
        let resolver_snapshot_slice: &[u8] = resolver_snapshot_owned
            .as_deref()
            .unwrap_or(delta.resolver_snapshot_blob.as_slice());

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
                resolver_snapshot_slice,
                wired_to_blob.as_slice(),
            ],
        )?;
        // Free the ~58 MiB resolver snapshot buffer and wired_to blob immediately
        // after binding them to SQLite.
        drop(resolver_snapshot_owned);
        drop(wired_to_blob);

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

        if let Some(streamed) = streamed_file_state {
            let mut edges_by_file: std::collections::HashMap<&str, Vec<&ResolvedEdge>> =
                std::collections::HashMap::new();
            for edge in &resolution.edges {
                if edge.edge_kind == EdgeKind::WiredTo {
                    continue;
                }
                edges_by_file
                    .entry(edge.source_file.as_str())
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
            let mut sql_err: Option<rusqlite::Error> = None;
            let stream_res = streamed.for_each_chunk(|chunk| {
                let encoded: Result<Vec<EncodedDeltaRow>, String> = chunk
                    .into_par_iter()
                    .map(|(path, deps_blob, unresolved_blob)| {
                        let file_edges = edges_by_file
                            .get(path.as_str())
                            .map_or(&[][..], Vec::as_slice);
                        let edges_blob = encode_zst_bincode(&file_edges)?;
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
                }
                Ok(())
            });
            if let Some(err) = sql_err {
                return Err(err);
            }
            stream_res.map_err(refusal)?;
            return Ok(());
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
                let deps_blob = encode_deps_blob(deps);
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
        let mut file_index_deps = BTreeMap::new();
        for (path, deps_blob) in raw_deps {
            file_index_deps.insert(path, decode_deps_blob(&deps_blob)?);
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
