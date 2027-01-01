use std::path::PathBuf;

use clabel::clang::{label_checkout, ClangConfig};
use clabel::run::{build_labels, FileRecord, SiteRecord, TargetRecord};

fn c_fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("testdata/accuracy/c")
}

#[test]
fn pure_label_builder_balances_and_uncovers_unknown_callers() {
    let sources = vec![(
        "src/a.c".to_string(),
        "int helper(void) { return 1; }\nint main(void) { return helper() + missing(); }\n"
            .to_string(),
    )];
    let records = vec![FileRecord {
        file: "src/a.c".to_string(),
        cut: None,
        clang_failed: None,
        sites: vec![
            SiteRecord {
                file: "src/a.c".to_string(),
                at: 55,
                span: Some([55, 63]),
                name: "helper".to_string(),
                construct: "direct".to_string(),
                outcome: "bound".to_string(),
                reason: None,
                target: Some(TargetRecord {
                    file: "src/a.c".to_string(),
                    at: 4,
                    name: "helper".to_string(),
                }),
            },
            SiteRecord {
                file: "src/a.c".to_string(),
                at: 66,
                span: Some([66, 75]),
                name: "missing".to_string(),
                construct: "direct".to_string(),
                outcome: "unknown".to_string(),
                reason: Some("no_definition".to_string()),
                target: None,
            },
        ],
    }];
    let out = build_labels(&sources, &records, Some("test".to_string()), None, true);
    assert!(out.report.balances());
    assert_eq!(out.report.labelled, 1);
    assert_eq!(out.report.unknown.get("no_definition"), Some(&1));
    assert_eq!(out.labels.recall.len(), 1);
    assert_eq!(out.labels.recall[0].caller, "src/a.c::main");
    assert_eq!(out.labels.recall[0].truth, "src/a.c::helper");
    assert!(
        !out.labels.oracle[0]
            .covered_callers
            .contains(&"src/a.c::main".to_string()),
        "caller with an unknown site must not be covered"
    );
    assert!(
        out.labels.oracle[0]
            .covered_callers
            .contains(&"src/a.c::helper".to_string()),
        "clean caller stays covered"
    );
}

#[test]
fn clabel_labels_the_c_fixture_with_clang() {
    let config = ClangConfig::default();
    if clabel::clang::check_prerequisites(&config).is_err() {
        eprintln!("skipping clang fixture test: clang not installed");
        return;
    }
    let out = label_checkout(&c_fixture_dir(), &config).expect("label C fixture");
    assert!(out.report.balances());
    assert_eq!(out.report.translation_units_failed, 0);
    assert!(out.report.labelled >= 5, "{:#?}", out.report);
    let pairs: Vec<(&str, &str)> = out
        .labels
        .recall
        .iter()
        .map(|r| (r.caller.as_str(), r.truth.as_str()))
        .collect();
    assert!(pairs.contains(&("src/main.c::run_service", "src/math_util.c::math_add")));
    assert!(pairs.contains(&("src/math_util.c::math_add", "src/math_util.c::math_scale")));
    assert!(pairs.contains(&("src/main.c::run_service", "src/store.c::store_fetch")));
    assert!(pairs.contains(&("src/store.c::store_fetch", "src/store.c::normalize_id")));
    assert!(pairs.contains(&("src/main.c::main", "src/main.c::run_service")));
}
