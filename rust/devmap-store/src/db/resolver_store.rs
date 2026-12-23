//! Indexed, lazily loaded SQLite sidecar (`resolver-state.sqlite`) for
//! [`devmap_resolve::resolver::Resolver`].
//!
//! Cold builds export sharded resolver state into a staged temp SQLite file
//! beside `devmap.sqlite` (with parallel zstd level-1 compression) and rename
//! it atomically into place upon generation commit. Incremental delta builds
//! open [`SqliteResolverShardStore`] read-only, hydrate only the shards
//! queried by changed/invalidated files, and apply a bounded in-place SQLite
//! transaction for mutated shards.

use std::path::{Path, PathBuf};
#[cfg(feature = "parse")]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "parse")]
use std::sync::{Arc, Mutex};

#[cfg(feature = "parse")]
use devmap_resolve::resolver::{
    Resolver, ResolverDeltaPatch, ResolverExportedShards, ResolverShardStore, RESOLVER_INDEX_MAGIC,
};
#[cfg(feature = "parse")]
use rayon::prelude::*;
#[cfg(feature = "parse")]
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
#[cfg(feature = "parse")]
use sha2::{Digest, Sha256};

#[cfg(feature = "parse")]
use super::delta_reuse::{release_freed_heap_pages, unique_temp_path};

/// Filename of the indexed resolver state SQLite sidecar written alongside
/// `devmap.sqlite`. Excluded from remote cache packs and swept on seed rebind.
pub const RESOLVER_STATE_SIDECAR_NAME: &str = "resolver-state.sqlite";

#[cfg(feature = "parse")]
const RESOLVER_STATE_ZSTD_LEVEL: i32 = 1;
#[cfg(feature = "parse")]
const RESOLVER_STATE_COLD_ZSTD_LEVEL: i32 = 5;

#[cfg(feature = "parse")]
const RESOLVER_STATE_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS resolver_meta (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    magic BLOB NOT NULL,
    token TEXT NOT NULL,
    generation_id INTEGER NOT NULL,
    header_blob BLOB NOT NULL,
    table_meta_blob BLOB
);

CREATE TABLE IF NOT EXISTS resolver_file_shards (
    file_path TEXT PRIMARY KEY,
    digest_blob BLOB NOT NULL,
    shard_blob BLOB NOT NULL
);

CREATE TABLE IF NOT EXISTS resolver_shared_shards (
    table_id INTEGER NOT NULL,
    shard_id INTEGER NOT NULL,
    shard_blob BLOB NOT NULL,
    PRIMARY KEY (table_id, shard_id)
);

CREATE TABLE IF NOT EXISTS resolver_bucket_shards (
    shard_id INTEGER PRIMARY KEY,
    shard_blob BLOB NOT NULL
);
"#;

/// Resolve the local indexed resolver sidecar path (`resolver-state.sqlite`)
/// beside `db_path`, returning `None` for in-memory stores.
pub fn resolver_state_sidecar_path(db_path: &Path) -> Option<PathBuf> {
    let raw = db_path.to_string_lossy();
    if raw.is_empty() || raw == ":memory:" || raw.starts_with("file::memory:") {
        return None;
    }
    let parent = match db_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    Some(parent.join(RESOLVER_STATE_SIDECAR_NAME))
}

/// Remove `resolver-state.sqlite` and any SQLite journal/WAL companion files
/// beside `db_path`.
pub fn remove_resolver_state_sidecar_files(db_path: &Path) {
    let Some(base) = resolver_state_sidecar_path(db_path) else {
        return;
    };
    let _ = std::fs::remove_file(&base);
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut os = base.as_os_str().to_os_string();
        os.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(os));
    }
}

/// Temporary staged `resolver-state.sqlite` file written right after cold
/// Stage 2 resolution so `Resolver` can be dropped before Stage 3/4.
/// Unlinked automatically on drop if not moved into place by `commit`.
#[derive(Debug)]
pub struct TempResolverStateFile {
    path: PathBuf,
    token: String,
    keep: std::sync::atomic::AtomicBool,
}

impl TempResolverStateFile {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// Mark the temp file as committed so `Drop` does not unlink it.
    #[cfg(feature = "parse")]
    pub(crate) fn disarm(&self) {
        self.keep.store(true, std::sync::atomic::Ordering::Release);
    }
}

impl Drop for TempResolverStateFile {
    fn drop(&mut self) {
        if !self.keep.load(std::sync::atomic::Ordering::Acquire) {
            let _ = std::fs::remove_file(&self.path);
            for suffix in ["-wal", "-shm", "-journal"] {
                let mut os = self.path.as_os_str().to_os_string();
                os.push(suffix);
                let _ = std::fs::remove_file(PathBuf::from(os));
            }
        }
    }
}

/// Generate a collision-resistant 32-hex-char state token binding a committed
/// `devmap.sqlite` generation to its `resolver-state.sqlite` sidecar.
#[cfg(feature = "parse")]
pub(crate) fn generate_resolver_state_token() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut hasher = Sha256::new();
    hasher.update(RESOLVER_INDEX_MAGIC);
    hasher.update(pid.to_le_bytes());
    hasher.update(seq.to_le_bytes());
    hasher.update(nanos.to_le_bytes());
    let digest = hasher.finalize();
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(32);
    for &b in &digest[..16] {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(feature = "parse")]
fn compress_zst_checksummed(raw: &[u8]) -> Result<Vec<u8>, String> {
    compress_zst_checksummed_level(raw, RESOLVER_STATE_ZSTD_LEVEL)
}

#[cfg(feature = "parse")]
fn compress_zst_checksummed_level(raw: &[u8], level: i32) -> Result<Vec<u8>, String> {
    use std::io::Write;
    let mut encoder = zstd::stream::Encoder::new(Vec::new(), level)
        .map_err(|e| format!("zstd encoder init failed: {e}"))?;
    encoder
        .include_checksum(true)
        .map_err(|e| format!("zstd checksum enable failed: {e}"))?;
    encoder
        .write_all(raw)
        .map_err(|e| format!("zstd write failed: {e}"))?;
    encoder
        .finish()
        .map_err(|e| format!("zstd finish failed: {e}"))
}

#[cfg(feature = "parse")]
fn decompress_zst_checksummed(compressed: &[u8]) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut decoder = zstd::stream::Decoder::new(compressed)
        .map_err(|e| format!("zstd decoder init failed: {e}"))?;
    let mut out = Vec::new();
    decoder
        .read_to_end(&mut out)
        .map_err(|e| format!("zstd decode failed: {e}"))?;
    Ok(out)
}

#[cfg(feature = "parse")]
fn check_regular_non_symlink(path: &Path) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("stat resolver state sidecar {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "refusing symlink resolver state sidecar {}",
            path.display()
        ));
    }
    if !meta.file_type().is_file() {
        return Err(format!(
            "resolver state sidecar {} is not a regular file",
            path.display()
        ));
    }
    Ok(())
}

/// Prefix of the legacy resolver snapshot's staging files
/// (`resolver-snapshot.bin.zst.tmp.<pid>.<seq>`), still swept.
#[cfg(feature = "parse")]
const LEGACY_RESOLVER_SIDECAR_TEMP_PREFIX: &str = "resolver-snapshot.bin.zst.tmp.";

/// Remove the staging files in `dir` that a process no longer alive left
/// behind: `resolver-state.sqlite.<pid>.<seq>.tmp` with its SQLite companion
/// files, the `resolver-state.sqlite.<pid>.swap.tmp` of a cross-device commit,
/// and the legacy `resolver-snapshot.bin.zst.tmp.<pid>.<seq>`. A build killed
/// while staging otherwise leaves tens of megabytes behind each time.
#[cfg(feature = "parse")]
pub(crate) fn sweep_orphaned_resolver_state_temps(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let own = std::process::id();
    let state_prefix = format!("{RESOLVER_STATE_SIDECAR_NAME}.");
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let rest = if let Some(rest) = name.strip_prefix(LEGACY_RESOLVER_SIDECAR_TEMP_PREFIX) {
            rest
        } else if let Some(rest) = name.strip_prefix(&state_prefix) {
            // Only this module's own staging names: `<pid>.<seq>.tmp`,
            // `<pid>.swap.tmp`, and those with a `-journal`/`-wal`/`-shm` tail.
            if !rest.contains(".tmp") {
                continue;
            }
            rest
        } else {
            continue;
        };
        let pid_digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if rest.as_bytes().get(pid_digits) != Some(&b'.') {
            continue;
        }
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

/// Export `resolver` into a freshly created temporary `resolver-state.sqlite`
/// file (placed beside `db_path` when on disk, or in `temp_dir()` otherwise)
/// with parallel zstd level-1 shard compression.
#[cfg(feature = "parse")]
pub fn write_indexed_resolver_state_to_temp_file(
    resolver: &Resolver,
    db_path: Option<&Path>,
) -> Result<TempResolverStateFile, String> {
    let exported = resolver.export_indexed_shards()?;
    write_exported_shards_to_temp_file(exported, db_path)
}

/// Write pre-exported [`ResolverExportedShards`] into a temporary SQLite
/// sidecar file with parallel zstd level-1 compression.
#[cfg(feature = "parse")]
pub fn write_exported_shards_to_temp_file(
    exported: ResolverExportedShards,
    db_path: Option<&Path>,
) -> Result<TempResolverStateFile, String> {
    let token = generate_resolver_state_token();
    let temp_path = if let Some(sidecar) = db_path.and_then(resolver_state_sidecar_path) {
        let dir = sidecar.parent().unwrap_or_else(|| Path::new("."));
        sweep_orphaned_resolver_state_temps(dir);
        let pid = std::process::id();
        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        dir.join(format!("{RESOLVER_STATE_SIDECAR_NAME}.{pid}.{seq}.tmp"))
    } else {
        unique_temp_path("devmap-resolver-state", "sqlite.tmp")
    };

    let write_res = (|| -> Result<(), String> {
        let header_blob =
            compress_zst_checksummed_level(&exported.header_bytes, RESOLVER_STATE_COLD_ZSTD_LEVEL)?;
        type FileShardRow = (String, Vec<u8>, Vec<u8>);
        let file_rows: Result<Vec<FileShardRow>, String> = exported
            .file_shards
            .into_par_iter()
            .map(|(path, digest_bytes, shard_bytes)| {
                let compressed =
                    compress_zst_checksummed_level(&shard_bytes, RESOLVER_STATE_COLD_ZSTD_LEVEL)?;
                Ok((path, compress_zst_checksummed(&digest_bytes)?, compressed))
            })
            .collect();
        let file_rows = file_rows?;

        let shared_rows: Result<Vec<(u16, u16, Vec<u8>)>, String> = exported
            .shared_shards
            .into_par_iter()
            .map(|(table_id, shard_id, shard_bytes)| {
                let compressed =
                    compress_zst_checksummed_level(&shard_bytes, RESOLVER_STATE_COLD_ZSTD_LEVEL)?;
                Ok((table_id, shard_id, compressed))
            })
            .collect();
        let shared_rows = shared_rows?;

        let bucket_rows: Result<Vec<(u16, Vec<u8>)>, String> = exported
            .bucket_shards
            .into_par_iter()
            .map(|(shard_id, shard_bytes)| {
                let compressed =
                    compress_zst_checksummed_level(&shard_bytes, RESOLVER_STATE_COLD_ZSTD_LEVEL)?;
                Ok((shard_id, compressed))
            })
            .collect();
        let bucket_rows = bucket_rows?;

        let mut conn = Connection::open_with_flags(
            &temp_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| {
            format!(
                "create temp resolver-state.sqlite {}: {e}",
                temp_path.display()
            )
        })?;

        conn.execute_batch(
            "PRAGMA page_size = 1024;
             PRAGMA journal_mode = OFF;
             PRAGMA synchronous = OFF;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -16384;",
        )
        .map_err(|e| format!("configure temp resolver-state.sqlite: {e}"))?;
        conn.execute_batch(RESOLVER_STATE_SCHEMA)
            .map_err(|e| format!("init temp resolver-state.sqlite schema: {e}"))?;

        let tx = conn
            .transaction()
            .map_err(|e| format!("begin temp resolver-state.sqlite tx: {e}"))?;
        tx.execute(
            "INSERT INTO resolver_meta
             (singleton, magic, token, generation_id, header_blob, table_meta_blob)
             VALUES (1, ?1, ?2, 0, ?3, NULL)",
            params![RESOLVER_INDEX_MAGIC.as_slice(), token.as_str(), header_blob],
        )
        .map_err(|e| format!("insert resolver_meta: {e}"))?;

        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO resolver_file_shards (file_path, digest_blob, shard_blob)
                     VALUES (?1, ?2, ?3)",
                )
                .map_err(|e| format!("prepare resolver_file_shards insert: {e}"))?;
            for (path, digest_blob, shard_blob) in file_rows {
                stmt.execute(params![path, digest_blob, shard_blob])
                    .map_err(|e| format!("insert resolver_file_shards: {e}"))?;
            }
        }
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO resolver_shared_shards (table_id, shard_id, shard_blob)
                     VALUES (?1, ?2, ?3)",
                )
                .map_err(|e| format!("prepare resolver_shared_shards insert: {e}"))?;
            for (table_id, shard_id, shard_blob) in shared_rows {
                stmt.execute(params![
                    i64::from(table_id),
                    i64::from(shard_id),
                    shard_blob
                ])
                .map_err(|e| format!("insert resolver_shared_shards: {e}"))?;
            }
        }
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO resolver_bucket_shards (shard_id, shard_blob)
                     VALUES (?1, ?2)",
                )
                .map_err(|e| format!("prepare resolver_bucket_shards insert: {e}"))?;
            for (shard_id, shard_blob) in bucket_rows {
                stmt.execute(params![i64::from(shard_id), shard_blob])
                    .map_err(|e| format!("insert resolver_bucket_shards: {e}"))?;
            }
        }
        tx.commit()
            .map_err(|e| format!("commit temp resolver-state.sqlite: {e}"))?;
        drop(conn);
        release_freed_heap_pages();
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&temp_path);
        return Err(err);
    }

    Ok(TempResolverStateFile {
        path: temp_path,
        token,
        keep: std::sync::atomic::AtomicBool::new(false),
    })
}

/// Stamp the committed `generation_id` into a staged `TempResolverStateFile`
/// right before atomic rename into `final_path`.
#[cfg(feature = "parse")]
pub(crate) fn stamp_temp_resolver_state_generation(
    temp_file: &TempResolverStateFile,
    gen_id: u32,
) -> Result<(), String> {
    let conn = Connection::open_with_flags(
        temp_file.path(),
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("open temp resolver-state.sqlite for stamp: {e}"))?;
    conn.execute_batch("PRAGMA journal_mode = OFF; PRAGMA synchronous = OFF;")
        .map_err(|e| format!("configure temp resolver-state.sqlite for stamp: {e}"))?;
    let updated = conn
        .execute(
            "UPDATE resolver_meta SET generation_id = ?1 WHERE singleton = 1",
            params![i64::from(gen_id)],
        )
        .map_err(|e| format!("stamp resolver_meta generation_id: {e}"))?;
    if updated != 1 {
        return Err(format!(
            "expected 1 resolver_meta row in temp resolver-state.sqlite, updated {updated}"
        ));
    }
    Ok(())
}

/// Atomically move `temp_file` into `final_path` (falling back to copy + rename
/// if `temp_file` is on a different filesystem), removing any stale WAL/SHM
/// files from a prior sidecar.
#[cfg(feature = "parse")]
pub(crate) fn commit_temp_resolver_state_file(
    temp_file: &TempResolverStateFile,
    final_path: &Path,
) -> Result<(), String> {
    if let Ok(meta) = std::fs::symlink_metadata(final_path) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "refusing to overwrite symlink resolver state sidecar {}",
                final_path.display()
            ));
        }
    }
    // The staged file was written with `synchronous = OFF`. Flush it before
    // it takes the final name: the store names it by token and generation
    // only, and after a power loss a file whose pages never reached the disk
    // would still carry both. No connection has the staged file open here
    // (the writer and the stamp have closed theirs), so opening and closing
    // it drops no SQLite lock.
    std::fs::File::open(temp_file.path())
        .and_then(|file| file.sync_all())
        .map_err(|e| {
            format!(
                "sync staged resolver state sidecar {}: {e}",
                temp_file.path().display()
            )
        })?;
    // Remove any companion journal files for the old sidecar before swapping.
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut os = final_path.as_os_str().to_os_string();
        os.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(os));
    }
    match std::fs::rename(temp_file.path(), final_path) {
        Ok(()) => {
            temp_file.disarm();
            Ok(())
        }
        Err(_) => {
            // Cross-device fallback: copy to sibling temp next to final_path, then rename.
            let dir = final_path.parent().unwrap_or_else(|| Path::new("."));
            let pid = std::process::id();
            let sibling = dir.join(format!("{RESOLVER_STATE_SIDECAR_NAME}.{pid}.swap.tmp"));
            std::fs::copy(temp_file.path(), &sibling)
                .and_then(|_| std::fs::File::open(&sibling)?.sync_all())
                .map_err(|e| {
                    let _ = std::fs::remove_file(&sibling);
                    format!("copy resolver state sidecar to {}: {e}", sibling.display())
                })?;
            if let Err(e) = std::fs::rename(&sibling, final_path) {
                let _ = std::fs::remove_file(&sibling);
                return Err(format!(
                    "rename resolver state sidecar to {}: {e}",
                    final_path.display()
                ));
            }
            let _ = std::fs::remove_file(temp_file.path());
            temp_file.disarm();
            Ok(())
        }
    }
}

/// Apply a bounded incremental [`ResolverDeltaPatch`] directly to
/// `resolver-state.sqlite` in a single SQLite transaction, rotating `token`
/// and updating `generation_id`.
#[cfg(feature = "parse")]
pub(crate) fn apply_indexed_resolver_patch(
    sidecar_path: &Path,
    expected_token: &str,
    new_token: &str,
    new_gen_id: u32,
    patch: Option<&ResolverDeltaPatch>,
) -> Result<(), String> {
    check_regular_non_symlink(sidecar_path)?;

    // Compress mutated shard blobs before acquiring the SQLite write lock.
    let compressed_table_meta = match patch.and_then(|p| p.updated_table_meta_bytes.as_deref()) {
        Some(raw) => Some(compress_zst_checksummed(raw)?),
        None => None,
    };
    let compressed_files: Vec<(String, Vec<u8>, Vec<u8>)> = match patch {
        Some(p) if !p.file_shards.is_empty() => p
            .file_shards
            .par_iter()
            .map(|(path, digest_bytes, shard_bytes)| {
                let compressed = compress_zst_checksummed(shard_bytes)?;
                Ok((
                    path.clone(),
                    compress_zst_checksummed(digest_bytes)?,
                    compressed,
                ))
            })
            .collect::<Result<Vec<_>, String>>()?,
        _ => Vec::new(),
    };
    let compressed_shared: Vec<(u16, u16, Option<Vec<u8>>)> = match patch {
        Some(p) if !p.shared_shards.is_empty() => p
            .shared_shards
            .par_iter()
            .map(|(table_id, shard_id, opt_bytes)| {
                let compressed = match opt_bytes {
                    Some(raw) => Some(compress_zst_checksummed(raw)?),
                    None => None,
                };
                Ok((*table_id, *shard_id, compressed))
            })
            .collect::<Result<Vec<_>, String>>()?,
        _ => Vec::new(),
    };
    let compressed_buckets: Vec<(u16, Option<Vec<u8>>)> = match patch {
        Some(p) if !p.bucket_shards.is_empty() => p
            .bucket_shards
            .par_iter()
            .map(|(shard_id, opt_bytes)| {
                let compressed = match opt_bytes {
                    Some(raw) => Some(compress_zst_checksummed(raw)?),
                    None => None,
                };
                Ok((*shard_id, compressed))
            })
            .collect::<Result<Vec<_>, String>>()?,
        _ => Vec::new(),
    };

    let mut conn = Connection::open_with_flags(
        sidecar_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("open resolver-state.sqlite for patch: {e}"))?;
    conn.execute_batch(
        "PRAGMA busy_timeout = 5000;
         PRAGMA journal_mode = DELETE;
         PRAGMA synchronous = NORMAL;",
    )
    .map_err(|e| format!("configure resolver-state.sqlite for patch: {e}"))?;

    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| format!("begin resolver-state.sqlite patch tx: {e}"))?;

    let (magic, current_token): (Vec<u8>, String) = tx
        .query_row(
            "SELECT magic, token FROM resolver_meta WHERE singleton = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|e| format!("read resolver_meta before patch: {e}"))?;
    if magic.as_slice() != RESOLVER_INDEX_MAGIC {
        return Err("resolver-state.sqlite magic mismatch before patch".to_string());
    }
    if current_token != expected_token {
        return Err(format!(
            "resolver-state.sqlite token mismatch before patch: expected {expected_token}, found {current_token}"
        ));
    }

    if !compressed_files.is_empty() {
        let mut stmt = tx
            .prepare(
                "INSERT OR REPLACE INTO resolver_file_shards (file_path, digest_blob, shard_blob)
                 VALUES (?1, ?2, ?3)",
            )
            .map_err(|e| format!("prepare resolver_file_shards patch: {e}"))?;
        for (path, digest_blob, shard_blob) in compressed_files {
            stmt.execute(params![path, digest_blob, shard_blob])
                .map_err(|e| format!("patch resolver_file_shards: {e}"))?;
        }
    }

    if !compressed_shared.is_empty() {
        let mut upsert = tx
            .prepare(
                "INSERT OR REPLACE INTO resolver_shared_shards (table_id, shard_id, shard_blob)
                 VALUES (?1, ?2, ?3)",
            )
            .map_err(|e| format!("prepare resolver_shared_shards upsert: {e}"))?;
        let mut delete = tx
            .prepare("DELETE FROM resolver_shared_shards WHERE table_id = ?1 AND shard_id = ?2")
            .map_err(|e| format!("prepare resolver_shared_shards delete: {e}"))?;
        for (table_id, shard_id, opt_blob) in compressed_shared {
            match opt_blob {
                Some(blob) => {
                    upsert
                        .execute(params![i64::from(table_id), i64::from(shard_id), blob])
                        .map_err(|e| format!("upsert resolver_shared_shards: {e}"))?;
                }
                None => {
                    delete
                        .execute(params![i64::from(table_id), i64::from(shard_id)])
                        .map_err(|e| format!("delete resolver_shared_shards: {e}"))?;
                }
            }
        }
    }

    if !compressed_buckets.is_empty() {
        let mut upsert = tx
            .prepare(
                "INSERT OR REPLACE INTO resolver_bucket_shards (shard_id, shard_blob)
                 VALUES (?1, ?2)",
            )
            .map_err(|e| format!("prepare resolver_bucket_shards upsert: {e}"))?;
        let mut delete = tx
            .prepare("DELETE FROM resolver_bucket_shards WHERE shard_id = ?1")
            .map_err(|e| format!("prepare resolver_bucket_shards delete: {e}"))?;
        for (shard_id, opt_blob) in compressed_buckets {
            match opt_blob {
                Some(blob) => {
                    upsert
                        .execute(params![i64::from(shard_id), blob])
                        .map_err(|e| format!("upsert resolver_bucket_shards: {e}"))?;
                }
                None => {
                    delete
                        .execute(params![i64::from(shard_id)])
                        .map_err(|e| format!("delete resolver_bucket_shards: {e}"))?;
                }
            }
        }
    }

    if let Some(table_meta_blob) = compressed_table_meta {
        tx.execute(
            "UPDATE resolver_meta
                SET token = ?1, generation_id = ?2, table_meta_blob = ?3
              WHERE singleton = 1",
            params![new_token, i64::from(new_gen_id), table_meta_blob],
        )
        .map_err(|e| format!("update resolver_meta with table_meta: {e}"))?;
    } else {
        tx.execute(
            "UPDATE resolver_meta
                SET token = ?1, generation_id = ?2
              WHERE singleton = 1",
            params![new_token, i64::from(new_gen_id)],
        )
        .map_err(|e| format!("update resolver_meta token: {e}"))?;
    }

    tx.commit()
        .map_err(|e| format!("commit resolver-state.sqlite patch: {e}"))?;
    Ok(())
}

/// Fast O(1) pre-flight check verifying `resolver-state.sqlite` exists, is a
/// regular non-symlink file, and its `resolver_meta` row matches `magic`,
/// `expected_token`, and `expected_gen_id`.
#[cfg(feature = "parse")]
pub(crate) fn verify_indexed_resolver_sidecar(
    sidecar_path: &Path,
    expected_token: &str,
    expected_gen_id: u32,
) -> Result<(), String> {
    check_regular_non_symlink(sidecar_path)?;
    let conn = Connection::open_with_flags(
        sidecar_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("open resolver-state.sqlite for verify: {e}"))?;
    let (magic, token, gen_id): (Vec<u8>, String, i64) = conn
        .query_row(
            "SELECT magic, token, generation_id FROM resolver_meta WHERE singleton = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(|e| format!("read resolver_meta for verify: {e}"))?;
    if magic.as_slice() != RESOLVER_INDEX_MAGIC {
        return Err("resolver-state.sqlite magic mismatch".to_string());
    }
    if token != expected_token {
        return Err("resolver-state.sqlite token mismatch".to_string());
    }
    if gen_id != i64::from(expected_gen_id) {
        return Err(format!(
            "resolver-state.sqlite generation_id mismatch: expected {expected_gen_id}, found {gen_id}"
        ));
    }
    Ok(())
}

/// Pooled read-only SQLite backing store for [`Resolver::open_lazy`].
///
/// Each Rayon thread checks out a read-only `Connection` (with
/// `prepare_cached`) from a `Mutex<Vec<Connection>>` pool so concurrent
/// shard lookups never contend on SQLite I/O or zstd decompression, and all
/// file descriptors close deterministically when `Resolver` is dropped.
#[cfg(feature = "parse")]
pub struct SqliteResolverShardStore {
    path: PathBuf,
    pool: Mutex<Vec<Connection>>,
    bytes_read: AtomicU64,
}

#[cfg(feature = "parse")]
impl SqliteResolverShardStore {
    fn new(path: PathBuf, initial_bytes_read: u64) -> Self {
        Self {
            path,
            pool: Mutex::new(Vec::new()),
            bytes_read: AtomicU64::new(initial_bytes_read),
        }
    }

    fn checkout(&self) -> Result<Connection, String> {
        if let Ok(mut guard) = self.pool.lock() {
            if let Some(conn) = guard.pop() {
                return Ok(conn);
            }
        }
        let conn = Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| format!("open read-only resolver-state.sqlite: {e}"))?;
        let _ = conn.execute_batch(
            "PRAGMA busy_timeout = 5000;
             PRAGMA query_only = ON;
             PRAGMA cache_size = -1024;
             PRAGMA mmap_size = 0;",
        );
        Ok(conn)
    }

    fn checkin(&self, conn: Connection) {
        if let Ok(mut guard) = self.pool.lock() {
            if guard.len() < 4 {
                guard.push(conn);
            }
        }
    }
}

#[cfg(feature = "parse")]
impl ResolverShardStore for SqliteResolverShardStore {
    fn load_file_surface_digest(&self, file_path: &str) -> Result<Option<Vec<u8>>, String> {
        let conn = self.checkout()?;
        let res = (|| -> Result<Option<Vec<u8>>, String> {
            let mut stmt = conn
                .prepare_cached("SELECT digest_blob FROM resolver_file_shards WHERE file_path = ?1")
                .map_err(|e| format!("prepare digest query: {e}"))?;
            let blob: Option<Vec<u8>> = stmt
                .query_row(params![file_path], |row| row.get(0))
                .optional()
                .map_err(|e| format!("query digest_blob for {file_path}: {e}"))?;
            match blob {
                Some(compressed) => {
                    self.bytes_read
                        .fetch_add(compressed.len() as u64, Ordering::Relaxed);
                    Ok(Some(decompress_zst_checksummed(&compressed)?))
                }
                None => Ok(None),
            }
        })();
        self.checkin(conn);
        res
    }

    fn load_file_shard(&self, file_path: &str) -> Result<Option<Vec<u8>>, String> {
        let conn = self.checkout()?;
        let res = (|| -> Result<Option<Vec<u8>>, String> {
            let mut stmt = conn
                .prepare_cached("SELECT shard_blob FROM resolver_file_shards WHERE file_path = ?1")
                .map_err(|e| format!("prepare file shard query: {e}"))?;
            let blob: Option<Vec<u8>> = stmt
                .query_row(params![file_path], |row| row.get(0))
                .optional()
                .map_err(|e| format!("query file shard for {file_path}: {e}"))?;
            match blob {
                Some(compressed) => {
                    self.bytes_read
                        .fetch_add(compressed.len() as u64, Ordering::Relaxed);
                    Ok(Some(decompress_zst_checksummed(&compressed)?))
                }
                None => Ok(None),
            }
        })();
        self.checkin(conn);
        res
    }

    fn load_shared_shard(&self, table_id: u16, shard_id: u16) -> Result<Option<Vec<u8>>, String> {
        let conn = self.checkout()?;
        let res = (|| -> Result<Option<Vec<u8>>, String> {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT shard_blob FROM resolver_shared_shards
                      WHERE table_id = ?1 AND shard_id = ?2",
                )
                .map_err(|e| format!("prepare shared shard query: {e}"))?;
            let blob: Option<Vec<u8>> = stmt
                .query_row(params![i64::from(table_id), i64::from(shard_id)], |row| {
                    row.get(0)
                })
                .optional()
                .map_err(|e| format!("query shared shard ({table_id}, {shard_id}): {e}"))?;
            match blob {
                Some(compressed) => {
                    self.bytes_read
                        .fetch_add(compressed.len() as u64, Ordering::Relaxed);
                    Ok(Some(decompress_zst_checksummed(&compressed)?))
                }
                None => Ok(None),
            }
        })();
        self.checkin(conn);
        res
    }

    fn load_bucket_shard(&self, shard_id: u16) -> Result<Option<Vec<u8>>, String> {
        let conn = self.checkout()?;
        let res = (|| -> Result<Option<Vec<u8>>, String> {
            let mut stmt = conn
                .prepare_cached("SELECT shard_blob FROM resolver_bucket_shards WHERE shard_id = ?1")
                .map_err(|e| format!("prepare bucket shard query: {e}"))?;
            let blob: Option<Vec<u8>> = stmt
                .query_row(params![i64::from(shard_id)], |row| row.get(0))
                .optional()
                .map_err(|e| format!("query bucket shard {shard_id}: {e}"))?;
            match blob {
                Some(compressed) => {
                    self.bytes_read
                        .fetch_add(compressed.len() as u64, Ordering::Relaxed);
                    Ok(Some(decompress_zst_checksummed(&compressed)?))
                }
                None => Ok(None),
            }
        })();
        self.checkin(conn);
        res
    }

    fn bytes_read(&self) -> u64 {
        self.bytes_read.load(Ordering::Relaxed)
    }
}

/// Verify `resolver-state.sqlite` metadata and open a lazily loaded [`Resolver`]
/// backed by [`SqliteResolverShardStore`].
#[cfg(feature = "parse")]
pub(crate) fn open_lazy_resolver(
    sidecar_path: &Path,
    expected_token: &str,
    expected_gen_id: u32,
    manifests: &devmap_extract::ProjectManifests,
) -> Result<Resolver, String> {
    check_regular_non_symlink(sidecar_path)?;
    let conn = Connection::open_with_flags(
        sidecar_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("open resolver-state.sqlite: {e}"))?;
    let _ = conn.execute_batch(
        "PRAGMA busy_timeout = 5000;
         PRAGMA query_only = ON;
         PRAGMA cache_size = -1024;
         PRAGMA mmap_size = 0;",
    );
    let (magic, token, gen_id, header_blob, table_meta_blob): (
        Vec<u8>,
        String,
        i64,
        Vec<u8>,
        Option<Vec<u8>>,
    ) = conn
        .query_row(
            "SELECT magic, token, generation_id, header_blob, table_meta_blob
               FROM resolver_meta WHERE singleton = 1",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .map_err(|e| format!("read resolver_meta: {e}"))?;
    if magic.as_slice() != RESOLVER_INDEX_MAGIC {
        return Err("resolver-state.sqlite magic mismatch".to_string());
    }
    if token != expected_token {
        return Err(format!(
            "resolver-state.sqlite token mismatch: expected {expected_token}, found {token}"
        ));
    }
    if gen_id != i64::from(expected_gen_id) {
        return Err(format!(
            "resolver-state.sqlite generation_id mismatch: expected {expected_gen_id}, found {gen_id}"
        ));
    }

    let initial_bytes =
        header_blob.len() as u64 + table_meta_blob.as_ref().map_or(0, |b| b.len() as u64);
    let header_bytes = decompress_zst_checksummed(&header_blob)?;
    drop(header_blob);
    let table_meta_bytes = match table_meta_blob {
        Some(b) => {
            let decoded = decompress_zst_checksummed(&b)?;
            drop(b);
            Some(decoded)
        }
        None => None,
    };

    let store = Arc::new(SqliteResolverShardStore::new(
        sidecar_path.to_path_buf(),
        initial_bytes,
    ));
    // Seed the pool with the connection we already opened.
    store.checkin(conn);

    let resolver =
        Resolver::open_lazy(&header_bytes, table_meta_bytes.as_deref(), store, manifests);
    drop(header_bytes);
    drop(table_meta_bytes);
    resolver
}
