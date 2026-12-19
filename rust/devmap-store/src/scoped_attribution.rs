//! Precomputed per-generation scoped attribution buckets stored in
//! `generation_scoped_attribution_buckets` (schema v43).
//!
//! Each unattributed call site (classes in [`devmap_resolve::UNATTRIBUTED_LABELS`],
//! excluding explained classes and receiver calls whose method name no live
//! symbol carries) is bucketed deterministically by `(scope_kind, scope_id, callee_name)`:
//! - `scope_kind = 'file'`: `source_file` (for non-exported same-file callers and
//!   importing-file probes)
//! - `scope_kind = 'package'`: owning `package_id` from `PackageManifestSet`
//! - `scope_kind = 'lang'`: `LangFamily::scope_id()` fallback for files outside
//!   any indexed package manifest
//!
//! Each bucket stores at most [`crate::SUMMARY_UNATTRIBUTED_SITES_PER_KEY`]
//! deterministically ordered sample sites plus an exact `overflow_count`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use devmap_resolve::{LangFamily, UnresolvedReference};
use serde::{Deserialize, Serialize};

use crate::summary_snapshot::SUMMARY_UNATTRIBUTED_SITES_PER_KEY;

/// Scope granularity for a precomputed attribution bucket row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AttributionScopeKind {
    File,
    Package,
    Lang,
}

impl AttributionScopeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Package => "package",
            Self::Lang => "lang",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "file" => Some(Self::File),
            "package" => Some(Self::Package),
            "lang" => Some(Self::Lang),
            _ => None,
        }
    }
}

/// Lookup key for one row in `generation_scoped_attribution_buckets`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ScopedBucketKey {
    pub scope_kind: AttributionScopeKind,
    pub scope_id: String,
    pub callee_name: String,
}

impl ScopedBucketKey {
    pub fn new(
        scope_kind: AttributionScopeKind,
        scope_id: impl Into<String>,
        callee_name: impl Into<String>,
    ) -> Self {
        Self {
            scope_kind,
            scope_id: scope_id.into(),
            callee_name: callee_name.into(),
        }
    }
}

/// One bounded sample site persisted inside `sites_json`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ScopedAttributionSite {
    pub source_file: String,
    pub source_symbol: String,
    pub callee_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receiver: Option<String>,
    pub classification: String,
}

/// One precomputed attribution bucket: bounded sample sites plus exact overflow.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ScopedAttributionBucket {
    pub sites: Vec<ScopedAttributionSite>,
    pub overflow_count: u32,
}

impl ScopedAttributionBucket {
    pub fn is_truncated(&self) -> bool {
        self.overflow_count > 0
    }
}

/// In-memory per-generation index loaded once from
/// `generation_scoped_attribution_buckets`.
#[derive(Debug, Clone)]
pub struct ScopedAttributionIndex {
    generation_id: u32,
    buckets: HashMap<ScopedBucketKey, ScopedAttributionBucket>,
    /// Outer (`Package` / `Lang`) bucket keys grouped by `callee_name` so
    /// `unresolved_namesakes_many` can count `other_language_sites` in O(1)
    /// memory without touching SQLite.
    outer_by_callee: HashMap<String, Vec<ScopedBucketKey>>,
}

impl ScopedAttributionIndex {
    pub fn new(
        generation_id: u32,
        buckets: HashMap<ScopedBucketKey, ScopedAttributionBucket>,
    ) -> Self {
        let mut outer_by_callee: HashMap<String, Vec<ScopedBucketKey>> = HashMap::new();
        for key in buckets.keys() {
            if key.scope_kind != AttributionScopeKind::File {
                outer_by_callee
                    .entry(key.callee_name.clone())
                    .or_default()
                    .push(key.clone());
            }
        }
        Self {
            generation_id,
            buckets,
            outer_by_callee,
        }
    }

    pub fn generation_id(&self) -> u32 {
        self.generation_id
    }

    pub fn len(&self) -> usize {
        self.buckets.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buckets.is_empty()
    }

    pub fn get(
        &self,
        scope_kind: AttributionScopeKind,
        scope_id: &str,
        callee_name: &str,
    ) -> Option<&ScopedAttributionBucket> {
        let key = ScopedBucketKey {
            scope_kind,
            scope_id: scope_id.to_string(),
            callee_name: callee_name.to_string(),
        };
        self.buckets.get(&key)
    }

    /// Iterate all non-file (`Package` and `Lang`) buckets for `callee_name`.
    pub fn outer_buckets_for_callee(
        &self,
        callee_name: &str,
    ) -> impl Iterator<Item = (&ScopedBucketKey, &ScopedAttributionBucket)> {
        self.outer_by_callee
            .get(callee_name)
            .into_iter()
            .flat_map(move |keys| {
                keys.iter()
                    .filter_map(move |k| self.buckets.get(k).map(|b| (k, b)))
            })
    }

    pub fn iter(&self) -> impl Iterator<Item = (&ScopedBucketKey, &ScopedAttributionBucket)> {
        self.buckets.iter()
    }

    /// Decode and strictly validate a zstd-compressed binary snapshot blob
    /// produced by [`encode_scoped_attribution_snapshot`].
    ///
    /// Enforces the hard [`crate::payload_codec::MAX_DOCUMENT_BYTES`]
    /// decompression cap and zstd frame content-size/checksum validation
    /// before allocating memory.
    pub fn decode_snapshot(compressed: &[u8], expected_generation: u32) -> Result<Self, String> {
        let declared = zstd::zstd_safe::get_frame_content_size(compressed)
            .map_err(|_| "corrupt zstd frame header in scoped attribution snapshot".to_string())?
            .ok_or_else(|| {
                "scoped attribution snapshot zstd frame declares no content size".to_string()
            })?;
        let declared_len = usize::try_from(declared)
            .map_err(|_| "scoped attribution snapshot declared size overflows usize".to_string())?;
        if declared_len > crate::payload_codec::MAX_DOCUMENT_BYTES {
            return Err(format!(
                "scoped attribution snapshot declared size {declared_len} exceeds {}-byte limit",
                crate::payload_codec::MAX_DOCUMENT_BYTES
            ));
        }
        let mut decompressor = zstd::bulk::Decompressor::new()
            .map_err(|err| format!("zstd decompressor init failed: {err}"))?;
        let raw = decompressor
            .decompress(compressed, declared_len)
            .map_err(|err| format!("zstd scoped attribution snapshot decompress failed: {err}"))?;
        if raw.len() != declared_len {
            return Err(format!(
                "scoped attribution snapshot decompressed to {} bytes, expected {declared_len}",
                raw.len()
            ));
        }

        let mut cur = SnapshotReader::new(&raw);
        let magic = cur.read_bytes(4)?;
        if magic != SCOPED_ATTRIBUTION_SNAPSHOT_MAGIC {
            return Err("invalid scoped attribution snapshot magic".to_string());
        }
        let version = cur.read_u32()?;
        if version != SCOPED_ATTRIBUTION_SNAPSHOT_FORMAT_VERSION {
            return Err(format!(
                "unsupported scoped attribution snapshot version {version}"
            ));
        }
        let generation_id = cur.read_u32()?;
        if generation_id != expected_generation {
            return Err(format!(
                "scoped attribution snapshot generation {generation_id} != expected {expected_generation}"
            ));
        }

        let string_count = cur.read_u32()? as usize;
        // Each string requires at least a 4-byte length prefix.
        if string_count > cur.remaining() / 4 {
            return Err(format!(
                "scoped attribution snapshot string count {string_count} exceeds payload bounds"
            ));
        }
        let mut strings = Vec::with_capacity(string_count);
        for _ in 0..string_count {
            let len = cur.read_u32()? as usize;
            let bytes = cur.read_bytes(len)?;
            let s = std::str::from_utf8(bytes)
                .map_err(|_| "scoped attribution snapshot contains invalid UTF-8".to_string())?;
            strings.push(s);
        }

        let bucket_count = cur.read_u32()? as usize;
        // Each bucket header is 1 + 4 + 4 + 4 + 4 = 17 bytes.
        if bucket_count > cur.remaining() / 17 {
            return Err(format!(
                "scoped attribution snapshot bucket count {bucket_count} exceeds payload bounds"
            ));
        }
        let mut buckets = HashMap::with_capacity(bucket_count);
        for _ in 0..bucket_count {
            let kind_tag = cur.read_u8()?;
            let scope_kind = match kind_tag {
                0 => AttributionScopeKind::File,
                1 => AttributionScopeKind::Package,
                2 => AttributionScopeKind::Lang,
                _ => {
                    return Err(format!(
                        "invalid scope_kind tag {kind_tag} in scoped attribution snapshot"
                    ));
                }
            };
            let scope_id = cur.read_string(&strings)?;
            let callee_name = cur.read_string(&strings)?;
            let overflow_count = cur.read_u32()?;
            let site_count = cur.read_u32()? as usize;
            // Minimum site encoding is 9 bytes (File bucket, no receiver: 4 + 1 + 4).
            if site_count > cur.remaining() / 9 {
                return Err(format!(
                    "scoped attribution snapshot site count {site_count} exceeds payload bounds"
                ));
            }
            let mut sites = Vec::with_capacity(site_count);
            for _ in 0..site_count {
                let source_file = if scope_kind == AttributionScopeKind::File {
                    scope_id.to_string()
                } else {
                    cur.read_string(&strings)?.to_string()
                };
                let source_symbol = cur.read_string(&strings)?.to_string();
                let has_receiver = cur.read_u8()?;
                let receiver = match has_receiver {
                    0 => None,
                    1 => Some(cur.read_string(&strings)?.to_string()),
                    _ => {
                        return Err(format!(
                            "invalid receiver flag {has_receiver} in scoped attribution snapshot"
                        ));
                    }
                };
                let classification = cur.read_string(&strings)?.to_string();
                sites.push(ScopedAttributionSite {
                    source_file,
                    source_symbol,
                    callee_name: callee_name.to_string(),
                    receiver,
                    classification,
                });
            }
            buckets.insert(
                ScopedBucketKey {
                    scope_kind,
                    scope_id: scope_id.to_string(),
                    callee_name: callee_name.to_string(),
                },
                ScopedAttributionBucket {
                    sites,
                    overflow_count,
                },
            );
        }

        if cur.remaining() != 0 {
            return Err(format!(
                "scoped attribution snapshot has {} trailing bytes",
                cur.remaining()
            ));
        }

        Ok(Self::new(generation_id, buckets))
    }
}

const SCOPED_ATTRIBUTION_SNAPSHOT_MAGIC: &[u8; 4] = b"DMSA";
pub const SCOPED_ATTRIBUTION_SNAPSHOT_FORMAT_VERSION: u32 = 1;

struct SnapshotReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> SnapshotReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    fn read_bytes(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| "scoped attribution snapshot offset overflow".to_string())?;
        if end > self.bytes.len() {
            return Err("unexpected EOF in scoped attribution snapshot".to_string());
        }
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, String> {
        Ok(self.read_bytes(1)?[0])
    }

    fn read_u32(&mut self) -> Result<u32, String> {
        let b = self.read_bytes(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_string<'s>(&mut self, table: &[&'s str]) -> Result<&'s str, String> {
        let idx = self.read_u32()? as usize;
        table.get(idx).copied().ok_or_else(|| {
            format!("string index {idx} out of bounds in scoped attribution snapshot")
        })
    }
}

/// Encode a generation's scoped attribution buckets into a deterministic,
/// string-interned binary snapshot compressed with zstd level 1
/// ([`crate::payload_codec::ZSTD_LEVEL`]) with content-size header and
/// checksum.
///
/// Omits redundant `callee_name` on all sites (reconstructed from the bucket
/// key) and omits redundant `source_file` on `AttributionScopeKind::File`
/// buckets (reconstructed from `key.scope_id`).
pub fn encode_scoped_attribution_snapshot(
    generation_id: u32,
    buckets: &BTreeMap<ScopedBucketKey, ScopedAttributionBucket>,
) -> Result<Vec<u8>, String> {
    // 1. Collect and sort all distinct strings into a deterministic string table.
    let mut unique: HashSet<&str> = HashSet::new();
    for (key, bucket) in buckets {
        unique.insert(key.scope_id.as_str());
        unique.insert(key.callee_name.as_str());
        for site in &bucket.sites {
            if key.scope_kind != AttributionScopeKind::File {
                unique.insert(site.source_file.as_str());
            }
            unique.insert(site.source_symbol.as_str());
            if let Some(ref recv) = site.receiver {
                unique.insert(recv.as_str());
            }
            unique.insert(site.classification.as_str());
        }
    }
    let mut strings: Vec<&str> = unique.into_iter().collect();
    strings.sort_unstable();
    let string_ids: HashMap<&str, u32> = strings
        .iter()
        .enumerate()
        .map(|(i, &s)| {
            let idx = u32::try_from(i)
                .map_err(|_| "scoped attribution snapshot string table exceeds u32".to_string())?;
            Ok((s, idx))
        })
        .collect::<Result<_, String>>()?;

    let mut raw = Vec::new();
    raw.extend_from_slice(SCOPED_ATTRIBUTION_SNAPSHOT_MAGIC);
    raw.extend_from_slice(&SCOPED_ATTRIBUTION_SNAPSHOT_FORMAT_VERSION.to_le_bytes());
    raw.extend_from_slice(&generation_id.to_le_bytes());

    let string_count = u32::try_from(strings.len())
        .map_err(|_| "scoped attribution snapshot string count exceeds u32".to_string())?;
    raw.extend_from_slice(&string_count.to_le_bytes());
    for s in &strings {
        let len = u32::try_from(s.len())
            .map_err(|_| "scoped attribution snapshot string length exceeds u32".to_string())?;
        raw.extend_from_slice(&len.to_le_bytes());
        raw.extend_from_slice(s.as_bytes());
    }

    let bucket_count = u32::try_from(buckets.len())
        .map_err(|_| "scoped attribution snapshot bucket count exceeds u32".to_string())?;
    raw.extend_from_slice(&bucket_count.to_le_bytes());
    for (key, bucket) in buckets {
        let kind_tag: u8 = match key.scope_kind {
            AttributionScopeKind::File => 0,
            AttributionScopeKind::Package => 1,
            AttributionScopeKind::Lang => 2,
        };
        raw.push(kind_tag);
        raw.extend_from_slice(&string_ids[key.scope_id.as_str()].to_le_bytes());
        raw.extend_from_slice(&string_ids[key.callee_name.as_str()].to_le_bytes());
        raw.extend_from_slice(&bucket.overflow_count.to_le_bytes());
        let site_count = u32::try_from(bucket.sites.len())
            .map_err(|_| "scoped attribution snapshot site count exceeds u32".to_string())?;
        raw.extend_from_slice(&site_count.to_le_bytes());
        for site in &bucket.sites {
            if key.scope_kind != AttributionScopeKind::File {
                raw.extend_from_slice(&string_ids[site.source_file.as_str()].to_le_bytes());
            }
            raw.extend_from_slice(&string_ids[site.source_symbol.as_str()].to_le_bytes());
            if let Some(ref recv) = site.receiver {
                raw.push(1);
                raw.extend_from_slice(&string_ids[recv.as_str()].to_le_bytes());
            } else {
                raw.push(0);
            }
            raw.extend_from_slice(&string_ids[site.classification.as_str()].to_le_bytes());
        }
    }

    if raw.len() > crate::payload_codec::MAX_DOCUMENT_BYTES {
        return Err(format!(
            "scoped attribution snapshot raw size {} exceeds {}-byte limit",
            raw.len(),
            crate::payload_codec::MAX_DOCUMENT_BYTES
        ));
    }

    let mut compressor = zstd::bulk::Compressor::new(crate::payload_codec::ZSTD_LEVEL)
        .map_err(|err| format!("zstd compressor init failed: {err}"))?;
    compressor
        .include_checksum(true)
        .map_err(|err| format!("zstd checksum enable failed: {err}"))?;
    compressor
        .compress(&raw)
        .map_err(|err| format!("zstd scoped attribution snapshot compress failed: {err}"))
}

/// Maintains at most `SUMMARY_UNATTRIBUTED_SITES_PER_KEY` site indices sorted by
/// `(source_file, source_symbol, ord)` plus an exact `overflow_count`.
#[derive(Default)]
struct BoundedBucketBuilder {
    indices: Vec<usize>,
    overflow_count: u32,
}

impl BoundedBucketBuilder {
    fn push(&mut self, ord: usize, unresolved: &[UnresolvedReference]) {
        let key_of = |idx: usize| {
            let item = &unresolved[idx];
            (item.source_file.as_str(), item.source_symbol.as_str(), idx)
        };
        let new_key = key_of(ord);
        if self.indices.len() == SUMMARY_UNATTRIBUTED_SITES_PER_KEY {
            self.overflow_count = self.overflow_count.saturating_add(1);
            if let Some(&last) = self.indices.last() {
                if new_key >= key_of(last) {
                    return;
                }
            }
            let pos = self
                .indices
                .binary_search_by(|&existing| key_of(existing).cmp(&new_key))
                .unwrap_or_else(|p| p);
            if pos < SUMMARY_UNATTRIBUTED_SITES_PER_KEY {
                self.indices.insert(pos, ord);
                self.indices.truncate(SUMMARY_UNATTRIBUTED_SITES_PER_KEY);
            }
        } else {
            let pos = self
                .indices
                .binary_search_by(|&existing| key_of(existing).cmp(&new_key))
                .unwrap_or_else(|p| p);
            self.indices.insert(pos, ord);
        }
    }

    fn finish(self, unresolved: &[UnresolvedReference]) -> ScopedAttributionBucket {
        let sites = self
            .indices
            .into_iter()
            .map(|ord| {
                let u = &unresolved[ord];
                ScopedAttributionSite {
                    source_file: u.source_file.clone(),
                    source_symbol: u.source_symbol.clone(),
                    callee_name: u.callee_name.clone(),
                    receiver: u.receiver.clone(),
                    classification: u.class.label().to_string(),
                }
            })
            .collect();
        ScopedAttributionBucket {
            sites,
            overflow_count: self.overflow_count,
        }
    }
}

/// Build deterministic scoped attribution buckets for a generation's unresolved
/// sites.
///
/// Only sites whose classification is in [`devmap_resolve::UNATTRIBUTED_LABELS`]
/// (i.e. `!u.class.is_explained()`) and that match a live symbol name when
/// receiver-qualified are included.
pub fn build_scoped_attribution_buckets(
    unresolved: &[UnresolvedReference],
    live_symbol_names: &HashSet<&str>,
    package_manifests: Option<&devmap_extract::PackageManifestSet>,
) -> BTreeMap<ScopedBucketKey, ScopedAttributionBucket> {
    let mut builders: BTreeMap<ScopedBucketKey, BoundedBucketBuilder> = BTreeMap::new();
    let mut file_scope_cache: HashMap<&str, (AttributionScopeKind, String)> = HashMap::new();

    for (ord, site) in unresolved.iter().enumerate() {
        if site.class.is_explained()
            || !devmap_resolve::UNATTRIBUTED_LABELS.contains(&site.class.label())
        {
            continue;
        }
        if site.receiver.is_some() && !live_symbol_names.contains(site.callee_name.as_str()) {
            continue;
        }

        // 1. File bucket for non-exported same-file callers and importing-file probes.
        builders
            .entry(ScopedBucketKey::new(
                AttributionScopeKind::File,
                site.source_file.as_str(),
                site.callee_name.as_str(),
            ))
            .or_default()
            .push(ord, unresolved);

        // 2. Package bucket if owned by a manifest package, otherwise language-family fallback.
        let (outer_kind, outer_id) = file_scope_cache
            .entry(site.source_file.as_str())
            .or_insert_with(|| {
                if let Some(pkg) = package_manifests.and_then(|m| m.owner_of(&site.source_file)) {
                    (AttributionScopeKind::Package, pkg.package_id.clone())
                } else {
                    let family = LangFamily::from_lang(devmap_extract::languages::detect_language(
                        Path::new(&site.source_file),
                    ));
                    (AttributionScopeKind::Lang, family.scope_id().to_string())
                }
            });

        builders
            .entry(ScopedBucketKey::new(
                *outer_kind,
                outer_id.as_str(),
                site.callee_name.as_str(),
            ))
            .or_default()
            .push(ord, unresolved);
    }

    builders
        .into_iter()
        .map(|(k, b)| (k, b.finish(unresolved)))
        .collect()
}
