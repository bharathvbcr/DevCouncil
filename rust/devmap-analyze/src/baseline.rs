//! Committed repository diagnostic baseline and suppression audit types.
//!
//! A baseline file (default `.devmap/baseline.json`) records accepted legacy
//! findings keyed by stable identities:
//! - Dead symbols: canonical `file_path::symbol_name` from `dead_symbol_identity`.
//! - Clone groups: `(CloneKind, CloneGroup.signature)`.
//!
//! Both `devmap dead --write-baseline` and `devmap clones --write-baseline`
//! write deterministic sorted JSON and preserve the other section when updating
//! an existing baseline file.

use crate::clones::CloneKind;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;

/// Default repository-relative path for the committed diagnostic baseline.
pub const DEFAULT_BASELINE_PATH: &str = ".devmap/baseline.json";

/// Current JSON schema version for `.devmap/baseline.json`.
pub const BASELINE_SCHEMA_VERSION: u32 = 1;

/// One baselined clone group, keyed by kind and build-stable body signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct BaselineCloneEntry {
    pub kind: CloneKind,
    pub signature: u64,
}

/// Deterministic repository diagnostic baseline for `dead` and `clones`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Baseline {
    #[serde(default = "default_version")]
    pub version: u32,
    /// Canonical dead-symbol identities (`file_path::symbol_name`).
    #[serde(default)]
    pub dead_symbols: BTreeSet<String>,
    /// Clone group identities (`kind` + `signature`).
    #[serde(default)]
    pub clones: BTreeSet<BaselineCloneEntry>,
}

fn default_version() -> u32 {
    BASELINE_SCHEMA_VERSION
}

impl Default for Baseline {
    fn default() -> Self {
        Self {
            version: BASELINE_SCHEMA_VERSION,
            dead_symbols: BTreeSet::new(),
            clones: BTreeSet::new(),
        }
    }
}

impl Baseline {
    /// Parse a baseline JSON document, rejecting unknown schema versions.
    pub fn from_json_str(input: &str) -> Result<Self, String> {
        let parsed: Self =
            serde_json::from_str(input).map_err(|err| format!("invalid baseline JSON: {err}"))?;
        if parsed.version != BASELINE_SCHEMA_VERSION {
            return Err(format!(
                "unsupported baseline version {} (expected {})",
                parsed.version, BASELINE_SCHEMA_VERSION
            ));
        }
        Ok(parsed)
    }

    /// Load a baseline file from disk.
    pub fn load_from_path(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|err| format!("failed to read baseline {}: {err}", path.display()))?;
        Self::from_json_str(&text)
    }

    /// Serialize deterministically with pretty-printed JSON and trailing newline.
    pub fn to_pretty_json(&self) -> Result<String, String> {
        let mut json = serde_json::to_string_pretty(self)
            .map_err(|err| format!("failed to serialize baseline: {err}"))?;
        json.push('\n');
        Ok(json)
    }

    /// Write this baseline to `path`, creating parent directories as needed.
    pub fn write_to_path(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|err| {
                    format!(
                        "failed to create baseline directory {}: {err}",
                        parent.display()
                    )
                })?;
            }
        }
        let json = self.to_pretty_json()?;
        std::fs::write(path, json)
            .map_err(|err| format!("failed to write baseline {}: {err}", path.display()))
    }

    /// Update the `dead_symbols` section of `path`, preserving any existing
    /// `clones` section if the file already exists.
    pub fn write_dead_section(path: &Path, dead_symbols: BTreeSet<String>) -> Result<Self, String> {
        let mut baseline = if path.exists() {
            Self::load_from_path(path)?
        } else {
            Self::default()
        };
        baseline.version = BASELINE_SCHEMA_VERSION;
        baseline.dead_symbols = dead_symbols;
        baseline.write_to_path(path)?;
        Ok(baseline)
    }

    /// Update the `clones` section of `path`, preserving any existing
    /// `dead_symbols` section if the file already exists.
    pub fn write_clones_section(
        path: &Path,
        clones: BTreeSet<BaselineCloneEntry>,
    ) -> Result<Self, String> {
        let mut baseline = if path.exists() {
            Self::load_from_path(path)?
        } else {
            Self::default()
        };
        baseline.version = BASELINE_SCHEMA_VERSION;
        baseline.clones = clones;
        baseline.write_to_path(path)?;
        Ok(baseline)
    }
}

/// One advisory audit diagnostic about a suppression directive or baseline entry.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SuppressionDiagnostic {
    /// Machine category: `"missing_reason"`, `"stale_directive"`,
    /// `"stale_baseline"`, or `"deprecated_file_exemption"`.
    pub kind: String,
    /// Directive or source marker (e.g. `"devmap:allow-dead"`,
    /// `"devmap:allow-clone"`, `"devcouncil: allow-unwired"`, `"baseline"`).
    pub directive: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub message: String,
}

/// A dead-symbol finding suppressed by an inline directive or baseline entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuppressedDeadSymbol {
    pub symbol_name: String,
    pub file_path: String,
    /// `"inline"` or `"baseline"`.
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// A clone member or group suppressed by an inline directive or baseline entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuppressedClone {
    /// `"exact"`, `"structural"`, or `"inline_member"`.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol_name: Option<String>,
    /// `"inline"` or `"baseline"`.
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Transparent disclosure of inline and baseline suppressions and audit items.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuppressionSummary {
    /// Findings suppressed by symbol-scoped inline directives.
    pub inline_suppressed: usize,
    /// Findings suppressed by a loaded baseline file.
    pub baseline_suppressed: usize,
    /// Stale directives, missing-reason directives, stale baseline entries,
    /// and deprecated file-wide `devcouncil: allow-unwired` exemptions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<SuppressionDiagnostic>,
    /// Populated only when `include_suppressed` is requested on `dead`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suppressed_dead: Vec<SuppressedDeadSymbol>,
    /// Populated only when `include_suppressed` is requested on `clones`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suppressed_clones: Vec<SuppressedClone>,
}

impl SuppressionSummary {
    pub fn is_empty(&self) -> bool {
        self.inline_suppressed == 0
            && self.baseline_suppressed == 0
            && self.diagnostics.is_empty()
            && self.suppressed_dead.is_empty()
            && self.suppressed_clones.is_empty()
    }
}
