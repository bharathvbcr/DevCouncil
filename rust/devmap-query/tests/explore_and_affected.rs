//! `explore` and `affected` — the two query surfaces that used to be answered
//! by a second engine in Python.
//!
//! The Python `CodeIntelQueryEngine` loaded a whole `CodeGraph` into process
//! memory and walked it there, and its answers overclaimed in four specific
//! ways. Every test here pins the repaired behaviour, and each names the claim
//! it would have let through:
//!
//! * a definition list cut *before* it was ranked (R7),
//! * a source snippet that could not be read reported as an empty one (Class A),
//! * an affected-test list derived from a list the token budget had already
//!   trimmed, with no counter saying so,
//! * a target that matched nothing reported as a target with no impact.

use devmap_extract::extract_file;
use devmap_query::{Request, ResolutionAvailability, StoreQueryEngine, BYTES_PER_TOKEN};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};
use std::path::{Path, PathBuf};

/// A scratch directory named for the test using it.
fn scratch(name: &str) -> PathBuf {
    // macOS `temp_dir()` is a symlink (`/var` -> `/private/var`); the recorded
    // repo root is always canonical, so the fixture's must be too.
    crate::testdir::create(&format!("explore-{name}"))
        .canonicalize()
        .unwrap()
}

const CORE: &str =
    "def render(rows):\n    return sum(rows)\n\n\ndef render_helper(rows):\n    return rows\n";
const SERVICE: &str = "from core import render\n\n\ndef serve(rows):\n    return render(rows)\n";
const TEST_DIRECT: &str =
    "from core import render\n\n\ndef test_render(rows):\n    return render(rows)\n";
const TEST_INDIRECT: &str =
    "from service import serve\n\n\ndef test_serve(rows):\n    return serve(rows)\n";

/// Four files: a helper, a direct caller, a test that calls the helper, and a
/// test that reaches it only through the caller.
///
/// The two-hop test is what makes the derivation tests meaningful — a
/// depth-limited or budget-trimmed walk loses it and keeps the one-hop test, so
/// "the answer got shorter" is observable rather than theoretical.
fn fixture(root: &Path) -> Store {
    let files = [
        ("core.py", CORE),
        ("service.py", SERVICE),
        ("tests/test_direct.py", TEST_DIRECT),
        ("tests/test_indirect.py", TEST_INDIRECT),
    ];
    std::fs::create_dir_all(root.join("tests")).unwrap();
    let mut extractions = Vec::new();
    for (path, body) in files {
        std::fs::write(root.join(path), body).unwrap();
        extractions.push(extract_file(path, body));
    }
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
                repo_root: Some(root.to_string_lossy().into_owned()),
                ..GenerationWriteOpts::default()
            },
        )
        .unwrap();
    store
}

#[test]
fn zero_depth_affected_tests_only_reports_seed_tests() {
    let root = scratch("zero-depth");
    let store = fixture(&root);
    let engine = StoreQueryEngine::new(&store);
    let answer = engine
        .affected_tests(&["render".into()], 8_000, 0.0, 0)
        .unwrap();
    assert!(answer.tests.items.is_empty(), "{:?}", answer.tests.items);
    assert!(answer.blast_radius.layers.items.is_empty());
    assert!(answer
        .tests
        .walk_incomplete
        .as_deref()
        .unwrap_or_default()
        .contains("depth 0"));
    let seed = engine
        .affected_tests(&["test_render".into()], 8_000, 0.0, 0)
        .unwrap();
    assert_eq!(seed.tests.items.len(), 1);
    assert_eq!(seed.tests.items[0].depth, 0);
}

/// The best match survives a cut of one, whatever its path sorts like.
///
/// Python built its match list as `exact_matches + partial_matches` and then
/// sliced `[:limit]`, so within each half the order was whatever the store
/// yielded. `render_helper` contains `render`; `render` *is* `render`. A
/// one-definition answer that returns the helper is not a smaller answer, it is
/// the wrong one.
#[test]
fn one_definition_is_the_highest_ranked_one_not_the_first_row() {
    let root = scratch("rank");
    let store = fixture(&root);
    let engine = StoreQueryEngine::new(&store);

    let report = engine.explore("render", 1, 8_000, 0.0, 3).unwrap();

    assert_eq!(
        report.definitions.shown, 1,
        "asked for one definition, got {}",
        report.definitions.shown
    );
    assert_eq!(
        report.definitions.items[0].symbol_name, "render",
        "the exact match must outrank the substring match"
    );
    assert!(
        report.definitions.items[0].score >= 1.0,
        "an exact name match scores 1.0, got {}",
        report.definitions.items[0].score
    );
}

/// A capped list reports the count it was capped from.
///
/// R7: `shown + hidden == total`, `truncated == (hidden > 0)`, and `total` is
/// what the index holds — not the size of the page the budget could show.
/// `DevMapClient._budgeted` enforces exactly these three on the wire, so a
/// response that breaks them is not merely misleading, it is unreadable.
#[test]
fn a_capped_definition_list_carries_the_total_it_was_capped_from() {
    let root = scratch("counts");
    let store = fixture(&root);
    let engine = StoreQueryEngine::new(&store);

    let full = engine.explore("render", 20, 8_000, 0.0, 3).unwrap();
    assert!(
        full.definitions.total >= 2,
        "fixture must offer more than one match, got {}",
        full.definitions.total
    );

    let capped = engine.explore("render", 1, 8_000, 0.0, 3).unwrap();
    assert_eq!(
        capped.definitions.total, full.definitions.total,
        "the total must describe the index, not the page"
    );
    assert_eq!(
        capped.definitions.shown + capped.definitions.hidden,
        capped.definitions.total,
        "shown + hidden must equal total"
    );
    assert!(
        capped.definitions.truncated,
        "a list with hidden items must say it is truncated"
    );
    assert!(
        capped.definitions.tokens_used <= capped.budget.definitions,
        "the packer spent {} against a {} definition allowance",
        capped.definitions.tokens_used,
        capped.budget.definitions
    );
}

/// Every part of one `explore` answer fits inside the one budget it was given.
///
/// The report is four sections funded from a single number, so "the definition
/// list fit" is not the same claim as "the answer fit". The split is published
/// in `budget` precisely so this can be checked rather than trusted.
#[test]
fn the_whole_report_stays_inside_the_budget_it_was_given() {
    let root = scratch("budget");
    let store = fixture(&root);
    let engine = StoreQueryEngine::new(&store);

    let budget = 4_000u32;
    let report = engine.explore("render", 20, budget, 0.0, 3).unwrap();

    let edge_spend: u32 = report
        .definitions
        .items
        .iter()
        .map(|definition| definition.callers.tokens_used + definition.callees.tokens_used)
        .sum();
    let total_spend =
        report.definitions.tokens_used + edge_spend + report.blast_radius.layers.tokens_used;
    assert!(
        total_spend <= budget,
        "the composed answer spent {total_spend} against a {budget} budget \
         (definitions {}, edges {edge_spend}, blast {})",
        report.definitions.tokens_used,
        report.blast_radius.layers.tokens_used
    );
    for definition in &report.definitions.items {
        assert!(
            definition.callers.tokens_used <= report.budget.edges_per_direction,
            "one caller list spent {} against a {} per-direction allowance",
            definition.callers.tokens_used,
            report.budget.edges_per_direction
        );
    }
}

/// A snippet that could not be read is not an empty snippet.
///
/// Class A. Python's `_snippet` returned `""` for a file it could not open and
/// `""` for a symbol whose span was empty, so "we did not look" and "there is
/// nothing there" arrived identically. Here the reason travels with the
/// definition and the span collapses to `(0, 0)` rather than claiming lines
/// nobody read.
#[test]
fn an_unreadable_source_file_reports_why_instead_of_an_empty_snippet() {
    let root = scratch("classa");
    let store = fixture(&root);
    // Indexed, then gone: exactly what a query against a generation built
    // before a delete sees.
    std::fs::remove_file(root.join("core.py")).unwrap();
    let engine = StoreQueryEngine::new(&store);

    let report = engine.explore("render", 5, 8_000, 0.0, 3).unwrap();
    let definition = report
        .definitions
        .items
        .iter()
        .find(|definition| definition.file_path == "core.py")
        .expect("the deleted file is still indexed and must still be returned");

    assert!(
        definition.source.is_empty(),
        "nothing could be read, so there is no source to show"
    );
    let reason = definition
        .source_unavailable_reason
        .as_deref()
        .expect("an unread file must say it was unread, not present an empty body");
    assert!(
        reason.contains("core.py"),
        "the reason must name the file it is about, got {reason:?}"
    );
    assert_eq!(
        definition.span,
        (0, 0),
        "a line range nobody could compute must not be asserted"
    );
}

/// The affected-test list comes from the walk, not from the trimmed layers.
///
/// The blast radius is sampled per band and then packed into a token budget,
/// and both trims are reported *on the radius*. Deriving the test list from the
/// trimmed layers would drop tests whose band the budget cut, and the test
/// list's own counters would then describe a complete answer over an already
/// incomplete set — a capped sample presented as coverage.
///
/// The budget here is deliberately tiny, so the radius carries almost nothing;
/// the two-hop test must still be found.
#[test]
fn affected_tests_survive_a_budget_that_trims_the_blast_radius() {
    let root = scratch("derivation");
    let store = fixture(&root);
    let engine = StoreQueryEngine::new(&store);

    let generous = engine
        .affected_tests(&["render".to_string()], 8_000, 0.0, 3)
        .unwrap();
    let starved = engine
        .affected_tests(&["render".to_string()], 60, 0.0, 3)
        .unwrap();

    let generous_paths: Vec<&str> = generous
        .tests
        .items
        .iter()
        .map(|test| test.path.as_str())
        .collect();
    assert!(
        generous_paths.contains(&"tests/test_indirect.py"),
        "the two-hop test must be reachable at all: {generous_paths:?}"
    );
    assert!(
        starved.blast_radius.layers.truncated || starved.blast_radius.layers.shown == 0,
        "the tiny budget must actually trim the radius, or this test proves nothing"
    );
    assert_eq!(
        starved.tests.total, generous.tests.total,
        "the test count must come from the walk, so a budget that trims the \
         radius cannot shrink it"
    );
}

/// Nearest first, so a trimmed list keeps the tests most likely to break.
#[test]
fn affected_tests_are_ranked_by_distance_before_they_are_truncated() {
    let root = scratch("ranking");
    let store = fixture(&root);
    let engine = StoreQueryEngine::new(&store);

    let report = engine
        .affected_tests(&["render".to_string()], 8_000, 0.0, 3)
        .unwrap();
    let depths: Vec<usize> = report.tests.items.iter().map(|test| test.depth).collect();
    let mut sorted = depths.clone();
    sorted.sort_unstable();
    assert_eq!(depths, sorted, "tests must be ordered nearest-first");
    let direct = report
        .tests
        .items
        .iter()
        .find(|test| test.path == "tests/test_direct.py")
        .expect("the direct caller's test must be present");
    let indirect = report
        .tests
        .items
        .iter()
        .find(|test| test.path == "tests/test_indirect.py")
        .expect("the two-hop test must be present");
    assert!(
        direct.depth < indirect.depth,
        "a direct caller's test must rank above a two-hop one: {} vs {}",
        direct.depth,
        indirect.depth
    );
}

/// A target that matched nothing is named, not silently dropped.
///
/// Python resolved targets to node ids and moved on; a typo produced an empty
/// seed set and an empty answer that read as "nothing is affected". That is the
/// flattering reading of "we did not look", and it is the reading a caller acts
/// on when deciding which tests to run.
#[test]
fn a_target_that_matches_nothing_is_reported_rather_than_answered_as_zero() {
    let root = scratch("unmatched");
    let store = fixture(&root);
    let engine = StoreQueryEngine::new(&store);

    let report = engine
        .affected_tests(&["no_such_symbol_anywhere".to_string()], 2_000, 0.0, 3)
        .unwrap();

    assert_eq!(
        report.blast_radius.unmatched_targets,
        vec!["no_such_symbol_anywhere".to_string()],
        "an unmatched target must be named"
    );
    assert!(
        matches!(
            report.blast_radius.layers.resolution,
            ResolutionAvailability::Unavailable { .. }
        ),
        "a radius with no seed must be unavailable, not an available zero"
    );
    assert_eq!(
        report.tests.resolution, report.blast_radius.layers.resolution,
        "an affected-tests response with no matching target must be unavailable, not an available zero"
    );
    assert!(
        report.tests.walk_incomplete.is_none(),
        "an unavailable response must not duplicate an unmatched-target warning in walk_incomplete: {:?}",
        report.tests.walk_incomplete
    );
    assert!(
        report.blast_radius.layers.walk_incomplete.is_none(),
        "an unavailable blast radius must not duplicate an unmatched-target warning in walk_incomplete: {:?}",
        report.blast_radius.layers.walk_incomplete
    );

    // A mix must not let the matched half vouch for the unmatched half.
    let mixed = engine
        .affected_tests(
            &["render".to_string(), "no_such_symbol_anywhere".to_string()],
            8_000,
            0.0,
            8,
        )
        .unwrap();
    assert_eq!(
        mixed.blast_radius.unmatched_targets,
        vec!["no_such_symbol_anywhere".to_string()],
        "the unmatched target must still be named when another target matched"
    );
    assert!(
        !mixed.blast_radius.seeds.is_empty(),
        "the matched target must still seed the walk"
    );
    assert_eq!(
        mixed.tests.resolution,
        ResolutionAvailability::Available,
        "a partial match must still return available results for the matched targets"
    );
    assert!(
        mixed
            .tests
            .walk_incomplete
            .as_deref()
            .is_some_and(|reason| reason.contains("1 target(s)")),
        "partial unmatched targets must mark tests.walk_incomplete: {:?}",
        mixed.tests.walk_incomplete
    );
    assert_eq!(
        mixed.blast_radius.layers.walk_incomplete, mixed.tests.walk_incomplete,
        "partial unmatched targets must mark blast_radius.layers.walk_incomplete identically"
    );

    // Partial unmatched targets coinciding with a depth cap must preserve both reasons.
    let mixed_capped = engine
        .affected_tests(
            &["render".to_string(), "no_such_symbol_anywhere".to_string()],
            8_000,
            0.0,
            1,
        )
        .unwrap();
    let capped_reason = mixed_capped
        .tests
        .walk_incomplete
        .as_deref()
        .expect("mixed depth-capped walk must be incomplete");
    assert!(
        capped_reason.contains("1 target(s)") && capped_reason.contains(';'),
        "combined walk_incomplete must keep both depth-cap and unmatched-target reasons: {capped_reason}"
    );
    assert_eq!(
        mixed_capped.blast_radius.layers.walk_incomplete,
        mixed_capped.tests.walk_incomplete,
    );
}

/// A radius stopped by its depth bound says so.
///
/// `truncated`/`hidden` describe the budget and cannot express a walk that
/// withheld an unknown quantity; `walk_incomplete` is the field that can, and
/// without it a depth-1 radius reads as the whole blast radius.
#[test]
fn a_depth_capped_radius_reports_that_it_is_a_lower_bound() {
    let root = scratch("capped");
    let store = fixture(&root);
    let engine = StoreQueryEngine::new(&store);

    let shallow = engine
        .affected_tests(&["render".to_string()], 8_000, 0.0, 1)
        .unwrap();
    assert!(
        shallow.blast_radius.layers.walk_incomplete.is_some(),
        "a walk stopped at depth 1 with more graph beyond it must say so"
    );
    assert!(
        shallow.tests.walk_incomplete.is_some(),
        "a test list derived from a capped walk is a lower bound and must say so"
    );

    let deep = engine
        .affected_tests(&["render".to_string()], 8_000, 0.0, 8)
        .unwrap();
    assert!(
        deep.blast_radius.layers.walk_incomplete.is_none(),
        "a walk that ran out of graph must not claim to have been cut short: {:?}",
        deep.blast_radius.layers.walk_incomplete
    );
}

/// An empty store answers "unavailable", never "no matches".
#[test]
fn an_unbuilt_store_is_unavailable_rather_than_empty() {
    let store = Store::open_in_memory().unwrap();
    let engine = StoreQueryEngine::new(&store);

    let explored = engine.explore("render", 20, 8_000, 0.0, 3).unwrap();
    assert!(
        matches!(
            explored.definitions.resolution,
            ResolutionAvailability::Unavailable { .. }
        ),
        "an unbuilt store must not report zero matches as a measured answer"
    );

    let affected = engine
        .affected_tests(&["render".to_string()], 2_000, 0.0, 3)
        .unwrap();
    assert!(
        matches!(
            affected.tests.resolution,
            ResolutionAvailability::Unavailable { .. }
        ),
        "an unbuilt store must not report zero affected tests as a measured answer"
    );
}

/// More targets than the fan-out bound is refused, not trimmed.
///
/// The same rule `neighbors` applies: answering the first sixteen of twenty
/// hands back a short list that reads exactly like a complete one.
#[test]
fn too_many_affected_targets_are_refused() {
    let root = scratch("fanout");
    let store = fixture(&root);
    let engine = StoreQueryEngine::new(&store);

    let targets: Vec<String> = (0..devmap_query::MAX_AFFECTED_BATCH_TARGETS + 1)
        .map(|index| format!("target_{index}"))
        .collect();
    let error = engine
        .affected_tests(&targets, 2_000, 0.0, 3)
        .expect_err("an over-long target list must be refused");
    assert!(
        error.to_string().contains("at most"),
        "the refusal must say what the bound is, got {error}"
    );
}

/// Directory and filename shapes that are tests, and near-misses that are not.
///
/// Python asked `"/test" in "/" + path`, which counted `src/testing_utils.py`,
/// `lib/latest/mod.rs` and `app/protester/main.go` as tests. Recorded as a
/// deliberate divergence: the affected-test list gets shorter, and everything
/// that leaves it was never a test.
#[test]
fn test_path_detection_matches_directories_and_affixes_not_substrings() {
    for path in [
        "tests/test_thing.py",
        "src/__tests__/widget.tsx",
        "pkg/foo_test.go",
        "web/widget.spec.ts",
        "web/widget.test.tsx",
        "spec/models/user_spec.rb",
        "src/FooTest.java",
        "e2e/checkout.ts",
    ] {
        assert!(devmap_query::is_test_path(path), "{path} is a test path");
    }
    for path in [
        "src/testing_utils.py",
        "lib/latest/mod.rs",
        "app/protester/main.go",
        "src/contest.py",
        "src/attestation.rs",
    ] {
        assert!(
            !devmap_query::is_test_path(path),
            "{path} merely contains the substring and is not a test path"
        );
    }
}

/// Symbols in the wide fixture's hub file.
const WIDE_HUBS: usize = 30;
/// Seeds a target of that file's path produces: its symbols and its own node.
const WIDE_SEEDS: u64 = WIDE_HUBS as u64 + 1;
/// Callers of those hubs: one inbound band wider than the 50-node sample.
const WIDE_CALLERS: usize = 70;

/// One file of `WIDE_HUBS` functions, one file of `WIDE_CALLERS` functions that
/// each call one of them, and a test that calls the first.
///
/// A file-path target seeds one start per symbol in the file, so this is the
/// shape that produced a 166-seed `blast_radius.seeds` on a real repository:
/// the seeds are as many as the file has symbols, and the first inbound band is
/// as wide as the callers' sample allows.
fn wide_fixture(root: &Path) -> Store {
    let hubs: String = (0..WIDE_HUBS)
        .map(|i| format!("def hub_{i:02}(x):\n    return x\n\n\n"))
        .collect();
    let names: Vec<String> = (0..WIDE_HUBS).map(|i| format!("hub_{i:02}")).collect();
    let mut callers = format!("from hub import {}\n\n\n", names.join(", "));
    for i in 0..WIDE_CALLERS {
        callers.push_str(&format!(
            "def caller_{i:02}(x):\n    return hub_{:02}(x)\n\n\n",
            i % WIDE_HUBS
        ));
    }
    let test = "from hub import hub_00\n\n\ndef test_hub(x):\n    return hub_00(x)\n";
    let files = [
        ("hub.py", hubs.as_str()),
        ("callers.py", callers.as_str()),
        ("tests/test_hub.py", test),
    ];
    std::fs::create_dir_all(root.join("tests")).unwrap();
    let mut extractions = Vec::new();
    for (path, body) in files {
        std::fs::write(root.join(path), body).unwrap();
        extractions.push(extract_file(path, body));
    }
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
                repo_root: Some(root.to_string_lossy().into_owned()),
                ..GenerationWriteOpts::default()
            },
        )
        .unwrap();
    store
}

/// What the packer charges for a listed seed id: its bytes over
/// [`BYTES_PER_TOKEN`], plus one for the separator. Derived here from the
/// cost function, not from a count.
fn seed_cost(seeds: &[String]) -> u32 {
    seeds
        .iter()
        .map(|seed| u32::try_from(seed.len()).unwrap() / BYTES_PER_TOKEN + 1)
        .sum()
}

/// The blast radius as the wire form carries it: fields this crate adds are
/// read by name, so a reader that predates them sees the same JSON it always did.
fn radius_json(radius: &devmap_query::BlastRadius) -> serde_json::Value {
    serde_json::to_value(radius).unwrap()
}

fn json_u64(value: &serde_json::Value, key: &str) -> u64 {
    value
        .get(key)
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0)
}

/// A file-path target seeds one start per symbol; the radius lists a bounded
/// sample of them and says how many it left out.
///
/// `affected` on a 1,500-token budget emitted 166 seed ids, about 60% of the
/// answer, charged to nothing: neither the test list nor the layers paid for
/// them, so the answer could exceed the budget it was given.
#[test]
fn a_wide_seed_list_is_sampled_and_the_omission_is_counted() {
    let root = scratch("wide-seeds");
    let store = wide_fixture(&root);
    let engine = StoreQueryEngine::new(&store);

    let answer = engine
        .affected_tests(&["hub.py".to_string()], 400, 0.0, 3)
        .unwrap();
    let radius = radius_json(&answer.blast_radius);

    let seeds = &answer.blast_radius.seeds;
    let total = json_u64(&radius, "seeds_total");
    let omitted = json_u64(&radius, "seeds_omitted");
    assert!(
        seeds.len() <= 10,
        "{} seed ids listed; the list is a sample, not the whole target",
        seeds.len()
    );
    assert_eq!(
        total, WIDE_SEEDS,
        "seeds_total must be the number of starts the target matched"
    );
    assert_eq!(
        omitted,
        total - seeds.len() as u64,
        "seeds_omitted must account for every seed not listed"
    );
    assert!(omitted > 0, "the fixture must exceed the seed cap");
}

/// A seed list that fits is neither trimmed nor annotated.
#[test]
fn a_short_seed_list_keeps_its_wire_form() {
    let root = scratch("short-seeds");
    let store = fixture(&root);
    let engine = StoreQueryEngine::new(&store);

    let answer = engine
        .affected_tests(&["render".to_string()], 8_000, 0.0, 3)
        .unwrap();
    let radius = radius_json(&answer.blast_radius);

    assert!(!answer.blast_radius.seeds.is_empty());
    assert_eq!(json_u64(&radius, "seeds_omitted"), 0);
    assert!(
        radius.get("seeds_omitted").is_none(),
        "a complete seed list must not grow an omitted-count key"
    );
}

/// An over-budget first band is shrunk to fit, not withheld.
///
/// The packer breaks on the first band that does not fit, so a budget one node
/// short of the 50-node sample showed 0 of N bands: the single most useful band
/// was the one dropped. The band's `node_count` stays exact and the nodes it no
/// longer lists are counted in `nodes_omitted`.
#[test]
fn an_over_budget_first_band_is_trimmed_rather_than_withheld() {
    let root = scratch("first-band");
    let store = wide_fixture(&root);
    let engine = StoreQueryEngine::new(&store);

    let answer = engine
        .affected_tests(&["hub.py".to_string()], 400, 0.0, 3)
        .unwrap();
    let layers = &answer.blast_radius.layers;

    assert!(
        layers.shown >= 1,
        "the first band was withheld outright: shown {} of {}",
        layers.shown,
        layers.total
    );
    let first = &layers.items[0];
    assert_eq!(first.depth, 1);
    let roomy = engine
        .affected_tests(&["hub.py".to_string()], 8_000, 0.0, 3)
        .unwrap();
    assert!(
        first.node_count >= WIDE_CALLERS as u32,
        "the fixture's first band holds at least its {WIDE_CALLERS} callers"
    );
    assert_eq!(
        first.node_count, roomy.blast_radius.layers.items[0].node_count,
        "trimming the listing must never change the count"
    );
    assert!(first.nodes_omitted > 0, "the band had to be trimmed to fit");
    assert_eq!(
        first.nodes.len() as u32 + first.nodes_omitted,
        first.node_count,
        "every unlisted node must be counted"
    );
}

/// Seeds, tests and bands are paid out of one budget.
#[test]
fn seeds_tests_and_layers_fit_one_budget() {
    let root = scratch("one-budget");
    let store = wide_fixture(&root);
    let engine = StoreQueryEngine::new(&store);

    for budget in [200u32, 400, 1_500] {
        let answer = engine
            .affected_tests(&["hub.py".to_string()], budget, 0.0, 3)
            .unwrap();
        let spent = answer.tests.tokens_used
            + answer.blast_radius.layers.tokens_used
            + seed_cost(&answer.blast_radius.seeds);
        assert!(
            spent <= budget,
            "budget {budget}: tests {} + layers {} + seeds {} = {spent}",
            answer.tests.tokens_used,
            answer.blast_radius.layers.tokens_used,
            seed_cost(&answer.blast_radius.seeds),
        );
    }
}

/// `impact --layers` and `explore` pack their radius through the same code, so
/// the seed sample and its counters appear there too.
#[test]
fn layered_impact_samples_its_seeds_like_affected() {
    let root = scratch("layered-seeds");
    let store = wide_fixture(&root);
    let engine = StoreQueryEngine::new(&store);

    let answer = engine
        .impact_layered(Request {
            query: "hub.py".to_string(),
            token_budget: 800,
            min_confidence: 0.0,
            max_depth: 3,
        })
        .unwrap();
    let radius = radius_json(&answer.blast_radius);

    assert!(answer.blast_radius.seeds.len() <= 10);
    assert_eq!(json_u64(&radius, "seeds_total"), WIDE_SEEDS);
    assert_eq!(
        json_u64(&radius, "seeds_omitted"),
        WIDE_SEEDS - answer.blast_radius.seeds.len() as u64
    );
}

fn build_parity_store(root: &Path, files: &[(&str, &str)]) -> Store {
    let mut extractions = Vec::new();
    for (path, body) in files {
        let full = root.join(path);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&full, body).unwrap();
        extractions.push(extract_file(path, body));
    }
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open(root.join("index.sqlite")).unwrap();
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();
    store
}

/// Batched attribution gap lookups in `explore_once` produce the exact same
/// `walk_incomplete` notes on every definition's callers and callees as
/// individual `impact`/`trace` traversals of each definition.
#[test]
fn batched_explore_once_preserves_per_definition_attribution_gap_notes() {
    let root = scratch("batched-explore-parity");
    let store = build_parity_store(
        &root,
        &[
            (
                "alpha.py",
                "def shared_work(obj):\n    obj.mystery_call()\n    return 1\n\ndef caller_a():\n    return shared_work(None)\n",
            ),
            (
                "beta.py",
                "def shared_work(x):\n    return helper(x)\n\ndef helper(v):\n    return v\n\ndef mystery_call():\n    return 2\n\ndef dynamic_caller(f):\n    f.shared_work()\n",
            ),
        ],
    );
    let engine = StoreQueryEngine::new(&store);
    let report = engine.explore("shared_work", 10, 4000, 0.0, 2).unwrap();
    assert_eq!(
        report.definitions.items.len(),
        2,
        "both definitions of shared_work should be explored"
    );
    let per_dir = report.budget.edges_per_direction;
    for def in &report.definitions.items {
        let single_callees = engine
            .trace(Request {
                query: def.id.clone(),
                token_budget: per_dir,
                min_confidence: 0.0,
                max_depth: 1,
            })
            .unwrap();
        assert_eq!(
            def.callees.walk_incomplete, single_callees.walk_incomplete,
            "batched explore_once callees walk_incomplete drifted for {}",
            def.id
        );
        let batched_targets: Vec<&str> = def
            .callees
            .items
            .iter()
            .map(|e| e.target_symbol.as_str())
            .collect();
        let single_targets: Vec<&str> = single_callees
            .items
            .iter()
            .map(|e| e.target_symbol.as_str())
            .collect();
        assert_eq!(batched_targets, single_targets);
    }
}

/// Multi-seed `impact_layered_many` unions inbound reachability across all
/// seeds in one `blast_walk` and preserves unmatched target reporting.
#[test]
fn impact_layered_many_matches_unioned_single_seed_walks() {
    let root = scratch("impact-layered-many-parity");
    let store = build_parity_store(
        &root,
        &[
            (
                "core.py",
                "def leaf_a():\n    return 1\n\ndef leaf_b():\n    return 2\n",
            ),
            (
                "mid.py",
                "from core import leaf_a, leaf_b\n\ndef mid_a():\n    return leaf_a()\n\ndef mid_both():\n    return leaf_a() + leaf_b()\n",
            ),
            (
                "top.py",
                "from mid import mid_a, mid_both\n\ndef entry():\n    return mid_a() + mid_both()\n",
            ),
        ],
    );
    let engine = StoreQueryEngine::new(&store);
    let seeds = vec![
        "core.py::leaf_a".to_string(),
        "core.py::leaf_b".to_string(),
        "core.py::no_such_symbol".to_string(),
    ];
    let many = engine.impact_layered_many(&seeds, 8000, 0.0, 3).unwrap();
    assert_eq!(
        many.blast_radius.unmatched_targets,
        vec!["core.py::no_such_symbol".to_string()]
    );
    let reached: std::collections::BTreeSet<String> = many
        .blast_radius
        .layers
        .items
        .iter()
        .flat_map(|layer| layer.nodes.iter().cloned())
        .collect();
    assert!(reached.contains("mid.py::mid_a"), "reached: {reached:?}");
    assert!(reached.contains("mid.py::mid_both"), "reached: {reached:?}");
    assert!(reached.contains("top.py::entry"), "reached: {reached:?}");
}

/// Paginating a 130-symbol depth-1 band across multiple pages yields the exact
/// full unsampled set with no duplicates or gaps, and fails closed on
/// generation mismatch or zero page_limit.
#[test]
fn impact_layered_many_paginates_130_symbol_band_without_duplicates_or_gaps() {
    let root = scratch("impact-layered-many-pagination-130");
    let mut callers_src = String::from("from core import hub\n\n");
    let mut expected_d1 = std::collections::BTreeSet::new();
    for i in 0..130 {
        let name = format!("caller_{i:03}");
        callers_src.push_str(&format!("def {name}():\n    return hub()\n\n"));
        expected_d1.insert(format!("callers.py::{name}"));
    }
    // `blast_walk` also reaches the containing file node `core.py` at depth 1.
    expected_d1.insert("core.py".to_string());
    let store = build_parity_store(
        &root,
        &[
            ("core.py", "def hub():\n    return 1\n"),
            ("callers.py", &callers_src),
            (
                "outer.py",
                "from callers import caller_000\n\ndef outer_entry():\n    return caller_000()\n",
            ),
        ],
    );
    let engine = StoreQueryEngine::new(&store);
    let seeds = vec!["core.py::hub".to_string()];

    // Step through every page using the default page size (50) and a generous
    // per-page token budget so pagination exercises multiple pages across the
    // 130-symbol band and spills cleanly into depth 2.
    let mut seen_d1 = Vec::new();
    let mut seen_d2 = Vec::new();
    let mut cursor: Option<devmap_query::BlastBandCursor> = None;
    let mut pages = 0usize;
    let mut first_cursor_gen = None;

    loop {
        let page = if let Some(ref c) = cursor {
            engine
                .impact_layered_many_with_cursor(&seeds, 16_000, 0.0, 3, Some(c))
                .unwrap()
        } else {
            engine.impact_layered_many(&seeds, 16_000, 0.0, 3).unwrap()
        };
        pages += 1;
        assert!(
            page.blast_radius.layers.tokens_used <= 8_000,
            "each page must stay within its layer token budget"
        );
        for layer in &page.blast_radius.layers.items {
            match layer.depth {
                1 => seen_d1.extend(layer.nodes.iter().cloned()),
                2 => seen_d2.extend(layer.nodes.iter().cloned()),
                _ => {}
            }
        }
        match page.blast_radius.next_cursor {
            Some(next) => {
                assert!(
                    page.blast_radius.nodes_omitted > 0,
                    "nodes_omitted must be > 0 whenever next_cursor is Some"
                );
                if first_cursor_gen.is_none() {
                    first_cursor_gen = next.generation_id;
                }
                cursor = Some(next);
            }
            None => {
                assert_eq!(
                    page.blast_radius.nodes_omitted, 0,
                    "final page must report nodes_omitted == 0"
                );
                break;
            }
        }
        assert!(pages < 20, "pagination loop did not converge");
    }

    assert!(
        pages >= 3,
        "130 symbols at page_limit=50 must span at least 3 pages, got {pages}"
    );
    let unique_d1: std::collections::BTreeSet<String> = seen_d1.iter().cloned().collect();
    assert_eq!(
        seen_d1.len(),
        unique_d1.len(),
        "pagination must not emit duplicate depth-1 symbols"
    );
    assert_eq!(
        unique_d1, expected_d1,
        "paginated union must equal the full 130-symbol depth-1 band"
    );
    assert!(
        seen_d2.contains(&"outer.py::outer_entry".to_string()),
        "depth-2 band must also be reached after depth-1 finishes: {seen_d2:?}"
    );

    // Generation mismatch must fail closed.
    let stale_cursor = devmap_query::BlastBandCursor {
        depth: 1,
        after_symbol: Some("callers.py::caller_049".to_string()),
        page_limit: Some(50),
        generation_id: Some(first_cursor_gen.unwrap_or(1).wrapping_add(999)),
    };
    let err = engine
        .impact_layered_many_with_cursor(&seeds, 16_000, 0.0, 3, Some(&stale_cursor))
        .expect_err("generation mismatch must fail closed");
    assert!(
        err.to_string().contains("generation mismatch"),
        "unexpected error: {err}"
    );

    // page_limit == Some(0) must fail closed.
    let zero_limit = devmap_query::BlastBandCursor {
        depth: 1,
        after_symbol: None,
        page_limit: Some(0),
        generation_id: first_cursor_gen,
    };
    assert!(engine
        .impact_layered_many_with_cursor(&seeds, 16_000, 0.0, 3, Some(&zero_limit))
        .is_err());
}

/// Depth-stratified edge quotas in `StoreQueryEngine::impact` keep direct
/// depth-1 callers ahead of alphabetically earlier depth-2/depth-3 edges and
/// report exact `omitted_by_depth` counts in `HonestySummary`.
#[test]
fn impact_depth_stratified_quotas_and_exact_omitted_by_depth() {
    let root = scratch("impact-depth-quotas-honesty");
    let mut z_direct = String::from("from core import hub\n\n");
    let mut a_mid = String::from("import z_direct\n\n");
    let mut a_outer = String::from("import a_mid\n\n");

    for i in 0..12 {
        z_direct.push_str(&format!("def direct_{i:02}():\n    return hub()\n\n"));
        a_mid.push_str(&format!(
            "def mid_{i:02}():\n    return z_direct.direct_{i:02}()\n\n"
        ));
        a_outer.push_str(&format!(
            "def outer_{i:02}():\n    return a_mid.mid_{i:02}()\n\n"
        ));
    }

    let store = build_parity_store(
        &root,
        &[
            ("core.py", "def hub():\n    return 1\n"),
            ("z_direct.py", &z_direct),
            ("a_mid.py", &a_mid),
            ("a_outer.py", &a_outer),
        ],
    );
    let engine = StoreQueryEngine::new(&store);

    // Uncapped query establishes the exact walked counts at every hop depth.
    let full = engine
        .impact(devmap_query::Request {
            query: "core.py::hub".to_string(),
            token_budget: 20_000,
            min_confidence: 0.0,
            max_depth: 3,
        })
        .unwrap();
    assert!(!full.truncated);
    assert!(full.honesty.omitted_by_depth.is_empty());

    let depth_of = |edge: &devmap_resolve::model::ResolvedEdge| -> usize {
        if edge.target_symbol == "core.py::hub" {
            1
        } else if edge.target_file == "z_direct.py" {
            2
        } else {
            3
        }
    };
    let mut full_by_depth: std::collections::BTreeMap<usize, usize> =
        std::collections::BTreeMap::new();
    for edge in &full.items {
        *full_by_depth.entry(depth_of(edge)).or_insert(0) += 1;
    }
    assert_eq!(full_by_depth.get(&1), Some(&12));
    assert_eq!(full_by_depth.get(&2), Some(&12));
    assert_eq!(full_by_depth.get(&3), Some(&12));

    // Budget for 8 edges (8 * EDGE_TOKENS = 200 tokens):
    // Depth-1 (in `z_direct.py`) gets 6 edges (75% quota), depth-2 (in
    // `a_mid.py`) gets 2 edges, depth-3 (in `a_outer.py`) gets 0 edges.
    let capped = engine
        .impact(devmap_query::Request {
            query: "core.py::hub".to_string(),
            token_budget: 8 * devmap_query::engine::EDGE_TOKENS,
            min_confidence: 0.0,
            max_depth: 3,
        })
        .unwrap();
    assert!(capped.truncated);
    assert_eq!(capped.shown, 8);

    let mut kept_by_depth: std::collections::BTreeMap<usize, usize> =
        std::collections::BTreeMap::new();
    for edge in &capped.items {
        *kept_by_depth.entry(depth_of(edge)).or_insert(0) += 1;
    }
    assert_eq!(
        kept_by_depth.get(&1),
        Some(&6),
        "depth-1 callers in z_direct.py must be preserved ahead of a_mid.py/a_outer.py"
    );
    assert_eq!(kept_by_depth.get(&2), Some(&2));
    assert_eq!(kept_by_depth.get(&3), None);

    // HonestySummary.omitted_by_depth must match walked - budgeted at every depth.
    for (&depth, &walked_count) in &full_by_depth {
        let kept_count = kept_by_depth.get(&depth).copied().unwrap_or(0);
        let expected_omitted = walked_count - kept_count;
        assert_eq!(
            capped
                .honesty
                .omitted_by_depth
                .get(&depth)
                .copied()
                .unwrap_or(0),
            expected_omitted,
            "omitted_by_depth mismatch at depth {depth}: {:?}",
            capped.honesty.omitted_by_depth
        );
    }
    assert_eq!(
        capped.honesty.omitted_by_depth.values().sum::<usize>(),
        capped.hidden as usize
    );

    // JSON output must serialize honesty.omitted_by_depth even when caveats is empty.
    let json = serde_json::to_value(&capped).unwrap();
    assert_eq!(json["honesty"]["omitted_by_depth"]["1"], 6);
    assert_eq!(json["honesty"]["omitted_by_depth"]["2"], 10);
    assert_eq!(json["honesty"]["omitted_by_depth"]["3"], 12);
}

/// `affected_tests_with_symbols` with preloaded `latest_test_entry_symbols`
/// returns the exact same report as `affected_tests`.
#[test]
fn affected_tests_with_symbols_matches_affected_tests() {
    let root = scratch("hoisted-affected-tests-parity");
    let store = build_parity_store(
        &root,
        &[
            ("core.py", "def compute():\n    return 42\n"),
            (
                "tests/test_core.py",
                "from core import compute\n\ndef test_compute():\n    assert compute() == 42\n",
            ),
        ],
    );
    let engine = StoreQueryEngine::new(&store);
    let targets = vec!["core.py::compute".to_string()];
    let direct = engine.affected_tests(&targets, 4000, 0.0, 3).unwrap();
    let preloaded = engine.latest_test_entry_symbols().unwrap();
    let hoisted = engine
        .affected_tests_with_symbols(&targets, 4000, 0.0, 3, &preloaded)
        .unwrap();
    assert_eq!(hoisted.tests.items.len(), direct.tests.items.len());
    assert_eq!(
        hoisted
            .tests
            .items
            .iter()
            .map(|t| (&t.path, t.depth))
            .collect::<Vec<_>>(),
        direct
            .tests
            .items
            .iter()
            .map(|t| (&t.path, t.depth))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        hoisted.blast_radius.total_impacted,
        direct.blast_radius.total_impacted
    );
}

/// A batch query with 25 changed files (> MAX_NEIGHBOR_TARGETS = 16) succeeds
/// in one call and returns the exact deduplicated union of `AffectedTest`
/// entries sorted by shortest depth and path.
#[test]
fn batch_affected_query_with_25_targets_chunks_and_merges_by_shortest_depth() {
    let root = scratch("affected-batch-25");
    let mut files: Vec<(String, String)> = Vec::new();
    for i in 0..25 {
        files.push((
            format!("src/mod_{i:02}.py"),
            format!("def fn_{i:02}():\n    return {i}\n"),
        ));
    }
    // Bridge module so test_shared reaches mod_00 at depth 2 and mod_20 at depth 1.
    files.push((
        "src/bridge.py".to_string(),
        "from src.mod_00 import fn_00\n\ndef wrap_00():\n    return fn_00()\n".to_string(),
    ));
    files.push((
        "tests/test_shared.py".to_string(),
        "from src.bridge import wrap_00\nfrom src.mod_20 import fn_20\n\ndef test_shared():\n    assert wrap_00() + fn_20() >= 0\n".to_string(),
    ));
    files.push((
        "tests/test_tail.py".to_string(),
        "from src.mod_24 import fn_24\n\ndef test_tail():\n    assert fn_24() == 24\n".to_string(),
    ));

    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str()))
        .collect();
    let store = build_parity_store(&root, &refs);
    let engine = StoreQueryEngine::new(&store);

    let targets: Vec<String> = (0..25).map(|i| format!("src/mod_{i:02}.py")).collect();
    let report = engine
        .affected_tests(&targets, 60_000, 0.0, 4)
        .expect("25-target batch query must succeed via internal chunking");

    assert!(matches!(
        report.tests.resolution,
        devmap_query::ResolutionAvailability::Available
    ));
    // Backwards-compatible: optional planning fields stay omitted when not requested.
    let val = serde_json::to_value(&report).unwrap();
    assert!(val.get("full_suite_required").is_none());
    assert!(val.get("full_suite_reasons").is_none());
    assert!(val.get("commands").is_none());

    let got: Vec<(&str, usize)> = report
        .tests
        .items
        .iter()
        .map(|t| (t.path.as_str(), t.depth))
        .collect();
    // Both tests are at shortest depth 1 (test_shared reached mod_00 at depth 2
    // in chunk 0 and mod_20 at depth 1 in chunk 1 -> merged to shortest depth 1),
    // sorted alphabetically by path.
    assert_eq!(
        got,
        vec![("tests/test_shared.py", 1), ("tests/test_tail.py", 1)]
    );
}

/// Editing a build manifest or workflow alongside a matched source file must
/// fail closed with `full_suite_required: true` and list the triggering path
/// instead of returning partial `Available` coverage.
#[test]
fn mixed_manifest_and_source_batch_fails_closed() {
    let root = scratch("affected-mixed-manifest");
    let store = build_parity_store(
        &root,
        &[
            ("src/lib.rs", "pub fn compute() -> i32 { 42 }\n"),
            (
                "tests/lib_test.rs",
                "use crate::compute;\n#[test]\nfn t() { assert_eq!(compute(), 42); }\n",
            ),
        ],
    );
    let engine = StoreQueryEngine::new(&store);

    for trigger in [
        "Cargo.toml",
        "Cargo.lock",
        "go.mod",
        ".github/workflows/ci.yml",
    ] {
        let report = engine
            .affected_tests(
                &[trigger.to_string(), "src/lib.rs".to_string()],
                10_000,
                0.0,
                3,
            )
            .expect("mixed batch must return a structured fail-closed report");

        assert_eq!(
            report.full_suite_required,
            Some(true),
            "{trigger} + src/lib.rs must require full suite"
        );
        let reasons = report
            .full_suite_reasons
            .as_ref()
            .expect("full_suite_reasons must be populated");
        assert!(
            reasons.iter().any(|r| r.contains(trigger)),
            "reasons {reasons:?} must name triggering path {trigger}"
        );
        assert!(
            matches!(
                report.tests.resolution,
                devmap_query::ResolutionAvailability::Unavailable { .. }
            ),
            "mixed manifest + source must not return Available coverage for {trigger}"
        );
    }
}

/// Evaluates an unindexed speculative merge commit via `since` + `until` +
/// `plan: true` without running `devmap build` on `until`:
/// - Rust lib change plans `cargo test -p <lib> -p <dependent_bin>`
/// - Go pkg change plans `go test <pkg> <importer>`
/// - JS/TS change plans package-level test command
/// - Newly added `.rs` file absent from the indexed generation is reported in
///   `unindexed_targets` and still mapped to its owning crate + dependents
/// - Newly added unmapped file triggers `full_suite_required: true`.
#[test]
fn unindexed_commit_range_with_plan_maps_rust_go_js_and_new_files() {
    use std::process::Command;

    let root = scratch("affected-unindexed-plan");
    std::fs::create_dir_all(&root).unwrap();

    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&root)
            .args(args)
            .output()
            .expect("git must be available");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    git(&["init"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);

    let write = |rel: &str, body: &str| {
        let p = root.join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(p, body).unwrap();
    };

    // Rust workspace with a library crate and a binary crate depending on it.
    write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/core\", \"crates/cli\"]\n",
    );
    write(
        "crates/core/Cargo.toml",
        "[package]\nname = \"demo-core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write("crates/core/src/lib.rs", "pub fn val() -> i32 { 1 }\n");
    write(
        "crates/cli/Cargo.toml",
        "[package]\nname = \"demo-cli\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ndemo-core = { path = \"../core\" }\n",
    );
    write(
        "crates/cli/src/main.rs",
        "fn main() { println!(\"{}\", demo_core::val()); }\n",
    );
    write(
        "crates/cli/tests/e2e.rs",
        "#[test]\nfn runs() { assert_eq!(demo_core::val(), 1); }\n",
    );

    // Go module with a core package and an importing app package with tests.
    write("go_mod/go.mod", "module example.com/demo\n\ngo 1.22\n");
    write(
        "go_mod/core/core.go",
        "package core\n\nfunc Value() int { return 1 }\n",
    );
    write(
        "go_mod/app/app_test.go",
        "package app\n\nimport (\n\t\"testing\"\n\t\"example.com/demo/core\"\n)\n\nfunc TestValue(t *testing.T) { _ = core.Value() }\n",
    );

    // JS/TS package with package.json.
    write(
        "web/package.json",
        "{\"name\":\"demo-web\",\"scripts\":{\"test\":\"vitest run\"}}\n",
    );
    write("web/src/util.ts", "export const x = 1;\n");

    git(&["add", "."]);
    git(&["commit", "-m", "base"]);
    let base_sha = git(&["rev-parse", "HEAD"]);

    // Index ONLY the base commit!
    let indexed_files = [
        ("crates/core/src/lib.rs", "pub fn val() -> i32 { 1 }\n"),
        (
            "crates/cli/src/main.rs",
            "fn main() { println!(\"{}\", demo_core::val()); }\n",
        ),
        (
            "crates/cli/tests/e2e.rs",
            "#[test]\nfn runs() { assert_eq!(demo_core::val(), 1); }\n",
        ),
        (
            "go_mod/core/core.go",
            "package core\n\nfunc Value() int { return 1 }\n",
        ),
        (
            "go_mod/app/app_test.go",
            "package app\n\nimport (\n\t\"testing\"\n\t\"example.com/demo/core\"\n)\n\nfunc TestValue(t *testing.T) { _ = core.Value() }\n",
        ),
        ("web/src/util.ts", "export const x = 1;\n"),
    ];
    let extractions: Vec<_> = indexed_files
        .iter()
        .map(|(p, b)| extract_file(p, b))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolved = resolver.resolve_all(&extractions).unwrap();
    let analyzed = devmap_analyze::analyze(&extractions, &resolved);
    let store = Store::open_in_memory().unwrap();
    store
        .save_generation_with_opts(
            &extractions,
            &resolved,
            &analyzed,
            GenerationWriteOpts {
                repo_root: Some(root.to_string_lossy().into_owned()),
                ..GenerationWriteOpts::default()
            },
        )
        .unwrap();

    // Commit 2 (UNINDEXED): edits Rust core, Go core, TS util, AND adds a brand
    // new Rust file `crates/core/src/extra.rs` absent from the index.
    write("crates/core/src/lib.rs", "pub fn val() -> i32 { 2 }\n");
    write("crates/core/src/extra.rs", "pub fn extra() -> i32 { 3 }\n");
    write(
        "go_mod/core/core.go",
        "package core\n\nfunc Value() int { return 2 }\n",
    );
    write("web/src/util.ts", "export const x = 2;\n");
    git(&["add", "."]);
    git(&["commit", "-m", "speculative merge commit"]);
    let merge_sha = git(&["rev-parse", "HEAD"]);

    // Commit 3 (UNINDEXED): adds an unmapped file outside any package.
    write("scripts/deploy.sh", "#!/bin/sh\necho hi\n");
    git(&["add", "."]);
    git(&["commit", "-m", "unmapped script"]);
    let unmapped_sha = git(&["rev-parse", "HEAD"]);

    // Move HEAD back to base_sha so merge_sha is NOT even checked out!
    git(&["checkout", &base_sha]);

    let engine = StoreQueryEngine::new(&store);
    let report = engine
        .affected_tests_with_options(&devmap_query::AffectedQueryOptions {
            targets: Vec::new(),
            since: Some(base_sha.clone()),
            until: Some(merge_sha.clone()),
            plan: true,
            token_budget: 20_000,
            min_confidence: 0.0,
            max_depth: 3,
            cursor: None,
            repo_root: Some(root.clone()),
        })
        .expect("unindexed commit-range plan must succeed");

    assert_eq!(report.full_suite_required, Some(false));
    let unindexed = report
        .unindexed_targets
        .as_ref()
        .expect("new file in unindexed commit must be reported in unindexed_targets");
    assert!(
        unindexed.iter().any(|p| p == "crates/core/src/extra.rs"),
        "expected crates/core/src/extra.rs in unindexed_targets, got {unindexed:?}"
    );

    let commands = report
        .commands
        .as_ref()
        .expect("commands must be populated");
    let rust_cmd = commands
        .iter()
        .find(|c| c.kind == "rust")
        .expect("rust command must be planned");
    assert_eq!(rust_cmd.work_dir, ".");
    assert_eq!(
        rust_cmd.argv,
        vec!["cargo", "test", "-p", "demo-cli", "-p", "demo-core"]
    );

    let go_cmd = commands
        .iter()
        .find(|c| c.kind == "go")
        .expect("go command must be planned");
    assert_eq!(go_cmd.work_dir, "go_mod");
    assert_eq!(go_cmd.argv, vec!["go", "test", "example.com/demo/app"]);

    let ts_cmd = commands
        .iter()
        .find(|c| c.kind == "typescript")
        .expect("typescript command must be planned");
    assert_eq!(ts_cmd.work_dir, "web");
    assert_eq!(ts_cmd.argv, vec!["npm", "test"]);

    // Commit 3 with unmapped file must fail closed to full_suite_required: true.
    let fallback = engine
        .affected_tests_with_options(&devmap_query::AffectedQueryOptions {
            targets: Vec::new(),
            since: Some(merge_sha),
            until: Some(unmapped_sha),
            plan: true,
            token_budget: 20_000,
            min_confidence: 0.0,
            max_depth: 3,
            cursor: None,
            repo_root: Some(root.clone()),
        })
        .expect("unmapped commit must return fail-closed report");
    assert_eq!(fallback.full_suite_required, Some(true));
    assert!(fallback
        .full_suite_reasons
        .as_ref()
        .unwrap()
        .iter()
        .any(|r| r.contains("scripts/deploy.sh")));
    assert_eq!(fallback.commands, Some(Vec::new()));
}
