//! Canonical `devmap_status` response payload, degraded-reason helpers, and
//! output schema shared by `devmap-serve` and Waylode MCP.

use devmap_query::bounded_reason;
use devmap_store::{Store, StoreStatus, UNAVAILABLE_HEAD};
use serde_json::{json, Value};

/// Canonical keys emitted by `devmap_status`.
pub const STATUS_KEYS: &[&str] = &[
    "generation_id",
    "pending_count",
    "node_count",
    "edge_count",
    "is_fresh",
    "query_ready",
    "rebuild_required",
    "rebuild_reason",
    "schema_outdated",
    "schema_version",
    "expected_schema_version",
    "host_contract_version",
    "source_freshness",
    "source_freshness_verified",
    "analyzer_freshness",
    "degraded_reason",
    "head_sha",
    "search_index_damaged",
    "delta",
    "quarantined_count",
    "quarantined_paths",
    "coverage_gaps",
    "policy_rule_set",
    "policy_stamp_current",
    "budget_refused",
    "edge_resolution_source",
    "edge_confidence_mismatches",
    "resolution_rate",
    "artifacts",
];

/// Canonical JSON Schema for the `devmap_status` output payload.
pub fn status_output_schema() -> Value {
    devmap_query::contract::status_output_schema(
        json!({
            "node_count": {"type": "integer",
                "description": "Zero means the index is not built. That is a different fact \
            from 'the symbol does not exist', and every other tool's empty answer should be read through it."},
            "edge_count": {"type": "integer"},
            "quarantined_count": {"type": "integer",
                "description": "Files the indexer could not take. Their symbols are absent \
            from every answer without being reported as missing."},
            "coverage_gaps": {"type": "object",
                "description": "The paths behind `degraded_reason`'s three numbers — \
            `discovery_refused`, `parse_failed` and `pattern_recovered` — plus `call_blind`, \
            `import_blind` and `not_parsed`, which are not failures and do not degrade the index; \
            `over_limit` (source files skipped for exceeding the size limit, with `bytes` and \
            `limit`) and `partial_parse` (files whose tree holds ERROR/MISSING nodes, with the byte \
            ranges lost), which degrade it only where the file could hold calls: \
            each a capped listing with its own `total`, `shown` and `truncated`. A file named here \
            is absent from the graph or contributes no call edges, so an empty answer about it \
            means 'not examined'."},
            "resolution_rate": {"type": ["object", "null"],
                "description": "The same per-language attribution rate `devmap build` \
            prints, persisted on the generation. Includes `by_language`. Null when no generation \
            exists or the summary predates the field — unexplained is not zero."},
            "artifacts": {"type": "object",
                "description": "Currency of on-disk architectural artifacts (`repo_map.json`, \
            `code_graph.json`) relative to `generation_id`, read from `<db>.artifacts.json`. Includes \
            `current`, `written_from_generation`, `store_generation`, `lag_generations`, `reason`, \
            `outputs`, and `output_generations`."},
            "candidate_roots": {"type": "array",
                "description": "MCP roots that currently hold a DevMap store. Present so a \
            shared process can name every repository it could have answered from."},
            "ambiguous": {"type": "boolean",
                "description": "True when more than one repository has a store and this call \
            did not name repo_path. False when repo_path was provided — that path is authoritative."}
        }),
        &[
            "generation_id",
            "pending_count",
            "node_count",
            "edge_count",
            "quarantined_count",
            "coverage_gaps",
        ],
    )
}

/// Whether the store's index is fresh.
pub fn index_is_fresh(status: &StoreStatus) -> bool {
    status.is_fresh()
}

/// Freshness degraded reason reported directly by `StoreStatus`.
pub fn freshness_degraded_reason(status: &StoreStatus) -> Option<String> {
    status.freshness_reason()
}

/// Empty coverage-gaps listing used when no store can be opened.
pub fn empty_coverage_gaps_json() -> Value {
    let empty = || {
        json!({
            "total": 0,
            "shown": 0,
            "truncated": false,
            "paths": [],
        })
    };
    json!({
        "discovery_refused": empty(),
        "parse_failed": empty(),
        "pattern_recovered": empty(),
        "call_blind": empty(),
        "import_blind": empty(),
        "not_parsed": empty(),
        "partial_parse": empty(),
        "resolution_budget": empty(),
        "over_limit": empty(),
        "excluded_by_policy": empty(),
    })
}

/// Canonical coverage-gaps JSON object derived from `StoreStatus`.
pub fn coverage_gaps_json(status: &StoreStatus) -> Value {
    coverage_gaps_json_with_summary(status, false)
}

/// Like [`coverage_gaps_json`], but when `summary` is true omits per-file
/// `paths` lists while preserving `total`, `shown: 0`, and `truncated`.
///
/// Serialized from the typed [`devmap_store::CoverageGapSummary`], the one
/// owner of the ten-category shape.
pub fn coverage_gaps_json_with_summary(status: &StoreStatus, summary: bool) -> Value {
    let gaps = devmap_store::CoverageGapSummary::from_store_status(status);
    let gaps = if summary { gaps.counts_only() } else { gaps };
    serde_json::to_value(gaps).expect("CoverageGapSummary serialization is infallible")
}

/// Canonical source-delta JSON object derived from `SourceTreeDelta`.
pub fn source_delta_json(delta: &devmap_store::SourceTreeDelta) -> Value {
    json!({
        "added": delta.added,
        "changed": delta.changed,
        "removed": delta.removed,
        "skipped_over_limit": delta.over_limit,
        "sample_paths": delta.sample_paths,
    })
}

fn kind_clause(kind: &str, reason: &str) -> String {
    if reason.is_empty() {
        kind.to_owned()
    } else {
        format!("{kind}: {}", bounded_reason(reason))
    }
}

/// Analysis degraded clause from the latest generation's `AnalysisStatus`.
pub fn analysis_degraded_clause(store: &Store) -> anyhow::Result<Option<String>> {
    Ok(match store.latest_analysis_status()? {
        Some(devmap_analyze::model::AnalysisStatus::Ok) | None => None,
        Some(devmap_analyze::model::AnalysisStatus::Partial { reason }) => {
            Some(kind_clause("partial", &reason))
        }
        Some(devmap_analyze::model::AnalysisStatus::Timeout { reason }) => {
            Some(kind_clause("timeout", &reason))
        }
    })
}

/// Parse-budget refusal clause for `degraded_reason`.
pub fn budget_degraded_clause(sample: Option<&devmap_store::CoverageGapSample>) -> Option<String> {
    sample.filter(|sample| sample.total > 0).map(|sample| {
        format!(
            "budget-degraded: {} file(s) refused for the parse budget after the serial \
             retry (load-dependent, not a grammar fault; rebuild when the machine is idle)",
            sample.total
        )
    })
}

fn resolver_degraded_clause(
    stamp: &Result<devmap_store::ResolverStamp, String>,
    freshness: Option<&str>,
) -> Option<String> {
    let stamp = match stamp {
        Ok(devmap_store::ResolverStamp::Current) => return None,
        Ok(stamp) => *stamp,
        Err(error) => {
            return Some(bounded_reason(&format!(
                "resolver epoch unverified: {error}"
            )));
        }
    };
    let reason = stamp.reason();
    freshness
        .is_none_or(|text| !text.contains(reason))
        .then(|| reason.to_string())
}

pub const HEAD_READ_CAP: u64 = 4096;
pub const GITFILE_READ_CAP: u64 = 8192;

fn path_from_bytes(bytes: &[u8]) -> std::path::PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        std::path::PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        std::path::PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

fn git_dir_of(root: &std::path::Path) -> Option<std::path::PathBuf> {
    root.ancestors().find_map(|dir| {
        let dot_git = dir.join(".git");
        match std::fs::symlink_metadata(&dot_git) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Err(_) => return Some(dot_git),
            Ok(_) => {}
        }
        let Ok(kind) = std::fs::metadata(&dot_git) else {
            return Some(dot_git);
        };
        if kind.is_dir() {
            return Some(dot_git);
        }
        let Some(pointer) = devmap_query::stat_memo::read_bounded_bytes(&dot_git, GITFILE_READ_CAP)
        else {
            return Some(dot_git);
        };
        let target = pointer
            .trim_ascii()
            .strip_prefix(b"gitdir:")
            .map(<[u8]>::trim_ascii)
            .filter(|target| !target.is_empty());
        Some(target.map_or(dot_git, |target| dir.join(path_from_bytes(target))))
    })
}

fn git_head_file_is_broken(git_dir: &std::path::Path) -> bool {
    let Some(head) =
        devmap_query::stat_memo::read_bounded_bytes(&git_dir.join("HEAD"), HEAD_READ_CAP)
    else {
        return true;
    };
    let head = head.trim_ascii();
    let names_a_branch = head
        .strip_prefix(b"ref:")
        .is_some_and(|name| !name.trim_ascii().is_empty());
    let names_an_object = matches!(head.len(), 40 | 64) && head.iter().all(u8::is_ascii_hexdigit);
    !(names_a_branch || names_an_object)
}

/// Degraded clause when `head_sha` is `UNAVAILABLE_HEAD` inside a git working
/// tree whose `HEAD` file is missing or malformed.
pub fn head_degraded_clause(status: &StoreStatus) -> Option<String> {
    if status.head_sha.as_deref() != Some(UNAVAILABLE_HEAD) {
        return None;
    }
    let root = status.repo_root.as_deref()?;
    let broken = git_dir_of(std::path::Path::new(root))
        .is_some_and(|git_dir| git_head_file_is_broken(&git_dir));
    broken.then(|| {
        format!(
            "git HEAD is unreadable here, so this generation was stamped (head_sha \
             \"{UNAVAILABLE_HEAD}\") and the commit it was built from is unknown; the graph is \
             intact; once HEAD is repaired, run `devmap build` to restamp it"
        )
    })
}

/// Every store-level reason the index is degraded, joined in canonical order.
pub fn store_degraded_reason(
    store: &Store,
    status: &StoreStatus,
    budget_refused: Option<&devmap_store::CoverageGapSample>,
) -> anyhow::Result<Option<String>> {
    let freshness = freshness_degraded_reason(status);
    let resolver = resolver_degraded_clause(&status.resolver_stamp, freshness.as_deref());
    Ok(devmap_analyze::combine_reasons(
        devmap_analyze::combine_reasons(
            devmap_analyze::combine_reasons(
                devmap_analyze::combine_reasons(
                    freshness.map(|reason| bounded_reason(&reason)),
                    analysis_degraded_clause(store)?,
                ),
                budget_degraded_clause(budget_refused),
            ),
            resolver,
        ),
        head_degraded_clause(status),
    ))
}

/// Builds the canonical `devmap_status` payload from `Store` and
/// `StoreStatus`, allowing the caller to supply transport- or worktree-specific
/// `is_fresh`, `degraded_reason`, `summary`, `budget_refused`, `schema_outdated`,
/// and `rebuild_reason` values.
#[allow(clippy::too_many_arguments)]
pub fn build_status_payload(
    store: &Store,
    status: &StoreStatus,
    is_fresh: bool,
    degraded_reason: Option<String>,
    summary: bool,
    budget_refused: Option<&devmap_store::CoverageGapSample>,
    schema_outdated: bool,
    rebuild_reason: Option<&str>,
) -> anyhow::Result<Value> {
    let budget_refused_json = budget_refused.map(|sample| {
        if summary {
            json!({
                "total": sample.total,
                "shown": 0,
                "truncated": sample.total > 0,
                "paths": [],
            })
        } else {
            json!({
                "total": sample.total,
                "shown": sample.shown.len(),
                "truncated": sample.truncated(),
                "paths": sample.shown.iter().map(|row| json!({
                    "path": row.path,
                    "reason": row.reason,
                })).collect::<Vec<_>>(),
            })
        }
    });
    let search_index_damaged = store.search_index_damage()?.is_some();
    let rebuild_required = rebuild_reason.is_some();
    let query_ready = status.latest_generation.is_some() && !search_index_damaged;
    let source_freshness = devmap_query::contract::status_source_freshness(
        status.source_freshness,
        status.latest_generation,
        degraded_reason.clone(),
    );
    Ok(json!({
        "generation_id": status.latest_generation,
        "pending_count": status.pending_count,
        "node_count": status.node_count,
        "edge_count": status.edge_count,
        "is_fresh": is_fresh,
        "query_ready": query_ready,
        "rebuild_required": rebuild_required,
        "rebuild_reason": rebuild_reason,
        "schema_outdated": schema_outdated,
        "schema_version": devmap_store::CURRENT_SCHEMA_VERSION,
        "expected_schema_version": devmap_store::CURRENT_SCHEMA_VERSION,
        "host_contract_version": devmap_query::contract::HOST_CONTRACT_VERSION,
        "source_freshness": source_freshness,
        "source_freshness_verified": status.source_freshness,
        "analyzer_freshness": status.analyzer_freshness,
        "degraded_reason": degraded_reason,
        "head_sha": status.head_sha,
        "search_index_damaged": search_index_damaged,
        "delta": status.source_delta.as_ref().map(source_delta_json),
        "quarantined_count": status.quarantined_count,
        "quarantined_paths": status.quarantined_paths,
        "coverage_gaps": coverage_gaps_json_with_summary(status, summary),
        "policy_rule_set": status.policy_rule_set,
        "policy_stamp_current": status.policy_stamp_current,
        "budget_refused": budget_refused_json,
        "edge_resolution_source": store
            .latest_edge_resolution_source()?
            .map(|source| source.label()),
        "edge_confidence_mismatches": store.edge_confidence_mismatches()?,
        "resolution_rate": store.latest_resolution_rate()?,
        "artifacts": devmap_query::ArtifactCurrency::of(
            store
                .path()
                .and_then(|db| {
                    devmap_query::ArtifactStamp::read(&devmap_query::artifact_stamp_path(db))
                })
                .as_ref(),
            status.latest_generation,
        ),
    }))
}

/// Builds a canonical `devmap_status` payload when the store cannot
/// be opened or no repository could be resolved.
pub fn unavailable_status_payload(reason: impl Into<String>) -> Value {
    let reason = reason.into();
    let source_freshness =
        devmap_query::contract::status_source_freshness(None, None, Some(reason.clone()));
    json!({
        "generation_id": Value::Null,
        "pending_count": 0,
        "node_count": 0,
        "edge_count": 0,
        "is_fresh": false,
        "query_ready": false,
        "rebuild_required": false,
        "rebuild_reason": Value::Null,
        "schema_outdated": false,
        "schema_version": Value::Null,
        "expected_schema_version": devmap_store::CURRENT_SCHEMA_VERSION,
        "host_contract_version": devmap_query::contract::HOST_CONTRACT_VERSION,
        "source_freshness": source_freshness,
        "source_freshness_verified": Value::Null,
        "analyzer_freshness": Value::Null,
        "degraded_reason": reason,
        "head_sha": Value::Null,
        "search_index_damaged": false,
        "delta": Value::Null,
        "quarantined_count": 0,
        "quarantined_paths": [],
        "coverage_gaps": empty_coverage_gaps_json(),
        "policy_rule_set": Value::Null,
        "policy_stamp_current": Value::Null,
        "budget_refused": Value::Null,
        "edge_resolution_source": Value::Null,
        "edge_confidence_mismatches": Value::Null,
        "resolution_rate": Value::Null,
        "artifacts": devmap_query::ArtifactCurrency::of(None, None),
    })
}
