//! External Go provenance must survive chained member lookups and calls.
//!
//! When `go_eval_selector` encounters `Member::External(path)` for a field or
//! method on an external Go type (such as `w.Header().Set(...)`,
//! `resp.Body.Close()`, `r.URL.Query().Get(...)`, or
//! `http.DefaultClient.Get(u).Body.Close()`), dropping that provenance to
//! `Op::Unknown` turns the downstream call into a false `UninferredReceiver`.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::model::{ResolutionResult, UnresolvedClass, UnresolvedKind};
use devmap_resolve::Resolver;

const GOMOD: &str = "module example.com/app\n\ngo 1.22\n";

fn resolve(files: &[(&str, &str)]) -> ResolutionResult {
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

    let result = resolve(&[("other/local.go", OTHER), ("handler/handler.go", HANDLER)]);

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
