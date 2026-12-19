//! The gate, and proof that each of its parts fails when DevMap regresses.
//!
//! The attacks take a real build of a fixture and break it the way a resolver
//! or liveness regression would (drop a use, bind the namesake, lose a dead
//! row, report a live symbol dead, lower an edge's confidence), then require
//! the scorer to name the break. Without them a scorer that passed everything
//! would look exactly like a DevMap that is correct.

use super::*;

fn fixture(language: &str) -> &'static SmokeFixture {
    SMOKE_FIXTURES
        .iter()
        .find(|f| f.language == language)
        .unwrap_or_else(|| panic!("no {language} fixture"))
}

fn built(language: &str) -> Built {
    build_fixture(fixture(language)).unwrap_or_else(|e| panic!("{language}: {e}"))
}

#[test]
fn every_fixture_meets_every_gate() {
    let results = run_smoke_suite();
    let mut report = Vec::new();
    let mut failed = false;
    for result in &results {
        match result {
            Ok(score) => {
                failed |= !score.passes();
                report.push(score.to_string());
            }
            Err(e) => {
                failed = true;
                report.push(format!("did not build: {e}"));
            }
        }
    }
    let report = report.join("\n");
    println!("{report}");
    assert!(!failed, "devmap-accuracy-smoke gate failed:\n{report}");
}

#[test]
fn the_suite_covers_its_languages_and_every_fixture_has_something_to_judge() {
    let languages: BTreeSet<&str> = SMOKE_FIXTURES.iter().map(|f| f.language).collect();
    for language in ["rust", "go", "python", "typescript", "java", "c"] {
        assert!(languages.contains(language), "no {language} fixture");
    }
    assert_eq!(
        languages.len(),
        SMOKE_FIXTURES.len(),
        "one fixture per language"
    );
    for f in SMOKE_FIXTURES {
        assert!(
            !f.uses.is_empty() && !f.dead.is_empty() && !f.live.is_empty(),
            "{}: every fixture needs uses, dead and live rows",
            f.language
        );
    }
}

#[test]
fn a_dropped_use_fails_recall() {
    let f = fixture("go");
    let mut b = built("go");
    b.resolution.edges.retain(|e| {
        !(e.source_symbol == "main.go::main" && e.target_symbol == "beta/beta.go::Compute")
    });
    let s = score(f, &b);
    assert!(!s.passes());
    assert!(s.recall.hit < s.recall.total);
    assert!(
        s.failures
            .iter()
            .any(|m| m.contains("recall") && m.contains("beta/beta.go::Compute")),
        "{s}"
    );
}

#[test]
fn a_use_bound_to_the_namesake_fails_precision_and_recall() {
    let f = fixture("go");
    let mut b = built("go");
    let edge = b
        .resolution
        .edges
        .iter_mut()
        .find(|e| e.source_symbol == "main.go::main" && e.target_symbol == "main.go::Counter.Add")
        .expect("the build binds c.Add to Counter.Add");
    edge.target_symbol = "main.go::Other.Add".to_string();
    let s = score(f, &b);
    assert!(s.precision.hit < s.precision.total, "{s}");
    assert!(
        s.failures
            .iter()
            .any(|m| m.contains("precision") && m.contains("main.go::Other.Add")),
        "{s}"
    );
    assert!(
        s.failures
            .iter()
            .any(|m| m.contains("recall") && m.contains("main.go::Counter.Add")),
        "{s}"
    );
}

#[test]
fn a_cross_module_namesake_bind_fails_precision() {
    let f = fixture("python");
    let mut b = built("python");
    let edge = b
        .resolution
        .edges
        .iter_mut()
        .find(|e| {
            e.source_symbol == "pkg/app.py::main" && e.target_symbol == "pkg/alpha.py::compute"
        })
        .expect("the build binds the imported compute");
    edge.target_symbol = "pkg/beta.py::compute".to_string();
    // beta.compute is also a real use from main, so retarget a second
    // namesake to a pair that is not: alpha's compute from Meter.bump.
    let extra = {
        let mut e = edge.clone();
        e.source_symbol = "pkg/app.py::Meter.bump".to_string();
        e.target_symbol = "pkg/alpha.py::compute".to_string();
        e
    };
    b.resolution.edges.push(extra);
    let s = score(f, &b);
    assert!(
        s.failures
            .iter()
            .any(|m| m.contains("precision") && m.contains("pkg/app.py::Meter.bump")),
        "{s}"
    );
    assert!(
        s.failures
            .iter()
            .any(|m| m.contains("recall") && m.contains("pkg/alpha.py::compute")),
        "{s}"
    );
}

#[test]
fn a_use_demoted_below_the_confident_tier_fails_recall() {
    let f = fixture("rust");
    let mut b = built("rust");
    for e in b.resolution.edges.iter_mut() {
        if e.source_symbol == "src/lib.rs::run" && e.target_symbol == "src/alpha.rs::compute" {
            e.confidence = devmap_extract::model::Confidence(0.5);
        }
    }
    let s = score(f, &b);
    assert!(
        s.failures
            .iter()
            .any(|m| m.contains("recall") && m.contains("src/alpha.rs::compute")),
        "{s}"
    );
}

#[test]
fn a_lost_dead_row_fails_dead() {
    let f = fixture("typescript");
    let mut b = built("typescript");
    b.analysis
        .dead_symbols
        .retain(|r| format!("{}::{}", r.file_path, r.symbol_name) != "src/app.ts::unusedLocal");
    let s = score(f, &b);
    assert!(
        s.failures
            .iter()
            .any(|m| m.starts_with("dead:") && m.contains("unusedLocal")),
        "{s}"
    );
}

#[test]
fn a_live_symbol_reported_confidently_dead_fails_live() {
    let f = fixture("rust");
    let mut b = built("rust");
    let mut row = b
        .analysis
        .dead_symbols
        .iter()
        .find(|r| format!("{}::{}", r.file_path, r.symbol_name) == "src/lib.rs::unused_helper")
        .expect("unused_helper is reported dead")
        .clone();
    row.file_path = "src/alpha.rs".to_string();
    row.symbol_name = "double".to_string();
    row.confidence = 0.9;
    b.analysis.dead_symbols.push(row);
    let s = score(f, &b);
    assert!(
        s.failures
            .iter()
            .any(|m| m.starts_with("live:") && m.contains("src/alpha.rs::double")),
        "{s}"
    );
}

#[test]
fn truth_naming_a_symbol_the_build_lacks_fails_rather_than_passing_vacuously() {
    let mut f = *fixture("c");
    f.live = &["src/main.c::helpr"];
    let s = score(&f, &built("c"));
    assert!(
        s.failures
            .iter()
            .any(|m| m.contains("no symbol for") && m.contains("helpr")),
        "{s}"
    );
}

#[test]
fn a_gate_with_nothing_to_judge_fails() {
    let mut f = *fixture("c");
    f.dead = &[];
    let s = score(&f, &built("c"));
    assert!(
        s.failures
            .iter()
            .any(|m| m.starts_with("dead is unmeasured")),
        "{s}"
    );
    assert!(!Ratio::default().met());
}
