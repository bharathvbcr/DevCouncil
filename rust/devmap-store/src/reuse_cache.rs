//! Shared generation-bound delta sidecars and opt-in LSP reuse cache for both
//! `devmap-cli` and `devmap-serve`.
//!
//! Incremental builds persist only the two resolver-specific sidecars
//! (`resolver-index.bin.zst` and `resolution-meta.bin.zst`) plus metadata
//! (`budget.json`, `sidecar-stamp.json`, `generation.json`) under
//! `<state_dir>/resolution-delta-<epoch>-ext<schema>-zst1/`. Prior edges,
//! unresolved references, and slim analysis extractions are reconstructed
//! directly from SQLite (`edge_rows`, `unresolved_rows`, `unresolved_texts`,
//! `file_payloads`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use devmap_analyze::AnalysisStatus;
use devmap_extract::model::Extraction;
use devmap_resolve::lsp::{
    compute_file_site_keys, resolve_server_binary, LspFileEnrichment, LspSiteKey, LSP_SERVERS,
};
use devmap_resolve::resolver::{
    ResolutionBudgetUsage, ResolutionMetaSnapshot, ResolveReuse, ReuseBudgetReceipt,
    ReusedFileResolution, RESOLUTION_REUSE_EPOCH,
};
use devmap_resolve::{LimitPolicy, ResolutionLimits, ResolutionResult, ResolvedEdge, Resolver};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::Store;

const REUSE_BLOB_MAX_BYTES: u64 = 32 * 1024 * 1024;

/// A reuse blob's file name: its JSON in a checksummed zstd frame.
const REUSE_BLOB_SUFFIX: &str = ".json.zst";

/// Sidecar file names persisted inside [`delta_reuse_dir`] and bound atomically
/// to the latest generation via `generation.json`.
pub const RESOLVER_INDEX_SIDECAR: &str = "resolver-index.bin.zst";
pub const RESOLUTION_META_SIDECAR: &str = "resolution-meta.bin.zst";
pub const BUDGET_RECEIPT_FILE: &str = "budget.json";
pub const SIDECAR_STAMP_FILE: &str = "sidecar-stamp.json";
/// Legacy files inside [`delta_reuse_dir`] retired in favor of SQLite reads;
/// pruned automatically on build commit.
const OBSOLETE_DELTA_SIDECARS: &[&str] = &[
    "resolution-state.bin.zst",
    "analysis-extractions.bin.zst",
    "blobs-fingerprint.json",
];
/// Fast zstd compression level for generation-bound delta sidecars.
const SIDECAR_ZSTD_LEVEL: i32 = 1;

fn delta_reuse_dir_name() -> String {
    format!(
        "resolution-delta-{RESOLUTION_REUSE_EPOCH}-ext{}-zst1",
        devmap_extract::cache::EXTRACTION_SCHEMA_VERSION
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeltaSidecarStamp {
    extraction_schema_version: String,
    resolution_reuse_epoch: String,
    analyzer_version: String,
    codec_version: u32,
    binary_identity: String,
    live_edge_count: i64,
    live_edge_id_sum: i64,
    live_unresolved_count: i64,
    live_unresolved_id_sum: i64,
}

fn current_binary_identity() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("resolve current_exe: {e}"))?;
    let canonical = exe.canonicalize().unwrap_or(exe);
    let meta = std::fs::metadata(&canonical)
        .map_err(|e| format!("stat current_exe {}: {e}", canonical.display()))?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    #[cfg(unix)]
    let (ino, ctime_ns) = {
        use std::os::unix::fs::MetadataExt;
        (meta.ino(), meta.ctime_nsec())
    };
    #[cfg(not(unix))]
    let (ino, ctime_ns) = (0u64, 0i64);
    Ok(format!("{}:{}:{}:{}", meta.len(), mtime_ns, ino, ctime_ns))
}

fn current_delta_sidecar_stamp(store: &Store) -> Result<DeltaSidecarStamp, String> {
    let (live_edge_count, live_edge_id_sum, live_unresolved_count, live_unresolved_id_sum) = store
        .live_resolution_integrity_stamp()
        .map_err(|e| format!("read live resolution integrity stamp: {e}"))?;
    Ok(DeltaSidecarStamp {
        extraction_schema_version: devmap_extract::cache::EXTRACTION_SCHEMA_VERSION.to_string(),
        resolution_reuse_epoch: RESOLUTION_REUSE_EPOCH.to_string(),
        analyzer_version: devmap_extract::cache::ANALYZER_VERSION.to_string(),
        codec_version: devmap_resolve::resolver::bincodec::BINCODEC_FORMAT_VERSION,
        binary_identity: current_binary_identity()?,
        live_edge_count,
        live_edge_id_sum,
        live_unresolved_count,
        live_unresolved_id_sum,
    })
}

/// Directory storing the generation-bound delta sidecars (`resolver-index.bin.zst`
/// and `resolution-meta.bin.zst`) plus metadata (`budget.json`, `sidecar-stamp.json`,
/// `generation.json`).
pub fn delta_reuse_dir(repo: &Path) -> PathBuf {
    devmap_extract::paths::state_dir(repo).join(delta_reuse_dir_name())
}

/// Stream-compress directly into a temp file in `target`'s parent directory
/// using checksummed zstd level 1, then atomically rename into place.
fn write_sidecar_zst_atomic<F>(target: &Path, write_fn: F) -> Result<(), String>
where
    F: FnOnce(
        &mut zstd::stream::Encoder<'_, std::io::BufWriter<std::fs::File>>,
    ) -> Result<(), String>,
{
    let parent = target
        .parent()
        .ok_or_else(|| format!("sidecar path {} has no parent", target.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
    let tmp_name = format!(
        ".{}.tmp.{}",
        target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("sidecar"),
        std::process::id()
    );
    let tmp_path = parent.join(tmp_name);
    let result = (|| -> Result<(), String> {
        let file = std::fs::File::create(&tmp_path)
            .map_err(|e| format!("create {}: {e}", tmp_path.display()))?;
        let buf = std::io::BufWriter::with_capacity(64 * 1024, file);
        let mut encoder = zstd::stream::Encoder::new(buf, SIDECAR_ZSTD_LEVEL)
            .map_err(|e| format!("zstd encoder init failed: {e}"))?;
        encoder
            .include_checksum(true)
            .map_err(|e| format!("zstd checksum enable failed: {e}"))?;
        write_fn(&mut encoder)?;
        let mut buf = encoder
            .finish()
            .map_err(|e| format!("zstd encoder finish failed: {e}"))?;
        std::io::Write::flush(&mut buf)
            .map_err(|e| format!("flush {}: {e}", tmp_path.display()))?;
        Ok(())
    })();
    if let Err(err) = result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    std::fs::rename(&tmp_path, target).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        format!("rename {} -> {}: {e}", tmp_path.display(), target.display())
    })
}

/// Open a streaming zstd decoder over `path` with zero full-file intermediate buffers.
fn open_sidecar_zst_reader(
    path: &Path,
) -> Result<zstd::stream::Decoder<'static, std::io::BufReader<std::fs::File>>, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    zstd::stream::Decoder::new(file)
        .map_err(|e| format!("zstd decoder init for {}: {e}", path.display()))
}

/// Check whether the persisted 2-file delta sidecars (`resolver-index.bin.zst`,
/// `resolution-meta.bin.zst`) are present, bound to `store`'s latest
/// generation, stamped for the current binary/schema, and compatible with `limits`.
pub fn check_delta_sidecars_eligible(
    repo: &Path,
    store: &Store,
    limits: &ResolutionLimits,
) -> Result<(), String> {
    if !store
        .latest_generation_payload_is_current()
        .map_err(|e| e.to_string())?
    {
        return Err(
            "stored generation extraction schema or grammar identity is not current".to_string(),
        );
    }
    if store
        .latest_analysis_status()
        .map_err(|e| e.to_string())?
        .is_some_and(|status| {
            previous_resolution_was_capped(&status) || previous_resolution_disabled_rung(&status)
        })
    {
        return Err("previous generation was capped or degraded".to_string());
    }
    let delta_dir = delta_reuse_dir(repo);
    check_reuse_binding(&delta_dir, store)?;
    let expected_stamp = current_delta_sidecar_stamp(store)?;
    let stamp_bytes = std::fs::read(delta_dir.join(SIDECAR_STAMP_FILE))
        .map_err(|e| format!("{SIDECAR_STAMP_FILE} unreadable: {e}"))?;
    let saved_stamp: DeltaSidecarStamp = serde_json::from_slice(&stamp_bytes)
        .map_err(|e| format!("{SIDECAR_STAMP_FILE} malformed: {e}"))?;
    if saved_stamp != expected_stamp {
        return Err(format!(
            "delta sidecar stamp mismatch (schema/epoch/analyzer/codec/binary changed): saved={saved_stamp:?}, expected={expected_stamp:?}"
        ));
    }
    let receipt_bytes = std::fs::read(delta_dir.join(BUDGET_RECEIPT_FILE))
        .map_err(|e| format!("{BUDGET_RECEIPT_FILE} unreadable: {e}"))?;
    let receipt: ReuseBudgetReceipt = serde_json::from_slice(&receipt_bytes)
        .map_err(|e| format!("{BUDGET_RECEIPT_FILE} malformed: {e}"))?;
    if !limits_match(&receipt, limits) {
        return Err("resolution limits changed since last full resolve".to_string());
    }
    for name in [RESOLVER_INDEX_SIDECAR, RESOLUTION_META_SIDECAR] {
        if !delta_dir.join(name).is_file() {
            return Err(format!("missing sidecar {name}"));
        }
    }
    Ok(())
}

/// Stream-load and verify the persisted [`Resolver`] snapshot from `delta_reuse_dir(repo)`.
pub fn load_resolver_snapshot(
    repo: &Path,
    manifests: &devmap_extract::ProjectManifests,
) -> Result<Resolver, String> {
    let path = delta_reuse_dir(repo).join(RESOLVER_INDEX_SIDECAR);
    let decoder = open_sidecar_zst_reader(&path)?;
    Resolver::read_snapshot(decoder, manifests)
}

/// Stream-persist the [`Resolver`] snapshot atomically into `delta_reuse_dir(repo)`.
pub fn persist_resolver_snapshot(repo: &Path, resolver: &Resolver) -> Result<(), String> {
    let target = delta_reuse_dir(repo).join(RESOLVER_INDEX_SIDECAR);
    write_sidecar_zst_atomic(&target, |enc| resolver.write_snapshot(enc))
}

/// Stream-load the lightweight [`ResolutionMetaSnapshot`] from `delta_reuse_dir(repo)`.
pub fn load_resolution_meta_snapshot(repo: &Path) -> Result<ResolutionMetaSnapshot, String> {
    let path = delta_reuse_dir(repo).join(RESOLUTION_META_SIDECAR);
    let decoder = open_sidecar_zst_reader(&path)?;
    ResolutionMetaSnapshot::read_from(decoder)
}

/// Stream-persist [`ResolutionMetaSnapshot`] from borrowed slices into `delta_reuse_dir(repo)`.
pub fn persist_resolution_meta_snapshot_borrowed(
    repo: &Path,
    extractions: &[Extraction],
    file_index_deps: &BTreeMap<String, Vec<u64>>,
    usage: ResolutionBudgetUsage,
) -> Result<(), String> {
    let target = delta_reuse_dir(repo).join(RESOLUTION_META_SIDECAR);
    write_sidecar_zst_atomic(&target, |enc| {
        ResolutionMetaSnapshot::write_borrowed(enc, extractions, file_index_deps, usage)
    })
}

/// Stream-persist [`ResolutionMetaSnapshot`] into `delta_reuse_dir(repo)`.
pub fn persist_resolution_meta_snapshot(
    repo: &Path,
    meta: &ResolutionMetaSnapshot,
) -> Result<(), String> {
    let target = delta_reuse_dir(repo).join(RESOLUTION_META_SIDECAR);
    write_sidecar_zst_atomic(&target, |enc| meta.write_to(enc))
}

/// Bind `delta_reuse_dir(repo)` to `generation_id`, write `sidecar-stamp.json`
/// (and `budget.json` when `write_budget_receipt` is true), and prune legacy
/// `resolution-reuse-*` directories, older `resolution-delta-*` epochs, and
/// obsolete delta sidecar files.
pub fn finalize_delta_sidecars(
    repo: &Path,
    store: &Store,
    generation_id: u32,
    limits: &ResolutionLimits,
    usage: ResolutionBudgetUsage,
    write_budget_receipt: bool,
) -> Result<(), String> {
    let delta_dir = delta_reuse_dir(repo);
    std::fs::create_dir_all(&delta_dir)
        .map_err(|e| format!("could not create {}: {e}", delta_dir.display()))?;
    if write_budget_receipt {
        let receipt = ReuseBudgetReceipt {
            candidate_visits: limits.candidate_visits,
            retained_candidate_bytes: limits.retained_candidate_bytes,
            ambiguity_evidence_bytes: limits.ambiguity_evidence_bytes,
            degraded_candidates: limits.degraded_candidates,
            refuse: matches!(limits.on_exceed, LimitPolicy::Refuse),
            usage,
        };
        let bytes = serde_json::to_vec(&receipt)
            .map_err(|e| format!("encode {BUDGET_RECEIPT_FILE}: {e}"))?;
        write_atomic(&delta_dir.join(BUDGET_RECEIPT_FILE), &bytes)
            .map_err(|e| format!("write {BUDGET_RECEIPT_FILE}: {e}"))?;
    }
    let stamp = current_delta_sidecar_stamp(store)?;
    let stamp_bytes =
        serde_json::to_vec(&stamp).map_err(|e| format!("encode {SIDECAR_STAMP_FILE}: {e}"))?;
    write_atomic(&delta_dir.join(SIDECAR_STAMP_FILE), &stamp_bytes)
        .map_err(|e| format!("write {SIDECAR_STAMP_FILE}: {e}"))?;
    bind_reuse_cache(&delta_dir, store, generation_id)?;
    remove_old_reuse_epochs(repo).map_err(|error| {
        format!(
            "the current delta sidecars were written, but legacy reuse state could not be removed: {error}"
        )
    })
}

/// File-scoped cached LSP enrichment for one unchanged source file.
///
/// Keyed by `(file_path, content_hash, server_binary, server_version,
/// binary_sha256, index_deps, target_file_hashes)` so any edit to the file,
/// any cross-file resolver index bucket the file queried, any target file named
/// by its cached LSP edges, or any change to the installed language server
/// binary invalidates the blob and forces a fresh syntax + LSP pass for that
/// file.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LspFileReuseBlob {
    pub file_path: String,
    pub content_hash: u64,
    pub server_binary: String,
    pub server_version: String,
    pub binary_sha256: String,
    pub index_deps: Vec<(u64, u64)>,
    pub target_file_hashes: BTreeMap<String, u64>,
    pub edges: Vec<ResolvedEdge>,
    pub resolved_site_keys: Vec<LspSiteKey>,
}

/// Counts of cached LSP edges and sites re-applied during an incremental
/// `--lsp` build or daemon drain.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LspReuseApplied {
    pub files_reused: usize,
    pub edges_reused: usize,
    pub sites_reused: usize,
}

pub fn lsp_reuse_dir(repo: &Path) -> PathBuf {
    devmap_extract::paths::state_dir(repo).join(lsp_reuse_dir_name())
}

fn lsp_reuse_dir_name() -> String {
    format!("lsp-reuse-{RESOLUTION_REUSE_EPOCH}-zst1")
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

fn sha256_file(path: &Path) -> Result<String, String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)
        .map_err(|error| format!("could not open {}: {error}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buf)
            .map_err(|error| format!("could not read {}: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn reuse_blob_stem(file_path: &str) -> String {
    sha256_hex(file_path.as_bytes())
}

fn reuse_blob_path(dir: &Path, file_path: &str) -> PathBuf {
    dir.join(format!("{}{REUSE_BLOB_SUFFIX}", reuse_blob_stem(file_path)))
}

/// Which generation row the blobs in a reuse directory were resolved for, as
/// `(generation_id, created_at)`. The blobs are keyed by content hash alone, so
/// nothing else says that the resolutions they hold still describe the store's
/// latest generation: another writer may have committed a generation since, and
/// a blob for a file that did not change then is stale whenever that generation
/// added or removed a definition the file mentions.
///
/// The pair names a row, not a path. A store seeded from a donor carries the
/// donor's row, so a donor's binding stays valid in the copy (and in a copy of
/// the reuse directory), while a replaced store (another `created_at` under a
/// recycled id) is refused.
pub fn reuse_binding_path(dir: &Path) -> PathBuf {
    dir.join(crate::seed::REUSE_BINDING_FILE)
}

/// Remove the reuse cache bindings so the next build resolves every file cleanly.
pub fn unbind_reuse_cache(repo: &Path) -> std::io::Result<()> {
    for dir in [delta_reuse_dir(repo), lsp_reuse_dir(repo)] {
        let binding = reuse_binding_path(&dir);
        match std::fs::remove_file(&binding) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn limits_match(receipt: &ReuseBudgetReceipt, limits: &ResolutionLimits) -> bool {
    receipt.candidate_visits == limits.candidate_visits
        && receipt.retained_candidate_bytes == limits.retained_candidate_bytes
        && receipt.ambiguity_evidence_bytes == limits.ambiguity_evidence_bytes
        && receipt.degraded_candidates == limits.degraded_candidates
        && receipt.refuse == matches!(limits.on_exceed, LimitPolicy::Refuse)
}

fn previous_resolution_was_capped(status: &AnalysisStatus) -> bool {
    match status {
        AnalysisStatus::Partial { reason } => reason.contains("resolution was capped by a budget"),
        _ => false,
    }
}

pub fn previous_resolution_disabled_rung(status: &AnalysisStatus) -> bool {
    match status {
        AnalysisStatus::Partial { reason } => reason.contains("DEVMAP_DISABLE_RUNG"),
        _ => false,
    }
}

/// Load cached file-scoped LSP enrichment blobs for unchanged files without
/// relying on legacy `resolution-reuse-*` blobs.
#[allow(clippy::too_many_arguments)]
pub fn load_lsp_reuse_blobs(
    repo: &Path,
    store: &Store,
    resolver: &Resolver,
    extractions: &[Extraction],
    change_state: Option<&ChangedFileState>,
    full: bool,
    lsp_path_override: Option<&std::ffi::OsStr>,
    disabled_rung: bool,
) -> anyhow::Result<BTreeMap<String, LspFileReuseBlob>> {
    let mut lsp_files = BTreeMap::new();
    let Some(state) = change_state.filter(|state| state.can_reuse && !full) else {
        return Ok(lsp_files);
    };
    if disabled_rung {
        return Ok(lsp_files);
    }
    if store.latest_analysis_status()?.is_some_and(|status| {
        previous_resolution_was_capped(&status) || previous_resolution_disabled_rung(&status)
    }) {
        return Ok(lsp_files);
    }
    let lsp_dir = lsp_reuse_dir(repo);
    if check_reuse_binding(&lsp_dir, store).is_err() {
        return Ok(lsp_files);
    }
    let extraction_hashes: BTreeMap<&str, u64> = extractions
        .iter()
        .map(|ext| (ext.file_path.as_str(), ext.content_hash))
        .collect();
    let env_path = lsp_path_override
        .is_none()
        .then(|| std::env::var_os("PATH"))
        .flatten();
    let path_var = lsp_path_override.or(env_path.as_deref());
    let mut server_identity_cache: BTreeMap<&'static str, Option<(String, String)>> =
        BTreeMap::new();

    for extraction in extractions {
        let file_path = extraction.file_path.as_str();
        if state.changed.contains(file_path) {
            continue;
        }
        let Some(spec) = LSP_SERVERS
            .iter()
            .copied()
            .find(|spec| spec.covers_path(file_path))
        else {
            continue;
        };
        let server_identity = server_identity_cache
            .entry(spec.binary)
            .or_insert_with(|| {
                let (effective, resolved) = resolve_server_binary(spec, path_var, repo).ok()?;
                let hash = sha256_file(resolved.path()).ok()?;
                Some((effective.binary.to_string(), hash))
            })
            .as_ref();
        let Some((effective_binary, binary_sha256)) = server_identity else {
            continue;
        };
        if let Ok(blob) = read_lsp_reuse_blob(&lsp_dir, file_path, extraction.content_hash) {
            if blob.file_path == file_path
                && blob.server_binary == *effective_binary
                && blob.binary_sha256 == *binary_sha256
                && resolver.dependencies_match(&blob.index_deps)
                && blob
                    .target_file_hashes
                    .iter()
                    .all(|(target, hash)| extraction_hashes.get(target.as_str()) == Some(hash))
            {
                lsp_files.insert(file_path.to_string(), blob);
            }
        }
    }
    Ok(lsp_files)
}

/// `Ok` only when the binding is present, readable, and names the store's
/// latest generation row. Every other state is an `Err` carrying the reason:
/// the cache is then not read at all.
pub fn check_reuse_binding(dir: &Path, store: &Store) -> Result<(), String> {
    let path = reuse_binding_path(dir);
    let bytes = std::fs::read(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    if bytes.len() as u64 > REUSE_BLOB_MAX_BYTES {
        return Err(format!(
            "{} is over the {REUSE_BLOB_MAX_BYTES} byte cap",
            path.display()
        ));
    }
    let value: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("{} is not a binding: {error}", path.display()))?;
    let bound_generation = value["generation_id"]
        .as_u64()
        .ok_or_else(|| format!("{} names no generation", path.display()))?;
    // Compared as bits: a decimal float read back through serde_json can land
    // one ULP away from the value written, which would refuse a valid binding.
    let bound_bits = value["created_at_bits"]
        .as_u64()
        .ok_or_else(|| format!("{} names no creation time", path.display()))?;
    let latest = store
        .latest_generation_identity()
        .map_err(|error| format!("could not read the latest generation: {error}"))?;
    match latest {
        Some((id, created))
            if u64::from(id) == bound_generation && created.to_bits() == bound_bits =>
        {
            Ok(())
        }
        Some((id, created)) => Err(format!(
            "written for generation {bound_generation} created at {} (bits {bound_bits:#x}), the store is at generation {id} created at {created} (bits {:#x})",
            f64::from_bits(bound_bits),
            created.to_bits()
        )),
        None => Err(format!(
            "written for generation {bound_generation}, the store has none"
        )),
    }
}

/// Bind the directory to `generation_id`, but only while that is still the
/// store's latest generation. A writer that committed after this build's own
/// commit leaves the sidecars describing a generation that is no longer latest,
/// so the binding is removed rather than written and the reason is returned: a
/// missing binding is a refusal to reuse, never a pass.
pub fn bind_reuse_cache(dir: &Path, store: &Store, generation_id: u32) -> Result<(), String> {
    let path = reuse_binding_path(dir);
    let latest = store
        .latest_generation_identity()
        .map_err(|error| format!("could not read the latest generation: {error}"));
    let withdrawn = match latest {
        Ok(Some((id, created_at))) if id == generation_id => {
            let obj = serde_json::json!({
                "generation_id": id,
                "created_at_bits": created_at.to_bits(),
                // Human-readable only; never compared.
                "created_at": created_at,
            });
            let bytes = serde_json::to_vec(&obj)
                .map_err(|error| format!("could not encode the binding: {error}"))?;
            return write_atomic(&path, &bytes)
                .map_err(|error| format!("could not write the binding: {error}"));
        }
        Ok(Some((id, _))) => format!(
            "the store is at generation {id}, not this build's generation {generation_id}, so the reuse cache is left unbound"
        ),
        Ok(None) => "the store has no generation, so the reuse cache is left unbound".to_string(),
        Err(error) => format!("{error}, so the reuse cache is left unbound"),
    };
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "{withdrawn}; the stale binding could not be removed: {error}"
            ))
        }
    }
    Err(withdrawn)
}

fn read_lsp_reuse_blob(
    dir: &Path,
    file_path: &str,
    content_hash: u64,
) -> Result<LspFileReuseBlob, String> {
    let path = reuse_blob_path(dir, file_path);
    let meta = std::fs::metadata(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a file", path.display()));
    }
    if meta.len() > REUSE_BLOB_MAX_BYTES {
        return Err(format!(
            "{} is {} bytes, over the {} byte cap",
            path.display(),
            meta.len(),
            REUSE_BLOB_MAX_BYTES
        ));
    }
    let bytes = std::fs::read(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    if bytes.len() as u64 > REUSE_BLOB_MAX_BYTES {
        return Err(format!(
            "{} is {} bytes, over the {} byte cap",
            path.display(),
            bytes.len(),
            REUSE_BLOB_MAX_BYTES
        ));
    }
    let json = crate::inflate_json_frame(&bytes, &path.display().to_string())?;
    if json.len() as u64 > REUSE_BLOB_MAX_BYTES {
        return Err(format!(
            "{} decompresses to {} bytes, over the {} byte cap",
            path.display(),
            json.len(),
            REUSE_BLOB_MAX_BYTES
        ));
    }
    let parsed: LspFileReuseBlob =
        serde_json::from_str(&json).map_err(|error| format!("{}: {error}", path.display()))?;
    if parsed.content_hash != content_hash {
        return Err(format!(
            "{} content hash {:x} does not match the file {:x}",
            path.display(),
            parsed.content_hash,
            content_hash
        ));
    }
    Ok(parsed)
}

/// Apply cached file-scoped LSP edges to `resolution` and remove the
/// corresponding resolved sites from `resolution.unresolved`.
pub fn apply_reused_lsp_blobs(
    resolution: &mut ResolutionResult,
    reused_lsp: &BTreeMap<String, LspFileReuseBlob>,
) -> LspReuseApplied {
    if reused_lsp.is_empty() {
        return LspReuseApplied::default();
    }
    let mut resolved_keys: BTreeMap<&str, BTreeSet<&LspSiteKey>> = BTreeMap::new();
    let mut edges_reused = 0usize;
    for (file_path, blob) in reused_lsp {
        if !blob.resolved_site_keys.is_empty() {
            resolved_keys.insert(file_path.as_str(), blob.resolved_site_keys.iter().collect());
        }
        edges_reused += blob.edges.len();
        resolution.edges.extend(blob.edges.iter().cloned());
    }
    let mut sites_reused = 0usize;
    if !resolved_keys.is_empty() {
        let site_keys = compute_file_site_keys(&resolution.unresolved);
        let mut keep = Vec::with_capacity(resolution.unresolved.len());
        for (site, key) in resolution.unresolved.drain(..).zip(site_keys) {
            let matched = resolved_keys
                .get(site.source_file.as_str())
                .is_some_and(|keys| keys.contains(&key));
            if matched {
                sites_reused += 1;
            } else {
                keep.push(site);
            }
        }
        resolution.unresolved = keep;
    }
    LspReuseApplied {
        files_reused: reused_lsp.len(),
        edges_reused,
        sites_reused,
    }
}

/// Persist freshly computed per-file LSP enrichment blobs, bind `lsp_reuse_dir`
/// to `generation_id`, and prune blobs for removed files.
pub fn persist_lsp_reuse(
    repo: &Path,
    store: &Store,
    generation_id: u32,
    extractions: &[Extraction],
    produced: &BTreeMap<String, ReusedFileResolution>,
    file_enrichments: &BTreeMap<String, LspFileEnrichment>,
) -> Result<(), String> {
    let dir = lsp_reuse_dir(repo);
    if file_enrichments.is_empty() && !dir.exists() {
        return Ok(());
    }
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("could not create {}: {error}", dir.display()))?;
    let extraction_hashes: BTreeMap<&str, u64> = extractions
        .iter()
        .map(|ext| (ext.file_path.as_str(), ext.content_hash))
        .collect();
    let mut binary_hashes: BTreeMap<&Path, String> = BTreeMap::new();
    let mut blobs: Vec<(&str, LspFileReuseBlob)> = Vec::with_capacity(file_enrichments.len());
    for (file_path, enrichment) in file_enrichments {
        let Some(&content_hash) = extraction_hashes.get(file_path.as_str()) else {
            continue;
        };
        let Some(reused_syntax) = produced.get(file_path) else {
            continue;
        };
        let binary_sha256 = match binary_hashes.get(enrichment.binary_path.as_path()) {
            Some(hash) => hash.clone(),
            None => {
                let hash = sha256_file(&enrichment.binary_path)?;
                binary_hashes.insert(enrichment.binary_path.as_path(), hash.clone());
                hash
            }
        };
        let mut target_file_hashes = BTreeMap::new();
        for edge in &enrichment.edges {
            if let Some(&target_hash) = extraction_hashes.get(edge.target_file.as_str()) {
                target_file_hashes.insert(edge.target_file.clone(), target_hash);
            }
        }
        blobs.push((
            file_path.as_str(),
            LspFileReuseBlob {
                file_path: file_path.clone(),
                content_hash,
                server_binary: enrichment.server_binary.clone(),
                server_version: enrichment.server_version.clone(),
                binary_sha256,
                index_deps: reused_syntax.index_deps.clone(),
                target_file_hashes,
                edges: enrichment.edges.clone(),
                resolved_site_keys: enrichment.resolved_site_keys.clone(),
            },
        ));
    }
    let failures: Vec<String> = blobs
        .par_iter()
        .filter_map(|(file_path, blob)| write_lsp_reuse_blob(&dir, file_path, blob).err())
        .collect();
    if !failures.is_empty() {
        return Err(failures.join("; "));
    }
    prune_reuse_blobs(&dir, extractions)
        .map_err(|error| format!("could not prune stale LSP reuse blobs: {error}"))?;
    bind_reuse_cache(&dir, store, generation_id)?;
    remove_old_lsp_reuse_epochs(repo).map_err(|error| {
        format!(
            "the current LSP reuse cache was written, but an older epoch could not be removed: {error}"
        )
    })?;
    Ok(())
}

fn write_lsp_reuse_blob(
    dir: &Path,
    file_path: &str,
    blob: &LspFileReuseBlob,
) -> Result<(), String> {
    let json = serde_json::to_string(blob)
        .map_err(|error| format!("{file_path}: could not encode LSP reuse blob: {error}"))?;
    if json.len() as u64 > REUSE_BLOB_MAX_BYTES {
        return Err(format!(
            "{file_path}: encoded LSP reuse blob is {} bytes, over the {} byte cap",
            json.len(),
            REUSE_BLOB_MAX_BYTES
        ));
    }
    let frame = crate::compress_json_frame(&json)
        .map_err(|error| format!("{file_path}: could not compress LSP reuse blob: {error}"))?;
    write_atomic(&reuse_blob_path(dir, file_path), &frame)
        .map_err(|error| format!("{file_path}: {error}"))
}

fn remove_old_lsp_reuse_epochs(repo: &Path) -> std::io::Result<()> {
    let state = devmap_extract::paths::state_dir(repo);
    let current = lsp_reuse_dir_name();
    let entries = match std::fs::read_dir(&state) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with("lsp-reuse-") && name != current && entry.path().is_dir() {
            std::fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

pub fn reuse_must_fall_back(
    reused_any: bool,
    saved: Option<&ResolutionBudgetUsage>,
    outcome: &ResolveReuse,
    limits: &ResolutionLimits,
) -> bool {
    if !reused_any {
        return false;
    }
    // A gap on the subset, or no record of what the last full resolve charged,
    // is not comparable to a cold resolve. The same is true when the sum of
    // the two can exceed a budget: reused files were not charged this pass.
    let Some(saved) = saved else {
        return true;
    };
    if !outcome.result.budget_gaps().is_empty() {
        return true;
    }
    saved.visits.saturating_add(outcome.budget.visits) > limits.candidate_visits
        || saved
            .retained_bytes
            .saturating_add(outcome.budget.retained_bytes)
            > limits.retained_candidate_bytes
        || saved
            .evidence_bytes
            .saturating_add(outcome.budget.evidence_bytes)
            > limits.ambiguity_evidence_bytes
}

/// Write `bytes` to `dest` by renaming a sibling temp file over it.
///
/// The destination is removed first. Windows `rename` cannot replace a file
/// that already exists; the remove-then-rename is the portability measure.
fn write_atomic(dest: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut tmp_name = dest.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    let tmp = dest.with_file_name(tmp_name);
    std::fs::write(&tmp, bytes)?;
    match std::fs::remove_file(dest) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            let remove_tmp = std::fs::remove_file(&tmp).err();
            return Err(match remove_tmp {
                Some(tmp_error) => std::io::Error::new(
                    error.kind(),
                    format!("{error}; and the temp file could not be removed: {tmp_error}"),
                ),
                None => error,
            });
        }
    }
    if let Err(error) = std::fs::rename(&tmp, dest) {
        let remove_tmp = std::fs::remove_file(&tmp).err();
        return Err(match remove_tmp {
            Some(tmp_error) => std::io::Error::new(
                error.kind(),
                format!("{error}; and the temp file could not be removed: {tmp_error}"),
            ),
            None => error,
        });
    }
    Ok(())
}

fn prune_reuse_blobs(dir: &Path, extractions: &[Extraction]) -> std::io::Result<()> {
    let keep: BTreeSet<String> = extractions
        .iter()
        .map(|extraction| reuse_blob_stem(&extraction.file_path))
        .collect();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(stem) = name.strip_suffix(REUSE_BLOB_SUFFIX) else {
            continue;
        };
        if stem.len() == 64
            && stem.bytes().all(|byte| byte.is_ascii_hexdigit())
            && !keep.contains(stem)
        {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// Remove every retired `resolution-reuse-*` directory, every older
/// `resolution-delta-*` directory, and obsolete sidecar files
/// (`resolution-state.bin.zst`, `analysis-extractions.bin.zst`,
/// `blobs-fingerprint.json`) inside the current delta sidecar directory.
pub fn remove_old_reuse_epochs(repo: &Path) -> std::io::Result<()> {
    let state = devmap_extract::paths::state_dir(repo);
    let current_delta = delta_reuse_dir_name();
    let entries = match std::fs::read_dir(&state) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let is_legacy_reuse = name.starts_with("resolution-reuse-");
        let is_old_delta = name.starts_with("resolution-delta-") && name != current_delta;
        if (is_legacy_reuse || is_old_delta) && entry.path().is_dir() {
            std::fs::remove_dir_all(entry.path())?;
        }
    }
    let delta_dir = state.join(&current_delta);
    for obsolete in OBSOLETE_DELTA_SIDECARS {
        let path = delta_dir.join(obsolete);
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Comparison of the current extraction set against the store's latest
/// generation: which files changed content hash (or were previously refused
/// for the parse budget), whether per-file reuse blobs may be consulted, and
/// whether differential SQLite writes are eligible.
pub struct ChangedFileState {
    pub changed: BTreeSet<String>,
    pub can_reuse: bool,
    pub can_narrow_write: bool,
}

pub fn changed_file_state(
    store: &Store,
    extractions: &[Extraction],
) -> anyhow::Result<ChangedFileState> {
    let previous_hashes = store.latest_file_hashes()?;
    if previous_hashes.is_empty() {
        return Ok(ChangedFileState {
            changed: BTreeSet::new(),
            can_reuse: false,
            can_narrow_write: false,
        });
    }
    // Nothing stored may be reused when the kernel that stored it is not the
    // kernel running now. Content hashes are unchanged across an extractor
    // upgrade — that is exactly the case this catches — so asking them first
    // would report "nothing changed" over payloads that are entirely stale.
    if !store.latest_generation_payload_is_current()? {
        return Ok(ChangedFileState {
            changed: BTreeSet::new(),
            can_reuse: false,
            can_narrow_write: false,
        });
    }

    let mut same_file_set = previous_hashes.len() == extractions.len();
    let mut changed: BTreeSet<String> = BTreeSet::new();
    for extraction in extractions {
        match previous_hashes.get(&extraction.file_path) {
            Some(hash) if *hash == extraction.content_hash => {}
            Some(_) => {
                changed.insert(extraction.file_path.clone());
            }
            // A path present now but not before is an addition.
            None => {
                same_file_set = false;
                changed.insert(extraction.file_path.clone());
            }
        }
    }
    // A file the previous generation refused for the parse budget has an
    // unchanged hash and a payload describing nothing. Left out of `changed`,
    // the writer would carry that refused row forward and discard the
    // extraction this build just made of it, so the refusal could never heal.
    for path in store.latest_budget_refused_paths()? {
        if previous_hashes.contains_key(&path) {
            changed.insert(path);
        }
    }

    Ok(ChangedFileState {
        changed,
        can_reuse: true,
        can_narrow_write: same_file_set,
    })
}

/// Compute [`ChangedFileState`] directly from a [`devmap_extract::ScannedTree`]
/// without deserializing cached extractions from SQLite.
///
/// Also returns `(current_hashes, deleted_paths)` so the delta path can look up
/// invalidated files by content hash even after `scanned.sources` is dropped.
pub fn changed_file_state_from_scanned(
    store: &Store,
    scanned: &devmap_extract::ScannedTree,
) -> anyhow::Result<(ChangedFileState, BTreeMap<String, u64>, Vec<String>)> {
    let previous_hashes = store.latest_file_hashes()?;
    let hashed: Vec<(String, u64)> = scanned
        .sources
        .par_iter()
        .map(|(path, src)| (path.clone(), devmap_extract::source_identity(src)))
        .collect();
    let current_hashes: BTreeMap<String, u64> = hashed.into_iter().collect();

    if previous_hashes.is_empty() || !store.latest_generation_payload_is_current()? {
        return Ok((
            ChangedFileState {
                changed: BTreeSet::new(),
                can_reuse: false,
                can_narrow_write: false,
            },
            current_hashes,
            Vec::new(),
        ));
    }

    let mut same_file_set = previous_hashes.len() == current_hashes.len();
    let mut changed: BTreeSet<String> = BTreeSet::new();
    for (path, hash) in &current_hashes {
        match previous_hashes.get(path) {
            Some(prev) if prev == hash => {}
            Some(_) => {
                changed.insert(path.clone());
            }
            None => {
                same_file_set = false;
                changed.insert(path.clone());
            }
        }
    }
    let deleted_paths: Vec<String> = previous_hashes
        .keys()
        .filter(|path| !current_hashes.contains_key(*path))
        .cloned()
        .collect();
    if !deleted_paths.is_empty() {
        same_file_set = false;
    }
    for path in store.latest_budget_refused_paths()? {
        if previous_hashes.contains_key(&path) && current_hashes.contains_key(&path) {
            changed.insert(path);
        }
    }

    Ok((
        ChangedFileState {
            changed,
            can_reuse: true,
            can_narrow_write: same_file_set,
        },
        current_hashes,
        deleted_paths,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use devmap_resolve::{
        LangFamily, Resolution, ResolutionResult, Resolver, UnresolvedClass, UnresolvedKind,
        UnresolvedReference,
    };

    fn scratch_dir(label: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "devmap-reuse-cache-{label}-{}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn reuse_falls_back_when_the_subset_cannot_stand_in_for_a_cold_resolve() {
        let limits = ResolutionLimits::default();
        let outcome = |visits| ResolveReuse {
            result: ResolutionResult {
                edges: Vec::new(),
                receiver_types: BTreeMap::new(),
                reexport_chains: BTreeMap::new(),
                unresolved: Vec::new(),
            },
            produced: BTreeMap::new(),
            file_index_deps: BTreeMap::new(),
            budget: ResolutionBudgetUsage {
                visits,
                retained_bytes: 0,
                evidence_bytes: 0,
            },
        };
        assert!(
            !reuse_must_fall_back(false, None, &outcome(1), &limits),
            "an empty reuse map is a full resolve"
        );
        assert!(
            reuse_must_fall_back(true, None, &outcome(0), &limits),
            "reuse without the last full resolve's charges is not comparable"
        );
        let saved = ResolutionBudgetUsage {
            visits: limits.candidate_visits - 10,
            retained_bytes: 0,
            evidence_bytes: 0,
        };
        assert!(
            reuse_must_fall_back(true, Some(&saved), &outcome(11), &limits),
            "the sum of the last full resolve and this edit exceeding the budget falls back"
        );
        assert!(
            !reuse_must_fall_back(true, Some(&saved), &outcome(10), &limits),
            "a sum that stays inside the budget keeps the reused files"
        );
        let mut gapped = outcome(0);
        gapped.result.unresolved.push(UnresolvedReference {
            source_file: "fresh.py".into(),
            source_symbol: "fresh.py".into(),
            callee_name: "name".into(),
            kind: UnresolvedKind::Call,
            resolution: Arc::new(Resolution::CappedGlobal {
                candidates: Arc::<[(String, String)]>::from(vec![]),
                total: Some(4),
                limit: Arc::<str>::from("candidate visits"),
                family: LangFamily::Python,
            }),
            class: UnresolvedClass::Unresolved,
            receiver: None,
            site: None,
        });
        assert!(
            reuse_must_fall_back(true, Some(&saved), &gapped, &limits),
            "a budget gap while files were reused resolves every file again"
        );
    }

    #[test]
    fn reuse_deps_invalidate_rust_mod_and_path_targets_without_symbol_changes() {
        let ext_sub = devmap_extract::extract_file(
            "src/sub.rs",
            "pub(super) fn f() {}\npub fn call_root() { crate::root_helper(); }\n",
        );
        let ext_alt = devmap_extract::extract_file(
            "src/alt.rs",
            "pub(super) fn f() {}\npub fn call_root() { crate::root_helper(); }\n",
        );
        let ext_lib_v1 =
            devmap_extract::extract_file("src/lib.rs", "mod sub;\npub fn root_helper() {}\n");
        let mut exts_v1 = vec![ext_lib_v1, ext_sub.clone(), ext_alt.clone()];
        let mut exts_v2_rest = vec![ext_sub, ext_alt];
        for i in 0..6 {
            let filler = devmap_extract::extract_file(
                &format!("src/u{i}.rs"),
                &format!("pub fn unused_{i}() {{}}\n"),
            );
            exts_v1.push(filler.clone());
            exts_v2_rest.push(filler);
        }
        let mut resolver_v1 = Resolver::new();
        resolver_v1.index_extractions(&exts_v1);
        let outcome_v1 = resolver_v1
            .resolve_all_with_limits_reusing(&exts_v1, ResolutionLimits::default(), BTreeMap::new())
            .unwrap();

        let ext_lib_v2 = devmap_extract::extract_file(
            "src/lib.rs",
            "#[path = \"alt.rs\"] mod sub;\npub fn root_helper() {}\n",
        );
        let mut exts_v2 = vec![ext_lib_v2];
        exts_v2.extend(exts_v2_rest);
        let mut resolver_v2 = Resolver::new();
        resolver_v2.index_extractions(&exts_v2);
        let outcome_v2 = resolver_v2
            .resolve_all_with_limits_reusing(
                &exts_v2,
                ResolutionLimits::default(),
                outcome_v1.produced,
            )
            .unwrap();
        let full_v2 = resolver_v2.resolve_all(&exts_v2).unwrap();

        assert!(
            outcome_v2.produced.contains_key("src/lib.rs"),
            "changed file must be re-resolved"
        );
        assert!(
            outcome_v2.produced.contains_key("src/sub.rs"),
            "previous mod target must be invalidated: {:?}",
            outcome_v2.produced.keys().collect::<Vec<_>>()
        );
        assert!(
            outcome_v2.produced.contains_key("src/alt.rs"),
            "new #[path] mod target must be invalidated: {:?}",
            outcome_v2.produced.keys().collect::<Vec<_>>()
        );
        assert_eq!(
            serde_json::to_value(&outcome_v2.result.edges).unwrap(),
            serde_json::to_value(&full_v2.edges).unwrap(),
            "incremental resolution must match full resolution after #[path] retarget"
        );
    }

    #[cfg(unix)]
    #[test]
    fn lsp_reuse_blob_reuses_valid_edges_and_invalidates_on_binary_or_target_change() {
        use std::os::unix::fs::PermissionsExt;

        let root = scratch_dir("lsp-reuse-unit");
        let repo = root.join("repo");
        let bin_dir = root.join("bin");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_pyright = bin_dir.join("pyright");
        std::fs::write(&fake_pyright, "#!/bin/sh\n# v1\nexit 0\n").unwrap();
        std::fs::set_permissions(&fake_pyright, std::fs::Permissions::from_mode(0o755)).unwrap();

        let db = root.join("devmap.sqlite");
        let store = Store::open(&db).unwrap();

        let target_src = "class Engine:\n    def run(self):\n        return 1\n";
        let caller_src = "def invoke(e):\n    return e.run()\n";
        let exts = vec![
            devmap_extract::extract_file("src/engine.py", target_src),
            devmap_extract::extract_file("src/caller.py", caller_src),
        ];
        let limits = ResolutionLimits::default();
        let mut resolver = Resolver::new();
        resolver.index_extractions(&exts);
        let outcome = resolver
            .resolve_all_with_limits_reusing(&exts, limits, BTreeMap::new())
            .unwrap();
        let analysis =
            devmap_analyze::analyze_with_discovery(&exts, &outcome.result, Default::default());
        let gen_id = store
            .save_generation(&exts, &outcome.result, &analysis)
            .unwrap();

        let site_keys = compute_file_site_keys(&outcome.result.unresolved);
        let caller_key = outcome
            .result
            .unresolved
            .iter()
            .zip(site_keys)
            .find(|(s, _)| s.source_file == "src/caller.py" && s.callee_name == "run")
            .map(|(_, k)| k)
            .expect("expected unresolved e.run() site");
        let lsp_edge = ResolvedEdge::resolved(
            "src/caller.py".into(),
            "src/engine.py".into(),
            "src/caller.py::invoke".into(),
            "src/engine.py::Engine.run".into(),
            devmap_extract::model::EdgeKind::Calls,
            Arc::new(Resolution::LanguageServer {
                target_symbol: "src/engine.py::Engine.run".into(),
                target_file: "src/engine.py".into(),
                server: "pyright".into(),
                server_version: "pyright 1.0".into(),
            }),
            Some("lsp:pyright@pyright 1.0".into()),
        );
        let mut enrichments = BTreeMap::new();
        enrichments.insert(
            "src/caller.py".to_string(),
            LspFileEnrichment {
                server_binary: "pyright".into(),
                server_version: "pyright 1.0".into(),
                binary_path: fake_pyright.clone(),
                edges: vec![lsp_edge],
                resolved_site_keys: vec![caller_key],
            },
        );
        persist_lsp_reuse(
            &repo,
            &store,
            gen_id,
            &exts,
            &outcome.produced,
            &enrichments,
        )
        .unwrap();

        let state = ChangedFileState {
            changed: BTreeSet::new(),
            can_reuse: true,
            can_narrow_write: true,
        };
        let loaded_lsp = load_lsp_reuse_blobs(
            &repo,
            &store,
            &resolver,
            &exts,
            Some(&state),
            false,
            Some(bin_dir.as_os_str()),
            false,
        )
        .unwrap();
        assert!(loaded_lsp.contains_key("src/caller.py"));

        // Apply cached LSP blob and verify the edge is added and site removed.
        let mut reused_res = outcome.result.clone();
        let applied = apply_reused_lsp_blobs(&mut reused_res, &loaded_lsp);
        assert_eq!(applied.files_reused, 1);
        assert_eq!(applied.edges_reused, 1);
        assert_eq!(applied.sites_reused, 1);
        assert!(reused_res.edges.iter().any(|e| matches!(
            e.resolution.as_deref(),
            Some(Resolution::LanguageServer { .. })
        )));

        // Modifying the server binary invalidates the cached LSP blob.
        std::fs::write(&fake_pyright, "#!/bin/sh\n# v2 upgraded\nexit 0\n").unwrap();
        let after_upgrade = load_lsp_reuse_blobs(
            &repo,
            &store,
            &resolver,
            &exts,
            Some(&state),
            false,
            Some(bin_dir.as_os_str()),
            false,
        )
        .unwrap();
        assert!(
            !after_upgrade.contains_key("src/caller.py"),
            "upgraded server binary must invalidate LSP reuse blob"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
