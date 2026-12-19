//! P2.7a, the traversal half: `dead` already prices a symbol in a call-blind
//! file with `CALL_BLIND_REASON`; `impact` and `trace` did not.
//!
//! A call-blind file is one a grammar read cleanly in a language this build has
//! no call extractor for. Every symbol in it has no inbound and no outbound
//! `Calls` edge *by construction*, and the corpus-level coverage marker does not
//! fire for it, because a call-blind file beside Python cannot hide a Python
//! caller (`language_can_reference`). Measured on the original HCL fixture
//! before this test existed:
//!
//! ```text
//! impact(main.tf::variable.region)  shown=0 total=0 Available walk_incomplete=None
//! trace(main.tf::variable.region)   Unavailable { "… has no indexed traversal start" }
//! ```
//!
//! HCL is no longer the fixture: pull request #192 gave it a call extractor, so
//! a `.tf` file is not call-blind any more. CFML is the remaining linked grammar
//! whose capability row declares no call extraction, and it declares no symbols
//! either, so the fixture is a real CFML parse with two declarations added — see
//! [`call_blind_cfml`].
//!
//! The first is the answer an agent reads as "nothing depends on this, safe to
//! change": a check that never ran, reported as one that ran and found nothing.
//! The second refuses, but for a reason that sends the reader looking for a
//! typo rather than telling them the extractor never looked.

use devmap_extract::extract_file;
use devmap_extract::model::{Extraction, ParseOutcome, SymbolKind};
use devmap_query::{Request, ResolutionAvailability, StoreQueryEngine};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

const CALL_BLIND_MARKER: &str = "no call extractor";

/// A clean parse in a language this build extracts no calls for, holding two
/// declarations.
///
/// Synthesised, and it has to be, the way `call_blind_file` in
/// `devmap-analyze/tests/coverage_cap_at_repository_scale.rs` is: `cfml` is the
/// remaining linked call-blind grammar (`hcl` gained a call extractor in #192;
/// `cobol` and `vb` are unlinked), and it produces no declarations at all. So
/// the file is what `extract_file` genuinely produces — `language: "cfml"`, a
/// tree-sitter engine, `ParseOutcome::Clean`, no calls — with the two function
/// symbols a CFML declaration extractor would add. The assumptions are checked,
/// so the day CFML gains a call extractor this fixture fails loudly instead of
/// silently testing a file that is no longer call-blind.
fn call_blind_cfml(path: &str) -> Extraction {
    let mut ext = extract_file(
        path,
        "<cfcomponent>\n  <cffunction name=\"region\">\n  </cffunction>\n\
         <cffunction name=\"regionOut\">\n  </cffunction>\n</cfcomponent>\n",
    );
    assert_eq!(
        ext.language, "cfml",
        "fixture assumption: {path} parses as CFML"
    );
    assert!(
        matches!(ext.parse_outcome, ParseOutcome::Clean),
        "fixture assumption: CFML parses cleanly — {:?}",
        ext.parse_outcome
    );
    assert!(
        ext.calls.is_empty(),
        "fixture assumption: this build extracts no CFML calls"
    );
    assert!(
        ext.is_call_blind(),
        "fixture assumption: CFML is still call-blind"
    );
    for name in ["region", "regionOut"] {
        let mut declared = ext.symbols[0].clone();
        declared.name = name.to_string();
        declared.qualified_name = format!("{path}::{name}");
        declared.kind = SymbolKind::Function;
        ext.symbols.push(declared);
    }
    ext
}

fn corpus() -> Store {
    let extractions = vec![
        extract_file(
            "lib.py",
            "def helper():\n    return 1\n\n\ndef main():\n    return helper()\n",
        ),
        call_blind_cfml("util.cfc"),
    ];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().expect("in-memory store");
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
        )
        .expect("generation writes");
    store
}

fn request(query: &str) -> Request<String> {
    Request {
        query: query.to_string(),
        token_budget: 2_000,
        min_confidence: 0.0,
        max_depth: 3,
    }
}

/// Whether an answer says, somewhere a reader acting on it will see, that the
/// extractor never looked for calls in this language.
fn names_the_blindness(resolution: &ResolutionAvailability, walk_incomplete: Option<&str>) -> bool {
    let refused = matches!(
        resolution,
        ResolutionAvailability::Unavailable { reason } if reason.contains(CALL_BLIND_MARKER)
    );
    refused || walk_incomplete.is_some_and(|reason| reason.contains(CALL_BLIND_MARKER))
}

/// The one that matters: an empty blast radius for a symbol whose language has
/// no call extractor is not a measurement, and must not be published as one.
#[test]
fn an_impact_on_a_call_blind_symbol_is_unavailable_rather_than_empty() {
    let store = corpus();
    let engine = StoreQueryEngine::new(&store);

    let answer = engine.impact(request("util.cfc::region")).expect("impact");
    if answer.total == 0 {
        assert!(
            matches!(
                &answer.resolution,
                ResolutionAvailability::Unavailable { reason } if reason.contains(CALL_BLIND_MARKER)
            ),
            "impact on a CFML symbol answered an empty blast radius as {:?} with \
             walk_incomplete {:?} — the shape of a check that ran and found no \
             callers, for a language whose callers are never extracted",
            answer.resolution,
            answer.walk_incomplete
        );
    }
    assert!(
        names_the_blindness(&answer.resolution, answer.walk_incomplete.as_deref()),
        "impact must name the call-blindness, got {:?} / {:?}",
        answer.resolution,
        answer.walk_incomplete
    );
}

/// The forward direction is blind for the same reason: no call out of the file
/// was ever extracted. A refusal is right; a refusal that blames the query is
/// not.
#[test]
fn a_trace_on_a_call_blind_symbol_names_the_blindness() {
    let store = corpus();
    let engine = StoreQueryEngine::new(&store);

    let answer = engine.trace(request("util.cfc::region")).expect("trace");
    assert!(
        names_the_blindness(&answer.resolution, answer.walk_incomplete.as_deref()),
        "trace on a CFML symbol answered {:?} with walk_incomplete {:?}",
        answer.resolution,
        answer.walk_incomplete
    );
}

/// A scoped trace's "no indexed path" is the one outcome it calls a claim about
/// the graph. With an endpoint in a call-blind file it is a claim about the
/// extractor, and must say so.
#[test]
fn a_scoped_trace_from_a_call_blind_symbol_does_not_claim_no_path() {
    let store = corpus();
    let engine = StoreQueryEngine::new(&store);

    let answer = engine
        .trace_between(Request {
            query: (
                "util.cfc::regionOut".to_string(),
                "lib.py::helper".to_string(),
            ),
            token_budget: 2_000,
            min_confidence: 0.0,
            max_depth: 3,
        })
        .expect("scoped trace");
    assert!(
        names_the_blindness(&answer.resolution, answer.walk_incomplete.as_deref()),
        "scoped trace from a CFML symbol answered {:?} / {:?}",
        answer.resolution,
        answer.walk_incomplete
    );
}

/// The banded form and the composition walk the same seeds through the same
/// kernel, and must not launder the caveat away.
#[test]
fn the_layered_impact_and_neighbors_carry_it_too() {
    let store = corpus();
    let engine = StoreQueryEngine::new(&store);

    let layered = engine
        .impact_layered(request("util.cfc::region"))
        .expect("impact --layers");
    assert!(
        names_the_blindness(
            &layered.edges.resolution,
            layered.edges.walk_incomplete.as_deref()
        ),
        "impact --layers edges answered {:?} / {:?}",
        layered.edges.resolution,
        layered.edges.walk_incomplete
    );

    let neighbors = engine
        .neighbors(&["util.cfc::region".to_string()], 2_000, 0.0, 3)
        .expect("neighbors");
    let callers = &neighbors[0].callers;
    assert!(
        names_the_blindness(&callers.resolution, callers.walk_incomplete.as_deref()),
        "neighbors → callers answered {:?} / {:?}",
        callers.resolution,
        callers.walk_incomplete
    );
}

/// The control. A marker that rides on every answer tells a reader nothing, so
/// a symbol in a language that *has* a call extractor must be answered exactly
/// as before: its real caller, and no call-blind caveat.
#[test]
fn a_symbol_in_a_language_with_call_extraction_is_not_qualified() {
    let store = corpus();
    let engine = StoreQueryEngine::new(&store);

    let answer = engine.impact(request("lib.py::helper")).expect("impact");
    assert!(
        matches!(answer.resolution, ResolutionAvailability::Available),
        "a Python symbol with a real caller must stay Available, got {:?}",
        answer.resolution
    );
    assert!(
        answer
            .items
            .iter()
            .any(|edge| edge.source_symbol.ends_with("main")),
        "the control's one real caller must still be found: {:?}",
        answer.items
    );
    assert!(
        !names_the_blindness(&answer.resolution, answer.walk_incomplete.as_deref()),
        "a call-blind caveat leaked onto a Python answer: {:?}",
        answer.walk_incomplete
    );
}

/// Synthesise a clean grammar-read extraction for a call-blind language (`vb`
/// or `cobol`) whose capability row declares no `Capability::Calls`, mirroring
/// [`call_blind_cfml`].
fn call_blind_language_fixture(path: &str, language: &str, symbol_name: &str) -> Extraction {
    let mut ext = call_blind_cfml("seed.cfc");
    ext.file_path = path.to_string();
    ext.language = language.to_string();
    ext.symbols[0].name = path.to_string();
    ext.symbols[0].qualified_name = path.to_string();
    ext.symbols.truncate(1);
    let mut declared = ext.symbols[0].clone();
    declared.name = symbol_name.to_string();
    declared.qualified_name = format!("{path}::{symbol_name}");
    declared.kind = SymbolKind::Function;
    ext.symbols.push(declared);
    assert!(
        ext.is_call_blind(),
        "fixture assumption: {language} is still call-blind"
    );
    ext
}

fn corpus_with_cobol_and_vb() -> Store {
    let extractions = vec![
        extract_file(
            "lib.py",
            "def helper():\n    return 1\n\n\ndef main():\n    return helper()\n",
        ),
        extract_file(
            "tests/test_lib.py",
            "from lib import main\n\n\ndef test_main():\n    assert main() == 1\n",
        ),
        call_blind_cfml("util.cfc"),
        call_blind_language_fixture("payroll.cob", "cobol", "CALC-TAX"),
        call_blind_language_fixture("billing.vb", "vb", "ComputeTotal"),
        {
            let mut empty_vb = call_blind_language_fixture("empty.vb", "vb", "Unused");
            empty_vb.symbols.truncate(1);
            empty_vb
        },
    ];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().expect("in-memory store");
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
        )
        .expect("generation writes");
    store
}

#[test]
fn affected_tests_on_call_blind_cobol_and_vb_discloses_call_blindness() {
    let store = corpus_with_cobol_and_vb();
    let engine = StoreQueryEngine::new(&store);

    for target in [
        "payroll.cob::CALC-TAX",
        "billing.vb::ComputeTotal",
        "util.cfc::region",
    ] {
        let report = engine
            .affected_tests(&[target.to_string()], 2_000, 0.0, 3)
            .expect("affected_tests");
        assert!(
            matches!(
                &report.tests.resolution,
                ResolutionAvailability::Unavailable { reason } if reason.contains(CALL_BLIND_MARKER)
            ),
            "affected_tests({target}) must return Unavailable naming call-blindness, got {:?} / {:?}",
            report.tests.resolution,
            report.tests.walk_incomplete
        );
        assert!(
            report
                .tests
                .honesty
                .caveats
                .iter()
                .any(|c| c.category() == devmap_query::HonestyCategory::CallBlind),
            "affected_tests({target}) must emit structured CallBlind caveat, got {:?}",
            report.tests.honesty
        );
        assert!(
            names_the_blindness(
                &report.blast_radius.layers.resolution,
                report.blast_radius.layers.walk_incomplete.as_deref()
            ),
            "affected_tests({target}) blast_radius must disclose call-blindness, got {:?} / {:?}",
            report.blast_radius.layers.resolution,
            report.blast_radius.layers.walk_incomplete
        );
    }

    // Control: Python target stays Available with no call-blind caveat.
    let py_report = engine
        .affected_tests(&["lib.py::helper".to_string()], 2_000, 0.0, 3)
        .expect("affected_tests python");
    assert!(
        matches!(
            py_report.tests.resolution,
            ResolutionAvailability::Available
        ),
        "Python control must stay Available, got {:?}",
        py_report.tests.resolution
    );
    assert!(
        !names_the_blindness(
            &py_report.tests.resolution,
            py_report.tests.walk_incomplete.as_deref()
        ),
        "call-blind caveat leaked onto Python affected_tests: {:?}",
        py_report.tests.walk_incomplete
    );
}

#[test]
fn blast_radius_on_call_blind_cobol_and_vb_discloses_call_blindness() {
    let store = corpus_with_cobol_and_vb();
    let engine = StoreQueryEngine::new(&store);

    // A call-blind file with zero indexed edges must refuse as Unavailable
    // naming call-blindness rather than returning a generic unmatched-target
    // message.
    let empty_layered = engine
        .impact_layered_many(&["empty.vb".to_string()], 2_000, 0.0, 3)
        .expect("impact_layered_many empty.vb");
    assert!(
        matches!(
            &empty_layered.blast_radius.layers.resolution,
            ResolutionAvailability::Unavailable { reason } if reason.contains(CALL_BLIND_MARKER)
        ),
        "blast_radius(empty.vb) must return Unavailable naming call-blindness, got {:?} / {:?}",
        empty_layered.blast_radius.layers.resolution,
        empty_layered.blast_radius.layers.walk_incomplete
    );
    assert!(
        empty_layered
            .blast_radius
            .layers
            .honesty
            .caveats
            .iter()
            .any(|c| c.category() == devmap_query::HonestyCategory::CallBlind),
        "blast_radius(empty.vb) must emit structured CallBlind caveat, got {:?}",
        empty_layered.blast_radius.layers.honesty
    );

    // File-level and symbol-level call-blind targets (which may have an
    // enclosing-file Contains edge) must always disclose call-blindness in
    // honesty and walk_incomplete, and refuse if empty.
    for target in [
        "payroll.cob",
        "billing.vb",
        "util.cfc",
        "payroll.cob::CALC-TAX",
        "billing.vb::ComputeTotal",
        "util.cfc::region",
    ] {
        let layered = engine
            .impact_layered_many(&[target.to_string()], 2_000, 0.0, 3)
            .expect("impact_layered_many");
        let radius = &layered.blast_radius;
        if radius.total_impacted == 0 {
            assert!(
                matches!(
                    &radius.layers.resolution,
                    ResolutionAvailability::Unavailable { reason } if reason.contains(CALL_BLIND_MARKER)
                ),
                "empty blast_radius({target}) must return Unavailable naming call-blindness, got {:?}",
                radius.layers.resolution
            );
        }
        assert!(
            names_the_blindness(
                &radius.layers.resolution,
                radius.layers.walk_incomplete.as_deref()
            ),
            "blast_radius({target}) must disclose call-blindness, got {:?} / {:?}",
            radius.layers.resolution,
            radius.layers.walk_incomplete
        );
        assert!(
            radius
                .layers
                .honesty
                .caveats
                .iter()
                .any(|c| c.category() == devmap_query::HonestyCategory::CallBlind),
            "blast_radius({target}) must emit structured CallBlind caveat, got {:?}",
            radius.layers.honesty
        );
    }

    // Control: Python target stays Available with no call-blind caveat.
    let py_layered = engine
        .impact_layered_many(&["lib.py::helper".to_string()], 2_000, 0.0, 3)
        .expect("impact_layered_many python");
    let py_radius = &py_layered.blast_radius;
    assert!(
        matches!(
            py_radius.layers.resolution,
            ResolutionAvailability::Available
        ),
        "Python control must stay Available, got {:?}",
        py_radius.layers.resolution
    );
    assert!(
        !names_the_blindness(
            &py_radius.layers.resolution,
            py_radius.layers.walk_incomplete.as_deref()
        ),
        "call-blind caveat leaked onto Python blast_radius: {:?}",
        py_radius.layers.walk_incomplete
    );
}
