//! Symbol-scoped inline directives and declarative TOML allowlists for
//! `dead`, `unwired`, `clone`, and `bloat` diagnostics, with stale/expired
//! rule auditing.
//!
//! Strictly read-only: loading an allowlist never creates or mutates files
//! under `.devmap/` or `.devcouncil/`.

use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_analyze::{CloneGroup, DeadSymbolReport, GodFile, OversizedSymbol};
use devmap_extract::model::{InlineSuppression, SuppressionKind};
use serde::{Deserialize, Serialize};

use crate::engine::InvalidParameter;

/// Primary checked-in TOML allowlist path relative to the repository root.
pub const DEFAULT_SUPPRESSIONS_CONFIG: &str = ".devmap/suppressions.toml";

/// Fallback TOML allowlist path matching `.devcouncil/boundaries.toml`.
pub const LEGACY_SUPPRESSIONS_CONFIG: &str = ".devcouncil/suppressions.toml";

/// Query-time suppression options shared by `dead`, `clones`, `bloat`, and
/// `diagnostics`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SuppressionOptions<'a> {
    /// Optional explicit path to a TOML allowlist (repository-relative or
    /// absolute under the indexed root). When `None`, auto-loads
    /// `.devmap/suppressions.toml` or `.devcouncil/suppressions.toml` if present.
    pub suppressions_path: Option<&'a str>,
    /// Include the detailed list of suppressed findings in the response.
    pub include_suppressed: bool,
    /// Audit all inline directives and allowlist entries for unmatched or
    /// expired rules and attach `stale_suppressions` to the response.
    pub audit_suppressions: bool,
}

/// Origin of a suppression rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuppressionSource {
    Inline,
    Allowlist,
}

/// One finding suppressed by an inline directive or TOML allowlist entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuppressedItem {
    pub kind: SuppressionKind,
    pub file_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    pub reason: String,
    pub source: SuppressionSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_location: Option<String>,
}

/// Why a suppression rule was flagged by `--audit-suppressions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StaleReason {
    Unmatched,
    Expired,
}

/// One inline directive or TOML allowlist entry that matched zero active
/// findings or passed its `expires` date.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleSuppression {
    pub kind: SuppressionKind,
    pub source: SuppressionSource,
    pub stale_reason: StaleReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_location: Option<String>,
}

/// One validated rule from `.devmap/suppressions.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowlistRule {
    pub kind: SuppressionKind,
    pub path: Option<String>,
    pub symbol: Option<String>,
    pub signature: Option<u64>,
    pub reason: String,
    pub expires: Option<String>,
    /// Display source location (e.g. `.devmap/suppressions.toml#1`).
    pub source_location: String,
}

/// Parsed and validated TOML allowlist.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AllowlistConfig {
    pub source_path: Option<String>,
    pub rules: Vec<AllowlistRule>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAllowlistFile {
    #[serde(default)]
    suppressions: Vec<RawAllowlistRule>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawSignature {
    Int(u64),
    Str(String),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAllowlistRule {
    kind: SuppressionKind,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    symbol: Option<String>,
    #[serde(default)]
    signature: Option<RawSignature>,
    reason: String,
    #[serde(default)]
    expires: Option<String>,
}

fn parse_signature_value(raw: &RawSignature) -> anyhow::Result<u64> {
    match raw {
        RawSignature::Int(v) => Ok(*v),
        RawSignature::Str(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                anyhow::bail!("clone signature must not be empty");
            }
            if let Some(hex) = trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"))
                .or_else(|| trimmed.strip_prefix('#'))
            {
                u64::from_str_radix(hex, 16)
                    .map_err(|e| anyhow::anyhow!("invalid hex clone signature '{trimmed}': {e}"))
            } else if trimmed.chars().all(|c| c.is_ascii_digit()) {
                trimmed.parse::<u64>().map_err(|e| {
                    anyhow::anyhow!("invalid numeric clone signature '{trimmed}': {e}")
                })
            } else {
                u64::from_str_radix(trimmed, 16)
                    .map_err(|e| anyhow::anyhow!("invalid hex clone signature '{trimmed}': {e}"))
            }
        }
    }
}

/// Normalize and validate a repository-relative rule path or prefix.
/// Rejects empty strings, absolute paths, and `..` traversal components.
pub fn validate_rule_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("allowlist rule path must not be empty".to_string());
    }
    let normalized = trimmed.replace('\\', "/");
    if normalized.starts_with('/')
        || Path::new(trimmed).is_absolute()
        || (normalized.len() >= 2 && normalized.as_bytes()[1] == b':')
    {
        return Err(format!(
            "allowlist rule path '{raw}' must be repository-relative, not absolute"
        ));
    }
    let mut segments = Vec::new();
    for seg in normalized.split('/') {
        match seg {
            "" | "." => continue,
            ".." => {
                return Err(format!(
                    "allowlist rule path '{raw}' must not contain '..' traversal components"
                ));
            }
            other => segments.push(other),
        }
    }
    if segments.is_empty() {
        return Err(format!(
            "allowlist rule path '{raw}' must name a file or directory inside the repository"
        ));
    }
    Ok(segments.join("/"))
}

/// Validate and resolve an explicit `--suppressions <PATH>` argument against
/// `repo_root`, rejecting `..` traversal components and paths outside the
/// repository root.
pub fn resolve_suppressions_file_path(
    raw: &str,
    repo_root: Option<&str>,
) -> anyhow::Result<(String, PathBuf)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(anyhow::Error::new(InvalidParameter {
            message: "suppressions_path must not be empty".to_string(),
        }));
    }
    let candidate = Path::new(trimmed);
    if candidate
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(anyhow::Error::new(InvalidParameter {
            message: format!(
                "suppressions_path '{raw}' must not contain '..' traversal components"
            ),
        }));
    }
    let rel = crate::scope::relative_to_root(trimmed, repo_root).map_err(|err| {
        anyhow::Error::new(InvalidParameter {
            message: err.to_string(),
        })
    })?;
    let resolved = match repo_root {
        Some(root) => {
            let root_path = PathBuf::from(root);
            let joined = root_path.join(&rel);
            if joined.exists() {
                if let (Ok(canon_root), Ok(canon_file)) =
                    (root_path.canonicalize(), joined.canonicalize())
                {
                    if !canon_file.starts_with(&canon_root) {
                        return Err(anyhow::Error::new(InvalidParameter {
                            message: format!(
                                "suppressions_path '{raw}' escapes indexed repository root"
                            ),
                        }));
                    }
                }
            }
            joined
        }
        None => PathBuf::from(&rel),
    };
    Ok((rel, resolved))
}

impl AllowlistConfig {
    /// Parse and validate a TOML allowlist document.
    pub fn from_toml(toml_text: &str, source_label: &str) -> anyhow::Result<Self> {
        let parsed: RawAllowlistFile = toml::from_str(toml_text)
            .map_err(|err| anyhow::anyhow!("invalid suppressions TOML in {source_label}: {err}"))?;
        let mut rules = Vec::with_capacity(parsed.suppressions.len());
        for (idx, raw) in parsed.suppressions.into_iter().enumerate() {
            let entry_loc = format!("{source_label}#{}", idx + 1);
            if raw.reason.trim().is_empty() {
                anyhow::bail!("{entry_loc}: suppression rule requires a non-empty 'reason'");
            }
            let path = match raw.path.as_deref() {
                Some(p) => Some(
                    validate_rule_path(p).map_err(|msg| anyhow::anyhow!("{entry_loc}: {msg}"))?,
                ),
                None => None,
            };
            let symbol = raw
                .symbol
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let signature = match raw.signature.as_ref() {
                Some(sig) => {
                    if raw.kind != SuppressionKind::Clone {
                        anyhow::bail!(
                            "{entry_loc}: 'signature' is only valid when kind = \"clone\""
                        );
                    }
                    Some(
                        parse_signature_value(sig)
                            .map_err(|err| anyhow::anyhow!("{entry_loc}: {err}"))?,
                    )
                }
                None => None,
            };
            if path.is_none() && symbol.is_none() && signature.is_none() {
                anyhow::bail!(
                    "{entry_loc}: suppression rule must specify at least one of 'path', 'symbol', or 'signature'"
                );
            }
            if let Some(exp) = raw.expires.as_deref() {
                if !devmap_extract::wiring::is_valid_iso_date(exp) {
                    anyhow::bail!(
                        "{entry_loc}: invalid expires date '{exp}'; expected ISO-8601 YYYY-MM-DD"
                    );
                }
            }
            rules.push(AllowlistRule {
                kind: raw.kind,
                path,
                symbol,
                signature,
                reason: raw.reason.trim().to_string(),
                expires: raw.expires,
                source_location: entry_loc,
            });
        }
        Ok(Self {
            source_path: Some(source_label.to_string()),
            rules,
        })
    }

    /// Load the allowlist from an explicit path (if supplied) or auto-discover
    /// `.devmap/suppressions.toml` then `.devcouncil/suppressions.toml` under
    /// `repo_root`. Strictly read-only.
    pub fn load(repo_root: Option<&str>, explicit_path: Option<&str>) -> anyhow::Result<Self> {
        if let Some(raw) = explicit_path {
            let (rel, resolved) = resolve_suppressions_file_path(raw, repo_root)?;
            let text = std::fs::read_to_string(&resolved).map_err(|err| {
                anyhow::anyhow!(
                    "failed to read suppressions allowlist '{}': {err}",
                    resolved.display()
                )
            })?;
            return Self::from_toml(&text, &rel);
        }

        if let Some(root) = repo_root {
            let root_path = Path::new(root);
            for rel in [DEFAULT_SUPPRESSIONS_CONFIG, LEGACY_SUPPRESSIONS_CONFIG] {
                let candidate = root_path.join(rel);
                if candidate.is_file() {
                    let text = std::fs::read_to_string(&candidate).map_err(|err| {
                        anyhow::anyhow!(
                            "failed to read suppressions allowlist '{}': {err}",
                            candidate.display()
                        )
                    })?;
                    return Self::from_toml(&text, rel);
                }
            }
        }

        Ok(Self::default())
    }
}

/// Today's UTC date formatted as `YYYY-MM-DD`, computed from `SystemTime` with
/// zero external dependencies.
pub fn today_iso_date() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = (secs / 86_400) as i64;
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01 -> Y-M-D).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let y = y + i64::from(m <= 2);
    (y, m, d)
}

fn is_expired(expires: Option<&str>, today: &str) -> bool {
    let Some(exp) = expires else {
        return false;
    };
    // Both are zero-padded ISO-8601 `YYYY-MM-DD`, so lexicographic order is
    // exact chronological order.
    exp < today
}

fn short_symbol_name(name: &str) -> &str {
    name.rsplit("::").next().unwrap_or(name)
}

fn symbol_matches(candidate_name: &str, candidate_qualified: &str, rule_symbol: &str) -> bool {
    candidate_name == rule_symbol
        || candidate_qualified == rule_symbol
        || short_symbol_name(candidate_qualified) == rule_symbol
        || short_symbol_name(candidate_name) == rule_symbol
}

/// Stateful matcher combining inline directives and TOML allowlist rules for
/// one query, tracking match hits for `--audit-suppressions`.
#[derive(Debug)]
pub struct SuppressionMatcher {
    inline: Vec<InlineSuppression>,
    inline_matched: Vec<bool>,
    inline_expired: Vec<bool>,
    rules: Vec<AllowlistRule>,
    rules_matched: Vec<bool>,
    rules_expired: Vec<bool>,
    suppressed: Vec<SuppressedItem>,
}

impl SuppressionMatcher {
    pub fn new(inline: Vec<InlineSuppression>, allowlist: AllowlistConfig) -> Self {
        let today = today_iso_date();
        Self::new_as_of(inline, allowlist, &today)
    }

    pub fn new_as_of(
        inline: Vec<InlineSuppression>,
        allowlist: AllowlistConfig,
        today: &str,
    ) -> Self {
        let inline_expired = inline
            .iter()
            .map(|s| is_expired(s.expires.as_deref(), today))
            .collect();
        let inline_matched = vec![false; inline.len()];
        let rules_expired = allowlist
            .rules
            .iter()
            .map(|r| is_expired(r.expires.as_deref(), today))
            .collect();
        let rules_matched = vec![false; allowlist.rules.len()];
        Self {
            inline,
            inline_matched,
            inline_expired,
            rules: allowlist.rules,
            rules_matched,
            rules_expired,
            suppressed: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.inline.is_empty() && self.rules.is_empty()
    }

    pub fn suppressed_count(&self) -> usize {
        self.suppressed.len()
    }

    pub fn suppressed_items(&self) -> Vec<SuppressedItem> {
        self.suppressed.clone()
    }

    /// Returns `true` if `row` is suppressed (recording the match and adding a
    /// [`SuppressedItem`]). Expired rules never suppress active findings.
    pub fn check_dead(&mut self, row: &DeadSymbolReport) -> bool {
        let qualified = if row.symbol_name.contains("::") {
            row.symbol_name.clone()
        } else {
            format!("{}::{}", row.file_path, row.symbol_name)
        };
        let short = short_symbol_name(&row.symbol_name);

        for (idx, sup) in self.inline.iter().enumerate() {
            if self.inline_expired[idx] || sup.kind != SuppressionKind::Dead {
                continue;
            }
            if sup.file_path != row.file_path {
                continue;
            }
            let matched = match (&sup.target_symbol, &sup.symbol_name) {
                (None, _) => true,
                (Some(target), sym_name) => {
                    target == &qualified
                        || target == &row.symbol_name
                        || sym_name.as_deref() == Some(short)
                }
            };
            if matched {
                self.inline_matched[idx] = true;
                self.suppressed.push(SuppressedItem {
                    kind: SuppressionKind::Dead,
                    file_path: row.file_path.clone(),
                    symbol_name: Some(row.symbol_name.clone()),
                    signature: None,
                    reason: sup.reason.clone(),
                    source: SuppressionSource::Inline,
                    source_location: Some(format!("{}:{}", sup.file_path, sup.line)),
                });
                return true;
            }
        }

        for (idx, rule) in self.rules.iter().enumerate() {
            if self.rules_expired[idx] || rule.kind != SuppressionKind::Dead {
                continue;
            }
            if let Some(p) = rule.path.as_deref() {
                if !devmap_analyze::path_is_under(&row.file_path, p) {
                    continue;
                }
            }
            if let Some(sym) = rule.symbol.as_deref() {
                if !symbol_matches(short, &qualified, sym) {
                    continue;
                }
            }
            self.rules_matched[idx] = true;
            self.suppressed.push(SuppressedItem {
                kind: SuppressionKind::Dead,
                file_path: row.file_path.clone(),
                symbol_name: Some(row.symbol_name.clone()),
                signature: None,
                reason: rule.reason.clone(),
                source: SuppressionSource::Allowlist,
                source_location: Some(rule.source_location.clone()),
            });
            return true;
        }

        false
    }

    /// Returns `true` if `file_path` is suppressed as an unwired candidate.
    pub fn check_unwired(&mut self, file_path: &str) -> bool {
        for (idx, sup) in self.inline.iter().enumerate() {
            if self.inline_expired[idx] || sup.kind != SuppressionKind::Unwired {
                continue;
            }
            if sup.file_path == file_path {
                self.inline_matched[idx] = true;
                self.suppressed.push(SuppressedItem {
                    kind: SuppressionKind::Unwired,
                    file_path: file_path.to_string(),
                    symbol_name: None,
                    signature: None,
                    reason: sup.reason.clone(),
                    source: SuppressionSource::Inline,
                    source_location: Some(format!("{}:{}", sup.file_path, sup.line)),
                });
                return true;
            }
        }

        for (idx, rule) in self.rules.iter().enumerate() {
            if self.rules_expired[idx] || rule.kind != SuppressionKind::Unwired {
                continue;
            }
            let Some(p) = rule.path.as_deref() else {
                continue;
            };
            if devmap_analyze::path_is_under(file_path, p) {
                self.rules_matched[idx] = true;
                self.suppressed.push(SuppressedItem {
                    kind: SuppressionKind::Unwired,
                    file_path: file_path.to_string(),
                    symbol_name: None,
                    signature: None,
                    reason: rule.reason.clone(),
                    source: SuppressionSource::Allowlist,
                    source_location: Some(rule.source_location.clone()),
                });
                return true;
            }
        }

        false
    }

    /// Returns `true` if `group` is suppressed by an inline directive on any
    /// member or by a matching allowlist rule.
    pub fn check_clone(&mut self, group: &CloneGroup) -> bool {
        let sig_hex = format!("#{:016x}", group.signature);
        let first_file = group
            .members
            .first()
            .map(|m| m.file_path.clone())
            .unwrap_or_default();
        let first_sym = group.members.first().map(|m| m.symbol_name.clone());

        for (idx, sup) in self.inline.iter().enumerate() {
            if self.inline_expired[idx] || sup.kind != SuppressionKind::Clone {
                continue;
            }
            let hit = group.members.iter().find(|m| {
                if m.file_path != sup.file_path {
                    return false;
                }
                match (&sup.target_symbol, &sup.symbol_name) {
                    (None, _) => true,
                    (Some(target), sym_name) => {
                        target == &m.qualified_name
                            || target == &m.symbol_name
                            || sym_name.as_deref() == Some(m.symbol_name.as_str())
                    }
                }
            });
            if let Some(member) = hit {
                self.inline_matched[idx] = true;
                self.suppressed.push(SuppressedItem {
                    kind: SuppressionKind::Clone,
                    file_path: member.file_path.clone(),
                    symbol_name: Some(member.symbol_name.clone()),
                    signature: Some(sig_hex),
                    reason: sup.reason.clone(),
                    source: SuppressionSource::Inline,
                    source_location: Some(format!("{}:{}", sup.file_path, sup.line)),
                });
                return true;
            }
        }

        for (idx, rule) in self.rules.iter().enumerate() {
            if self.rules_expired[idx] || rule.kind != SuppressionKind::Clone {
                continue;
            }
            if let Some(sig) = rule.signature {
                if group.signature != sig {
                    continue;
                }
            }
            let member_match = if rule.path.is_none() && rule.symbol.is_none() {
                true
            } else {
                group.members.iter().any(|m| {
                    let path_ok = rule
                        .path
                        .as_deref()
                        .is_none_or(|p| devmap_analyze::path_is_under(&m.file_path, p));
                    let sym_ok = rule
                        .symbol
                        .as_deref()
                        .is_none_or(|s| symbol_matches(&m.symbol_name, &m.qualified_name, s));
                    path_ok && sym_ok
                })
            };
            if member_match {
                self.rules_matched[idx] = true;
                self.suppressed.push(SuppressedItem {
                    kind: SuppressionKind::Clone,
                    file_path: first_file,
                    symbol_name: first_sym,
                    signature: Some(sig_hex),
                    reason: rule.reason.clone(),
                    source: SuppressionSource::Allowlist,
                    source_location: Some(rule.source_location.clone()),
                });
                return true;
            }
        }

        false
    }

    /// Returns `true` if an oversized symbol bloat finding is suppressed.
    pub fn check_oversized_symbol(&mut self, sym: &OversizedSymbol) -> bool {
        for (idx, sup) in self.inline.iter().enumerate() {
            if self.inline_expired[idx] || sup.kind != SuppressionKind::Bloat {
                continue;
            }
            if sup.file_path != sym.file_path {
                continue;
            }
            let matched = match (&sup.target_symbol, &sup.symbol_name) {
                (None, _) => true,
                (Some(target), sym_name) => {
                    target == &sym.qualified_name
                        || target == &sym.symbol_name
                        || sym_name.as_deref() == Some(sym.symbol_name.as_str())
                }
            };
            if matched {
                self.inline_matched[idx] = true;
                self.suppressed.push(SuppressedItem {
                    kind: SuppressionKind::Bloat,
                    file_path: sym.file_path.clone(),
                    symbol_name: Some(sym.symbol_name.clone()),
                    signature: None,
                    reason: sup.reason.clone(),
                    source: SuppressionSource::Inline,
                    source_location: Some(format!("{}:{}", sup.file_path, sup.line)),
                });
                return true;
            }
        }

        for (idx, rule) in self.rules.iter().enumerate() {
            if self.rules_expired[idx] || rule.kind != SuppressionKind::Bloat {
                continue;
            }
            if let Some(p) = rule.path.as_deref() {
                if !devmap_analyze::path_is_under(&sym.file_path, p) {
                    continue;
                }
            }
            if let Some(s) = rule.symbol.as_deref() {
                if !symbol_matches(&sym.symbol_name, &sym.qualified_name, s) {
                    continue;
                }
            }
            self.rules_matched[idx] = true;
            self.suppressed.push(SuppressedItem {
                kind: SuppressionKind::Bloat,
                file_path: sym.file_path.clone(),
                symbol_name: Some(sym.symbol_name.clone()),
                signature: None,
                reason: rule.reason.clone(),
                source: SuppressionSource::Allowlist,
                source_location: Some(rule.source_location.clone()),
            });
            return true;
        }

        false
    }

    /// Returns `true` if a god-file bloat finding is suppressed.
    pub fn check_god_file(&mut self, file: &GodFile) -> bool {
        for (idx, sup) in self.inline.iter().enumerate() {
            if self.inline_expired[idx] || sup.kind != SuppressionKind::Bloat {
                continue;
            }
            if sup.target_symbol.is_none() && sup.file_path == file.file_path {
                self.inline_matched[idx] = true;
                self.suppressed.push(SuppressedItem {
                    kind: SuppressionKind::Bloat,
                    file_path: file.file_path.clone(),
                    symbol_name: None,
                    signature: None,
                    reason: sup.reason.clone(),
                    source: SuppressionSource::Inline,
                    source_location: Some(format!("{}:{}", sup.file_path, sup.line)),
                });
                return true;
            }
        }

        for (idx, rule) in self.rules.iter().enumerate() {
            if self.rules_expired[idx] || rule.kind != SuppressionKind::Bloat {
                continue;
            }
            if rule.symbol.is_some() {
                continue;
            }
            let Some(p) = rule.path.as_deref() else {
                continue;
            };
            if devmap_analyze::path_is_under(&file.file_path, p) {
                self.rules_matched[idx] = true;
                self.suppressed.push(SuppressedItem {
                    kind: SuppressionKind::Bloat,
                    file_path: file.file_path.clone(),
                    symbol_name: None,
                    signature: None,
                    reason: rule.reason.clone(),
                    source: SuppressionSource::Allowlist,
                    source_location: Some(rule.source_location.clone()),
                });
                return true;
            }
        }

        false
    }

    /// Collect all stale (unmatched) or expired suppressions for the given
    /// diagnostic kinds. Any expired rule is reported even if its kind is not
    /// in `audited_kinds` when `include_all_expired` is true.
    pub fn stale_suppressions(
        &self,
        audited_kinds: &[SuppressionKind],
        include_all_expired: bool,
    ) -> Vec<StaleSuppression> {
        let mut stale = Vec::new();

        for (idx, sup) in self.inline.iter().enumerate() {
            let expired = self.inline_expired[idx];
            let in_scope = audited_kinds.contains(&sup.kind);
            if expired && (in_scope || include_all_expired) {
                stale.push(StaleSuppression {
                    kind: sup.kind,
                    source: SuppressionSource::Inline,
                    stale_reason: StaleReason::Expired,
                    file_path: Some(sup.file_path.clone()),
                    symbol: sup
                        .symbol_name
                        .clone()
                        .or_else(|| sup.target_symbol.clone()),
                    signature: None,
                    reason: sup.reason.clone(),
                    expires: sup.expires.clone(),
                    source_location: Some(format!("{}:{}", sup.file_path, sup.line)),
                });
            } else if in_scope && !self.inline_matched[idx] {
                stale.push(StaleSuppression {
                    kind: sup.kind,
                    source: SuppressionSource::Inline,
                    stale_reason: StaleReason::Unmatched,
                    file_path: Some(sup.file_path.clone()),
                    symbol: sup
                        .symbol_name
                        .clone()
                        .or_else(|| sup.target_symbol.clone()),
                    signature: None,
                    reason: sup.reason.clone(),
                    expires: sup.expires.clone(),
                    source_location: Some(format!("{}:{}", sup.file_path, sup.line)),
                });
            }
        }

        for (idx, rule) in self.rules.iter().enumerate() {
            let expired = self.rules_expired[idx];
            let in_scope = audited_kinds.contains(&rule.kind);
            if expired && (in_scope || include_all_expired) {
                stale.push(StaleSuppression {
                    kind: rule.kind,
                    source: SuppressionSource::Allowlist,
                    stale_reason: StaleReason::Expired,
                    file_path: rule.path.clone(),
                    symbol: rule.symbol.clone(),
                    signature: rule.signature.map(|s| format!("#{:016x}", s)),
                    reason: rule.reason.clone(),
                    expires: rule.expires.clone(),
                    source_location: Some(rule.source_location.clone()),
                });
            } else if in_scope && !self.rules_matched[idx] {
                stale.push(StaleSuppression {
                    kind: rule.kind,
                    source: SuppressionSource::Allowlist,
                    stale_reason: StaleReason::Unmatched,
                    file_path: rule.path.clone(),
                    symbol: rule.symbol.clone(),
                    signature: rule.signature.map(|s| format!("#{:016x}", s)),
                    reason: rule.reason.clone(),
                    expires: rule.expires.clone(),
                    source_location: Some(rule.source_location.clone()),
                });
            }
        }

        stale.sort_by(|a, b| {
            (
                a.source,
                a.kind,
                a.stale_reason,
                a.file_path.as_deref(),
                a.source_location.as_deref(),
            )
                .cmp(&(
                    b.source,
                    b.kind,
                    b.stale_reason,
                    b.file_path.as_deref(),
                    b.source_location.as_deref(),
                ))
        });
        stale
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_toml_allowlist_and_validates_rules() {
        let toml = r##"
[[suppressions]]
kind = "dead"
path = "src/plugins/mod.rs"
symbol = "plugin_entry"
reason = "Loaded via dlopen"
expires = "2027-06-01"

[[suppressions]]
kind = "clone"
signature = "#0000000000001a2b"
reason = "Intentional protocol parser clone"

[[suppressions]]
kind = "bloat"
path = "src/dispatch.rs"
symbol = "dispatch_all"
reason = "Generated dispatch table"
"##;
        let cfg = AllowlistConfig::from_toml(toml, ".devmap/suppressions.toml").expect("parse");
        assert_eq!(cfg.rules.len(), 3);
        assert_eq!(cfg.rules[0].kind, SuppressionKind::Dead);
        assert_eq!(cfg.rules[0].path.as_deref(), Some("src/plugins/mod.rs"));
        assert_eq!(cfg.rules[1].signature, Some(0x1a2b));
        assert_eq!(cfg.rules[2].kind, SuppressionKind::Bloat);
    }

    #[test]
    fn rejects_path_traversal_and_missing_reason_in_toml() {
        let bad_traversal = r#"
[[suppressions]]
kind = "dead"
path = "../outside.rs"
reason = "nope"
"#;
        assert!(AllowlistConfig::from_toml(bad_traversal, "t").is_err());

        let empty_reason = r#"
[[suppressions]]
kind = "dead"
path = "src/a.rs"
reason = "   "
"#;
        assert!(AllowlistConfig::from_toml(empty_reason, "t").is_err());

        let bad_expires = r#"
[[suppressions]]
kind = "dead"
path = "src/a.rs"
reason = "ok"
expires = "2026-13-01"
"#;
        assert!(AllowlistConfig::from_toml(bad_expires, "t").is_err());
    }

    #[test]
    fn stale_audit_reports_unmatched_and_expired_rules() {
        let toml = r#"
[[suppressions]]
kind = "dead"
path = "src/a.rs"
symbol = "matched_fn"
reason = "kept"
expires = "2027-01-01"

[[suppressions]]
kind = "dead"
path = "src/a.rs"
symbol = "gone_fn"
reason = "refactored away"

[[suppressions]]
kind = "dead"
path = "src/a.rs"
symbol = "expired_fn"
reason = "temporary"
expires = "2025-01-01"
"#;
        let cfg = AllowlistConfig::from_toml(toml, ".devmap/suppressions.toml").expect("parse");
        let mut matcher = SuppressionMatcher::new_as_of(Vec::new(), cfg, "2026-06-01");

        let matched_row = DeadSymbolReport {
            symbol_name: "matched_fn".to_string(),
            file_path: "src/a.rs".to_string(),
            confidence: 0.9,
            is_exempt: false,
            exemption_reason: None,
            evidence: None,
        };
        let expired_row = DeadSymbolReport {
            symbol_name: "expired_fn".to_string(),
            file_path: "src/a.rs".to_string(),
            confidence: 0.9,
            is_exempt: false,
            exemption_reason: None,
            evidence: None,
        };
        assert!(matcher.check_dead(&matched_row));
        assert!(!matcher.check_dead(&expired_row));
        assert_eq!(matcher.suppressed_count(), 1);

        let stale = matcher.stale_suppressions(&[SuppressionKind::Dead], false);
        assert_eq!(stale.len(), 2);
        assert_eq!(stale[0].stale_reason, StaleReason::Unmatched);
        assert_eq!(stale[0].symbol.as_deref(), Some("gone_fn"));
        assert_eq!(stale[1].stale_reason, StaleReason::Expired);
        assert_eq!(stale[1].symbol.as_deref(), Some("expired_fn"));
    }
}
