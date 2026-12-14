//! Deterministic JSON Schema export for the `dcgrep` JSON-on-stdio wire protocol.
//!
//! Covers all five commands (`health`, `search`, `files`, `index`, `rank`) and
//! the error envelope. Both DevCouncil's Go client (`backend/go_orchestrator/dc/dcgrep`)
//! and Waylode's Rust adapter (`src-tauri/src/engine/dcgrep.rs`) generate their
//! wire types from the checked-in output at `backend/contracts/dcgrep.schema.json`.

use std::collections::BTreeMap;

use schemars::{JsonSchema, schema_for};
use serde_json::{Map, Value};

use crate::{
    ErrorResponse, HealthResponse, IndexRequest, IndexResponse, ListRequest, ListResponse,
    RankedRequest, RankedResponse, Request, Response, SCHEMA_VERSION,
};

/// Top-level schema bundle covering every `dcgrep` command's request and response shapes.
#[derive(JsonSchema)]
#[schemars(title = "dcgrep Wire Protocol")]
pub struct WireProtocol {
    /// Output of `dcgrep health`.
    pub health_response: HealthResponse,
    /// Stdin input to `dcgrep search`.
    pub search_request: Request,
    /// Stdout output of `dcgrep search` on success.
    pub search_response: Response,
    /// Stdin input to `dcgrep files`.
    pub files_request: ListRequest,
    /// Stdout output of `dcgrep files` on success.
    pub files_response: ListResponse,
    /// Stdin input to `dcgrep index`.
    pub index_request: IndexRequest,
    /// Stdout output of `dcgrep index` on success.
    pub index_response: IndexResponse,
    /// Stdin input to `dcgrep rank`.
    pub rank_request: RankedRequest,
    /// Stdout output of `dcgrep rank` on success.
    pub rank_response: RankedResponse,
    /// Stdout output of any command on failure (exit code 2).
    pub error_response: ErrorResponse,
}

/// Recursively canonicalize every JSON object's keys in lexicographical order so
/// schema serialization is byte-for-byte identical across platforms and runs.
fn canonicalize(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<String, Value> =
                map.into_iter().map(|(k, v)| (k, canonicalize(v))).collect();
            let mut out = Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(canonicalize).collect()),
        other => other,
    }
}

/// Renders the canonical JSON Schema for the `dcgrep` wire protocol.
///
/// Output is pretty-printed JSON with sorted keys and a single trailing `\n`
/// (LF on every platform).
pub fn wire_schema_json() -> String {
    let schema = schema_for!(WireProtocol);
    let mut value = serde_json::to_value(&schema).expect("schema serializes to JSON");
    if let Some(obj) = value.as_object_mut() {
        obj.insert(
            "x-dcgrep-schema-version".to_string(),
            Value::from(SCHEMA_VERSION),
        );
    }
    let canonical = canonicalize(value);
    let mut rendered =
        serde_json::to_string_pretty(&canonical).expect("canonical schema formats as JSON");
    rendered.push('\n');
    rendered
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn canonical_schema_path() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("backend")
            .join("contracts")
            .join("dcgrep.schema.json")
    }

    #[test]
    fn canonical_wire_schema_is_fresh() {
        let generated = wire_schema_json();
        let path = canonical_schema_path();

        if std::env::var_os("UPDATE_DCGREP_SCHEMA").is_some() {
            std::fs::write(&path, &generated).expect("write canonical dcgrep.schema.json");
        }

        let checked_in = std::fs::read_to_string(&path).unwrap_or_else(|err| {
            panic!(
                "failed to read {}: {err}\n\
                 Regenerate with: UPDATE_DCGREP_SCHEMA=1 cargo test -p dc-grep canonical_wire_schema_is_fresh",
                path.display()
            )
        });

        let normalized = checked_in.replace("\r\n", "\n");
        assert_eq!(
            normalized,
            generated,
            "{} is stale relative to rust/dc-grep wire types.\n\
             Regenerate with: UPDATE_DCGREP_SCHEMA=1 cargo test -p dc-grep canonical_wire_schema_is_fresh",
            path.display()
        );
    }

    #[test]
    fn wire_schema_covers_all_five_commands_and_schema_version() {
        let raw = wire_schema_json();
        let doc: Value = serde_json::from_str(&raw).expect("valid JSON");

        let props = doc["properties"]
            .as_object()
            .expect("top-level properties object");
        for key in [
            "health_response",
            "search_request",
            "search_response",
            "files_request",
            "files_response",
            "index_request",
            "index_response",
            "rank_request",
            "rank_response",
            "error_response",
        ] {
            assert!(props.contains_key(key), "missing command schema: {key}");
        }

        let defs = doc["$defs"].as_object().expect("$defs object");
        for resp in [
            "HealthResponse",
            "Response",
            "ListResponse",
            "IndexResponse",
            "RankedResponse",
        ] {
            let def = defs
                .get(resp)
                .unwrap_or_else(|| panic!("missing $defs.{resp}"));
            assert!(
                def["properties"].get("schema_version").is_some(),
                "$defs.{resp} must declare schema_version"
            );
        }
    }

    #[derive(JsonSchema)]
    #[allow(dead_code)]
    struct VersionResponse {
        ok: bool,
        id: String,
        component: String,
        version: String,
        schema_version: u32,
        cache_schema: u32,
    }

    /// Canonical Draft 2020-12 schema root covering every `dcgrep` stdio
    /// command request and response envelope.
    #[derive(JsonSchema)]
    #[allow(dead_code)]
    struct DcgrepStdioV1Contract {
        health: HealthResponse,
        version: VersionResponse,
        search_request: Request,
        search_response: Response,
        files_request: ListRequest,
        files_response: ListResponse,
        index_request: IndexRequest,
        index_response: IndexResponse,
        rank_request: RankedRequest,
        rank_response: RankedResponse,
        error_envelope: ErrorResponse,
    }

    fn strip_optional_required(value: &mut Value) {
        let optional_by_def: &[(&str, &[&str])] = &[
            (
                "IndexResponse",
                &[
                    "lexical_unindexed_by_class",
                    "lexical_model",
                    "lexical_unmatched",
                ],
            ),
            ("RankedHit", &["stale"]),
            ("RankedResponse", &["truncated", "limit", "terms_dropped"]),
            ("Hit", &["line_truncated"]),
            ("Response", &["truncated", "limit", "files_pruned"]),
            ("ListResponse", &["truncated", "limit"]),
        ];
        if let Some(defs) = value.get_mut("$defs").and_then(|v| v.as_object_mut()) {
            for (def_name, optional_fields) in optional_by_def {
                if let Some(req) = defs
                    .get_mut(*def_name)
                    .and_then(|d| d.get_mut("required"))
                    .and_then(|r| r.as_array_mut())
                {
                    req.retain(|item| {
                        item.as_str()
                            .map(|name| !optional_fields.contains(&name))
                            .unwrap_or(true)
                    });
                }
            }
        }
    }

    fn render_stdio_v1_schema() -> String {
        let generator = schemars::generate::SchemaSettings::draft2020_12().into_generator();
        let mut value =
            serde_json::to_value(generator.into_root_schema_for::<DcgrepStdioV1Contract>())
                .expect("schema serializes to JSON Value");
        strip_optional_required(&mut value);
        if let Some(obj) = value.as_object_mut() {
            obj.insert(
                "$id".to_string(),
                Value::String(
                    "https://devcouncil.local/protocols/dcgrep/stdio.v1.schema.json".to_string(),
                ),
            );
            obj.insert(
                "$comment".to_string(),
                Value::String(
                    "Generated from Rust wire types in rust/dc-grep by stdio_schema_matches_rust_types; regenerate with DC_UPDATE_SCHEMA=1. Additive-only within v1."
                        .to_string(),
                ),
            );
            obj.insert(
                "title".to_string(),
                Value::String("DevCouncil dcgrep stdio v1 contract".to_string()),
            );
        }
        let sorted = canonicalize(value);
        format!(
            "{}\n",
            serde_json::to_string_pretty(&sorted).expect("schema formats cleanly")
        )
    }

    #[test]
    fn stdio_schema_matches_rust_types() {
        let generated = render_stdio_v1_schema();
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..");
        let targets = [
            root.join("protocols/dcgrep/stdio.v1.schema.json"),
            root.join("backend/contracts/dcgrep.stdio.v1.schema.json"),
        ];
        if std::env::var("DC_UPDATE_SCHEMA").as_deref() == Ok("1") {
            for target in &targets {
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent).expect("create schema parent dir");
                }
                std::fs::write(target, &generated).expect("write generated schema");
            }
            return;
        }
        for target in &targets {
            let existing = std::fs::read_to_string(target).unwrap_or_else(|err| {
                panic!(
                    "missing {}: {err}. Regenerate with DC_UPDATE_SCHEMA=1 cargo test -p dc-grep --lib stdio_schema_matches_rust_types",
                    target.display()
                )
            });
            assert_eq!(
                existing,
                generated,
                "{} is out of date with Rust wire types. Regenerate with DC_UPDATE_SCHEMA=1 cargo test -p dc-grep --lib stdio_schema_matches_rust_types",
                target.display()
            );
        }
    }
}
