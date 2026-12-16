use devmap_analyze::model::*;
use devmap_extract::*;
use devmap_query::*;
use devmap_resolve::*;

fn freshness() -> FreshnessInfo {
    FreshnessInfo {
        head_sha: "test-head".into(),
        generation_id: 1,
        pending_count: 0,
        stamped: Default::default(),
    }
}

#[test]
fn test_token_budgeting() {
    let ext = extract_file("src/handler.py", "def process_request():\n    pass\n");
    let mut resolver = Resolver::new();
    resolver.index_extractions(std::slice::from_ref(&ext));
    let resolution = resolver.resolve_all(std::slice::from_ref(&ext)).unwrap();

    let extractions = vec![ext];
    let engine = QueryEngine::new(&extractions, &resolution);

    // Request with generous budget
    let req = Request {
        query: "process_request".to_string(),
        token_budget: Budget::SEARCH,
        min_confidence: 0.5,
        max_depth: 1,
    };
    let res = engine.search(req);
    assert_eq!(res.shown, 1);
    assert_eq!(res.total, 1);
    assert!(!res.truncated);
    assert!(res.items[0].source_span.contains("process_request"));

    // Request with tight budget forcing truncation
    let req_tight = Request {
        query: "process_request".to_string(),
        token_budget: 5,
        min_confidence: 0.5,
        max_depth: 1,
    };
    let res_tight = engine.search(req_tight);
    assert!(res_tight.truncated || res_tight.shown <= 1);
    assert_eq!(res_tight.total, 1);
}

#[test]
fn test_manifest_budget_t1() {
    let extractions = vec![
        extract_file("src/main.rs", "fn main() {}\n"),
        extract_file("Cargo.toml", "[package]\nname=\"foo\"\n"),
        extract_file("README.md", "# DevCouncil\n"),
    ];
    let analysis = AnalysisSummary {
        // No discovery step ran over this hand-built corpus, so there is no
        // refusal count to report. `None` says that; `0` would claim a walk.
        discovery_refused_files: None,
        total_files: 3,
        total_symbols: 1,
        total_edges: 0,
        dead_symbols: vec![],
        communities: vec![],
        status: AnalysisStatus::Ok,
        unresolved_calls: 0,
        clone_coverage: Default::default(),
        // Fields this fixture does not exercise. Spread rather than
        // enumerated so a new analysis field does not break every test
        // literal in the workspace; the one production construction in
        // `analyze()` still names every field exhaustively.
        ..Default::default()
    };

    let (_manifest, json_str) = generate_manifest(&extractions, &analysis, freshness());
    let estimated_tokens = (json_str.len() / 4) as u32;
    assert!(
        estimated_tokens <= Budget::MANIFEST,
        "Manifest tokens {} exceeds limit {}",
        estimated_tokens,
        Budget::MANIFEST
    );
}

#[test]
fn manifest_reports_supplied_head_and_pending_count() {
    let analysis = AnalysisSummary {
        // No discovery step ran over this hand-built corpus, so there is no
        // refusal count to report. `None` says that; `0` would claim a walk.
        discovery_refused_files: None,
        total_files: 0,
        total_symbols: 0,
        total_edges: 0,
        dead_symbols: vec![],
        communities: vec![],
        status: AnalysisStatus::Ok,
        unresolved_calls: 0,
        clone_coverage: Default::default(),
        // Fields this fixture does not exercise. Spread rather than
        // enumerated so a new analysis field does not break every test
        // literal in the workspace; the one production construction in
        // `analyze()` still names every field exhaustively.
        ..Default::default()
    };
    let (manifest, _) = generate_manifest(
        &[],
        &analysis,
        FreshnessInfo {
            head_sha: "0123456789abcdef".into(),
            generation_id: 42,
            pending_count: 7,
            stamped: Default::default(),
        },
    );
    assert_eq!(manifest.freshness.head_sha, "0123456789abcdef");
    assert_eq!(manifest.freshness.generation_id, 42);
    assert_eq!(manifest.freshness.pending_count, 7);
}

#[test]
fn test_manifest_budget_resists_hostile_paths() {
    let long_path = format!("src/{}.ts", "x".repeat(9_000));
    let analysis = AnalysisSummary {
        // No discovery step ran over this hand-built corpus, so there is no
        // refusal count to report. `None` says that; `0` would claim a walk.
        discovery_refused_files: None,
        total_files: 1,
        total_symbols: 1,
        total_edges: 0,
        dead_symbols: vec![],
        communities: vec![CommunityReport {
            community_id: 1,
            name: "hostile-community".to_string(),
            members: vec![long_path],
            cohesion_score: 1.0,
            ..Default::default()
        }],
        status: AnalysisStatus::Ok,
        unresolved_calls: 0,
        clone_coverage: Default::default(),
        // Fields this fixture does not exercise. Spread rather than
        // enumerated so a new analysis field does not break every test
        // literal in the workspace; the one production construction in
        // `analyze()` still names every field exhaustively.
        ..Default::default()
    };

    let (manifest, json) = generate_manifest(&[], &analysis, freshness());
    let estimated_tokens = json.len().div_ceil(4) as u32;
    assert!(
        estimated_tokens <= Budget::MANIFEST,
        "manifest tokens {} exceeds limit {}",
        estimated_tokens,
        Budget::MANIFEST
    );
    assert!(
        manifest.subsystems.is_empty(),
        "oversized entry must be omitted"
    );
}

#[test]
fn test_search_never_exceeds_hard_token_budget() {
    let ext = extract_file(
        "src/sample.py",
        "def expensive_func():\n    return 'a deliberately long source span'\n",
    );
    let mut resolver = Resolver::new();
    resolver.index_extractions(std::slice::from_ref(&ext));
    let resolution = resolver.resolve_all(std::slice::from_ref(&ext)).unwrap();
    let engine = QueryEngine::new(std::slice::from_ref(&ext), &resolution);

    let response = engine.search(Request {
        query: "expensive_func".to_string(),
        token_budget: 1,
        min_confidence: 0.0,
        max_depth: 1,
    });

    assert_eq!(response.total, 1);
    assert_eq!(response.shown, 0);
    assert!(response.truncated);
    assert!(
        response.tokens_used <= 1,
        "response used {} tokens with a budget of 1",
        response.tokens_used
    );
}

#[test]
fn test_manifest_order_is_deterministic_for_tied_communities() {
    let extractions = vec![
        extract_file("z.py", "if __name__ == '__main__':\n    pass\n"),
        extract_file("a.py", "if __name__ == '__main__':\n    pass\n"),
    ];
    let analysis = AnalysisSummary {
        // No discovery step ran over this hand-built corpus, so there is no
        // refusal count to report. `None` says that; `0` would claim a walk.
        discovery_refused_files: None,
        total_files: 2,
        total_symbols: 2,
        total_edges: 0,
        dead_symbols: vec![],
        communities: vec![
            CommunityReport {
                community_id: 1,
                name: "community-z".to_string(),
                members: vec!["z.py".to_string()],
                cohesion_score: 0.0,
                ..Default::default()
            },
            CommunityReport {
                community_id: 2,
                name: "community-a".to_string(),
                members: vec!["a.py".to_string()],
                cohesion_score: 0.0,
                ..Default::default()
            },
        ],
        status: AnalysisStatus::Ok,
        unresolved_calls: 0,
        clone_coverage: Default::default(),
        // Fields this fixture does not exercise. Spread rather than
        // enumerated so a new analysis field does not break every test
        // literal in the workspace; the one production construction in
        // `analyze()` still names every field exhaustively.
        ..Default::default()
    };

    let (_manifest, json) = generate_manifest(&extractions, &analysis, freshness());
    assert!(
        json.find("community-a").unwrap() < json.find("community-z").unwrap(),
        "tied communities must have a stable path-based order: {json}"
    );
    assert!(
        json.find("a.py").unwrap() < json.find("z.py").unwrap(),
        "entry roots must be sorted before truncation: {json}"
    );
}

#[test]
fn test_empty_search_is_fail_closed() {
    let ext = extract_file("src/empty_query.py", "def visible(): pass\n");
    let mut resolver = Resolver::new();
    resolver.index_extractions(std::slice::from_ref(&ext));
    let resolution = resolver.resolve_all(std::slice::from_ref(&ext)).unwrap();
    let engine = QueryEngine::new(std::slice::from_ref(&ext), &resolution);

    let response = engine.search(Request {
        query: "   ".to_string(),
        token_budget: Budget::SEARCH,
        min_confidence: 0.0,
        max_depth: 1,
    });

    assert!(response.items.is_empty());
    assert_eq!(response.shown, 0);
    assert_eq!(response.total, 0);
    assert!(!response.truncated);
    assert_eq!(response.tokens_used, 0);
}

#[test]
fn test_g8_impact_depth_expands_the_full_inbound_chain() {
    let files = vec![
        extract_file("a.py", "def a(): pass\n"),
        extract_file("b.py", "def b(): pass\n"),
        extract_file("c.py", "def c(): pass\n"),
    ];
    let edge = |source: &str, target: &str| ResolvedEdge {
        source_file: format!("{source}.py"),
        target_file: format!("{target}.py"),
        source_symbol: source.to_string(),
        target_symbol: target.to_string(),
        edge_kind: EdgeKind::Calls,
        confidence: Confidence::DETERMINISTIC,
        resolution: None,
        details: None,
        evidence: None,
        access_mode: None,
    };
    let resolution = ResolutionResult {
        edges: vec![edge("a", "b"), edge("b", "c")],
        receiver_types: Default::default(),
        reexport_chains: Default::default(),
        unresolved: Vec::new(),
    };
    let engine = QueryEngine::new(&files, &resolution);
    let direct_walk = devmap_analyze::traversal::traverse_graph(
        &["c".to_string()],
        &resolution.edges,
        &devmap_analyze::traversal::TraversalOptions {
            max_depth: 2,
            max_nodes: 5000,
            reverse: true,
        },
    );
    assert_eq!(direct_walk.traversed_edges.len(), 2);

    let depth_one = engine.impact(Request {
        query: "c".to_string(),
        token_budget: Budget::DEPS,
        min_confidence: 0.0,
        max_depth: 1,
    });
    let depth_two = engine.impact(Request {
        query: "c".to_string(),
        token_budget: Budget::DEPS,
        min_confidence: 0.0,
        max_depth: 2,
    });

    assert_eq!(depth_one.items.len(), 1);
    assert!(depth_one
        .items
        .iter()
        .any(|edge| edge.source_symbol == "b" && edge.target_symbol == "c"));
    assert_eq!(
        depth_two.items.len(),
        2,
        "{}",
        serde_json::to_string(&depth_two.items).expect("impact payload serializes")
    );
    assert!(depth_two
        .items
        .iter()
        .any(|edge| edge.source_symbol == "a" && edge.target_symbol == "b"));
}

/// End-to-end for `devmap clones`: extraction stamps the signatures, the store
/// persists them, and the query engine groups them back into findings.
#[test]
fn clones_round_trip_through_the_store() {
    use devmap_store::Store;

    let body = "\n    total = 0\n    for row in rows:\n        if row.active:\n            total += row.amount * rate\n        else:\n            total -= row.penalty\n    return total\n";
    let shared = format!("def compute(rows, rate):{body}");
    let extractions = vec![
        extract_file("pkg/a.py", &shared),
        extract_file("other/b.py", &shared),
        extract_file("pkg/c.py", "def solo(x):\n    return x + 1\n"),
    ];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);

    let store = Store::open_in_memory().unwrap();
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();

    let report = StoreQueryEngine::new(&store)
        .clones(2000, None, 0, None)
        .unwrap();
    assert_eq!(report.signed_symbols, 2, "expected the two shared bodies");
    assert!(
        report.unsigned_symbols > 0,
        "the trivial function and the file nodes should be unsigned"
    );
    assert_eq!(report.groups.items.len(), 1, "{:?}", report.groups.items);

    let group = &report.groups.items[0];
    assert_eq!(group.kind, devmap_analyze::CloneKind::Exact);
    assert_eq!(group.members.len(), 2);
    assert_eq!(group.members[0].file_path, "other/b.py");
    assert_eq!(group.members[1].file_path, "pkg/a.py");
    assert!(group.min_nodes >= 32);
    assert!(!report.groups.truncated);

    // The build recorded the same denominator the query reports, so a caller
    // reading the generation sees no different a picture than one running the
    // query against it.
    assert_eq!(
        analysis.clone_coverage.signed_symbols,
        report.signed_symbols
    );
    assert_eq!(
        analysis.clone_coverage.unsigned_symbols,
        report.unsigned_symbols
    );

    // A budget too small for the single group withholds it and says so, rather
    // than reporting an empty tree.
    let squeezed = StoreQueryEngine::new(&store)
        .clones(10, None, 0, None)
        .unwrap();
    assert!(squeezed.groups.items.is_empty());
    assert!(squeezed.groups.truncated, "truncation was not reported");
    assert_eq!(
        squeezed.groups.total, 1,
        "the withheld group was not counted"
    );
    assert_eq!(
        squeezed.signed_symbols, 2,
        "coverage must survive truncation; it is what makes an empty list readable"
    );
}

/// `under` reaches the groups holding a file's symbols, with every member
/// listed, and only those.
///
/// The ojas audit (2026-10-06) asked for the two copies of a `step.rs`; the
/// default budget showed 48 of 396 groups ranked corpus-wide, and they were in
/// none of them. The fixture: one copied body shared by `a/step.rs` and
/// `b/step.rs`, a larger duplication elsewhere that outranks it, and a group
/// wider than the per-group member cap whose only member under the asked-for
/// directory sorts past the cap — so a filter on the *listed* members would
/// drop it.
#[test]
fn clones_under_a_path_reach_that_files_groups_and_list_every_member() {
    use devmap_store::Store;

    let small = "\n    total = 0\n    for row in rows:\n        if row.active:\n            total += row.amount * rate\n        else:\n            total -= row.penalty\n    return total\n";
    let step = format!("def advance(rows, rate):{small}");
    let large_body: String = (0..12)
        .map(|i| {
            format!("    if mode == {i}:\n        acc = acc * {i} + other.value({i}) - shift\n")
        })
        .collect();
    let large = format!("def heavy(acc, other, mode, shift):\n{large_body}    return acc\n");
    let wide = "def wide(items, scale):\n    out = []\n    for item in items:\n        if item.keep:\n            out.append(item.value * scale + item.offset)\n    return out\n";
    let mut extractions = vec![
        extract_file("a/step.rs.py", &step),
        extract_file("b/step.rs.py", &step),
        extract_file("x/big1.py", &large),
        extract_file("x/big2.py", &large),
    ];
    // Members sort by path, so `zz/` lands after every `aa/` copy and past
    // the display cap.
    for i in 0..(devmap_analyze::clones::MAX_GROUP_MEMBERS + 4) {
        extractions.push(extract_file(&format!("aa/w{i:03}.py"), wide));
    }
    extractions.push(extract_file("zz/only_here.py", wide));
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().unwrap();
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();
    let engine = StoreQueryEngine::new(&store);

    let exact = Some(devmap_analyze::CloneKind::Exact);
    let all = engine.clones(1_000_000, exact, 0, None).unwrap();
    assert_eq!(all.groups.total, 3, "{:?}", all.groups.items);

    let step_groups = engine
        .clones(1_000_000, exact, 0, Some("a/step.rs.py"))
        .unwrap();
    assert_eq!(
        step_groups.groups.total, 1,
        "{:?}",
        step_groups.groups.items
    );
    let members: Vec<&str> = step_groups.groups.items[0]
        .members
        .iter()
        .map(|member| member.file_path.as_str())
        .collect();
    assert_eq!(
        members,
        ["a/step.rs.py", "b/step.rs.py"],
        "both copies are listed"
    );

    let wide_groups = engine.clones(1_000_000, exact, 0, Some("zz/")).unwrap();
    assert_eq!(
        wide_groups.groups.total, 1,
        "the group whose only member under zz/ sorts past the member cap must still be found"
    );
    assert!(wide_groups.groups.items[0].members_omitted > 0);

    // A prefix is a directory boundary, not a string prefix: `a/step` holds
    // no indexed file, so it is refused rather than matched to
    // `a/step.rs.py` or answered as an empty, clean report.
    let none = engine.clones(1_000_000, exact, 0, Some("a/step"));
    assert!(
        none.as_ref()
            .is_err_and(|error| error.to_string().contains("no indexed file")),
        "{none:?}"
    );
}

/// A path the report cannot be narrowed to is refused, never answered.
///
/// An empty group list under a path nothing is indexed under reads as "no
/// duplicates there", which is the same answer a typo, a `..` that climbs out
/// of the repository, or an absolute path elsewhere on the machine got.
#[test]
fn clones_under_a_path_outside_the_index_are_refused() {
    use devmap_store::Store;

    let body = "def advance(rows, rate):\n    total = 0\n    for row in rows:\n        if row.active:\n            total += row.amount * rate\n    return total\n";
    let extractions = vec![
        extract_file("a/step.py", body),
        extract_file("b/step.py", body),
    ];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().unwrap();
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();
    let engine = StoreQueryEngine::new(&store);

    for (path, why) in [
        ("nowhere/", "no indexed file"),
        ("a/../b/step.py", ".."),
        ("../a/step.py", ".."),
        ("/etc/passwd", "absolute"),
        ("./", "whole repository"),
        ("", "whole repository"),
    ]
    .into_iter()
    // Windows spellings that are not repository-relative either: a
    // drive-relative path and a rooted one with backslashes.
    .chain(
        cfg!(windows)
            .then_some([("C:a\\step.py", "absolute"), ("\\a\\step.py", "absolute")])
            .into_iter()
            .flatten(),
    ) {
        let answer = engine.clones(1_000_000, None, 0, Some(path));
        assert!(
            answer
                .as_ref()
                .is_err_and(|error| error.to_string().contains(why)),
            "{path:?} must be refused naming {why:?}: {answer:?}"
        );
    }
    // An absolute path is the relative path it denotes under the indexed root.
    let root = Some("/repo");
    assert_eq!(
        devmap_query::clone_path_scope("/repo/a/", root),
        Ok("a".to_string())
    );
    for (path, why) in [("/repo", "whole repository"), ("/other/a", "outside")] {
        let refused = devmap_query::clone_path_scope(path, root);
        assert!(
            refused.as_ref().is_err_and(|error| error.contains(why)),
            "{path:?}: {refused:?}"
        );
    }
    // The forms that do name an indexed file still answer.
    for path in ["a/step.py", "./a/", "a", "a/./step.py", "a//step.py"] {
        let answer = engine.clones(1_000_000, None, 0, Some(path)).unwrap();
        assert_eq!(
            answer.groups.total, 1,
            "{path:?}: {:?}",
            answer.groups.items
        );
    }
}

/// With nothing built, the report says so instead of reporting a clean tree.
#[test]
fn clones_on_an_empty_store_are_unavailable_not_clean() {
    use devmap_store::Store;
    let store = Store::open_in_memory().unwrap();
    let report = StoreQueryEngine::new(&store)
        .clones(2000, None, 0, None)
        .unwrap();
    assert!(matches!(
        report.groups.resolution,
        ResolutionAvailability::Unavailable { .. }
    ));
    assert_eq!(report.signed_symbols, 0);
}

/// Filters must run before the budget, not after it.
///
/// Filtering an already-budgeted page cannot reach what the budget cut, and
/// re-budgeting the survivors leaves `hidden` at zero — so a filtered subset
/// comes back labelled complete. Observed on this repository before the fix:
/// `--kind exact --min-nodes 100` under a 900-token budget reported "2 groups,
/// not truncated" where the true answer was 29.
///
/// The fixture makes every *structural* group heavier than every *exact* one,
/// so a small budget's unfiltered page is entirely structural. Asking for
/// `exact` must then still reach the exact groups.
#[test]
fn clone_filters_apply_before_the_token_budget() {
    use devmap_store::Store;

    let long_body = |name: &str, var: &str| {
        format!(
            "def {name}(rows, rate):\n    {var} = 0\n    for row in rows:\n        if row.active:\n            {var} += row.amount * rate\n        elif row.pending:\n            {var} += row.amount\n        else:\n            {var} -= row.penalty\n    for extra in rows:\n        {var} += extra.bonus * rate\n    return {var}\n"
        )
    };
    let short_body = |name: &str| {
        format!(
            "def {name}(rows, rate):\n    total = 0\n    for row in rows:\n        total += row.amount * rate\n    return total\n"
        )
    };

    let mut sources: Vec<(String, String)> = Vec::new();
    // Heavy pairs that differ only by a variable name: structural, not exact.
    for i in 0..6 {
        sources.push((
            format!("s{i}a.py"),
            long_body(&format!("wide_{i}"), "total"),
        ));
        sources.push((format!("s{i}b.py"), long_body(&format!("wide_{i}"), "sum_")));
    }
    // Lighter pairs that are byte-identical: exact.
    for i in 0..6 {
        let body = short_body(&format!("thin_{i}"));
        sources.push((format!("e{i}a.py"), body.clone()));
        sources.push((format!("e{i}b.py"), body));
    }

    let extractions: Vec<_> = sources
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().unwrap();
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();

    let engine = StoreQueryEngine::new(&store);
    let all = engine.clones(1_000_000, None, 0, None).unwrap();
    let exact_total = all
        .groups
        .items
        .iter()
        .filter(|g| g.kind == devmap_analyze::CloneKind::Exact)
        .count() as u32;
    assert!(exact_total > 0, "fixture must produce exact groups");

    // The heaviest group sorts first. Renaming makes the long bodies a single
    // structural group rather than one per name, which is the point of Type-2 —
    // so the counts are read off the data instead of assumed.
    let heaviest = all.groups.items.first().expect("groups exist");
    assert_eq!(
        heaviest.kind,
        devmap_analyze::CloneKind::Structural,
        "fixture must put a structural group at the top of the weight order"
    );
    let budget = devmap_query::clone_group_tokens(heaviest);

    // A budget that holds exactly the heaviest group: the unfiltered page has
    // no exact group in it at all.
    let page = engine.clones(budget, None, 0, None).unwrap();
    assert!(page.groups.truncated, "budget must actually bite");
    assert!(
        page.groups
            .items
            .iter()
            .all(|g| g.kind == devmap_analyze::CloneKind::Structural),
        "fixture is wrong: the unfiltered page already contains an exact group"
    );

    // Filtering before the budget reaches them; filtering after cannot.
    let narrow = engine
        .clones(budget, Some(devmap_analyze::CloneKind::Exact), 0, None)
        .unwrap();
    assert!(
        !narrow.groups.items.is_empty(),
        "every exact group was unreachable: the filter ran after the budget"
    );
    assert!(
        narrow
            .groups
            .items
            .iter()
            .all(|g| g.kind == devmap_analyze::CloneKind::Exact),
        "the kind filter let a structural group through"
    );
    assert_eq!(
        narrow.groups.total, exact_total,
        "total must count every group matching the filter, not just the page"
    );
    assert_eq!(narrow.groups.shown + narrow.groups.hidden, exact_total);
}

#[test]
fn clones_filters_exclude_tests_by_default_and_support_cross_file_and_near() {
    use devmap_query::CloneQueryOptions;
    use devmap_store::Store;

    let prod_body = "\n    total = 0\n    count = 0\n    for row in rows:\n        if row.active and row.amount > 0:\n            total += row.amount * rate\n            count += 1\n        else:\n            total -= row.penalty\n    if count > limit:\n        total = total * 2\n    return total\n";
    let near_body = "\n    total = 0\n    count = 0\n    for row in rows:\n        if row.active and row.amount > 0:\n            total += row.amount * rate\n            count += 1\n        else:\n            total -= row.penalty\n    if count > limit:\n        total = total * 2\n    audit_log(total, count)\n    return total\n";
    let same_file = format!(
        "def local_a(rows, rate, limit):{prod_body}\ndef local_b(rows, rate, limit):{prod_body}"
    );
    let other_file = format!("def near_copy(rows, rate, limit):{near_body}");
    let test_file = format!(
        "def fixture_a(rows, rate, limit):{prod_body}\ndef fixture_b(rows, rate, limit):{prod_body}"
    );

    let extractions = vec![
        extract_file("src/alpha.py", &same_file),
        extract_file("src/beta.py", &other_file),
        extract_file("tests/test_alpha.py", &test_file),
    ];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);

    let store = Store::open_in_memory().unwrap();
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();
    let engine = StoreQueryEngine::new(&store);

    // Default excludes test files (`tests/test_alpha.py`).
    let default_report = engine.clones(4000, None, 0, None).unwrap();
    assert!(
        default_report
            .groups
            .items
            .iter()
            .all(|g| { g.members.iter().all(|m| !m.file_path.starts_with("tests/")) }),
        "test files must be excluded by default: {:?}",
        default_report.groups.items
    );
    assert!(
        default_report
            .groups
            .items
            .iter()
            .any(|g| g.kind == devmap_analyze::CloneKind::Near),
        "expected Near clone group between src/alpha.py and src/beta.py: {:?}",
        default_report.groups.items
    );

    // `include_tests: true` brings test files into the exact group.
    let with_tests = engine
        .clones_with_options(
            4000,
            &CloneQueryOptions {
                kind: Some(devmap_analyze::CloneKind::Exact),
                include_tests: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(
        with_tests.groups.items.iter().any(|g| {
            g.members
                .iter()
                .any(|m| m.file_path == "tests/test_alpha.py")
        }),
        "include_tests=true must return test-file clones: {:?}",
        with_tests.groups.items
    );

    // `cross_file_only: true` drops the same-file exact group in `src/alpha.py`
    // while keeping the cross-file Near group spanning `src/alpha.py` and `src/beta.py`.
    let cross_only = engine
        .clones_with_options(
            4000,
            &CloneQueryOptions {
                cross_file_only: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(
        cross_only.groups.items.iter().all(|g| g.is_cross_file()),
        "cross_file_only=true leaked a single-file group: {:?}",
        cross_only.groups.items
    );
    assert!(
        cross_only
            .groups
            .items
            .iter()
            .any(|g| g.kind == devmap_analyze::CloneKind::Near),
        "cross_file_only=true should retain the cross-file Near group"
    );

    // Thresholds below 0.70 are rejected as invalid parameters.
    let bad_sim = engine.clones_with_options(
        4000,
        &CloneQueryOptions {
            kind: Some(devmap_analyze::CloneKind::Near),
            min_similarity: 0.50,
            ..Default::default()
        },
    );
    assert!(
        bad_sim.is_err(),
        "min_similarity below 0.70 must be rejected"
    );
}

#[test]
fn clones_exclude_tests_by_default_and_support_cross_file_only() {
    use devmap_query::CloneQueryOptions;
    use devmap_store::Store;

    let shared_fn = |name: &str| {
        format!(
            "def {name}(rows, rate):\n    total = 0\n    for row in rows:\n        if row.active:\n            total += row.amount * rate\n        elif row.pending:\n            total += row.amount\n        else:\n            total -= row.penalty\n    return total\n"
        )
    };
    let same_file_src = "def local_one(items, factor):\n    acc = 1\n    for item in items:\n        if item.enabled:\n            acc *= item.weight + factor\n        else:\n            acc += item.offset\n    return acc\n\ndef local_two(items, factor):\n    acc = 1\n    for item in items:\n        if item.enabled:\n            acc *= item.weight + factor\n        else:\n            acc += item.offset\n    return acc\n";

    let extractions = vec![
        extract_file("src/billing.py", &shared_fn("compute_bill")),
        extract_file("src/invoicing.py", &shared_fn("compute_invoice")),
        extract_file("tests/test_billing.py", &shared_fn("helper_bill")),
        extract_file("src/local.py", same_file_src),
    ];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().unwrap();
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();

    let engine = StoreQueryEngine::new(&store);

    // Default: include_tests = false, cross_file_only = false.
    let default_out = engine
        .clones_with_options(1_000_000, &CloneQueryOptions::default())
        .unwrap();
    let default_paths: Vec<&str> = default_out
        .groups
        .items
        .iter()
        .flat_map(|g| g.members.iter().map(|m| m.file_path.as_str()))
        .collect();
    assert!(
        !default_paths.contains(&"tests/test_billing.py"),
        "test file should be excluded by default: {default_paths:?}"
    );
    assert!(default_paths.contains(&"src/billing.py"));
    assert!(default_paths.contains(&"src/invoicing.py"));
    assert!(default_paths.contains(&"src/local.py"));

    // include_tests = true brings in tests/test_billing.py.
    let with_tests = engine
        .clones_with_options(
            1_000_000,
            &CloneQueryOptions {
                include_tests: true,
                ..Default::default()
            },
        )
        .unwrap();
    let with_test_paths: Vec<&str> = with_tests
        .groups
        .items
        .iter()
        .flat_map(|g| g.members.iter().map(|m| m.file_path.as_str()))
        .collect();
    assert!(
        with_test_paths.contains(&"tests/test_billing.py"),
        "include_tests = true must include test file: {with_test_paths:?}"
    );

    // cross_file_only = true drops the same-file local_one/local_two group.
    let cross_only = engine
        .clones_with_options(
            1_000_000,
            &CloneQueryOptions {
                cross_file_only: true,
                ..Default::default()
            },
        )
        .unwrap();
    let cross_paths: Vec<&str> = cross_only
        .groups
        .items
        .iter()
        .flat_map(|g| g.members.iter().map(|m| m.file_path.as_str()))
        .collect();
    assert!(
        !cross_paths.contains(&"src/local.py"),
        "cross_file_only must exclude same-file clone groups: {cross_paths:?}"
    );
    assert!(cross_paths.contains(&"src/billing.py"));
    assert!(cross_paths.contains(&"src/invoicing.py"));
}

#[test]
fn clones_granularity_blocks_and_subsumption_round_trip_through_store() {
    use devmap_analyze::CloneGranularity;
    use devmap_query::CloneQueryOptions;
    use devmap_store::Store;

    let duplicated_loop = concat!(
        "    for entry in records:\n",
        "        if entry.active and entry.weight > 0:\n",
        "            score += entry.value * entry.weight + entry.bonus\n",
        "        elif entry.pending:\n",
        "            score += entry.value - entry.discount\n",
        "        else:\n",
        "            score -= entry.penalty * 2\n",
    );

    let alpha = format!(
        concat!(
            "def pipeline_alpha(records, header, config):\n",
            "    score = len(header) * 10\n",
            "    if config.strict:\n",
            "        for h in header:\n",
            "            if h.startswith('X-'):\n",
            "                score += len(h) * 3\n",
            "            elif h.startswith('Y-'):\n",
            "                score -= len(h)\n",
            "    cache = {{}}\n",
            "    for idx, name in enumerate(config.tags):\n",
            "        cache[name] = idx * score + 7\n",
            "{duplicated_loop}",
            "    summary = {{'total': score, 'keys': len(cache)}}\n",
            "    return summary['total'] + summary['keys']\n",
        ),
        duplicated_loop = duplicated_loop,
    );
    let beta = format!(
        concat!(
            "def pipeline_beta(records, footer, seed, mode):\n",
            "    score = seed - len(footer)\n",
            "    while score < 0 and mode > 0:\n",
            "        score += mode * 5\n",
            "        mode -= 1\n",
            "    try:\n",
            "        ratio = footer[0] / (seed + 1)\n",
            "    except ZeroDivisionError:\n",
            "        ratio = 0\n",
            "    score += int(ratio * 100)\n",
            "{duplicated_loop}",
            "    output = [score, seed, mode]\n",
            "    return sum(output) * 3\n",
        ),
        duplicated_loop = duplicated_loop,
    );
    let whole_a = format!(
        "def identical_whole_a(records):\n    score = 0\n{duplicated_loop}    return score\n"
    );
    let whole_b = format!(
        "def identical_whole_b(records):\n    score = 0\n{duplicated_loop}    return score\n"
    );

    let extractions = vec![
        extract_file("src/alpha.py", &alpha),
        extract_file("src/beta.py", &beta),
        extract_file("src/whole_a.py", &whole_a),
        extract_file("src/whole_b.py", &whole_b),
    ];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().unwrap();
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();

    let engine = StoreQueryEngine::new(&store);

    // Granularity = Blocks surfaces the duplicated loop across pipeline_alpha/pipeline_beta,
    // while suppressing the inner loop of identical_whole_a/identical_whole_b.
    let blocks = engine
        .clones_with_options(
            1_000_000,
            &CloneQueryOptions {
                granularity: CloneGranularity::Blocks,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(
        !blocks.groups.items.is_empty(),
        "expected sub-function block clone group"
    );
    assert!(
        blocks.groups.items.iter().all(|g| g.is_block),
        "blocks granularity must only return block groups"
    );
    assert!(
        blocks.groups.items.iter().any(|g| {
            g.members.iter().any(|m| m.file_path == "src/alpha.py")
                && g.members.iter().any(|m| m.file_path == "src/beta.py")
        }),
        "expected block clone between alpha.py and beta.py: {:?}",
        blocks.groups.items
    );
    assert!(
        !blocks.groups.items.iter().any(|g| {
            g.members
                .iter()
                .all(|m| m.file_path == "src/whole_a.py" || m.file_path == "src/whole_b.py")
        }),
        "inner block group of whole-function duplicates must be subsumed: {:?}",
        blocks.groups.items
    );

    // Granularity = All includes both the whole-function symbol group and the unsubsumed block group.
    let all = engine
        .clones_with_options(
            1_000_000,
            &CloneQueryOptions {
                granularity: CloneGranularity::All,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(all.groups.items.iter().any(|g| !g.is_block));
    assert!(all.groups.items.iter().any(|g| g.is_block));
}

/// A corpus figure that silently skips what it could not open understates the
/// alternative, which flatters the map. The count must survive.
#[test]
fn savings_counts_files_it_could_not_read_rather_than_calling_them_empty() {
    use devmap_store::{GenerationWriteOpts, Store};

    let dir = std::env::temp_dir().join(format!("devmap-savings-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let present = "def kept():\n    return 1\n";
    std::fs::write(dir.join("present.py"), present).unwrap();
    // Indexed but never written to disk: the state a deleted or moved file
    // leaves behind between builds.
    let extractions = vec![
        extract_file("present.py", present),
        extract_file("vanished.py", "def gone():\n    return 2\n"),
    ];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().unwrap();
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                affected_paths: Vec::new(),
                deleted_paths: Vec::new(),
                build_started: None,
                repo_root: Some(dir.to_string_lossy().into_owned()),
                discovery_refusals: None,
                over_limit: None,
                package_manifests: None,
                architecture: None,
                verify_every_row: false,
            },
        )
        .unwrap();

    let report = StoreQueryEngine::new(&store).savings(None, 2000).unwrap();
    assert_eq!(report.indexed_files, 2);
    assert_eq!(
        report.corpus_files_unreadable, 1,
        "the missing file was folded into the corpus as zero bytes"
    );
    assert_eq!(
        report.corpus_bytes,
        present.len() as u64,
        "corpus_bytes must be the sum of what was actually read"
    );
    assert!(
        report.basis.contains("not a tokenizer count"),
        "the estimate must say it is one: {}",
        report.basis
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The report has no stake in the answer. If the files are cheaper than the
/// query, that is what it says.
#[test]
fn savings_reports_the_query_side_without_assuming_a_saving() {
    use devmap_store::{GenerationWriteOpts, Store};

    let dir = std::env::temp_dir().join(format!("devmap-savings-q-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let tiny = "def findme():\n    return 1\n";
    std::fs::write(dir.join("tiny.py"), tiny).unwrap();

    let extractions = vec![extract_file("tiny.py", tiny)];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().unwrap();
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                affected_paths: Vec::new(),
                deleted_paths: Vec::new(),
                build_started: None,
                repo_root: Some(dir.to_string_lossy().into_owned()),
                discovery_refusals: None,
                over_limit: None,
                package_manifests: None,
                architecture: None,
                verify_every_row: false,
            },
        )
        .unwrap();

    let report = StoreQueryEngine::new(&store)
        .savings(Some("findme"), 2000)
        .unwrap();
    let query = report.query.expect("a named query is accounted for");
    assert_eq!(query.query, "findme");
    assert!(query.hits > 0, "fixture symbol was not found");
    assert_eq!(query.files_named, 1);
    assert_eq!(
        query.files_bytes,
        tiny.len() as u64,
        "the named file's size is measured from disk"
    );
    assert_eq!(query.files_unreadable, 0);
    // No assertion that a saving exists: on a two-line file it does not, and a
    // test that required one would be pinning the metric to flatter itself.
    let _ = std::fs::remove_dir_all(&dir);
}

/// Run `devmap --json pdg <file> [extra]` over one fixture file in its own
/// directory and return the parsed answer.
fn pdg_json(label: &str, source: &str, extra: &[&str]) -> serde_json::Value {
    let dir = std::env::temp_dir().join(format!("devmap-pdg-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("subject.py");
    std::fs::write(&file, source).unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_devmap"))
        .current_dir(&dir)
        .env("DEVMAP_AUTOSPAWN", "0")
        .args(["--json", "--progress", "never", "pdg"])
        .arg(&file)
        .args(extra)
        .output()
        .expect("run devmap pdg");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        output.status.success(),
        "{label}: {} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("pdg --json returns JSON")
}

fn pdg_function_names(answer: &serde_json::Value) -> Vec<String> {
    answer["functions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| row["function"].as_str().map(str::to_string))
        .collect()
}

/// A1-1: a sink that Python runs only in a for-else, while-else, or try-else
/// suite used to be absent, and `--taint` then dropped the function.
#[test]
fn pdg_taint_lists_a_sink_that_runs_only_in_an_else_suite() {
    for (label, source, sink) in [
        (
            "for-else",
            "def f(c):\n    for _ in range(1):\n        pass\n    else:\n        os.system(c)\n",
            "5:c",
        ),
        (
            "while-else",
            "def f(c):\n    while False:\n        pass\n    else:\n        os.system(c)\n",
            "5:c",
        ),
        (
            "try-else",
            "def f(c):\n    try:\n        pass\n    except Exception:\n        pass\n    else:\n        os.system(c)\n",
            "7:c",
        ),
        (
            "unicode-else",
            "def f(名前):\n    for _ in range(1):\n        pass\n    else:\n        os.system(名前)\n",
            "5:名前",
        ),
    ] {
        let answer = pdg_json(label, source, &["--taint"]);
        assert_eq!(answer["complete"], serde_json::json!(true), "{label} {answer:#}");
        let names = pdg_function_names(&answer);
        assert!(
            names.iter().any(|name| name.ends_with("::f")),
            "{label} dropped the function: {answer:#}"
        );
        let listed: Vec<&str> = answer["functions"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|row| row["taint_sinks"].as_array().into_iter().flatten())
            .filter_map(|value| value.as_str())
            .collect();
        assert!(
            listed.contains(&sink),
            "{label} missing {sink} in {listed:?} from {answer:#}"
        );
    }
}

/// devmap-query-03: a sink in a `return` operand was invisible, and `--taint`
/// drops every function with no recorded sink, so this function vanished.
#[test]
fn pdg_taint_lists_a_sink_in_a_return_operand() {
    let answer = pdg_json(
        "taint-return",
        "import subprocess\n\ndef run(cmd):\n    return subprocess.run(cmd, shell=True)\n",
        &["--taint"],
    );
    let names = pdg_function_names(&answer);
    assert!(
        names.iter().any(|name| name.ends_with("::run")),
        "{answer:#}"
    );
    assert_eq!(answer["complete"], serde_json::json!(true), "{answer:#}");
}

/// J-1: a file the grammar cannot read used to answer `functions: []`,
/// `total: 0`, exactly what an empty module answers.
#[test]
fn pdg_reports_a_grammar_failure_as_a_distinct_status() {
    let broken = pdg_json("broken", "def (:::\n", &[]);
    assert_ne!(broken["parse"], serde_json::json!("ok"), "{broken:#}");
    assert_eq!(broken["complete"], serde_json::json!(false), "{broken:#}");
    assert!(
        !broken["skipped"].as_array().is_none_or(Vec::is_empty),
        "an unreadable region must be named: {broken:#}"
    );

    let empty = pdg_json("empty", "", &[]);
    assert_eq!(empty["parse"], serde_json::json!("ok"), "{empty:#}");
    assert_eq!(empty["complete"], serde_json::json!(true), "{empty:#}");
    assert_eq!(empty["functions"], serde_json::json!([]), "{empty:#}");
    assert_eq!(empty["skipped"], serde_json::json!([]), "{empty:#}");
}

/// devmap-query-05: a function with a syntax error inside it is refused by
/// name rather than built from part of its body, and a sibling that parses
/// still builds.
#[test]
fn pdg_names_a_function_with_a_syntax_error_instead_of_building_part_of_it() {
    let answer = pdg_json(
        "partial",
        "def good(x):\n    return x\n\ndef bad(y):\n    z = (y +\n    return z\n",
        &[],
    );
    assert_eq!(answer["complete"], serde_json::json!(false), "{answer:#}");
    assert_eq!(answer["parse"], serde_json::json!("partial"), "{answer:#}");
    let built = pdg_function_names(&answer);
    assert!(
        built.iter().any(|name| name.ends_with("::good")),
        "{answer:#}"
    );
    assert!(
        !built.iter().any(|name| name.ends_with("::bad")),
        "{answer:#}"
    );
}
