//! `var t store.Tagged` references the type it declares.
//!
//! The accuracy fixture's row go.R3 (L-Go AC3: "var x pkg.T keeps its type and
//! the type reference") found the package-qualified form joined nothing: no
//! reference edge from the function to `store.Tagged`, and no ledger row
//! saying why. The bare form (`var params RawMessage`, row go.Q6.bare) did.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::model::ResolutionResult;
use devmap_resolve::Resolver;

const GOMOD: &str = "module example.com/app\n\ngo 1.22\n";

const STORE: &str = "package store\n\ntype Tagged struct{ Tag string }\n\ntype Other struct{}\n";

const SVC: &str = "\
package svc

import (
\t\"bytes\"

\t\"example.com/app/internal/store\"
)

func typeOnlyCaller() int {
\tvar t store.Tagged
\t_ = t
\treturn 0
}

func pointerCaller() int {
\tvar p *store.Tagged
\t_ = p
\treturn 0
}

func bareCaller() int {
\tvar o local
\t_ = o
\treturn 0
}

type local struct{}

func paramCaller(x store.Tagged) int { _ = x; return 0 }

// An in-repo namesake of the standard library's bytes.Buffer.
type Buffer struct{}

func externalCaller() int {
\tvar b bytes.Buffer
\t_ = b
\treturn 0
}
";

fn resolve() -> ResolutionResult {
    let extractions: Vec<Extraction> = [
        ("internal/store/store.go", STORE),
        ("internal/svc/svc.go", SVC),
    ]
    .iter()
    .map(|(path, source)| extract_file(path, source))
    .collect();
    let mut resolver = Resolver::new();
    let module = devmap_extract::parse_go_mod("go.mod", GOMOD).expect("go.mod parses");
    resolver.index_go_modules(std::slice::from_ref(&module));
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).unwrap()
}

fn uses_from(result: &ResolutionResult, source: &str) -> Vec<(EdgeKind, String)> {
    let mut out: Vec<(EdgeKind, String)> = result
        .edges
        .iter()
        .filter(|e| e.source_symbol == source)
        .map(|e| (e.edge_kind, e.target_symbol.clone()))
        .collect();
    out.sort_by_key(|(kind, target)| (format!("{kind:?}"), target.clone()));
    out
}

#[test]
fn a_package_qualified_var_type_is_referenced() {
    let result = resolve();
    for caller in ["typeOnlyCaller", "pointerCaller", "paramCaller"] {
        let source = format!("internal/svc/svc.go::{caller}");
        let uses = uses_from(&result, &source);
        assert!(
            uses.iter()
                .any(|(_, target)| target == "internal/store/store.go::Tagged"),
            "{caller} declares a store.Tagged and joins nothing to it: {uses:?}; ledger {:?}",
            result
                .unresolved
                .iter()
                .filter(|u| u.source_symbol == source)
                .map(|u| (&u.callee_name, u.class.label()))
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn a_bare_var_type_is_referenced() {
    let result = resolve();
    assert!(uses_from(&result, "internal/svc/svc.go::bareCaller")
        .iter()
        .any(|(_, target)| target == "internal/svc/svc.go::local"),);
}

#[test]
fn a_qualified_var_type_from_outside_never_binds_an_in_repo_namesake() {
    let result = resolve();
    let source = "internal/svc/svc.go::externalCaller";
    let uses = uses_from(&result, source);
    assert!(
        !uses
            .iter()
            .any(|(_, target)| target == "internal/svc/svc.go::Buffer"),
        "`var b bytes.Buffer` names the standard library's Buffer: {uses:?}"
    );
    let ledger: Vec<(&str, &str)> = result
        .unresolved
        .iter()
        .filter(|u| u.source_symbol == source && u.callee_name == "Buffer")
        .map(|u| (u.callee_name.as_str(), u.class.label()))
        .collect();
    assert_eq!(
        ledger,
        [("Buffer", "external")],
        "the qualifier says where it lives"
    );
}

/// A package variable whose initializer leads back to it does not compile, and
/// is what a file holds half way through an edit. It used to overflow the stack
/// and take the whole build down.
#[test]
fn a_package_variable_initialized_through_itself_is_unknown() {
    for vars in [
        "var a = a()\n",
        "var a = b\nvar b = a\n",
        "var a = b()\nvar b = a.c\n",
    ] {
        let source = format!("package p\n\n{vars}\nfunc g() {{ a.Run(); known.Run() }}\n\ntype K struct{{}}\n\nfunc (k K) Run() {{}}\n\nvar known = K{{}}\n");
        let extractions = vec![extract_file("p/p.go", &source)];
        let mut resolver = Resolver::new();
        resolver.index_extractions(&extractions);
        let result = resolver.resolve_all(&extractions).unwrap();
        assert!(
            result
                .edges
                .iter()
                .any(|edge| edge.edge_kind == EdgeKind::Calls
                    && edge.target_symbol.ends_with("K.Run")),
            "{vars}: {:?}",
            result.edges
        );
    }
}
