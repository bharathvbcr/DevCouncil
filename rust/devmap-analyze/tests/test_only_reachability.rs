use devmap_analyze::{analyze_liveness, dead_clusters, DeadCallerScope};
use devmap_extract::treesitter::extract_treesitter;
use devmap_resolve::Resolver;

#[test]
fn two_hop_cfg_test_helper_flags_dead_prod_function_and_cycle_while_keeping_shared_live() {
    let source = r#"
fn shared_util() -> i32 {
    10
}

pub fn prod_entry() -> i32 {
    shared_util()
}

fn dead_prod_leaf() -> i32 {
    20
}

fn dead_prod_mid() -> i32 {
    dead_prod_leaf()
}

fn cycle_a(n: i32) -> i32 {
    if n <= 0 { 0 } else { cycle_b(n - 1) }
}

fn cycle_b(n: i32) -> i32 {
    if n <= 0 { 1 } else { cycle_a(n - 1) }
}

fn strictly_uncalled() -> i32 {
    99
}

#[cfg(test)]
mod tests {
    use super::*;

    fn helper_hop_two() -> i32 {
        dead_prod_mid() + cycle_a(2) + shared_util()
    }

    fn helper_hop_one() -> i32 {
        helper_hop_two()
    }

    #[test]
    fn runs_through_two_hops() {
        assert!(helper_hop_one() > 0);
    }
}
"#;

    let ext = extract_treesitter("src/lib.rs", "rust", source);
    let extractions = vec![ext];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).expect("resolve");

    let reports = analyze_liveness(&extractions, &resolution);
    let non_exempt: Vec<_> = reports.iter().filter(|r| !r.is_exempt).collect();

    // `shared_util` is called by both `prod_entry` and `helper_hop_two` -> stays live.
    assert!(
        !non_exempt.iter().any(|r| r.symbol_name == "shared_util"),
        "shared production+test utility must remain production-live: {non_exempt:#?}"
    );

    // Inline test helpers themselves must NOT be reported as dead production code.
    for test_sym in ["helper_hop_one", "helper_hop_two", "runs_through_two_hops"] {
        assert!(
            !non_exempt.iter().any(|r| r.symbol_name == test_sym),
            "test-scope symbol {test_sym} must not be reported as dead production code"
        );
    }

    // `strictly_uncalled` has zero callers -> DeadCallerScope::None.
    let uncalled = non_exempt
        .iter()
        .find(|r| r.symbol_name == "strictly_uncalled")
        .expect("strictly_uncalled must be reported");
    assert_eq!(uncalled.caller_scope, DeadCallerScope::None);

    // `dead_prod_mid` and `dead_prod_leaf` are reached only through two-hop cfg(test) helpers -> TestOnly.
    for test_only_sym in ["dead_prod_mid", "dead_prod_leaf"] {
        let report = non_exempt
            .iter()
            .find(|r| r.symbol_name == test_only_sym)
            .unwrap_or_else(|| {
                panic!("{test_only_sym} must be reported as test-only dead: {non_exempt:#?}")
            });
        assert_eq!(
            report.caller_scope,
            DeadCallerScope::TestOnly,
            "{test_only_sym} should have caller_scope = TestOnly"
        );
    }

    // `cycle_a` <-> `cycle_b` is a production call cycle reached only from `helper_hop_two`.
    let scan = dead_clusters(&extractions, &resolution);
    let cycle_cluster = scan
        .clusters
        .iter()
        .find(|c| {
            c.members.iter().any(|m| m.ends_with("::cycle_a"))
                && c.members.iter().any(|m| m.ends_with("::cycle_b"))
        })
        .unwrap_or_else(|| {
            panic!(
                "expected dead production cycle (cycle_a, cycle_b) reached only by test helpers; got {:?}",
                scan.clusters
            )
        });
    assert_eq!(
        cycle_cluster.test_caller_count, 1,
        "cycle should report 1 test-origin caller: {cycle_cluster:?}"
    );
    assert!(
        cycle_cluster.reason.contains("1 test-origin caller"),
        "reason should mention test-origin caller count: {}",
        cycle_cluster.reason
    );
}
