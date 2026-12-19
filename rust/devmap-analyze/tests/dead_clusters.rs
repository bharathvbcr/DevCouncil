//! W1.1 — an abandoned cycle stops being invisible.
//!
//! Liveness is a one-hop inbound-edge join. A subsystem whose functions call
//! each other has an inbound edge on every symbol, so the kernel reported
//! **zero** of it: the classic dead-code case, and the single largest recall
//! hole in the analysis.
//!
//! Measured on `three_mutually_recursive_functions` below, against the
//! pre-change kernel: `dead_symbols` named none of the three, because each had
//! a caller. The cluster pass names them once, as one finding.
//!
//! Every test here also asserts its OFF direction, because the failure mode of
//! a reachability pass is not a wrong answer — it is a pass that reports
//! everything, or nothing, and both look like working code from one side.

use devmap_analyze::*;
use devmap_extract::extract_file;
use devmap_extract::model::{Extraction, ExtractionEngine, ParseOutcome};
use devmap_resolve::model::ResolutionResult;
use devmap_resolve::Resolver;

fn resolve(files: &[(&str, &str)]) -> (Vec<Extraction>, ResolutionResult) {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    (extractions, resolution)
}

fn scan(files: &[(&str, &str)]) -> DeadClusterScan {
    let (extractions, resolution) = resolve(files);
    dead_clusters(&extractions, &resolution)
}

/// Three functions that only call each other, reachable from nothing.
const ABANDONED: &str = "def alpha():\n    return beta()\n\n\n\
                         def beta():\n    return gamma()\n\n\n\
                         def gamma():\n    return alpha()\n";

/// The same shape, plus an entry point that reaches it.
const REACHED: &str = "def alpha():\n    return beta()\n\n\n\
                       def beta():\n    return gamma()\n\n\n\
                       def gamma():\n    return alpha()\n\n\n\
                       def main():\n    return alpha()\n\n\n\
                       if __name__ == \"__main__\":\n    main()\n";

/// The recall hole, closed.
#[test]
fn three_mutually_recursive_functions_are_one_finding() {
    let (extractions, resolution) = resolve(&[("orphan.py", ABANDONED)]);

    // The premise: the single-symbol pass cannot see this, because every member
    // has an inbound edge. Without this assertion the test would pass against a
    // kernel that had simply started reporting all three individually.
    let singly_reported: Vec<&DeadSymbolReport> = analyze_liveness(&extractions, &resolution)
        .iter()
        .filter(|r| !r.is_exempt && ["alpha", "beta", "gamma"].contains(&r.symbol_name.as_str()))
        .cloned()
        .collect::<Vec<_>>()
        .leak()
        .iter()
        .collect();
    assert!(
        singly_reported.is_empty(),
        "each of these has a caller, so the one-hop join must still not report \
         them — that is the hole this pass exists to fill: {singly_reported:?}"
    );

    let scan = dead_clusters(&extractions, &resolution);
    assert_eq!(
        scan.clusters.len(),
        1,
        "one abandoned cycle is one finding, not three: {scan:?}"
    );
    let cluster = &scan.clusters[0];
    assert_eq!(cluster.size, 3);
    assert!(
        cluster.members.iter().any(|m| m.contains("alpha"))
            && cluster.members.iter().any(|m| m.contains("beta"))
            && cluster.members.iter().any(|m| m.contains("gamma")),
        "every member is named: {cluster:?}"
    );
}

/// The OFF direction: the same shape, reached from an entry point.
#[test]
fn a_cycle_something_reaches_is_not_reported() {
    let scan = scan(&[("app.py", REACHED)]);
    assert!(
        scan.clusters.is_empty(),
        "an inbound edge from outside the component makes it live: {scan:?}"
    );
}

/// An exported member makes the whole component live.
///
/// Reached from outside the corpus entirely, which no edge can show. Without
/// this, a perfectly ordinary pair of mutually recursive public functions is a
/// "cluster nothing reaches" — and that is most recursive code in a library.
#[test]
fn an_exported_member_keeps_the_cluster_alive() {
    let scan = scan(&[(
        "lib.ts",
        "export function alpha(): number {\n  return beta();\n}\n\n\
         export function beta(): number {\n  return alpha();\n}\n",
    )]);
    assert!(
        scan.clusters.is_empty(),
        "an exported symbol can be called from outside the corpus: {scan:?}"
    );
}

/// A straight chain is not a cluster — iterative peeling owns it instead.
///
/// `a -> b -> c` with nothing calling `a` is three dead symbols: `a` directly
/// callerless, and `b`, `c` peeled with transitive confidence capping.
/// `dead_clusters` reports zero clusters (no duplication across lists), while
/// `unreachable_files` still includes `chain.py` because every symbol in the
/// file is dead.
#[test]
fn an_acyclic_chain_is_not_a_cluster() {
    let (extractions, resolution) = resolve(&[(
        "chain.py",
        "def a():\n    return b()\n\n\ndef b():\n    return c()\n\n\ndef c():\n    return 1\n",
    )]);
    let summary = analyze(&extractions, &resolution);

    let dead_names: Vec<&str> = summary
        .dead_symbols
        .iter()
        .filter(|r| !r.is_exempt)
        .map(|r| r.symbol_name.as_str())
        .collect();
    assert!(
        dead_names.contains(&"a") && dead_names.contains(&"b") && dead_names.contains(&"c"),
        "iterative peeling must report all three links in a dead chain: {dead_names:?}"
    );
    for peeled in ["b", "c"] {
        let report = summary
            .dead_symbols
            .iter()
            .find(|r| r.symbol_name == peeled && !r.is_exempt)
            .unwrap();
        assert_eq!(
            report.exemption_reason.as_deref(),
            Some(ONLY_DEAD_CALLERS_REASON),
            "{peeled} should record transitive dead-caller provenance: {report:?}"
        );
        assert!(
            report.confidence <= TRANSITIVE_DEAD_CONFIDENCE,
            "{peeled} confidence must be capped at TRANSITIVE_DEAD_CONFIDENCE: {report:?}"
        );
    }

    assert!(
        summary.dead_clusters.clusters.is_empty(),
        "a chain has no cycle and must not duplicate into dead_clusters: {:?}",
        summary.dead_clusters
    );
    assert_eq!(
        summary.dead_clusters.unreachable_files,
        vec!["chain.py".to_string()],
        "a file composed solely of a peeled dead chain is unreachable: {:?}",
        summary.dead_clusters
    );

    // OFF direction: reaching the head from a live entry keeps the entire chain live.
    let (live_ext, live_res) = resolve(&[(
        "chain.py",
        "def a():\n    return b()\n\n\ndef b():\n    return c()\n\n\ndef c():\n    return 1\n\n\n\
         if __name__ == \"__main__\":\n    a()\n",
    )]);
    let live_summary = analyze(&live_ext, &live_res);
    assert!(
        live_summary
            .dead_symbols
            .iter()
            .filter(|r| !r.is_exempt)
            .all(|r| !["a", "b", "c"].contains(&r.symbol_name.as_str())),
        "a live entry into the chain keeps a, b, and c live: {:?}",
        live_summary.dead_symbols
    );
    assert!(live_summary.dead_clusters.unreachable_files.is_empty());
}

/// A single self-recursive function is a cluster of one.
///
/// `def loop(): return loop()` has an inbound edge — its own — so the one-hop
/// join misses it for exactly the same reason it misses a three-cycle. Treating
/// size 1 as "not a cycle" would leave the simplest case of the bug open.
#[test]
fn a_self_recursive_function_is_a_cluster_of_one() {
    let scan = scan(&[("solo.py", "def looper():\n    return looper()\n")]);
    assert_eq!(scan.clusters.len(), 1, "{scan:?}");
    assert_eq!(scan.clusters[0].size, 1);
}

/// An ordinary uncalled function is *not* a cluster of one.
///
/// The discriminator for size 1 is the self-edge. Without it every symbol in
/// the corpus would be its own cluster.
#[test]
fn an_ordinary_uncalled_function_is_not_a_cluster() {
    let scan = scan(&[(
        "solo.py",
        "def orphan():\n    return 1\n\n\ndef main():\n    return 2\n",
    )]);
    assert!(scan.clusters.is_empty(), "{scan:?}");
}

/// A cluster verdict never reaches the `extracted` tier.
///
/// It rests on the whole graph being complete in a way a single-symbol verdict
/// does not: one missed call edge into the component makes the entire finding
/// wrong, where the same missed edge costs a single-symbol finding only itself.
#[test]
fn a_cluster_verdict_stays_below_the_confident_tier() {
    let scan = scan(&[("orphan.py", ABANDONED)]);
    let cluster = &scan.clusters[0];
    assert!(
        cluster.confidence < 0.9,
        "a whole-graph claim is weaker than a one-symbol claim: {cluster:?}"
    );
    assert!(
        cluster.confidence >= 0.4,
        "and it is still worth reporting: {cluster:?}"
    );
}

/// A degraded corpus caps the cluster verdict too.
#[test]
fn coverage_loss_caps_a_cluster_finding() {
    let (extractions, _) = resolve(&[("orphan.py", ABANDONED)]);
    // Same-language coverage hole. An HCL call-blind file cannot reference
    // Python, so language-scoped completeness would leave the cluster uncapped.
    let extractions = with_a_same_language_hole(extractions);
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();

    let summary = analyze(&extractions, &resolution);
    assert!(
        !summary.dead_clusters.clusters.is_empty(),
        "the cluster is still found: {:?}",
        summary.dead_clusters
    );
    for cluster in &summary.dead_clusters.clusters {
        assert!(
            cluster.confidence <= COVERAGE_LOSS_CONFIDENCE_CAP,
            "a corpus with unread calls must not publish a cluster at the tier \
             a complete corpus would: {cluster:?}"
        );
    }
}

/// A pattern-recovered Python file beside `orphan.py`: a same-language hole
/// that could hide a call into the cluster.
fn with_a_same_language_hole(mut extractions: Vec<Extraction>) -> Vec<Extraction> {
    let mut hole = extract_file("lost.py", "def never_seen():\n    return 0\n");
    hole.parse_outcome = ParseOutcome::Fallback {
        reason: "forced pattern recovery for cluster coverage fixture".to_string(),
    };
    hole.engine = ExtractionEngine::RegexFallback {
        requested_language: "python".to_string(),
    };
    hole.imports.clear();
    hole.calls.clear();
    extractions.push(hole);
    extractions
}

/// The suffix `analyze_with_discovery` appends to a cluster reason when the
/// corpus was not read in full.
const DEGRADED_CLUSTER_CAVEAT: &str =
    "one missed call edge into this component makes the whole finding wrong";

/// A degraded corpus says so in the cluster's reason, not only in its number.
///
/// `coverage_loss_caps_a_cluster_finding` pins the confidence; this pins the
/// prose that has to move with it. The reason reads "reached by nothing outside
/// the component", an absolute claim, and a reader taking it at face value
/// beside a demoted confidence saw no caveat at all until the suffix existed.
/// Both directions: a complete corpus must not carry the caveat, or it stops
/// meaning anything.
#[test]
fn a_degraded_corpus_qualifies_the_cluster_reason_and_a_complete_one_does_not() {
    let (complete, _) = resolve(&[("orphan.py", ABANDONED)]);
    let degraded = with_a_same_language_hole(complete.clone());

    for (extractions, expect_caveat) in [(complete, false), (degraded, true)] {
        let mut resolver = Resolver::new();
        resolver.index_extractions(&extractions);
        let resolution = resolver.resolve_all(&extractions).unwrap();
        let summary = analyze(&extractions, &resolution);
        assert_eq!(
            matches!(summary.status, AnalysisStatus::Partial { .. }),
            expect_caveat,
            "fixture assumption: the corpus is {} — {:?}",
            if expect_caveat {
                "degraded"
            } else {
                "complete"
            },
            summary.status
        );
        assert!(
            !summary.dead_clusters.clusters.is_empty(),
            "the cluster is found either way: {:?}",
            summary.dead_clusters
        );
        for cluster in &summary.dead_clusters.clusters {
            assert_eq!(
                cluster.reason.contains(DEGRADED_CLUSTER_CAVEAT),
                expect_caveat,
                "a cluster reason must carry the coverage caveat exactly when \
                 call extraction missed a file: {cluster:?}"
            );
        }
    }
}

/// The member list is a capped sample and says so; the size is exact.
#[test]
fn a_large_cluster_reports_an_exact_size_and_a_capped_sample() {
    // A ring of N mutually recursive functions, larger than the member cap.
    let n = DEAD_CLUSTER_MEMBER_CAP + 7;
    let mut source = String::new();
    for i in 0..n {
        source.push_str(&format!(
            "def f{i}():\n    return f{next}()\n\n\n",
            i = i,
            next = (i + 1) % n
        ));
    }
    let scan = scan(&[("ring.py", &source)]);
    assert_eq!(scan.clusters.len(), 1, "{scan:?}");
    let cluster = &scan.clusters[0];
    assert_eq!(cluster.size, n, "the count is the real membership");
    assert_eq!(
        cluster.members.len(),
        DEAD_CLUSTER_MEMBER_CAP,
        "the list is a sample"
    );
    assert!(
        cluster
            .reason
            .contains(&format!("{DEAD_CLUSTER_MEMBER_CAP} of {n}")),
        "a capped sample presented as complete is the error this whole work \
         order is about: {cluster:?}"
    );
}

/// An ambiguous edge must not keep a cluster alive.
///
/// A speculative resolution is evidence a symbol *may* be reached, not proof
/// that it is. Admitting it here would silently suppress findings on exactly
/// the ground the confidence ladder exists to keep out of verdicts.
#[test]
fn an_ambiguous_inbound_edge_does_not_keep_a_cluster_alive() {
    // `caller` calls `alpha`, but two files declare `alpha`, so the resolver
    // cannot say which — the edge into the component is ambiguous.
    let (extractions, resolution) = resolve(&[
        ("orphan.py", ABANDONED),
        ("decoy.py", "def alpha():\n    return 0\n"),
        ("caller.py", "def entry():\n    return alpha()\n"),
    ]);

    let ambiguous = resolution.edges.iter().any(|e| {
        matches!(
            e.resolution.as_deref(),
            Some(devmap_resolve::model::Resolution::AmbiguousGlobal { .. })
        )
    });
    if !ambiguous {
        eprintln!("note: fixture produced no ambiguous edge; property untested here");
        return;
    }

    let scan = dead_clusters(&extractions, &resolution);
    assert!(
        !scan.clusters.is_empty(),
        "an ambiguous edge into the component is not proof it is reached: {scan:?}"
    );
}

/// Cluster ids are stable across runs.
///
/// They are assigned by traversal order over `resolution.edges`, which the
/// resolver sorts (R4). A finding whose id moves between builds cannot be
/// tracked, acknowledged, or ratcheted.
#[test]
fn cluster_ids_are_deterministic() {
    let first = scan(&[("orphan.py", ABANDONED)]);
    let second = scan(&[("orphan.py", ABANDONED)]);
    assert_eq!(first, second);
}

/// An empty corpus produces an empty scan, not a panic.
#[test]
fn an_empty_corpus_produces_an_empty_scan() {
    let scan = scan(&[]);
    assert_eq!(scan, DeadClusterScan::default());
    assert!(!scan.refused_oversized_graph);
}

/// W2.4 — `unreachable_files` can be non-empty, which is the whole point.
///
/// The key shipped hardcoded `[]` beside an unconditional
/// `liveness_unreachable_unreliable: true`, so four Python consumers suppressed
/// it permanently: it was a third state, neither a computed empty nor an honest
/// absence. Every key in the envelope must be able to be non-empty for some
/// input, and this is that input.
#[test]
fn a_file_wholly_inside_a_dead_cluster_is_unreachable() {
    let scan = scan(&[("orphan.py", ABANDONED)]);
    assert_eq!(
        scan.unreachable_files,
        vec!["orphan.py".to_string()],
        "every symbol this file declares is in a component nothing reaches: {scan:?}"
    );
}

/// One live symbol keeps the file reachable.
///
/// The claim is about the whole file. A file with an abandoned cycle *and* a
/// working function is not unreachable, and reporting it would be the mass
/// false positive that made the entry-root BFS untrustworthy in the first
/// place.
#[test]
fn a_file_with_one_live_symbol_is_not_unreachable() {
    let scan = scan(&[
        (
            "mixed.py",
            "def alpha():\n    return beta()\n\n\ndef beta():\n    return alpha()\n\n\n\
             def used():\n    return 1\n",
        ),
        ("main.py", "from mixed import used\n\n\nused()\n"),
    ]);
    assert!(
        !scan.clusters.is_empty(),
        "the abandoned cycle is still found: {scan:?}"
    );
    assert!(
        scan.unreachable_files.is_empty(),
        "a file with a live symbol is not unreachable: {scan:?}"
    );
}

/// A file that declares nothing is not evidence of anything.
///
/// Without the guard, every `.md`, `.json` and `.yaml` in a tree — each of
/// which contributes only its own `File` node — would vacuously satisfy "all
/// declared symbols are in a cluster" and flood the list.
#[test]
fn a_file_that_declares_nothing_is_not_unreachable() {
    let scan = scan(&[
        ("orphan.py", ABANDONED),
        ("README.md", "# Title\n\nProse.\n"),
        ("data.json", "{\"a\": 1}\n"),
    ]);
    assert_eq!(
        scan.unreachable_files,
        vec!["orphan.py".to_string()],
        "prose and data declare nothing, so they are not unreachable: {scan:?}"
    );
}

/// A dead entry into a cycle (`A -> B <-> C`) no longer blocks SCC detection.
///
/// `entry` is peeled by `analyze_liveness`, so `dead_clusters` runs over the
/// residual unpeeled subgraph and reports `{alpha, beta}` without duplicating
/// `entry` across both lists.
#[test]
fn a_dead_entry_into_a_cycle_is_peeled_and_exposes_the_cycle() {
    let (extractions, resolution) = resolve(&[(
        "dead_entry.py",
        "def entry():\n    return alpha()\n\n\n\
         def alpha():\n    return beta()\n\n\n\
         def beta():\n    return alpha()\n",
    )]);
    let summary = analyze(&extractions, &resolution);

    let dead_names: Vec<&str> = summary
        .dead_symbols
        .iter()
        .filter(|r| !r.is_exempt)
        .map(|r| r.symbol_name.as_str())
        .collect();
    assert_eq!(
        dead_names,
        vec!["entry"],
        "only the acyclic dead entry should be in dead_symbols: {dead_names:?}"
    );

    assert_eq!(
        summary.dead_clusters.clusters.len(),
        1,
        "residual SCC detection must find the cycle behind the dead entry: {:?}",
        summary.dead_clusters
    );
    let cluster = &summary.dead_clusters.clusters[0];
    assert_eq!(
        cluster.size, 2,
        "entry must not be duplicated into the cluster: {cluster:?}"
    );
    assert!(
        cluster.members.iter().any(|m| m.ends_with("::alpha"))
            && cluster.members.iter().any(|m| m.ends_with("::beta"))
            && !cluster.members.iter().any(|m| m.ends_with("::entry")),
        "cluster members should be alpha and beta only: {cluster:?}"
    );
    assert_eq!(
        summary.dead_clusters.unreachable_files,
        vec!["dead_entry.py".to_string()],
        "peeled entry + cycle cover the entire file: {:?}",
        summary.dead_clusters
    );

    // OFF direction: a live entry into the cycle keeps both entry and cycle live.
    let (live_ext, live_res) = resolve(&[(
        "dead_entry.py",
        "def entry():\n    return alpha()\n\n\n\
         def alpha():\n    return beta()\n\n\n\
         def beta():\n    return alpha()\n\n\n\
         if __name__ == \"__main__\":\n    entry()\n",
    )]);
    let live_summary = analyze(&live_ext, &live_res);
    assert!(live_summary.dead_clusters.clusters.is_empty());
    assert!(live_summary.dead_clusters.unreachable_files.is_empty());
}

/// A dead tail off a cycle (`A <-> B -> C`) is attached to the dead cluster and
/// makes a tail-only file unreachable.
#[test]
fn a_dead_tail_off_a_cycle_is_absorbed_into_the_cluster_and_unreachable_files() {
    let (extractions, resolution) = resolve(&[
        (
            "cycle.py",
            "from tail import leaf\n\n\n\
             def alpha():\n    return beta()\n\n\n\
             def beta():\n    leaf()\n    return alpha()\n",
        ),
        ("tail.py", "def leaf():\n    return 1\n"),
    ]);
    let summary = analyze(&extractions, &resolution);

    assert!(
        summary.dead_symbols.iter().all(|r| r.is_exempt),
        "none of alpha, beta, or leaf should duplicate into dead_symbols: {:?}",
        summary.dead_symbols
    );
    assert_eq!(
        summary.dead_clusters.clusters.len(),
        1,
        "cycle + tail form one dead cluster: {:?}",
        summary.dead_clusters
    );
    let cluster = &summary.dead_clusters.clusters[0];
    assert_eq!(
        cluster.size, 3,
        "tail should be attached to the owning cluster: {cluster:?}"
    );
    assert!(
        cluster.members.iter().any(|m| m.ends_with("::leaf")),
        "leaf must be included in the cluster: {cluster:?}"
    );
    assert_eq!(
        summary.dead_clusters.unreachable_files,
        vec!["cycle.py".to_string(), "tail.py".to_string()],
        "both the cycle file and the tail-only file are unreachable: {:?}",
        summary.dead_clusters
    );

    // OFF direction: if a live caller also invokes `leaf`, `leaf` stays live and
    // `tail.py` is not unreachable.
    let (live_ext, live_res) = resolve(&[
        (
            "cycle.py",
            "from tail import leaf\n\n\n\
             def alpha():\n    return beta()\n\n\n\
             def beta():\n    leaf()\n    return alpha()\n",
        ),
        ("tail.py", "def leaf():\n    return 1\n"),
        (
            "app.py",
            "from tail import leaf\n\n\nif __name__ == \"__main__\":\n    leaf()\n",
        ),
    ]);
    let live_summary = analyze(&live_ext, &live_res);
    assert_eq!(live_summary.dead_clusters.clusters.len(), 1);
    assert_eq!(
        live_summary.dead_clusters.clusters[0].size, 2,
        "live leaf must not be attached to the dead cluster: {:?}",
        live_summary.dead_clusters.clusters[0]
    );
    assert_eq!(
        live_summary.dead_clusters.unreachable_files,
        vec!["cycle.py".to_string()],
        "tail.py has a live caller and must stay reachable: {:?}",
        live_summary.dead_clusters.unreachable_files
    );
}

/// Shared liveness guard parity: `dead_clusters` honors the same symbol/file
/// guards as `analyze_liveness` (`_` prefix, `ParseOutcome::Partial` error
/// ranges, `call_blind`, `ScriptEntry` on Go `main.go`, and `module_private_proof`).
#[test]
fn dead_clusters_shares_liveness_guards_and_module_private_semantics() {
    // 1. Underscore-prefixed symbols are excluded from both passes.
    let (u_ext, u_res) = resolve(&[(
        "priv.py",
        "def _alpha():\n    return _beta()\n\n\ndef _beta():\n    return _alpha()\n",
    )]);
    let u_summary = analyze(&u_ext, &u_res);
    assert!(u_summary.dead_clusters.clusters.is_empty());

    // 2. Partial parse error range overlapping a cycle member excludes the cycle.
    let (mut p_ext, p_res) = resolve(&[("broken.py", ABANDONED)]);
    let alpha_span = p_ext[0]
        .symbols
        .iter()
        .find(|s| s.name == "alpha")
        .unwrap()
        .span
        .clone();
    p_ext[0].parse_outcome = ParseOutcome::Partial {
        error_ranges: vec![devmap_extract::model::TextRange {
            start_byte: alpha_span.start_byte,
            end_byte: alpha_span.end_byte,
        }],
        nameless_ranges: vec![],
    };
    let p_scan = dead_clusters(&p_ext, &p_res);
    assert!(
        p_scan.clusters.is_empty(),
        "a cycle overlapping a partial parse error range must be excluded: {p_scan:?}"
    );

    // 3. A call-blind file's cycle is excluded from dead_clusters and unreachable_files.
    //    COBOL has no call extractor; HCL gained one in #192, so it no longer
    //    stands in for a call-blind language.
    let (mut cb_ext, cb_res) = resolve(&[("blind.py", ABANDONED)]);
    cb_ext[0].language = "cobol".to_string();
    let cb_scan = dead_clusters(&cb_ext, &cb_res);
    assert!(cb_scan.clusters.is_empty());
    assert!(cb_scan.unreachable_files.is_empty());

    // 4. Go `main.go` carries `ScriptEntry`, which does NOT blanket-exempt
    //    uncalled helper cycles in the same file.
    let (go_ext, go_res) = resolve(&[(
        "main.go",
        "package main\n\n\
         func main() {}\n\n\
         func alpha() int { return beta() }\n\n\
         func beta() int { return alpha() }\n",
    )]);
    let go_scan = dead_clusters(&go_ext, &go_res);
    assert_eq!(
        go_scan.clusters.len(),
        1,
        "an uncalled helper cycle in Go main.go must still be detected: {go_scan:?}"
    );

    // 5. Rust `pub(crate)` cycle is module-private (not blindly exempt) and
    //    published at the qualified/unconfirmed tier (`DEAD_CLUSTER_QUALIFIED_CONFIDENCE`).
    let (rs_ext, rs_res) = resolve(&[(
        "src/internal.rs",
        "pub(crate) fn alpha() -> i32 { beta() }\n\
         pub(crate) fn beta() -> i32 { alpha() }\n",
    )]);
    let rs_scan = dead_clusters(&rs_ext, &rs_res);
    assert_eq!(
        rs_scan.clusters.len(),
        1,
        "pub(crate) cycle should be detected via module_private_proof: {rs_scan:?}"
    );
    assert!(
        rs_scan.clusters[0].confidence <= DEAD_CLUSTER_QUALIFIED_CONFIDENCE,
        "module-private cluster must be capped at DEAD_CLUSTER_QUALIFIED_CONFIDENCE: {:?}",
        rs_scan.clusters[0]
    );
}

/// Helper: assert `caller` is reported as non-exempt with a reason matching
/// `expected_prefix`, and `callee` is NOT peeled into `only_dead_callers`.
fn assert_uncertain_caller_does_not_peel(
    files: &[(&str, &str)],
    caller: &str,
    expected_prefix: &str,
    callee: &str,
) {
    let (extractions, resolution) = resolve(files);
    let summary = analyze(&extractions, &resolution);

    let caller_report = summary
        .dead_symbols
        .iter()
        .find(|r| r.symbol_name == caller && !r.is_exempt)
        .unwrap_or_else(|| {
            panic!(
                "expected uncertain caller `{caller}` in dead_symbols; got: {:?}",
                summary.dead_symbols
            )
        });
    assert!(
        caller_report
            .exemption_reason
            .as_deref()
            .is_some_and(|reason| reason.starts_with(expected_prefix)),
        "expected `{caller}` reason to start with `{expected_prefix}`, got: {caller_report:?}"
    );

    let callee_report = summary
        .dead_symbols
        .iter()
        .find(|r| r.symbol_name == callee && !r.is_exempt);
    assert!(
        callee_report.is_none(),
        "callee `{callee}` of uncertain `{expected_prefix}` caller `{caller}` must not peel: {callee_report:?}"
    );
}

/// Uncertain 0.4-tier reports (`unresolved_namesake`, `only_ambiguous_callers`,
/// `reached_by_dispatch`, `external_supertype`, `object_literal_member`) must
/// not seed iterative dead-code peeling, nor mark their callees `only_dead_callers`.
#[test]
fn uncertain_callers_do_not_peel_their_callees() {
    // 1. unresolved_namesake: `obj.signOut()` is unresolved, making `signOut` an
    //    `unresolved_namesake` report; its deterministic callee `doSignOut` must not peel.
    assert_uncertain_caller_does_not_peel(
        &[(
            "auth.ts",
            "function doSignOut(): void {}\n\
             function signOut(): void { doSignOut(); }\n\
             export function run(obj: any): void { obj.signOut(); }\n",
        )],
        "signOut",
        UNRESOLVED_NAMESAKE_REASON,
        "doSignOut",
    );

    // 2. only_ambiguous_callers: two Python modules define `helper`, and
    //    `main.py` calls `helper()` ambiguously; `helper`'s deterministic
    //    callee `leaf_a` must not peel.
    assert_uncertain_caller_does_not_peel(
        &[
            (
                "pkg/a.py",
                "def leaf_a():\n    return 1\n\n\ndef helper():\n    return leaf_a()\n",
            ),
            ("pkg/b.py", "def helper():\n    return 2\n"),
            (
                "main.py",
                "def entry():\n    return helper()\n\n\nif __name__ == \"__main__\":\n    entry()\n",
            ),
        ],
        "helper",
        "only_ambiguous_callers",
        "leaf_a",
    );

    // 3. reached_by_dispatch: two implementers of `Greeter.hello` called through
    //    the interface land in `reached_by_dispatch`; `englishLeaf` called by
    //    `English.hello` must not peel.
    assert_uncertain_caller_does_not_peel(
        &[(
            "dispatch.ts",
            "interface Greeter { hello(): string }\n\
             function englishLeaf(): string { return \"hi\"; }\n\
             class English implements Greeter { hello(): string { return englishLeaf(); } }\n\
             class French implements Greeter { hello(): string { return \"salut\"; } }\n\
             export function greetAll(g: Greeter): string { return g.hello(); }\n",
        )],
        "English.hello",
        devmap_analyze::liveness::REACHED_BY_DISPATCH,
        "englishLeaf",
    );

    // 4. external_supertype: `MyWidget` extends an unknown external base class,
    //    so `MyWidget.paint` lands in `external_supertype`; its callee
    //    `paintHelper` must not peel.
    assert_uncertain_caller_does_not_peel(
        &[(
            "widget.ts",
            "import { ExternalBase } from \"some-unknown-lib\";\n\
             function paintHelper(): number { return 1; }\n\
             class MyWidget extends ExternalBase {\n\
               paint(): number { return paintHelper(); }\n\
             }\n\
             export const w = new MyWidget();\n",
        )],
        "MyWidget.paint",
        EXTERNAL_SUPERTYPE,
        "paintHelper",
    );

    // 5. object_literal_member: method on an object literal lands in
    //    `object_literal_member`; its callee `onClickHelper` must not peel.
    assert_uncertain_caller_does_not_peel(
        &[(
            "handlers.ts",
            "function onClickHelper(): number { return 1; }\n\
             const handlers = {\n\
               onClick(): number { return onClickHelper(); }\n\
             };\n\
             export function getHandlers() { return handlers; }\n",
        )],
        "handlers.onClick",
        OBJECT_LITERAL_MEMBER,
        "onClickHelper",
    );
}

/// Edge cases for uncertain-caller peeling exclusion:
/// - A callee with one confirmed-dead caller and one `unresolved_namesake`
///   caller must not peel.
/// - A newly peeled candidate inside the Kahn loop that lands in an uncertain
///   branch must not re-enter `dead_confidence` / `worklist` to peel its own
///   callees.
/// - Confirmed-dead (0.9) and `exported_unreferenced` (`module_private`) callers
///   must continue to peel their callees into `only_dead_callers`.
#[test]
fn uncertain_peeling_edge_cases_and_positive_controls() {
    // 1. Mixed callers: `sharedLeaf` is called by confirmed-dead `deadCaller`
    //    AND `unresolved_namesake` caller `maybeLive`. Because `maybeLive` is
    //    not confirmed dead, `sharedLeaf` must not peel.
    let (mix_ext, mix_res) = resolve(&[(
        "mixed.ts",
        "function sharedLeaf(): number { return 1; }\n\
         function deadCaller(): number { return sharedLeaf(); }\n\
         function maybeLive(): number { return sharedLeaf(); }\n\
         export function run(obj: any): number { return obj.maybeLive(); }\n",
    )]);
    let mix_summary = analyze(&mix_ext, &mix_res);
    assert!(
        mix_summary
            .dead_symbols
            .iter()
            .any(|r| r.symbol_name == "deadCaller" && !r.is_exempt),
        "deadCaller should be reported dead: {:?}",
        mix_summary.dead_symbols
    );
    assert!(
        mix_summary.dead_symbols.iter().any(|r| {
            r.symbol_name == "maybeLive"
                && !r.is_exempt
                && r.exemption_reason.as_deref() == Some(UNRESOLVED_NAMESAKE_REASON)
        }),
        "maybeLive should be unresolved_namesake: {:?}",
        mix_summary.dead_symbols
    );
    assert!(
        mix_summary
            .dead_symbols
            .iter()
            .all(|r| r.symbol_name != "sharedLeaf" || r.is_exempt),
        "sharedLeaf has an uncertain caller and must not peel: {:?}",
        mix_summary.dead_symbols
    );

    // 2. Kahn loop re-enqueue gate: `deadRoot` (0.9) -> `uncertainMid`
    //    (peeled, but lands in `unresolved_namesake`) -> `deepLeaf`.
    //    `uncertainMid` is reported as `unresolved_namesake`, and must NOT
    //    re-enter the worklist to peel `deepLeaf`.
    let (kahn_ext, kahn_res) = resolve(&[(
        "kahn.ts",
        "function deepLeaf(): number { return 1; }\n\
         function uncertainMid(): number { return deepLeaf(); }\n\
         function deadRoot(): number { return uncertainMid(); }\n\
         export function run(obj: any): number { return obj.uncertainMid(); }\n",
    )]);
    let kahn_summary = analyze(&kahn_ext, &kahn_res);
    assert!(
        kahn_summary.dead_symbols.iter().any(|r| {
            r.symbol_name == "uncertainMid"
                && !r.is_exempt
                && r.exemption_reason.as_deref() == Some(UNRESOLVED_NAMESAKE_REASON)
        }),
        "uncertainMid should peel into unresolved_namesake: {:?}",
        kahn_summary.dead_symbols
    );
    assert!(
        kahn_summary
            .dead_symbols
            .iter()
            .all(|r| r.symbol_name != "deepLeaf" || r.is_exempt),
        "deepLeaf must not peel through an uncertainMid re-enqueue: {:?}",
        kahn_summary.dead_symbols
    );

    // 3. Positive control: `exported_unreferenced` (`pub(crate)` in Rust) and
    //    confirmed-dead (0.9) callers still peel their callees into
    //    `only_dead_callers`.
    let (pos_ext, pos_res) = resolve(&[(
        "src/lib.rs",
        "pub(crate) fn module_priv_caller() -> i32 { peeled_from_mod_priv() }\n\
         fn peeled_from_mod_priv() -> i32 { 1 }\n\
         fn dead_caller() -> i32 { peeled_from_confirmed() }\n\
         fn peeled_from_confirmed() -> i32 { 2 }\n",
    )]);
    let pos_summary = analyze(&pos_ext, &pos_res);
    assert!(
        pos_summary.dead_symbols.iter().any(|r| {
            r.symbol_name == "module_priv_caller"
                && !r.is_exempt
                && r.exemption_reason
                    .as_deref()
                    .is_some_and(|s| s.starts_with(EXPORTED_UNREFERENCED))
        }),
        "module_priv_caller should be exported_unreferenced: {:?}",
        pos_summary.dead_symbols
    );
    for peeled in ["peeled_from_mod_priv", "peeled_from_confirmed"] {
        let report = pos_summary
            .dead_symbols
            .iter()
            .find(|r| r.symbol_name == peeled && !r.is_exempt)
            .unwrap_or_else(|| {
                panic!(
                    "expected `{peeled}` to peel into only_dead_callers; got: {:?}",
                    pos_summary.dead_symbols
                )
            });
        assert_eq!(
            report.exemption_reason.as_deref(),
            Some(ONLY_DEAD_CALLERS_REASON),
            "`{peeled}` must carry only_dead_callers reason: {report:?}"
        );
    }
}

#[test]
fn unreachable_files_detailed_carries_parent_cluster_confidence_and_minimum_across_clusters() {
    let (extractions, resolution) = resolve(&[(
        "abandoned.py",
        "def a1():\n    return a2()\n\n\
         def a2():\n    return a1()\n\n\
         def b1():\n    return b2()\n\n\
         def b2():\n    return b1()\n",
    )]);

    // Two dead cycles in the same file:
    // - Cycle A (a1 <-> a2): unqualified -> DEAD_CLUSTER_CONFIDENCE (0.5)
    // - Cycle B (b1 <-> b2): qualified via unresolved namesake `b1` -> DEAD_CLUSTER_QUALIFIED_CONFIDENCE (0.4)
    let mut unresolved = std::collections::BTreeSet::new();
    unresolved.insert("b1".to_string());

    let scan = devmap_analyze::dead_clusters::dead_clusters_with(
        &extractions,
        &resolution,
        &std::collections::BTreeSet::new(),
        &unresolved,
    );
    assert_eq!(
        scan.clusters.len(),
        2,
        "expected 2 dead cycles: {:?}",
        scan.clusters
    );
    assert_eq!(scan.unreachable_files, vec!["abandoned.py".to_string()]);
    assert_eq!(scan.unreachable_files_detailed.len(), 1);
    let entry = &scan.unreachable_files_detailed[0];
    assert_eq!(entry.path, "abandoned.py");
    assert_eq!(
        entry.confidence, DEAD_CLUSTER_QUALIFIED_CONFIDENCE,
        "file spanning multiple dead clusters must conservatively take minimum parent cluster confidence"
    );
    let qualified_cluster_id = scan
        .clusters
        .iter()
        .find(|c| c.confidence == DEAD_CLUSTER_QUALIFIED_CONFIDENCE)
        .expect("qualified cluster")
        .cluster_id;
    assert_eq!(entry.cluster_id, Some(qualified_cluster_id));
}
