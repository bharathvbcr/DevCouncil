//! `testdata/floor-safety-parity.json`, the table Jarvis tests its Go client
//! against, read here without the boundary. The copy in Jarvis
//! (`internal/app/testdata/floor-safety-parity.json`) is byte-identical.
//!
//! The crate has no dependencies, tests included, so a small JSON reader for
//! this one file lives in `json`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod json;

use devcouncil_floor_safety::{evaluate, redact_authorization, validate_unit, Decision, Request};
use json::Json;

fn fixture() -> Json {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../testdata/floor-safety-parity.json"
    );
    json::parse(&std::fs::read_to_string(path).expect("read the fixture"))
}

#[test]
fn verdict_cases() {
    let fixture = fixture();
    let cases = fixture.get("verdict_cases").list();
    assert!(cases.len() >= 15, "only {} cases loaded", cases.len());
    for case in cases {
        let name = case.get("name").text();
        let r = case.get("request");
        let request = Request {
            gate_profile: r.get("gate_profile").text(),
            action_kind: r.get("action_kind").text(),
            effect: r.get("effect").text(),
            target_name: r.get("target_name").text(),
            target_role: r.get("target_role").text(),
            reason: r.get("reason").text(),
            risk_score: r.get("risk_score").number(),
            risk_threshold: r.get("risk_threshold").number(),
            floor_categories: r
                .get("floor_categories")
                .list()
                .iter()
                .map(Json::text)
                .collect(),
            unasked: r.get("unasked").bool(),
        };
        let got = evaluate(&request, || Ok(()));
        if case.find("expect_error").is_some_and(Json::bool) {
            assert!(got.is_err(), "{name}: {got:?}");
            continue;
        }
        let got = got.unwrap_or_else(|e| panic!("{name}: {e}"));
        let decision = match got.decision {
            Decision::Allow => "allow",
            Decision::FloorUnasked => "floor_unasked",
            Decision::Confirm => "confirm",
        };
        assert_eq!(
            decision,
            case.get("want_decision").text(),
            "{name}: {got:?}"
        );
        assert_eq!(got.code, case.get("want_code").text(), "{name}");
        assert_eq!(got.category, case.get("want_category").text(), "{name}");
    }
}

#[test]
fn risk_threshold_cases() {
    let fixture = fixture();
    let cases = fixture.get("risk_threshold_cases").list();
    assert!(cases.len() >= 6);
    for case in cases {
        assert_eq!(
            validate_unit(case.get("value").number(), "x").is_ok(),
            case.get("valid").bool(),
            "{}",
            case.get("name").text()
        );
    }
}

#[test]
fn redact_authorization_cases() {
    let fixture = fixture();
    let cases = fixture.get("redact_authorization_cases").list();
    assert!(cases.len() >= 10);
    for case in cases {
        assert_eq!(
            redact_authorization(case.get("input").text()),
            case.get("want").text(),
            "{}",
            case.get("name").text()
        );
    }
}
