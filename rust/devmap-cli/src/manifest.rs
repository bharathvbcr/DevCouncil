//! Declarative installation manifest shared with the Go `devcouncil` host.
//!
//! Canonical path: `$PREFIX/share/devcouncil/install-manifest.json`
//! (default `$PREFIX` is `~/.local`, overridable via `DEVCOUNCIL_PREFIX`).
//!
//! All read helpers in this module are strictly read-only so `devmap doctor`
//! never mutates the filesystem. Writes use a sibling lock file plus
//! temp-file `sync_all` + atomic `rename`.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::sha256::sha256_hex;

pub const MANIFEST_SCHEMA_VERSION: u32 = 1;
const MANIFEST_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
const MANIFEST_LOCK_STALE: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallManifest {
    pub schema_version: u32,
    pub prefix: String,
    pub updated_at: String,
    pub binaries: BTreeMap<String, BinaryRecord>,
    pub disabled: Vec<String>,
    pub workspaces: BTreeMap<String, WorkspaceRecord>,
    pub host_configs: BTreeMap<String, HostConfigRecord>,
    pub plugins: BTreeMap<String, PluginRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryRecord {
    pub binary: String,
    pub path: String,
    pub sha256: String,
    pub version: String,
    pub aliases: Vec<String>,
    pub installed_at: String,
    pub source: String,
    pub ref_spec: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceRecord {
    pub path: String,
    pub hosts: Vec<String>,
    pub skills_hashes: BTreeMap<String, String>,
    pub agents_hashes: BTreeMap<String, String>,
    pub last_converged_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostConfigRecord {
    pub host: String,
    pub config_path: String,
    pub binary_path: String,
    pub workspace: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginRecord {
    pub profile: String,
    pub dir: String,
    pub version: String,
    pub content_sha256: String,
    pub origin: String,
    pub updated_at: String,
}

/// Default installation prefix: `$DEVCOUNCIL_PREFIX` if set, otherwise `~/.local`.
pub fn default_prefix() -> Option<PathBuf> {
    if let Some(prefix) = std::env::var_os("DEVCOUNCIL_PREFIX") {
        if !prefix.is_empty() {
            return Some(PathBuf::from(prefix));
        }
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)?;
    Some(home.join(".local"))
}

pub fn manifest_path(prefix: &Path) -> PathBuf {
    prefix
        .join("share")
        .join("devcouncil")
        .join("install-manifest.json")
}

pub fn legacy_components_path(prefix: &Path) -> PathBuf {
    prefix
        .join("share")
        .join("devcouncil")
        .join("components.json")
}

fn str_field(obj: &Map<String, Value>, key: &str) -> String {
    obj.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn str_vec_field(obj: &Map<String, Value>, key: &str) -> Vec<String> {
    obj.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn str_map_field(obj: &Map<String, Value>, key: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(map) = obj.get(key).and_then(Value::as_object) {
        for (k, v) in map {
            if let Some(s) = v.as_str() {
                out.insert(k.clone(), s.to_string());
            }
        }
    }
    out
}

fn insert_non_empty(map: &mut Map<String, Value>, key: &str, value: &str) {
    if !value.is_empty() {
        map.insert(key.to_string(), Value::String(value.to_string()));
    }
}

impl BinaryRecord {
    fn from_value(v: &Value) -> Result<Self> {
        let obj = v
            .as_object()
            .ok_or_else(|| anyhow!("binary record must be a JSON object"))?;
        Ok(Self {
            binary: str_field(obj, "binary"),
            path: str_field(obj, "path"),
            sha256: str_field(obj, "sha256"),
            version: str_field(obj, "version"),
            aliases: str_vec_field(obj, "aliases"),
            installed_at: str_field(obj, "installed_at"),
            source: str_field(obj, "source"),
            ref_spec: str_field(obj, "ref"),
        })
    }

    fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("binary".into(), Value::String(self.binary.clone()));
        map.insert("path".into(), Value::String(self.path.clone()));
        insert_non_empty(&mut map, "sha256", &self.sha256);
        insert_non_empty(&mut map, "version", &self.version);
        if !self.aliases.is_empty() {
            map.insert(
                "aliases".into(),
                Value::Array(self.aliases.iter().cloned().map(Value::String).collect()),
            );
        }
        insert_non_empty(&mut map, "installed_at", &self.installed_at);
        insert_non_empty(&mut map, "source", &self.source);
        insert_non_empty(&mut map, "ref", &self.ref_spec);
        Value::Object(map)
    }
}

impl WorkspaceRecord {
    fn from_value(v: &Value) -> Result<Self> {
        let obj = v
            .as_object()
            .ok_or_else(|| anyhow!("workspace record must be a JSON object"))?;
        Ok(Self {
            path: str_field(obj, "path"),
            hosts: str_vec_field(obj, "hosts"),
            skills_hashes: str_map_field(obj, "skills_hashes"),
            agents_hashes: str_map_field(obj, "agents_hashes"),
            last_converged_at: str_field(obj, "last_converged_at"),
        })
    }

    fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("path".into(), Value::String(self.path.clone()));
        if !self.hosts.is_empty() {
            map.insert(
                "hosts".into(),
                Value::Array(self.hosts.iter().cloned().map(Value::String).collect()),
            );
        }
        if !self.skills_hashes.is_empty() {
            let mut m = Map::new();
            for (k, v) in &self.skills_hashes {
                m.insert(k.clone(), Value::String(v.clone()));
            }
            map.insert("skills_hashes".into(), Value::Object(m));
        }
        if !self.agents_hashes.is_empty() {
            let mut m = Map::new();
            for (k, v) in &self.agents_hashes {
                m.insert(k.clone(), Value::String(v.clone()));
            }
            map.insert("agents_hashes".into(), Value::Object(m));
        }
        insert_non_empty(&mut map, "last_converged_at", &self.last_converged_at);
        Value::Object(map)
    }
}

impl HostConfigRecord {
    fn from_value(v: &Value) -> Result<Self> {
        let obj = v
            .as_object()
            .ok_or_else(|| anyhow!("host config record must be a JSON object"))?;
        Ok(Self {
            host: str_field(obj, "host"),
            config_path: str_field(obj, "config_path"),
            binary_path: str_field(obj, "binary_path"),
            workspace: str_field(obj, "workspace"),
            updated_at: str_field(obj, "updated_at"),
        })
    }

    fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("host".into(), Value::String(self.host.clone()));
        map.insert(
            "config_path".into(),
            Value::String(self.config_path.clone()),
        );
        insert_non_empty(&mut map, "binary_path", &self.binary_path);
        insert_non_empty(&mut map, "workspace", &self.workspace);
        insert_non_empty(&mut map, "updated_at", &self.updated_at);
        Value::Object(map)
    }
}

impl PluginRecord {
    fn from_value(v: &Value) -> Result<Self> {
        let obj = v
            .as_object()
            .ok_or_else(|| anyhow!("plugin record must be a JSON object"))?;
        Ok(Self {
            profile: str_field(obj, "profile"),
            dir: str_field(obj, "dir"),
            version: str_field(obj, "version"),
            content_sha256: str_field(obj, "content_sha256"),
            origin: str_field(obj, "origin"),
            updated_at: str_field(obj, "updated_at"),
        })
    }

    fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("profile".into(), Value::String(self.profile.clone()));
        map.insert("dir".into(), Value::String(self.dir.clone()));
        insert_non_empty(&mut map, "version", &self.version);
        insert_non_empty(&mut map, "content_sha256", &self.content_sha256);
        insert_non_empty(&mut map, "origin", &self.origin);
        insert_non_empty(&mut map, "updated_at", &self.updated_at);
        Value::Object(map)
    }
}

impl InstallManifest {
    pub fn from_value(v: &Value) -> Result<Self> {
        let obj = v
            .as_object()
            .ok_or_else(|| anyhow!("install manifest must be a JSON object"))?;
        let schema_version = obj
            .get("schema_version")
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow!("install manifest missing integer schema_version"))?
            as u32;
        if schema_version != MANIFEST_SCHEMA_VERSION {
            bail!(
                "unsupported install manifest schema_version {schema_version} (expected {MANIFEST_SCHEMA_VERSION})"
            );
        }

        let mut binaries = BTreeMap::new();
        if let Some(map) = obj.get("binaries").and_then(Value::as_object) {
            for (k, val) in map {
                binaries.insert(k.clone(), BinaryRecord::from_value(val)?);
            }
        }
        let mut workspaces = BTreeMap::new();
        if let Some(map) = obj.get("workspaces").and_then(Value::as_object) {
            for (k, val) in map {
                workspaces.insert(k.clone(), WorkspaceRecord::from_value(val)?);
            }
        }
        let mut host_configs = BTreeMap::new();
        if let Some(map) = obj.get("host_configs").and_then(Value::as_object) {
            for (k, val) in map {
                host_configs.insert(k.clone(), HostConfigRecord::from_value(val)?);
            }
        }
        let mut plugins = BTreeMap::new();
        if let Some(map) = obj.get("plugins").and_then(Value::as_object) {
            for (k, val) in map {
                plugins.insert(k.clone(), PluginRecord::from_value(val)?);
            }
        }

        Ok(Self {
            schema_version,
            prefix: str_field(obj, "prefix"),
            updated_at: str_field(obj, "updated_at"),
            binaries,
            disabled: str_vec_field(obj, "disabled"),
            workspaces,
            host_configs,
            plugins,
        })
    }

    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("schema_version".into(), Value::from(self.schema_version));
        insert_non_empty(&mut map, "prefix", &self.prefix);
        insert_non_empty(&mut map, "updated_at", &self.updated_at);

        let mut binaries = Map::new();
        for (k, v) in &self.binaries {
            binaries.insert(k.clone(), v.to_value());
        }
        map.insert("binaries".into(), Value::Object(binaries));

        if !self.disabled.is_empty() {
            map.insert(
                "disabled".into(),
                Value::Array(self.disabled.iter().cloned().map(Value::String).collect()),
            );
        }

        if !self.workspaces.is_empty() {
            let mut workspaces = Map::new();
            for (k, v) in &self.workspaces {
                workspaces.insert(k.clone(), v.to_value());
            }
            map.insert("workspaces".into(), Value::Object(workspaces));
        }

        if !self.host_configs.is_empty() {
            let mut host_configs = Map::new();
            for (k, v) in &self.host_configs {
                host_configs.insert(k.clone(), v.to_value());
            }
            map.insert("host_configs".into(), Value::Object(host_configs));
        }

        if !self.plugins.is_empty() {
            let mut plugins = Map::new();
            for (k, v) in &self.plugins {
                plugins.insert(k.clone(), v.to_value());
            }
            map.insert("plugins".into(), Value::Object(plugins));
        }

        Value::Object(map)
    }

    fn from_legacy_components(prefix: &Path, v: &Value) -> Result<Self> {
        let obj = v
            .as_object()
            .ok_or_else(|| anyhow!("legacy components.json must be a JSON object"))?;
        let mut binaries = BTreeMap::new();
        if let Some(installed) = obj.get("installed").and_then(Value::as_object) {
            for (name, val) in installed {
                if let Some(rec) = val.as_object() {
                    binaries.insert(
                        name.clone(),
                        BinaryRecord {
                            binary: str_field(rec, "binary"),
                            path: str_field(rec, "path"),
                            sha256: String::new(),
                            version: str_field(rec, "version"),
                            aliases: Vec::new(),
                            installed_at: str_field(rec, "installed_at"),
                            source: str_field(rec, "source"),
                            ref_spec: str_field(rec, "ref"),
                        },
                    );
                }
            }
        }
        Ok(Self {
            schema_version: MANIFEST_SCHEMA_VERSION,
            prefix: prefix.display().to_string(),
            updated_at: String::new(),
            binaries,
            disabled: str_vec_field(obj, "disabled"),
            workspaces: BTreeMap::new(),
            host_configs: BTreeMap::new(),
            plugins: BTreeMap::new(),
        })
    }
}

/// Read the installation manifest without modifying the filesystem.
///
/// Falls back to reading legacy `components.json` in-memory if
/// `install-manifest.json` does not exist yet. Returns `Ok(None)` when neither
/// file exists (for example, a standalone `devmap` install).
pub fn load_manifest_readonly(prefix: &Path) -> Result<Option<InstallManifest>> {
    let path = manifest_path(prefix);
    match fs::read_to_string(&path) {
        Ok(text) => {
            let value: Value = serde_json::from_str(&text)
                .with_context(|| format!("parsing {}", path.display()))?;
            let manifest = InstallManifest::from_value(&value)
                .with_context(|| format!("validating {}", path.display()))?;
            return Ok(Some(manifest));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
    }

    let legacy = legacy_components_path(prefix);
    match fs::read_to_string(&legacy) {
        Ok(text) => {
            let value: Value = serde_json::from_str(&text)
                .with_context(|| format!("parsing {}", legacy.display()))?;
            let manifest = InstallManifest::from_legacy_components(prefix, &value)
                .with_context(|| format!("migrating {}", legacy.display()))?;
            Ok(Some(manifest))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("reading {}", legacy.display())),
    }
}

/// Atomically persist `install-manifest.json` under a sibling lock file.
#[allow(dead_code)]
pub fn save_manifest(prefix: &Path, manifest: &InstallManifest) -> Result<()> {
    let path = manifest_path(prefix);
    let dir = path
        .parent()
        .ok_or_else(|| anyhow!("manifest path has no parent: {}", path.display()))?;
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;

    let lock_path = dir.join("install-manifest.lock");
    let _guard = acquire_manifest_lock(&lock_path)?;

    let mut payload = serde_json::to_string_pretty(&manifest.to_value())
        .context("serializing install manifest")?;
    payload.push('\n');

    let tmp_path = dir.join(format!(".install-manifest.{}.tmp", std::process::id()));
    let write_res = (|| -> Result<()> {
        let mut file = File::create(&tmp_path)
            .with_context(|| format!("creating temp manifest {}", tmp_path.display()))?;
        file.write_all(payload.as_bytes())
            .with_context(|| format!("writing temp manifest {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("syncing temp manifest {}", tmp_path.display()))?;
        drop(file);
        fs::rename(&tmp_path, &path)
            .with_context(|| format!("renaming {} to {}", tmp_path.display(), path.display()))?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

struct LockGuard(PathBuf);

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn acquire_manifest_lock(lock_path: &Path) -> Result<LockGuard> {
    let deadline = Instant::now() + MANIFEST_LOCK_TIMEOUT;
    loop {
        match OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(lock_path)
        {
            Ok(mut f) => {
                let _ = writeln!(f, "{}", std::process::id());
                return Ok(LockGuard(lock_path.to_path_buf()));
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                if let Ok(meta) = fs::metadata(lock_path) {
                    if let Ok(modified) = meta.modified() {
                        if SystemTime::now()
                            .duration_since(modified)
                            .unwrap_or_default()
                            > MANIFEST_LOCK_STALE
                        {
                            let _ = fs::remove_file(lock_path);
                            continue;
                        }
                    }
                }
                if Instant::now() >= deadline {
                    bail!(
                        "timed out waiting for manifest lock {}",
                        lock_path.display()
                    );
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(err) => {
                return Err(err).with_context(|| format!("acquiring lock {}", lock_path.display()));
            }
        }
    }
}

/// Compute lowercase hex SHA-256 of a file on disk.
pub fn file_sha256(path: &Path) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .with_context(|| format!("reading {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

/// Compute deterministic SHA-256 over a plugin directory's files.
///
/// Mirrors Go's `components.ComputePluginContentSHA256`: walks all files
/// recursively, sorts forward-slash relative paths lexicographically, and
/// hashes lines of `"{rel}:{file_sha256_hex}\n"`.
pub fn compute_plugin_content_sha256(plugin_dir: &Path) -> Result<String> {
    let mut files = Vec::new();
    collect_files(plugin_dir, plugin_dir, &mut files)?;
    files.sort();
    let mut hasher = Sha256::new();
    for rel in &files {
        let full = plugin_dir.join(rel);
        let bytes = fs::read(&full).with_context(|| format!("reading {}", full.display()))?;
        let fh = sha256_hex(&bytes);
        hasher.update(format!("{rel}:{fh}\n").as_bytes());
    }
    Ok(hex_lower(&hasher.finalize()))
}

fn collect_files(base: &Path, dir: &Path, out: &mut Vec<String>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_files(base, &path, out)?;
        } else if file_type.is_file() {
            let rel = path
                .strip_prefix(base)
                .with_context(|| format!("stripping prefix {}", base.display()))?;
            let normalized = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            out.push(normalized);
        }
    }
    Ok(())
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Read-only validation result for `devmap doctor`.
#[derive(Debug, Clone)]
pub struct ManifestValidation {
    pub path: Option<String>,
    pub status: &'static str,
    pub diffs: Vec<String>,
    pub warning: Option<String>,
}

/// Validate `install-manifest.json` against binaries, plugins, and workspace
/// files on disk without writing anything.
pub fn validate_manifest_against_disk(prefix: Option<&Path>, root: &Path) -> ManifestValidation {
    let Some(prefix) = prefix else {
        return ManifestValidation {
            path: None,
            status: "absent",
            diffs: Vec::new(),
            warning: None,
        };
    };
    let path = manifest_path(prefix);
    let manifest = match load_manifest_readonly(prefix) {
        Ok(Some(m)) => m,
        Ok(None) => {
            return ManifestValidation {
                path: Some(path.display().to_string()),
                status: "absent",
                diffs: Vec::new(),
                warning: None,
            };
        }
        Err(err) => {
            return ManifestValidation {
                path: Some(path.display().to_string()),
                status: "error",
                diffs: Vec::new(),
                warning: Some(format!("install manifest could not be read: {err}")),
            };
        }
    };

    let mut diffs = Vec::new();
    for (name, rec) in &manifest.binaries {
        let bin_path = Path::new(&rec.path);
        if !bin_path.is_file() {
            diffs.push(format!("binary {name}: missing at {}", rec.path));
            continue;
        }
        if !rec.sha256.is_empty() {
            match file_sha256(bin_path) {
                Ok(actual) if actual != rec.sha256 => {
                    diffs.push(format!(
                        "binary {name}: sha256 mismatch at {} (expected {}, got {})",
                        rec.path, rec.sha256, actual
                    ));
                }
                Ok(_) => {}
                Err(err) => {
                    diffs.push(format!("binary {name}: cannot hash {}: {err}", rec.path));
                }
            }
        }
    }

    for rec in manifest.plugins.values() {
        let dir = Path::new(&rec.dir);
        if !dir.is_dir() {
            diffs.push(format!(
                "plugin {}: missing directory {}",
                rec.profile, rec.dir
            ));
            continue;
        }
        if !rec.content_sha256.is_empty() {
            match compute_plugin_content_sha256(dir) {
                Ok(actual) if actual != rec.content_sha256 => {
                    diffs.push(format!(
                        "plugin {}: content digest mismatch at {} (expected {}, got {})",
                        rec.profile, rec.dir, rec.content_sha256, actual
                    ));
                }
                Ok(_) => {}
                Err(err) => {
                    diffs.push(format!(
                        "plugin {}: cannot hash {}: {err}",
                        rec.profile, rec.dir
                    ));
                }
            }
        }
    }

    let abs_root = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
    let root_key = abs_root.display().to_string();
    if let Some(ws) = manifest.workspaces.get(&root_key) {
        for (rel, expected) in &ws.skills_hashes {
            let p = abs_root.join(rel);
            match file_sha256(&p) {
                Ok(actual) if actual != *expected => {
                    diffs.push(format!("workspace skill {rel}: sha256 mismatch"));
                }
                Ok(_) => {}
                Err(_) => {
                    diffs.push(format!("workspace skill {rel}: missing"));
                }
            }
        }
        for (rel, expected) in &ws.agents_hashes {
            let p = abs_root.join(rel);
            match file_sha256(&p) {
                Ok(actual) if actual != *expected => {
                    diffs.push(format!("workspace agent {rel}: sha256 mismatch"));
                }
                Ok(_) => {}
                Err(_) => {
                    diffs.push(format!("workspace agent {rel}: missing"));
                }
            }
        }
    }

    let warning = if diffs.is_empty() {
        None
    } else {
        Some(format!(
            "install manifest has {} drift item(s); run `devcouncil converge` to reconcile: {}",
            diffs.len(),
            diffs.join("; ")
        ))
    };
    let status = if diffs.is_empty() { "ok" } else { "drifted" };

    ManifestValidation {
        path: Some(path.display().to_string()),
        status,
        diffs,
        warning,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "devmap-manifest-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create test temp dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn contract_fixture_round_trips() {
        let fixture_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("testdata")
            .join("install-manifest-contract.json");
        let raw = fs::read_to_string(&fixture_path)
            .unwrap_or_else(|e| panic!("reading {}: {e}", fixture_path.display()));
        let expected: Value = serde_json::from_str(&raw).expect("valid fixture JSON");
        let parsed = InstallManifest::from_value(&expected).expect("parse contract manifest");
        assert_eq!(parsed.schema_version, 1);
        assert_eq!(parsed.binaries.len(), 2);
        assert_eq!(parsed.workspaces.len(), 1);
        assert_eq!(parsed.host_configs.len(), 1);
        assert_eq!(parsed.plugins.len(), 1);
        assert_eq!(parsed.to_value(), expected);
    }

    #[test]
    fn load_readonly_falls_back_to_legacy_components_without_writing() {
        let tmp = TestDir::new("legacy");
        let share = tmp.path().join("share").join("devcouncil");
        fs::create_dir_all(&share).expect("create share dir");
        fs::write(
            share.join("components.json"),
            r#"{
  "installed": {
    "devmap": {
      "binary": "devmap",
      "path": "/tmp/bin/devmap",
      "version": "0.2.5",
      "installed_at": "2026-12-09T20:00:00Z",
      "source": "https://example.invalid/repo.git",
      "ref": "tag v0.2.5"
    }
  },
  "disabled": ["dcgrep"]
}"#,
        )
        .expect("write legacy components.json");

        let loaded = load_manifest_readonly(tmp.path())
            .expect("load legacy")
            .expect("some manifest");
        assert_eq!(loaded.schema_version, MANIFEST_SCHEMA_VERSION);
        assert_eq!(loaded.binaries.get("devmap").unwrap().version, "0.2.5");
        assert_eq!(loaded.disabled, vec!["dcgrep"]);
        assert!(
            !manifest_path(tmp.path()).exists(),
            "read-only load must not write install-manifest.json"
        );
    }

    #[test]
    fn save_manifest_is_atomic_and_round_trips() {
        let tmp = TestDir::new("atomic");
        let mut binaries = BTreeMap::new();
        binaries.insert(
            "devmap".to_string(),
            BinaryRecord {
                binary: "devmap".to_string(),
                path: tmp.path().join("bin/devmap").display().to_string(),
                sha256: "abc123".to_string(),
                version: "0.2.5".to_string(),
                aliases: vec!["dc-map".to_string()],
                installed_at: "2026-12-09T20:00:00Z".to_string(),
                source: "local".to_string(),
                ref_spec: String::new(),
            },
        );
        let manifest = InstallManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            prefix: tmp.path().display().to_string(),
            updated_at: "2026-12-09T20:00:00Z".to_string(),
            binaries,
            disabled: Vec::new(),
            workspaces: BTreeMap::new(),
            host_configs: BTreeMap::new(),
            plugins: BTreeMap::new(),
        };

        save_manifest(tmp.path(), &manifest).expect("save manifest");
        assert!(!tmp
            .path()
            .join("share/devcouncil/install-manifest.lock")
            .exists());
        let reloaded = load_manifest_readonly(tmp.path())
            .expect("reload")
            .expect("some");
        assert_eq!(reloaded, manifest);
    }

    #[test]
    fn compute_plugin_content_sha256_detects_edits() {
        let tmp = TestDir::new("plugin-hash");
        fs::create_dir_all(tmp.path().join("hooks")).expect("mkdir hooks");
        fs::write(tmp.path().join("hooks/hooks.json"), "{\"hooks\":{}}").expect("write hooks");
        fs::write(tmp.path().join(".mcp.json"), "{\"mcpServers\":{}}").expect("write mcp");

        let d1 = compute_plugin_content_sha256(tmp.path()).expect("digest 1");
        let d2 = compute_plugin_content_sha256(tmp.path()).expect("digest 2");
        assert_eq!(d1, d2);

        fs::write(tmp.path().join(".mcp.json"), "{\"mcpServers\":{\"a\":{}}}").expect("mutate mcp");
        let d3 = compute_plugin_content_sha256(tmp.path()).expect("digest 3");
        assert_ne!(d1, d3);
    }

    #[test]
    fn validate_manifest_against_disk_detects_binary_and_plugin_drift_readonly() {
        let tmp = TestDir::new("validate");
        let bin_path = tmp.path().join("bin/devmap");
        fs::create_dir_all(bin_path.parent().unwrap()).expect("mkdir bin");
        fs::write(&bin_path, b"binary-v1").expect("write bin");
        let bin_sha = file_sha256(&bin_path).expect("hash bin");

        let plugin_dir = tmp.path().join("plugin");
        fs::create_dir_all(plugin_dir.join("hooks")).expect("mkdir plugin");
        fs::write(plugin_dir.join("hooks/hooks.json"), "{}").expect("write hooks");
        let plugin_sha = compute_plugin_content_sha256(&plugin_dir).expect("hash plugin");

        let mut binaries = BTreeMap::new();
        binaries.insert(
            "devmap".to_string(),
            BinaryRecord {
                binary: "devmap".to_string(),
                path: bin_path.display().to_string(),
                sha256: bin_sha,
                version: "0.2.5".to_string(),
                aliases: Vec::new(),
                installed_at: String::new(),
                source: String::new(),
                ref_spec: String::new(),
            },
        );
        let mut plugins = BTreeMap::new();
        plugins.insert(
            "claude-code:test".to_string(),
            PluginRecord {
                profile: "claude-code".to_string(),
                dir: plugin_dir.display().to_string(),
                version: "0.2.5".to_string(),
                content_sha256: plugin_sha,
                origin: "install_record".to_string(),
                updated_at: String::new(),
            },
        );
        let manifest = InstallManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            prefix: tmp.path().display().to_string(),
            updated_at: String::new(),
            binaries,
            disabled: Vec::new(),
            workspaces: BTreeMap::new(),
            host_configs: BTreeMap::new(),
            plugins,
        };
        save_manifest(tmp.path(), &manifest).expect("save manifest");

        let ok = validate_manifest_against_disk(Some(tmp.path()), tmp.path());
        assert_eq!(ok.status, "ok");
        assert!(ok.diffs.is_empty());

        fs::write(&bin_path, b"binary-v2-drifted").expect("mutate bin");
        fs::write(plugin_dir.join("hooks/hooks.json"), "{\"drifted\":true}")
            .expect("mutate plugin");
        let mtime_before = fs::metadata(manifest_path(tmp.path()))
            .unwrap()
            .modified()
            .unwrap();

        let drifted = validate_manifest_against_disk(Some(tmp.path()), tmp.path());
        assert_eq!(drifted.status, "drifted");
        assert_eq!(drifted.diffs.len(), 2);
        assert!(drifted.warning.is_some());

        let mtime_after = fs::metadata(manifest_path(tmp.path()))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(mtime_before, mtime_after, "validation must be read-only");
    }
}
