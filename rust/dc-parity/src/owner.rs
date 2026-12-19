//! Compiled-in schema constants owned by DevCouncil and manifest verification.

use std::path::Path;

use serde::Serialize;
use serde_json::Value;

use crate::{Row, Verdict};

/// Every schema and format constant owned by DevCouncil, imported directly from
/// the workspace crates at compile time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OwnerSchemas {
    // Primary DevMap store constants
    pub store: i64,
    pub min_reader_store: i64,
    // DevMap format constants
    pub extract: i64,
    pub code_graph: i64,
    pub resolution_reuse_epoch: i64,
    pub lease: i64,
    pub host_contract: i64,
    pub csr_graph: i64,
    // dc-store constants
    pub dc_store: i64,
    pub workbench: i64,
    // dc-verify, dc-evidence, dc-grep primary constants
    pub dc_verify: i64,
    pub dc_evidence: i64,
    pub dc_grep: i64,
    // dc-grep cache constants
    pub dc_grep_cache: i64,
    pub dc_grep_lexical_store: i64,
    pub dc_grep_lexical_encoded: i64,
}

impl OwnerSchemas {
    /// Constructs the authoritative schema snapshot from compiled crate constants.
    pub fn compiled() -> Self {
        let extract = parse_decimal_str(devmap_extract::cache::EXTRACTION_SCHEMA_VERSION)
            .expect("EXTRACTION_SCHEMA_VERSION must be a base-10 integer string");
        let resolution_reuse_epoch =
            parse_decimal_str(devmap_resolve::resolver::RESOLUTION_REUSE_EPOCH)
                .expect("RESOLUTION_REUSE_EPOCH must be a base-10 integer string");

        Self {
            store: i64::from(devmap_store::schema::CURRENT_SCHEMA_VERSION),
            min_reader_store: i64::from(devmap_store::schema::MIN_READER_SCHEMA_VERSION),
            extract,
            code_graph: i64::from(devmap_query::code_graph::CODE_GRAPH_SCHEMA_VERSION),
            resolution_reuse_epoch,
            lease: i64::from(devmap_query::stacked::STACK_FORMAT_VERSION),
            host_contract: i64::from(devmap_query::contract::HOST_CONTRACT_VERSION),
            csr_graph: i64::from(devmap_store::csr::DC_GRAPH_VERSION),
            dc_store: i64::from(dc_store::SCHEMA_VERSION),
            workbench: dc_store::workbench::WORKBENCH_SCHEMA,
            dc_verify: i64::from(dc_verify::SCHEMA_VERSION),
            dc_evidence: i64::from(dc_evidence::SCHEMA_VERSION),
            dc_grep: i64::from(dc_grep::SCHEMA_VERSION),
            dc_grep_cache: i64::from(dc_grep::CACHE_SCHEMA),
            dc_grep_lexical_store: i64::from(dc_grep::LEXICAL_STORE_SCHEMA),
            dc_grep_lexical_encoded: i64::from(dc_grep::LEXICAL_ENCODED_SCHEMA),
        }
    }

    /// Formats the core five DevCouncil schema values for human-readable headers.
    pub fn summary_line(&self) -> String {
        format!(
            "devmap store {}, dc-store {}, workbench {}, devmap-extract {}, stack lease {}, dc-verify {}, dc-evidence {}, dc-grep {} (cache {})",
            self.store,
            self.dc_store,
            self.workbench,
            self.extract,
            self.lease,
            self.dc_verify,
            self.dc_evidence,
            self.dc_grep,
            self.dc_grep_cache,
        )
    }
}

fn parse_decimal_str(raw: &str) -> Option<i64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<i64>().ok()
}

fn json_int(val: &Value) -> Option<i64> {
    if let Some(n) = val.as_i64() {
        return (n > 0).then_some(n);
    }
    if let Some(s) = val.as_str() {
        return parse_decimal_str(s).filter(|&n| n > 0);
    }
    None
}

/// Verifies `protocols/schema-versions/v1.json` against every compiled-in constant.
pub fn verify_manifest(devcouncil_root: Option<&Path>, owner: &OwnerSchemas) -> Row {
    let reader = "DevCouncil protocols/schema-versions/v1.json".to_string();
    let Some(root) = devcouncil_root else {
        return Row {
            reader,
            verdict: Verdict::Absent,
            detail: "no DevCouncil checkout found".to_string(),
        };
    };
    let manifest_path = root
        .join("protocols")
        .join("schema-versions")
        .join("v1.json");
    if !manifest_path.exists() {
        return Row {
            reader,
            verdict: Verdict::Absent,
            detail: format!("{} not present", manifest_path.display()),
        };
    }
    let text = match std::fs::read_to_string(&manifest_path) {
        Ok(t) => t,
        Err(err) => {
            return Row {
                reader,
                verdict: Verdict::Unverifiable,
                detail: format!("{} is unreadable: {err}", manifest_path.display()),
            };
        }
    };
    let doc: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(err) => {
            return Row {
                reader,
                verdict: Verdict::Unverifiable,
                detail: format!("{} is invalid JSON: {err}", manifest_path.display()),
            };
        }
    };

    let checks: &[(&str, &str, &str, i64)] = &[
        (
            "devmap_store",
            "current_schema_version",
            "devmap store",
            owner.store,
        ),
        (
            "devmap_store",
            "min_reader_schema_version",
            "devmap min_reader",
            owner.min_reader_store,
        ),
        (
            "devmap_formats",
            "extraction_schema_version",
            "devmap-extract",
            owner.extract,
        ),
        (
            "devmap_formats",
            "code_graph_schema_version",
            "code_graph",
            owner.code_graph,
        ),
        (
            "devmap_formats",
            "resolution_reuse_epoch",
            "resolution_reuse_epoch",
            owner.resolution_reuse_epoch,
        ),
        (
            "devmap_formats",
            "stack_lease_format",
            "stack lease",
            owner.lease,
        ),
        (
            "devmap_formats",
            "host_contract_version",
            "host contract",
            owner.host_contract,
        ),
        (
            "devmap_formats",
            "csr_graph_version",
            "csr graph",
            owner.csr_graph,
        ),
        ("dc_store", "schema_version", "dc-store", owner.dc_store),
        ("dc_store", "workbench_schema", "workbench", owner.workbench),
        ("dc_verify", "schema_version", "dc-verify", owner.dc_verify),
        (
            "dc_evidence",
            "schema_version",
            "dc-evidence",
            owner.dc_evidence,
        ),
        ("dc_grep", "schema_version", "dc-grep", owner.dc_grep),
        (
            "dc_grep",
            "cache_schema",
            "dc-grep cache",
            owner.dc_grep_cache,
        ),
        (
            "dc_grep",
            "lexical_store_schema",
            "dc-grep lexical_store",
            owner.dc_grep_lexical_store,
        ),
        (
            "dc_grep",
            "lexical_encoded_schema",
            "dc-grep lexical_encoded",
            owner.dc_grep_lexical_encoded,
        ),
    ];

    let mut mismatches = Vec::new();
    let mut missing = Vec::new();
    let mut matched = Vec::new();

    for &(group, key, label, expected) in checks {
        match json_int(&doc[group][key]) {
            Some(actual) if actual == expected => matched.push(format!("{label} {actual}")),
            Some(actual) => mismatches.push(format!(
                "{group}.{key} is {actual}, DevCouncil compiles {expected}"
            )),
            None => missing.push(format!("{group}.{key}")),
        }
    }

    if !mismatches.is_empty() {
        let mut parts = mismatches;
        if !missing.is_empty() {
            parts.push(format!("missing {}", missing.join(", ")));
        }
        return Row {
            reader,
            verdict: Verdict::Stale,
            detail: parts.join("; "),
        };
    }

    if !missing.is_empty() {
        return Row {
            reader,
            verdict: Verdict::Unverifiable,
            detail: format!("does not report {}", missing.join(", ")),
        };
    }

    Row {
        reader,
        verdict: Verdict::Match,
        detail: format!(
            "all {} constants match ({})",
            checks.len(),
            matched.join(", ")
        ),
    }
}
