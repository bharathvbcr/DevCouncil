//! Replays `protocols/mcp/negotiation.v1.json` against `devmap_serve::mcp::handle_line`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use devmap_serve::mcp::{handle_line, StoreSlot};
use devmap_store::Store;
use serde::Deserialize;
use serde_json::Value;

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

#[tokio::test]
async fn devmap_serve_replays_negotiation_v1_transcript() {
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
    assert!(transcript.cases.len() >= 11);

    let store = Store::open_in_memory().expect("in-memory store");
    let slot = Arc::new(StoreSlot::ready("in-memory", Arc::new(store)));

    for case in &transcript.cases {
        let line = serde_json::to_string(&case.request).expect("serialize request");
        let resp = handle_line(&slot, &line)
            .await
            .unwrap_or_else(|| panic!("case {:?}: expected response", case.name));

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
