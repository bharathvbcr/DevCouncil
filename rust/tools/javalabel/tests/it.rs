use std::collections::BTreeMap;
use std::path::PathBuf;

use javalabel::run::{build_labels, Done, FileRecord, ShimOutput, SiteRecord, Start, TargetRecord};
use javalabel::shim::{label_checkout, JavaConfig};

fn java_fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("testdata/accuracy/java")
}

#[test]
fn pure_label_builder_balances_and_uncovers_unknown_callers() {
    let sources = vec![(
        "src/A.java".to_string(),
        "class A {\n  int helper() { return 1; }\n  int run() { return helper() + missing(); }\n}\n"
            .to_string(),
    )];
    let mut files = BTreeMap::new();
    files.insert(
        "src/A.java".to_string(),
        FileRecord {
            file: "src/A.java".to_string(),
            unread: None,
            sites: vec![
                SiteRecord {
                    at: 62,
                    span: Some([62, 70]),
                    name: "helper".to_string(),
                    construct: "self_method".to_string(),
                    outcome: "bound".to_string(),
                    reason: None,
                    target: Some(TargetRecord {
                        file: "src/A.java".to_string(),
                        at: 16,
                        name: "helper".to_string(),
                        like: "method".to_string(),
                    }),
                    impls: Vec::new(),
                },
                SiteRecord {
                    at: 73,
                    span: Some([73, 82]),
                    name: "missing".to_string(),
                    construct: "self_method".to_string(),
                    outcome: "unknown".to_string(),
                    reason: Some("no_symbol".to_string()),
                    target: None,
                    impls: Vec::new(),
                },
            ],
        },
    );
    let shim = ShimOutput {
        start: Some(Start {
            javac: "test".to_string(),
            files: 1,
        }),
        files,
        done: Some(Done::default()),
        failure: None,
    };
    let out = build_labels(&sources, &shim, 100_000, true);
    assert!(out.report.balances());
    assert_eq!(out.report.labelled, 1);
    assert_eq!(out.report.unknown.get("no_symbol"), Some(&1));
    assert_eq!(out.labels.recall.len(), 1);
    assert_eq!(out.labels.recall[0].caller, "src/A.java::A.run");
    assert_eq!(out.labels.recall[0].truth, "src/A.java::A.helper");
    assert!(
        !out.labels.oracle[0]
            .covered_callers
            .contains(&"src/A.java::A.run".to_string()),
        "caller with unknown site must not be covered"
    );
    assert!(
        out.labels.oracle[0]
            .covered_callers
            .contains(&"src/A.java::A.helper".to_string()),
        "clean caller stays covered"
    );
}

#[test]
fn javalabel_labels_the_java_fixture_with_javac() {
    let config = JavaConfig::default();
    if javalabel::shim::check_prerequisites(&config).is_err() {
        eprintln!("skipping javac fixture test: javac not installed");
        return;
    }
    let out = label_checkout(&java_fixture_dir(), &config).expect("label Java fixture");
    assert!(out.report.balances());
    assert!(out.report.labelled >= 7, "{:#?}", out.report);
    let pairs: Vec<(&str, &str)> = out
        .labels
        .recall
        .iter()
        .map(|r| (r.caller.as_str(), r.truth.as_str()))
        .collect();
    assert!(pairs.contains(&(
        "src/com/fx/service/AppService.java::AppService.loadItem",
        "src/com/fx/util/MathUtil.java::MathUtil.add"
    )));
    assert!(pairs.contains(&(
        "src/com/fx/service/AppService.java::AppService.loadItem",
        "src/com/fx/store/DataStore.java::DataStore.fetch"
    )));
    assert!(pairs.contains(&(
        "src/com/fx/store/DataStore.java::DataStore.fetch",
        "src/com/fx/store/DataStore.java::DataStore.normalize"
    )));
    assert!(pairs.contains(&(
        "src/com/fx/service/AppService.java::AppService.describeItem",
        "src/com/fx/service/Auditable.java::Auditable.auditTag"
    )));
    assert!(pairs.contains(&(
        "src/com/fx/store/DataStore.java::DataStore.normalize",
        "src/com/fx/store/BaseStore.java::BaseStore.formatKey"
    )));
}
