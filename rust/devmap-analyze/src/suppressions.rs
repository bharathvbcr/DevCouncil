//! The suppression allowlist (`.devmap/suppressions.toml`) and the records a
//! query reports when it was asked to apply suppressions: what it hid, and
//! which rules are stale.
//!
//! The TOML is parsed here, beside `arch::BoundaryConfig`, because this crate
//! already links a TOML parser and `devmap-query` does not.

use std::path::Path;

use devmap_extract::model::SuppressionKind;
use serde::{Deserialize, Serialize};

/// Where a suppression was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuppressionSource {
    /// A directive comment in the source file.
    Inline,
    /// A rule in the TOML allowlist.
    Allowlist,
}

/// One finding a suppression hid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuppressedItem {
    pub kind: SuppressionKind,
    pub file_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol_name: Option<String>,
    /// The clone group's signature, as `#` and sixteen hex digits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    pub reason: String,
    pub source: SuppressionSource,
    /// `path:line` of the directive, or `file#n` of the allowlist rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_location: Option<String>,
}

/// Why an audit lists a suppression.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StaleReason {
    /// It matched no finding in a scan that covered every finding it could
    /// have matched.
    Unmatched,
    /// Its `expires` date has passed, so it no longer suppresses anything.
    Expired,
}

/// One directive or allowlist rule an audit found stale.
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

/// One validated allowlist rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowlistRule {
    pub kind: SuppressionKind,
    /// A repository-relative file or directory.
    pub path: Option<String>,
    pub symbol: Option<String>,
    /// A clone group's signature. Only on a `clone` rule.
    pub signature: Option<u64>,
    pub reason: String,
    pub expires: Option<String>,
    /// `<file>#<n>`, counting rules from one.
    pub source_location: String,
}

/// A parsed and validated allowlist.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AllowlistConfig {
    /// The repository-relative path it was read from, or `None` when no
    /// allowlist file exists.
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

/// A clone signature as the reports print it (`#` and hex), as `0x` hex, or
/// as the decimal number the JSON carries.
fn parse_signature(raw: &RawSignature) -> Result<u64, String> {
    let text = match raw {
        RawSignature::Int(value) => return Ok(*value),
        RawSignature::Str(text) => text.trim(),
    };
    let hex = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .or_else(|| text.strip_prefix('#'));
    let parsed = match hex {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => text.parse::<u64>(),
    };
    parsed.map_err(|error| {
        format!(
            "invalid clone signature '{text}': {error}; write it as the report prints it \
             (`#` and hex digits), as `0x` hex, or as a decimal number"
        )
    })
}

/// Normalize a rule's repository-relative path. An empty path, an absolute
/// one and one with a `..` component are refused: a rule names something
/// inside the repository.
pub fn validate_rule_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("a rule's path must not be empty".to_string());
    }
    let normalized = trimmed.replace('\\', "/");
    if normalized.starts_with('/')
        || Path::new(trimmed).is_absolute()
        || normalized.as_bytes().get(1) == Some(&b':')
    {
        return Err(format!(
            "rule path '{raw}' must be repository-relative, not absolute"
        ));
    }
    let mut segments = Vec::new();
    for segment in normalized.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                return Err(format!("rule path '{raw}' must not contain '..'"));
            }
            other => segments.push(other),
        }
    }
    if segments.is_empty() {
        return Err(format!(
            "rule path '{raw}' must name a file or directory inside the repository"
        ));
    }
    Ok(segments.join("/"))
}

impl AllowlistConfig {
    /// Parse and validate an allowlist document. `source_label` is the path
    /// it was read from; every error and every rule's location carries it.
    ///
    /// One bad rule refuses the file. A rule that was silently dropped would
    /// leave its finding visible with nothing saying why, and one that was
    /// silently widened (a blank `symbol` read as "every symbol") would hide
    /// findings nobody waived.
    pub fn from_toml(toml_text: &str, source_label: &str) -> anyhow::Result<Self> {
        let parsed: RawAllowlistFile = toml::from_str(toml_text).map_err(|error| {
            anyhow::anyhow!("invalid suppressions TOML in {source_label}: {error}")
        })?;
        let mut rules = Vec::with_capacity(parsed.suppressions.len());
        for (index, raw) in parsed.suppressions.into_iter().enumerate() {
            let location = format!("{source_label}#{}", index + 1);
            let fail = |message: String| anyhow::anyhow!("{location}: {message}");
            if raw.reason.trim().is_empty() {
                return Err(fail("a rule requires a non-empty 'reason'".to_string()));
            }
            let path = raw
                .path
                .as_deref()
                .map(validate_rule_path)
                .transpose()
                .map_err(&fail)?;
            let symbol = match raw.symbol.as_deref().map(str::trim) {
                Some("") => {
                    return Err(fail(
                        "'symbol' must not be empty when it is given".to_string(),
                    ));
                }
                other => other.map(str::to_string),
            };
            if raw.signature.is_some() && raw.kind != SuppressionKind::Clone {
                return Err(fail(
                    "'signature' is only valid when kind = \"clone\"".to_string(),
                ));
            }
            let signature = raw
                .signature
                .as_ref()
                .map(parse_signature)
                .transpose()
                .map_err(&fail)?;
            if path.is_none() && symbol.is_none() && signature.is_none() {
                return Err(fail(
                    "a rule must give at least one of 'path', 'symbol' or 'signature'".to_string(),
                ));
            }
            if raw.kind == SuppressionKind::Unwired && (path.is_none() || symbol.is_some()) {
                return Err(fail(
                    "an unwired rule is about a file: give 'path' and no 'symbol'".to_string(),
                ));
            }
            if let Some(expires) = raw.expires.as_deref() {
                if !devmap_extract::wiring::is_valid_iso_date(expires) {
                    return Err(fail(format!(
                        "invalid expires date '{expires}'; expected YYYY-MM-DD"
                    )));
                }
            }
            rules.push(AllowlistRule {
                kind: raw.kind,
                path,
                symbol,
                signature,
                reason: raw.reason.trim().to_string(),
                expires: raw.expires,
                source_location: location,
            });
        }
        Ok(Self {
            source_path: Some(source_label.to_string()),
            rules,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_valid_allowlist_parses_into_rules() {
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
kind = "clone"
signature = 6699
reason = "The same group, as the JSON prints it"

[[suppressions]]
kind = "bloat"
path = "./src//dispatch.rs"
symbol = "dispatch_all"
reason = "  Generated dispatch table  "
"##;
        let cfg = AllowlistConfig::from_toml(toml, ".devmap/suppressions.toml").expect("parse");
        assert_eq!(
            cfg.source_path.as_deref(),
            Some(".devmap/suppressions.toml")
        );
        assert_eq!(cfg.rules.len(), 4);
        assert_eq!(cfg.rules[0].kind, SuppressionKind::Dead);
        assert_eq!(cfg.rules[0].path.as_deref(), Some("src/plugins/mod.rs"));
        assert_eq!(cfg.rules[0].expires.as_deref(), Some("2027-06-01"));
        assert_eq!(cfg.rules[1].signature, Some(0x1a2b));
        assert_eq!(cfg.rules[2].signature, Some(6699));
        assert_eq!(cfg.rules[3].path.as_deref(), Some("src/dispatch.rs"));
        assert_eq!(cfg.rules[3].reason, "Generated dispatch table");
        assert_eq!(cfg.rules[3].source_location, ".devmap/suppressions.toml#4");
    }

    #[test]
    fn an_empty_document_is_an_empty_allowlist() {
        let cfg = AllowlistConfig::from_toml("", "t").expect("parse");
        assert!(cfg.rules.is_empty());
    }

    #[test]
    fn one_bad_rule_refuses_the_file_and_names_the_rule() {
        let rule = |body: &str| {
            format!(
                "[[suppressions]]\nkind = \"dead\"\npath = \"src/ok.rs\"\nreason = \"fine\"\n\n\
                 [[suppressions]]\n{body}\n"
            )
        };
        for (body, expected) in [
            (
                "kind = \"dead\"\npath = \"../outside.rs\"\nreason = \"x\"",
                "'..'",
            ),
            (
                "kind = \"dead\"\npath = \"/etc/passwd\"\nreason = \"x\"",
                "repository-relative",
            ),
            (
                "kind = \"dead\"\npath = \"src/a.rs\"\nreason = \"   \"",
                "non-empty 'reason'",
            ),
            (
                "kind = \"dead\"\npath = \"src/a.rs\"\nreason = \"x\"\nexpires = \"2026-13-01\"",
                "invalid expires date",
            ),
            (
                "kind = \"dead\"\npath = \"src/a.rs\"\nreason = \"x\"\nexpires = \"2099-+1-01\"",
                "invalid expires date",
            ),
            (
                "kind = \"dead\"\npath = \"src/a.rs\"\nsymbol = \"   \"\nreason = \"x\"",
                "'symbol' must not be empty",
            ),
            (
                "kind = \"dead\"\nsignature = \"#1a2b\"\nreason = \"x\"",
                "only valid when kind = \"clone\"",
            ),
            (
                "kind = \"clone\"\nsignature = \"not-hex\"\nreason = \"x\"",
                "invalid clone signature",
            ),
            ("kind = \"dead\"\nreason = \"x\"", "at least one of"),
            (
                "kind = \"unwired\"\nsymbol = \"f\"\nreason = \"x\"",
                "an unwired rule is about a file",
            ),
            (
                "kind = \"dead\"\npath = \"src/a.rs\"\nreason = \"x\"\nexpire = \"2027-01-01\"",
                "unknown field",
            ),
            (
                "kind = \"smell\"\npath = \"src/a.rs\"\nreason = \"x\"",
                "unknown variant",
            ),
        ] {
            let error = AllowlistConfig::from_toml(&rule(body), "allow.toml")
                .expect_err(body)
                .to_string();
            assert!(error.contains(expected), "{body}: {error}");
            assert!(error.contains("allow.toml"), "{body}: {error}");
        }
    }
}
