//! Regression tests for propagating external provenance across chained Go
//! selectors and method/function calls (`w.Header().Set(...)`,
//! `resp.Body.Close()`, `r.Context().Done()`, `r.URL.Path`).

use devmap_extract::extract_file;
use devmap_extract::model::Extraction;
use devmap_resolve::model::{UnresolvedClass, UnresolvedKind, UnresolvedReference};
use devmap_resolve::Resolver;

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
