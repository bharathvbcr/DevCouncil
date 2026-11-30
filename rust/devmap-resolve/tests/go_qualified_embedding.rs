//! A package-qualified Go embedding is resolved by its qualifier.
//!
//! `type countedZipReader struct{ io.Reader }` embeds the standard library's
//! `io.Reader`. The extractor recorded the embedding as a bare `Reader`, so
//! the global rung bound it to the one in-repo `usage.Reader`: three
//! Implements edges on scholarlm at 7e2fd534 that go/types says are false
//! (judged by golabel's heritage facts). And `store.Logger`, where a second
//! package also declares `Logger`, was dropped by the same global rung for
//! being ambiguous, though the qualifier names one package.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::model::{ResolutionResult, ResolvedEdge};
use devmap_resolve::Resolver;

const GOMOD: &str = "module example.com/app\n\ngo 1.22\n";

const USAGE: &str = "package usage\n\ntype Reader interface {\n\tRead(p []byte) (int, error)\n}\n";

const BODY: &str = "\
package search

import \"io\"

type body struct {
\tio.Reader
\tcloses int
}

type sink interface {
\tio.Writer
}
";

const STORE: &str = "\
package store

type Logger interface {
\tLog(msg string)
}

type Base struct{}
";

const OTHER: &str =
    "package other\n\ntype Logger interface {\n\tLog(msg string)\n}\n\ntype Base struct{}\n";

const SVC: &str = "\
package svc

import \"example.com/app/internal/store\"

type Service struct {
\tstore.Logger
\t*store.Base
}

type Sink interface {
\tstore.Logger
}
";

fn resolve() -> ResolutionResult {
    let extractions: Vec<Extraction> = [
        ("internal/usage/reporting.go", USAGE),
        ("internal/search/body.go", BODY),
        ("internal/store/store.go", STORE),
        ("internal/other/other.go", OTHER),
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

fn heritage_from<'a>(result: &'a ResolutionResult, source: &str) -> Vec<&'a ResolvedEdge> {
    result
        .edges
        .iter()
        .filter(|e| {
            e.source_symbol == source
                && matches!(e.edge_kind, EdgeKind::Extends | EdgeKind::Implements)
        })
        .collect()
}

fn show(edges: &[&ResolvedEdge]) -> Vec<(EdgeKind, String)> {
    edges
        .iter()
        .map(|e| (e.edge_kind, e.target_symbol.clone()))
        .collect()
}

#[test]
fn an_embedded_external_type_never_binds_an_in_repo_namesake() {
    let result = resolve();
    for source in [
        "internal/search/body.go::body",
        "internal/search/body.go::sink",
    ] {
        let edges = heritage_from(&result, source);
        assert!(
            edges.is_empty(),
            "{source} embeds io.Reader / io.Writer, from outside the corpus; got {:?}",
            show(&edges)
        );
    }
}

#[test]
fn an_embedded_in_repo_type_resolves_through_its_qualifier() {
    let result = resolve();
    let mut service = show(&heritage_from(&result, "internal/svc/svc.go::Service"));
    service.sort_by_key(|(kind, target)| (format!("{kind:?}"), target.clone()));
    assert_eq!(
        service,
        vec![
            (
                EdgeKind::Extends,
                "internal/store/store.go::Base".to_string()
            ),
            (
                EdgeKind::Implements,
                "internal/store/store.go::Logger".to_string()
            ),
        ],
        "`store.` names one package, though `other` declares both names too"
    );
    assert_eq!(
        show(&heritage_from(&result, "internal/svc/svc.go::Sink")),
        vec![(
            EdgeKind::Implements,
            "internal/store/store.go::Logger".to_string()
        )],
    );
}

#[test]
fn an_unqualified_embedding_still_binds_in_its_own_package() {
    let src = "package store\n\ntype Inner struct{}\n\ntype Outer struct {\n\tInner\n}\n";
    let extractions = vec![
        extract_file("internal/store/outer.go", src),
        extract_file("internal/other/other.go", OTHER),
    ];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let result = resolver.resolve_all(&extractions).unwrap();
    assert_eq!(
        show(&heritage_from(&result, "internal/store/outer.go::Outer")),
        vec![(
            EdgeKind::Extends,
            "internal/store/outer.go::Inner".to_string()
        )],
    );
}
