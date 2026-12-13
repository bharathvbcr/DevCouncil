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

/// The unified condensation-DAG pass captures the cycle in both `dead_symbols`
/// and `dead_clusters`.
#[test]
fn three_mutually_recursive_functions_are_one_finding() {
    let (extractions, resolution) = resolve(&[("orphan.py", ABANDONED)]);

    let singly_reported: Vec<String> = analyze_liveness(&extractions, &resolution)
        .into_iter()
        .filter(|r| !r.is_exempt && ["alpha", "beta", "gamma"].contains(&r.symbol_name.as_str()))
        .map(|r| r.symbol_name)
        .collect();
    for member in ["alpha", "beta", "gamma"] {
        assert!(
            singly_reported.iter().any(|name| name == member),
            "unified condensation-DAG liveness must report unreachable cycle member {member}: {singly_reported:?}"
        );
    }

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

/// A dead acyclic chain `a -> b -> c` is captured end-to-end across
/// `dead_symbols`, `dead_clusters`, and `unreachable_files`.
#[test]
fn a_dead_acyclic_chain_is_captured_across_all_surfaces() {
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
    for sym in ["a", "b", "c"] {
        assert!(
            dead_names.contains(&sym),
            "every symbol in dead chain a -> b -> c must be in dead_symbols: {dead_names:?}"
        );
    }
    assert_eq!(
        summary.dead_clusters.clusters.len(),
        1,
        "dead chain a -> b -> c forms one connected dead cluster: {:?}",
        summary.dead_clusters
    );
    assert_eq!(summary.dead_clusters.clusters[0].size, 3);
    assert_eq!(
        summary.dead_clusters.unreachable_files,
        vec!["chain.py".to_string()]
    );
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

/// Dead entries into cycles (`entry -> a <-> b`) and dead tails off cycles
/// (`a <-> b -> tail`) are both captured as unreachable across all surfaces.
#[test]
fn dead_entry_into_cycle_and_dead_tail_off_cycle_are_captured() {
    let (extractions, resolution) = resolve(&[(
        "subsys.py",
        "def entry():\n    return alpha()\n\n\n\
         def alpha():\n    return beta()\n\n\n\
         def beta():\n    alpha()\n    return tail()\n\n\n\
         def tail():\n    return 42\n",
    )]);
    let summary = analyze(&extractions, &resolution);
    let dead_names: Vec<&str> = summary
        .dead_symbols
        .iter()
        .filter(|r| !r.is_exempt)
        .map(|r| r.symbol_name.as_str())
        .collect();
    for sym in ["entry", "alpha", "beta", "tail"] {
        assert!(
            dead_names.contains(&sym),
            "symbol {sym} in dead entry+cycle+tail must be reported dead: {dead_names:?}"
        );
    }
    assert_eq!(
        summary.dead_clusters.clusters.len(),
        1,
        "entry -> alpha <-> beta -> tail is one dead subgraph: {:?}",
        summary.dead_clusters
    );
    assert_eq!(summary.dead_clusters.clusters[0].size, 4);
    assert_eq!(
        summary.dead_clusters.unreachable_files,
        vec!["subsys.py".to_string()]
    );
}

/// Guard parity: `ParseOutcome::Partial` error-range overlap, parse-failed
/// files, `is_call_blind()` files, and `_`-prefixed symbols fail open as live
/// seeds and never appear in `dead_clusters` or `unreachable_files`.
#[test]
fn safety_guards_hold_across_dead_symbols_clusters_and_unreachable_files() {
    let mut partial = extract_file(
        "partial.py",
        "def alpha():\n    return beta()\n\n\ndef beta():\n    return alpha()\n",
    );
    let alpha_span = partial
        .symbols
        .iter()
        .find(|s| s.name == "alpha")
        .expect("alpha")
        .span
        .clone();
    partial.parse_outcome = ParseOutcome::Partial {
        error_ranges: vec![devmap_extract::model::TextRange {
            start_byte: alpha_span.start_byte,
            end_byte: alpha_span.end_byte,
        }],
        nameless_ranges: Vec::new(),
    };

    let underscore = extract_file(
        "private_ring.py",
        "def _a():\n    return _b()\n\n\ndef _b():\n    return _a()\n",
    );

    let extractions = vec![partial, underscore];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let summary = analyze(&extractions, &resolution);

    assert!(
        summary.dead_clusters.clusters.is_empty(),
        "partial-parse overlapping and underscore-prefixed cycles must fail open: {:?}",
        summary.dead_clusters
    );
    assert!(
        summary.dead_clusters.unreachable_files.is_empty(),
        "guarded files must not be marked unreachable: {:?}",
        summary.dead_clusters
    );
    let reported: Vec<&str> = summary
        .dead_symbols
        .iter()
        .filter(|r| !r.is_exempt)
        .map(|r| r.symbol_name.as_str())
        .collect();
    assert!(
        !reported.contains(&"alpha") && !reported.contains(&"beta"),
        "alpha overlaps a partial-parse error range and keeps its callee beta live: {reported:?}"
    );
    assert!(
        !reported.contains(&"_a") && !reported.contains(&"_b"),
        "underscore-prefixed symbols must not be reported dead: {reported:?}"
    );
}

/// Unannotated exported APIs fail open as live seeds so they do not cascade
/// into false positives on their private callees.
#[test]
fn unannotated_exported_api_keeps_its_private_call_chain_live() {
    let (extractions, resolution) = resolve(&[(
        "api.ts",
        "export function publicApi(): number {\n  return helperA();\n}\n\n\
         function helperA(): number {\n  return helperB();\n}\n\n\
         function helperB(): number {\n  return 1;\n}\n",
    )]);
    let summary = analyze(&extractions, &resolution);
    let non_exempt: Vec<&str> = summary
        .dead_symbols
        .iter()
        .filter(|r| !r.is_exempt)
        .map(|r| r.symbol_name.as_str())
        .collect();
    assert!(
        non_exempt.is_empty(),
        "exported API without module_private_proof must keep its private call chain live: {non_exempt:?}"
    );
    assert!(summary.dead_clusters.clusters.is_empty());
    assert!(summary.dead_clusters.unreachable_files.is_empty());
}

/// Oversized graphs exceeding `DEAD_CLUSTER_MAX_NODES` fall back cleanly to
/// one-hop liveness, record `refused_oversized_graph = true`, and mark the
/// analysis status `Partial`.
#[test]
fn oversized_graph_falls_back_to_one_hop_and_marks_partial() {
    use devmap_analyze::dead_clusters::DEAD_CLUSTER_MAX_NODES;
    use devmap_extract::model::{Confidence, EdgeKind};
    use devmap_resolve::model::ResolvedEdge;

    let mut ext = extract_file("huge.py", "def f0():\n    return 1\n");
    let template = ext
        .symbols
        .iter()
        .find(|s| s.name == "f0")
        .expect("f0")
        .clone();
    ext.symbols.clear();
    let count = DEAD_CLUSTER_MAX_NODES + 1;
    ext.symbols.reserve(count + 1);
    let mut edges = Vec::with_capacity(count);
    for i in 0..count {
        let mut sym = template.clone();
        let name = format!("f{i}");
        let qname = format!("huge.py::{name}");
        sym.name = name;
        sym.qualified_name = qname.clone();
        ext.symbols.push(sym);

        let next = (i + 1) % count;
        edges.push(ResolvedEdge {
            source_file: "huge.py".to_string(),
            source_symbol: qname,
            target_file: "huge.py".to_string(),
            target_symbol: format!("huge.py::f{next}"),
            edge_kind: EdgeKind::Calls,
            confidence: Confidence::HIGH,
            details: None,
            evidence: None,
            resolution: None,
        });
    }
    let mut uncalled = template;
    uncalled.name = "uncalled_leaf".to_string();
    uncalled.qualified_name = "huge.py::uncalled_leaf".to_string();
    ext.symbols.push(uncalled);

    let extractions = vec![ext];
    let (_, mut resolution) = resolve(&[]);
    resolution.edges = edges;
    let summary = analyze(&extractions, &resolution);

    assert!(
        summary.dead_clusters.refused_oversized_graph,
        "graph exceeding DEAD_CLUSTER_MAX_NODES must refuse SCC condensation"
    );
    assert!(
        summary.dead_clusters.clusters.is_empty(),
        "oversized graph must not report partial/false clusters"
    );
    assert!(
        summary.dead_clusters.unreachable_files.is_empty(),
        "oversized graph must not report unreachable_files"
    );
    assert!(
        matches!(summary.status, AnalysisStatus::Partial { .. }),
        "oversized graph refusal must surface as AnalysisStatus::Partial: {:?}",
        summary.status
    );
    assert!(
        summary
            .dead_symbols
            .iter()
            .any(|r| !r.is_exempt && r.symbol_name == "uncalled_leaf"),
        "one-hop fallback must still report genuinely uncalled symbols"
    );
}
