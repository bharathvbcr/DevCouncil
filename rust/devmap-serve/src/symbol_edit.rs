//! Fail-closed, policy-guarded symbol-level edit operations for `devmap-serve`.
//!
//! Every mutation is gated behind:
//! 1. An explicit operator-enabled [`WritePolicy`] (disabled by default, fail-closed
//!    when no allowlist is configured, and unconditionally denying secret paths,
//!    `.git/`, `.devmap/`, and `.devcouncil/`).
//! 2. Canonical repository-root containment (rejecting `..`, absolute escapes,
//!    and symlinks resolving outside the repository root).
//! 3. Optimistic content-hash verification (`blake3` hex digest) against the
//!    current on-disk file bytes.
//! 4. Index span freshness verification (`devmap_extract::source_identity`) so
//!    edits are never applied using stale symbol byte coordinates.
//! 5. Operation-specific safety invariants:
//!    - `safe_delete_symbol` refuses deletion whenever any live caller or
//!      reference exists in the index.
//!    - `rename_symbol` validates every affected file (policy, containment,
//!      content hash, index freshness, edge confidence, and verified identifier
//!      spans) in memory before touching disk; any failure leaves disk unchanged.
//! 6. Atomic on-disk writes followed by enqueueing modified paths into the
//!    store's pending delta queue.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use devmap_extract::model::{EdgeKind, ExtractedSymbol, Extraction};
use devmap_query::{blake3_hash, write_atomic};
use devmap_store::Store;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Compute the lowercase 64-char hex BLAKE3 digest expected by symbol edit tools.
pub fn content_hash(bytes: &[u8]) -> String {
    let raw = blake3_hash(bytes);
    raw.strip_prefix("b3_").unwrap_or(&raw).to_string()
}

/// Minimum edge confidence required for a cross-file reference to participate
/// in an automated `rename_symbol` refactoring. Edges below this threshold are
/// treated as unresolved/ambiguous and cause the rename to refuse atomically.
pub const RENAME_MIN_CONFIDENCE: f32 = 0.9;

/// Fail-closed write policy controlling symbol mutation tools in `devmap-serve`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WritePolicy {
    /// Disabled by default. Must be explicitly enabled by the operator.
    pub enabled: bool,
    /// Repository-relative allow patterns (e.g. `"src/**"`, `"*"`).
    /// Empty means no path is writable even when `enabled == true` (fail-closed).
    pub allow_patterns: Vec<String>,
    /// Repository-relative deny patterns that override `allow_patterns`.
    pub deny_patterns: Vec<String>,
}

impl WritePolicy {
    /// Default fail-closed policy: all symbol mutation tools are disabled.
    pub fn disabled() -> Self {
        Self::default()
    }

    /// Enable write mode with explicit allow and deny patterns.
    pub fn new(allow_patterns: Vec<String>, deny_patterns: Vec<String>) -> Self {
        Self {
            enabled: true,
            allow_patterns: allow_patterns
                .into_iter()
                .map(|p| normalize_pattern(&p))
                .filter(|p| !p.is_empty())
                .collect(),
            deny_patterns: deny_patterns
                .into_iter()
                .map(|p| normalize_pattern(&p))
                .filter(|p| !p.is_empty())
                .collect(),
        }
    }

    /// Check whether `rel_path` is permitted to be mutated under this policy.
    pub fn check_write(&self, rel_path: &str) -> Result<(), String> {
        if !self.enabled {
            return Err(
                "write_policy_disabled: symbol edit tools are disabled by default; start \
                 `devmap mcp` with `--allow-writes` (or `DEVMAP_MCP_ALLOW_WRITES=1`) and \
                 configure an explicit allowlist via `--write-allow` (or `DEVMAP_MCP_WRITE_ALLOW`)"
                    .to_string(),
            );
        }
        if self.allow_patterns.is_empty() {
            return Err(
                "write_policy_denied: write mode is enabled but no write allowlist is configured \
                 (fail-closed); pass `--write-allow <pattern>` or `DEVMAP_MCP_WRITE_ALLOW`"
                    .to_string(),
            );
        }

        let norm = normalize_rel_path_for_match(rel_path);
        if is_reserved_path(&norm) {
            return Err(format!(
                "write_policy_denied: path '{rel_path}' is unconditionally protected and cannot be modified"
            ));
        }
        if devmap_extract::secret::is_secret_path(&norm) {
            return Err(format!(
                "write_policy_denied: path '{rel_path}' matches a secret path rule and cannot be modified"
            ));
        }

        for pat in &self.deny_patterns {
            if pattern_matches(pat, &norm) {
                return Err(format!(
                    "write_policy_denied: path '{rel_path}' is denied by write policy pattern '{pat}'"
                ));
            }
        }

        if !self
            .allow_patterns
            .iter()
            .any(|pat| pattern_matches(pat, &norm))
        {
            return Err(format!(
                "write_policy_denied: path '{rel_path}' is not permitted by any configured write allowlist pattern"
            ));
        }

        Ok(())
    }
}

fn normalize_pattern(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_string()
}

fn normalize_rel_path_for_match(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_string()
}

fn is_reserved_path(norm: &str) -> bool {
    let first = norm.split('/').next().unwrap_or("");
    matches!(first, ".git" | ".devmap" | ".devcouncil")
}

/// Minimal dependency-free glob matcher supporting `*`, `**`, `?`, exact paths,
/// and directory prefixes (`dir/`).
fn pattern_matches(pattern: &str, path: &str) -> bool {
    if pattern == "*" || pattern == "**" || pattern == "**/*" {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix("/**") {
        let prefix = prefix.trim_end_matches('/');
        return path == prefix
            || path
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'));
    }
    if pattern.ends_with('/') {
        let prefix = pattern.trim_end_matches('/');
        return path == prefix
            || path
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'));
    }
    glob_match(pattern.as_bytes(), path.as_bytes())
}

fn glob_match(pat: &[u8], text: &[u8]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < text.len() {
        if pi + 1 < pat.len() && pat[pi] == b'*' && pat[pi + 1] == b'*' {
            // `**` matches across path separators.
            while pi < pat.len() && pat[pi] == b'*' {
                pi += 1;
            }
            if pi < pat.len() && pat[pi] == b'/' {
                // Allow `a/**/b` to match `a/b` as well as `a/x/b`.
                if glob_match(&pat[pi + 1..], &text[ti..]) {
                    return true;
                }
            }
            if pi == pat.len() {
                return true;
            }
            for next_ti in ti..=text.len() {
                if glob_match(&pat[pi..], &text[next_ti..]) {
                    return true;
                }
            }
            return false;
        } else if pi < pat.len() && (pat[pi] == b'?' || pat[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == b'*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            if text[star_ti] == b'/' {
                return false;
            }
            star_ti += 1;
            ti = star_ti;
            pi = sp + 1;
        } else {
            return false;
        }
    }

    while pi < pat.len() && pat[pi] == b'*' {
        pi += 1;
    }
    pi == pat.len()
}

/// Resolve `rel_path` strictly inside `repo_root`, rejecting traversal and
/// symlink escapes outside the canonical repository root.
fn resolve_contained_file(repo_root: &Path, rel_path: &str) -> Result<(PathBuf, String), String> {
    let trimmed = rel_path.trim();
    if trimmed.is_empty() {
        return Err("invalid_path: file path must not be empty".to_string());
    }
    if trimmed.contains('\0') {
        return Err("invalid_path: file path must not contain NUL bytes".to_string());
    }
    let normalized = trimmed.replace('\\', "/");
    let candidate_rel = Path::new(&normalized);
    for comp in candidate_rel.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir => {
                return Err(format!(
                    "path_outside_repo_root: file path '{rel_path}' must not contain '..'"
                ));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "path_outside_repo_root: file path '{rel_path}' must be repository-relative"
                ));
            }
        }
    }

    let canonical_root = std::fs::canonicalize(repo_root).map_err(|err| {
        format!(
            "repo_root_unavailable: could not canonicalize repository root '{}': {err}",
            repo_root.display()
        )
    })?;
    let joined = canonical_root.join(candidate_rel);
    let canonical_file = std::fs::canonicalize(&joined).map_err(|err| {
        format!("file_not_found: could not resolve '{rel_path}' under repository root: {err}")
    })?;
    if !canonical_file.starts_with(&canonical_root) {
        return Err(format!(
            "path_outside_repo_root: '{rel_path}' resolves outside repository root '{}'",
            canonical_root.display()
        ));
    }
    if !canonical_file.is_file() {
        return Err(format!(
            "invalid_path: '{rel_path}' does not name a regular file"
        ));
    }
    let clean_rel = canonical_file
        .strip_prefix(&canonical_root)
        .map_err(|_| format!("path_outside_repo_root: '{rel_path}' escapes repository root"))?
        .to_string_lossy()
        .replace('\\', "/");

    Ok((canonical_file, clean_rel))
}

fn normalize_content_hash(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("blake3:")
        .or_else(|| trimmed.strip_prefix("BLAKE3:"))
        .or_else(|| trimmed.strip_prefix("b3_"))
        .or_else(|| trimmed.strip_prefix("B3_"))
        .unwrap_or(trimmed)
        .trim();
    if stripped.len() != 64 || !stripped.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(
            "invalid_content_hash: content_hash must be a 64-character hex BLAKE3 digest"
                .to_string(),
        );
    }
    Ok(stripped.to_ascii_lowercase())
}

fn read_and_verify_file(
    canonical_file: &Path,
    rel_path: &str,
    expected_hash: &str,
    store: &Store,
) -> Result<(String, Extraction), String> {
    let expected = normalize_content_hash(expected_hash)?;
    let bytes = std::fs::read(canonical_file)
        .map_err(|err| format!("io_error: failed to read '{rel_path}': {err}"))?;
    if (bytes.len() as u64) > devmap_extract::MAX_SOURCE_BYTES {
        return Err(format!(
            "file_too_large: '{rel_path}' exceeds {} bytes",
            devmap_extract::MAX_SOURCE_BYTES
        ));
    }
    let actual_hash = content_hash(&bytes);
    if actual_hash != expected {
        return Err(format!(
            "stale_content_hash: file '{rel_path}' changed on disk (expected {expected}, actual {actual_hash}); re-read before editing"
        ));
    }
    let source = String::from_utf8(bytes)
        .map_err(|_| format!("invalid_utf8: file '{rel_path}' is not valid UTF-8"))?;

    let extraction = store
        .latest_extraction_for_path(rel_path)
        .map_err(|err| format!("store_error: failed to load extraction for '{rel_path}': {err}"))?
        .ok_or_else(|| {
            format!("not_in_index: file '{rel_path}' is not in the index; run `devmap build` first")
        })?;

    let actual_identity = devmap_extract::source_identity(&source);
    if actual_identity != extraction.content_hash {
        return Err(format!(
            "stale_symbol_span: file '{rel_path}' has changed since the index was built; rebuild or sync the index before editing"
        ));
    }

    Ok((source, extraction))
}

fn resolve_unique_symbol<'a>(
    extraction: &'a Extraction,
    symbol_query: &str,
    source: &str,
) -> Result<&'a ExtractedSymbol, String> {
    let needle = symbol_query.trim();
    if needle.is_empty() {
        return Err("invalid_symbol: symbol name must not be empty".to_string());
    }
    let exact: Vec<&ExtractedSymbol> = extraction
        .symbols
        .iter()
        .filter(|s| s.qualified_name == needle)
        .collect();
    let matched = if !exact.is_empty() {
        exact
    } else {
        extraction
            .symbols
            .iter()
            .filter(|s| s.name == needle)
            .collect()
    };

    let sym = match matched.as_slice() {
        [] => {
            return Err(format!(
                "symbol_not_found: symbol '{needle}' was not found in '{}'",
                extraction.file_path
            ));
        }
        [one] => *one,
        many => {
            let names: Vec<&str> = many.iter().map(|s| s.qualified_name.as_str()).collect();
            return Err(format!(
                "ambiguous_symbol: '{}' matched {} symbols in '{}': [{}]; pass a qualified_name",
                needle,
                many.len(),
                extraction.file_path,
                names.join(", ")
            ));
        }
    };

    if sym.span.start_byte > sym.span.end_byte
        || sym.span.end_byte > source.len()
        || !source.is_char_boundary(sym.span.start_byte)
        || !source.is_char_boundary(sym.span.end_byte)
    {
        return Err(format!(
            "stale_symbol_span: stored byte span {}..{} for '{}' is out of bounds for '{}'",
            sym.span.start_byte, sym.span.end_byte, sym.qualified_name, extraction.file_path
        ));
    }
    Ok(sym)
}

fn resolve_repo_root(store: &Store, explicit_root: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(root) = explicit_root {
        return Ok(root.to_path_buf());
    }
    store
        .latest_repo_root()
        .map_err(|err| format!("store_error: failed to read repository root: {err}"))?
        .map(PathBuf::from)
        .ok_or_else(|| {
            "repo_root_unavailable: store has no recorded repository root; run `devmap build` first"
                .to_string()
        })
}

fn is_valid_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Find the byte range of the first word-boundary occurrence of `ident` inside
/// `source[window_start..window_end]`.
fn find_ident_in_span(
    source: &str,
    window_start: usize,
    window_end: usize,
    ident: &str,
) -> Option<(usize, usize)> {
    let slice = source.get(window_start..window_end)?;
    let bytes = source.as_bytes();
    let mut offset = 0usize;
    while let Some(pos) = slice[offset..].find(ident) {
        let abs_start = window_start + offset + pos;
        let abs_end = abs_start + ident.len();
        let left_ok = abs_start == 0 || !is_ident_byte(bytes[abs_start - 1]);
        let right_ok = abs_end == bytes.len() || !is_ident_byte(bytes[abs_end]);
        if left_ok && right_ok {
            return Some((abs_start, abs_end));
        }
        offset += pos + 1;
    }
    None
}

fn callee_matches_name(callee: &str, name: &str) -> bool {
    if callee == name {
        return true;
    }
    callee
        .rsplit_once("::")
        .or_else(|| callee.rsplit_once('.'))
        .is_some_and(|(_, tail)| tail == name)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymbolEditResult {
    pub operation: String,
    pub file: String,
    pub symbol: String,
    pub previous_content_hash: String,
    pub new_content_hash: String,
    pub bytes_written: usize,
    pub delta_enqueued: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenamedFileSummary {
    pub file: String,
    pub replacements: usize,
    pub previous_content_hash: String,
    pub new_content_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenameSymbolResult {
    pub operation: String,
    pub symbol: String,
    pub old_name: String,
    pub new_name: String,
    pub files_modified: Vec<RenamedFileSummary>,
    pub total_replacements: usize,
    pub delta_enqueued: bool,
}

/// Replace the full span of a uniquely identified symbol in `file`.
pub fn replace_symbol_body(
    store: &Store,
    policy: &WritePolicy,
    explicit_root: Option<&Path>,
    file: &str,
    symbol: &str,
    content_hash: &str,
    new_body: &str,
) -> Result<Value, String> {
    let repo_root = resolve_repo_root(store, explicit_root)?;
    let (canonical_file, rel_path) = resolve_contained_file(&repo_root, file)?;
    policy.check_write(&rel_path)?;

    let (source, extraction) =
        read_and_verify_file(&canonical_file, &rel_path, content_hash, store)?;
    let sym = resolve_unique_symbol(&extraction, symbol, &source)?;
    let prev_hash = self::content_hash(source.as_bytes());

    let mut updated = String::with_capacity(source.len() + new_body.len());
    updated.push_str(&source[..sym.span.start_byte]);
    updated.push_str(new_body);
    updated.push_str(&source[sym.span.end_byte..]);

    let new_hash = self::content_hash(updated.as_bytes());
    write_atomic(&canonical_file, updated.as_bytes())
        .map_err(|err| format!("write_failed: atomic write to '{rel_path}' failed: {err}"))?;
    let delta_enqueued = store.enqueue_pending_paths(&[rel_path.clone()]).is_ok();

    let result = SymbolEditResult {
        operation: "replace_symbol_body".to_string(),
        file: rel_path,
        symbol: sym.qualified_name.clone(),
        previous_content_hash: prev_hash,
        new_content_hash: new_hash,
        bytes_written: updated.len(),
        delta_enqueued,
    };
    Ok(json!(result))
}

/// Insert `content` immediately after a uniquely identified symbol's span.
pub fn insert_after_symbol(
    store: &Store,
    policy: &WritePolicy,
    explicit_root: Option<&Path>,
    file: &str,
    symbol: &str,
    content_hash: &str,
    content: &str,
) -> Result<Value, String> {
    let repo_root = resolve_repo_root(store, explicit_root)?;
    let (canonical_file, rel_path) = resolve_contained_file(&repo_root, file)?;
    policy.check_write(&rel_path)?;

    let (source, extraction) =
        read_and_verify_file(&canonical_file, &rel_path, content_hash, store)?;
    let sym = resolve_unique_symbol(&extraction, symbol, &source)?;
    let prev_hash = self::content_hash(source.as_bytes());

    let prefix = &source[..sym.span.end_byte];
    let suffix = &source[sym.span.end_byte..];
    let need_sep = !prefix.ends_with('\n') && !content.starts_with('\n');
    let mut updated = String::with_capacity(source.len() + content.len() + 2);
    updated.push_str(prefix);
    if need_sep {
        updated.push('\n');
    }
    updated.push_str(content);
    updated.push_str(suffix);

    let new_hash = self::content_hash(updated.as_bytes());
    write_atomic(&canonical_file, updated.as_bytes())
        .map_err(|err| format!("write_failed: atomic write to '{rel_path}' failed: {err}"))?;
    let delta_enqueued = store.enqueue_pending_paths(&[rel_path.clone()]).is_ok();

    let result = SymbolEditResult {
        operation: "insert_after_symbol".to_string(),
        file: rel_path,
        symbol: sym.qualified_name.clone(),
        previous_content_hash: prev_hash,
        new_content_hash: new_hash,
        bytes_written: updated.len(),
        delta_enqueued,
    };
    Ok(json!(result))
}

/// Delete a symbol only when zero live callers or references exist in the index.
pub fn safe_delete_symbol(
    store: &Store,
    policy: &WritePolicy,
    explicit_root: Option<&Path>,
    file: &str,
    symbol: &str,
    content_hash: &str,
) -> Result<Value, String> {
    let repo_root = resolve_repo_root(store, explicit_root)?;
    let (canonical_file, rel_path) = resolve_contained_file(&repo_root, file)?;
    policy.check_write(&rel_path)?;

    let (source, extraction) =
        read_and_verify_file(&canonical_file, &rel_path, content_hash, store)?;
    let sym = resolve_unique_symbol(&extraction, symbol, &source)?;
    let prev_hash = self::content_hash(source.as_bytes());

    let edges = store
        .generation_edges()
        .map_err(|err| format!("store_error: failed to load resolution edges: {err}"))?
        .ok_or_else(|| {
            "index_unavailable: cannot verify live callers because no resolution edge index is built"
                .to_string()
        })?;

    let mut callers: BTreeSet<String> = BTreeSet::new();
    for &id in edges.into_target_symbol(&sym.qualified_name) {
        let kind = edges.kind(id);
        if matches!(kind, EdgeKind::Contains | EdgeKind::Defines) {
            continue;
        }
        let src_sym = edges.source_symbol(id);
        if src_sym == sym.qualified_name {
            continue;
        }
        callers.insert(format!(
            "{} ({:?}, {})",
            src_sym,
            kind,
            edges.source_file(id)
        ));
    }

    if !callers.is_empty() {
        let sample: Vec<&str> = callers.iter().take(5).map(String::as_str).collect();
        return Err(format!(
            "live_references_exist: cannot safely delete '{}' because {} live caller(s)/reference(s) exist in the index: [{}]",
            sym.qualified_name,
            callers.len(),
            sample.join(", ")
        ));
    }

    let start = sym.span.start_byte;
    let mut end = sym.span.end_byte;
    if (start == 0 || source.as_bytes().get(start - 1) == Some(&b'\n'))
        && source.as_bytes().get(end) == Some(&b'\n')
    {
        end += 1;
    }

    let mut updated = String::with_capacity(source.len());
    updated.push_str(&source[..start]);
    updated.push_str(&source[end..]);

    let new_hash = self::content_hash(updated.as_bytes());
    write_atomic(&canonical_file, updated.as_bytes())
        .map_err(|err| format!("write_failed: atomic write to '{rel_path}' failed: {err}"))?;
    let delta_enqueued = store.enqueue_pending_paths(&[rel_path.clone()]).is_ok();

    let result = SymbolEditResult {
        operation: "safe_delete_symbol".to_string(),
        file: rel_path,
        symbol: sym.qualified_name.clone(),
        previous_content_hash: prev_hash,
        new_content_hash: new_hash,
        bytes_written: updated.len(),
        delta_enqueued,
    };
    Ok(json!(result))
}

struct StagedFileEdit {
    canonical_file: PathBuf,
    rel_path: String,
    updated_source: String,
    previous_hash: String,
    new_hash: String,
    replacements: usize,
}

/// Rename a symbol across its definition and all verified references.
///
/// Validates EVERY target file (policy, root containment, optimistic content
/// hash, index freshness, reference confidence, and exact identifier spans) in
/// memory before writing anything to disk. Any failure leaves disk unchanged.
#[allow(clippy::too_many_arguments)]
pub fn rename_symbol(
    store: &Store,
    policy: &WritePolicy,
    explicit_root: Option<&Path>,
    file: &str,
    symbol: &str,
    new_name: &str,
    content_hash: Option<&str>,
    content_hashes: &BTreeMap<String, String>,
) -> Result<Value, String> {
    let new_name = new_name.trim();
    if !is_valid_identifier(new_name) {
        return Err(format!(
            "invalid_identifier: new_name '{new_name}' must be a valid ASCII identifier"
        ));
    }

    let repo_root = resolve_repo_root(store, explicit_root)?;
    let (def_canonical, def_rel) = resolve_contained_file(&repo_root, file)?;
    policy.check_write(&def_rel)?;

    // Build normalized content_hash lookup map covering both `content_hashes` and `content_hash`.
    let mut hash_map: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in content_hashes {
        let norm_k = normalize_rel_path_for_match(k);
        hash_map.insert(norm_k, v.clone());
    }
    if let Some(h) = content_hash {
        hash_map
            .entry(def_rel.clone())
            .or_insert_with(|| h.to_string());
    }

    let def_expected_hash = hash_map.get(&def_rel).ok_or_else(|| {
        format!("missing_content_hash: content_hash is required for defining file '{def_rel}'")
    })?;
    let (def_source, def_extraction) =
        read_and_verify_file(&def_canonical, &def_rel, def_expected_hash, store)?;
    let sym = resolve_unique_symbol(&def_extraction, symbol, &def_source)?;
    let old_name = sym.name.as_str();
    if old_name == new_name {
        return Err(format!(
            "invalid_rename: new_name '{new_name}' is identical to the current symbol name"
        ));
    }

    let edges = store
        .generation_edges()
        .map_err(|err| format!("store_error: failed to load resolution edges: {err}"))?
        .ok_or_else(|| {
            "index_unavailable: cannot safely rename without a built resolution edge index"
                .to_string()
        })?;

    // Collect every affected file and verify all incoming edges are high-confidence.
    let mut affected_files: BTreeSet<String> = BTreeSet::new();
    affected_files.insert(def_rel.clone());

    for &id in edges.into_target_symbol(&sym.qualified_name) {
        let kind = edges.kind(id);
        if matches!(kind, EdgeKind::Contains | EdgeKind::Defines) {
            continue;
        }
        if !edges.admits(id, RENAME_MIN_CONFIDENCE) {
            return Err(format!(
                "ambiguous_reference: refusing multi-file rename of '{}' because incoming {:?} edge from '{}' in '{}' has confidence below {:.2}; disk left unchanged",
                sym.qualified_name,
                kind,
                edges.source_symbol(id),
                edges.source_file(id),
                RENAME_MIN_CONFIDENCE
            ));
        }
        affected_files.insert(edges.source_file(id).to_string());
    }

    // Stage and validate EVERY affected file in memory before touching disk.
    let mut staged: Vec<StagedFileEdit> = Vec::with_capacity(affected_files.len());
    for target_rel in &affected_files {
        let (canonical_file, rel_path) = resolve_contained_file(&repo_root, target_rel)?;
        policy.check_write(&rel_path)?;
        let expected_hash = hash_map.get(&rel_path).ok_or_else(|| {
            format!(
                "missing_content_hash: multi-file rename touches '{rel_path}', which must be included in content_hashes; disk left unchanged"
            )
        })?;
        let (source, extraction) =
            read_and_verify_file(&canonical_file, &rel_path, expected_hash, store)?;
        let prev_hash = self::content_hash(source.as_bytes());

        let mut spans: BTreeSet<(usize, usize)> = BTreeSet::new();

        // 1. Definition site in defining file.
        if rel_path == def_rel {
            let def_sym = resolve_unique_symbol(&extraction, &sym.qualified_name, &source)?;
            let def_ident = find_ident_in_span(
                &source,
                def_sym.span.start_byte,
                def_sym.span.end_byte,
                old_name,
            )
            .ok_or_else(|| {
                format!(
                    "unverified_span: could not locate identifier '{old_name}' inside defining span of '{}' in '{rel_path}'; disk left unchanged",
                    sym.qualified_name
                )
            })?;
            spans.insert(def_ident);
        }

        // 2. Call sites in this file.
        for call in &extraction.calls {
            if callee_matches_name(&call.callee_name, old_name) {
                if let Some(range) =
                    find_ident_in_span(&source, call.span.start_byte, call.span.end_byte, old_name)
                {
                    spans.insert(range);
                }
            }
        }

        // 3. Non-call reference sites in this file.
        for reference in &extraction.references {
            if callee_matches_name(&reference.name, old_name) {
                if let Some(range) = find_ident_in_span(
                    &source,
                    reference.span.start_byte,
                    reference.span.end_byte,
                    old_name,
                ) {
                    spans.insert(range);
                }
            }
        }

        // 4. Import sites in this file referencing the symbol.
        for import in &extraction.imports {
            if import.imported_names.iter().any(|n| n == old_name) {
                if let Some(range) = find_ident_in_span(
                    &source,
                    import.span.start_byte,
                    import.span.end_byte,
                    old_name,
                ) {
                    spans.insert(range);
                }
            }
        }

        if spans.is_empty() {
            return Err(format!(
                "unverified_span: could not verify any exact identifier span for '{old_name}' in affected file '{rel_path}'; disk left unchanged"
            ));
        }

        // Verify no overlapping spans.
        let ordered: Vec<(usize, usize)> = spans.into_iter().collect();
        for pair in ordered.windows(2) {
            if pair[0].1 > pair[1].0 {
                return Err(format!(
                    "unverified_span: overlapping spans detected for '{old_name}' in '{rel_path}'; disk left unchanged"
                ));
            }
        }

        let mut updated = source.clone();
        for &(start, end) in ordered.iter().rev() {
            if updated.get(start..end) != Some(old_name) {
                return Err(format!(
                    "unverified_span: span {start}..{end} in '{rel_path}' did not match '{old_name}'; disk left unchanged"
                ));
            }
            updated.replace_range(start..end, new_name);
        }

        let new_hash = self::content_hash(updated.as_bytes());
        staged.push(StagedFileEdit {
            canonical_file,
            rel_path,
            updated_source: updated,
            previous_hash: prev_hash,
            new_hash,
            replacements: ordered.len(),
        });
    }

    // Commit phase: every file passed all validations.
    let mut modified_paths: Vec<String> = Vec::with_capacity(staged.len());
    let mut summaries: Vec<RenamedFileSummary> = Vec::with_capacity(staged.len());
    let mut total_replacements = 0usize;

    for edit in staged {
        write_atomic(&edit.canonical_file, edit.updated_source.as_bytes()).map_err(|err| {
            format!(
                "write_failed: atomic write to '{}' failed: {err}",
                edit.rel_path
            )
        })?;
        total_replacements += edit.replacements;
        modified_paths.push(edit.rel_path.clone());
        summaries.push(RenamedFileSummary {
            file: edit.rel_path,
            replacements: edit.replacements,
            previous_content_hash: edit.previous_hash,
            new_content_hash: edit.new_hash,
        });
    }

    let delta_enqueued = store.enqueue_pending_paths(&modified_paths).is_ok();
    let result = RenameSymbolResult {
        operation: "rename_symbol".to_string(),
        symbol: sym.qualified_name.clone(),
        old_name: old_name.to_string(),
        new_name: new_name.to_string(),
        files_modified: summaries,
        total_replacements,
        delta_enqueued,
    };
    Ok(json!(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_policy_is_fail_closed_by_default_and_protects_secrets() {
        let disabled = WritePolicy::disabled();
        assert!(disabled
            .check_write("src/lib.rs")
            .unwrap_err()
            .contains("write_policy_disabled"));

        let empty_allow = WritePolicy {
            enabled: true,
            allow_patterns: Vec::new(),
            deny_patterns: Vec::new(),
        };
        assert!(empty_allow
            .check_write("src/lib.rs")
            .unwrap_err()
            .contains("write_policy_denied"));

        let scoped = WritePolicy::new(vec!["src/**".into()], vec!["src/generated/**".into()]);
        assert!(scoped.check_write("src/lib.rs").is_ok());
        assert!(scoped.check_write("src/nested/mod.rs").is_ok());
        assert!(scoped.check_write("src/generated/out.rs").is_err());
        assert!(scoped.check_write("tests/it.rs").is_err());

        let allow_all = WritePolicy::new(vec!["*".into()], Vec::new());
        assert!(allow_all.check_write("src/lib.rs").is_ok());
        assert!(allow_all.check_write(".env").is_err());
        assert!(allow_all.check_write(".git/config").is_err());
        assert!(allow_all.check_write(".devmap/index.sqlite").is_err());
        assert!(allow_all.check_write(".devcouncil/devmap.sqlite").is_err());
    }

    fn build_temp_workspace(files: &[(&str, &str)]) -> (PathBuf, Store) {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "devmap-symbol-edit-test-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create temp workspace");
        for (rel, src) in files {
            let full = root.join(rel);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).expect("create parent");
            }
            std::fs::write(&full, src).expect("write fixture file");
        }
        let extractions: Vec<_> = files
            .iter()
            .map(|(rel, src)| devmap_extract::extract_file(rel, src))
            .collect();
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&extractions);
        let resolution = resolver.resolve_all(&extractions).expect("resolve");
        let analysis = devmap_analyze::analyze(&extractions, &resolution);
        let store = Store::open_in_memory().expect("open store");
        store
            .save_generation_with_opts(
                &extractions,
                &resolution,
                &analysis,
                devmap_store::GenerationWriteOpts {
                    repo_root: Some(root.to_string_lossy().into_owned()),
                    ..Default::default()
                },
            )
            .expect("save generation");
        (root, store)
    }

    #[test]
    fn replace_and_insert_enforce_hash_staleness_and_containment() {
        let src = "def alpha(x):\n    return x + 1\n\ndef beta(x):\n    return x * 2\n";
        let (root, store) = build_temp_workspace(&[("mod.py", src)]);
        let allow_all = WritePolicy::new(vec!["**".into()], vec![]);
        let hash = content_hash(src.as_bytes());

        // 1. Default disabled policy refuses.
        let err = replace_symbol_body(
            &store,
            &WritePolicy::disabled(),
            None,
            "mod.py",
            "mod.py::alpha",
            &hash,
            "def alpha(x):\n    return x + 10\n",
        )
        .unwrap_err();
        assert!(err.contains("write_policy_disabled"), "unexpected: {err}");

        // 2. Repo-root traversal escape refuses.
        let err = replace_symbol_body(
            &store,
            &allow_all,
            None,
            "../outside.py",
            "mod.py::alpha",
            &hash,
            "def alpha(x):\n    return 0\n",
        )
        .unwrap_err();
        assert!(err.contains("path_outside_repo_root"), "unexpected: {err}");

        // 3. Mismatched content hash refuses without touching disk.
        let wrong_hash = content_hash(b"different content");
        let err = replace_symbol_body(
            &store,
            &allow_all,
            None,
            "mod.py",
            "mod.py::alpha",
            &wrong_hash,
            "def alpha(x):\n    return 0\n",
        )
        .unwrap_err();
        assert!(err.contains("stale_content_hash"), "unexpected: {err}");
        assert_eq!(std::fs::read_to_string(root.join("mod.py")).unwrap(), src);

        // 4. Valid replace succeeds and preserves beta.
        let res = replace_symbol_body(
            &store,
            &allow_all,
            None,
            "mod.py",
            "mod.py::alpha",
            &hash,
            "def alpha(x):\n    return x + 42\n",
        )
        .expect("replace succeeds");
        assert_eq!(res["operation"], "replace_symbol_body");
        let after_replace = std::fs::read_to_string(root.join("mod.py")).unwrap();
        assert!(after_replace.contains("return x + 42"));
        assert!(after_replace.contains("def beta(x):"));

        // 5. Attempting insert_after_symbol with the new disk hash still fails because
        //    the index span is now stale relative to disk!
        let new_hash = content_hash(after_replace.as_bytes());
        let err = insert_after_symbol(
            &store,
            &allow_all,
            None,
            "mod.py",
            "mod.py::beta",
            &new_hash,
            "\ndef gamma():\n    return 3\n",
        )
        .unwrap_err();
        assert!(err.contains("stale_symbol_span"), "unexpected: {err}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn safe_delete_blocks_live_callers_and_allows_unreferenced_symbol() {
        let core_src =
            "def live_helper(x):\n    return x + 1\n\ndef unused_helper(x):\n    return x - 1\n";
        let caller_src =
            "from core import live_helper\n\ndef entry(x):\n    return live_helper(x)\n";
        let (root, store) =
            build_temp_workspace(&[("core.py", core_src), ("caller.py", caller_src)]);
        let allow_all = WritePolicy::new(vec!["**".into()], vec![]);
        let hash = content_hash(core_src.as_bytes());

        // Live caller blocks deletion and leaves disk unchanged.
        let err = safe_delete_symbol(
            &store,
            &allow_all,
            None,
            "core.py",
            "core.py::live_helper",
            &hash,
        )
        .unwrap_err();
        assert!(err.contains("live_references_exist"), "unexpected: {err}");
        assert_eq!(
            std::fs::read_to_string(root.join("core.py")).unwrap(),
            core_src
        );

        // Unreferenced symbol deletes cleanly.
        let res = safe_delete_symbol(
            &store,
            &allow_all,
            None,
            "core.py",
            "core.py::unused_helper",
            &hash,
        )
        .expect("unused symbol deletes");
        assert_eq!(res["operation"], "safe_delete_symbol");
        let after = std::fs::read_to_string(root.join("core.py")).unwrap();
        assert!(after.contains("def live_helper"));
        assert!(!after.contains("def unused_helper"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn multi_file_rename_refuses_atomically_on_partial_failure_and_succeeds_when_valid() {
        let core_src = "def compute_total(rows):\n    return sum(rows)\n";
        let caller_src =
            "from core import compute_total\n\ndef run(rows):\n    return compute_total(rows)\n";
        let (root, store) =
            build_temp_workspace(&[("core.py", core_src), ("caller.py", caller_src)]);
        let core_hash = content_hash(core_src.as_bytes());
        let caller_hash = content_hash(caller_src.as_bytes());

        // 1. Policy allows core.py but denies caller.py -> atomic refusal, neither file modified.
        let partial_policy = WritePolicy::new(vec!["core.py".into()], vec!["caller.py".into()]);
        let mut hashes = BTreeMap::new();
        hashes.insert("core.py".into(), core_hash.clone());
        hashes.insert("caller.py".into(), caller_hash.clone());
        let err = rename_symbol(
            &store,
            &partial_policy,
            None,
            "core.py",
            "core.py::compute_total",
            "calculate_total",
            None,
            &hashes,
        )
        .unwrap_err();
        assert!(err.contains("write_policy_denied"), "unexpected: {err}");
        assert_eq!(
            std::fs::read_to_string(root.join("core.py")).unwrap(),
            core_src
        );
        assert_eq!(
            std::fs::read_to_string(root.join("caller.py")).unwrap(),
            caller_src
        );

        // 2. Missing caller.py hash -> atomic refusal, neither file modified.
        let allow_all = WritePolicy::new(vec!["**".into()], vec![]);
        let mut incomplete_hashes = BTreeMap::new();
        incomplete_hashes.insert("core.py".into(), core_hash.clone());
        let err = rename_symbol(
            &store,
            &allow_all,
            None,
            "core.py",
            "core.py::compute_total",
            "calculate_total",
            None,
            &incomplete_hashes,
        )
        .unwrap_err();
        assert!(err.contains("missing_content_hash"), "unexpected: {err}");
        assert_eq!(
            std::fs::read_to_string(root.join("core.py")).unwrap(),
            core_src
        );
        assert_eq!(
            std::fs::read_to_string(root.join("caller.py")).unwrap(),
            caller_src
        );

        // 3. Full valid hashes + policy -> both files updated cleanly.
        let res = rename_symbol(
            &store,
            &allow_all,
            None,
            "core.py",
            "core.py::compute_total",
            "calculate_total",
            None,
            &hashes,
        )
        .expect("multi-file rename succeeds");
        assert_eq!(res["operation"], "rename_symbol");
        assert_eq!(res["files_modified"].as_array().unwrap().len(), 2);
        let new_core = std::fs::read_to_string(root.join("core.py")).unwrap();
        let new_caller = std::fs::read_to_string(root.join("caller.py")).unwrap();
        assert!(new_core.contains("def calculate_total(rows):"));
        assert!(new_caller.contains("from core import calculate_total"));
        assert!(new_caller.contains("return calculate_total(rows)"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mcp_tool_annotations_distinguish_read_only_and_write_tools() {
        let specs = crate::mcp::tool_specs();
        for spec in specs {
            let name = spec["name"].as_str().unwrap();
            let ann = &spec["annotations"];
            match name {
                "devmap_replace_symbol_body" | "devmap_insert_after_symbol" => {
                    assert_eq!(ann["readOnlyHint"], json!(false), "{name} readOnlyHint");
                    assert_eq!(
                        ann["destructiveHint"],
                        json!(false),
                        "{name} destructiveHint"
                    );
                }
                "devmap_rename_symbol" | "devmap_safe_delete_symbol" => {
                    assert_eq!(ann["readOnlyHint"], json!(false), "{name} readOnlyHint");
                    assert_eq!(
                        ann["destructiveHint"],
                        json!(true),
                        "{name} destructiveHint"
                    );
                }
                _ => {
                    assert_eq!(ann["readOnlyHint"], json!(true), "{name} readOnlyHint");
                    assert_eq!(
                        ann["destructiveHint"],
                        json!(false),
                        "{name} destructiveHint"
                    );
                }
            }
        }
    }
}
