use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use devmap_analyze::dead_clusters::dead_clusters_with;
use devmap_analyze::{
    extract_unwired_repo_summary, group_clones_with_options, merge_partitioned_dead_clusters,
    summarize_repo_scc, unwired_candidates, unwired_candidates_from_summaries, CloneCandidate,
    CloneGroupOptions, CloneSignatureFilter, DeadClusterReport, RepoSccSummary,
    StreamingCloneAggregator, TestReachability, UnwiredFileSummary, DEAD_CLUSTER_CAP,
    DEAD_CLUSTER_QUALIFIED_CONFIDENCE,
};
use devmap_extract::model::{
    Confidence, EdgeKind, ExtractedSymbol, Extraction, Span, SymbolKind, SHINGLE_SKETCH_LEN,
};
use devmap_resolve::model::{LangFamily, Resolution, ResolutionResult, ResolvedEdge};

fn normalize_clusters(clusters: &[DeadClusterReport]) -> Vec<DeadClusterReport> {
    clusters
        .iter()
        .cloned()
        .enumerate()
        .map(|(idx, mut c)| {
            c.cluster_id = idx as u32;
            c
        })
        .collect()
}

fn make_symbol(name: &str, qualified_name: &str, kind: SymbolKind) -> ExtractedSymbol {
    ExtractedSymbol {
        name: name.to_string(),
        qualified_name: qualified_name.to_string(),
        kind,
        span: Span {
            start_byte: 0,
            end_byte: 100,
        },
        is_exported: false,
        docstring: None,
        signature: None,
        parent_symbol: None,
        body_signature: None,
        declaration_hash: None,
        return_type: None,
        php_namespace: None,
        is_test_scoped: false,
        is_declaration: false,
    }
}

fn make_extraction(file: &str, symbols: Vec<ExtractedSymbol>) -> Extraction {
    let mut ext: Extraction = serde_json::from_value(serde_json::json!({
        "file_path": file,
        "language": "rust",
        "content_hash": 0,
        "symbols": [],
        "imports": [],
        "calls": [],
        "exports": [],
        "references": [],
        "routes": [],
        "wiring": [],
        "diagnostics": [],
        "parse_outcome": "Clean",
        "engine": {"TreeSitter": {"grammar": "rust", "grammar_version": 1}}
    }))
    .expect("synthetic extraction");
    ext.symbols = symbols;
    ext
}

fn make_call_edge(
    source_file: &str,
    source_symbol: &str,
    target_file: &str,
    target_symbol: &str,
    confidence: f32,
) -> ResolvedEdge {
    ResolvedEdge {
        source_file: source_file.to_string(),
        source_symbol: source_symbol.to_string(),
        target_file: target_file.to_string(),
        target_symbol: target_symbol.to_string(),
        edge_kind: EdgeKind::Calls,
        confidence: Confidence(confidence),
        resolution: None,
        access_mode: None,
        details: None,
        evidence: None,
    }
}

fn make_import_edge(source_file: &str, target_file: &str) -> ResolvedEdge {
    ResolvedEdge {
        source_file: source_file.to_string(),
        source_symbol: source_file.to_string(),
        target_file: target_file.to_string(),
        target_symbol: target_file.to_string(),
        edge_kind: EdgeKind::Imports,
        confidence: Confidence::DETERMINISTIC,
        resolution: None,
        access_mode: None,
        details: None,
        evidence: None,
    }
}

fn make_resolution(edges: Vec<ResolvedEdge>) -> ResolutionResult {
    ResolutionResult {
        edges,
        receiver_types: BTreeMap::new(),
        reexport_chains: BTreeMap::new(),
        unresolved: Vec::new(),
    }
}

fn run_partitioned_vs_monolithic(
    repos: &[(&str, Vec<Extraction>, ResolutionResult)],
    cross_repo_edges: &[ResolvedEdge],
    exempt: &BTreeSet<String>,
    unresolved_names: &BTreeSet<String>,
) -> (
    devmap_analyze::DeadClusterScan,
    devmap_analyze::DeadClusterScan,
) {
    // 1. Monolithic baseline.
    let mut all_extractions = Vec::new();
    let mut all_edges = Vec::new();
    for (_, exts, res) in repos {
        all_extractions.extend(exts.iter().cloned());
        all_edges.extend(res.edges.iter().cloned());
    }
    all_edges.extend(cross_repo_edges.iter().cloned());
    let mono_res = make_resolution(all_edges);
    let mono = dead_clusters_with(&all_extractions, &mono_res, exempt, unresolved_names);

    // 2. Partitioned SCC summary + quotient merge.
    let mut inbound_by_repo: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut outbound_by_repo: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for edge in cross_repo_edges {
        if let Some((src_repo, _)) = edge.source_symbol.split_once("::") {
            outbound_by_repo
                .entry(src_repo.to_string())
                .or_default()
                .insert(edge.source_symbol.clone());
        }
        if let Some((tgt_repo, _)) = edge.target_symbol.split_once("::") {
            inbound_by_repo
                .entry(tgt_repo.to_string())
                .or_default()
                .insert(edge.target_symbol.clone());
        }
    }

    let mut summaries = Vec::new();
    for (repo, exts, res) in repos {
        let inbound = inbound_by_repo.get(*repo).cloned().unwrap_or_default();
        let outbound = outbound_by_repo.get(*repo).cloned().unwrap_or_default();
        summaries.push(summarize_repo_scc(
            repo,
            exts,
            res,
            exempt,
            unresolved_names,
            &inbound,
            &outbound,
            400_000,
        ));
    }
    let part = merge_partitioned_dead_clusters(&summaries, cross_repo_edges, 400_000);
    (mono, part)
}

#[test]
fn partitioned_scc_matches_monolithic_across_complex_multi_repo_shapes() {
    // Repo A:
    // - main (entry, excluded) -> live_entry -> (cross-repo) repo_b::live_cycle_1
    // - cross_dead_1 -> internal_helper -> (cross-repo) repo_b::cross_dead_2
    // - dead_cycle_a1 <-> dead_cycle_a2 -> (cross-repo) repo_b::dead_tail
    // - unused_export -> (cross-repo) repo_b::peeled_cycle_1
    // - ambig_cycle_1 <-> ambig_cycle_2 (qualified via 0.4 confidence edge)
    // - test_only_1 <-> test_only_2 (reached by local test & cross-repo test)
    let mut main_sym = make_symbol("main", "repo_a::main", SymbolKind::Function);
    main_sym.is_exported = true;
    let mut t_local_sym = make_symbol("t_local", "repo_a::t_local", SymbolKind::Function);
    t_local_sym.is_test_scoped = true;

    let repo_a_exts = vec![
        make_extraction(
            "repo_a/src/main.rs",
            vec![
                main_sym,
                make_symbol("live_entry", "repo_a::live_entry", SymbolKind::Function),
            ],
        ),
        make_extraction(
            "repo_a/src/dead_mod.rs",
            vec![
                make_symbol("cross_dead_1", "repo_a::cross_dead_1", SymbolKind::Function),
                make_symbol(
                    "internal_helper",
                    "repo_a::internal_helper",
                    SymbolKind::Function,
                ),
            ],
        ),
        make_extraction(
            "repo_a/src/cycle_mod.rs",
            vec![
                make_symbol(
                    "dead_cycle_a1",
                    "repo_a::dead_cycle_a1",
                    SymbolKind::Function,
                ),
                make_symbol(
                    "dead_cycle_a2",
                    "repo_a::dead_cycle_a2",
                    SymbolKind::Function,
                ),
                make_symbol(
                    "unused_export",
                    "repo_a::unused_export",
                    SymbolKind::Function,
                ),
                make_symbol(
                    "ambig_cycle_1",
                    "repo_a::ambig_cycle_1",
                    SymbolKind::Function,
                ),
                make_symbol(
                    "ambig_cycle_2",
                    "repo_a::ambig_cycle_2",
                    SymbolKind::Function,
                ),
                make_symbol("test_only_1", "repo_a::test_only_1", SymbolKind::Function),
                make_symbol("test_only_2", "repo_a::test_only_2", SymbolKind::Function),
            ],
        ),
        make_extraction("repo_a/tests/unit_test.rs", vec![t_local_sym]),
    ];

    let repo_a_res = make_resolution(vec![
        make_call_edge(
            "repo_a/src/main.rs",
            "repo_a::main",
            "repo_a/src/main.rs",
            "repo_a::live_entry",
            1.0,
        ),
        make_call_edge(
            "repo_a/src/dead_mod.rs",
            "repo_a::cross_dead_1",
            "repo_a/src/dead_mod.rs",
            "repo_a::internal_helper",
            1.0,
        ),
        make_call_edge(
            "repo_a/src/cycle_mod.rs",
            "repo_a::dead_cycle_a1",
            "repo_a/src/cycle_mod.rs",
            "repo_a::dead_cycle_a2",
            1.0,
        ),
        make_call_edge(
            "repo_a/src/cycle_mod.rs",
            "repo_a::dead_cycle_a2",
            "repo_a/src/cycle_mod.rs",
            "repo_a::dead_cycle_a1",
            1.0,
        ),
        make_call_edge(
            "repo_a/src/cycle_mod.rs",
            "repo_a::ambig_cycle_1",
            "repo_a/src/cycle_mod.rs",
            "repo_a::ambig_cycle_2",
            1.0,
        ),
        make_call_edge(
            "repo_a/src/cycle_mod.rs",
            "repo_a::ambig_cycle_2",
            "repo_a/src/cycle_mod.rs",
            "repo_a::ambig_cycle_1",
            1.0,
        ),
        // Ambiguous edge at confidence == DEAD_CLUSTER_QUALIFIED_CONFIDENCE (0.4)
        ResolvedEdge {
            resolution: Some(Arc::new(Resolution::AmbiguousGlobal {
                candidates: Arc::from([
                    (
                        "repo_a/src/cycle_mod.rs".to_string(),
                        "repo_a::ambig_cycle_1".to_string(),
                    ),
                    (
                        "repo_a/src/other.rs".to_string(),
                        "repo_a::ambig_cycle_1".to_string(),
                    ),
                ]),
                family: LangFamily::Rust,
            })),
            ..make_call_edge(
                "repo_a/src/main.rs",
                "repo_a::live_entry",
                "repo_a/src/cycle_mod.rs",
                "repo_a::ambig_cycle_1",
                DEAD_CLUSTER_QUALIFIED_CONFIDENCE,
            )
        },
        make_call_edge(
            "repo_a/src/cycle_mod.rs",
            "repo_a::test_only_1",
            "repo_a/src/cycle_mod.rs",
            "repo_a::test_only_2",
            1.0,
        ),
        make_call_edge(
            "repo_a/src/cycle_mod.rs",
            "repo_a::test_only_2",
            "repo_a/src/cycle_mod.rs",
            "repo_a::test_only_1",
            1.0,
        ),
        make_call_edge(
            "repo_a/tests/unit_test.rs",
            "repo_a::t_local",
            "repo_a/src/cycle_mod.rs",
            "repo_a::test_only_1",
            1.0,
        ),
    ]);

    // Repo B:
    let repo_b_exts = vec![
        make_extraction(
            "repo_b/src/live.rs",
            vec![
                make_symbol("live_cycle_1", "repo_b::live_cycle_1", SymbolKind::Function),
                make_symbol("live_cycle_2", "repo_b::live_cycle_2", SymbolKind::Function),
            ],
        ),
        make_extraction(
            "repo_b/src/dead.rs",
            vec![
                make_symbol("cross_dead_2", "repo_b::cross_dead_2", SymbolKind::Function),
                make_symbol("dead_tail", "repo_b::dead_tail", SymbolKind::Function),
                make_symbol(
                    "peeled_cycle_1",
                    "repo_b::peeled_cycle_1",
                    SymbolKind::Function,
                ),
                make_symbol(
                    "peeled_cycle_2",
                    "repo_b::peeled_cycle_2",
                    SymbolKind::Function,
                ),
            ],
        ),
        make_extraction("repo_b/tests/cross_test.rs", {
            let mut t_cross = make_symbol("t_cross", "repo_b::t_cross", SymbolKind::Function);
            t_cross.is_test_scoped = true;
            vec![t_cross]
        }),
    ];

    let repo_b_res = make_resolution(vec![
        make_call_edge(
            "repo_b/src/live.rs",
            "repo_b::live_cycle_1",
            "repo_b/src/live.rs",
            "repo_b::live_cycle_2",
            1.0,
        ),
        make_call_edge(
            "repo_b/src/live.rs",
            "repo_b::live_cycle_2",
            "repo_b/src/live.rs",
            "repo_b::live_cycle_1",
            1.0,
        ),
        make_call_edge(
            "repo_b/src/dead.rs",
            "repo_b::peeled_cycle_1",
            "repo_b/src/dead.rs",
            "repo_b::peeled_cycle_2",
            1.0,
        ),
        make_call_edge(
            "repo_b/src/dead.rs",
            "repo_b::peeled_cycle_2",
            "repo_b/src/dead.rs",
            "repo_b::peeled_cycle_1",
            1.0,
        ),
    ]);

    let cross_repo_edges = vec![
        // Live cross-repo edge keeps repo_b::live_cycle alive
        make_call_edge(
            "repo_a/src/main.rs",
            "repo_a::live_entry",
            "repo_b/src/live.rs",
            "repo_b::live_cycle_1",
            1.0,
        ),
        // Cross-repo dead cycle through internal helper
        make_call_edge(
            "repo_a/src/dead_mod.rs",
            "repo_a::internal_helper",
            "repo_b/src/dead.rs",
            "repo_b::cross_dead_2",
            1.0,
        ),
        make_call_edge(
            "repo_b/src/dead.rs",
            "repo_b::cross_dead_2",
            "repo_a/src/dead_mod.rs",
            "repo_a::cross_dead_1",
            1.0,
        ),
        // Cross-repo dead tail behind dead_cycle_a
        make_call_edge(
            "repo_a/src/cycle_mod.rs",
            "repo_a::dead_cycle_a2",
            "repo_b/src/dead.rs",
            "repo_b::dead_tail",
            1.0,
        ),
        // Unused export peeling into local cycle
        make_call_edge(
            "repo_a/src/cycle_mod.rs",
            "repo_a::unused_export",
            "repo_b/src/dead.rs",
            "repo_b::peeled_cycle_1",
            1.0,
        ),
        // Cross-repo test caller reaching test_only cycle
        make_call_edge(
            "repo_b/tests/cross_test.rs",
            "repo_b::t_cross",
            "repo_a/src/cycle_mod.rs",
            "repo_a::test_only_2",
            1.0,
        ),
    ];

    let exempt = BTreeSet::from(["repo_a::main".to_string()]);
    let unresolved = BTreeSet::new();

    let (mono, part) = run_partitioned_vs_monolithic(
        &[
            ("repo_a", repo_a_exts, repo_a_res),
            ("repo_b", repo_b_exts, repo_b_res),
        ],
        &cross_repo_edges,
        &exempt,
        &unresolved,
    );

    assert_eq!(part.refused_oversized_graph, mono.refused_oversized_graph);
    assert_eq!(part.truncated_clusters, mono.truncated_clusters);
    assert_eq!(
        normalize_clusters(&part.clusters),
        normalize_clusters(&mono.clusters)
    );
    assert_eq!(part.unreachable_files, mono.unreachable_files);

    // Verify expected semantics directly:
    assert!(
        part.unreachable_files
            .contains(&"repo_a/src/dead_mod.rs".to_string()),
        "repo_a/src/dead_mod.rs should be unreachable: {:?}",
        part.unreachable_files
    );
    assert!(
        part.unreachable_files
            .contains(&"repo_b/src/dead.rs".to_string()),
        "repo_b/src/dead.rs should be unreachable: {:?}",
        part.unreachable_files
    );
    // Test-only cluster should have both local and cross-repo test callers (count == 2)
    let test_only = part
        .clusters
        .iter()
        .find(|c| c.members.contains(&"repo_a::test_only_1".to_string()))
        .expect("test_only cluster present");
    assert_eq!(
        test_only.test_reachability,
        Some(TestReachability::TestedOnly)
    );
    assert_eq!(test_only.test_caller_count, Some(2));

    // Ambiguous cluster must be qualified at DEAD_CLUSTER_QUALIFIED_CONFIDENCE (0.4)
    let ambig = part
        .clusters
        .iter()
        .find(|c| c.members.contains(&"repo_a::ambig_cycle_1".to_string()))
        .expect("ambig cluster present");
    assert!((ambig.confidence - DEAD_CLUSTER_QUALIFIED_CONFIDENCE).abs() < f32::EPSILON);
}

#[test]
fn partitioned_scc_respects_dead_cluster_cap_and_local_refusal() {
    // 60 dead 2-cycles across 2 repos (30 each) -> capped at DEAD_CLUSTER_CAP = 50.
    let mut repos = Vec::new();
    for r in 0..2 {
        let repo = if r == 0 { "repo_0" } else { "repo_1" };
        let mut syms = Vec::new();
        let mut edges = Vec::new();
        let file = format!("{repo}/src/cycles.rs");
        for i in 0..30 {
            let a = format!("{repo}::c{i:02}_a");
            let b = format!("{repo}::c{i:02}_b");
            syms.push(make_symbol("a", &a, SymbolKind::Function));
            syms.push(make_symbol("b", &b, SymbolKind::Function));
            edges.push(make_call_edge(&file, &a, &file, &b, 1.0));
            edges.push(make_call_edge(&file, &b, &file, &a, 1.0));
        }
        repos.push((
            repo,
            vec![make_extraction(&file, syms)],
            make_resolution(edges),
        ));
    }
    let (mono, part) =
        run_partitioned_vs_monolithic(&repos, &[], &BTreeSet::new(), &BTreeSet::new());
    assert_eq!(part.clusters.len(), DEAD_CLUSTER_CAP);
    assert_eq!(part.truncated_clusters, 10);
    assert_eq!(
        normalize_clusters(&part.clusters),
        normalize_clusters(&mono.clusters)
    );
    assert_eq!(part.truncated_clusters, mono.truncated_clusters);

    // Single-repo local cap refusal must report honest refusal.
    let refused = summarize_repo_scc(
        "repo_0",
        &repos[0].1,
        &repos[0].2,
        &BTreeSet::new(),
        &BTreeSet::new(),
        &BTreeSet::new(),
        &BTreeSet::new(),
        10,
    );
    assert!(refused.refused_oversized_graph);
    assert!(refused.refused_reason.is_some());
    let merged_refused = merge_partitioned_dead_clusters(&[refused], &[], 400_000);
    assert!(merged_refused.refused_oversized_graph);
}

#[test]
fn synthetic_large_multi_repo_workspace_exceeding_400k_symbols_and_2m_edges_succeeds() {
    // 5 repositories × 85,000 symbols = 425,000 combined symbols (> 400,000)
    // 5 repositories × ~425,000 edges = ~2,125,000 combined edges (> 2,000,000)
    // Each repository is summarized and dropped immediately so peak memory stays
    // bounded to a single repository while Tarjan's global pass runs only over
    // the compact quotient graph.
    const NUM_REPOS: usize = 5;
    const SYMS_PER_REPO: usize = 85_000;
    const LOCAL_NODE_CAP: usize = 400_000;

    let mut summaries: Vec<RepoSccSummary> = Vec::with_capacity(NUM_REPOS);
    let mut unwired_files: Vec<UnwiredFileSummary> = Vec::new();
    let mut unwired_edges: Vec<(String, String)> = Vec::new();
    let mut total_symbols = 0usize;
    let mut total_edges = 0usize;

    // Cross-repo cycle: r0::xdead -> r1::xdead -> ... -> r4::xdead -> r0::xdead
    let mut cross_repo_edges: Vec<ResolvedEdge> = Vec::with_capacity(NUM_REPOS);
    for r in 0..NUM_REPOS {
        let next = (r + 1) % NUM_REPOS;
        cross_repo_edges.push(make_call_edge(
            &format!("r{r}/src/xdead.rs"),
            &format!("r{r}::xdead"),
            &format!("r{next}/src/xdead.rs"),
            &format!("r{next}::xdead"),
            1.0,
        ));
    }

    for r in 0..NUM_REPOS {
        let repo = format!("r{r}");
        let live_file = format!("{repo}/src/live.rs");
        let dead_file = format!("{repo}/src/dead_cycle.rs");
        let xdead_file = format!("{repo}/src/xdead.rs");
        let unwired_file = format!("{repo}/src/orphan.rs");

        // Build 85,000 symbols per repo:
        // - 0: main (entry)
        // - 1..84_997: live chain with 5 forward edges each (~425,000 edges)
        // - 84_997, 84_998: local dead 2-cycle in dead_cycle.rs
        // - 84_999: cross-repo dead node in xdead.rs
        let live_count = SYMS_PER_REPO - 3;
        let mut live_syms = Vec::with_capacity(live_count);
        let mut edges = Vec::with_capacity(live_count * 5 + 4);
        let mut names = Vec::with_capacity(live_count);

        for i in 0..live_count {
            let qname = format!("{repo}::f{i}");
            live_syms.push(make_symbol(
                if i == 0 { "main" } else { "f" },
                &qname,
                SymbolKind::Function,
            ));
            names.push(qname);
        }

        // 5 outgoing edges per live node -> ~425,000 edges per repo (~2.125M total)
        for i in 0..live_count {
            for step in 1..=5 {
                let target_idx = (i + step).min(live_count - 1);
                if target_idx != i {
                    edges.push(make_call_edge(
                        &live_file,
                        &names[i],
                        &live_file,
                        &names[target_idx],
                        1.0,
                    ));
                }
            }
        }

        // Local dead 2-cycle in dead_cycle.rs
        let dc1 = format!("{repo}::dc1");
        let dc2 = format!("{repo}::dc2");
        let dead_syms = vec![
            make_symbol("dc1", &dc1, SymbolKind::Function),
            make_symbol("dc2", &dc2, SymbolKind::Function),
        ];
        edges.push(make_call_edge(&dead_file, &dc1, &dead_file, &dc2, 1.0));
        edges.push(make_call_edge(&dead_file, &dc2, &dead_file, &dc1, 1.0));

        // Cross-repo dead node in xdead.rs
        let xdead_sym = format!("{repo}::xdead");
        let xdead_syms = vec![make_symbol("xdead", &xdead_sym, SymbolKind::Function)];

        // Unwired orphan file (no inbound imports/calls)
        let orphan_syms = vec![make_symbol(
            "orphan_fn",
            &format!("{repo}::orphan_fn"),
            SymbolKind::Function,
        )];

        let exts = vec![
            make_extraction(&live_file, live_syms),
            make_extraction(&dead_file, dead_syms),
            make_extraction(&xdead_file, xdead_syms),
            make_extraction(&unwired_file, orphan_syms),
        ];
        let res = make_resolution(edges);

        total_symbols += exts.iter().map(|e| e.symbols.len()).sum::<usize>();
        total_edges += res.edges.len();

        let exempt = BTreeSet::from([format!("{repo}::f0")]);
        let inbound = BTreeSet::from([xdead_sym.clone()]);
        let outbound = BTreeSet::from([xdead_sym]);

        let summary = summarize_repo_scc(
            &repo,
            &exts,
            &res,
            &exempt,
            &BTreeSet::new(),
            &inbound,
            &outbound,
            LOCAL_NODE_CAP,
        );
        assert!(
            !summary.refused_oversized_graph,
            "repo {repo} should stay below local cap"
        );
        // Quotient graph for this repo should be tiny (just the 1 boundary node!)
        assert!(
            summary.quotient_nodes.len() <= 2,
            "expected compact quotient graph, got {} nodes",
            summary.quotient_nodes.len()
        );
        summaries.push(summary);

        let (u_files, u_edges) = extract_unwired_repo_summary(&exts, &res.edges);
        unwired_files.extend(u_files);
        unwired_edges.extend(u_edges);
        // `exts` and `res` are dropped at end of iteration.
    }

    assert!(
        total_symbols > 400_000,
        "test must exceed 400,000 combined symbols (got {total_symbols})"
    );
    assert!(
        total_edges > 2_000_000,
        "test must exceed 2,000,000 combined edges (got {total_edges})"
    );

    let merged = merge_partitioned_dead_clusters(&summaries, &cross_repo_edges, LOCAL_NODE_CAP);
    assert!(!merged.refused_oversized_graph);
    assert_eq!(merged.truncated_clusters, 0);
    // 5 local dead 2-cycles + 1 cross-repo 5-cycle = 6 dead clusters
    assert_eq!(merged.clusters.len(), 6);
    assert!(
        merged
            .clusters
            .iter()
            .any(|c| c.size == NUM_REPOS && c.members.contains(&"r0::xdead".to_string())),
        "expected 5-repo cross-repo dead cycle in {:?}",
        merged.clusters
    );
    // All 5 dead_cycle.rs and all 5 xdead.rs files are unreachable (10 files)
    assert!(
        merged.unreachable_files.len() >= 10,
        "expected >= 10 unreachable files, got {}",
        merged.unreachable_files.len()
    );

    let unwired = unwired_candidates_from_summaries(&unwired_files, &unwired_edges);
    assert!(
        unwired
            .candidates
            .iter()
            .any(|c| c.path == "r0/src/orphan.rs"),
        "expected r0/src/orphan.rs in unwired_candidates: {:?}",
        unwired.candidates
    );
}

#[test]
fn streaming_clone_aggregator_matches_monolithic_and_prunes_singletons() {
    let sketch_a = [11u32; SHINGLE_SKETCH_LEN];
    let mut sketch_b = [11u32; SHINGLE_SKETCH_LEN];
    sketch_b[0] = 777; // 63/64 similarity

    let mut all_candidates = Vec::new();
    let mut by_repo: Vec<Vec<CloneCandidate>> = vec![Vec::new(), Vec::new(), Vec::new()];

    // 1. Add 3,000 unique singleton candidates across 3 repos (should all be pruned).
    for (r, repo_bucket) in by_repo.iter_mut().enumerate() {
        for i in 0..1_000u64 {
            let unique_sig = (r as u64 + 1) * 1_000_000 + i;
            let cand = CloneCandidate {
                repo: Some(format!("repo-{r}")),
                file_path: format!("src/u{i}.rs"),
                symbol_name: format!("u{i}"),
                qualified_name: format!("u{i}"),
                span_start: 0,
                span_end: 50,
                kind: SymbolKind::Function,
                exact: unique_sig,
                structural: unique_sig + 500_000,
                nodes: 35,
                sketch: None,
                is_block: false,
                block_kind: None,
                is_test_scoped: false,
            };
            repo_bucket.push(cand.clone());
            all_candidates.push(cand);
        }
    }

    // 2. Cross-repo exact clone (repo-0 & repo-1).
    for (r, repo_bucket) in by_repo.iter_mut().enumerate().take(2) {
        let cand = CloneCandidate {
            repo: Some(format!("repo-{r}")),
            file_path: "src/exact.rs".into(),
            symbol_name: "dup_exact".into(),
            qualified_name: "dup_exact".into(),
            span_start: 0,
            span_end: 120,
            kind: SymbolKind::Function,
            exact: 42,
            structural: 420,
            nodes: 60,
            sketch: None,
            is_block: false,
            block_kind: None,
            is_test_scoped: false,
        };
        repo_bucket.push(cand.clone());
        all_candidates.push(cand);
    }

    // 3. Cross-repo structural clone (repo-1 & repo-2).
    for (idx, r) in [1usize, 2usize].into_iter().enumerate() {
        let cand = CloneCandidate {
            repo: Some(format!("repo-{r}")),
            file_path: "src/struct.rs".into(),
            symbol_name: "dup_struct".into(),
            qualified_name: "dup_struct".into(),
            span_start: 0,
            span_end: 120,
            kind: SymbolKind::Function,
            exact: 100 + idx as u64,
            structural: 999,
            nodes: 55,
            sketch: None,
            is_block: false,
            block_kind: None,
            is_test_scoped: false,
        };
        by_repo[r].push(cand.clone());
        all_candidates.push(cand);
    }

    // 4. Cross-repo near clone (repo-0 & repo-2).
    let near_0 = CloneCandidate {
        repo: Some("repo-0".into()),
        file_path: "src/near.rs".into(),
        symbol_name: "near_fn".into(),
        qualified_name: "near_fn".into(),
        span_start: 0,
        span_end: 200,
        kind: SymbolKind::Function,
        exact: 5001,
        structural: 6001,
        nodes: 70,
        sketch: Some(sketch_a),
        is_block: false,
        block_kind: None,
        is_test_scoped: false,
    };
    let near_2 = CloneCandidate {
        repo: Some("repo-2".into()),
        file_path: "src/near.rs".into(),
        symbol_name: "near_fn".into(),
        qualified_name: "near_fn".into(),
        span_start: 0,
        span_end: 200,
        kind: SymbolKind::Function,
        exact: 5002,
        structural: 6002,
        nodes: 70,
        sketch: Some(sketch_b),
        is_block: false,
        block_kind: None,
        is_test_scoped: false,
    };
    by_repo[0].push(near_0.clone());
    by_repo[2].push(near_2.clone());
    all_candidates.push(near_0);
    all_candidates.push(near_2);

    let opts = CloneGroupOptions {
        min_similarity: 0.80,
        include_near: true,
        cross_file_only: true,
        under: &[],
    };

    let mono = group_clones_with_options(&all_candidates, 12, opts);

    // Two-pass streaming aggregation (matching federate_clones_in_with_options):
    let mut filter = CloneSignatureFilter::new(true);
    for repo_cands in &by_repo {
        for cand in repo_cands {
            filter.observe(cand);
        }
    }
    let mut agg = StreamingCloneAggregator::new(opts, Some(filter));
    for (r, repo_cands) in by_repo.into_iter().enumerate() {
        let unsigned = if r == 0 { 12 } else { 0 };
        agg.ingest_repo(&format!("repo-{r}"), repo_cands, unsigned);
    }

    assert_eq!(agg.pruned_singleton_candidates(), 3_000);
    assert_eq!(agg.retained_candidates(), 6);
    let streamed = agg.finalize();

    assert_eq!(
        serde_json::to_string(&streamed).unwrap(),
        serde_json::to_string(&mono).unwrap()
    );
}

#[test]
fn streaming_clone_aggregator_bounds_lsh_comparisons_per_shard() {
    let base_sketch = [5u32; SHINGLE_SKETCH_LEN];
    let mut cands = Vec::new();
    for i in 0..8u64 {
        let mut s = base_sketch;
        s[i as usize] = 1000 + i as u32;
        cands.push(CloneCandidate {
            repo: Some("repo-a".into()),
            file_path: format!("src/f{i}.rs"),
            symbol_name: format!("fn_{i}"),
            qualified_name: format!("fn_{i}"),
            span_start: 0,
            span_end: 100,
            kind: SymbolKind::Function,
            exact: 10_000 + i,
            structural: 20_000 + i,
            nodes: 50,
            sketch: Some(s),
            is_block: false,
            block_kind: None,
            is_test_scoped: false,
        });
    }

    // 8 candidates in one LSH bucket = 28 pairs > cap of 5 -> must skip & mark incomplete.
    let mut agg = StreamingCloneAggregator::new(
        CloneGroupOptions {
            min_similarity: 0.80,
            include_near: true,
            cross_file_only: true,
            under: &[],
        },
        None,
    )
    .with_max_lsh_comparisons_per_shard(5);
    agg.ingest_repo("repo-a", cands, 0);
    let summary = agg.finalize();
    assert!(summary.lsh_incomplete);
    assert!(summary.lsh_buckets_skipped > 0);
    assert!(summary.lsh_candidates_affected > 0);
}

#[test]
fn unwired_candidates_from_summaries_matches_monolithic_unwired_candidates() {
    let exts = vec![
        make_extraction(
            "src/main.rs",
            vec![make_symbol("main", "main", SymbolKind::Function)],
        ),
        make_extraction(
            "src/used.rs",
            vec![make_symbol("used", "used", SymbolKind::Function)],
        ),
        make_extraction(
            "src/orphan.rs",
            vec![make_symbol("orphan", "orphan", SymbolKind::Function)],
        ),
    ];
    let edges = vec![make_import_edge("src/main.rs", "src/used.rs")];
    let mono = unwired_candidates(&exts, &edges);
    let (files, wiring) = extract_unwired_repo_summary(&exts, &edges);
    let streamed = unwired_candidates_from_summaries(&files, &wiring);
    assert_eq!(mono.candidates, streamed.candidates);
    assert_eq!(mono.paths, streamed.paths);
}
