//! `dcgrep` — repository search, over a JSON-on-stdio boundary.
//!
//! Same contract as `dcstore` and `dcverify`, for the same reason: the Go
//! execution plane crosses to Rust by process rather than by cgo, so
//! `CGO_ENABLED=0`, simple cross-compilation and the single static binary all
//! survive, and a crash in the search engine cannot take the agent loop with it.
//!
//! It reads one JSON request on stdin and prints one JSON object on stdout.
//! A search it could not run is exit 2 with an error, never an empty match
//! list: an empty list means "this search ran and matched nothing", and no
//! caller may be allowed to read "could not run" as that.

use std::io::Read;
use std::process::ExitCode;

use dc_grep::{IDENTITY, IndexRequest, ListRequest, RankedRequest, Request, SCHEMA_VERSION};
use dc_proc::cli::{collect_args, is_version_arg};
use schemars::JsonSchema;
use serde::Serialize;

#[derive(Debug, Serialize, JsonSchema)]
struct ErrorEnvelope<'a> {
    ok: bool,
    error: &'a str,
}

#[derive(Debug, Serialize, JsonSchema)]
struct VersionResponse<'a> {
    ok: bool,
    id: &'a str,
    component: &'a str,
    version: &'a str,
}

#[derive(Debug, Serialize, JsonSchema)]
struct HealthLimits {
    max_results: usize,
    max_list_results: usize,
}

#[derive(Debug, Serialize, JsonSchema)]
struct HealthCapabilities {
    fixed_strings: bool,
    include_hidden: bool,
    preserve_whitespace: bool,
    include_oversized: bool,
    include_symlinks: bool,
    precompose_unicode: bool,
    include_devcouncil: bool,
    ignore_dot_ignore: bool,
    include_git_tracked: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
struct HealthResponse<'a> {
    ok: bool,
    id: &'a str,
    component: &'a str,
    version: &'a str,
    searcher: &'a str,
    schema_version: u32,
    engine: &'a str,
    index_engine: &'a str,
    ranked_engines: Vec<&'static str>,
    ranked_vocabularies: Vec<&'static str>,
    limits: HealthLimits,
    capabilities: HealthCapabilities,
}

fn render_error(message: &str) -> String {
    serde_json::to_string(&ErrorEnvelope {
        ok: false,
        error: message,
    })
    .unwrap_or_else(|_| {
        // Hand-rolled fallback, because this is the path taken when
        // serialisation itself is what failed.
        format!(
            "{{\"ok\":false,\"error\":{}}}",
            serde_json::to_string(message)
                .unwrap_or_else(|_| "\"error message was not renderable\"".to_string())
        )
    })
}

fn main() -> ExitCode {
    match run() {
        Ok(json) => {
            dc_proc::respond!("{json}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            dc_proc::respond!("{}", render_error(&message));
            ExitCode::from(2)
        }
    }
}

const COMPONENT_ID: &str = "dcgrep";

fn run() -> Result<String, String> {
    let args = collect_args()?;
    if args.iter().any(|arg| is_version_arg(arg)) {
        return render(&VersionResponse {
            ok: true,
            id: COMPONENT_ID,
            component: IDENTITY,
            version: env!("CARGO_PKG_VERSION"),
        });
    }
    match args.first().map(String::as_str) {
        // The ranked fields are what this build *can* read, taken from the one
        // list next to the enum rather than written out here. They were single
        // literals saying "bm25" and "code-v1", which stopped being true the
        // moment a learned index could be published: health would have denied
        // a capability the same binary was exercising.
        // `limits` is reported because the other side of this boundary keeps
        // its own copies of these numbers, and a copy that drifts low is
        // invisible: the caller asks for everything, receives a prefix under a
        // flag it is not obliged to read, and believes it has the whole tree.
        // Reporting them lets that be asserted rather than assumed.
        Some("health") => render(&HealthResponse {
            ok: true,
            id: COMPONENT_ID,
            component: IDENTITY,
            version: env!("CARGO_PKG_VERSION"),
            searcher: IDENTITY,
            schema_version: SCHEMA_VERSION,
            engine: "ripgrep",
            index_engine: "tgrep-core",
            ranked_engines: dc_grep::ranked_engines().to_vec(),
            ranked_vocabularies: dc_grep::ranked_vocabularies().to_vec(),
            limits: HealthLimits {
                max_results: dc_grep::MAX_MAX_RESULTS,
                max_list_results: dc_grep::MAX_LIST_RESULTS,
            },
            capabilities: HealthCapabilities {
                fixed_strings: true,
                include_hidden: true,
                preserve_whitespace: true,
                include_oversized: true,
                include_symlinks: true,
                precompose_unicode: true,
                include_devcouncil: true,
                ignore_dot_ignore: true,
                include_git_tracked: true,
            },
        }),
        Some("search") | None => search(),
        Some("files") => list(),
        Some("index") => index(),
        Some("rank") => rank(),
        Some(other) => Err(format!(
            "unknown command {other:?} (search, files, index, rank, health, --version, -V, -v, version)"
        )),
    }
}

/// Reads one request from stdin, bounded.
///
/// Bounded during the read rather than checked after it. An unbounded
/// `read_to_string` let a 64 MiB request produce a 75 MiB resident set before
/// anything looked at it, and nothing on this side decides how much a caller
/// may send.
///
/// One byte over the limit is taken so the cap can be *detected*: a reader
/// stopped exactly at the limit cannot tell a request that fit from one that
/// was truncated, and a truncated request is very likely still valid JSON with
/// a shorter pattern in it — which would run a search nobody asked for.
fn read_request() -> Result<String, String> {
    let mut raw = String::new();
    let read = std::io::stdin()
        .take(dc_grep::MAX_REQUEST_BYTES + 1)
        .read_to_string(&mut raw)
        .map_err(|err| format!("could not read the request from stdin: {err}"))?;
    if read as u64 > dc_grep::MAX_REQUEST_BYTES {
        return Err(format!(
            "request is larger than the {}-byte limit",
            dc_grep::MAX_REQUEST_BYTES
        ));
    }
    if raw.trim().is_empty() {
        return Err("no request on stdin".to_string());
    }
    Ok(raw)
}

fn search() -> Result<String, String> {
    let raw = read_request()?;
    let request: Request = serde_json::from_str(&raw)
        .map_err(|err| format!("request is not valid JSON for this schema: {err}"))?;
    let response = dc_grep::search(&request)?;
    serde_json::to_string(&response)
        .map_err(|err| format!("result could not be rendered as JSON: {err}"))
}

/// Lists the files a search would open.
///
/// It shares `read_request` with `search` rather than repeating the bound,
/// because a cap that two call sites each implement is a cap one of them will
/// eventually be missing.
fn list() -> Result<String, String> {
    let raw = read_request()?;
    let request: ListRequest = serde_json::from_str(&raw)
        .map_err(|err| format!("request is not valid JSON for this schema: {err}"))?;
    let response = dc_grep::list_files(&request)?;
    serde_json::to_string(&response)
        .map_err(|err| format!("result could not be rendered as JSON: {err}"))
}

/// Ranks files by how much they are about the query, rather than by whether
/// they contain it.
///
/// A separate command from `search` and not a mode of it, because the two
/// answer different questions and return different shapes: `search` returns
/// lines that definitely contain something, `rank` returns files that are
/// probably about something. Folding them into one reply would give every
/// caller a field that is meaningful in one mode and absent in the other,
/// which is the shape a caller eventually reads without checking which mode
/// produced it.
fn rank() -> Result<String, String> {
    let raw = read_request()?;
    let request: RankedRequest = serde_json::from_str(&raw)
        .map_err(|err| format!("request is not valid JSON for this schema: {err}"))?;
    let response = dc_grep::ranked_search(&request)?;
    serde_json::to_string(&response)
        .map_err(|err| format!("result could not be rendered as JSON: {err}"))
}

/// Renders a value as JSON, so the health line's lists are escaped by the same
/// serialiser every other response goes through rather than by concatenation.
fn render<T: serde::Serialize>(value: &T) -> Result<String, String> {
    serde_json::to_string(value)
        .map_err(|err| format!("result could not be rendered as JSON: {err}"))
}

fn index() -> Result<String, String> {
    let raw = read_request()?;
    let request: IndexRequest = serde_json::from_str(&raw)
        .map_err(|err| format!("request is not valid JSON for this schema: {err}"))?;
    let response = dc_grep::build_index(&request)?;
    serde_json::to_string(&response)
        .map_err(|err| format!("result could not be rendered as JSON: {err}"))
}

#[cfg(test)]
mod stdio_schema_tests {
    use super::*;
    use dc_grep::{IndexResponse, ListResponse, RankedResponse, Response};
    use std::path::PathBuf;

    /// Canonical Draft 2020-12 schema root covering every `dcgrep` stdio
    /// command request and response envelope.
    #[derive(JsonSchema)]
    #[allow(dead_code)]
    struct DcgrepStdioV1Contract {
        health: HealthResponse<'static>,
        version: VersionResponse<'static>,
        search_request: Request,
        search_response: Response,
        files_request: ListRequest,
        files_response: ListResponse,
        index_request: IndexRequest,
        index_response: IndexResponse,
        rank_request: RankedRequest,
        rank_response: RankedResponse,
        error_envelope: ErrorEnvelope<'static>,
    }

    fn sort_json(value: serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Object(map) => {
                let mut entries: Vec<(String, serde_json::Value)> =
                    map.into_iter().map(|(k, v)| (k, sort_json(v))).collect();
                entries.sort_by(|a, b| a.0.cmp(&b.0));
                let mut sorted = serde_json::Map::new();
                for (k, v) in entries {
                    sorted.insert(k, v);
                }
                serde_json::Value::Object(sorted)
            }
            serde_json::Value::Array(items) => {
                serde_json::Value::Array(items.into_iter().map(sort_json).collect())
            }
            other => other,
        }
    }

    fn render_schema() -> String {
        let generator = schemars::generate::SchemaSettings::draft2020_12().into_generator();
        let mut value =
            serde_json::to_value(generator.into_root_schema_for::<DcgrepStdioV1Contract>())
                .expect("schema serializes to JSON Value");
        if let Some(obj) = value.as_object_mut() {
            obj.insert(
                "$id".to_string(),
                serde_json::Value::String(
                    "https://devcouncil.local/protocols/dcgrep/stdio.v1.schema.json".to_string(),
                ),
            );
            obj.insert(
                "$comment".to_string(),
                serde_json::Value::String(
                    "Generated from Rust wire types in rust/dc-grep by stdio_schema_matches_rust_types; regenerate with DC_UPDATE_SCHEMA=1. Additive-only within v1."
                        .to_string(),
                ),
            );
            obj.insert(
                "title".to_string(),
                serde_json::Value::String("DevCouncil dcgrep stdio v1 contract".to_string()),
            );
        }
        let sorted = sort_json(value);
        format!(
            "{}\n",
            serde_json::to_string_pretty(&sorted).expect("schema formats cleanly")
        )
    }

    fn repo_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
    }

    #[test]
    fn stdio_schema_matches_rust_types() {
        let generated = render_schema();
        let root = repo_root();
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
                    "missing {}: {err}. Regenerate with DC_UPDATE_SCHEMA=1 cargo test -p dc-grep --bin dcgrep stdio_schema_matches_rust_types",
                    target.display()
                )
            });
            assert_eq!(
                existing,
                generated,
                "{} is out of date with Rust wire types. Regenerate with DC_UPDATE_SCHEMA=1 cargo test -p dc-grep --bin dcgrep stdio_schema_matches_rust_types",
                target.display()
            );
        }
    }
}
