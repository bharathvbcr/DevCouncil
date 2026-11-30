//! Cross-package Go receiver resolution when importing a repository's root Go
//! package (ft-e221de3c).
//!
//! `parse_go_mod("go.mod", ...)` stores `module.dir = ""` for a root `go.mod`,
//! while `Resolver::parent_dir("handle.go")` stores root files under `"."` in
//! `files_by_dir`. Without mapping `""` to `"."` in `go_files_in_dir`,
//! `resolve_go_import("example.com/pkg")` returns empty, so `gotypes::go_imports`
//! classifies the root package import as `ImportTarget::External`, leaving
//! `h, err := pkg.Open()` / `h.NewBuffer(64)` / `defer h.Close()` in external
//! test packages (`tests/pitfalls`, root `pkg_test`) uninferred or external.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::model::{Resolution, ResolutionKind, ResolutionResult, ResolvedEdge};
use devmap_resolve::Resolver;

const GOMOD: &str = "module example.com/pkg\n\ngo 1.22\n";

const HANDLE_GO: &str = "\
package pkg

type Handle struct{}

func Open() (*Handle, error) {
\treturn &Handle{}, nil
}

func (h *Handle) Close() error {
\treturn nil
}
";

const BUFFER_GO: &str = "\
package pkg

func (h *Handle) NewBuffer(n int) ([]byte, error) {
\treturn make([]byte, n), nil
}
";

const HANDLE_EXTERNAL_TEST_GO: &str = "\
package pkg_test

import (
\t\"testing\"

\t\"example.com/pkg\"
)

func TestExternalHandle(t *testing.T) {
\th, err := pkg.Open()
\tif err != nil {
\t\tt.Fatal(err)
\t}
\tdefer h.Close()
\t_, _ = h.NewBuffer(64)
}

func UseExternalHandle(h *pkg.Handle) {
\t_, _ = h.NewBuffer(16)
}
";

const PITFALLS_TEST_GO: &str = "\
package pitfalls_test

import (
\t\"testing\"

\t\"example.com/pkg\"
)

func TestPitfalls(t *testing.T) {
\th, err := pkg.Open()
\tif err != nil {
\t\tt.Fatal(err)
\t}
\tdefer h.Close()
\t_, _ = h.NewBuffer(64)
}

func UseHandle(h *pkg.Handle) {
\t_, _ = h.NewBuffer(16)
}
";

fn resolve_root_pkg_fixture() -> ResolutionResult {
    let files = [
        ("handle.go", HANDLE_GO),
        ("buffer.go", BUFFER_GO),
        ("handle_external_test.go", HANDLE_EXTERNAL_TEST_GO),
        ("tests/pitfalls/pitfalls_test.go", PITFALLS_TEST_GO),
    ];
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

fn kind_of(edge: &ResolvedEdge) -> ResolutionKind {
    edge.resolution
        .as_deref()
        .map(Resolution::kind)
        .expect("resolved edges carry resolution evidence")
}

fn receiver_edges<'a>(
    result: &'a ResolutionResult,
    source_symbol: &str,
    target_symbol: &str,
) -> Vec<&'a ResolvedEdge> {
    result
        .edges
        .iter()
        .filter(|edge| {
            edge.edge_kind == EdgeKind::Calls
                && edge.source_symbol == source_symbol
                && edge.target_symbol == target_symbol
        })
        .collect()
}

fn assert_receiver_edge(
    result: &ResolutionResult,
    source_symbol: &str,
    target_file: &str,
    target_symbol: &str,
) {
    let edges = receiver_edges(result, source_symbol, target_symbol);
    assert_eq!(
        edges.len(),
        1,
        "expected exactly one Calls edge {source_symbol} -> {target_symbol}, got: {edges:?}"
    );
    assert_eq!(edges[0].target_file, target_file);
    assert_eq!(
        kind_of(edges[0]),
        ResolutionKind::ReceiverType,
        "expected ReceiverType evidence for {source_symbol} -> {target_symbol}"
    );
}

#[test]
fn root_package_imports_resolve_receivers_in_external_test_packages() {
    let result = resolve_root_pkg_fixture();

    for importer in [
        "tests/pitfalls/pitfalls_test.go",
        "handle_external_test.go",
    ] {
        assert!(
            result.edges.iter().any(|edge| {
                edge.edge_kind == EdgeKind::Imports
                    && edge.source_file == importer
                    && edge.target_file == "package:./pkg"
            }),
            "{importer} must import root package `package:./pkg`"
        );
    }

    assert_receiver_edge(
        &result,
        "tests/pitfalls/pitfalls_test.go::TestPitfalls",
        "handle.go",
        "handle.go::Handle.Close",
    );
    assert_receiver_edge(
        &result,
        "tests/pitfalls/pitfalls_test.go::TestPitfalls",
        "buffer.go",
        "buffer.go::Handle.NewBuffer",
    );
    assert_receiver_edge(
        &result,
        "tests/pitfalls/pitfalls_test.go::UseHandle",
        "buffer.go",
        "buffer.go::Handle.NewBuffer",
    );

    assert_receiver_edge(
        &result,
        "handle_external_test.go::TestExternalHandle",
        "handle.go",
        "handle.go::Handle.Close",
    );
    assert_receiver_edge(
        &result,
        "handle_external_test.go::TestExternalHandle",
        "buffer.go",
        "buffer.go::Handle.NewBuffer",
    );
    assert_receiver_edge(
        &result,
        "handle_external_test.go::UseExternalHandle",
        "buffer.go",
        "buffer.go::Handle.NewBuffer",
    );

    let bad_unresolved: Vec<_> = result
        .unresolved
        .iter()
        .filter(|row| {
            matches!(row.callee_name.as_str(), "NewBuffer" | "Close")
                && matches!(
                    row.class.label(),
                    "uninferred_receiver" | "external"
                )
        })
        .collect();
    assert!(
        bad_unresolved.is_empty(),
        "NewBuffer and Close must not be recorded as uninferred_receiver or external: {bad_unresolved:?}"
    );
}
