//! Remote `devmap` store/CSR cache CLI (`devmap cache pack|unpack|status|push|pull`).
//!
//! Security & fail-closed invariants:
//! - `GITPULSE_RELAY_TOKEN` is read exclusively from the environment (never argv)
//!   and is never logged or echoed. For HTTPS requests via `curl`, the bearer
//!   header travels through a mode-0600 temporary `--config` file deleted on drop.
//! - Plain `http://` is permitted only for loopback hosts (`127.0.0.1`,
//!   `localhost`, `[::1]`) for local development and tests; remote endpoints
//!   must use `https://`.
//! - `unpack` fails closed on schema version mismatch, format version mismatch,
//!   SHA-256 mismatch, undeclared archive files, symlinks, hardlinks, `..` or
//!   absolute paths, compressed archives exceeding 512 MiB, or uncompressed
//!   payloads exceeding 2 GiB (or `DEVMAP_CACHE_MAX_UNCOMPRESSED_BYTES`).
//! - Unpacked SQLite stores are staged beside the target, verified, rebound to
//!   the target repository root, and swapped atomically under the store's writer
//!   lock.

use std::collections::BTreeMap;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use clap::Subcommand;
use devmap_extract::paths::{csr_path_for_store, state_dir};
use devmap_resolve::resolver::{resolution_reuse_dir_name, RESOLUTION_REUSE_EPOCH};
use devmap_store::seed::{self, SQLITE_SIDECARS};
use devmap_store::{current_git_head, strip, Store, CURRENT_SCHEMA_VERSION};
use sha2::{Digest, Sha256};

use crate::cache_archive::{
    decrypt_cache_archive, encrypt_cache_archive, gzip_compress, hmac_sha256_raw,
    is_dmc1_container, is_dmc2_container, is_encrypted_container, unpack_dmc2_tar_zstd_streaming,
    unpack_tar_gz_strict, validate_archive_entry_path, write_tar_bounded, zeroize_bytes,
    Dmc2TarZstdWriter, SecretBytes, CACHE_FORMAT_VERSION, DMC2_DEFAULT_CHUNK_SIZE,
    MAX_COMPRESSED_ARCHIVE_BYTES, MAX_DMC2_COMPRESSED_BYTES, MAX_DMC2_UNCOMPRESSED_BYTES,
    MAX_UNCOMPRESSED_ARCHIVE_BYTES,
};
use crate::cli::{root_parser, Cli};
use crate::output::{emit_json, ensure_parent};
use crate::sha256::sha256_hex;

/// Environment variable carrying the GitPulse Relay bearer token (never argv).
pub const RELAY_TOKEN_ENV: &str = "GITPULSE_RELAY_TOKEN";
/// Optional environment variable carrying the default GitPulse Relay base URL.
pub const RELAY_URL_ENV: &str = "GITPULSE_RELAY_URL";
/// Optional environment variable carrying a shared team HMAC-SHA256 signing key
/// for verifying cache manifest provenance on unpack/pull (C8).
pub const CACHE_SIGNING_KEY_ENV: &str = "DEVMAP_CACHE_SIGNING_KEY";
/// Environment variable carrying the E2EE cache encryption key (read strictly
/// from env, never argv, zeroized after use). Required for remote push/pull.
pub const CACHE_ENCRYPTION_KEY_ENV: &str = "DEVMAP_CACHE_ENCRYPTION_KEY";
/// Optional environment variable allowing operators to lower or tune the
/// uncompressed cache payload ceiling within `1..=MAX_UNCOMPRESSED_ARCHIVE_BYTES`
/// (legacy DMC1 / `.tar.gz`, and DMC2 below its own ceiling).
pub const CACHE_MAX_UNCOMPRESSED_BYTES_ENV: &str = "DEVMAP_CACHE_MAX_UNCOMPRESSED_BYTES";
/// Optional environment variable selecting the container format written by
/// `devmap cache pack` and `devmap cache push` (`dmc1` or `dmc2`; default `dmc2`).
pub const CACHE_FORMAT_ENV: &str = "DEVMAP_CACHE_FORMAT";

/// Encrypted container format written by `devmap cache pack` / `push`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum CacheContainerFormat {
    Dmc1,
    Dmc2,
}

impl CacheContainerFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dmc1 => "dmc1",
            Self::Dmc2 => "dmc2",
        }
    }
}

fn resolve_cache_container_format(
    explicit: Option<CacheContainerFormat>,
) -> Result<CacheContainerFormat> {
    if let Some(fmt) = explicit {
        return Ok(fmt);
    }
    match std::env::var(CACHE_FORMAT_ENV) {
        Err(std::env::VarError::NotPresent) => Ok(CacheContainerFormat::Dmc2),
        Err(std::env::VarError::NotUnicode(_)) => {
            bail!("{CACHE_FORMAT_ENV} must be valid UTF-8")
        }
        Ok(raw) => {
            let trimmed = raw.trim().to_ascii_lowercase();
            match trimmed.as_str() {
                "" | "dmc2" => Ok(CacheContainerFormat::Dmc2),
                "dmc1" => Ok(CacheContainerFormat::Dmc1),
                other => bail!(
                    "unsupported {CACHE_FORMAT_ENV} value {other:?} (expected \"dmc1\" or \"dmc2\")"
                ),
            }
        }
    }
}

/// Scope for remote relay cache bundles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum CacheScope {
    Account,
    Space,
}

impl CacheScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Account => "account",
            Self::Space => "space",
        }
    }
}

const MANIFEST_ENTRY_NAME: &str = "manifest.json";
const DB_ENTRY_NAME: &str = "devmap.sqlite";
const CSR_ENTRY_NAME: &str = "devmap.sqlite.csr";
const ARTIFACTS_ENTRY_NAME: &str = "devmap.sqlite.artifacts.json";
const CACHE_STATE_FILE: &str = "cache_state.json";

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(clap::Args)]
#[group(id = "Cache")]
pub(crate) struct Args {
    #[command(subcommand)]
    pub(crate) action: CacheAction,
}

#[derive(Subcommand)]
pub(crate) enum CacheAction {
    /// Pack the local store and CSR/extract-cache sidecars into an encrypted DMC2/DMC1
    /// (or local `--allow-plaintext` `.tar.gz`) archive.
    Pack {
        /// Destination archive path (.dmc2 / .dmc1 / .tar.gz).
        #[arg(long, value_parser = root_parser())]
        out: PathBuf,
        /// Optional explicit 64-hex repository hash (defaults to SHA-256 of canonical repo root).
        #[arg(long)]
        repo_hash: Option<String>,
        /// Include what string literals say, and the resolver's caches, in the archive.
        /// By default both are left out so possible secrets in source literals are never exported.
        #[arg(long, default_value_t = false)]
        include_literals: bool,
        /// Allow writing an unencrypted local-only `.tar.gz` when `DEVMAP_CACHE_ENCRYPTION_KEY` is unset.
        #[arg(long, default_value_t = false)]
        allow_plaintext: bool,
        /// Encrypted container format (`dmc2` streaming zstd+chunked AEAD, or legacy `dmc1`).
        /// Falls back to DEVMAP_CACHE_FORMAT (default: dmc2).
        #[arg(long, value_enum)]
        format: Option<CacheContainerFormat>,
    },
    /// Verify and atomically unpack an encrypted DMC1 (or `--allow-plaintext` `.tar.gz`)
    /// cache archive into this repository's store.
    Unpack {
        /// Source archive path.
        #[arg(long = "in", value_parser = root_parser())]
        input: PathBuf,
        /// Optional explicit 64-hex repository hash expected in manifest.json.
        #[arg(long)]
        repo_hash: Option<String>,
        /// Allow unpacking a cache whose manifest repo_root_hash differs from this repository.
        #[arg(long, default_value_t = false)]
        allow_foreign_repo: bool,
        /// Refuse unpacking unless manifest git_head exactly matches this checkout's HEAD.
        #[arg(long, default_value_t = false)]
        require_git_head: bool,
        /// Allow unpacking an unencrypted local-only `.tar.gz` archive (forbidden for remote pull).
        #[arg(long, default_value_t = false)]
        allow_plaintext: bool,
    },
    /// Report local store cache readiness, schema version, and relay auth availability.
    Status {
        /// Optional explicit 64-hex repository hash.
        #[arg(long)]
        repo_hash: Option<String>,
    },
    /// Pack and push the local cache bundle via GitPulse Relay presigned R2 URL.
    Push {
        /// GitPulse Relay base URL (https://..., or http://127.0.0.1:... for local tests).
        /// Falls back to GITPULSE_RELAY_URL when omitted.
        #[arg(long)]
        relay_url: Option<String>,
        /// Cache scope: `account` or `space` (inferred from `--space-id` when omitted).
        #[arg(long, value_enum)]
        scope: Option<CacheScope>,
        /// Optional Space ID for team-scoped cache sharing (required when `--scope space`).
        #[arg(long)]
        space_id: Option<String>,
        /// Optional explicit 64-hex repository hash.
        #[arg(long)]
        repo_hash: Option<String>,
        /// Explicitly opt in to uploading indexed string literals in plaintext (stripped by default).
        #[arg(long, default_value_t = false)]
        include_literals: bool,
        /// Encrypted container format (`dmc2` streaming zstd+chunked AEAD, or legacy `dmc1`).
        /// Falls back to DEVMAP_CACHE_FORMAT (default: dmc2).
        #[arg(long, value_enum)]
        format: Option<CacheContainerFormat>,
    },
    /// Pull, verify SHA-256, and atomically unpack a cache bundle via GitPulse Relay.
    Pull {
        /// GitPulse Relay base URL (https://..., or http://127.0.0.1:... for local tests).
        /// Falls back to GITPULSE_RELAY_URL when omitted.
        #[arg(long)]
        relay_url: Option<String>,
        /// Cache scope: `account` or `space` (inferred from `--space-id` when omitted).
        #[arg(long, value_enum)]
        scope: Option<CacheScope>,
        /// Optional Space ID for team-scoped cache sharing (required when `--scope space`).
        #[arg(long)]
        space_id: Option<String>,
        /// Expected 64-hex SHA-256 digest of the remote cache archive.
        /// When omitted, resolves the latest digest automatically via the relay.
        #[arg(long)]
        digest: Option<String>,
        /// Optional explicit 64-hex repository hash.
        #[arg(long)]
        repo_hash: Option<String>,
        /// Allow unpacking a cache whose manifest repo_root_hash differs from this repository.
        #[arg(long, default_value_t = false)]
        allow_foreign_repo: bool,
        /// Refuse unpacking unless manifest git_head exactly matches this checkout's HEAD.
        #[arg(long, default_value_t = false)]
        require_git_head: bool,
    },
}

/// Manifest embedded inside every `devmap cache` archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheManifest {
    pub format_version: u32,
    pub schema_version: i32,
    pub extraction_schema_version: String,
    pub resolution_reuse_epoch: Option<String>,
    pub resolution_reuse_dir: Option<String>,
    pub repo_root_hash: String,
    pub git_head: String,
    pub entries: Vec<CacheManifestEntry>,
    pub manifest_hmac: Option<String>,
}

impl CacheManifest {
    fn canonical_unsigned_bytes(&self) -> Result<Vec<u8>> {
        let entries: Vec<serde_json::Value> = self
            .entries
            .iter()
            .map(|e| {
                serde_json::json!({
                    "path": e.path,
                    "size": e.size,
                    "sha256": e.sha256,
                })
            })
            .collect();
        let mut obj = serde_json::Map::new();
        obj.insert(
            "format_version".into(),
            serde_json::json!(self.format_version),
        );
        obj.insert(
            "schema_version".into(),
            serde_json::json!(self.schema_version),
        );
        obj.insert(
            "extraction_schema_version".into(),
            serde_json::json!(self.extraction_schema_version),
        );
        if let Some(epoch) = &self.resolution_reuse_epoch {
            obj.insert("resolution_reuse_epoch".into(), serde_json::json!(epoch));
        }
        if let Some(dir) = &self.resolution_reuse_dir {
            obj.insert("resolution_reuse_dir".into(), serde_json::json!(dir));
        }
        obj.insert(
            "repo_root_hash".into(),
            serde_json::json!(self.repo_root_hash),
        );
        obj.insert("git_head".into(), serde_json::json!(self.git_head));
        obj.insert("entries".into(), serde_json::Value::Array(entries));
        Ok(serde_json::to_vec(&serde_json::Value::Object(obj))?)
    }

    fn to_json_value(&self) -> serde_json::Value {
        let entries: Vec<serde_json::Value> = self
            .entries
            .iter()
            .map(|e| {
                serde_json::json!({
                    "path": e.path,
                    "size": e.size,
                    "sha256": e.sha256,
                })
            })
            .collect();
        let mut obj = serde_json::Map::new();
        obj.insert(
            "format_version".into(),
            serde_json::json!(self.format_version),
        );
        obj.insert(
            "schema_version".into(),
            serde_json::json!(self.schema_version),
        );
        obj.insert(
            "extraction_schema_version".into(),
            serde_json::json!(self.extraction_schema_version),
        );
        if let Some(epoch) = &self.resolution_reuse_epoch {
            obj.insert("resolution_reuse_epoch".into(), serde_json::json!(epoch));
        }
        if let Some(dir) = &self.resolution_reuse_dir {
            obj.insert("resolution_reuse_dir".into(), serde_json::json!(dir));
        }
        obj.insert(
            "repo_root_hash".into(),
            serde_json::json!(self.repo_root_hash),
        );
        obj.insert("git_head".into(), serde_json::json!(self.git_head));
        obj.insert("entries".into(), serde_json::Value::Array(entries));
        if let Some(mac) = &self.manifest_hmac {
            obj.insert("manifest_hmac".into(), serde_json::json!(mac));
        }
        serde_json::Value::Object(obj)
    }

    fn from_json_slice(bytes: &[u8]) -> Result<Self> {
        let v: serde_json::Value =
            serde_json::from_slice(bytes).context("cache archive manifest.json is malformed")?;
        let obj = v
            .as_object()
            .ok_or_else(|| anyhow!("manifest.json must be a JSON object"))?;
        let format_version = obj
            .get("format_version")
            .and_then(|x| x.as_u64())
            .ok_or_else(|| anyhow!("manifest.json missing integer format_version"))?
            as u32;
        let schema_version = obj
            .get("schema_version")
            .and_then(|x| x.as_i64())
            .ok_or_else(|| anyhow!("manifest.json missing integer schema_version"))?
            as i32;
        let extraction_schema_version = obj
            .get("extraction_schema_version")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string();
        let resolution_reuse_epoch = match obj.get("resolution_reuse_epoch") {
            None | Some(serde_json::Value::Null) => None,
            Some(v) => Some(
                v.as_str()
                    .ok_or_else(|| {
                        anyhow!("manifest.json resolution_reuse_epoch must be a string")
                    })?
                    .to_string(),
            ),
        };
        let resolution_reuse_dir = match obj.get("resolution_reuse_dir") {
            None | Some(serde_json::Value::Null) => None,
            Some(v) => Some(
                v.as_str()
                    .ok_or_else(|| anyhow!("manifest.json resolution_reuse_dir must be a string"))?
                    .to_string(),
            ),
        };
        let repo_root_hash = obj
            .get("repo_root_hash")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string();
        let git_head = obj
            .get("git_head")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string();
        let manifest_hmac = obj
            .get("manifest_hmac")
            .and_then(|x| x.as_str())
            .map(str::to_string);
        let raw_entries = obj
            .get("entries")
            .and_then(|x| x.as_array())
            .ok_or_else(|| anyhow!("manifest.json missing entries array"))?;
        let mut entries = Vec::with_capacity(raw_entries.len());
        for item in raw_entries {
            let eobj = item
                .as_object()
                .ok_or_else(|| anyhow!("manifest.json entry must be an object"))?;
            let path = eobj
                .get("path")
                .and_then(|x| x.as_str())
                .ok_or_else(|| anyhow!("manifest entry missing path"))?
                .to_string();
            let size = eobj
                .get("size")
                .and_then(|x| x.as_u64())
                .ok_or_else(|| anyhow!("manifest entry missing size"))?;
            let sha256 = eobj
                .get("sha256")
                .and_then(|x| x.as_str())
                .ok_or_else(|| anyhow!("manifest entry missing sha256"))?
                .to_string();
            entries.push(CacheManifestEntry { path, size, sha256 });
        }
        Ok(Self {
            format_version,
            schema_version,
            extraction_schema_version,
            resolution_reuse_epoch,
            resolution_reuse_dir,
            repo_root_hash,
            git_head,
            entries,
            manifest_hmac,
        })
    }
}

/// Pure-Rust RFC 2104 HMAC-SHA256 hex digest using `cache_archive::hmac_sha256_raw`.
fn hmac_sha256_hex(key: &[u8], data: &[u8]) -> String {
    let tag = hmac_sha256_raw(key, data);
    let mut hex = String::with_capacity(64);
    for byte in tag {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn constant_time_eq_hex(a: &str, b: &str) -> bool {
    crate::cache_archive::constant_time_eq(a.as_bytes(), b.as_bytes())
}

fn decode_std_base64_32(input: &[u8]) -> Option<[u8; 32]> {
    if input.len() != 44 || input[43] != b'=' {
        return None;
    }
    let val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = [0u8; 32];
    for (idx, chunk) in input[..40].as_chunks::<4>().0.iter().enumerate() {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        let c = val(chunk[2])?;
        let d = val(chunk[3])?;
        out[idx * 3] = (a << 2) | (b >> 4);
        out[idx * 3 + 1] = ((b & 0x0f) << 4) | (c >> 2);
        out[idx * 3 + 2] = ((c & 0x03) << 6) | d;
    }
    let a = val(input[40])?;
    let b = val(input[41])?;
    let c = val(input[42])?;
    // 32 bytes => 256 bits; 43rd sextet carries 4 data bits + 2 zero pad bits.
    if c & 0x03 != 0 {
        zeroize_bytes(&mut out);
        return None;
    }
    out[30] = (a << 2) | (b >> 4);
    out[31] = ((b & 0x0f) << 4) | (c >> 2);
    Some(out)
}

fn parse_cache_encryption_key_bytes(raw: &mut [u8]) -> Result<Option<SecretBytes>> {
    let start = raw
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(raw.len());
    let end = raw
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(0, |idx| idx + 1);
    if start >= end {
        zeroize_bytes(raw);
        return Ok(None);
    }
    let trimmed = &raw[start..end];
    if trimmed.iter().any(|&b| b <= 0x1f || b == 0x7f) {
        zeroize_bytes(raw);
        bail!("{CACHE_ENCRYPTION_KEY_ENV} contains invalid control characters");
    }
    let secret = if let Some(mut decoded32) = decode_std_base64_32(trimmed) {
        let s = SecretBytes::new(decoded32.to_vec());
        zeroize_bytes(&mut decoded32);
        s
    } else {
        SecretBytes::new(trimmed.to_vec())
    };
    zeroize_bytes(raw);
    Ok(Some(secret))
}

fn read_optional_cache_encryption_key() -> Result<Option<SecretBytes>> {
    match std::env::var(CACHE_ENCRYPTION_KEY_ENV) {
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            bail!("{CACHE_ENCRYPTION_KEY_ENV} must be valid UTF-8")
        }
        Ok(val) => {
            let mut raw = val.into_bytes();
            parse_cache_encryption_key_bytes(&mut raw)
        }
    }
}

fn require_cache_encryption_key() -> Result<SecretBytes> {
    read_optional_cache_encryption_key()?.ok_or_else(|| {
        anyhow!(
            "{CACHE_ENCRYPTION_KEY_ENV} environment variable is required for remote cache push/pull (missing or empty; keys are never accepted via CLI flags)"
        )
    })
}

/// Integrity record for one payload file inside a cache archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheManifestEntry {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone)]
struct LocalCacheState {
    last_digest: String,
    schema_version: i32,
    repo_root_hash: String,
}

#[derive(Debug, Clone)]
struct PresignRequest {
    scope: String,
    space_id: Option<String>,
    repo_hash: String,
    schema_version: i32,
    digest: Option<String>,
    action: String,
    bytes: Option<u64>,
}

impl PresignRequest {
    fn to_json_bytes(&self) -> Result<Vec<u8>> {
        let mut map = serde_json::Map::new();
        map.insert(
            "scope".into(),
            serde_json::Value::String(self.scope.clone()),
        );
        if let Some(sid) = &self.space_id {
            map.insert("space_id".into(), serde_json::Value::String(sid.clone()));
        }
        map.insert(
            "repo_hash".into(),
            serde_json::Value::String(self.repo_hash.clone()),
        );
        map.insert(
            "schema_version".into(),
            serde_json::Value::Number(self.schema_version.into()),
        );
        if let Some(d) = &self.digest {
            map.insert("digest".into(), serde_json::Value::String(d.clone()));
        }
        map.insert(
            "action".into(),
            serde_json::Value::String(self.action.clone()),
        );
        if let Some(b) = self.bytes {
            map.insert("bytes".into(), serde_json::Value::Number(b.into()));
        }
        Ok(serde_json::to_vec(&serde_json::Value::Object(map))?)
    }
}

#[derive(Debug, Clone)]
struct PresignResponse {
    url: String,
    method: Option<String>,
    key: Option<String>,
    headers: BTreeMap<String, String>,
    digest: Option<String>,
    sha256: Option<String>,
}

impl PresignResponse {
    fn from_json_slice(bytes: &[u8]) -> Result<Self> {
        let v: serde_json::Value = serde_json::from_slice(bytes)
            .context("invalid JSON response from relay presign endpoint")?;
        let obj = v
            .as_object()
            .ok_or_else(|| anyhow!("presign response must be a JSON object"))?;
        let url = obj
            .get("url")
            .and_then(|x| x.as_str())
            .ok_or_else(|| anyhow!("presign response missing url"))?
            .to_string();
        let method = obj
            .get("method")
            .and_then(|x| x.as_str())
            .map(str::to_string);
        let key = obj
            .get("key")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let mut headers = BTreeMap::new();
        if let Some(hmap) = obj.get("headers").and_then(|x| x.as_object()) {
            for (k, val) in hmap {
                if let Some(s) = val.as_str() {
                    headers.insert(k.clone(), s.to_string());
                }
            }
        }
        let digest = obj
            .get("digest")
            .and_then(|x| x.as_str())
            .map(str::to_string);
        let sha256 = obj
            .get("sha256")
            .and_then(|x| x.as_str())
            .map(str::to_string);
        Ok(Self {
            url,
            method,
            key,
            headers,
            digest,
            sha256,
        })
    }
}

#[derive(Debug, Clone)]
struct PublishLatestRequest {
    scope: String,
    space_id: Option<String>,
    repo_hash: String,
    schema_version: i32,
    digest: String,
    head_sha: String,
    bytes: u64,
    key: String,
}

impl PublishLatestRequest {
    fn to_json_bytes(&self) -> Result<Vec<u8>> {
        let mut map = serde_json::Map::new();
        map.insert(
            "scope".into(),
            serde_json::Value::String(self.scope.clone()),
        );
        if let Some(sid) = &self.space_id {
            map.insert("space_id".into(), serde_json::Value::String(sid.clone()));
        }
        map.insert(
            "repo_hash".into(),
            serde_json::Value::String(self.repo_hash.clone()),
        );
        map.insert(
            "schema_version".into(),
            serde_json::Value::Number(self.schema_version.into()),
        );
        map.insert(
            "digest".into(),
            serde_json::Value::String(self.digest.clone()),
        );
        map.insert(
            "head_sha".into(),
            serde_json::Value::String(self.head_sha.clone()),
        );
        map.insert("bytes".into(), serde_json::Value::Number(self.bytes.into()));
        map.insert("key".into(), serde_json::Value::String(self.key.clone()));
        Ok(serde_json::to_vec(&serde_json::Value::Object(map))?)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LatestPointerResponse {
    scope: String,
    space_id: Option<String>,
    repo_hash: String,
    schema_version: i32,
    digest: String,
    head_sha: String,
    bytes: u64,
    key: String,
    updated_at: String,
}

impl LatestPointerResponse {
    fn from_json_slice(bytes: &[u8]) -> Result<Self> {
        let v: serde_json::Value = serde_json::from_slice(bytes)
            .context("invalid JSON response from relay latest endpoint")?;
        let obj = v
            .as_object()
            .ok_or_else(|| anyhow!("latest cache response must be a JSON object"))?;
        let scope = obj
            .get("scope")
            .and_then(|x| x.as_str())
            .ok_or_else(|| anyhow!("latest cache response missing scope"))?
            .trim()
            .to_string();
        let space_id = obj
            .get("space_id")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let raw_repo_hash = obj
            .get("repo_hash")
            .and_then(|x| x.as_str())
            .ok_or_else(|| anyhow!("latest cache response missing repo_hash"))?;
        let repo_hash = validate_hex64(raw_repo_hash, "relay latest repo_hash")?;
        let schema_version = obj
            .get("schema_version")
            .and_then(|x| x.as_i64())
            .ok_or_else(|| anyhow!("latest cache response missing integer schema_version"))?
            as i32;
        let raw_digest = obj
            .get("digest")
            .and_then(|x| x.as_str())
            .ok_or_else(|| anyhow!("latest cache response missing digest"))?;
        let digest = validate_hex64(raw_digest, "relay latest digest")?;
        let head_sha = obj
            .get("head_sha")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        let bytes = obj
            .get("bytes")
            .and_then(|x| x.as_u64())
            .ok_or_else(|| anyhow!("latest cache response missing integer bytes"))?;
        let key = obj
            .get("key")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        let updated_at = obj
            .get("updated_at")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        Ok(Self {
            scope,
            space_id,
            repo_hash,
            schema_version,
            digest,
            head_sha,
            bytes,
            key,
            updated_at,
        })
    }
}

/// Unpack provenance and encryption options.
#[derive(Debug, Clone, Default)]
pub struct UnpackOptions {
    pub expected_repo_hash: Option<String>,
    pub allow_foreign_repo: bool,
    pub require_git_head: bool,
    pub allow_plaintext: bool,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> Result<()> {
    let root = resolve_repo_root(cli)?;
    let db_path = cli.db();
    match &args.action {
        CacheAction::Pack {
            out,
            repo_hash,
            include_literals,
            allow_plaintext,
            format,
        } => {
            let repo_root_hash = resolve_repo_hash(&root, repo_hash.as_deref())?;
            let container_format = resolve_cache_container_format(*format)?;
            let enc_key = read_optional_cache_encryption_key()?;
            ensure_parent(out)?;
            let parent = out.parent().unwrap_or_else(|| Path::new("."));
            let name = out
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("cache.dmc2");
            let tmp_out = parent.join(format!(".{name}.tmp-{}", next_unique_suffix()));
            let _tmp_guard = FileCleanupGuard(tmp_out.clone());
            let (manifest, archive_bytes_len, archive_sha256) = pack_store_to_file_inner(
                &root,
                &db_path,
                &repo_root_hash,
                *include_literals,
                enc_key.as_ref(),
                *allow_plaintext,
                container_format,
                &tmp_out,
            )?;
            let magic = read_magic4(&tmp_out)?;
            let encrypted = is_encrypted_container(&magic);
            std::fs::rename(&tmp_out, out)
                .with_context(|| format!("cannot place {} atomically", out.display()))?;
            let payload = serde_json::json!({
                "action": "pack",
                "out": out,
                "bytes": archive_bytes_len,
                "sha256": archive_sha256,
                "encrypted": encrypted,
                "container_format": if is_dmc2_container(&magic) { "dmc2" } else if is_dmc1_container(&magic) { "dmc1" } else { "plaintext" },
                "schema_version": manifest.schema_version,
                "format_version": manifest.format_version,
                "resolution_reuse_epoch": manifest.resolution_reuse_epoch,
                "resolution_reuse_dir": manifest.resolution_reuse_dir,
                "repo_root_hash": manifest.repo_root_hash,
                "git_head": manifest.git_head,
                "literals_stripped": !include_literals,
                "entries": manifest.to_json_value()["entries"],
            });
            if cli.json {
                emit_json(cli, &payload)?;
            } else {
                outln!(
                    "packed {} ({} bytes, sha256 {}, encrypted={}, {} entries, schema {})",
                    out.display(),
                    archive_bytes_len,
                    &archive_sha256[..12],
                    encrypted,
                    manifest.entries.len(),
                    manifest.schema_version
                );
            }
        }
        CacheAction::Unpack {
            input,
            repo_hash,
            allow_foreign_repo,
            require_git_head,
            allow_plaintext,
        } => {
            let meta = std::fs::metadata(input)
                .with_context(|| format!("cannot inspect cache archive {}", input.display()))?;
            ensure!(
                meta.is_file(),
                "cache archive {} is not a regular file",
                input.display()
            );
            let magic = read_magic4(input)?;
            let encrypted = is_encrypted_container(&magic);
            let max_input = if is_dmc2_container(&magic) {
                MAX_DMC2_COMPRESSED_BYTES
            } else {
                MAX_COMPRESSED_ARCHIVE_BYTES as u64
            };
            ensure!(
                meta.len() <= max_input,
                "cache archive {} ({} bytes) exceeds maximum allowed size of {} bytes",
                input.display(),
                meta.len(),
                max_input
            );
            let expected_repo_hash = Some(resolve_repo_hash(&root, repo_hash.as_deref())?);
            let (_, archive_sha256) = sha256_file_streaming(input)?;
            let enc_key = read_optional_cache_encryption_key()?;
            let manifest = unpack_file_into_store_inner(
                &root,
                &db_path,
                input,
                &UnpackOptions {
                    expected_repo_hash,
                    allow_foreign_repo: *allow_foreign_repo,
                    require_git_head: *require_git_head,
                    allow_plaintext: *allow_plaintext,
                },
                enc_key.as_ref(),
            )?;
            let local_head = current_git_head(&root).unwrap_or_default();
            let git_head_matches = !local_head.is_empty() && local_head == manifest.git_head;
            let local_reuse_epoch = devmap_resolve::resolver::RESOLUTION_REUSE_EPOCH;
            let local_reuse_dir = devmap_resolve::resolver::resolution_reuse_dir_name();
            let reuse_epoch_matches =
                manifest_reuse_epoch_matches(&manifest, local_reuse_epoch, &local_reuse_dir);
            let payload = serde_json::json!({
                "action": "unpack",
                "in": input,
                "db_path": db_path,
                "sha256": archive_sha256,
                "encrypted": encrypted,
                "schema_version": manifest.schema_version,
                "format_version": manifest.format_version,
                "resolution_reuse_epoch": manifest.resolution_reuse_epoch,
                "resolution_reuse_dir": manifest.resolution_reuse_dir,
                "resolution_reuse_epoch_matches": reuse_epoch_matches,
                "repo_root_hash": manifest.repo_root_hash,
                "git_head": manifest.git_head,
                "git_head_matches": git_head_matches,
                "entries_restored": manifest.entries.len(),
            });
            if cli.json {
                emit_json(cli, &payload)?;
            } else {
                outln!(
                    "unpacked {} into {} (schema {}, encrypted={}, {} entries, head_match={}, reuse_epoch_match={})",
                    input.display(),
                    db_path.display(),
                    manifest.schema_version,
                    encrypted,
                    manifest.entries.len(),
                    git_head_matches,
                    reuse_epoch_matches
                );
                if !reuse_epoch_matches {
                    outln!(
                        "notice: cache archive resolver reuse epoch ({:?}, dir {:?}) differs from local ({}, {}); local resolution will rebuild the reuse cache",
                        manifest.resolution_reuse_epoch,
                        manifest.resolution_reuse_dir,
                        local_reuse_epoch,
                        local_reuse_dir
                    );
                }
            }
        }
        CacheAction::Status { repo_hash } => {
            let repo_root_hash = resolve_repo_hash(&root, repo_hash.as_deref())?;
            let git_head = current_git_head(&root).unwrap_or_default();
            let db_meta = std::fs::symlink_metadata(&db_path).ok();
            let db_present = db_meta.as_ref().is_some_and(|m| m.is_file());
            let db_bytes = db_meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let csr_path = csr_path_for_store(&db_path);
            let csr_meta = std::fs::symlink_metadata(&csr_path).ok();
            let csr_present = csr_meta.as_ref().is_some_and(|m| m.is_file());
            let csr_bytes = csr_meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let generation = if db_present {
                Store::open_existing(&db_path)
                    .ok()
                    .flatten()
                    .and_then(|s| s.status(&db_path.display().to_string()).ok())
                    .and_then(|st| st.latest_generation)
            } else {
                None
            };
            let relay_token_present = std::env::var(RELAY_TOKEN_ENV)
                .ok()
                .is_some_and(|v| !v.trim().is_empty());
            let encryption_key_configured =
                read_optional_cache_encryption_key().is_ok_and(|k| k.is_some());
            let last_state = read_local_cache_state(&root);
            let payload = serde_json::json!({
                "db_path": db_path,
                "db_present": db_present,
                "db_bytes": db_bytes,
                "csr_present": csr_present,
                "csr_bytes": csr_bytes,
                "schema_version": CURRENT_SCHEMA_VERSION,
                "format_version": CACHE_FORMAT_VERSION,
                "repo_root_hash": repo_root_hash,
                "git_head": git_head,
                "generation": generation,
                "relay_token_configured": relay_token_present,
                "encryption_key_configured": encryption_key_configured,
                "last_pushed_digest": last_state.map(|s| s.last_digest),
            });
            if cli.json {
                emit_json(cli, &payload)?;
            } else {
                outln!(
                    "db={} present={} ({} bytes) csr={} ({} bytes) schema={} repo_hash={} relay_token={} encryption_key={}",
                    db_path.display(),
                    db_present,
                    db_bytes,
                    csr_present,
                    csr_bytes,
                    CURRENT_SCHEMA_VERSION,
                    &repo_root_hash[..12],
                    if relay_token_present { "set" } else { "unset" },
                    if encryption_key_configured { "set" } else { "unset" }
                );
            }
        }
        CacheAction::Push {
            relay_url,
            scope,
            space_id,
            repo_hash,
            include_literals,
            format,
        } => {
            let token = read_relay_token()?;
            let resolved_relay_url = resolve_relay_url(relay_url.as_deref())?;
            let repo_root_hash = resolve_repo_hash(&root, repo_hash.as_deref())?;
            let container_format = resolve_cache_container_format(*format)?;
            let report = push_cache_opts_with_format(
                &root,
                &db_path,
                &resolved_relay_url,
                *scope,
                space_id.as_deref(),
                &repo_root_hash,
                &token,
                *include_literals,
                container_format,
            )?;
            let payload = serde_json::json!({
                "action": "push",
                "scope": report.scope,
                "space_id": report.space_id,
                "repo_root_hash": report.repo_root_hash,
                "schema_version": report.schema_version,
                "digest": report.digest,
                "head_sha": report.head_sha,
                "bytes": report.bytes,
                "entries": report.entries,
                "key": report.key,
                "updated_at": report.updated_at,
                "literals_stripped": !include_literals,
            });
            if cli.json {
                emit_json(cli, &payload)?;
            } else {
                outln!(
                    "pushed cache {} ({} bytes, schema {}, scope={})",
                    &report.digest[..12],
                    report.bytes,
                    report.schema_version,
                    report.scope
                );
            }
        }
        CacheAction::Pull {
            relay_url,
            scope,
            space_id,
            digest,
            repo_hash,
            allow_foreign_repo,
            require_git_head,
        } => {
            let token = read_relay_token()?;
            let resolved_relay_url = resolve_relay_url(relay_url.as_deref())?;
            let repo_root_hash = resolve_repo_hash(&root, repo_hash.as_deref())?;
            let manifest_and_digest = pull_cache_opts(
                &root,
                &db_path,
                &resolved_relay_url,
                *scope,
                space_id.as_deref(),
                digest.as_deref(),
                &repo_root_hash,
                &token,
                &UnpackOptions {
                    expected_repo_hash: Some(repo_root_hash.clone()),
                    allow_foreign_repo: *allow_foreign_repo,
                    require_git_head: *require_git_head,
                    allow_plaintext: false,
                },
            )?;
            let local_reuse_epoch = devmap_resolve::resolver::RESOLUTION_REUSE_EPOCH;
            let local_reuse_dir = devmap_resolve::resolver::resolution_reuse_dir_name();
            let reuse_epoch_matches = manifest_reuse_epoch_matches(
                &manifest_and_digest.0,
                local_reuse_epoch,
                &local_reuse_dir,
            );
            let payload = serde_json::json!({
                "action": "pull",
                "db_path": db_path,
                "digest": manifest_and_digest.1,
                "schema_version": manifest_and_digest.0.schema_version,
                "format_version": manifest_and_digest.0.format_version,
                "resolution_reuse_epoch": manifest_and_digest.0.resolution_reuse_epoch,
                "resolution_reuse_dir": manifest_and_digest.0.resolution_reuse_dir,
                "resolution_reuse_epoch_matches": reuse_epoch_matches,
                "repo_root_hash": manifest_and_digest.0.repo_root_hash,
                "git_head": manifest_and_digest.0.git_head,
                "entries_restored": manifest_and_digest.0.entries.len(),
            });
            if cli.json {
                emit_json(cli, &payload)?;
            } else {
                outln!(
                    "pulled and unpacked cache {} into {} (schema {}, {} entries, reuse_epoch_match={})",
                    &manifest_and_digest.1[..12],
                    db_path.display(),
                    manifest_and_digest.0.schema_version,
                    manifest_and_digest.0.entries.len(),
                    reuse_epoch_matches
                );
                if !reuse_epoch_matches {
                    outln!(
                        "notice: cache archive resolver reuse epoch ({:?}, dir {:?}) differs from local ({}, {}); local resolution will rebuild the reuse cache",
                        manifest_and_digest.0.resolution_reuse_epoch,
                        manifest_and_digest.0.resolution_reuse_dir,
                        local_reuse_epoch,
                        local_reuse_dir
                    );
                }
            }
        }
    }
    Ok(())
}

fn resolve_repo_root(cli: &Cli) -> Result<PathBuf> {
    let hint = cli.root_hint();
    Ok(hint.canonicalize().unwrap_or(hint))
}

fn validate_hex64(value: &str, label: &str) -> Result<String> {
    let trimmed = value.trim().to_ascii_lowercase();
    ensure!(
        trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()),
        "{label} must be a 64-character hex SHA-256 digest"
    );
    Ok(trimmed)
}

fn git_stdout(root: &Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn normalize_remote_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/').trim_end_matches(".git");
    trimmed.to_ascii_lowercase()
}

/// Derive a stable, machine-independent repository identity hash (C8):
/// uses canonical `remote.origin.url` + root commit SHA when inside a git
/// repository so teammates on different checkout paths produce the exact same
/// `repo_root_hash`, falling back to canonical path hash only for non-git trees.
fn resolve_repo_hash(root: &Path, explicit: Option<&str>) -> Result<String> {
    if let Some(h) = explicit {
        return validate_hex64(h, "--repo-hash");
    }
    let root_commit = git_stdout(root, &["rev-list", "--max-parents=0", "HEAD"])
        .and_then(|s| s.lines().next().map(str::trim).map(str::to_string))
        .filter(|s| !s.is_empty());
    let remote = git_stdout(root, &["config", "--get", "remote.origin.url"])
        .map(|u| normalize_remote_url(&u));
    if root_commit.is_some() || remote.is_some() {
        let identity = format!(
            "devmap-repo/v1\0{}\0{}",
            remote.unwrap_or_default(),
            root_commit.unwrap_or_default()
        );
        return Ok(sha256_hex(identity.as_bytes()));
    }
    let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    Ok(sha256_hex(canonical.to_string_lossy().as_bytes()))
}

fn validate_relay_token(raw: &str) -> Result<String> {
    let trimmed = raw.trim().to_string();
    ensure!(
        !trimmed.is_empty(),
        "{RELAY_TOKEN_ENV} environment variable is empty"
    );
    ensure!(
        !trimmed
            .bytes()
            .any(|b| b <= 0x1f || b == 0x7f || b == b'"' || b == b'\\'),
        "{RELAY_TOKEN_ENV} contains invalid control, quote, or backslash characters"
    );
    Ok(trimmed)
}

fn read_relay_token() -> Result<String> {
    let token = std::env::var(RELAY_TOKEN_ENV).map_err(|_| {
        anyhow!(
            "{RELAY_TOKEN_ENV} environment variable is required for remote cache push/pull (tokens are never accepted via CLI flags)"
        )
    })?;
    validate_relay_token(&token)
}

fn resolve_relay_url(explicit: Option<&str>) -> Result<String> {
    if let Some(raw) = explicit {
        return validate_relay_base_url(raw, "--relay-url");
    }
    let from_env = std::env::var(RELAY_URL_ENV).map_err(|_| {
        anyhow!(
            "--relay-url <URL> (or {RELAY_URL_ENV} environment variable) is required for remote cache push/pull"
        )
    })?;
    validate_relay_base_url(&from_env, RELAY_URL_ENV)
}

fn resolve_scope_and_space_id(
    scope: Option<CacheScope>,
    space_id: Option<&str>,
) -> Result<(CacheScope, Option<String>)> {
    let cleaned_space = match space_id {
        Some(raw) => {
            let trimmed = raw.trim();
            ensure!(!trimmed.is_empty(), "--space-id must not be empty");
            ensure!(
                !trimmed.bytes().any(|b| b <= 0x1f || b == 0x7f),
                "--space-id contains invalid control characters"
            );
            Some(trimmed.to_string())
        }
        None => None,
    };
    match (scope, cleaned_space) {
        (None, None) | (Some(CacheScope::Account), None) => Ok((CacheScope::Account, None)),
        (None, Some(sid)) | (Some(CacheScope::Space), Some(sid)) => {
            Ok((CacheScope::Space, Some(sid)))
        }
        (Some(CacheScope::Account), Some(_)) => {
            bail!("--space-id cannot be combined with --scope account")
        }
        (Some(CacheScope::Space), None) => {
            bail!("--space-id is required when --scope space")
        }
    }
}

fn normalize_head_sha(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.len() == 40 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        trimmed
    } else {
        String::new()
    }
}

fn percent_encode_query(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        let is_unreserved =
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if is_unreserved {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn redact_url_for_display(url: &str) -> String {
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    if let Some(scheme_end) = without_query.find("://") {
        let after_scheme = &without_query[scheme_end + 3..];
        let authority_end = after_scheme.find('/').unwrap_or(after_scheme.len());
        let authority = &after_scheme[..authority_end];
        if let Some(at_pos) = authority.rfind('@') {
            return format!(
                "{}://<redacted>@{}",
                &without_query[..scheme_end],
                &after_scheme[at_pos + 1..]
            );
        }
    }
    without_query.to_string()
}

fn is_strict_loopback_authority(authority: &str) -> bool {
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    if let Some(rest) = authority.strip_prefix("[::1]") {
        return rest.is_empty()
            || rest
                .strip_prefix(':')
                .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    }
    let (host, port) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if host != "127.0.0.1" && host != "localhost" {
        return false;
    }
    match port {
        None => true,
        Some(p) => !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()),
    }
}

fn validate_url_with_policy(raw: &str, label: &str, allow_loopback_http: bool) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "{label} must not be empty");
    ensure!(
        !trimmed.bytes().any(|b| b <= 0x20
            || b == 0x7f
            || b == b'"'
            || b == b'\\'
            || b == b'{'
            || b == b'}'),
        "{label} contains unsafe characters"
    );
    if trimmed.starts_with("https://") {
        return Ok(trimmed.to_string());
    }
    if let Some(rest) = trimmed.strip_prefix("http://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        ensure!(
            allow_loopback_http && is_strict_loopback_authority(authority),
            "{label} must use https:// (plain http:// is refused for remote or presigned URLs unless the relay itself is loopback)"
        );
        return Ok(trimmed.to_string());
    }
    bail!("{label} must start with https://")
}

fn validate_relay_base_url(raw: &str, label: &str) -> Result<String> {
    let validated = validate_url_with_policy(raw, label, true)?;
    Ok(validated.trim_end_matches('/').to_string())
}

#[cfg(test)]
fn validate_relay_or_presign_url(raw: &str, label: &str) -> Result<String> {
    validate_relay_base_url(raw, label)
}

fn is_forbidden_relay_header(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "host"
            | "authorization"
            | "proxy-authorization"
            | "cookie"
            | "content-length"
            | "transfer-encoding"
            | "connection"
            | "expect"
            | "te"
            | "upgrade"
            | "keep-alive"
    )
}

fn next_unique_suffix() -> String {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{}-{seq}", std::process::id())
}

struct FileCleanupGuard(PathBuf);
impl Drop for FileCleanupGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct DirCleanupGuard(PathBuf);
impl Drop for DirCleanupGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write_file_atomic(target: &Path, bytes: &[u8]) -> Result<()> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("cache.tar.gz");
    let tmp = parent.join(format!(".{name}.tmp-{}", next_unique_suffix()));
    let _guard = FileCleanupGuard(tmp.clone());
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .with_context(|| format!("cannot create staging file {}", tmp.display()))?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, target)
        .with_context(|| format!("cannot place {} atomically", target.display()))?;
    Ok(())
}

/// Validate a `resolution-reuse-*` directory name under the state directory.
///
/// Accepts both legacy numeric directories (`resolution-reuse-<digits>`) and
/// format-qualified directories (`resolution-reuse-<digits>-<format>`, the
/// format being lowercase ASCII letters and digits),
/// matching `devmap_resolve::resolver::resolution_reuse_dir_name()`.
pub(crate) fn is_valid_reuse_dir_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("resolution-reuse-") else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    match rest.split_once('-') {
        None => rest.bytes().all(|b| b.is_ascii_digit()),
        Some((epoch, fmt)) => {
            !epoch.is_empty()
                && epoch.bytes().all(|b| b.is_ascii_digit())
                && !fmt.is_empty()
                && fmt
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        }
    }
}

struct HashingWriter<W: Write> {
    inner: W,
    hasher: Sha256,
    bytes_written: u64,
}

impl<W: Write> HashingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            bytes_written: 0,
        }
    }

    fn finish(mut self) -> io::Result<(W, u64, String)> {
        self.inner.flush()?;
        let digest = format!("{:x}", self.hasher.finalize());
        Ok((self.inner, self.bytes_written, digest))
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.bytes_written = self.bytes_written.saturating_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn sha256_file_streaming(path: &Path) -> Result<(u64, String)> {
    let mut f = std::fs::File::open(path)
        .with_context(|| format!("cannot open {} for SHA-256", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((total, format!("{:x}", hasher.finalize())))
}

fn read_magic4(path: &Path) -> Result<[u8; 4]> {
    let mut f = std::fs::File::open(path)
        .with_context(|| format!("cannot open {} to inspect container header", path.display()))?;
    let mut magic = [0u8; 4];
    let mut got = 0usize;
    while got < 4 {
        match f.read(&mut magic[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(magic)
}

fn open_private_new_file(path: &Path) -> Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
        .with_context(|| format!("cannot create private staging file {}", path.display()))
}

fn create_private_stage_dir(parent: &Path, prefix: &str) -> Result<PathBuf> {
    let dir = parent.join(format!(".{prefix}-{}", next_unique_suffix()));
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(&dir)
        .with_context(|| format!("cannot create private staging directory {}", dir.display()))?;
    Ok(dir)
}

fn move_or_copy_file_atomic(src: &Path, target: &Path) -> Result<()> {
    if std::fs::rename(src, target).is_ok() {
        return Ok(());
    }
    // Cross-device fallback: stream-copy into a private sibling temp file and rename.
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("cache.bin");
    let tmp = parent.join(format!(".{name}.tmp-{}", next_unique_suffix()));
    let _guard = FileCleanupGuard(tmp.clone());
    {
        let mut reader = std::fs::File::open(src)?;
        let mut writer = open_private_new_file(&tmp)?;
        io::copy(&mut reader, &mut writer)?;
        writer.sync_all()?;
    }
    std::fs::rename(&tmp, target)
        .with_context(|| format!("cannot place {} atomically", target.display()))?;
    let _ = std::fs::remove_file(src);
    Ok(())
}

/// Pack a repository's SQLite store, CSR sidecar, and extract/resolution caches
/// into an authenticated encrypted `DMC2` / `DMC1` container (or plaintext `.tar.gz` only
/// when `allow_plaintext` is true and `DEVMAP_CACHE_ENCRYPTION_KEY` is unset).
/// Strips source string literals by default (pass `include_literals = true` to retain them).
/// Test-only shorthand; the `cache` command calls [`pack_store_to_file_inner`].
#[cfg(test)]
pub fn pack_store_to_bytes(
    root: &Path,
    db_path: &Path,
    repo_root_hash: &str,
) -> Result<(Vec<u8>, CacheManifest, String)> {
    pack_store_to_bytes_opts(root, db_path, repo_root_hash, false)
}

#[allow(dead_code)]
pub fn pack_store_to_bytes_opts(
    root: &Path,
    db_path: &Path,
    repo_root_hash: &str,
    include_literals: bool,
) -> Result<(Vec<u8>, CacheManifest, String)> {
    pack_store_to_bytes_with_policy(root, db_path, repo_root_hash, include_literals, false)
}

pub fn pack_store_to_bytes_with_policy(
    root: &Path,
    db_path: &Path,
    repo_root_hash: &str,
    include_literals: bool,
    allow_plaintext: bool,
) -> Result<(Vec<u8>, CacheManifest, String)> {
    let enc_key = read_optional_cache_encryption_key()?;
    let format = resolve_cache_container_format(None)?;
    pack_store_to_bytes_inner(
        root,
        db_path,
        repo_root_hash,
        include_literals,
        enc_key.as_ref(),
        allow_plaintext,
        format,
    )
}

fn pack_store_to_bytes_inner(
    root: &Path,
    db_path: &Path,
    repo_root_hash: &str,
    include_literals: bool,
    encryption_key: Option<&SecretBytes>,
    allow_plaintext: bool,
    format: CacheContainerFormat,
) -> Result<(Vec<u8>, CacheManifest, String)> {
    let tmp_dir = create_private_temp_dir()?;
    let _cleanup = DirCleanupGuard(tmp_dir.clone());
    let dest = tmp_dir.join("archive.bin");
    let (manifest, _bytes_len, archive_sha256) = pack_store_to_file_inner(
        root,
        db_path,
        repo_root_hash,
        include_literals,
        encryption_key,
        allow_plaintext,
        format,
        &dest,
    )?;
    let archive_bytes = std::fs::read(&dest)?;
    Ok((archive_bytes, manifest, archive_sha256))
}

enum PackEntrySource {
    Bytes(Vec<u8>),
    File { path: PathBuf, size: u64 },
}

#[allow(clippy::too_many_arguments)]
fn pack_store_to_file_inner(
    root: &Path,
    db_path: &Path,
    repo_root_hash: &str,
    include_literals: bool,
    encryption_key: Option<&SecretBytes>,
    allow_plaintext: bool,
    format: CacheContainerFormat,
    dest_path: &Path,
) -> Result<(CacheManifest, u64, String)> {
    let repo_root_hash = validate_hex64(repo_root_hash, "repo_root_hash")?;
    if encryption_key.is_none() && !allow_plaintext {
        bail!(
            "{CACHE_ENCRYPTION_KEY_ENV} environment variable is required to encrypt cache archives (pass --allow-plaintext only for local offline archives)"
        );
    }
    let db_meta = std::fs::symlink_metadata(db_path).with_context(|| {
        format!(
            "no devmap store at {} — run `devmap build` first",
            db_path.display()
        )
    })?;
    ensure!(
        !db_meta.file_type().is_symlink() && db_meta.is_file(),
        "refusing to pack {}: store must be a regular file, not a symlink",
        db_path.display()
    );

    // Stage a consistent WAL-healed snapshot so live writers cannot corrupt it.
    let staged_db = seed::sidecar(db_path, &format!(".cache-pack-{}", next_unique_suffix()));
    seed::discard_staged(&staged_db);
    let _staged_cleanup = FileCleanupGuard(staged_db.clone());
    seed::stage_seed_healing_wal(db_path, &staged_db)
        .with_context(|| format!("failed to snapshot store {}", db_path.display()))?;

    // Strip indexed string literals by default (C9) so raw source strings /
    // possible secrets are not exported into remote cache bundles. What an
    // earlier extractor stored goes first: it may have kept a literal in a form
    // the strip cannot tell from a name.
    if !include_literals {
        {
            let staged = Store::open_existing(&staged_db)?
                .ok_or_else(|| anyhow!("staged store snapshot vanished"))?;
            if staged.may_hold_older_text()? {
                if let Some(why) = staged.take_out_older_text()? {
                    bail!(
                        "refusing to pack an index that may hold text an earlier version stored \
                         and this one withholds ({why}); run `devmap build` and pack again"
                    );
                }
            }
        }
        strip::strip_staged_literals(&staged_db)?;
    }

    // Validate the snapshot opens cleanly at CURRENT_SCHEMA_VERSION
    // (Store::open_existing fails closed on UnsupportedSchema or corruption).
    {
        let opened = Store::open_existing(&staged_db)?
            .ok_or_else(|| anyhow!("staged store snapshot vanished"))?;
        let _ = opened.status(&staged_db.display().to_string())?;
    }

    let mut payload_files: Vec<(String, PathBuf)> = Vec::new();
    payload_files.push((DB_ENTRY_NAME.to_string(), staged_db.clone()));

    // Optional CSR sidecar (regular file only, never follow symlinks).
    let csr_path = csr_path_for_store(db_path);
    if let Ok(meta) = std::fs::symlink_metadata(&csr_path) {
        if meta.is_file() && !meta.file_type().is_symlink() {
            payload_files.push((CSR_ENTRY_NAME.to_string(), csr_path));
        }
    }

    // Optional artifacts sidecar (regular file only).
    let artifacts_path = seed::sidecar(db_path, ".artifacts.json");
    if let Ok(meta) = std::fs::symlink_metadata(&artifacts_path) {
        if meta.is_file() && !meta.file_type().is_symlink() {
            payload_files.push((ARTIFACTS_ENTRY_NAME.to_string(), artifacts_path));
        }
    }

    let max_uncompressed_bytes = resolve_max_uncompressed_bytes()?;

    // Optional resolution-reuse-* cache files in the state dir (regular files
    // only). They hold what the resolver read, literals included, and are
    // written again by the first build that wants them.
    let sdir = state_dir(root);
    let reuse_parent = include_literals.then(|| std::fs::read_dir(&sdir));
    if let Some(Ok(read_dir)) = reuse_parent {
        let mut reuse_dirs: Vec<(String, PathBuf)> = Vec::new();
        for entry in read_dir.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_valid_reuse_dir_name(&name) {
                let p = entry.path();
                if let Ok(m) = std::fs::symlink_metadata(&p) {
                    if m.is_dir() && !m.file_type().is_symlink() {
                        reuse_dirs.push((name, p));
                    }
                }
            }
        }
        reuse_dirs.sort_by(|a, b| a.0.cmp(&b.0));
        for (dir_name, dir_path) in reuse_dirs {
            if let Ok(files) = std::fs::read_dir(&dir_path) {
                let mut child_files: Vec<(String, PathBuf)> = Vec::new();
                for f in files.flatten() {
                    let fname = f.file_name().to_string_lossy().into_owned();
                    let fpath = f.path();
                    if let Ok(m) = std::fs::symlink_metadata(&fpath) {
                        if m.is_file() && !m.file_type().is_symlink() {
                            let rel = format!("{dir_name}/{fname}");
                            if validate_archive_entry_path(&rel).is_ok() {
                                child_files.push((rel, fpath));
                            }
                        }
                    }
                }
                child_files.sort_by(|a, b| a.0.cmp(&b.0));
                payload_files.extend(child_files);
            }
        }
    }

    let use_dmc2 = encryption_key.is_some() && format == CacheContainerFormat::Dmc2;
    let max_uncompressed: u64 = if use_dmc2 {
        resolve_dmc2_max_uncompressed_bytes()?
    } else {
        max_uncompressed_bytes as u64
    };

    payload_files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut total_bytes = 0u64;
    let mut manifest_entries = Vec::with_capacity(payload_files.len());
    let mut sized_sources: Vec<(String, PackEntrySource)> =
        Vec::with_capacity(payload_files.len() + 1);
    for (archive_path, disk_path) in payload_files {
        let (size, sha256) = sha256_file_streaming(&disk_path)?;
        total_bytes = total_bytes
            .checked_add(size)
            .ok_or_else(|| anyhow!("cache payload size overflow"))?;
        ensure!(
            total_bytes <= max_uncompressed,
            "cache payload ({total_bytes} bytes) exceeds maximum allowed uncompressed size ({max_uncompressed} bytes)"
        );
        manifest_entries.push(CacheManifestEntry {
            path: archive_path.clone(),
            size,
            sha256,
        });
        sized_sources.push((
            archive_path,
            PackEntrySource::File {
                path: disk_path,
                size,
            },
        ));
    }

    let mut manifest = CacheManifest {
        format_version: CACHE_FORMAT_VERSION,
        schema_version: CURRENT_SCHEMA_VERSION,
        extraction_schema_version: devmap_extract::cache::EXTRACTION_SCHEMA_VERSION.to_string(),
        resolution_reuse_epoch: Some(RESOLUTION_REUSE_EPOCH.to_string()),
        resolution_reuse_dir: Some(resolution_reuse_dir_name()),
        repo_root_hash: repo_root_hash.clone(),
        git_head: current_git_head(root).unwrap_or_default(),
        entries: manifest_entries,
        manifest_hmac: None,
    };
    if let Ok(key) = std::env::var(CACHE_SIGNING_KEY_ENV) {
        let key = key.trim();
        if !key.is_empty() {
            let unsigned = manifest.canonical_unsigned_bytes()?;
            manifest.manifest_hmac = Some(hmac_sha256_hex(key.as_bytes(), &unsigned));
        }
    }

    let manifest_bytes = serde_json::to_vec_pretty(&manifest.to_json_value())?;
    sized_sources.push((
        MANIFEST_ENTRY_NAME.to_string(),
        PackEntrySource::Bytes(manifest_bytes),
    ));
    // Deterministic tar entry ordering across all entries including manifest.json.
    sized_sources.sort_by(|a, b| a.0.cmp(&b.0));

    let out_file = open_private_new_file(dest_path)?;
    let hashing = HashingWriter::new(BufWriter::new(out_file));

    let (buf_writer, archive_bytes_len, archive_sha256) = if use_dmc2 {
        let key = encryption_key.expect("checked above");
        let mut writer = Dmc2TarZstdWriter::new(
            hashing,
            key.as_slice(),
            &repo_root_hash,
            DMC2_DEFAULT_CHUNK_SIZE,
            MAX_DMC2_COMPRESSED_BYTES,
        )?;
        for (archive_path, source) in &sized_sources {
            match source {
                PackEntrySource::Bytes(data) => {
                    writer.write_entry_bytes(archive_path, data)?;
                }
                PackEntrySource::File { path, size } => {
                    let mut f = std::fs::File::open(path)
                        .with_context(|| format!("cannot open {} for packing", path.display()))?;
                    writer.write_entry_from_reader(archive_path, *size, &mut f)?;
                }
            }
        }
        let hashing = writer.finish()?;
        hashing.finish()?
    } else {
        // Legacy DMC1 or local `--allow-plaintext` `.tar.gz` path.
        let mut all_entries: Vec<(String, Vec<u8>)> = Vec::with_capacity(sized_sources.len());
        for (archive_path, source) in sized_sources {
            let bytes = match source {
                PackEntrySource::Bytes(data) => data,
                PackEntrySource::File { path, .. } => std::fs::read(&path)
                    .with_context(|| format!("cannot read {} for packing", path.display()))?,
            };
            all_entries.push((archive_path, bytes));
        }
        let tar = write_tar_bounded(&all_entries, max_uncompressed_bytes)?;
        drop(all_entries);
        let gz_bytes = gzip_compress(&tar);
        drop(tar);
        ensure!(
            gz_bytes.len() <= MAX_COMPRESSED_ARCHIVE_BYTES,
            "compressed cache archive ({} bytes) exceeds maximum allowed compressed size ({MAX_COMPRESSED_ARCHIVE_BYTES} bytes)",
            gz_bytes.len()
        );
        let archive_bytes = match encryption_key {
            Some(key) => {
                let encrypted = encrypt_cache_archive(&gz_bytes, key.as_slice(), &repo_root_hash)?;
                drop(gz_bytes);
                encrypted
            }
            None => {
                ensure!(
                    allow_plaintext,
                    "{CACHE_ENCRYPTION_KEY_ENV} is not set; refusing unencrypted cache archive"
                );
                gz_bytes
            }
        };
        ensure!(
            archive_bytes.len() <= MAX_COMPRESSED_ARCHIVE_BYTES,
            "final cache archive ({} bytes) exceeds maximum allowed compressed size ({MAX_COMPRESSED_ARCHIVE_BYTES} bytes)",
            archive_bytes.len()
        );
        let mut hashing = hashing;
        hashing.write_all(&archive_bytes)?;
        drop(archive_bytes);
        hashing.finish()?
    };

    let file = buf_writer
        .into_inner()
        .map_err(|e| anyhow!("failed to flush cache archive writer: {}", e.error()))?;
    file.sync_all()?;

    Ok((manifest, archive_bytes_len, archive_sha256))
}

fn resolve_max_uncompressed_bytes() -> Result<usize> {
    let raw = match std::env::var(CACHE_MAX_UNCOMPRESSED_BYTES_ENV) {
        Ok(v) => v,
        Err(std::env::VarError::NotPresent) => return Ok(MAX_UNCOMPRESSED_ARCHIVE_BYTES),
        Err(std::env::VarError::NotUnicode(_)) => {
            bail!("{CACHE_MAX_UNCOMPRESSED_BYTES_ENV} is not valid UTF-8")
        }
    };
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty(),
        "{CACHE_MAX_UNCOMPRESSED_BYTES_ENV} must not be empty"
    );
    let parsed: usize = trimmed.parse().map_err(|_| {
        anyhow!(
            "{CACHE_MAX_UNCOMPRESSED_BYTES_ENV} ({trimmed:?}) must be a positive integer byte count"
        )
    })?;
    ensure!(
        parsed > 0 && parsed <= MAX_UNCOMPRESSED_ARCHIVE_BYTES,
        "{CACHE_MAX_UNCOMPRESSED_BYTES_ENV} ({parsed}) must be in 1..={MAX_UNCOMPRESSED_ARCHIVE_BYTES}"
    );
    Ok(parsed)
}

/// The DMC2 uncompressed ceiling: [`MAX_DMC2_UNCOMPRESSED_BYTES`], or the lower
/// [`CACHE_MAX_UNCOMPRESSED_BYTES_ENV`] value when an operator sets one.
fn resolve_dmc2_max_uncompressed_bytes() -> Result<u64> {
    if std::env::var_os(CACHE_MAX_UNCOMPRESSED_BYTES_ENV).is_some() {
        return Ok(resolve_max_uncompressed_bytes()? as u64);
    }
    Ok(MAX_DMC2_UNCOMPRESSED_BYTES)
}

fn manifest_reuse_epoch_matches(
    manifest: &CacheManifest,
    local_epoch: &str,
    local_dir: &str,
) -> bool {
    manifest.resolution_reuse_epoch.as_deref() == Some(local_epoch)
        && manifest
            .resolution_reuse_dir
            .as_deref()
            .is_none_or(|dir| dir == local_dir)
}

fn is_allowed_payload_path(path: &str) -> bool {
    if matches!(path, DB_ENTRY_NAME | CSR_ENTRY_NAME | ARTIFACTS_ENTRY_NAME) {
        return true;
    }
    if let Some((dir, file)) = path.split_once('/') {
        if !file.contains('/') && !file.is_empty() && file != "." && file != ".." {
            return is_valid_reuse_dir_name(dir);
        }
    }
    false
}

struct StagedPayload {
    path: PathBuf,
    size: u64,
    sha256: String,
}

/// Strictly verify E2EE (`DMC2`/`DMC1` unless `opts.allow_plaintext`), provenance
/// (`repo_root_hash`, optional `git_head`), SQLite defensive `PRAGMA quick_check(1)`
/// + `cell_size_check`, and atomically unpack a cache archive into `db_path`.
#[cfg(test)]
pub fn unpack_bytes_into_store_opts(
    root: &Path,
    db_path: &Path,
    archive_bytes: &[u8],
    opts: &UnpackOptions,
) -> Result<CacheManifest> {
    let enc_key = read_optional_cache_encryption_key()?;
    unpack_bytes_into_store_inner(root, db_path, archive_bytes, opts, enc_key.as_ref())
}

fn unpack_bytes_into_store_inner(
    root: &Path,
    db_path: &Path,
    archive_bytes: &[u8],
    opts: &UnpackOptions,
    encryption_key: Option<&SecretBytes>,
) -> Result<CacheManifest> {
    if is_dmc2_container(archive_bytes) {
        return unpack_dmc2_reader_into_store(
            root,
            db_path,
            io::Cursor::new(archive_bytes),
            archive_bytes.len() as u64,
            opts,
            encryption_key,
        );
    }

    let max_uncompressed_bytes = resolve_max_uncompressed_bytes()?;
    ensure!(
        archive_bytes.len() <= MAX_COMPRESSED_ARCHIVE_BYTES,
        "cache archive ({} bytes) exceeds maximum allowed compressed size ({MAX_COMPRESSED_ARCHIVE_BYTES} bytes)",
        archive_bytes.len()
    );

    let extracted = if is_dmc1_container(archive_bytes) {
        let key = encryption_key.ok_or_else(|| {
            anyhow!(
                "{CACHE_ENCRYPTION_KEY_ENV} environment variable is required to decrypt DMC1 cache archive"
            )
        })?;
        let aad_repo_hash = opts.expected_repo_hash.as_deref().ok_or_else(|| {
            anyhow!("repo_root_hash is required to authenticate DMC1 cache archive")
        })?;
        let aad_repo_hash = validate_hex64(aad_repo_hash, "expected_repo_hash")?;
        let decrypted_gz = decrypt_cache_archive(
            archive_bytes,
            key.as_slice(),
            &aad_repo_hash,
            MAX_COMPRESSED_ARCHIVE_BYTES,
        )?;
        let entries = unpack_tar_gz_strict(&decrypted_gz, max_uncompressed_bytes)?;
        drop(decrypted_gz);
        entries
    } else {
        ensure!(
            opts.allow_plaintext,
            "refusing unencrypted cache archive (missing DMC1/DMC2 header); set {CACHE_ENCRYPTION_KEY_ENV} or pass --allow-plaintext for local offline archives"
        );
        unpack_tar_gz_strict(archive_bytes, max_uncompressed_bytes)?
    };
    let mut map: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (path, bytes) in extracted {
        ensure!(
            map.insert(path.clone(), bytes).is_none(),
            "duplicate entry {path:?} in cache archive"
        );
    }

    let manifest_bytes = map
        .remove(MANIFEST_ENTRY_NAME)
        .ok_or_else(|| anyhow!("cache archive is missing required {MANIFEST_ENTRY_NAME}"))?;

    ensure_parent(db_path)?;
    if let Ok(meta) = std::fs::symlink_metadata(db_path) {
        ensure!(
            !meta.file_type().is_symlink(),
            "refusing to unpack onto symlinked store path {}",
            db_path.display()
        );
    }

    let stage_parent = db_path.parent().unwrap_or_else(|| Path::new("."));
    let stage_dir = create_private_stage_dir(stage_parent, "cache-unpack")?;
    let _stage_cleanup = DirCleanupGuard(stage_dir.clone());

    let mut staged_entries: BTreeMap<String, StagedPayload> = BTreeMap::new();
    for (idx, (path, data)) in map.into_iter().enumerate() {
        let staged_path = stage_dir.join(format!("entry-{idx}.bin"));
        let mut f = open_private_new_file(&staged_path)?;
        f.write_all(&data)?;
        f.sync_all()?;
        let sha256 = sha256_hex(&data);
        staged_entries.insert(
            path,
            StagedPayload {
                path: staged_path,
                size: data.len() as u64,
                sha256,
            },
        );
    }

    verify_and_install_staged_store(root, db_path, &manifest_bytes, staged_entries, opts)
}

fn unpack_file_into_store_inner(
    root: &Path,
    db_path: &Path,
    archive_path: &Path,
    opts: &UnpackOptions,
    encryption_key: Option<&SecretBytes>,
) -> Result<CacheManifest> {
    let meta = std::fs::symlink_metadata(archive_path)
        .with_context(|| format!("cannot inspect cache archive {}", archive_path.display()))?;
    ensure!(
        !meta.file_type().is_symlink() && meta.is_file(),
        "cache archive {} is not a regular file",
        archive_path.display()
    );
    let magic = read_magic4(archive_path)?;
    if is_dmc2_container(&magic) {
        let file = std::fs::File::open(archive_path)
            .with_context(|| format!("cannot open cache archive {}", archive_path.display()))?;
        return unpack_dmc2_reader_into_store(
            root,
            db_path,
            BufReader::new(file),
            meta.len(),
            opts,
            encryption_key,
        );
    }
    ensure!(
        meta.len() <= MAX_COMPRESSED_ARCHIVE_BYTES as u64,
        "cache archive {} ({} bytes) exceeds maximum allowed size of {} bytes",
        archive_path.display(),
        meta.len(),
        MAX_COMPRESSED_ARCHIVE_BYTES
    );
    let archive_bytes = std::fs::read(archive_path)
        .with_context(|| format!("cannot read cache archive {}", archive_path.display()))?;
    unpack_bytes_into_store_inner(root, db_path, &archive_bytes, opts, encryption_key)
}

fn unpack_dmc2_reader_into_store<R: Read>(
    root: &Path,
    db_path: &Path,
    reader: R,
    compressed_len: u64,
    opts: &UnpackOptions,
    encryption_key: Option<&SecretBytes>,
) -> Result<CacheManifest> {
    ensure!(
        compressed_len <= MAX_DMC2_COMPRESSED_BYTES,
        "encrypted DMC2 cache archive ({compressed_len} bytes) exceeds maximum allowed size ({MAX_DMC2_COMPRESSED_BYTES} bytes)"
    );
    let key = encryption_key.ok_or_else(|| {
        anyhow!(
            "{CACHE_ENCRYPTION_KEY_ENV} environment variable is required to decrypt DMC2 cache archive"
        )
    })?;
    let aad_repo_hash = opts
        .expected_repo_hash
        .as_deref()
        .ok_or_else(|| anyhow!("repo_root_hash is required to authenticate DMC2 cache archive"))?;
    let aad_repo_hash = validate_hex64(aad_repo_hash, "expected_repo_hash")?;

    ensure_parent(db_path)?;
    if let Ok(meta) = std::fs::symlink_metadata(db_path) {
        ensure!(
            !meta.file_type().is_symlink(),
            "refusing to unpack onto symlinked store path {}",
            db_path.display()
        );
    }

    let stage_parent = db_path.parent().unwrap_or_else(|| Path::new("."));
    let stage_dir = create_private_stage_dir(stage_parent, "cache-unpack")?;
    let _stage_cleanup = DirCleanupGuard(stage_dir.clone());

    const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
    let mut manifest_bytes: Option<Vec<u8>> = None;
    let mut staged_entries: BTreeMap<String, StagedPayload> = BTreeMap::new();
    let mut entry_seq = 0usize;
    let max_uncompressed_bytes = resolve_dmc2_max_uncompressed_bytes()?;

    unpack_dmc2_tar_zstd_streaming(
        reader,
        key.as_slice(),
        &aad_repo_hash,
        MAX_DMC2_COMPRESSED_BYTES,
        max_uncompressed_bytes,
        |path, size, entry_reader| {
            if path == MANIFEST_ENTRY_NAME {
                ensure!(
                    manifest_bytes.is_none(),
                    "duplicate entry {MANIFEST_ENTRY_NAME:?} in cache archive"
                );
                ensure!(
                    size <= MAX_MANIFEST_BYTES,
                    "cache manifest ({size} bytes) exceeds maximum allowed size ({MAX_MANIFEST_BYTES} bytes)"
                );
                let mut buf = Vec::with_capacity(size as usize);
                entry_reader.read_to_end(&mut buf)?;
                ensure!(
                    buf.len() as u64 == size,
                    "truncated {MANIFEST_ENTRY_NAME} entry in cache archive"
                );
                manifest_bytes = Some(buf);
                return Ok(());
            }

            ensure!(
                is_allowed_payload_path(path),
                "refusing unexpected file path {path:?} in cache archive"
            );
            let staged_path = stage_dir.join(format!("entry-{entry_seq}.bin"));
            entry_seq += 1;
            let file = open_private_new_file(&staged_path)?;
            let mut hashing = HashingWriter::new(BufWriter::new(file));
            let copied = io::copy(entry_reader, &mut hashing)?;
            ensure!(
                copied == size,
                "truncated tar entry payload for {path:?}: expected {size} bytes, got {copied}"
            );
            let (buf_writer, written, sha256) = hashing.finish()?;
            let file = buf_writer
                .into_inner()
                .map_err(|e| anyhow!("failed to flush staged file: {}", e.error()))?;
            file.sync_all()?;
            ensure!(
                staged_entries
                    .insert(
                        path.to_string(),
                        StagedPayload {
                            path: staged_path,
                            size: written,
                            sha256,
                        },
                    )
                    .is_none(),
                "duplicate entry {path:?} in cache archive"
            );
            Ok(())
        },
    )?;

    let manifest_bytes = manifest_bytes
        .ok_or_else(|| anyhow!("cache archive is missing required {MANIFEST_ENTRY_NAME}"))?;

    verify_and_install_staged_store(root, db_path, &manifest_bytes, staged_entries, opts)
}

fn verify_and_install_staged_store(
    root: &Path,
    db_path: &Path,
    manifest_bytes: &[u8],
    mut staged_entries: BTreeMap<String, StagedPayload>,
    opts: &UnpackOptions,
) -> Result<CacheManifest> {
    let manifest = CacheManifest::from_json_slice(manifest_bytes)?;

    ensure!(
        manifest.format_version == CACHE_FORMAT_VERSION,
        "unsupported cache format_version {} (expected {CACHE_FORMAT_VERSION})",
        manifest.format_version
    );
    ensure!(
        manifest.schema_version == CURRENT_SCHEMA_VERSION,
        "cache schema_version {} does not match local store schema {CURRENT_SCHEMA_VERSION}",
        manifest.schema_version
    );
    ensure!(
        !manifest.entries.is_empty(),
        "cache manifest declares zero entries"
    );

    // Provenance verification (C8): refuse foreign repo stores unless explicitly allowed.
    if !opts.allow_foreign_repo {
        if let Some(expected_hash) = &opts.expected_repo_hash {
            let actual_hash = validate_hex64(&manifest.repo_root_hash, "manifest repo_root_hash")?;
            ensure!(
                &actual_hash == expected_hash,
                "cache manifest repo_root_hash ({actual_hash}) does not match target repository ({expected_hash}); pass --allow-foreign-repo to override"
            );
        }
    }
    if opts.require_git_head {
        let local_head = current_git_head(root).unwrap_or_default();
        ensure!(
            !local_head.is_empty()
                && !manifest.git_head.is_empty()
                && local_head == manifest.git_head,
            "cache manifest git_head ({:?}) does not match local checkout HEAD ({local_head:?})",
            manifest.git_head
        );
    }

    // Optional cryptographic provenance verification (C8): when DEVMAP_CACHE_SIGNING_KEY
    // is configured, require a valid constant-time HMAC-SHA256 over canonical manifest bytes.
    if let Ok(key) = std::env::var(CACHE_SIGNING_KEY_ENV) {
        let key = key.trim();
        if !key.is_empty() {
            let provided = manifest.manifest_hmac.as_deref().ok_or_else(|| {
                anyhow!("{CACHE_SIGNING_KEY_ENV} is set, but cache manifest is unsigned")
            })?;
            let unsigned = manifest.canonical_unsigned_bytes()?;
            let expected = hmac_sha256_hex(key.as_bytes(), &unsigned);
            ensure!(
                constant_time_eq_hex(provided, &expected),
                "cache manifest HMAC-SHA256 signature verification failed"
            );
        }
    }

    // Verify every declared entry exists, is allowed, matches size and SHA-256,
    // and that zero undeclared files exist in the archive.
    let mut verified_payloads: BTreeMap<String, PathBuf> = BTreeMap::new();
    for entry in &manifest.entries {
        validate_archive_entry_path(&entry.path)?;
        ensure!(
            is_allowed_payload_path(&entry.path),
            "refusing unexpected file path {:?} in cache manifest",
            entry.path
        );
        let expected_hex = validate_hex64(&entry.sha256, "manifest entry sha256")?;
        let staged = staged_entries
            .remove(&entry.path)
            .ok_or_else(|| anyhow!("cache archive missing declared entry {:?}", entry.path))?;
        ensure!(
            staged.size == entry.size,
            "size mismatch for {:?}: manifest declared {}, archive holds {}",
            entry.path,
            entry.size,
            staged.size
        );
        ensure!(
            staged.sha256 == expected_hex,
            "SHA-256 digest mismatch for {:?}: expected {expected_hex}, got {}",
            entry.path,
            staged.sha256
        );
        ensure!(
            verified_payloads
                .insert(entry.path.clone(), staged.path)
                .is_none(),
            "duplicate entry {:?} in cache manifest",
            entry.path
        );
    }

    if let Some((extra, _)) = staged_entries.into_iter().next() {
        bail!("refusing undeclared extra file {extra:?} in cache archive");
    }

    let staged_db = verified_payloads
        .remove(DB_ENTRY_NAME)
        .ok_or_else(|| anyhow!("cache manifest is missing required {DB_ENTRY_NAME} entry"))?;

    // Verify staged SQLite integrity under SQLITE_DBCONFIG_DEFENSIVE +
    // PRAGMA trusted_schema = OFF + cell_size_check = ON + quick_check(1) (C8),
    // then verify schema version via Store::open_existing before rebinding.
    seed::verify_staged_integrity(&staged_db)?;
    {
        let opened = Store::open_existing(&staged_db)?
            .ok_or_else(|| anyhow!("unpacked SQLite store could not be opened"))?;
        let _ = opened.status(&staged_db.display().to_string())?;
    }
    seed::rebind_staged(&staged_db, root)
        .context("failed to rebind unpacked cache store to local repository root")?;

    let staged_csr = verified_payloads.remove(CSR_ENTRY_NAME);
    let staged_artifacts = verified_payloads.remove(ARTIFACTS_ENTRY_NAME);

    // Acquire store writer lock before replacing live store files.
    let _writer_lock = Store::lock_writer_at(db_path, Store::WRITER_LOCK_WAIT)?;
    for suffix in SQLITE_SIDECARS {
        let sc = seed::sidecar(db_path, suffix);
        let _ = std::fs::remove_file(sc);
    }

    std::fs::rename(&staged_db, db_path)
        .with_context(|| format!("failed to atomically replace {}", db_path.display()))?;

    let target_csr = csr_path_for_store(db_path);
    match staged_csr {
        Some(src) => {
            std::fs::rename(&src, &target_csr)
                .with_context(|| format!("failed to place {}", target_csr.display()))?;
        }
        None => {
            let _ = std::fs::remove_file(&target_csr);
        }
    }

    let target_artifacts = seed::sidecar(db_path, ".artifacts.json");
    match staged_artifacts {
        Some(src) => {
            std::fs::rename(&src, &target_artifacts)
                .with_context(|| format!("failed to place {}", target_artifacts.display()))?;
        }
        None => {
            let _ = std::fs::remove_file(&target_artifacts);
        }
    }

    // Never packed either: a device, an inode and a change time name files of
    // the checkout that recorded them.
    let _ = std::fs::remove_file(devmap_store::source_identities::source_identities_path(
        db_path,
    ));

    // Remote cache archives deliberately omit the local resolver snapshot and
    // extraction payload sidecars (`resolver-snapshot.bin.zst`,
    // `extraction-payloads.zst`); remove any stale local files so the next
    // build populates fresh sidecars cleanly.
    if let Some(resolver_sidecar) = devmap_store::resolver_snapshot_sidecar_path(db_path) {
        let _ = std::fs::remove_file(&resolver_sidecar);
    }
    if let Some(extraction_sidecar) = devmap_store::extraction_payloads_sidecar_path(db_path) {
        let _ = std::fs::remove_file(&extraction_sidecar);
    }

    // Place any legacy resolution-reuse-* cache files safely under state_dir(root).
    // Delta reuse state now lives inside `devmap.sqlite` (`delta_resolution_meta`
    // and `delta_file_state`), so also remove any stale external
    // `resolution-delta-*` sidecar directories left by older builds.
    let sdir = state_dir(root);
    if let Ok(entries) = std::fs::read_dir(&sdir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with("resolution-delta-") {
                let p = entry.path();
                if let Ok(m) = std::fs::symlink_metadata(&p) {
                    if m.is_dir() && !m.file_type().is_symlink() {
                        let _ = std::fs::remove_dir_all(&p);
                    }
                }
            }
        }
    }
    for (rel, staged_src) in verified_payloads {
        if let Some((dir_name, file_name)) = rel.split_once('/') {
            let target_dir = sdir.join(dir_name);
            if let Ok(m) = std::fs::symlink_metadata(&target_dir) {
                ensure!(
                    !m.file_type().is_symlink() && m.is_dir(),
                    "refusing symlinked cache directory {}",
                    target_dir.display()
                );
            } else {
                std::fs::create_dir_all(&target_dir)?;
            }
            let target_file = target_dir.join(file_name);
            if let Ok(m) = std::fs::symlink_metadata(&target_file) {
                ensure!(
                    !m.file_type().is_symlink(),
                    "refusing symlinked cache file {}",
                    target_file.display()
                );
            }
            move_or_copy_file_atomic(&staged_src, &target_file)?;
        }
    }

    Ok(manifest)
}

#[derive(Debug, Clone)]
pub struct PushReport {
    pub scope: String,
    pub space_id: Option<String>,
    pub repo_root_hash: String,
    pub schema_version: i32,
    pub digest: String,
    pub head_sha: String,
    pub bytes: usize,
    pub entries: usize,
    pub key: String,
    pub updated_at: String,
}

/// Pack, request a presigned upload URL from GitPulse Relay, upload bytes, and
/// publish the latest pointer.
/// Test-only shorthand; the `cache push` command calls [`push_cache_opts`].
#[cfg(test)]
pub fn push_cache(
    root: &Path,
    db_path: &Path,
    relay_url: &str,
    space_id: Option<&str>,
    repo_root_hash: &str,
    bearer_token: &str,
) -> Result<PushReport> {
    push_cache_opts(
        root,
        db_path,
        relay_url,
        None,
        space_id,
        repo_root_hash,
        bearer_token,
        false,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn push_cache_opts(
    root: &Path,
    db_path: &Path,
    relay_url: &str,
    scope: Option<CacheScope>,
    space_id: Option<&str>,
    repo_root_hash: &str,
    bearer_token: &str,
    include_literals: bool,
) -> Result<PushReport> {
    let format = resolve_cache_container_format(None)?;
    push_cache_opts_with_format(
        root,
        db_path,
        relay_url,
        scope,
        space_id,
        repo_root_hash,
        bearer_token,
        include_literals,
        format,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn push_cache_opts_with_format(
    root: &Path,
    db_path: &Path,
    relay_url: &str,
    scope: Option<CacheScope>,
    space_id: Option<&str>,
    repo_root_hash: &str,
    bearer_token: &str,
    include_literals: bool,
    format: CacheContainerFormat,
) -> Result<PushReport> {
    let enc_key = require_cache_encryption_key()?;
    let token = validate_relay_token(bearer_token)?;
    let base = validate_relay_base_url(relay_url, "--relay-url")?;
    let relay_is_loopback = base.starts_with("http://");
    let repo_root_hash = validate_hex64(repo_root_hash, "repo_root_hash")?;
    let (resolved_scope, resolved_space_id) = resolve_scope_and_space_id(scope, space_id)?;
    let scope_str = resolved_scope.as_str().to_string();

    let tmp_dir = create_private_temp_dir()?;
    let _tmp_cleanup = DirCleanupGuard(tmp_dir.clone());
    let archive_path = tmp_dir.join(format!("upload.{}", format.as_str()));

    let (manifest, archive_bytes_len, archive_sha256) = pack_store_to_file_inner(
        root,
        db_path,
        &repo_root_hash,
        include_literals,
        Some(&enc_key),
        false,
        format,
        &archive_path,
    )?;
    let magic = read_magic4(&archive_path)?;
    ensure!(
        is_encrypted_container(&magic),
        "refusing to push unencrypted cache archive (missing DMC1/DMC2 header)"
    );
    let req = PresignRequest {
        scope: scope_str.clone(),
        space_id: resolved_space_id.clone(),
        repo_hash: repo_root_hash.clone(),
        schema_version: manifest.schema_version,
        digest: Some(archive_sha256.clone()),
        action: "upload".to_string(),
        bytes: Some(archive_bytes_len),
    };
    let presign_url = format!("{base}/v1/devmap-cache/presign");
    let presign = request_presign(&presign_url, &token, &req)?;
    // C7: presigned URL MUST use https:// unless --relay-url itself is loopback http://.
    let upload_url =
        validate_url_with_policy(&presign.url, "presigned upload URL", relay_is_loopback)?;
    let method = presign.method.as_deref().unwrap_or("PUT");
    ensure!(
        method.eq_ignore_ascii_case("PUT"),
        "unsupported presigned upload method {method:?}"
    );
    let mut headers: BTreeMap<String, String> = presign
        .headers
        .into_iter()
        .filter(|(k, _)| !is_forbidden_relay_header(k))
        .collect();
    headers
        .entry("Content-Type".to_string())
        .or_insert_with(|| "application/octet-stream".to_string());
    let (status, resp_body) =
        http_upload_file("PUT", &upload_url, &headers, None, &archive_path, 64 * 1024)?;
    ensure!(
        (200..300).contains(&status),
        "cache upload failed with HTTP {status}: {}",
        sanitize_error_snippet(&resp_body)
    );

    let head_sha = normalize_head_sha(&manifest.git_head);
    let latest_req = PublishLatestRequest {
        scope: scope_str.clone(),
        space_id: resolved_space_id.clone(),
        repo_hash: repo_root_hash.clone(),
        schema_version: manifest.schema_version,
        digest: archive_sha256.clone(),
        head_sha: head_sha.clone(),
        bytes: archive_bytes_len,
        key: presign.key.unwrap_or_default(),
    };
    let latest_url = format!("{base}/v1/devmap-cache/latest");
    let published = publish_latest(&latest_url, &token, &latest_req)?;

    let _ = write_local_cache_state(
        root,
        &LocalCacheState {
            last_digest: archive_sha256.clone(),
            schema_version: manifest.schema_version,
            repo_root_hash: repo_root_hash.clone(),
        },
    );

    Ok(PushReport {
        scope: scope_str,
        space_id: resolved_space_id,
        repo_root_hash,
        schema_version: manifest.schema_version,
        digest: archive_sha256,
        head_sha: if published.head_sha.is_empty() {
            head_sha
        } else {
            published.head_sha
        },
        bytes: usize::try_from(archive_bytes_len).unwrap_or(usize::MAX),
        entries: manifest.entries.len(),
        key: published.key,
        updated_at: published.updated_at,
    })
}

/// Resolve latest digest (when omitted), request a presigned download URL from
/// GitPulse Relay, download, verify SHA-256, and atomically unpack into `db_path`.
/// Test-only shorthand; the `cache pull` command calls [`pull_cache_opts`].
#[cfg(test)]
pub fn pull_cache(
    root: &Path,
    db_path: &Path,
    relay_url: &str,
    space_id: Option<&str>,
    expected_digest: Option<&str>,
    repo_root_hash: &str,
    bearer_token: &str,
) -> Result<(CacheManifest, String)> {
    pull_cache_opts(
        root,
        db_path,
        relay_url,
        None,
        space_id,
        expected_digest,
        repo_root_hash,
        bearer_token,
        &UnpackOptions {
            expected_repo_hash: Some(repo_root_hash.to_string()),
            allow_foreign_repo: false,
            require_git_head: false,
            allow_plaintext: false,
        },
    )
}

#[allow(clippy::too_many_arguments)]
pub fn pull_cache_opts(
    root: &Path,
    db_path: &Path,
    relay_url: &str,
    scope: Option<CacheScope>,
    space_id: Option<&str>,
    expected_digest: Option<&str>,
    repo_root_hash: &str,
    bearer_token: &str,
    unpack_opts: &UnpackOptions,
) -> Result<(CacheManifest, String)> {
    ensure!(
        !unpack_opts.allow_plaintext,
        "plaintext archives are forbidden on remote cache pull"
    );
    let enc_key = require_cache_encryption_key()?;
    let token = validate_relay_token(bearer_token)?;
    let base = validate_relay_base_url(relay_url, "--relay-url")?;
    let relay_is_loopback = base.starts_with("http://");
    let repo_root_hash = validate_hex64(repo_root_hash, "repo_root_hash")?;
    let (resolved_scope, resolved_space_id) = resolve_scope_and_space_id(scope, space_id)?;
    let scope_str = resolved_scope.as_str().to_string();

    let requested_digest = match expected_digest {
        Some(d) => validate_hex64(d, "--digest")?,
        None => {
            let latest = fetch_latest(
                &base,
                &token,
                resolved_scope,
                resolved_space_id.as_deref(),
                &repo_root_hash,
                CURRENT_SCHEMA_VERSION,
            )?;
            latest.digest
        }
    };
    let req = PresignRequest {
        scope: scope_str,
        space_id: resolved_space_id,
        repo_hash: repo_root_hash.clone(),
        schema_version: CURRENT_SCHEMA_VERSION,
        digest: Some(requested_digest.clone()),
        action: "download".to_string(),
        bytes: None,
    };
    let presign_url = format!("{base}/v1/devmap-cache/presign");
    let presign = request_presign(&presign_url, &token, &req)?;
    // C7: presigned URL MUST use https:// unless --relay-url itself is loopback http://.
    let download_url =
        validate_url_with_policy(&presign.url, "presigned download URL", relay_is_loopback)?;
    let method = presign.method.as_deref().unwrap_or("GET");
    ensure!(
        method.eq_ignore_ascii_case("GET"),
        "unsupported presigned download method {method:?}"
    );

    if let Some(srv_d) = presign.digest.or(presign.sha256) {
        let srv_d = validate_hex64(&srv_d, "presign response digest")?;
        ensure!(
            requested_digest == srv_d,
            "presign response digest {srv_d} does not match requested digest {requested_digest}"
        );
    }

    let safe_headers: BTreeMap<String, String> = presign
        .headers
        .into_iter()
        .filter(|(k, _)| !is_forbidden_relay_header(k))
        .collect();
    let tmp_dir = create_private_temp_dir()?;
    let _tmp_cleanup = DirCleanupGuard(tmp_dir.clone());
    let download_path = tmp_dir.join("download.dmc");

    let (status, _downloaded_bytes, actual_digest) = http_download_to_file(
        "GET",
        &download_url,
        &safe_headers,
        None,
        &download_path,
        MAX_DMC2_COMPRESSED_BYTES,
    )?;
    if !(200..300).contains(&status) {
        let mut snippet = Vec::new();
        if let Ok(f) = std::fs::File::open(&download_path) {
            let _ = f.take(4096).read_to_end(&mut snippet);
        }
        bail!(
            "cache download failed with HTTP {status}: {}",
            sanitize_error_snippet(&snippet)
        );
    }
    ensure!(
        actual_digest == requested_digest,
        "downloaded cache SHA-256 mismatch: expected {requested_digest}, got {actual_digest}"
    );
    let magic = read_magic4(&download_path)?;
    ensure!(
        is_encrypted_container(&magic),
        "refusing unencrypted remote cache payload (must start with DMC1 or DMC2)"
    );

    let manifest =
        unpack_file_into_store_inner(root, db_path, &download_path, unpack_opts, Some(&enc_key))?;
    let _ = write_local_cache_state(
        root,
        &LocalCacheState {
            last_digest: actual_digest.clone(),
            schema_version: manifest.schema_version,
            repo_root_hash,
        },
    );
    Ok((manifest, actual_digest))
}

fn read_local_cache_state(root: &Path) -> Option<LocalCacheState> {
    let p = state_dir(root).join(CACHE_STATE_FILE);
    let bytes = std::fs::read(p).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    Some(LocalCacheState {
        last_digest: v.get("last_digest")?.as_str()?.to_string(),
        schema_version: v.get("schema_version")?.as_i64()? as i32,
        repo_root_hash: v.get("repo_root_hash")?.as_str()?.to_string(),
    })
}

fn write_local_cache_state(root: &Path, state: &LocalCacheState) -> Result<()> {
    let p = state_dir(root).join(CACHE_STATE_FILE);
    ensure_parent(&p)?;
    let bytes = serde_json::to_vec_pretty(&serde_json::json!({
        "last_digest": state.last_digest,
        "schema_version": state.schema_version,
        "repo_root_hash": state.repo_root_hash,
    }))?;
    write_file_atomic(&p, &bytes)
}

fn request_presign(url: &str, bearer_token: &str, req: &PresignRequest) -> Result<PresignResponse> {
    let body = req.to_json_bytes()?;
    let mut headers = BTreeMap::new();
    headers.insert("Content-Type".to_string(), "application/json".to_string());
    headers.insert("Accept".to_string(), "application/json".to_string());
    let (status, resp_bytes) = http_request(
        "POST",
        url,
        &headers,
        Some(bearer_token),
        Some(&body),
        1024 * 1024,
    )?;
    ensure!(
        (200..300).contains(&status),
        "relay presign request failed with HTTP {status}: {}",
        sanitize_error_snippet(&resp_bytes)
    );
    PresignResponse::from_json_slice(&resp_bytes)
}

fn publish_latest(
    url: &str,
    bearer_token: &str,
    req: &PublishLatestRequest,
) -> Result<LatestPointerResponse> {
    let body = req.to_json_bytes()?;
    let mut headers = BTreeMap::new();
    headers.insert("Content-Type".to_string(), "application/json".to_string());
    headers.insert("Accept".to_string(), "application/json".to_string());
    let (status, resp_bytes) = http_request(
        "PUT",
        url,
        &headers,
        Some(bearer_token),
        Some(&body),
        1024 * 1024,
    )?;
    ensure!(
        (200..300).contains(&status),
        "relay latest publish failed with HTTP {status}: {}",
        sanitize_error_snippet(&resp_bytes)
    );
    let published = LatestPointerResponse::from_json_slice(&resp_bytes)?;
    ensure!(
        published.digest == req.digest,
        "relay latest publish response digest ({}) does not match uploaded digest ({})",
        published.digest,
        req.digest
    );
    ensure!(
        published.repo_hash == req.repo_hash,
        "relay latest publish response repo_hash ({}) does not match requested repo_hash ({})",
        published.repo_hash,
        req.repo_hash
    );
    ensure!(
        published.schema_version == req.schema_version,
        "relay latest publish response schema_version ({}) does not match uploaded schema_version ({})",
        published.schema_version,
        req.schema_version
    );
    Ok(published)
}

fn fetch_latest(
    base_url: &str,
    bearer_token: &str,
    scope: CacheScope,
    space_id: Option<&str>,
    repo_root_hash: &str,
    schema_version: i32,
) -> Result<LatestPointerResponse> {
    let scope_str = scope.as_str();
    let mut query = format!(
        "scope={}&repo_hash={}&schema_version={}",
        percent_encode_query(scope_str),
        percent_encode_query(repo_root_hash),
        schema_version,
    );
    if let Some(sid) = space_id {
        query.push_str("&space_id=");
        query.push_str(&percent_encode_query(sid));
    }
    let url = format!("{base_url}/v1/devmap-cache/latest?{query}");
    let mut headers = BTreeMap::new();
    headers.insert("Accept".to_string(), "application/json".to_string());
    let (status, resp_bytes) =
        http_request("GET", &url, &headers, Some(bearer_token), None, 1024 * 1024)?;
    if status == 404 {
        bail!(
            "no remote devmap cache found on relay for scope={scope_str} repo_hash={repo_root_hash} schema_version={schema_version} (HTTP 404): {}",
            sanitize_error_snippet(&resp_bytes)
        );
    }
    ensure!(
        (200..300).contains(&status),
        "relay latest lookup failed with HTTP {status}: {}",
        sanitize_error_snippet(&resp_bytes)
    );
    let latest = LatestPointerResponse::from_json_slice(&resp_bytes)?;
    ensure!(
        latest.scope == scope_str,
        "relay latest response scope ({:?}) does not match requested scope ({scope_str:?})",
        latest.scope
    );
    match scope {
        CacheScope::Space => {
            ensure!(
                latest.space_id.as_deref() == space_id,
                "relay latest response space_id ({:?}) does not match requested space_id ({:?})",
                latest.space_id,
                space_id
            );
        }
        CacheScope::Account => {
            ensure!(
                latest.space_id.is_none(),
                "relay latest response returned unexpected space_id for account scope"
            );
        }
    }
    ensure!(
        latest.repo_hash == repo_root_hash,
        "relay latest response repo_hash ({}) does not match requested repo_hash ({repo_root_hash})",
        latest.repo_hash
    );
    ensure!(
        latest.schema_version == schema_version,
        "relay latest response schema_version ({}) does not match local schema_version ({schema_version})",
        latest.schema_version
    );
    ensure!(
        latest.bytes > 0 && latest.bytes <= MAX_DMC2_COMPRESSED_BYTES,
        "relay latest response bytes ({}) out of allowed range (1..={MAX_DMC2_COMPRESSED_BYTES})",
        latest.bytes
    );
    Ok(latest)
}

fn redact_bearer_tokens(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let rest = &text[i..];
        let matched = rest.len() >= 7
            && rest.as_bytes()[..7].eq_ignore_ascii_case(b"bearer ")
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric());
        if matched {
            out.push_str("Bearer <redacted>");
            i += 7;
            while i < bytes.len() && bytes[i] == b' ' {
                i += 1;
            }
            while i < bytes.len()
                && !bytes[i].is_ascii_whitespace()
                && !matches!(bytes[i], b'"' | b'\'' | b',' | b'}' | b')' | b'>')
            {
                i += 1;
            }
            continue;
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_url_query_strings(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(scheme_pos) = rest
        .find("http://")
        .into_iter()
        .chain(rest.find("https://"))
        .min()
    {
        out.push_str(&rest[..scheme_pos]);
        let url_start = &rest[scheme_pos..];
        let url_end = url_start
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | '>' | ')' | ']' | '}' | ',')
            })
            .unwrap_or(url_start.len());
        let token = &url_start[..url_end];
        if let Some(q_pos) = token.find('?') {
            out.push_str(&redact_url_for_display(&token[..q_pos]));
            out.push_str("?<redacted>");
        } else {
            out.push_str(&redact_url_for_display(token));
        }
        rest = &url_start[url_end..];
    }
    out.push_str(rest);
    out
}

fn sanitize_error_snippet(bytes: &[u8]) -> String {
    let raw = String::from_utf8_lossy(bytes);
    let cleaned: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let redacted = redact_bearer_tokens(&redact_url_query_strings(&cleaned));
    redacted
        .chars()
        .take(160)
        .collect::<String>()
        .trim()
        .to_string()
}

// ---------------------------------------------------------------------------
// Minimal zero-dependency HTTP/1.1 (loopback) + curl-config (HTTPS) transport
// ---------------------------------------------------------------------------

/// Transfer timeout aligned with `CACHE_SYNC_CHILD_BOUNDS` (600 seconds in
/// `devmap-serve/src/cache_sync.rs`) so multi-GiB uploads/downloads complete.
const CURL_MAX_TIME_SECS: u64 = 600;

fn http_upload_file(
    method: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
    bearer_token: Option<&str>,
    body_path: &Path,
    max_response_bytes: usize,
) -> Result<(u16, Vec<u8>)> {
    if url.starts_with("http://") {
        http_loopback_upload_file(
            method,
            url,
            headers,
            bearer_token,
            body_path,
            max_response_bytes,
        )
    } else if url.starts_with("https://") {
        let tmp_dir = create_private_temp_dir()?;
        let _cleanup = DirCleanupGuard(tmp_dir.clone());
        let resp_path = tmp_dir.join("resp.bin");
        let status = https_curl_transfer(
            method,
            url,
            headers,
            bearer_token,
            Some(body_path),
            &resp_path,
            max_response_bytes as u64,
        )?;
        let resp_bytes = std::fs::read(&resp_path)?;
        Ok((status, resp_bytes))
    } else {
        bail!(
            "unsupported URL scheme in {:?}",
            redact_url_for_display(url)
        )
    }
}

fn http_download_to_file(
    method: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
    bearer_token: Option<&str>,
    dest_path: &Path,
    max_response_bytes: u64,
) -> Result<(u16, u64, String)> {
    if url.starts_with("http://") {
        http_loopback_download_to_file(
            method,
            url,
            headers,
            bearer_token,
            dest_path,
            max_response_bytes,
        )
    } else if url.starts_with("https://") {
        let status = https_curl_transfer(
            method,
            url,
            headers,
            bearer_token,
            None,
            dest_path,
            max_response_bytes,
        )?;
        let meta = std::fs::metadata(dest_path)?;
        ensure!(
            meta.len() <= max_response_bytes,
            "HTTPS response ({} bytes) exceeds maximum allowed size ({max_response_bytes} bytes)",
            meta.len()
        );
        if (200..300).contains(&status) {
            let (len, digest) = sha256_file_streaming(dest_path)?;
            Ok((status, len, digest))
        } else {
            Ok((status, meta.len(), String::new()))
        }
    } else {
        bail!(
            "unsupported URL scheme in {:?}",
            redact_url_for_display(url)
        )
    }
}

fn http_loopback_connect(url: &str) -> Result<(TcpStream, String, String)> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| anyhow!("expected http:// URL"))?;
    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let connect_addr = if authority.contains(':') && !authority.ends_with(']') {
        authority.to_string()
    } else {
        format!("{authority}:80")
    };
    let stream = TcpStream::connect(&connect_addr)
        .with_context(|| format!("failed to connect to {connect_addr}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(CURL_MAX_TIME_SECS)))?;
    stream.set_write_timeout(Some(Duration::from_secs(CURL_MAX_TIME_SECS)))?;
    Ok((stream, authority.to_string(), path_and_query.to_string()))
}

fn write_http_request_head(
    stream: &mut TcpStream,
    method: &str,
    authority: &str,
    path_and_query: &str,
    headers: &BTreeMap<String, String>,
    bearer_token: Option<&str>,
    content_length: Option<u64>,
) -> Result<()> {
    let mut req =
        format!("{method} {path_and_query} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n");
    if let Some(len) = content_length {
        req.push_str(&format!("Content-Length: {len}\r\n"));
    }
    if let Some(tok) = bearer_token {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    for (k, v) in headers {
        ensure!(
            !k.bytes().any(|b| b == b'\r' || b == b'\n')
                && !v.bytes().any(|b| b == b'\r' || b == b'\n'),
            "invalid HTTP header"
        );
        if !is_forbidden_relay_header(k) {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes())?;
    Ok(())
}

fn http_loopback_upload_file(
    method: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
    bearer_token: Option<&str>,
    body_path: &Path,
    max_response_bytes: usize,
) -> Result<(u16, Vec<u8>)> {
    let body_meta = std::fs::metadata(body_path)?;
    let (mut stream, authority, path_and_query) = http_loopback_connect(url)?;
    write_http_request_head(
        &mut stream,
        method,
        &authority,
        &path_and_query,
        headers,
        bearer_token,
        Some(body_meta.len()),
    )?;
    if body_meta.len() > 0 {
        let mut f = std::fs::File::open(body_path)?;
        io::copy(&mut f, &mut stream)?;
    }
    stream.flush()?;

    let max_wire = max_response_bytes.saturating_add(64 * 1024);
    let mut raw = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ensure!(
            raw.len().saturating_add(n) <= max_wire,
            "HTTP response exceeds maximum allowed size of {max_response_bytes} bytes"
        );
        raw.extend_from_slice(&buf[..n]);
    }
    parse_http_response_bytes(&raw, max_response_bytes)
}

fn read_http_response_head<R: Read>(reader: &mut R) -> Result<(u16, bool, Vec<u8>)> {
    const MAX_HDR: usize = 64 * 1024;
    let mut head = Vec::new();
    let mut buf = [0u8; 4096];
    let hdr_end = loop {
        if let Some(pos) = head.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let n = reader.read(&mut buf)?;
        if n == 0 {
            bail!("malformed HTTP response (missing header terminator)");
        }
        ensure!(
            head.len().saturating_add(n) <= MAX_HDR,
            "HTTP response headers exceed {MAX_HDR} bytes"
        );
        head.extend_from_slice(&buf[..n]);
    };
    let hdr_text = std::str::from_utf8(&head[..hdr_end])
        .map_err(|_| anyhow!("non-UTF-8 HTTP response headers"))?;
    let mut lines = hdr_text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| anyhow!("empty HTTP status line"))?;
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| anyhow!("malformed HTTP status line {status_line:?}"))?
        .parse()
        .context("invalid HTTP status code")?;
    let mut is_chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
        }
    }
    let leftover = head[hdr_end + 4..].to_vec();
    Ok((status_code, is_chunked, leftover))
}

fn stream_chunked_body_to_writer<R: io::BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    max_bytes: u64,
) -> Result<u64> {
    let mut total = 0u64;
    let mut line = String::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        ensure!(n > 0, "truncated chunked response");
        let size_str = line.trim().split(';').next().unwrap_or("").trim();
        let size = u64::from_str_radix(size_str, 16)
            .with_context(|| format!("invalid chunk size {size_str:?}"))?;
        if size == 0 {
            break;
        }
        total = total
            .checked_add(size)
            .ok_or_else(|| anyhow!("chunked HTTP response size overflow"))?;
        ensure!(
            total <= max_bytes,
            "chunked HTTP response exceeds maximum allowed size ({max_bytes} bytes)"
        );
        let mut remaining = size;
        while remaining > 0 {
            let want = (remaining as usize).min(buf.len());
            let r = reader.read(&mut buf[..want])?;
            ensure!(r > 0, "truncated chunk payload");
            writer.write_all(&buf[..r])?;
            remaining -= r as u64;
        }
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf)?;
    }
    Ok(total)
}

fn http_loopback_download_to_file(
    method: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
    bearer_token: Option<&str>,
    dest_path: &Path,
    max_response_bytes: u64,
) -> Result<(u16, u64, String)> {
    let (mut stream, authority, path_and_query) = http_loopback_connect(url)?;
    write_http_request_head(
        &mut stream,
        method,
        &authority,
        &path_and_query,
        headers,
        bearer_token,
        None,
    )?;
    stream.flush()?;

    let (status_code, is_chunked, leftover) = read_http_response_head(&mut stream)?;
    let out_file = open_private_new_file(dest_path)?;
    let mut hashing = HashingWriter::new(BufWriter::new(out_file));
    let mut combined = io::Cursor::new(leftover).chain(stream);

    if is_chunked {
        let mut buf_reader = BufReader::new(combined);
        stream_chunked_body_to_writer(&mut buf_reader, &mut hashing, max_response_bytes)?;
    } else {
        let mut total = 0u64;
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = combined.read(&mut buf)?;
            if n == 0 {
                break;
            }
            total = total
                .checked_add(n as u64)
                .ok_or_else(|| anyhow!("HTTP response size overflow"))?;
            ensure!(
                total <= max_response_bytes,
                "HTTP response body ({total} bytes) exceeds maximum allowed size ({max_response_bytes} bytes)"
            );
            hashing.write_all(&buf[..n])?;
        }
    }

    let (buf_writer, written, digest) = hashing.finish()?;
    let file = buf_writer
        .into_inner()
        .map_err(|e| anyhow!("failed to flush downloaded cache file: {}", e.error()))?;
    file.sync_all()?;
    Ok((status_code, written, digest))
}

fn parse_http_response_bytes(raw: &[u8], max_response_bytes: usize) -> Result<(u16, Vec<u8>)> {
    let hdr_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow!("malformed HTTP response (missing header terminator)"))?;
    let hdr_text = std::str::from_utf8(&raw[..hdr_end])
        .map_err(|_| anyhow!("non-UTF-8 HTTP response headers"))?;
    let mut lines = hdr_text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| anyhow!("empty HTTP status line"))?;
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| anyhow!("malformed HTTP status line {status_line:?}"))?
        .parse()
        .context("invalid HTTP status code")?;

    let mut is_chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
        }
    }

    let body_raw = &raw[hdr_end + 4..];
    let decoded = if is_chunked {
        decode_chunked(body_raw, max_response_bytes)?
    } else {
        ensure!(
            body_raw.len() <= max_response_bytes,
            "HTTP response body ({} bytes) exceeds maximum allowed size ({max_response_bytes} bytes)",
            body_raw.len()
        );
        body_raw.to_vec()
    };
    Ok((status_code, decoded))
}

fn http_request(
    method: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
    bearer_token: Option<&str>,
    body: Option<&[u8]>,
    max_response_bytes: usize,
) -> Result<(u16, Vec<u8>)> {
    if url.starts_with("http://") {
        http_loopback_request(method, url, headers, bearer_token, body, max_response_bytes)
    } else if url.starts_with("https://") {
        https_curl_request(method, url, headers, bearer_token, body, max_response_bytes)
    } else {
        bail!(
            "unsupported URL scheme in {:?}",
            redact_url_for_display(url)
        )
    }
}

fn http_loopback_request(
    method: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
    bearer_token: Option<&str>,
    body: Option<&[u8]>,
    max_response_bytes: usize,
) -> Result<(u16, Vec<u8>)> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| anyhow!("expected http:// URL"))?;
    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let connect_addr = if authority.contains(':') && !authority.ends_with(']') {
        authority.to_string()
    } else {
        format!("{authority}:80")
    };
    let mut stream = TcpStream::connect(&connect_addr)
        .with_context(|| format!("failed to connect to {connect_addr}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;

    let mut req =
        format!("{method} {path_and_query} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n");
    if let Some(payload) = body {
        req.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    if let Some(tok) = bearer_token {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    for (k, v) in headers {
        ensure!(
            !k.bytes().any(|b| b == b'\r' || b == b'\n')
                && !v.bytes().any(|b| b == b'\r' || b == b'\n'),
            "invalid HTTP header"
        );
        if !is_forbidden_relay_header(k) {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes())?;
    if let Some(payload) = body {
        if !payload.is_empty() {
            stream.write_all(payload)?;
        }
    }
    stream.flush()?;

    // Read response with hard upper bound (headers + max_response_bytes).
    let max_wire = max_response_bytes.saturating_add(64 * 1024);
    let mut raw = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ensure!(
            raw.len().saturating_add(n) <= max_wire,
            "HTTP response exceeds maximum allowed size of {max_response_bytes} bytes"
        );
        raw.extend_from_slice(&buf[..n]);
    }

    let hdr_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow!("malformed HTTP response (missing header terminator)"))?;
    let hdr_text = std::str::from_utf8(&raw[..hdr_end])
        .map_err(|_| anyhow!("non-UTF-8 HTTP response headers"))?;
    let mut lines = hdr_text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| anyhow!("empty HTTP status line"))?;
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| anyhow!("malformed HTTP status line {status_line:?}"))?
        .parse()
        .context("invalid HTTP status code")?;

    let mut is_chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
        }
    }

    let body_raw = &raw[hdr_end + 4..];
    let decoded = if is_chunked {
        decode_chunked(body_raw, max_response_bytes)?
    } else {
        ensure!(
            body_raw.len() <= max_response_bytes,
            "HTTP response body ({} bytes) exceeds maximum allowed size ({max_response_bytes} bytes)",
            body_raw.len()
        );
        body_raw.to_vec()
    };
    Ok((status_code, decoded))
}

fn decode_chunked(raw: &[u8], max_bytes: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let nl = raw[pos..]
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| anyhow!("truncated chunked response"))?;
        let size_line = std::str::from_utf8(&raw[pos..pos + nl])
            .map_err(|_| anyhow!("non-UTF-8 chunk size"))?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_line, 16)
            .with_context(|| format!("invalid chunk size {size_line:?}"))?;
        pos += nl + 2;
        if size == 0 {
            break;
        }
        ensure!(
            out.len().saturating_add(size) <= max_bytes,
            "chunked HTTP response exceeds maximum allowed size ({max_bytes} bytes)"
        );
        ensure!(
            pos.checked_add(size + 2).is_some_and(|e| e <= raw.len()),
            "truncated chunk payload"
        );
        out.extend_from_slice(&raw[pos..pos + size]);
        pos += size + 2;
    }
    Ok(out)
}

fn resolve_trusted_curl_binary() -> Result<PathBuf> {
    #[cfg(unix)]
    const CANDIDATES: &[&str] = &["/usr/bin/curl", "/bin/curl"];
    #[cfg(not(unix))]
    const CANDIDATES: &[&str] = &["C:\\Windows\\System32\\curl.exe"];

    for candidate in CANDIDATES {
        let p = Path::new(candidate);
        if let Ok(meta) = std::fs::metadata(p) {
            if !meta.is_file() {
                continue;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if meta.uid() != 0 {
                    continue;
                }
            }
            return Ok(p.to_path_buf());
        }
    }
    bail!("trusted root-owned system curl binary not found in /usr/bin or /bin")
}

fn build_hardened_curl_args(
    method: &str,
    max_response_bytes: u64,
    cfg_path: &Path,
    resp_path: &Path,
    body_path: Option<&Path>,
) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = vec![
        // C6: `-q` MUST be the very first argument so ~/.curlrc is never read.
        "-q".into(),
        "--globoff".into(),
        "--proto".into(),
        "=https".into(),
        "--proto-redir".into(),
        "=https".into(),
        "--tlsv1.2".into(),
        "--max-redirs".into(),
        "0".into(),
        "--silent".into(),
        "--show-error".into(),
        "--max-time".into(),
        CURL_MAX_TIME_SECS.to_string().into(),
        "--max-filesize".into(),
        max_response_bytes.to_string().into(),
        "-X".into(),
        method.into(),
        "--config".into(),
        cfg_path.as_os_str().to_os_string(),
        "-o".into(),
        resp_path.as_os_str().to_os_string(),
        "-w".into(),
        "%{http_code}".into(),
    ];
    if let Some(bp) = body_path {
        args.push("--data-binary".into());
        args.push(format!("@{}", bp.display()).into());
    }
    args
}

fn create_private_temp_dir() -> Result<PathBuf> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mix =
        sha256_hex(format!("{}-{nanos}-{}", std::process::id(), next_unique_suffix()).as_bytes());
    let tmp_dir = std::env::temp_dir().join(format!("devmap-cache-{}", &mix[..24]));
    // Only Unix has a mode to set.
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(&tmp_dir)
        .with_context(|| format!("cannot create private temp dir {}", tmp_dir.display()))?;
    Ok(tmp_dir)
}

/// HTTPS transport via `curl` with `-q` (no ~/.curlrc), `--globoff`,
/// `--max-redirs 0`, `--proto =https`, trusted absolute curl path, and
/// URL + credentials passed strictly in a mode-0600 `--config` file (never in argv).
/// Streams request body directly from `body_path` (`--data-binary @<path>`) and
/// writes response body directly to `resp_path` (`-o <path>`).
fn https_curl_transfer(
    method: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
    bearer_token: Option<&str>,
    body_path: Option<&Path>,
    resp_path: &Path,
    max_response_bytes: u64,
) -> Result<u16> {
    ensure!(
        !url.bytes()
            .any(|b| b <= 0x20 || b == 0x7f || b == b'"' || b == b'\\'),
        "unsafe character in HTTPS URL"
    );
    let curl_bin = resolve_trusted_curl_binary()?;
    let tmp_dir = create_private_temp_dir()?;
    let _cleanup = DirCleanupGuard(tmp_dir.clone());

    let cfg_path = tmp_dir.join("curl.cfg");

    let mut cfg_contents = format!("url = \"{url}\"\n");
    if let Some(tok) = bearer_token {
        let safe_tok = validate_relay_token(tok)?;
        cfg_contents.push_str(&format!("header = \"Authorization: Bearer {safe_tok}\"\n"));
    }
    for (k, v) in headers {
        if is_forbidden_relay_header(k) {
            continue;
        }
        ensure!(
            !k.bytes()
                .any(|b| b == b'\r' || b == b'\n' || b == b'"' || b == b'\\')
                && !v
                    .bytes()
                    .any(|b| b == b'\r' || b == b'\n' || b == b'"' || b == b'\\'),
            "unsafe character in HTTP header"
        );
        cfg_contents.push_str(&format!("header = \"{k}: {v}\"\n"));
    }
    write_private_file(&cfg_path, cfg_contents.as_bytes())?;

    let args =
        build_hardened_curl_args(method, max_response_bytes, &cfg_path, resp_path, body_path);
    let output = std::process::Command::new(&curl_bin)
        .args(&args)
        .output()
        .with_context(|| {
            format!(
                "failed to execute {} for HTTPS cache transfer",
                curl_bin.display()
            )
        })?;
    ensure!(
        output.status.success(),
        "HTTPS transfer failed: {}",
        sanitize_error_snippet(&output.stderr)
    );
    let status_text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let status: u16 = status_text
        .parse()
        .with_context(|| format!("unexpected curl HTTP status output {status_text:?}"))?;
    let resp_meta = std::fs::metadata(resp_path)?;
    ensure!(
        resp_meta.len() <= max_response_bytes,
        "HTTPS response ({} bytes) exceeds maximum allowed size ({max_response_bytes} bytes)",
        resp_meta.len()
    );
    Ok(status)
}

fn https_curl_request(
    method: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
    bearer_token: Option<&str>,
    body: Option<&[u8]>,
    max_response_bytes: usize,
) -> Result<(u16, Vec<u8>)> {
    let tmp_dir = create_private_temp_dir()?;
    let _cleanup = DirCleanupGuard(tmp_dir.clone());
    let resp_path = tmp_dir.join("resp.bin");
    let body_path = tmp_dir.join("req.bin");
    let body_arg = if let Some(payload) = body {
        write_private_file(&body_path, payload)?;
        Some(body_path.as_path())
    } else {
        None
    };
    let status = https_curl_transfer(
        method,
        url,
        headers,
        bearer_token,
        body_arg,
        &resp_path,
        max_response_bytes as u64,
    )?;
    let resp_bytes = std::fs::read(&resp_path)?;
    Ok((status, resp_bytes))
}

fn write_private_file(path: &Path, data: &[u8]) -> Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    f.write_all(data)?;
    f.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache_archive::{pack_tar_gz, write_tar};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex, MutexGuard};

    static ENV_LOCK: Mutex<()> = Mutex::new(());
    const TEST_CACHE_KEY_B64: &str = "MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=";

    struct CacheEnvGuard {
        _lock: MutexGuard<'static, ()>,
        prev: Option<std::ffi::OsString>,
    }

    impl CacheEnvGuard {
        fn set(val: &str) -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let prev = std::env::var_os(CACHE_ENCRYPTION_KEY_ENV);
            std::env::set_var(CACHE_ENCRYPTION_KEY_ENV, val);
            Self { _lock: lock, prev }
        }

        fn unset() -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let prev = std::env::var_os(CACHE_ENCRYPTION_KEY_ENV);
            std::env::remove_var(CACHE_ENCRYPTION_KEY_ENV);
            Self { _lock: lock, prev }
        }
    }

    impl Drop for CacheEnvGuard {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var(CACHE_ENCRYPTION_KEY_ENV, v),
                None => std::env::remove_var(CACHE_ENCRYPTION_KEY_ENV),
            }
        }
    }

    fn scratch_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "devmap-cache-test-{label}-{}",
            next_unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn build_indexed_repo(label: &str) -> (PathBuf, PathBuf) {
        let repo = scratch_dir(label);
        std::fs::write(
            repo.join("lib.rs"),
            "pub fn cache_roundtrip_fn() -> u32 { 42 }\n",
        )
        .unwrap();
        let db = devmap_extract::paths::store_path(&repo);
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let store = Store::open(&db).unwrap();
        let extraction =
            devmap_extract::extract_file("lib.rs", "pub fn cache_roundtrip_fn() -> u32 { 42 }\n");
        let resolved = devmap_resolve::Resolver::new()
            .resolve_all(std::slice::from_ref(&extraction))
            .unwrap();
        let analysis = devmap_analyze::analyze(std::slice::from_ref(&extraction), &resolved);
        store
            .save_generation(&[extraction], &resolved, &analysis)
            .unwrap();
        (repo, db)
    }

    #[test]
    fn pack_and_unpack_roundtrip_restores_queryable_store() {
        let _env = CacheEnvGuard::set(TEST_CACHE_KEY_B64);
        let (src_repo, src_db) = build_indexed_repo("pack-src");
        let dst_repo = scratch_dir("pack-dst");
        let dst_db = devmap_extract::paths::store_path(&dst_repo);

        let repo_hash = resolve_repo_hash(&src_repo, None).unwrap();
        let (dmc2, manifest, digest) = pack_store_to_bytes(&src_repo, &src_db, &repo_hash).unwrap();
        assert!(
            is_dmc2_container(&dmc2),
            "packed archive must be encrypted DMC2 by default when key is set"
        );
        assert_eq!(manifest.schema_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(manifest.format_version, CACHE_FORMAT_VERSION);
        assert_eq!(
            manifest.resolution_reuse_epoch.as_deref(),
            Some(RESOLUTION_REUSE_EPOCH)
        );
        assert_eq!(
            manifest.resolution_reuse_dir.as_deref(),
            Some(resolution_reuse_dir_name().as_str())
        );
        assert_eq!(digest.len(), 64);

        let unpacked = unpack_bytes_into_store_opts(
            &dst_repo,
            &dst_db,
            &dmc2,
            &UnpackOptions {
                expected_repo_hash: Some(repo_hash.clone()),
                allow_foreign_repo: false,
                require_git_head: false,
                allow_plaintext: false,
            },
        )
        .unwrap();
        assert_eq!(unpacked.schema_version, CURRENT_SCHEMA_VERSION);
        assert!(dst_db.is_file());

        let reopened = Store::open_existing(&dst_db).unwrap().unwrap();
        let engine = devmap_query::StoreQueryEngine::new(&reopened);
        let resp = engine
            .search(devmap_query::Request {
                query: "cache_roundtrip_fn".to_string(),
                token_budget: 2000,
                min_confidence: 0.0,
                max_depth: 1,
            })
            .unwrap();
        assert!(
            resp.items
                .iter()
                .any(|h| h.symbol_name.contains("cache_roundtrip_fn")),
            "unpacked store must serve indexed symbols: {:?}",
            resp.items
        );

        let _ = std::fs::remove_dir_all(&src_repo);
        let _ = std::fs::remove_dir_all(&dst_repo);
    }

    #[test]
    fn unpack_rejects_schema_mismatch_and_bad_entry_digest() {
        let _env = CacheEnvGuard::unset();
        let (src_repo, src_db) = build_indexed_repo("bad-manifest");
        let dst_repo = scratch_dir("bad-manifest-dst");
        let dst_db = devmap_extract::paths::store_path(&dst_repo);
        let db_bytes = std::fs::read(&src_db).unwrap();

        // 1. Schema version mismatch
        let bad_schema = CacheManifest {
            format_version: CACHE_FORMAT_VERSION,
            schema_version: CURRENT_SCHEMA_VERSION - 1,
            extraction_schema_version: devmap_extract::cache::EXTRACTION_SCHEMA_VERSION.to_string(),
            resolution_reuse_epoch: None,
            resolution_reuse_dir: None,
            repo_root_hash: sha256_hex(b"repo"),
            git_head: String::new(),
            entries: vec![CacheManifestEntry {
                path: DB_ENTRY_NAME.to_string(),
                size: db_bytes.len() as u64,
                sha256: sha256_hex(&db_bytes),
            }],
            manifest_hmac: None,
        };
        let gz = pack_tar_gz(&[
            (
                MANIFEST_ENTRY_NAME.to_string(),
                serde_json::to_vec(&bad_schema.to_json_value()).unwrap(),
            ),
            (DB_ENTRY_NAME.to_string(), db_bytes.clone()),
        ])
        .unwrap();
        let err = unpack_bytes_into_store_opts(
            &dst_repo,
            &dst_db,
            &gz,
            &UnpackOptions {
                expected_repo_hash: None,
                allow_foreign_repo: true,
                require_git_head: false,
                allow_plaintext: true,
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("schema_version"), "{err}");
        assert!(!dst_db.exists());

        // 2. Bad SHA-256 digest in manifest
        let bad_digest = CacheManifest {
            format_version: CACHE_FORMAT_VERSION,
            schema_version: CURRENT_SCHEMA_VERSION,
            extraction_schema_version: devmap_extract::cache::EXTRACTION_SCHEMA_VERSION.to_string(),
            resolution_reuse_epoch: None,
            resolution_reuse_dir: None,
            repo_root_hash: sha256_hex(b"repo"),
            git_head: String::new(),
            entries: vec![CacheManifestEntry {
                path: DB_ENTRY_NAME.to_string(),
                size: db_bytes.len() as u64,
                sha256: "0".repeat(64),
            }],
            manifest_hmac: None,
        };
        let gz = pack_tar_gz(&[
            (
                MANIFEST_ENTRY_NAME.to_string(),
                serde_json::to_vec(&bad_digest.to_json_value()).unwrap(),
            ),
            (DB_ENTRY_NAME.to_string(), db_bytes),
        ])
        .unwrap();
        let err = unpack_bytes_into_store_opts(
            &dst_repo,
            &dst_db,
            &gz,
            &UnpackOptions {
                expected_repo_hash: None,
                allow_foreign_repo: true,
                require_git_head: false,
                allow_plaintext: true,
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("SHA-256 digest mismatch"), "{err}");
        assert!(!dst_db.exists());

        let _ = std::fs::remove_dir_all(&src_repo);
        let _ = std::fs::remove_dir_all(&dst_repo);
    }

    #[test]
    fn unpack_rejects_undeclared_extra_file() {
        let _env = CacheEnvGuard::unset();
        let (src_repo, src_db) = build_indexed_repo("extra-file");
        let dst_repo = scratch_dir("extra-file-dst");
        let dst_db = devmap_extract::paths::store_path(&dst_repo);
        let db_bytes = std::fs::read(&src_db).unwrap();

        let manifest = CacheManifest {
            format_version: CACHE_FORMAT_VERSION,
            schema_version: CURRENT_SCHEMA_VERSION,
            extraction_schema_version: devmap_extract::cache::EXTRACTION_SCHEMA_VERSION.to_string(),
            resolution_reuse_epoch: None,
            resolution_reuse_dir: None,
            repo_root_hash: sha256_hex(b"repo"),
            git_head: String::new(),
            entries: vec![CacheManifestEntry {
                path: DB_ENTRY_NAME.to_string(),
                size: db_bytes.len() as u64,
                sha256: sha256_hex(&db_bytes),
            }],
            manifest_hmac: None,
        };
        let tar = write_tar(&[
            (
                MANIFEST_ENTRY_NAME.to_string(),
                serde_json::to_vec(&manifest.to_json_value()).unwrap(),
            ),
            (DB_ENTRY_NAME.to_string(), db_bytes),
            ("sneaky.bin".to_string(), b"injected".to_vec()),
        ])
        .unwrap();
        let gz = gzip_compress(&tar);
        let err = unpack_bytes_into_store_opts(
            &dst_repo,
            &dst_db,
            &gz,
            &UnpackOptions {
                expected_repo_hash: None,
                allow_foreign_repo: true,
                require_git_head: false,
                allow_plaintext: true,
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("undeclared extra file"), "{err}");

        let _ = std::fs::remove_dir_all(&src_repo);
        let _ = std::fs::remove_dir_all(&dst_repo);
    }

    #[test]
    fn push_and_pull_mock_http_presign_server() {
        let _env = CacheEnvGuard::set(TEST_CACHE_KEY_B64);
        let (src_repo, src_db) = build_indexed_repo("http-src");
        let dst_repo = scratch_dir("http-dst");
        let dst_db = devmap_extract::paths::store_path(&dst_repo);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        let blobs: Arc<Mutex<BTreeMap<String, Vec<u8>>>> = Arc::new(Mutex::new(BTreeMap::new()));
        let tamper = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server_blobs = Arc::clone(&blobs);
        let server_tamper = Arc::clone(&tamper);
        let server_base = base_url.clone();

        let handle = std::thread::spawn(move || {
            // Serve 7 sequential requests: push(presign+PUT r2+PUT latest), pull(presign+GET), tampered pull(presign+GET)
            for _ in 0..7 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut raw = Vec::new();
                let mut buf = [0u8; 8192];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos);
                            let hdr = std::str::from_utf8(&raw[..pos]).unwrap();
                            for line in hdr.split("\r\n") {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(pos) = header_end {
                        if raw.len() >= pos + 4 + content_len {
                            break;
                        }
                    }
                }
                let pos = header_end.unwrap();
                let hdr = std::str::from_utf8(&raw[..pos]).unwrap();
                let body = &raw[pos + 4..pos + 4 + content_len];
                let first_line = hdr.split("\r\n").next().unwrap();
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap();
                let path = parts.next().unwrap();

                let (status, resp_body) = if method == "POST" && path == "/v1/devmap-cache/presign"
                {
                    let has_auth = hdr
                        .split("\r\n")
                        .any(|l| l.eq_ignore_ascii_case("Authorization: Bearer secret-relay-tok"));
                    if !has_auth {
                        (401, br#"{"error":"unauthorized"}"#.to_vec())
                    } else {
                        let req: serde_json::Value = serde_json::from_slice(body).unwrap();
                        let action = req["action"].as_str().unwrap();
                        let digest = req["digest"].as_str().unwrap_or("latest");
                        let repo_hash = req["repo_hash"].as_str().unwrap();
                        let schema_version = req["schema_version"].as_i64().unwrap();
                        let space_id = req["space_id"].as_str().unwrap_or("");
                        let key = format!(
                            "devmap-cache/spaces/{space_id}/{repo_hash}/v{schema_version}/{digest}.tar.gz"
                        );
                        let obj_url = format!("{server_base}/r2/{digest}");
                        let resp = serde_json::json!({
                            "url": obj_url,
                            "method": if action == "upload" { "PUT" } else { "GET" },
                            "key": key,
                            "expires_at": "2026-11-25T23:05:00Z",
                            "digest": digest,
                            "headers": {
                                "X-Amz-Checksum-Sha256": "dGVzdC1jaGVja3N1bS1iNjQ=",
                                "X-Amz-Content-Sha256": digest,
                                "Authorization": "Bearer should-be-stripped",
                            },
                        });
                        (200, serde_json::to_vec(&resp).unwrap())
                    }
                } else if method == "PUT" && path == "/v1/devmap-cache/latest" {
                    let has_auth = hdr
                        .split("\r\n")
                        .any(|l| l.eq_ignore_ascii_case("Authorization: Bearer secret-relay-tok"));
                    if !has_auth {
                        (401, br#"{"error":"unauthorized"}"#.to_vec())
                    } else {
                        let req: serde_json::Value = serde_json::from_slice(body).unwrap();
                        let mut resp = req.as_object().unwrap().clone();
                        resp.insert(
                            "updated_at".into(),
                            serde_json::json!("2026-11-25T23:00:00Z"),
                        );
                        (
                            200,
                            serde_json::to_vec(&serde_json::Value::Object(resp)).unwrap(),
                        )
                    }
                } else if method == "PUT" && path.starts_with("/r2/") {
                    let key = path.trim_start_matches("/r2/").to_string();
                    // Opus #85 residual (1): verify x-amz-checksum-sha256 & x-amz-content-sha256
                    // are forwarded verbatim while forbidden Authorization is stripped.
                    let has_checksum = hdr.split("\r\n").any(|l| {
                        l.eq_ignore_ascii_case("X-Amz-Checksum-Sha256: dGVzdC1jaGVja3N1bS1iNjQ=")
                    });
                    let has_content_sha = hdr
                        .split("\r\n")
                        .any(|l| l.eq_ignore_ascii_case(&format!("X-Amz-Content-Sha256: {key}")));
                    let leaked_auth = hdr
                        .split("\r\n")
                        .any(|l| l.to_ascii_lowercase().starts_with("authorization:"));
                    if !has_checksum || !has_content_sha || leaked_auth {
                        (403, b"sigv4 header mismatch".to_vec())
                    } else {
                        server_blobs.lock().unwrap().insert(key, body.to_vec());
                        (200, b"ok".to_vec())
                    }
                } else if method == "GET" && path.starts_with("/r2/") {
                    let key = path.trim_start_matches("/r2/").to_string();
                    let mut data = server_blobs.lock().unwrap().get(&key).cloned().unwrap();
                    if server_tamper.load(Ordering::SeqCst) {
                        data[0] ^= 0xFF;
                    }
                    (200, data)
                } else {
                    (404, b"not found".to_vec())
                };

                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp_body.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
                stream.write_all(&resp_body).unwrap();
                stream.flush().unwrap();
            }
        });

        let repo_hash = resolve_repo_hash(&src_repo, None).unwrap();
        let pushed = push_cache(
            &src_repo,
            &src_db,
            &base_url,
            Some("space-123"),
            &repo_hash,
            "secret-relay-tok",
        )
        .unwrap();
        assert_eq!(pushed.scope, "space");
        assert_eq!(pushed.schema_version, CURRENT_SCHEMA_VERSION);
        assert!(pushed.key.starts_with("devmap-cache/spaces/space-123/"));
        assert_eq!(pushed.updated_at, "2026-11-25T23:00:00Z");
        {
            let guard = blobs.lock().unwrap();
            let uploaded = guard.get(&pushed.digest).unwrap();
            assert!(
                is_dmc2_container(uploaded),
                "uploaded remote cache blob must be encrypted DMC2 container by default"
            );
        }

        let (pulled_manifest, pulled_digest) = pull_cache(
            &dst_repo,
            &dst_db,
            &base_url,
            Some("space-123"),
            Some(&pushed.digest),
            &repo_hash,
            "secret-relay-tok",
        )
        .unwrap();
        assert_eq!(pulled_digest, pushed.digest);
        assert_eq!(pulled_manifest.schema_version, CURRENT_SCHEMA_VERSION);
        assert!(dst_db.is_file());

        // Tampered download must fail closed on SHA-256 verification.
        tamper.store(true, Ordering::SeqCst);
        let dst_repo2 = scratch_dir("http-dst-tampered");
        let dst_db2 = devmap_extract::paths::store_path(&dst_repo2);
        let err = pull_cache(
            &dst_repo2,
            &dst_db2,
            &base_url,
            Some("space-123"),
            Some(&pushed.digest),
            &repo_hash,
            "secret-relay-tok",
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("SHA-256 mismatch"),
            "tampered download must fail SHA-256 check: {err}"
        );
        assert!(!dst_db2.exists());

        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&src_repo);
        let _ = std::fs::remove_dir_all(&dst_repo);
        let _ = std::fs::remove_dir_all(&dst_repo2);
    }

    #[test]
    fn relay_push_latest_and_pull_without_digest_roundtrip() {
        let _env = CacheEnvGuard::set(TEST_CACHE_KEY_B64);
        let (src_repo, src_db) = build_indexed_repo("relay-rt-src");
        let dst_space_repo = scratch_dir("relay-rt-dst-space");
        let dst_space_db = devmap_extract::paths::store_path(&dst_space_repo);
        let dst_acct_repo = scratch_dir("relay-rt-dst-acct");
        let dst_acct_db = devmap_extract::paths::store_path(&dst_acct_repo);
        let dst_miss_repo = scratch_dir("relay-rt-dst-miss");
        let dst_miss_db = devmap_extract::paths::store_path(&dst_miss_repo);
        let dst_bad_repo = scratch_dir("relay-rt-dst-bad");
        let dst_bad_db = devmap_extract::paths::store_path(&dst_bad_repo);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        let blobs: Arc<Mutex<BTreeMap<String, Vec<u8>>>> = Arc::new(Mutex::new(BTreeMap::new()));
        let latest_map: Arc<Mutex<BTreeMap<String, serde_json::Value>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let corrupt_latest_repo = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server_blobs = Arc::clone(&blobs);
        let server_latest = Arc::clone(&latest_map);
        let server_corrupt = Arc::clone(&corrupt_latest_repo);
        let server_base = base_url.clone();

        // 14 requests total:
        //  1-3: space push (POST /presign, PUT /r2, PUT /latest)
        //  4-6: space pull without digest (GET /latest, POST /presign, GET /r2)
        //  7-9: account push (POST /presign, PUT /r2, PUT /latest)
        // 10-12: account pull without digest (GET /latest, POST /presign, GET /r2)
        //   13: missing repo pull (GET /latest -> 404)
        //   14: tampered repo_hash in GET /latest -> fails closed before presign
        let handle = std::thread::spawn(move || {
            const ALLOWED_LATEST_KEYS: &[&str] = &[
                "scope",
                "space_id",
                "repo_hash",
                "schema_version",
                "digest",
                "head_sha",
                "bytes",
                "key",
            ];
            for _ in 0..14 {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut raw = Vec::new();
                let mut buf = [0u8; 8192];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos);
                            let hdr = std::str::from_utf8(&raw[..pos]).unwrap();
                            for line in hdr.split("\r\n") {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(pos) = header_end {
                        if raw.len() >= pos + 4 + content_len {
                            break;
                        }
                    }
                }
                let pos = header_end.unwrap();
                let hdr = std::str::from_utf8(&raw[..pos]).unwrap();
                let body = &raw[pos + 4..pos + 4 + content_len];
                let first_line = hdr.split("\r\n").next().unwrap();
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap();
                let full_target = parts.next().unwrap();
                let (path, query_str) = match full_target.split_once('?') {
                    Some((p, q)) => (p, q),
                    None => (full_target, ""),
                };
                let has_auth = hdr
                    .split("\r\n")
                    .any(|l| l.eq_ignore_ascii_case("Authorization: Bearer waylode-tok-42"));

                let (status, resp_body) = if method == "POST" && path == "/v1/devmap-cache/presign"
                {
                    if !has_auth {
                        (401, br#"{"error":"unauthorized"}"#.to_vec())
                    } else {
                        let req: serde_json::Value = serde_json::from_slice(body).unwrap();
                        let scope = req["scope"].as_str().unwrap();
                        let repo_hash = req["repo_hash"].as_str().unwrap();
                        let schema_version = req["schema_version"].as_i64().unwrap();
                        let digest = req["digest"].as_str().unwrap();
                        let action = req["action"].as_str().unwrap();
                        let key = if scope == "space" {
                            let sid = req["space_id"].as_str().unwrap();
                            format!(
                                "devmap-cache/spaces/{sid}/{repo_hash}/v{schema_version}/{digest}.tar.gz"
                            )
                        } else {
                            assert!(
                                req.get("space_id").is_none(),
                                "account presign must omit space_id: {req}"
                            );
                            format!(
                                "devmap-cache/accounts/7/{repo_hash}/v{schema_version}/{digest}.tar.gz"
                            )
                        };
                        let obj_url = format!(
                            "{server_base}/r2/{digest}?X-Amz-Signature=supersecret&X-Amz-Expires=300"
                        );
                        let resp = serde_json::json!({
                            "url": obj_url,
                            "method": if action == "upload" { "PUT" } else { "GET" },
                            "key": key,
                            "expires_at": "2026-11-25T23:05:00Z",
                            "headers": {
                                "X-Amz-Checksum-Sha256": "Y2hlY2tzdW0=",
                                "X-Amz-Content-Sha256": digest,
                            },
                        });
                        (200, serde_json::to_vec(&resp).unwrap())
                    }
                } else if method == "PUT" && path == "/v1/devmap-cache/latest" {
                    if !has_auth {
                        (401, br#"{"error":"unauthorized"}"#.to_vec())
                    } else {
                        let req: serde_json::Value = serde_json::from_slice(body).unwrap();
                        let obj = req.as_object().unwrap();
                        // Enforce relay strict JSON (no unknown keys).
                        for k in obj.keys() {
                            assert!(
                                ALLOWED_LATEST_KEYS.contains(&k.as_str()),
                                "unexpected key {k:?} in PUT /v1/devmap-cache/latest"
                            );
                        }
                        let scope = obj["scope"].as_str().unwrap();
                        let space_id = obj.get("space_id").and_then(|v| v.as_str()).unwrap_or("");
                        let repo_hash = obj["repo_hash"].as_str().unwrap();
                        let schema_version = obj["schema_version"].as_i64().unwrap();
                        let digest = obj["digest"].as_str().unwrap();
                        let head_sha = obj["head_sha"].as_str().unwrap();
                        let bytes = obj["bytes"].as_u64().unwrap();
                        let key = obj["key"].as_str().unwrap();
                        assert!(bytes > 0);
                        assert!(
                            head_sha.is_empty()
                                || (head_sha.len() == 40
                                    && head_sha.bytes().all(|b| b.is_ascii_hexdigit())),
                            "invalid head_sha {head_sha:?}"
                        );
                        let expected_key = if scope == "space" {
                            format!(
                                "devmap-cache/spaces/{space_id}/{repo_hash}/v{schema_version}/{digest}.tar.gz"
                            )
                        } else {
                            assert!(
                                obj.get("space_id").is_none(),
                                "account PUT /latest must omit space_id"
                            );
                            format!(
                                "devmap-cache/accounts/7/{repo_hash}/v{schema_version}/{digest}.tar.gz"
                            )
                        };
                        assert_eq!(key, expected_key);

                        let record = serde_json::json!({
                            "scope": scope,
                            "space_id": space_id,
                            "repo_hash": repo_hash,
                            "schema_version": schema_version,
                            "digest": digest,
                            "head_sha": head_sha,
                            "bytes": bytes,
                            "key": key,
                            "updated_at": "2026-11-25T23:01:02Z",
                        });
                        let lookup = format!("{scope}|{space_id}|{repo_hash}|{schema_version}");
                        server_latest.lock().unwrap().insert(lookup, record.clone());
                        (200, serde_json::to_vec(&record).unwrap())
                    }
                } else if method == "GET" && path == "/v1/devmap-cache/latest" {
                    if !has_auth {
                        (401, br#"{"error":"unauthorized"}"#.to_vec())
                    } else {
                        let mut qmap = BTreeMap::new();
                        for pair in query_str.split('&').filter(|s| !s.is_empty()) {
                            if let Some((k, v)) = pair.split_once('=') {
                                qmap.insert(k.to_string(), v.to_string());
                            }
                        }
                        let scope = qmap.get("scope").map(String::as_str).unwrap_or("");
                        let space_id = qmap.get("space_id").map(String::as_str).unwrap_or("");
                        if scope == "account" {
                            assert!(
                                !qmap.contains_key("space_id"),
                                "account GET /latest must omit space_id query param"
                            );
                        }
                        let repo_hash = qmap.get("repo_hash").map(String::as_str).unwrap_or("");
                        let schema_version =
                            qmap.get("schema_version").map(String::as_str).unwrap_or("");
                        let lookup = format!("{scope}|{space_id}|{repo_hash}|{schema_version}");
                        if let Some(mut rec) = server_latest.lock().unwrap().get(&lookup).cloned() {
                            if server_corrupt.load(Ordering::SeqCst) {
                                rec["repo_hash"] = serde_json::json!("f".repeat(64));
                            }
                            (200, serde_json::to_vec(&rec).unwrap())
                        } else {
                            (
                                404,
                                br#"{"error":"not_found","message":"no latest cache pointer"}"#
                                    .to_vec(),
                            )
                        }
                    }
                } else if method == "PUT" && path.starts_with("/r2/") {
                    let leaked_auth = hdr
                        .split("\r\n")
                        .any(|l| l.to_ascii_lowercase().starts_with("authorization:"));
                    let has_checksum = hdr
                        .split("\r\n")
                        .any(|l| l.eq_ignore_ascii_case("X-Amz-Checksum-Sha256: Y2hlY2tzdW0="));
                    assert!(
                        !leaked_auth,
                        "must never send bearer token to presigned PUT"
                    );
                    assert!(has_checksum, "must forward signed headers on presigned PUT");
                    assert!(
                        query_str.contains("X-Amz-Signature=supersecret"),
                        "presigned query string must be preserved verbatim"
                    );
                    let key = path.trim_start_matches("/r2/").to_string();
                    server_blobs.lock().unwrap().insert(key, body.to_vec());
                    (200, b"ok".to_vec())
                } else if method == "GET" && path.starts_with("/r2/") {
                    let leaked_auth = hdr
                        .split("\r\n")
                        .any(|l| l.to_ascii_lowercase().starts_with("authorization:"));
                    assert!(
                        !leaked_auth,
                        "must never send bearer token to presigned GET"
                    );
                    let key = path.trim_start_matches("/r2/").to_string();
                    let data = server_blobs.lock().unwrap().get(&key).cloned().unwrap();
                    (200, data)
                } else {
                    (404, b"not found".to_vec())
                };

                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp_body.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
                stream.write_all(&resp_body).unwrap();
                stream.flush().unwrap();
            }
        });

        let repo_hash = resolve_repo_hash(&src_repo, None).unwrap();

        // 1. Space scope push -> PUT /latest -> pull WITHOUT --digest into brand-new checkout.
        let space_push = push_cache_opts(
            &src_repo,
            &src_db,
            &base_url,
            Some(CacheScope::Space),
            Some("sp_team_42"),
            &repo_hash,
            "waylode-tok-42",
            false,
        )
        .unwrap();
        assert_eq!(space_push.scope, "space");
        assert_eq!(space_push.space_id.as_deref(), Some("sp_team_42"));
        assert_eq!(
            space_push.key,
            format!(
                "devmap-cache/spaces/sp_team_42/{repo_hash}/v{}/{}.tar.gz",
                CURRENT_SCHEMA_VERSION, space_push.digest
            )
        );
        assert_eq!(space_push.updated_at, "2026-11-25T23:01:02Z");

        let (pulled_space_manifest, pulled_space_digest) = pull_cache_opts(
            &dst_space_repo,
            &dst_space_db,
            &base_url,
            Some(CacheScope::Space),
            Some("sp_team_42"),
            None,
            &repo_hash,
            "waylode-tok-42",
            &UnpackOptions {
                expected_repo_hash: Some(repo_hash.clone()),
                allow_foreign_repo: false,
                require_git_head: false,
                allow_plaintext: false,
            },
        )
        .unwrap();
        assert_eq!(pulled_space_digest, space_push.digest);
        assert_eq!(pulled_space_manifest.schema_version, CURRENT_SCHEMA_VERSION);
        let reopened_space = Store::open_existing(&dst_space_db).unwrap().unwrap();
        let space_hits = devmap_query::StoreQueryEngine::new(&reopened_space)
            .search(devmap_query::Request {
                query: "cache_roundtrip_fn".to_string(),
                token_budget: 2000,
                min_confidence: 0.0,
                max_depth: 1,
            })
            .unwrap();
        assert!(space_hits
            .items
            .iter()
            .any(|h| h.symbol_name.contains("cache_roundtrip_fn")));

        // 2. Account scope push -> PUT /latest -> pull WITHOUT --digest into brand-new checkout.
        let acct_push = push_cache_opts(
            &src_repo,
            &src_db,
            &base_url,
            Some(CacheScope::Account),
            None,
            &repo_hash,
            "waylode-tok-42",
            false,
        )
        .unwrap();
        assert_eq!(acct_push.scope, "account");
        assert_eq!(acct_push.space_id, None);
        assert!(acct_push.key.starts_with("devmap-cache/accounts/7/"));

        let (_, pulled_acct_digest) = pull_cache_opts(
            &dst_acct_repo,
            &dst_acct_db,
            &base_url,
            Some(CacheScope::Account),
            None,
            None,
            &repo_hash,
            "waylode-tok-42",
            &UnpackOptions {
                expected_repo_hash: Some(repo_hash.clone()),
                allow_foreign_repo: false,
                require_git_head: false,
                allow_plaintext: false,
            },
        )
        .unwrap();
        assert_eq!(pulled_acct_digest, acct_push.digest);
        assert!(dst_acct_db.is_file());

        // 3. 404 on GET /latest fails closed without touching destination DB.
        let missing_repo_hash = "0".repeat(64);
        let err = pull_cache_opts(
            &dst_miss_repo,
            &dst_miss_db,
            &base_url,
            Some(CacheScope::Account),
            None,
            None,
            &missing_repo_hash,
            "waylode-tok-42",
            &UnpackOptions {
                expected_repo_hash: Some(missing_repo_hash.clone()),
                allow_foreign_repo: false,
                require_git_head: false,
                allow_plaintext: false,
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("404"), "{err}");
        assert!(!dst_miss_db.exists());

        // 4. Mismatched repo_hash in GET /latest response fails closed before presign.
        corrupt_latest_repo.store(true, Ordering::SeqCst);
        let err = pull_cache_opts(
            &dst_bad_repo,
            &dst_bad_db,
            &base_url,
            Some(CacheScope::Account),
            None,
            None,
            &repo_hash,
            "waylode-tok-42",
            &UnpackOptions {
                expected_repo_hash: Some(repo_hash.clone()),
                allow_foreign_repo: false,
                require_git_head: false,
                allow_plaintext: false,
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("repo_hash"), "{err}");
        assert!(!dst_bad_db.exists());

        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&src_repo);
        let _ = std::fs::remove_dir_all(&dst_space_repo);
        let _ = std::fs::remove_dir_all(&dst_acct_repo);
        let _ = std::fs::remove_dir_all(&dst_miss_repo);
        let _ = std::fs::remove_dir_all(&dst_bad_repo);
    }

    #[test]
    fn non_loopback_http_relay_url_and_ssrf_presign_url_are_rejected() {
        let err =
            validate_relay_or_presign_url("http://relay.example.com", "--relay-url").unwrap_err();
        assert!(err.to_string().contains("https://"), "{err}");
        assert!(validate_relay_or_presign_url("https://relay.example.com/", "--relay-url").is_ok());
        assert!(validate_relay_or_presign_url("http://127.0.0.1:8787", "--relay-url").is_ok());
        // Reject userinfo trick (127.0.0.1:80@evil.com)
        assert!(
            validate_relay_or_presign_url("http://127.0.0.1:80@evil.com/x", "--relay-url").is_err()
        );
        // C7: HTTPS relay must reject loopback HTTP presigned URL (SSRF prevention)
        assert!(
            validate_url_with_policy("http://127.0.0.1:9000/internal", "presign", false).is_err()
        );
        assert!(validate_url_with_policy("https://r2.example.com/obj", "presign", false).is_ok());
        // C6: curl globbing braces rejected in URL, quotes/backslashes rejected in token
        assert!(
            validate_url_with_policy("https://r2.example.com/{a,b}", "presign", false).is_err()
        );
        assert!(validate_relay_token("good-token_123").is_ok());
        assert!(validate_relay_token("bad\"token").is_err());
        assert!(validate_relay_token("bad\\token").is_err());
        // C6: `-q` is the very first curl argument, `--globoff` + `--max-redirs 0` are present,
        // and neither presigned URLs nor bearer tokens appear in curl argv.
        let args =
            build_hardened_curl_args("PUT", 1024, Path::new("/tmp/c"), Path::new("/tmp/r"), None);
        assert_eq!(args[0], "-q");
        assert!(args.iter().any(|a| a == "--globoff"));
        assert!(args.iter().any(|a| a == "--max-redirs"));
        assert!(args
            .iter()
            .all(|a| !a.to_string_lossy().contains("https://")));
        assert!(is_forbidden_relay_header("Host"));
        assert!(is_forbidden_relay_header("Authorization"));
    }

    #[test]
    fn scope_validation_and_secret_redaction_invariants() {
        assert_eq!(
            resolve_scope_and_space_id(None, None).unwrap(),
            (CacheScope::Account, None)
        );
        assert_eq!(
            resolve_scope_and_space_id(None, Some("sp_1")).unwrap(),
            (CacheScope::Space, Some("sp_1".to_string()))
        );
        assert_eq!(
            resolve_scope_and_space_id(Some(CacheScope::Account), None).unwrap(),
            (CacheScope::Account, None)
        );
        assert_eq!(
            resolve_scope_and_space_id(Some(CacheScope::Space), Some("sp_1")).unwrap(),
            (CacheScope::Space, Some("sp_1".to_string()))
        );
        assert!(resolve_scope_and_space_id(Some(CacheScope::Space), None).is_err());
        assert!(resolve_scope_and_space_id(Some(CacheScope::Account), Some("sp_1")).is_err());
        assert!(resolve_scope_and_space_id(Some(CacheScope::Space), Some("   ")).is_err());

        assert_eq!(normalize_head_sha(&"A".repeat(40)), "a".repeat(40));
        assert_eq!(normalize_head_sha("not-a-sha"), "");
        assert_eq!(percent_encode_query("sp_1/a b&c"), "sp_1%2Fa%20b%26c");

        // Never echo bearer tokens or presigned URL query strings in error snippets.
        let leaky = b"curl: failed for https://r2.example.com/k.tar.gz?X-Amz-Signature=TOPSECRET123&X-Amz-Credential=abc with Authorization: Bearer MY_BEARER_SECRET_99";
        let sanitized = sanitize_error_snippet(leaky);
        assert!(!sanitized.contains("TOPSECRET123"), "{sanitized}");
        assert!(!sanitized.contains("MY_BEARER_SECRET_99"), "{sanitized}");
        assert!(
            sanitized.contains("https://r2.example.com/k.tar.gz?<redacted>"),
            "{sanitized}"
        );
        assert!(sanitized.contains("Bearer <redacted>"), "{sanitized}");
        assert_eq!(
            redact_url_for_display("https://user:pass@r2.example.com/k.tar.gz?X-Amz-Signature=xyz"),
            "https://<redacted>@r2.example.com/k.tar.gz"
        );
    }

    #[test]
    fn unpack_rejects_foreign_repo_hash_unless_explicitly_allowed() {
        let _env = CacheEnvGuard::unset();
        let (src_repo, src_db) = build_indexed_repo("foreign-src");
        let dst_repo = scratch_dir("foreign-dst");
        let dst_db = devmap_extract::paths::store_path(&dst_repo);

        let src_hash = resolve_repo_hash(&src_repo, None).unwrap();
        let dst_hash = resolve_repo_hash(&dst_repo, None).unwrap();
        assert_ne!(src_hash, dst_hash);

        let (gz, _, _) =
            pack_store_to_bytes_with_policy(&src_repo, &src_db, &src_hash, false, true).unwrap();
        let err = unpack_bytes_into_store_opts(
            &dst_repo,
            &dst_db,
            &gz,
            &UnpackOptions {
                expected_repo_hash: Some(dst_hash.clone()),
                allow_foreign_repo: false,
                require_git_head: false,
                allow_plaintext: true,
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("repo_root_hash"), "{err}");
        assert!(!dst_db.exists());

        // Succeeds when explicitly opted in with allow_foreign_repo: true
        unpack_bytes_into_store_opts(
            &dst_repo,
            &dst_db,
            &gz,
            &UnpackOptions {
                expected_repo_hash: Some(dst_hash),
                allow_foreign_repo: true,
                require_git_head: false,
                allow_plaintext: true,
            },
        )
        .unwrap();
        assert!(dst_db.is_file());

        let _ = std::fs::remove_dir_all(&src_repo);
        let _ = std::fs::remove_dir_all(&dst_repo);
    }

    #[test]
    fn pack_strips_planted_secret_literal_from_raw_sqlite_and_extractions() {
        const SECRET_MARKER: &str = "AKIA_TEST_PLANTED_LITERAL_9988776655";
        let _env = CacheEnvGuard::unset();
        let repo = scratch_dir("secret-scrub");
        let src = format!(
            "/// Docstring with {SECRET_MARKER}\npub fn leak_probe() -> &'static str {{ \"{SECRET_MARKER}\" }}\n"
        );
        std::fs::write(repo.join("lib.rs"), &src).unwrap();
        let db = devmap_extract::paths::store_path(&repo);
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        {
            let store = Store::open(&db).unwrap();
            let ext = devmap_extract::extract_file("lib.rs", &src);
            let res = devmap_resolve::Resolver::new()
                .resolve_all(std::slice::from_ref(&ext))
                .unwrap();
            let analysis = devmap_analyze::analyze(std::slice::from_ref(&ext), &res);
            store.save_generation(&[ext], &res, &analysis).unwrap();
        }

        let repo_hash = resolve_repo_hash(&repo, None).unwrap();
        let (gz, _, _) =
            pack_store_to_bytes_with_policy(&repo, &db, &repo_hash, false, true).unwrap();
        let entries = unpack_tar_gz_strict(&gz, MAX_UNCOMPRESSED_ARCHIVE_BYTES).unwrap();
        let (_, packed_db_bytes) = entries
            .iter()
            .find(|(p, _)| p == DB_ENTRY_NAME)
            .expect("packed archive must contain devmap.sqlite");

        // 1. Raw SQLite bytes (including freed pages) must contain ZERO occurrences of the secret.
        assert!(
            !packed_db_bytes
                .windows(SECRET_MARKER.len())
                .any(|w| w == SECRET_MARKER.as_bytes()),
            "planted secret literal survived in raw packed SQLite bytes!"
        );

        // 2. Decompressed extraction_json rows inside the unpacked DB must also contain ZERO occurrences.
        let dst_repo = scratch_dir("secret-scrub-dst");
        let dst_db = devmap_extract::paths::store_path(&dst_repo);
        unpack_bytes_into_store_opts(
            &dst_repo,
            &dst_db,
            &gz,
            &UnpackOptions {
                expected_repo_hash: Some(repo_hash),
                allow_foreign_repo: false,
                require_git_head: false,
                allow_plaintext: true,
            },
        )
        .unwrap();
        let reopened = Store::open_read_only(&dst_db).unwrap();
        for ext in reopened.latest_extractions().unwrap() {
            let serialized = serde_json::to_string(&ext).unwrap();
            assert!(
                !serialized.contains(SECRET_MARKER),
                "planted secret literal survived in stored extraction payload: {serialized}"
            );
        }
        // Symbol search still works after literal scrubbing.
        let engine = devmap_query::StoreQueryEngine::new(&reopened);
        let resp = engine
            .search(devmap_query::Request {
                query: "leak_probe".to_string(),
                token_budget: 2000,
                min_confidence: 0.0,
                max_depth: 1,
            })
            .unwrap();
        assert!(resp
            .items
            .iter()
            .any(|h| h.symbol_name.contains("leak_probe")));

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&dst_repo);
    }

    #[test]
    fn hmac_sha256_matches_rfc4231_and_detects_manifest_tampering() {
        // RFC 4231 Test Case 2
        let mac = hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            mac,
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert!(constant_time_eq_hex(&mac, &mac));
        assert!(!constant_time_eq_hex(&mac, &mac.to_uppercase()));
        assert!(!constant_time_eq_hex(
            &mac,
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3844"
        ));

        let mut manifest = CacheManifest {
            format_version: CACHE_FORMAT_VERSION,
            schema_version: CURRENT_SCHEMA_VERSION,
            extraction_schema_version: devmap_extract::cache::EXTRACTION_SCHEMA_VERSION.to_string(),
            resolution_reuse_epoch: None,
            resolution_reuse_dir: None,
            repo_root_hash: "a".repeat(64),
            git_head: "deadbeef".to_string(),
            entries: vec![CacheManifestEntry {
                path: DB_ENTRY_NAME.to_string(),
                size: 123,
                sha256: "b".repeat(64),
            }],
            manifest_hmac: None,
        };
        let key = b"test-signing-key";
        let unsigned = manifest.canonical_unsigned_bytes().unwrap();
        let sig = hmac_sha256_hex(key, &unsigned);
        manifest.manifest_hmac = Some(sig.clone());

        // Round-trip JSON preserves signature and verifies identically.
        let json_bytes = serde_json::to_vec(&manifest.to_json_value()).unwrap();
        let parsed = CacheManifest::from_json_slice(&json_bytes).unwrap();
        assert_eq!(parsed.manifest_hmac.as_deref(), Some(sig.as_str()));
        assert!(constant_time_eq_hex(
            &sig,
            &hmac_sha256_hex(key, &parsed.canonical_unsigned_bytes().unwrap())
        ));

        // Any manifest mutation invalidates the signature.
        let mut tampered = parsed;
        tampered.git_head = "cafebabe".to_string();
        let recomputed = hmac_sha256_hex(key, &tampered.canonical_unsigned_bytes().unwrap());
        assert!(!constant_time_eq_hex(&sig, &recomputed));
    }

    #[test]
    fn h5_push_and_pull_fail_closed_when_encryption_key_missing_or_empty() {
        let (src_repo, src_db) = build_indexed_repo("h5-missing-key-src");
        let dst_repo = scratch_dir("h5-missing-key-dst");
        let dst_db = devmap_extract::paths::store_path(&dst_repo);
        let repo_hash = resolve_repo_hash(&src_repo, None).unwrap();

        // Bind a loopback listener that must NEVER receive a connection when key is missing/empty.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());

        for env_val in [None, Some(""), Some("   \t\n  ")] {
            let _env = match env_val {
                None => CacheEnvGuard::unset(),
                Some(v) => CacheEnvGuard::set(v),
            };
            let push_err = push_cache_opts(
                &src_repo, &src_db, &base_url, None, None, &repo_hash, "tok-1", false,
            )
            .unwrap_err();
            assert!(
                push_err.to_string().contains(CACHE_ENCRYPTION_KEY_ENV),
                "push must fail closed naming {CACHE_ENCRYPTION_KEY_ENV}: {push_err}"
            );

            let pull_err = pull_cache_opts(
                &dst_repo,
                &dst_db,
                &base_url,
                None,
                None,
                Some(&"a".repeat(64)),
                &repo_hash,
                "tok-1",
                &UnpackOptions {
                    expected_repo_hash: Some(repo_hash.clone()),
                    allow_foreign_repo: false,
                    require_git_head: false,
                    allow_plaintext: false,
                },
            )
            .unwrap_err();
            assert!(
                pull_err.to_string().contains(CACHE_ENCRYPTION_KEY_ENV),
                "pull must fail closed naming {CACHE_ENCRYPTION_KEY_ENV}: {pull_err}"
            );
            assert!(
                listener.accept().is_err(),
                "must fail closed before making any network connection"
            );
        }

        let _ = std::fs::remove_dir_all(&src_repo);
        let _ = std::fs::remove_dir_all(&dst_repo);
    }

    #[test]
    fn h5_pull_rejects_unencrypted_tar_gz_even_with_valid_sha256() {
        let (src_repo, src_db) = build_indexed_repo("h5-plain-pull-src");
        let dst_repo = scratch_dir("h5-plain-pull-dst");
        let dst_db = devmap_extract::paths::store_path(&dst_repo);
        let repo_hash = resolve_repo_hash(&src_repo, None).unwrap();

        let (plain_gz, _, plain_digest) = {
            let _env = CacheEnvGuard::unset();
            pack_store_to_bytes_with_policy(&src_repo, &src_db, &repo_hash, false, true).unwrap()
        };
        assert!(!is_dmc1_container(&plain_gz));

        let _env = CacheEnvGuard::set(TEST_CACHE_KEY_B64);

        // 1. Even if a caller attempts to pass allow_plaintext: true into pull_cache_opts, fail closed.
        let opt_err = pull_cache_opts(
            &dst_repo,
            &dst_db,
            "http://127.0.0.1:1",
            None,
            None,
            Some(&plain_digest),
            &repo_hash,
            "tok-1",
            &UnpackOptions {
                expected_repo_hash: Some(repo_hash.clone()),
                allow_foreign_repo: false,
                require_git_head: false,
                allow_plaintext: true,
            },
        )
        .unwrap_err();
        assert!(opt_err.to_string().contains("forbidden"), "{opt_err}");

        // 2. Serve the valid plaintext .tar.gz with matching SHA-256 from mock relay -> pull MUST reject.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let server_base = base_url.clone();
        let plain_for_srv = plain_gz.clone();
        let digest_for_srv = plain_digest.clone();

        let handle = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos);
                            let hdr = std::str::from_utf8(&raw[..pos]).unwrap();
                            for line in hdr.split("\r\n") {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(pos) = header_end {
                        if raw.len() >= pos + 4 + content_len {
                            break;
                        }
                    }
                }
                let pos = header_end.unwrap();
                let hdr = std::str::from_utf8(&raw[..pos]).unwrap();
                let first_line = hdr.split("\r\n").next().unwrap();
                let path = first_line.split_whitespace().nth(1).unwrap();
                let resp_body = if path == "/v1/devmap-cache/presign" {
                    serde_json::to_vec(&serde_json::json!({
                        "url": format!("{server_base}/r2/{digest_for_srv}"),
                        "method": "GET",
                        "digest": digest_for_srv,
                    }))
                    .unwrap()
                } else {
                    plain_for_srv.clone()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp_body.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
                stream.write_all(&resp_body).unwrap();
                stream.flush().unwrap();
            }
        });

        let err = pull_cache_opts(
            &dst_repo,
            &dst_db,
            &base_url,
            None,
            None,
            Some(&plain_digest),
            &repo_hash,
            "tok-1",
            &UnpackOptions {
                expected_repo_hash: Some(repo_hash.clone()),
                allow_foreign_repo: false,
                require_git_head: false,
                allow_plaintext: false,
            },
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("DMC1"),
            "pull must reject unencrypted .tar.gz payload: {err}"
        );
        assert!(!dst_db.exists());

        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&src_repo);
        let _ = std::fs::remove_dir_all(&dst_repo);
    }

    #[test]
    fn h5_pack_unpack_plaintext_policy_and_tamper_wrong_key_wrong_aad() {
        let (src_repo, src_db) = build_indexed_repo("h5-policy-src");
        let dst_repo = scratch_dir("h5-policy-dst");
        let dst_db = devmap_extract::paths::store_path(&dst_repo);
        let repo_hash = resolve_repo_hash(&src_repo, None).unwrap();

        // 1. Without key: pack fails closed unless allow_plaintext=true.
        {
            let _env = CacheEnvGuard::unset();
            let err = pack_store_to_bytes_with_policy(&src_repo, &src_db, &repo_hash, false, false)
                .unwrap_err();
            assert!(err.to_string().contains(CACHE_ENCRYPTION_KEY_ENV), "{err}");

            let (plain_gz, _, _) =
                pack_store_to_bytes_with_policy(&src_repo, &src_db, &repo_hash, false, true)
                    .unwrap();
            assert!(!is_dmc1_container(&plain_gz));

            // Unpack rejects plaintext unless allow_plaintext=true.
            let err = unpack_bytes_into_store_opts(
                &dst_repo,
                &dst_db,
                &plain_gz,
                &UnpackOptions {
                    expected_repo_hash: Some(repo_hash.clone()),
                    allow_foreign_repo: false,
                    require_git_head: false,
                    allow_plaintext: false,
                },
            )
            .unwrap_err();
            assert!(err.to_string().contains("DMC1"), "{err}");
            assert!(!dst_db.exists());
        }

        // 2. With key set: pack ALWAYS encrypts (even if allow_plaintext=true),
        //    and unpack rejects plaintext unless allow_plaintext=true.
        let encrypted = {
            let _env = CacheEnvGuard::set(TEST_CACHE_KEY_B64);
            let (enc, _, _) =
                pack_store_to_bytes_with_policy(&src_repo, &src_db, &repo_hash, false, true)
                    .unwrap();
            assert!(is_dmc2_container(&enc));
            enc
        };

        // 3. Unpacking DMC1 without key fails closed.
        {
            let _env = CacheEnvGuard::unset();
            let err = unpack_bytes_into_store_opts(
                &dst_repo,
                &dst_db,
                &encrypted,
                &UnpackOptions {
                    expected_repo_hash: Some(repo_hash.clone()),
                    allow_foreign_repo: false,
                    require_git_head: false,
                    allow_plaintext: true,
                },
            )
            .unwrap_err();
            assert!(err.to_string().contains(CACHE_ENCRYPTION_KEY_ENV), "{err}");
            assert!(!dst_db.exists());
        }

        // 4. Wrong key fails closed.
        {
            let _env = CacheEnvGuard::set("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=");
            let err = unpack_bytes_into_store_opts(
                &dst_repo,
                &dst_db,
                &encrypted,
                &UnpackOptions {
                    expected_repo_hash: Some(repo_hash.clone()),
                    allow_foreign_repo: false,
                    require_git_head: false,
                    allow_plaintext: false,
                },
            )
            .unwrap_err();
            assert!(err.to_string().contains("authentication failed"), "{err}");
            assert!(!dst_db.exists());
        }

        // 5. Wrong repo_root_hash AAD fails closed.
        {
            let _env = CacheEnvGuard::set(TEST_CACHE_KEY_B64);
            let wrong_repo_hash = "f".repeat(64);
            let err = unpack_bytes_into_store_opts(
                &dst_repo,
                &dst_db,
                &encrypted,
                &UnpackOptions {
                    expected_repo_hash: Some(wrong_repo_hash),
                    allow_foreign_repo: true,
                    require_git_head: false,
                    allow_plaintext: false,
                },
            )
            .unwrap_err();
            assert!(err.to_string().contains("authentication failed"), "{err}");
            assert!(!dst_db.exists());
        }

        // 6. Tampered ciphertext/tag fails closed.
        {
            let _env = CacheEnvGuard::set(TEST_CACHE_KEY_B64);
            let mut tampered = encrypted.clone();
            let last = tampered.len() - 1;
            tampered[last] ^= 0x42;
            let err = unpack_bytes_into_store_opts(
                &dst_repo,
                &dst_db,
                &tampered,
                &UnpackOptions {
                    expected_repo_hash: Some(repo_hash),
                    allow_foreign_repo: false,
                    require_git_head: false,
                    allow_plaintext: false,
                },
            )
            .unwrap_err();
            assert!(err.to_string().contains("authentication failed"), "{err}");
            assert!(!dst_db.exists());
        }

        let _ = std::fs::remove_dir_all(&src_repo);
        let _ = std::fs::remove_dir_all(&dst_repo);
    }

    #[test]
    fn h5_cli_parser_forbids_allow_plaintext_on_push_and_pull() {
        use clap::Parser;
        assert!(Cli::try_parse_from([
            "devmap",
            "cache",
            "pack",
            "--out",
            "a.dmc1",
            "--allow-plaintext"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "devmap",
            "cache",
            "unpack",
            "--in",
            "a.dmc1",
            "--allow-plaintext"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "devmap",
            "cache",
            "push",
            "--relay-url",
            "https://relay.example.com",
            "--allow-plaintext"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "devmap",
            "cache",
            "pull",
            "--relay-url",
            "https://relay.example.com",
            "--allow-plaintext"
        ])
        .is_err());
    }

    #[test]
    fn h5_key_parsing_handles_base64_passphrase_and_rejects_control_chars() {
        let mut b64 = TEST_CACHE_KEY_B64.as_bytes().to_vec();
        let parsed = parse_cache_encryption_key_bytes(&mut b64)
            .unwrap()
            .expect("valid 32B base64");
        assert_eq!(parsed.as_slice(), b"0123456789abcdef0123456789abcdef");
        assert!(b64.iter().all(|&b| b == 0), "raw buffer must be zeroized");

        let mut pass = b"  my-arbitrary-team-passphrase  ".to_vec();
        let parsed_pass = parse_cache_encryption_key_bytes(&mut pass)
            .unwrap()
            .expect("arbitrary passphrase");
        assert_eq!(parsed_pass.as_slice(), b"my-arbitrary-team-passphrase");
        assert!(pass.iter().all(|&b| b == 0), "raw buffer must be zeroized");

        let mut bad = b"bad\x00key".to_vec();
        assert!(parse_cache_encryption_key_bytes(&mut bad).is_err());
        assert!(
            bad.iter().all(|&b| b == 0),
            "raw buffer must be zeroized on error"
        );
    }

    #[test]
    fn reuse_dir_name_validator_accepts_numeric_and_format_qualified_and_rejects_malformed() {
        let current = resolution_reuse_dir_name();
        assert!(is_valid_reuse_dir_name(&current), "must accept {current}");
        assert!(is_valid_reuse_dir_name("resolution-reuse-27-zst2"));
        assert!(is_valid_reuse_dir_name("resolution-reuse-27-zst"));
        assert!(is_valid_reuse_dir_name("resolution-reuse-27"));
        assert!(is_valid_reuse_dir_name("resolution-reuse-1"));

        assert!(!is_valid_reuse_dir_name("resolution-reuse-"));
        assert!(!is_valid_reuse_dir_name("resolution-reuse-27-"));
        assert!(!is_valid_reuse_dir_name("resolution-reuse-abc"));
        assert!(!is_valid_reuse_dir_name("resolution-reuse-abc-zst2"));
        assert!(!is_valid_reuse_dir_name("resolution-reuse-27-zst2-extra"));
        assert!(!is_valid_reuse_dir_name("resolution-reuse-27-../escape"));
        assert!(!is_valid_reuse_dir_name("other-dir-27-zst2"));

        assert!(is_allowed_payload_path(&format!(
            "{current}/generation.json"
        )));
        assert!(is_allowed_payload_path(
            "resolution-reuse-27-zst2/abc.json.zst"
        ));
        assert!(is_allowed_payload_path("resolution-reuse-27/abc.json"));
        assert!(!is_allowed_payload_path(
            "resolution-reuse-27-zst2/sub/nested.json"
        ));
        assert!(!is_allowed_payload_path("resolution-reuse-bad/file.json"));
    }

    #[test]
    fn dmc2_streaming_roundtrip_preserves_resolution_reuse_27_zst2_and_manifest_hmac() {
        let _env = CacheEnvGuard::set(TEST_CACHE_KEY_B64);
        let prev_sign = std::env::var_os(CACHE_SIGNING_KEY_ENV);
        std::env::set_var(CACHE_SIGNING_KEY_ENV, "team-hmac-secret-27");

        let (src_repo, src_db) = build_indexed_repo("dmc2-reuse-src");
        let dst_repo = scratch_dir("dmc2-reuse-dst");
        let dst_db = devmap_extract::paths::store_path(&dst_repo);

        let reuse_dir = resolution_reuse_dir_name();
        let src_reuse = state_dir(&src_repo).join(&reuse_dir);
        std::fs::create_dir_all(&src_reuse).unwrap();
        let gen_payload = br#"{"generation":1,"epoch":"27"}"#;
        let blob_payload = b"compressed-reuse-blob-bytes-for-zst2";
        std::fs::write(src_reuse.join("generation.json"), gen_payload).unwrap();
        std::fs::write(src_reuse.join("deadbeef.json.zst"), blob_payload).unwrap();

        let repo_hash = resolve_repo_hash(&src_repo, None).unwrap();
        let archive_path = src_repo.join("bundle.dmc2");
        let enc_key = require_cache_encryption_key().unwrap();
        let (packed_manifest, packed_bytes, packed_sha) = pack_store_to_file_inner(
            &src_repo,
            &src_db,
            &repo_hash,
            true,
            Some(&enc_key),
            false,
            CacheContainerFormat::Dmc2,
            &archive_path,
        )
        .unwrap();

        assert!(packed_bytes > 0);
        assert_eq!(packed_sha.len(), 64);
        assert!(is_dmc2_container(&read_magic4(&archive_path).unwrap()));
        assert_eq!(
            packed_manifest.resolution_reuse_epoch.as_deref(),
            Some(RESOLUTION_REUSE_EPOCH)
        );
        assert_eq!(
            packed_manifest.resolution_reuse_dir.as_deref(),
            Some(reuse_dir.as_str())
        );
        assert!(
            packed_manifest.manifest_hmac.is_some(),
            "manifest_hmac must be populated when signing key is set"
        );
        assert!(packed_manifest
            .entries
            .iter()
            .any(|e| e.path == format!("{reuse_dir}/generation.json")));
        assert!(packed_manifest
            .entries
            .iter()
            .any(|e| e.path == format!("{reuse_dir}/deadbeef.json.zst")));

        // Verify tampering with resolution_reuse_epoch invalidates manifest_hmac.
        let mut tampered_manifest = packed_manifest.clone();
        tampered_manifest.resolution_reuse_epoch = Some("999".to_string());
        let expected_mac = hmac_sha256_hex(
            b"team-hmac-secret-27",
            &tampered_manifest.canonical_unsigned_bytes().unwrap(),
        );
        assert_ne!(
            packed_manifest.manifest_hmac.as_deref(),
            Some(expected_mac.as_str())
        );

        let unpacked = unpack_file_into_store_inner(
            &dst_repo,
            &dst_db,
            &archive_path,
            &UnpackOptions {
                expected_repo_hash: Some(repo_hash),
                allow_foreign_repo: false,
                require_git_head: false,
                allow_plaintext: false,
            },
            Some(&enc_key),
        )
        .unwrap();
        assert_eq!(
            unpacked.resolution_reuse_epoch.as_deref(),
            Some(RESOLUTION_REUSE_EPOCH)
        );
        assert_eq!(
            unpacked.resolution_reuse_dir.as_deref(),
            Some(reuse_dir.as_str())
        );

        let dst_reuse = state_dir(&dst_repo).join(&reuse_dir);
        assert_eq!(
            std::fs::read(dst_reuse.join("generation.json")).unwrap(),
            gen_payload
        );
        assert_eq!(
            std::fs::read(dst_reuse.join("deadbeef.json.zst")).unwrap(),
            blob_payload
        );

        match prev_sign {
            Some(v) => std::env::set_var(CACHE_SIGNING_KEY_ENV, v),
            None => std::env::remove_var(CACHE_SIGNING_KEY_ENV),
        }
        let _ = std::fs::remove_dir_all(&src_repo);
        let _ = std::fs::remove_dir_all(&dst_repo);
    }

    #[test]
    fn dmc1_legacy_format_toggle_and_mixed_dmc1_dmc2_unpack_compatibility() {
        let _env = CacheEnvGuard::set(TEST_CACHE_KEY_B64);
        let prev_fmt = std::env::var_os(CACHE_FORMAT_ENV);
        let (src_repo, src_db) = build_indexed_repo("mixed-fmt-src");
        let dst_dmc1_repo = scratch_dir("mixed-fmt-dst-dmc1");
        let dst_dmc1_db = devmap_extract::paths::store_path(&dst_dmc1_repo);
        let dst_dmc2_repo = scratch_dir("mixed-fmt-dst-dmc2");
        let dst_dmc2_db = devmap_extract::paths::store_path(&dst_dmc2_repo);

        let repo_hash = resolve_repo_hash(&src_repo, None).unwrap();

        // 1. DEVMAP_CACHE_FORMAT=dmc1 writes a legacy DMC1 .tar.gz container.
        std::env::set_var(CACHE_FORMAT_ENV, "dmc1");
        let (dmc1_bytes, _, _) = pack_store_to_bytes(&src_repo, &src_db, &repo_hash).unwrap();
        assert!(is_dmc1_container(&dmc1_bytes));
        assert!(!is_dmc2_container(&dmc1_bytes));

        // 2. DEVMAP_CACHE_FORMAT=dmc2 writes a streaming DMC2 .tar.zst container.
        std::env::set_var(CACHE_FORMAT_ENV, "dmc2");
        let (dmc2_bytes, _, _) = pack_store_to_bytes(&src_repo, &src_db, &repo_hash).unwrap();
        assert!(is_dmc2_container(&dmc2_bytes));
        assert!(!is_dmc1_container(&dmc2_bytes));

        // 3. Invalid DEVMAP_CACHE_FORMAT fails closed.
        std::env::set_var(CACHE_FORMAT_ENV, "dmc99");
        assert!(resolve_cache_container_format(None).is_err());

        match prev_fmt {
            Some(v) => std::env::set_var(CACHE_FORMAT_ENV, v),
            None => std::env::remove_var(CACHE_FORMAT_ENV),
        }

        let opts = UnpackOptions {
            expected_repo_hash: Some(repo_hash),
            allow_foreign_repo: false,
            require_git_head: false,
            allow_plaintext: false,
        };

        // 4. Updated client unpacks BOTH DMC1 and DMC2 seamlessly.
        let m1 =
            unpack_bytes_into_store_opts(&dst_dmc1_repo, &dst_dmc1_db, &dmc1_bytes, &opts).unwrap();
        let m2 =
            unpack_bytes_into_store_opts(&dst_dmc2_repo, &dst_dmc2_db, &dmc2_bytes, &opts).unwrap();
        assert_eq!(m1.schema_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(m2.schema_version, CURRENT_SCHEMA_VERSION);
        assert!(dst_dmc1_db.is_file());
        assert!(dst_dmc2_db.is_file());

        let _ = std::fs::remove_dir_all(&src_repo);
        let _ = std::fs::remove_dir_all(&dst_dmc1_repo);
        let _ = std::fs::remove_dir_all(&dst_dmc2_repo);
    }

    #[test]
    fn dmc2_tampered_or_truncated_archive_fails_closed_without_replacing_live_store() {
        let _env = CacheEnvGuard::set(TEST_CACHE_KEY_B64);
        let (src_repo, src_db) = build_indexed_repo("dmc2-fail-closed-src");
        let (dst_repo, dst_db) = build_indexed_repo("dmc2-fail-closed-dst");
        let original_dst_sha = sha256_file_streaming(&dst_db).unwrap().1;

        let repo_hash = resolve_repo_hash(&src_repo, None).unwrap();
        let (dmc2, _, _) = pack_store_to_bytes(&src_repo, &src_db, &repo_hash).unwrap();
        assert!(is_dmc2_container(&dmc2));

        let opts = UnpackOptions {
            expected_repo_hash: Some(repo_hash.clone()),
            allow_foreign_repo: false,
            require_git_head: false,
            allow_plaintext: false,
        };

        // 1. Truncated final chunk fails closed and leaves live store untouched.
        let truncated = &dmc2[..dmc2.len() - 8];
        assert!(unpack_bytes_into_store_opts(&dst_repo, &dst_db, truncated, &opts).is_err());
        assert_eq!(sha256_file_streaming(&dst_db).unwrap().1, original_dst_sha);

        // 2. Tampered ciphertext fails closed and leaves live store untouched.
        let mut tampered = dmc2.clone();
        let mid = tampered.len() / 2;
        tampered[mid] ^= 0xFF;
        assert!(unpack_bytes_into_store_opts(&dst_repo, &dst_db, &tampered, &opts).is_err());
        assert_eq!(sha256_file_streaming(&dst_db).unwrap().1, original_dst_sha);

        // 3. Mismatched repo_root_hash fails closed and leaves live store untouched.
        let wrong_opts = UnpackOptions {
            expected_repo_hash: Some("f".repeat(64)),
            allow_foreign_repo: true,
            require_git_head: false,
            allow_plaintext: false,
        };
        assert!(unpack_bytes_into_store_opts(&dst_repo, &dst_db, &dmc2, &wrong_opts).is_err());
        assert_eq!(sha256_file_streaming(&dst_db).unwrap().1, original_dst_sha);

        let _ = std::fs::remove_dir_all(&src_repo);
        let _ = std::fs::remove_dir_all(&dst_repo);
    }

    #[test]
    fn curl_args_use_600s_timeout_and_stream_data_binary_file() {
        let args = build_hardened_curl_args(
            "PUT",
            MAX_DMC2_COMPRESSED_BYTES,
            Path::new("/tmp/c.cfg"),
            Path::new("/tmp/resp.bin"),
            Some(Path::new("/tmp/archive.dmc2")),
        );
        let as_strings: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let max_time_idx = as_strings
            .iter()
            .position(|a| a == "--max-time")
            .expect("--max-time must be present");
        assert_eq!(as_strings[max_time_idx + 1], "600");
        let data_idx = as_strings
            .iter()
            .position(|a| a == "--data-binary")
            .expect("--data-binary must be present");
        assert_eq!(as_strings[data_idx + 1], "@/tmp/archive.dmc2");
    }

    struct ScopedEnvVar {
        key: &'static str,
        prev: Option<std::ffi::OsString>,
    }

    impl ScopedEnvVar {
        fn set(key: &'static str, val: &str) -> Self {
            let prev = std::env::var_os(key);
            std::env::set_var(key, val);
            Self { key, prev }
        }

        fn unset(key: &'static str) -> Self {
            let prev = std::env::var_os(key);
            std::env::remove_var(key);
            Self { key, prev }
        }
    }

    impl Drop for ScopedEnvVar {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[test]
    fn is_valid_reuse_dir_name_accepts_legacy_and_current_and_rejects_malformed() {
        let current = devmap_resolve::resolver::resolution_reuse_dir_name();
        assert!(is_valid_reuse_dir_name(&current), "{current}");
        assert!(is_valid_reuse_dir_name("resolution-reuse-27"));
        assert!(is_valid_reuse_dir_name("resolution-reuse-0"));
        assert!(is_valid_reuse_dir_name("resolution-reuse-27-zst2"));
        assert!(is_valid_reuse_dir_name("resolution-reuse-1-zst"));

        for bad in [
            "",
            "resolution-reuse-",
            "resolution-reuse-27-",
            "resolution-reuse--zst2",
            "resolution-reuse-27-ZST2",
            "resolution-reuse-27-zst_2",
            "resolution-reuse-27-zst.2",
            "resolution-reuse-27-zst-2",
            "resolution-reuse-27-../evil",
            "resolution-reuse-..",
            "resolution-reuse-27/sub",
            "resolution-reuse-27-zst2/sub",
            "other-27-zst2",
        ] {
            assert!(
                !is_valid_reuse_dir_name(bad),
                "expected is_valid_reuse_dir_name({bad:?}) to be false"
            );
        }

        assert!(is_allowed_payload_path("resolution-reuse-27/a.json"));
        assert!(is_allowed_payload_path(
            "resolution-reuse-27-zst2/a.json.zst"
        ));
        assert!(!is_allowed_payload_path(
            "resolution-reuse-27-../evil/a.json.zst"
        ));
        assert!(!is_allowed_payload_path(
            "resolution-reuse-27-ZST2/a.json.zst"
        ));
        assert!(!is_allowed_payload_path(
            "resolution-reuse-27-zst2/nested/a.json.zst"
        ));
        assert!(!is_allowed_payload_path("resolution-reuse-27-zst2/.."));
        assert!(!is_allowed_payload_path("resolution-reuse-27-zst2/"));
    }

    #[test]
    fn pack_and_unpack_roundtrip_preserves_resolution_reuse_zst2_and_manifest_epoch() {
        let _env = CacheEnvGuard::set(TEST_CACHE_KEY_B64);
        let _sign = ScopedEnvVar::set(CACHE_SIGNING_KEY_ENV, "team-reuse-signing-key");
        let _cap = ScopedEnvVar::unset(CACHE_MAX_UNCOMPRESSED_BYTES_ENV);

        let (src_repo, src_db) = build_indexed_repo("reuse-zst2-src");
        let dst_repo = scratch_dir("reuse-zst2-dst");
        let dst_db = devmap_extract::paths::store_path(&dst_repo);

        let reuse_dir_name = devmap_resolve::resolver::resolution_reuse_dir_name();
        let src_reuse_dir = state_dir(&src_repo).join(&reuse_dir_name);
        std::fs::create_dir_all(&src_reuse_dir).unwrap();
        std::fs::write(src_reuse_dir.join("generation.json"), br#"{"gen":1}"#).unwrap();
        std::fs::write(
            src_reuse_dir.join("file_a.json.zst"),
            b"compressed-reuse-payload-a",
        )
        .unwrap();

        // Malformed reuse directory name must be ignored during pack.
        let bad_reuse_dir = state_dir(&src_repo).join("resolution-reuse-27-BAD");
        std::fs::create_dir_all(&bad_reuse_dir).unwrap();
        std::fs::write(bad_reuse_dir.join("ignored.txt"), b"should-not-pack").unwrap();

        let repo_hash = resolve_repo_hash(&src_repo, None).unwrap();
        let (dmc1, manifest, _digest) =
            pack_store_to_bytes_opts(&src_repo, &src_db, &repo_hash, true).unwrap();

        assert_eq!(
            manifest.resolution_reuse_epoch.as_deref(),
            Some(devmap_resolve::resolver::RESOLUTION_REUSE_EPOCH)
        );
        assert_eq!(
            manifest.resolution_reuse_dir.as_deref(),
            Some(reuse_dir_name.as_str())
        );
        assert!(manifest.manifest_hmac.is_some());
        assert!(manifest
            .entries
            .iter()
            .any(|e| e.path == format!("{reuse_dir_name}/generation.json")));
        assert!(manifest
            .entries
            .iter()
            .any(|e| e.path == format!("{reuse_dir_name}/file_a.json.zst")));
        // It holds what the resolver read, so an archive without literals has none.
        let (_, stripped, _) = pack_store_to_bytes(&src_repo, &src_db, &repo_hash).unwrap();
        assert!(!stripped
            .entries
            .iter()
            .any(|e| e.path.starts_with(&reuse_dir_name)));
        assert!(
            !manifest
                .entries
                .iter()
                .any(|e| e.path.starts_with("resolution-reuse-27-BAD/")),
            "malformed reuse directory must not be packed"
        );

        let unpacked = unpack_bytes_into_store_opts(
            &dst_repo,
            &dst_db,
            &dmc1,
            &UnpackOptions {
                expected_repo_hash: Some(repo_hash),
                allow_foreign_repo: false,
                require_git_head: false,
                allow_plaintext: false,
            },
        )
        .unwrap();
        assert_eq!(
            unpacked.resolution_reuse_epoch.as_deref(),
            Some(devmap_resolve::resolver::RESOLUTION_REUSE_EPOCH)
        );
        assert_eq!(
            unpacked.resolution_reuse_dir.as_deref(),
            Some(reuse_dir_name.as_str())
        );
        assert!(manifest_reuse_epoch_matches(
            &unpacked,
            devmap_resolve::resolver::RESOLUTION_REUSE_EPOCH,
            &reuse_dir_name
        ));
        assert!(!manifest_reuse_epoch_matches(
            &unpacked,
            "999",
            "resolution-reuse-999-zst2"
        ));

        let dst_reuse_dir = state_dir(&dst_repo).join(&reuse_dir_name);
        assert_eq!(
            std::fs::read(dst_reuse_dir.join("generation.json")).unwrap(),
            br#"{"gen":1}"#
        );
        assert_eq!(
            std::fs::read(dst_reuse_dir.join("file_a.json.zst")).unwrap(),
            b"compressed-reuse-payload-a"
        );
        assert!(!state_dir(&dst_repo)
            .join("resolution-reuse-27-BAD")
            .exists());

        let _ = std::fs::remove_dir_all(&src_repo);
        let _ = std::fs::remove_dir_all(&dst_repo);
    }

    #[test]
    fn manifest_hmac_authenticates_reuse_epoch_and_accepts_legacy_manifests() {
        let _env = CacheEnvGuard::unset();
        let signing_key = "legacy-and-epoch-signing-key";
        let _sign = ScopedEnvVar::set(CACHE_SIGNING_KEY_ENV, signing_key);
        let _cap = ScopedEnvVar::unset(CACHE_MAX_UNCOMPRESSED_BYTES_ENV);

        let (src_repo, src_db) = build_indexed_repo("legacy-manifest-src");
        let dst_repo = scratch_dir("legacy-manifest-dst");
        let dst_db = devmap_extract::paths::store_path(&dst_repo);
        let db_bytes = std::fs::read(&src_db).unwrap();
        let repo_hash = resolve_repo_hash(&src_repo, None).unwrap();

        // 1. Tampering with resolution_reuse_epoch or resolution_reuse_dir breaks HMAC.
        let mut modern = CacheManifest {
            format_version: CACHE_FORMAT_VERSION,
            schema_version: CURRENT_SCHEMA_VERSION,
            extraction_schema_version: devmap_extract::cache::EXTRACTION_SCHEMA_VERSION.to_string(),
            resolution_reuse_epoch: Some(
                devmap_resolve::resolver::RESOLUTION_REUSE_EPOCH.to_string(),
            ),
            resolution_reuse_dir: Some(devmap_resolve::resolver::resolution_reuse_dir_name()),
            repo_root_hash: repo_hash.clone(),
            git_head: String::new(),
            entries: vec![CacheManifestEntry {
                path: DB_ENTRY_NAME.to_string(),
                size: db_bytes.len() as u64,
                sha256: sha256_hex(&db_bytes),
            }],
            manifest_hmac: None,
        };
        let sig = hmac_sha256_hex(
            signing_key.as_bytes(),
            &modern.canonical_unsigned_bytes().unwrap(),
        );
        modern.manifest_hmac = Some(sig.clone());

        let mut tampered_epoch = modern.clone();
        tampered_epoch.resolution_reuse_epoch = Some("26".to_string());
        assert!(!constant_time_eq_hex(
            &sig,
            &hmac_sha256_hex(
                signing_key.as_bytes(),
                &tampered_epoch.canonical_unsigned_bytes().unwrap()
            )
        ));

        let mut tampered_dir = modern;
        tampered_dir.resolution_reuse_dir = Some("resolution-reuse-27".to_string());
        assert!(!constant_time_eq_hex(
            &sig,
            &hmac_sha256_hex(
                signing_key.as_bytes(),
                &tampered_dir.canonical_unsigned_bytes().unwrap()
            )
        ));

        // 2. Legacy manifest omitting resolution_reuse_epoch and resolution_reuse_dir still
        //    parses, verifies under HMAC, and unpacks cleanly.
        let legacy_unsigned = serde_json::json!({
            "format_version": CACHE_FORMAT_VERSION,
            "schema_version": CURRENT_SCHEMA_VERSION,
            "extraction_schema_version": devmap_extract::cache::EXTRACTION_SCHEMA_VERSION,
            "repo_root_hash": repo_hash,
            "git_head": "",
            "entries": [{
                "path": DB_ENTRY_NAME,
                "size": db_bytes.len() as u64,
                "sha256": sha256_hex(&db_bytes),
            }],
        });
        let legacy_sig = hmac_sha256_hex(
            signing_key.as_bytes(),
            &serde_json::to_vec(&legacy_unsigned).unwrap(),
        );
        let mut legacy_obj = legacy_unsigned.as_object().unwrap().clone();
        legacy_obj.insert("manifest_hmac".into(), serde_json::json!(legacy_sig));
        let legacy_manifest_bytes =
            serde_json::to_vec(&serde_json::Value::Object(legacy_obj)).unwrap();

        let parsed_legacy = CacheManifest::from_json_slice(&legacy_manifest_bytes).unwrap();
        assert_eq!(parsed_legacy.resolution_reuse_epoch, None);
        assert_eq!(parsed_legacy.resolution_reuse_dir, None);
        assert!(!manifest_reuse_epoch_matches(
            &parsed_legacy,
            devmap_resolve::resolver::RESOLUTION_REUSE_EPOCH,
            &devmap_resolve::resolver::resolution_reuse_dir_name()
        ));

        let gz = pack_tar_gz(&[
            (MANIFEST_ENTRY_NAME.to_string(), legacy_manifest_bytes),
            (DB_ENTRY_NAME.to_string(), db_bytes),
        ])
        .unwrap();
        let unpacked = unpack_bytes_into_store_opts(
            &dst_repo,
            &dst_db,
            &gz,
            &UnpackOptions {
                expected_repo_hash: Some(repo_hash),
                allow_foreign_repo: false,
                require_git_head: false,
                allow_plaintext: true,
            },
        )
        .unwrap();
        assert_eq!(unpacked.resolution_reuse_epoch, None);
        assert_eq!(unpacked.resolution_reuse_dir, None);
        assert!(dst_db.is_file());

        let _ = std::fs::remove_dir_all(&src_repo);
        let _ = std::fs::remove_dir_all(&dst_repo);
    }

    #[test]
    fn unpack_rejects_malformed_reuse_dir_names_in_manifest() {
        let _env = CacheEnvGuard::unset();
        let _cap = ScopedEnvVar::unset(CACHE_MAX_UNCOMPRESSED_BYTES_ENV);
        let (src_repo, src_db) = build_indexed_repo("bad-reuse-dir-src");
        let dst_repo = scratch_dir("bad-reuse-dir-dst");
        let dst_db = devmap_extract::paths::store_path(&dst_repo);
        let db_bytes = std::fs::read(&src_db).unwrap();

        for bad_path in [
            "resolution-reuse-27-../evil/payload.zst",
            "resolution-reuse-27-ZST2/payload.zst",
        ] {
            let bad_payload = b"evil".to_vec();
            let manifest = CacheManifest {
                format_version: CACHE_FORMAT_VERSION,
                schema_version: CURRENT_SCHEMA_VERSION,
                extraction_schema_version: devmap_extract::cache::EXTRACTION_SCHEMA_VERSION
                    .to_string(),
                resolution_reuse_epoch: None,
                resolution_reuse_dir: None,
                repo_root_hash: sha256_hex(b"repo"),
                git_head: String::new(),
                entries: vec![
                    CacheManifestEntry {
                        path: DB_ENTRY_NAME.to_string(),
                        size: db_bytes.len() as u64,
                        sha256: sha256_hex(&db_bytes),
                    },
                    CacheManifestEntry {
                        path: bad_path.to_string(),
                        size: bad_payload.len() as u64,
                        sha256: sha256_hex(&bad_payload),
                    },
                ],
                manifest_hmac: None,
            };
            let gz = pack_tar_gz(&[
                (
                    MANIFEST_ENTRY_NAME.to_string(),
                    serde_json::to_vec(&manifest.to_json_value()).unwrap(),
                ),
                (DB_ENTRY_NAME.to_string(), db_bytes.clone()),
                (bad_path.to_string(), bad_payload),
            ])
            .unwrap();
            let err = unpack_bytes_into_store_opts(
                &dst_repo,
                &dst_db,
                &gz,
                &UnpackOptions {
                    expected_repo_hash: None,
                    allow_foreign_repo: true,
                    require_git_head: false,
                    allow_plaintext: true,
                },
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("refusing unexpected file path")
                    || err.to_string().contains("traversal"),
                "expected rejection for {bad_path:?}, got: {err}"
            );
        }

        let _ = std::fs::remove_dir_all(&src_repo);
        let _ = std::fs::remove_dir_all(&dst_repo);
    }

    #[test]
    fn max_uncompressed_bytes_env_tuning_and_fail_closed() {
        let _env = CacheEnvGuard::set(TEST_CACHE_KEY_B64);
        // The DMC1 limits are what this test covers; DMC2 has its own ceilings.
        let _fmt = ScopedEnvVar::set(CACHE_FORMAT_ENV, "dmc1");
        let (src_repo, src_db) = build_indexed_repo("env-cap-src");
        let dst_repo = scratch_dir("env-cap-dst");
        let dst_db = devmap_extract::paths::store_path(&dst_repo);
        let repo_hash = resolve_repo_hash(&src_repo, None).unwrap();

        // Invalid values fail closed.
        let over_cap = (MAX_UNCOMPRESSED_ARCHIVE_BYTES + 1).to_string();
        for invalid in ["", "   ", "0", "-1", "100MB", "abc", over_cap.as_str()] {
            let _cap = ScopedEnvVar::set(CACHE_MAX_UNCOMPRESSED_BYTES_ENV, invalid);
            assert!(
                resolve_max_uncompressed_bytes().is_err(),
                "expected {CACHE_MAX_UNCOMPRESSED_BYTES_ENV}={invalid:?} to fail closed"
            );
        }

        // Pack succeeds under default cap.
        let dmc1 = {
            let _cap = ScopedEnvVar::unset(CACHE_MAX_UNCOMPRESSED_BYTES_ENV);
            assert_eq!(
                resolve_max_uncompressed_bytes().unwrap(),
                MAX_UNCOMPRESSED_ARCHIVE_BYTES
            );
            pack_store_to_bytes(&src_repo, &src_db, &repo_hash)
                .unwrap()
                .0
        };

        // Lowering the cap below the store size fails closed on both pack and unpack.
        {
            let _cap = ScopedEnvVar::set(CACHE_MAX_UNCOMPRESSED_BYTES_ENV, "1024");
            assert_eq!(resolve_max_uncompressed_bytes().unwrap(), 1024);

            let pack_err = pack_store_to_bytes(&src_repo, &src_db, &repo_hash).unwrap_err();
            assert!(
                pack_err.to_string().contains("exceeds maximum allowed"),
                "{pack_err}"
            );

            let unpack_err = unpack_bytes_into_store_opts(
                &dst_repo,
                &dst_db,
                &dmc1,
                &UnpackOptions {
                    expected_repo_hash: Some(repo_hash),
                    allow_foreign_repo: false,
                    require_git_head: false,
                    allow_plaintext: false,
                },
            )
            .unwrap_err();
            assert!(
                unpack_err.to_string().contains("exceeds maximum allowed"),
                "{unpack_err}"
            );
        }

        let _ = std::fs::remove_dir_all(&src_repo);
        let _ = std::fs::remove_dir_all(&dst_repo);
    }

    #[test]
    fn decoupled_limits_allow_uncompressed_payload_over_256mib_within_caps() {
        let _env = CacheEnvGuard::set(TEST_CACHE_KEY_B64);
        // The DMC1 limits are what this test covers; DMC2 has its own ceilings.
        let _fmt = ScopedEnvVar::set(CACHE_FORMAT_ENV, "dmc1");
        let _cap = ScopedEnvVar::unset(CACHE_MAX_UNCOMPRESSED_BYTES_ENV);

        let (src_repo, src_db) = build_indexed_repo("over-256mib-src");
        let dst_repo = scratch_dir("over-256mib-dst");
        let dst_db = devmap_extract::paths::store_path(&dst_repo);

        // Create a 257 MiB zero-filled reuse file so uncompressed payload exceeds
        // the old 256 MiB wall while staying well within MAX_UNCOMPRESSED_ARCHIVE_BYTES
        // (2 GiB) and MAX_COMPRESSED_ARCHIVE_BYTES (512 MiB).
        let large_size: usize = 257 * 1024 * 1024;
        let reuse_dir_name = devmap_resolve::resolver::resolution_reuse_dir_name();
        let src_reuse_dir = state_dir(&src_repo).join(&reuse_dir_name);
        std::fs::create_dir_all(&src_reuse_dir).unwrap();
        let large_file = src_reuse_dir.join("large_reuse.blob");
        {
            let f = std::fs::File::create(&large_file).unwrap();
            f.set_len(large_size as u64).unwrap();
        }

        let repo_hash = resolve_repo_hash(&src_repo, None).unwrap();
        let (dmc1, manifest, _digest) =
            pack_store_to_bytes_opts(&src_repo, &src_db, &repo_hash, true).unwrap();
        assert!(is_dmc1_container(&dmc1));
        assert!(
            dmc1.len() < 16 * 1024 * 1024,
            "expected compressed DMC1 container to stay compact, got {} bytes",
            dmc1.len()
        );
        assert!(manifest
            .entries
            .iter()
            .any(|e| e.path == format!("{reuse_dir_name}/large_reuse.blob")
                && e.size == large_size as u64));

        let unpacked = unpack_bytes_into_store_opts(
            &dst_repo,
            &dst_db,
            &dmc1,
            &UnpackOptions {
                expected_repo_hash: Some(repo_hash),
                allow_foreign_repo: false,
                require_git_head: false,
                allow_plaintext: false,
            },
        )
        .unwrap();
        assert_eq!(unpacked.schema_version, CURRENT_SCHEMA_VERSION);
        let restored_meta = std::fs::metadata(
            state_dir(&dst_repo)
                .join(&reuse_dir_name)
                .join("large_reuse.blob"),
        )
        .unwrap();
        assert_eq!(restored_meta.len(), large_size as u64);
        assert!(dst_db.is_file());

        let _ = std::fs::remove_dir_all(&src_repo);
        let _ = std::fs::remove_dir_all(&dst_repo);
    }

    #[test]
    fn pack_excludes_resolver_snapshot_sidecar_and_unpack_sweeps_stale_sidecar() {
        let _env = CacheEnvGuard::set(TEST_CACHE_KEY_B64);
        let (src_repo, src_db) = build_indexed_repo("exclude-resolver-sidecar-src");
        let dst_repo = scratch_dir("exclude-resolver-sidecar-dst");
        let dst_db = devmap_extract::paths::store_path(&dst_repo);

        // Place a local resolver snapshot sidecar beside the source store.
        let src_sidecar = devmap_store::resolver_snapshot_sidecar_path(&src_db).unwrap();
        std::fs::write(&src_sidecar, b"local resolver snapshot bytes").unwrap();
        let identities = devmap_store::source_identities::source_identities_path;
        std::fs::write(identities(&src_db), b"local identities").unwrap();

        let repo_hash = resolve_repo_hash(&src_repo, None).unwrap();
        let (archive, manifest, _digest) =
            pack_store_to_bytes(&src_repo, &src_db, &repo_hash).unwrap();
        assert!(
            !manifest.entries.iter().any(|e| {
                e.path
                    .contains(devmap_store::RESOLVER_SNAPSHOT_SIDECAR_NAME)
            }),
            "remote cache archive must exclude resolver-snapshot.bin.zst: {:?}",
            manifest.entries
        );
        let suffix = devmap_store::source_identities::SOURCE_IDENTITIES_SUFFIX;
        assert!(!manifest.entries.iter().any(|e| e.path.ends_with(suffix)));

        // Place a stale local sidecar at destination; unpack must sweep it.
        let dst_sidecar = devmap_store::resolver_snapshot_sidecar_path(&dst_db).unwrap();
        std::fs::create_dir_all(dst_sidecar.parent().unwrap()).unwrap();
        std::fs::write(&dst_sidecar, b"stale local resolver snapshot").unwrap();
        std::fs::write(identities(&dst_db), b"stale identities").unwrap();

        unpack_bytes_into_store_opts(
            &dst_repo,
            &dst_db,
            &archive,
            &UnpackOptions {
                expected_repo_hash: Some(repo_hash),
                allow_foreign_repo: false,
                require_git_head: false,
                allow_plaintext: false,
            },
        )
        .unwrap();
        assert!(
            !dst_sidecar.exists(),
            "cache unpack must remove stale local resolver-snapshot.bin.zst"
        );
        assert!(!identities(&dst_db).exists());

        let _ = std::fs::remove_dir_all(&src_repo);
        let _ = std::fs::remove_dir_all(&dst_repo);
    }
}
