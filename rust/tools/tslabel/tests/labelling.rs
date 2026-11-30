//! The labeller against scripted shim output: what becomes a label, what is
//! unknown, what is skipped, and what a partial run reports. A check that
//! could not run must never read as one that passed, so every non-label
//! outcome is counted and every test checks the buckets add up.

use rustlabel::namer::Namer;
use tslabel::run::{label, FileRecord, Outcome, ShimOutput, SiteRecord, TargetRecord, Unsupported};

const A: &str = "a.ts";
const A_SRC: &str = "\
export function f() { g(); g(); h(); }
export function g() { return 1; }
function h() {}
export class C { constructor() {} m() { this.n(); } n() {} }
export interface I { run(): void }
export class Impl implements I { run() {} }
export function useI(i: I) { i.run(); }
export const plain = 3;
export const memoed = wrap(g);
";

fn at(src: &str, needle: &str) -> usize {
    src.find(needle)
        .unwrap_or_else(|| panic!("{needle:?} is not in the source"))
}

/// The `n`-th (0-based) occurrence of `needle`.
fn nth(src: &str, needle: &str, n: usize) -> usize {
    src.match_indices(needle)
        .nth(n)
        .unwrap_or_else(|| panic!("{needle:?} #{n} is not in the source"))
        .0
}

fn files() -> Vec<(String, String)> {
    vec![(A.to_string(), A_SRC.to_string())]
}

fn target(name: &str, at: usize, like: &str) -> TargetRecord {
    TargetRecord {
        file: A.to_string(),
        at,
        name: name.to_string(),
        like: like.to_string(),
    }
}

fn site(name: &str, at: usize, construct: &str, outcome: &str) -> SiteRecord {
    SiteRecord {
        at,
        // The host names the caller from the body around the site; the
        // innermost callable around the site itself is that callable here.
        scope: Some(at),
        name: name.to_string(),
        kind: "call".to_string(),
        construct: construct.to_string(),
        outcome: outcome.to_string(),
        ..SiteRecord::default()
    }
}

fn bound(name: &str, at: usize, construct: &str, targets: Vec<TargetRecord>) -> SiteRecord {
    SiteRecord {
        targets,
        ..site(name, at, construct, "bound")
    }
}

fn unknown(name: &str, at: usize, reason: &str) -> SiteRecord {
    SiteRecord {
        reason: Some(reason.to_string()),
        ..site(name, at, "bare", "unknown")
    }
}

fn run(sites: Vec<SiteRecord>) -> Outcome {
    run_record(FileRecord {
        file: A.to_string(),
        sites,
        ..FileRecord::default()
    })
}

fn run_record(record: FileRecord) -> Outcome {
    let files = files();
    let namer = Namer::new(&files);
    let mut shim = ShimOutput::default();
    shim.files.insert(record.file.clone(), record);
    let outcome = label(&files, &namer, &shim, true);
    assert!(outcome.report.balances(), "{:?}", outcome.report);
    outcome
}

fn covered(o: &Outcome) -> &[String] {
    &o.labels.oracle[0].covered_callers
}

fn g_decl() -> TargetRecord {
    target("g", nth(A_SRC, "g()", 2), "function")
}

#[test]
fn a_bound_call_is_a_recall_row_and_a_use_from_a_covered_caller() {
    let o = run(vec![bound(
        "g",
        nth(A_SRC, "g()", 0),
        "bare",
        vec![g_decl()],
    )]);
    assert_eq!(o.labels.recall.len(), 1);
    let r = &o.labels.recall[0];
    assert_eq!(
        (
            r.language.as_str(),
            r.construct.as_str(),
            r.caller.as_str(),
            r.name.as_str(),
            r.truth.as_str()
        ),
        ("typescript", "bare", "a.ts::f", "g", "a.ts::g")
    );
    let uses = &o.labels.oracle[0].uses;
    assert_eq!(uses.len(), 1);
    assert_eq!(
        (uses[0].caller.as_str(), uses[0].callee.as_str()),
        ("a.ts::f", "a.ts::g")
    );
    assert!(covered(&o).contains(&"a.ts::f".to_string()));
    assert!(covered(&o).contains(&"a.ts".to_string()));
    assert_eq!(o.report.labelled, 1);
    assert!(o.report.cut_short().is_empty());
}

/// Recall is weighted per site, as golabel weights it: two calls of one
/// function from one caller are two rows, told apart by `site`. Only the same
/// site bound twice is one row.
#[test]
fn two_calls_of_one_function_from_one_caller_are_two_rows_one_per_site() {
    // `export function f() { g(); g(); h(); }`: the calls `g()` span bytes
    // 22..25 and 27..30. The site is the call's range when the shim sends
    // one, and the name token's when it does not (a value site).
    let call = |n: usize| SiteRecord {
        span: Some([nth(A_SRC, "g()", n), nth(A_SRC, "g()", n) + 3]),
        ..bound("g", nth(A_SRC, "g()", n), "bare", vec![g_decl()])
    };
    let o = run(vec![
        call(0),
        bound("g", nth(A_SRC, "g()", 1), "bare", vec![g_decl()]),
        call(1),
        call(1),
    ]);
    let sites: Vec<Option<&str>> = o.labels.recall.iter().map(|r| r.site.as_deref()).collect();
    assert_eq!(
        sites,
        vec![Some("a.ts:22-25"), Some("a.ts:27-28"), Some("a.ts:27-30")]
    );
    assert!(o
        .labels
        .recall
        .iter()
        .all(|r| (r.caller.as_str(), r.truth.as_str()) == ("a.ts::f", "a.ts::g")));
    assert_eq!(o.report.labelled, 4);
    assert_eq!(o.report.recall_rows, 3);
    assert_eq!(o.report.recall_rows_collapsed, 1);
}

#[test]
fn an_unknown_site_uncovers_its_caller_and_its_uses_but_keeps_its_labels() {
    let o = run(vec![
        bound("g", nth(A_SRC, "g()", 0), "bare", vec![g_decl()]),
        unknown("h", at(A_SRC, "h();"), "no_symbol"),
    ]);
    assert!(!covered(&o).contains(&"a.ts::f".to_string()));
    assert!(
        o.labels.oracle[0].uses.is_empty(),
        "a use from an uncovered caller would be an error in the runner"
    );
    assert_eq!(
        o.labels.recall.len(),
        1,
        "the label the checker did give is real"
    );
    assert_eq!(o.report.unknown.get("no_symbol"), Some(&1));
    assert_eq!(o.report.uncovered_callers, 1);
    assert_eq!(
        o.report.unknown_sample,
        vec!["a.ts:1 h no_symbol".to_string()]
    );
    assert!(
        o.report.cut_short().is_empty(),
        "an unanswered site is a limit of the oracle, not a partial run"
    );
}

#[test]
fn external_and_skipped_sites_leave_the_caller_covered() {
    let o = run(vec![
        site("g", nth(A_SRC, "g()", 0), "bare", "external"),
        SiteRecord {
            reason: Some("not_in_repo_name".into()),
            ..site("h", at(A_SRC, "h();"), "bare", "skip")
        },
    ]);
    assert!(covered(&o).contains(&"a.ts::f".to_string()));
    assert_eq!(o.report.external, 1);
    assert_eq!(o.report.skipped.get("not_in_repo_name"), Some(&1));
    assert!(o.labels.recall.is_empty());
}

#[test]
fn a_target_devmap_has_no_callable_for_is_unknown_never_the_enclosing_function() {
    // The name token of `f`'s call to g, not g's declaration: the innermost
    // callable there is `f`, whose name is not `g`.
    let wrong = target("g", nth(A_SRC, "g()", 0), "function");
    let o = run(vec![bound("g", nth(A_SRC, "g()", 0), "bare", vec![wrong])]);
    assert!(o.labels.recall.is_empty());
    assert_eq!(o.report.unknown.get("target_unnamed"), Some(&1));
    assert!(!covered(&o).contains(&"a.ts::f".to_string()));
}

#[test]
fn a_plain_variable_is_skipped_and_a_wrapper_result_is_unknown() {
    let o = run(vec![bound(
        "plain",
        nth(A_SRC, "g()", 0),
        "bare",
        vec![target("plain", at(A_SRC, "plain ="), "variable")],
    )]);
    assert_eq!(o.report.skipped.get("non_function_target"), Some(&1));
    assert!(covered(&o).contains(&"a.ts::f".to_string()));

    let o = run(vec![bound(
        "memoed",
        nth(A_SRC, "g()", 0),
        "bare",
        vec![target("memoed", at(A_SRC, "memoed ="), "wrapped")],
    )]);
    assert_eq!(o.report.unknown.get("wrapped_value"), Some(&1));
    assert!(!covered(&o).contains(&"a.ts::f".to_string()));

    // Named as a value, the same binding calls nothing at the site.
    let o = run(vec![SiteRecord {
        kind: "value".into(),
        construct: "value".into(),
        ..bound(
            "memoed",
            nth(A_SRC, "g()", 0),
            "value",
            vec![target("memoed", at(A_SRC, "memoed ="), "wrapped")],
        )
    }]);
    assert_eq!(o.report.skipped.get("non_function_target"), Some(&1));
    assert!(covered(&o).contains(&"a.ts::f".to_string()));
}

#[test]
fn new_names_the_class_and_accepts_its_constructor() {
    let o = run(vec![SiteRecord {
        impls: vec![target(
            "constructor",
            at(A_SRC, "constructor()"),
            "function",
        )],
        ..bound(
            "C",
            nth(A_SRC, "g()", 0),
            "constructor",
            vec![target("C", at(A_SRC, "C {"), "class")],
        )
    }]);
    assert_eq!(o.labels.recall.len(), 1, "{:?}", o.report);
    assert_eq!(o.labels.recall[0].truth, "a.ts::C|a.ts::C.constructor");
    let u = &o.labels.oracle[0].uses[0];
    assert_eq!(
        (u.callee.as_str(), u.impls.clone()),
        ("a.ts::C", vec!["a.ts::C.constructor".to_string()])
    );
}

#[test]
fn a_dispatched_call_accepts_the_declaration_or_any_implementation() {
    let call = at(A_SRC, "run(); }");
    let o = run(vec![SiteRecord {
        impls: vec![
            target("run", at(A_SRC, "run() {}"), "function"),
            // An implementation DevMap has no callable for cannot be the
            // target of a DevMap edge: dropped from truth, and counted.
            target("run", at(A_SRC, "Impl implements"), "function"),
        ],
        ..bound(
            "run",
            call,
            "typed_receiver",
            vec![target("run", at(A_SRC, "run(): void"), "dispatch")],
        )
    }]);
    assert_eq!(o.labels.recall[0].caller, "a.ts::useI");
    assert_eq!(o.labels.recall[0].truth, "a.ts::I.run|a.ts::Impl.run");
    assert_eq!(o.report.impls_unnamed, 1);
}

#[test]
fn an_export_specifier_is_a_use_and_never_a_recall_site() {
    let o = run(vec![SiteRecord {
        kind: "use".into(),
        construct: "use".into(),
        ..bound("g", nth(A_SRC, "g()", 0), "use", vec![g_decl()])
    }]);
    assert!(o.labels.recall.is_empty());
    assert_eq!(o.report.sites_enumerated, 0);
    assert_eq!(o.report.export_uses, 1);
    assert_eq!(o.labels.oracle[0].uses.len(), 1);
}

#[test]
fn a_call_with_no_name_to_bind_uncovers_its_caller() {
    let o = run_record(FileRecord {
        file: A.to_string(),
        unsupported_callees: vec![Unsupported {
            at: nth(A_SRC, "g()", 0),
            scope: Some(nth(A_SRC, "g()", 0)),
        }],
        ..FileRecord::default()
    });
    assert_eq!(o.report.unsupported_callees, 1);
    assert!(!covered(&o).contains(&"a.ts::f".to_string()));
    assert!(covered(&o).contains(&"a.ts::g".to_string()));
}

#[test]
fn a_file_with_syntax_errors_is_not_labelled_and_none_of_its_callers_are_covered() {
    let o = run_record(FileRecord {
        file: A.to_string(),
        syntax_errors: 2,
        sites: vec![bound("g", nth(A_SRC, "g()", 0), "bare", vec![g_decl()])],
        ..FileRecord::default()
    });
    assert!(o.labels.recall.is_empty());
    assert!(covered(&o).is_empty());
    assert_eq!(o.report.files_with_syntax_errors, 1);
}

#[test]
fn a_file_the_shim_never_reported_makes_a_partial_run() {
    let files = files();
    let namer = Namer::new(&files);
    let shim = ShimOutput {
        failure: Some("exit 1: boom".into()),
        ..ShimOutput::default()
    };
    let o = label(&files, &namer, &shim, false);
    assert_eq!(o.report.files_missing, 1);
    assert!(covered(&o).is_empty());
    let why = o.report.cut_short();
    assert_eq!(why.len(), 1);
    assert!(
        why[0].contains("stopped before reporting 1 file") && why[0].contains("boom"),
        "{why:?}"
    );
}

#[test]
fn a_file_cut_at_the_deadline_makes_a_partial_run() {
    let o = run_record(FileRecord {
        file: A.to_string(),
        cut: Some("deadline".into()),
        ..FileRecord::default()
    });
    assert_eq!(o.report.files_cut, 1);
    assert!(covered(&o).is_empty());
    assert!(o.report.cut_short()[0].contains("deadline"));
}

#[test]
fn a_site_past_the_cap_is_skipped_uncovers_its_caller_and_makes_a_partial_run() {
    let o = run(vec![unknown("g", nth(A_SRC, "g()", 0), "over_cap")]);
    assert_eq!(o.report.skipped.get("over_cap"), Some(&1));
    assert!(o.report.unknown.is_empty());
    assert!(!covered(&o).contains(&"a.ts::f".to_string()));
    assert!(o.report.cut_short()[0].contains("-max-sites"));
}

#[test]
fn a_self_call_names_the_method_by_its_class() {
    let o = run(vec![bound(
        "n",
        at(A_SRC, "n(); }"),
        "self_method",
        vec![target("n", at(A_SRC, "n() {}"), "function")],
    )]);
    let r = &o.labels.recall[0];
    assert_eq!(
        (r.caller.as_str(), r.truth.as_str()),
        ("a.ts::C.m", "a.ts::C.n")
    );
}

#[test]
fn shim_output_that_is_not_a_record_is_an_error() {
    assert!(
        ShimOutput::parse("{\"kind\":\"start\",\"typescript\":\"6.0.3\"}\nnot json\n").is_err()
    );
    assert!(ShimOutput::parse(
        "{\"kind\":\"file\",\"file\":\"a.ts\"}\n{\"kind\":\"file\",\"file\":\"a.ts\"}\n"
    )
    .unwrap_err()
    .contains("twice"));
    let ok = ShimOutput::parse(
        "{\"kind\":\"start\",\"typescript\":\"6.0.3\",\"projects\":[]}\n{\"kind\":\"file\",\"file\":\"a.ts\",\"syntax_errors\":0,\"sites\":[]}\n{\"kind\":\"done\",\"unresolved_relative_imports\":0}\n",
    )
    .unwrap();
    assert!(ok.start.is_some() && ok.done.is_some() && ok.files.contains_key("a.ts"));
}
