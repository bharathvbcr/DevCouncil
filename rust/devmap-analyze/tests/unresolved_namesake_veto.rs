//! W0.4 — the defect ledger vetoes a confident dead verdict.
//!
//! The kernel records every call site the resolution ladder could not bind, in
//! six classified tiers, and the dead-code pass never read a row of it. If an
//! unresolved site names `foo`, then "nothing calls `foo`" is a statement about
//! the resolver, not about the code — and it was being published at the
//! `extracted` tier, whose contract is "safe to act on".
//!
//! The veto is deliberately narrow. Only the two classes where the resolver
//! *admits it does not know* qualify:
//!
//! * `UninferredReceiver` — the receiver exists and could not be typed.
//! * `Unresolved` — a bare name nothing explains; the ledger's own docs call it
//!   "the only tier that indicates a defect".
//!
//! The other four carry affirmative evidence that the site meant something
//! else, and admitting them would swallow real findings on a coincidence of
//! spelling. Each is guarded below by name, because a veto that fires on
//! everything is indistinguishable from having deleted dead-code detection —
//! and that failure would be silent.

use devmap_analyze::*;
use devmap_extract::extract_file;
use devmap_extract::model::*;
use devmap_resolve::model::*;
use devmap_resolve::Resolver;

fn analyze_with(extractions: &[Extraction]) -> Vec<DeadSymbolReport> {
    let mut resolver = Resolver::new();
    resolver.index_extractions(extractions);
    let resolution = resolver.resolve_all(extractions).unwrap();
    analyze_liveness(extractions, &resolution)
}

/// Run liveness against a hand-built ledger, so each class can be exercised in
/// isolation.
///
/// Building the row directly rather than coaxing the resolver into producing it
/// is the only way to test the *filter*: `Builtin` and `HostGlobal` rows are
/// produced for names the corpus does not declare, so a fixture that made the
/// resolver emit one naturally could not also declare a symbol of that name.
fn analyze_with_ledger(
    extractions: &[Extraction],
    rows: Vec<UnresolvedReference>,
) -> Vec<DeadSymbolReport> {
    let mut resolver = Resolver::new();
    resolver.index_extractions(extractions);
    let mut resolution = resolver.resolve_all(extractions).unwrap();
    resolution.unresolved = rows;
    analyze_liveness(extractions, &resolution)
}

fn row(callee: &str, kind: UnresolvedKind, class: UnresolvedClass) -> UnresolvedReference {
    UnresolvedReference {
        source_file: "caller.py".to_string(),
        source_symbol: "caller.py::main".to_string(),
        callee_name: callee.to_string(),
        kind,
        resolution: std::sync::Arc::new(Resolution::Unresolved {
            reason: "test fixture".to_string(),
        }),
        class,
        receiver: None,
        site: None,
    }
}

/// `lib.py` declares `render`, which nothing in the corpus calls by a bindable
/// name.
fn corpus() -> Vec<Extraction> {
    vec![extract_file(
        "lib.py",
        "def render(name):\n    return name\n\n\ndef other():\n    return 2\n",
    )]
}

fn finding<'a>(reports: &'a [DeadSymbolReport], symbol: &str) -> &'a DeadSymbolReport {
    reports
        .iter()
        .find(|r| r.symbol_name == symbol)
        .unwrap_or_else(|| panic!("no finding for {symbol}: {reports:?}"))
}

/// The baseline: with an empty ledger, `render` is a confident finding.
///
/// This is the assertion every other test here is measured against. Without it
/// a veto that fired unconditionally would look identical to one that worked.
#[test]
fn with_no_unresolved_sites_the_finding_is_confident() {
    let reports = analyze_with(&corpus());
    let render = finding(&reports, "render");
    // Evidence, not the published number: Python is off
    // `CONFIDENT_TIER_ELIGIBLE`, so a confident row publishes at 0.4 with
    // `confident_tier_unproven` — still the confident branch, which is what
    // every veto below is measured against.
    assert!(
        earned_confident_tier(render),
        "an uncalled symbol in a fully-resolved corpus is the confident case: {render:?}"
    );
}

/// The veto: an uninferrable receiver naming `render` demotes it.
#[test]
fn an_uninferred_receiver_naming_the_symbol_vetoes_the_confident_tier() {
    let reports = analyze_with_ledger(
        &corpus(),
        vec![row(
            "render",
            UnresolvedKind::Call,
            UnresolvedClass::UninferredReceiver,
        )],
    );
    let render = finding(&reports, "render");
    assert_eq!(
        render.confidence, 0.4,
        "a call the resolver could not bind is evidence something reaches this"
    );
    assert_eq!(
        render.exemption_reason.as_deref(),
        Some(UNRESOLVED_NAMESAKE_REASON)
    );

    // And the veto is scoped to the name, not to the corpus: `other` shares the
    // file and keeps its confident finding.
    let other = finding(&reports, "other");
    assert!(
        earned_confident_tier(other),
        "one unresolved name must not demote every symbol beside it: {other:?}"
    );
}

/// A bare unresolved name does the same.
#[test]
fn a_bare_unresolved_call_naming_the_symbol_vetoes_it() {
    let reports = analyze_with_ledger(
        &corpus(),
        vec![row(
            "render",
            UnresolvedKind::Call,
            UnresolvedClass::Unresolved,
        )],
    );
    assert_eq!(finding(&reports, "render").confidence, 0.4);
}

/// A site the enclosing scope also binds by the symbol's name vetoes it too.
///
/// `LocalBinding` was on the other side of this line until 2026-10-09, on the
/// theory that a call to a name the scope declares is always the local value.
/// The audit measured that theory wrong exactly where it cost a deletion:
/// `let (n, shadow_b) = (1, opt.and_then(|p| shadow_b(p)))` (Rust C48) calls
/// the *function* inside the initializer of the pattern that binds the name,
/// `{ cwd = repoRoot() }` calls it while binding `cwd`, and a Go function-local
/// `type entry` shadowed by `for _, entry := range` lost its only reference the
/// same way — each published dead at 0.9, each live. The scope does bind the
/// name; the classifier cannot see which binding a given site reached, so it
/// is evidence of the same strength as `Unresolved`.
#[test]
fn a_local_binding_naming_the_symbol_vetoes_it() {
    let reports = analyze_with_ledger(
        &corpus(),
        vec![row(
            "render",
            UnresolvedKind::Call,
            UnresolvedClass::LocalBinding,
        )],
    );
    let render = finding(&reports, "render");
    assert_eq!(render.confidence, 0.4);
    assert_eq!(
        render.exemption_reason.as_deref(),
        Some(UNRESOLVED_NAMESAKE_REASON)
    );
    let evidence = render
        .evidence
        .as_ref()
        .expect("an unconfirmed row carries its site evidence");
    assert_eq!(evidence.sites, 1, "{evidence:?}");
    assert_eq!(evidence.first_path.as_deref(), Some("caller.py"));
}

/// An unbound route handler is the strongest case of all.
///
/// `HandlesRoute` is what tells liveness a handler is reached from outside the
/// call graph. A route whose handler name did not bind leaves a live handler
/// looking dead — the ledger's own documentation says so — so `Route` is
/// admitted alongside `Call` and `Reference`.
#[test]
fn an_unbound_route_handler_naming_the_symbol_vetoes_it() {
    let reports = analyze_with_ledger(
        &corpus(),
        vec![row(
            "render",
            UnresolvedKind::Route,
            UnresolvedClass::Unresolved,
        )],
    );
    assert_eq!(finding(&reports, "render").confidence, 0.4);
}

/// The inverse guard, class by class.
///
/// Each of these classes carries evidence that the site meant something other
/// than the corpus symbol. If any of them vetoed, the ledger's largest tiers
/// would suppress findings wholesale — `External` alone accounts for a large
/// share of unresolved rows — and dead-code detection would quietly retire
/// while every test that only checks the ON direction kept passing.
/// `LocalBinding` left this list on 2026-10-09; see
/// `a_local_binding_naming_the_symbol_vetoes_it`.
#[test]
fn classes_with_affirmative_evidence_do_not_veto() {
    for (label, class) in [
        // Declared by the language itself; no indexed file can declare these.
        ("builtin", UnresolvedClass::Builtin),
        (
            "host_global",
            UnresolvedClass::HostGlobal {
                environment: "node".to_string(),
            },
        ),
        // Bound by an import naming no indexed file; the import is the
        // evidence. A repo-relative specifier is filed under `Unresolved`
        // instead, precisely so this class stays import-proven.
        (
            "external",
            UnresolvedClass::External {
                module: "react".to_string(),
            },
        ),
        // No indexed symbol carries the bare name — nothing to bind to.
        ("no_namesake", UnresolvedClass::NoNamesake),
        // A crate-local module path, not a value whose type went missing.
        ("module_path", UnresolvedClass::ModulePath),
    ] {
        let reports =
            analyze_with_ledger(&corpus(), vec![row("render", UnresolvedKind::Call, class)]);
        let render = finding(&reports, "render");
        assert!(
            earned_confident_tier(render),
            "{label}: this class explains itself, so it is not evidence that \
             anything calls `render`; vetoing on it would swallow real findings: {render:?}"
        );
    }
}

/// An unresolved *import specifier* must not veto.
///
/// `UnresolvedKind::Import` stores a module specifier in `callee_name`, not a
/// symbol name. Matching specifiers against symbols is noise, and a repository
/// with a `./render` module would otherwise suppress every `render` in it.
#[test]
fn an_unresolved_import_specifier_does_not_veto() {
    let reports = analyze_with_ledger(
        &corpus(),
        vec![row(
            "render",
            UnresolvedKind::Import,
            UnresolvedClass::Unresolved,
        )],
    );
    assert!(earned_confident_tier(finding(&reports, "render")));
}

/// A different name does not veto.
///
/// The join is by name; a veto that ignored the name would be a corpus-wide
/// switch, which is the failure mode this whole file guards.
#[test]
fn an_unresolved_site_naming_something_else_does_not_veto() {
    let reports = analyze_with_ledger(
        &corpus(),
        vec![row(
            "unrelated",
            UnresolvedKind::Call,
            UnresolvedClass::Unresolved,
        )],
    );
    assert!(earned_confident_tier(finding(&reports, "render")));
}

/// An empty callee name matches nothing.
///
/// `HashSet<&str>` would happily hold `""`, and a symbol can never be named
/// `""` — but a row with an empty name is a defect in the ledger, and admitting
/// it costs nothing to exclude and would be invisible if it ever started
/// matching through some future normalisation.
#[test]
fn an_empty_callee_name_is_not_a_namesake() {
    let reports = analyze_with_ledger(
        &corpus(),
        vec![row("", UnresolvedKind::Call, UnresolvedClass::Unresolved)],
    );
    assert!(earned_confident_tier(finding(&reports, "render")));
}

/// The veto reason states the imprecision, in the reason itself.
///
/// `UnresolvedReference` carries no `target_file`, so the join is name-only and
/// corpus-wide. A reader acting on a demoted finding needs that in the string
/// they read, not in a comment beside the code that produced it.
#[test]
fn the_reason_admits_the_join_is_name_only_and_corpus_wide() {
    for fragment in ["name", "corpus", "no target file"] {
        assert!(
            UNRESOLVED_NAMESAKE_REASON.contains(fragment),
            "the reason must state its own imprecision ({fragment}): \
             {UNRESOLVED_NAMESAKE_REASON}"
        );
    }
}

/// An exported symbol is untouched by the veto.
///
/// The veto only reaches the branch that would otherwise be confident. If it
/// leaked into the exempt branch it would rewrite reasons for symbols that were
/// never findings.
#[test]
fn the_veto_does_not_touch_exempt_symbols() {
    let extractions = vec![extract_file(
        "lib.py",
        "__all__ = ['render']\n\n\ndef render(name):\n    return name\n",
    )];
    let reports = analyze_with_ledger(
        &extractions,
        vec![row(
            "render",
            UnresolvedKind::Call,
            UnresolvedClass::Unresolved,
        )],
    );
    if let Some(render) = reports.iter().find(|r| r.symbol_name == "render") {
        assert_ne!(
            render.exemption_reason.as_deref(),
            Some(UNRESOLVED_NAMESAKE_REASON),
            "an exported symbol keeps its own exemption reason: {render:?}"
        );
    }
}

/// A nested Rust `fn` called from its enclosing method is live.
///
/// This was the original e2e fixture for the namesake veto: the extractor used
/// to emit the helper as `GenerationEdges.map_bytes` (a Method of the impl
/// type), the resolver refused to bind a bare `map_bytes()` to a Method, and
/// the pre-veto kernel proposed deleting a function that is called on the
/// next line. The extractor now stops the type walk at the enclosing callable,
/// so the helper is `GenerationEdges.heap_bytes.map_bytes` and the lexical
/// rung binds the call. The veto must not keep firing on a site the resolver
/// can now explain.
#[test]
fn a_nested_rust_function_called_from_its_enclosing_method_is_live() {
    let extractions = vec![extract_file(
        "edge_index.rs",
        "pub struct GenerationEdges {\n    a: Vec<u32>,\n    b: Vec<u32>,\n}\n\n\
         impl GenerationEdges {\n    pub fn heap_bytes(&self) -> usize {\n        \
         fn map_bytes(m: &Vec<u32>) -> usize {\n            m.len() * 4\n        }\n        \
         map_bytes(&self.a) + map_bytes(&self.b)\n    }\n}\n",
    )];

    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();

    assert!(
        resolution.edges.iter().any(|edge| {
            edge.edge_kind == EdgeKind::Calls
                && edge.source_symbol.contains("heap_bytes")
                && edge.target_symbol.contains("map_bytes")
        }),
        "the nested helper is called from the method that declares it: {:?}",
        resolution.edges
    );
    assert!(
        resolution
            .unresolved
            .iter()
            .all(|row| row.callee_name != "map_bytes"),
        "a bound nested call must not remain on the defect ledger: {:?}",
        resolution.unresolved
    );

    let reports = analyze_liveness(&extractions, &resolution);
    assert!(
        reports
            .iter()
            .all(|report| !report.symbol_name.contains("map_bytes") || report.is_exempt),
        "a nested helper the resolver bound is not a dead-code finding: {reports:?}"
    );
}

/// End to end, through the real resolver, on a shape taken from this repository.
///
/// Every test above injects the ledger so one class can be exercised in
/// isolation. This one does not — and it is the test that proves the veto is
/// reachable at all rather than dead configuration.
///
/// Nested helpers now resolve (see the test above). The remaining gap is a
/// Method invoked by its bare name: Rust requires `self.map_bytes()` or
/// `Self::map_bytes()`, the extractor still records the bare call, and the
/// ladder will not bind a Method without a receiver. That is exactly the
/// ledger row the veto exists to read — a declared symbol whose only "callers"
/// the resolver could not attribute.
#[test]
fn the_veto_fires_on_what_the_real_resolver_produces() {
    let extractions = vec![extract_file(
        "edge_index.rs",
        "pub struct GenerationEdges {\n    a: Vec<u32>,\n    b: Vec<u32>,\n}\n\n\
         impl GenerationEdges {\n    pub fn heap_bytes(&self) -> usize {\n        \
         map_bytes(&self.a) + map_bytes(&self.b)\n    }\n    \
         fn map_bytes(m: &Vec<u32>) -> usize {\n        m.len() * 4\n    }\n}\n",
    )];

    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();

    let named: Vec<&UnresolvedReference> = resolution
        .unresolved
        .iter()
        .filter(|r| r.callee_name == "map_bytes")
        .collect();
    assert!(
        !named.is_empty(),
        "the resolver must actually record these calls as unresolved, or the \
         veto has nothing to read: {:?}",
        resolution.unresolved
    );
    assert!(
        named.iter().any(|r| matches!(
            r.class,
            UnresolvedClass::UninferredReceiver | UnresolvedClass::Unresolved
        )),
        "the row must land in a class the veto admits: {named:?}"
    );

    let report = analyze_liveness(&extractions, &resolution)
        .into_iter()
        .find(|r| r.symbol_name.contains("map_bytes"))
        .expect("the method must still be reported, not hidden");
    assert_eq!(
        report.exemption_reason.as_deref(),
        Some(UNRESOLVED_NAMESAKE_REASON),
        "a function whose only callers the resolver could not bind must not be \
         proposed for deletion at the confident tier: {report:?}"
    );
    assert!(report.confidence <= 0.4, "{report:?}");
}

/// A declared name can hold a dot, so an edge to `a.gone` names it `gone` while
/// its call is written `a.gone`. The two tie on path and enclosing symbol, and
/// the caller calls another `gone` first. The site shown is the call of `a.gone`,
/// whether the ledger is read row by row or from its summary.
#[test]
fn a_tie_between_two_spellings_of_a_name_shows_the_same_site_either_way() {
    let source = "def main():\n    gone()\n    other.gone()\n";
    let mut files = vec![
        extract_file("lib.py", "def gone():\n    return 1\n"),
        extract_file("caller.py", source),
    ];
    let declared = files[0]
        .symbols
        .iter_mut()
        .find(|symbol| symbol.name == "gone")
        .expect("the declaration");
    declared.name = "a.gone".to_string();
    declared.qualified_name = "lib.py::a.gone".to_string();
    let call = files[1]
        .calls
        .iter_mut()
        .filter(|call| call.callee_name == "gone")
        .max_by_key(|call| call.span.start_byte)
        .expect("the second call");
    call.callee_name = "a.gone".to_string();
    let written = u32::try_from(call.span.start_byte).unwrap();
    let first = u32::try_from(source.find("gone()").unwrap()).unwrap();
    assert!(first < written, "another `gone` is called before it");

    let mut resolver = Resolver::new();
    resolver.index_extractions(&files);
    let mut resolution = resolver.resolve_all(&files).unwrap();
    resolution.edges = vec![ResolvedEdge {
        source_file: "caller.py".to_string(),
        target_file: "lib.py".to_string(),
        source_symbol: "caller.py::main".to_string(),
        target_symbol: "lib.py::a.gone".to_string(),
        edge_kind: EdgeKind::Calls,
        confidence: Confidence(0.4),
        resolution: Some(std::sync::Arc::new(Resolution::AmbiguousGlobal {
            candidates: vec![
                ("lib.py".to_string(), "lib.py::a.gone".to_string()),
                ("old.py".to_string(), "old.py::a.gone".to_string()),
            ]
            .into(),
            family: LangFamily::Python,
        })),
        evidence: None,
        details: None,
        access_mode: None,
    }];
    resolution.unresolved = vec![row(
        "a.gone",
        UnresolvedKind::Call,
        UnresolvedClass::UninferredReceiver,
    )];
    let summary = UnresolvedAnalysisSummary::from_unresolved(&resolution.unresolved);

    let by_row = analyze_liveness_with_coverage(&files, &resolution, DiscoveryCoverage::none());
    let by_summary = liveness::analyze_liveness_with_coverage_streaming_view(
        &files,
        &resolution,
        &summary,
        None,
        DiscoveryCoverage::none(),
    );
    for (way, outcome) in [("rows", by_row), ("summary", by_summary)] {
        let evidence = finding(&outcome.reports, "a.gone")
            .evidence
            .as_ref()
            .unwrap_or_else(|| panic!("{way}: no evidence"));
        assert_eq!(evidence.sites, 2, "{way}");
        assert_eq!(evidence.first_path.as_deref(), Some("caller.py"), "{way}");
        assert_eq!(evidence.first_byte, Some(written), "{way}");
    }
}
