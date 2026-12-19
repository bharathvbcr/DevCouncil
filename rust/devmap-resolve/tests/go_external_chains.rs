//! Regression tests for propagating external provenance across chained Go
//! selectors and method/function calls (`w.Header().Set(...)`,
//! `resp.Body.Close()`, `r.URL.Query().Get(...)`, `r.Context().Done()`,
//! `r.URL.Path`).

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::model::{
    ResolutionResult, UnresolvedClass, UnresolvedKind, UnresolvedReference,
};
use devmap_resolve::Resolver;

const GOMOD: &str = "module example.com/app\n\ngo 1.22\n";

fn resolve_result(files: &[(&str, &str)]) -> ResolutionResult {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    let module = devmap_extract::parse_go_mod("go.mod", GOMOD).expect("go.mod parses");
    resolver.index_go_modules(std::slice::from_ref(&module));
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).unwrap()
}

fn resolve(files: &[(&str, &str)]) -> Vec<UnresolvedReference> {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).unwrap().unresolved
}

/// In-repo namesake declarations so that unresolved receiver calls classify as
/// `UninferredReceiver` rather than `NoNamesake` when receiver provenance is lost.
const NAMESAKES: &str = r#"package other

type Bag struct {
	Path string
}

func (b *Bag) Set(k, v string) {}
func (b *Bag) Close() error    { return nil }
func (b *Bag) Done() chan int  { return nil }
func (b *Bag) Add(k, v string) {}
func (b *Bag) Del(k string)    {}
func (b *Bag) UnknownMethod()  {}
"#;

#[test]
fn chained_external_go_calls_keep_external_provenance() {
    // Include in-repo methods with identical names (Set, Close, Get, Done) so
    // any loss of external provenance would also risk false binding or
    // uninferred-receiver noise.
    const OTHER: &str = r#"
package other

type Local struct{}

func (l *Local) Set(k, v string) {}
func (l *Local) Close() error    { return nil }
func (l *Local) Get(k string) string { return "" }
func (l *Local) Done() <-chan struct{} { return nil }
"#;

    const HANDLER: &str = r#"
package handler

import "net/http"

func Serve() {
	_ = http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		_ = r.URL.Query().Get("q")
		<-r.Context().Done()
	})
	resp, _ := http.Get("https://example.com")
	_ = resp.Body.Close()
}
"#;

    let result = resolve_result(&[("other/local.go", OTHER), ("handler/handler.go", HANDLER)]);

    let handler_call_edges: Vec<_> = result
        .edges
        .iter()
        .filter(|e| e.source_file == "handler/handler.go" && e.edge_kind == EdgeKind::Calls)
        .collect();
    assert!(
        handler_call_edges.is_empty(),
        "chained external stdlib calls must not bind to in-repo methods: {handler_call_edges:?}"
    );

    for (receiver, callee) in [
        ("w.Header", "Set"),
        ("resp.Body", "Close"),
        ("r.URL.Query", "Get"),
        ("r.Context", "Done"),
    ] {
        let rows: Vec<_> = result
            .unresolved
            .iter()
            .filter(|u| {
                u.source_file == "handler/handler.go"
                    && u.kind == UnresolvedKind::Call
                    && u.callee_name == callee
                    && u.receiver.as_deref() == Some(receiver)
            })
            .collect();
        assert_eq!(
            rows.len(),
            1,
            "expected exactly one unresolved row for chained external call `{receiver}.{callee}`, got: {rows:?}"
        );
        assert_eq!(
            rows[0].class,
            UnresolvedClass::External {
                module: "net/http".to_string(),
            },
            "chained external call `{receiver}.{callee}` must classify as External(net/http), not {:?}",
            rows[0].class
        );
    }
}

#[test]
fn chained_external_go_calls_and_member_reads_classify_as_external() {
    let src = r#"package server

import "net/http"

func start() {
	_ = http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		<-r.Context().Done()
		_ = r.URL.Path
		h := w.Header()
		h.Add("X-Test", "1")
		fnVal := w.Header
		fnVal().Del("X-Test")
		resp, _ := http.DefaultClient.Do(r)
		_ = resp.Body.Close()
	})
}
"#;

    let unresolved = resolve(&[
        ("internal/other/bag.go", NAMESAKES),
        ("internal/server/handler.go", src),
    ]);

    let call_class = |callee: &str| -> Vec<&UnresolvedClass> {
        unresolved
            .iter()
            .filter(|u| {
                u.source_file == "internal/server/handler.go"
                    && u.kind == UnresolvedKind::Call
                    && u.callee_name == callee
            })
            .map(|u| &u.class)
            .collect()
    };

    for callee in ["Set", "Close", "Done", "Add", "Del"] {
        let classes = call_class(callee);
        assert!(
            !classes.is_empty(),
            "expected an unresolved ledger row for external call `{callee}`, got none"
        );
        assert!(
            classes
                .iter()
                .all(|c| matches!(c, UnresolvedClass::External { module } if module == "net/http")),
            "expected `{callee}` to classify as External(net/http), got: {classes:?}"
        );
    }

    let path_refs: Vec<&UnresolvedClass> = unresolved
        .iter()
        .filter(|u| {
            u.source_file == "internal/server/handler.go"
                && u.kind == UnresolvedKind::Reference
                && u.callee_name == "Path"
        })
        .map(|u| &u.class)
        .collect();
    assert!(
        !path_refs.is_empty()
            && path_refs
                .iter()
                .all(|c| matches!(c, UnresolvedClass::External { module } if module == "net/http")),
        "expected `r.URL.Path` reference to classify as External(net/http), got: {path_refs:?}"
    );
}

#[test]
fn unknown_local_receiver_still_classifies_as_uninferred_receiver() {
    let src = r#"package server

func handle(x any) {
	x.UnknownMethod()
}
"#;

    let unresolved = resolve(&[
        ("internal/other/bag.go", NAMESAKES),
        ("internal/server/unknown.go", src),
    ]);
    let classes: Vec<&UnresolvedClass> = unresolved
        .iter()
        .filter(|u| {
            u.source_file == "internal/server/unknown.go"
                && u.kind == UnresolvedKind::Call
                && u.callee_name == "UnknownMethod"
        })
        .map(|u| &u.class)
        .collect();
    assert_eq!(
        classes,
        vec![&UnresolvedClass::UninferredReceiver],
        "genuine uninferred receiver must not be suppressed or misclassified as external"
    );
}
