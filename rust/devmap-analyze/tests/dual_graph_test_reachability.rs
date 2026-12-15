use devmap_analyze::{
    analyze, analyze_liveness, dead_clusters, unwired_candidates, DeadSymbolReport,
    TestReachability, TEST_SCOPE_EXEMPT_REASON,
};
use devmap_extract::extract_file;
use devmap_extract::model::Extraction;
use devmap_resolve::{ResolutionResult, Resolver};

fn build(sources: &[(&str, &str)]) -> (Vec<Extraction>, ResolutionResult) {
    let extractions: Vec<Extraction> = sources
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    (extractions, resolution)
}

fn find_report<'a>(
    reports: &'a [DeadSymbolReport],
    file: &str,
    symbol: &str,
) -> Option<&'a DeadSymbolReport> {
    reports
        .iter()
        .find(|r| r.file_path == file && r.symbol_name == symbol)
}

#[test]
fn rust_multi_hop_cfg_test_helper_reports_prod_symbol_as_tested_only_and_exempts_helper() {
    let src = r#"
pub fn live_entry() -> i32 {
    live_helper()
}

fn live_helper() -> i32 {
    1
}

fn prod_only_called_by_tests() -> i32 {
    2
}

fn truly_unreferenced_prod() -> i32 {
    3
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FixtureBuilder;

    impl FixtureBuilder {
        fn build(&self) -> i32 {
            prod_only_called_by_tests()
        }
    }

    fn shared_test_helper() -> i32 {
        let b: FixtureBuilder = FixtureBuilder;
        b.build()
    }

    #[test]
    fn test_case_one() {
        assert_eq!(shared_test_helper(), 2);
    }

    #[test]
    fn test_case_two() {
        assert_eq!(shared_test_helper(), 2);
    }
}
"#;
    let (extractions, resolution) = build(&[("src/lib.rs", src)]);
    let reports = analyze_liveness(&extractions, &resolution);

    assert!(
        find_report(&reports, "src/lib.rs", "live_helper").is_none(),
        "live_helper is called by live_entry: {reports:?}"
    );

    let tested_only = find_report(&reports, "src/lib.rs", "prod_only_called_by_tests")
        .expect("prod_only_called_by_tests must be reported dead in production");
    assert!(!tested_only.is_exempt);
    assert_eq!(
        tested_only.test_reachability,
        Some(TestReachability::TestedOnly)
    );
    assert_eq!(
        tested_only.test_caller_count,
        Some(2),
        "both test_case_one and test_case_two reach prod_only_called_by_tests through shared_test_helper: {tested_only:?}"
    );

    let unreferenced = find_report(&reports, "src/lib.rs", "truly_unreferenced_prod")
        .expect("truly_unreferenced_prod must be reported dead");
    assert!(!unreferenced.is_exempt);
    assert_eq!(
        unreferenced.test_reachability,
        Some(TestReachability::Unreferenced)
    );
    assert_eq!(unreferenced.test_caller_count, Some(0));

    // The #[cfg(test)] helpers and structs must never be reported as non-exempt dead production code.
    for helper in [
        "tests::shared_test_helper",
        "tests::FixtureBuilder",
        "tests::FixtureBuilder.build",
        "shared_test_helper",
    ] {
        if let Some(rep) = find_report(&reports, "src/lib.rs", helper) {
            assert!(
                rep.is_exempt,
                "#[cfg(test)] symbol {helper} must be exempt: {rep:?}"
            );
            assert_eq!(
                rep.exemption_reason.as_deref(),
                Some(TEST_SCOPE_EXEMPT_REASON),
                "expected TEST_SCOPE_EXEMPT_REASON for {helper}: {rep:?}"
            );
        }
    }
}

#[test]
fn rust_cfg_not_test_production_code_has_zero_false_positives_and_is_not_exempt() {
    let src = r#"
#[cfg(not(test))]
fn prod_guarded_live() -> i32 {
    10
}

#[cfg(not(test))]
fn prod_guarded_dead() -> i32 {
    20
}

pub fn run() -> i32 {
    prod_guarded_live()
}
"#;
    let (extractions, resolution) = build(&[("src/prod.rs", src)]);
    let reports = analyze_liveness(&extractions, &resolution);

    assert!(
        find_report(&reports, "src/prod.rs", "prod_guarded_live").is_none(),
        "#[cfg(not(test))] function called by production code must stay live: {reports:?}"
    );

    let dead = find_report(&reports, "src/prod.rs", "prod_guarded_dead")
        .expect("uncalled #[cfg(not(test))] function must be reported dead");
    assert!(
        !dead.is_exempt,
        "#[cfg(not(test))] function must not be exempted as test-scoped: {dead:?}"
    );
    assert_eq!(dead.test_reachability, Some(TestReachability::Unreferenced));
    assert_eq!(dead.test_caller_count, Some(0));
}

#[test]
fn dead_clusters_classify_tested_only_and_unreferenced_cycles_and_exempt_test_cycles() {
    let src = r#"
fn tested_cycle_a(n: i32) -> i32 {
    if n <= 0 { 0 } else { tested_cycle_b(n - 1) }
}

fn tested_cycle_b(n: i32) -> i32 {
    tested_cycle_a(n - 1)
}

fn orphan_cycle_a(n: i32) -> i32 {
    if n <= 0 { 0 } else { orphan_cycle_b(n - 1) }
}

fn orphan_cycle_b(n: i32) -> i32 {
    orphan_cycle_a(n - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_only_cycle_a(n: i32) -> i32 {
        if n <= 0 { 0 } else { test_only_cycle_b(n - 1) }
    }

    fn test_only_cycle_b(n: i32) -> i32 {
        test_only_cycle_a(n - 1)
    }

    fn cycle_driver() -> i32 {
        tested_cycle_a(3)
    }

    #[test]
    fn test_alpha() {
        assert_eq!(cycle_driver(), 0);
    }

    #[test]
    fn test_beta() {
        assert_eq!(cycle_driver(), 0);
    }
}
"#;
    let (extractions, resolution) = build(&[("src/cycles.rs", src)]);
    let scan = dead_clusters(&extractions, &resolution);

    let tested_cluster = scan
        .clusters
        .iter()
        .find(|c| c.members.iter().any(|m| m.ends_with("tested_cycle_a")))
        .expect("tested_cycle_a <-> tested_cycle_b must be reported as a dead cluster");
    assert_eq!(
        tested_cluster.test_reachability,
        Some(TestReachability::TestedOnly)
    );
    assert_eq!(tested_cluster.test_caller_count, Some(2));

    let orphan_cluster = scan
        .clusters
        .iter()
        .find(|c| c.members.iter().any(|m| m.ends_with("orphan_cycle_a")))
        .expect("orphan_cycle_a <-> orphan_cycle_b must be reported as a dead cluster");
    assert_eq!(
        orphan_cluster.test_reachability,
        Some(TestReachability::Unreferenced)
    );
    assert_eq!(orphan_cluster.test_caller_count, Some(0));

    assert!(
        !scan
            .clusters
            .iter()
            .any(|c| c.members.iter().any(|m| m.contains("test_only_cycle"))),
        "cycles inside #[cfg(test)] must be exempt from dead_clusters: {scan:?}"
    );
}

#[test]
fn parity_with_unwired_test_file_callers_do_not_keep_production_symbols_alive() {
    let prod = r#"
def only_tested_helper(x):
    return x + 1
"#;
    let test_file = r#"
from pkg.helpers import only_tested_helper

def test_helper():
    assert only_tested_helper(1) == 2
"#;
    let (extractions, resolution) = build(&[
        ("pkg/helpers.py", prod),
        ("tests/test_helpers.py", test_file),
    ]);

    let unwired = unwired_candidates(&extractions, &resolution.edges);
    assert!(
        unwired.paths.iter().any(|p| p == "pkg/helpers.py"),
        "unwired_candidates should treat tests/test_helpers.py as a non-authoring importer: {unwired:?}"
    );

    let summary = analyze(&extractions, &resolution);
    let report = find_report(
        &summary.dead_symbols,
        "pkg/helpers.py",
        "only_tested_helper",
    )
    .expect("analyze_liveness must match unwired.rs and report only_tested_helper as dead");
    assert!(!report.is_exempt);
    assert_eq!(report.test_reachability, Some(TestReachability::TestedOnly));
    assert_eq!(report.test_caller_count, Some(1));
}
