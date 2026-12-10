//! Conformance transcript replay for `protocols/mcp/negotiation.v1.json`.
//!
//! Runs every case in the shared cross-language transcript against
//! [`mcp_negotiation::decide_request`] and asserts the exact error codes and
//! response fields required by the contract.

use std::collections::BTreeMap;
use std::path::PathBuf;

use mcp_negotiation::{
    decide_request, NegotiationError, ProtocolEra, RequestDecision, MODERN_PROTOCOL_VERSIONS,
};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Debug, Deserialize)]
struct Transcript {
    cases: Vec<Case>,
}

#[derive(Debug, Deserialize)]
struct Case {
    name: String,
    request: Value,
    error_code: Option<i64>,
    #[serde(default)]
    expect: BTreeMap<String, Value>,
}

/// Walk a dotted path (`"result.supportedVersions.0"`) through a JSON value.
fn at<'a>(doc: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = doc;
    for part in path.split('.') {
        cur = match cur {
            Value::Object(map) => map.get(part)?,
            Value::Array(items) => {
                let idx: usize = part.parse().ok()?;
                items.get(idx)?
            }
            _ => return None,
        };
    }
    Some(cur)
}

fn error_response(id: &Value, err: NegotiationError) -> Value {
    let mut error = json!({
        "code": err.code,
        "message": err.message,
    });
    if let Some(data) = err.data {
        error["data"] = data;
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": error,
    })
}

fn simulate_server(request: &Value) -> Value {
    let id = request.get("id").unwrap_or(&Value::Null);
    let method = request
        .get("method")
        .and_then(Value::as_str)
        .expect("request.method must be a string");
    let params = request.get("params");

    let result = match decide_request(method, params) {
        Err(err) => return error_response(id, err),
        Ok(RequestDecision::Initialize { protocol_version }) => json!({
            "protocolVersion": protocol_version,
            "capabilities": { "tools": {} },
        }),
        Ok(RequestDecision::Discover { .. }) => json!({
            "supportedVersions": MODERN_PROTOCOL_VERSIONS,
            "capabilities": { "tools": {} },
            "resultType": "complete",
        }),
        Ok(RequestDecision::Dispatch { era }) => {
            let mut body = match method {
                "tools/list" => json!({ "tools": [] }),
                "ping" => json!({}),
                other => {
                    return error_response(
                        id,
                        NegotiationError::new(
                            mcp_negotiation::codes::METHOD_NOT_FOUND,
                            format!("method '{other}' is not supported"),
                        ),
                    );
                }
            };
            if era == ProtocolEra::Modern {
                body["resultType"] = json!("complete");
            }
            body
        }
    };

    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

#[test]
fn replays_negotiation_v1_transcript() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let transcript_path = manifest_dir
        .join("..")
        .join("..")
        .join("protocols")
        .join("mcp")
        .join("negotiation.v1.json");
    let raw = std::fs::read_to_string(&transcript_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", transcript_path.display()));
    let transcript: Transcript =
        serde_json::from_str(&raw).expect("negotiation.v1.json must parse");
    assert!(
        transcript.cases.len() >= 11,
        "expected at least 11 cases (10 original + modern ping), got {}",
        transcript.cases.len()
    );

    for case in &transcript.cases {
        let resp = simulate_server(&case.request);
        if let Some(want_code) = case.error_code {
            let got = at(&resp, "error.code").and_then(Value::as_i64);
            assert_eq!(
                got,
                Some(want_code),
                "case {:?}: error.code mismatch; response = {resp}",
                case.name
            );
        } else {
            assert!(
                resp.get("error").is_none(),
                "case {:?}: unexpected error; response = {resp}",
                case.name
            );
        }

        for (path, want) in &case.expect {
            let got = at(&resp, path);
            assert_eq!(
                got,
                Some(want),
                "case {:?}: path {path} mismatch; response = {resp}",
                case.name
            );
        }
    }
}
