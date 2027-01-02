//! C-family header function prototypes (`ExtractedSymbol::is_declaration`) link
//! to non-static `.c` definitions via `EdgeKind::Defines` and resolve bare C
//! calls across transitive `#include` chains via `Resolution::ImportScoped`
//! without introducing `AmbiguousGlobal` or leaking file-local `static`
//! functions.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::model::{Resolution, ResolutionKind, ResolutionResult};
use devmap_resolve::Resolver;

fn resolve(all: &[(&str, &str)]) -> ResolutionResult {
    let extractions: Vec<Extraction> = all
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).unwrap()
}

#[test]
fn header_prototype_links_via_defines_and_resolves_transitive_include_as_import_scoped() {
    let result = resolve(&[
        ("lib/lz4frame.h", "int LZ4F_encodeError(int code);\n"),
        ("lib/wrapper.h", "#include \"lz4frame.h\"\n"),
        (
            "lib/lz4frame.c",
            "#include \"lz4frame.h\"\nint LZ4F_encodeError(int code) { return -code; }\n",
        ),
        (
            "tests/unittest.c",
            "#include \"../lib/wrapper.h\"\nint test_err(void) { return LZ4F_encodeError(3); }\n",
        ),
    ]);

    // 1. Declaration-to-definition edge: lib/lz4frame.c::LZ4F_encodeError --Defines--> lib/lz4frame.h::LZ4F_encodeError
    let defines_edges: Vec<_> = result
        .edges
        .iter()
        .filter(|e| {
            e.edge_kind == EdgeKind::Defines
                && e.source_symbol == "lib/lz4frame.c::LZ4F_encodeError"
                && e.target_symbol == "lib/lz4frame.h::LZ4F_encodeError"
        })
        .collect();
    assert_eq!(
        defines_edges.len(),
        1,
        "expected exactly one Defines edge from .c definition to .h prototype: {:?}",
        result
            .edges
            .iter()
            .filter(|e| e.edge_kind == EdgeKind::Defines)
            .collect::<Vec<_>>()
    );

    // 2. Transitive `#include` call resolves via `Resolution::ImportScoped` directly to the `.c` definition.
    let call_edges: Vec<_> = result
        .edges
        .iter()
        .filter(|e| {
            e.edge_kind == EdgeKind::Calls && e.source_symbol == "tests/unittest.c::test_err"
        })
        .collect();
    assert_eq!(call_edges.len(), 1, "expected 1 call edge: {call_edges:?}");
    assert_eq!(call_edges[0].target_file, "lib/lz4frame.c");
    assert_eq!(
        call_edges[0].target_symbol,
        "lib/lz4frame.c::LZ4F_encodeError"
    );
    assert!(
        matches!(
            call_edges[0].resolution.as_deref(),
            Some(Resolution::ImportScoped {
                imported_from,
                target_file,
                target_symbol,
            }) if imported_from == "lib/lz4frame.h"
                && target_file == "lib/lz4frame.c"
                && target_symbol == "lib/lz4frame.c::LZ4F_encodeError"
        ),
        "expected ImportScoped resolution through lib/lz4frame.h, got {:?}",
        call_edges[0].resolution
    );

    // 3. Zero `AmbiguousGlobal` rows anywhere.
    let ambiguous: Vec<_> = result
        .unresolved
        .iter()
        .filter(|u| matches!(u.resolution.as_ref(), Resolution::AmbiguousGlobal { .. }))
        .collect();
    assert!(
        ambiguous.is_empty(),
        "prototype-definition pair must never trigger AmbiguousGlobal: {ambiguous:?}"
    );
}

#[test]
fn external_header_prototype_resolves_include_scoped_call_to_prototype() {
    let result = resolve(&[
        ("include/ext.h", "int ext_compress(int n);\n"),
        (
            "src/app.c",
            "#include \"../include/ext.h\"\nint run(void) { return ext_compress(7); }\n",
        ),
    ]);
    let call_edges: Vec<_> = result
        .edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::Calls && e.source_symbol == "src/app.c::run")
        .collect();
    assert_eq!(call_edges.len(), 1, "expected 1 call edge: {call_edges:?}");
    assert_eq!(call_edges[0].target_file, "include/ext.h");
    assert_eq!(call_edges[0].target_symbol, "include/ext.h::ext_compress");
    assert_eq!(
        call_edges[0].evidence.map(|ev| ev.kind),
        Some(ResolutionKind::ImportScoped)
    );
}

#[test]
fn multi_platform_implementations_link_to_shared_header_prototype_without_ambiguity() {
    let result = resolve(&[
        ("include/platform.h", "int platform_init(void);\n"),
        (
            "src/win32.c",
            "#include \"../include/platform.h\"\nint platform_init(void) { return 1; }\n",
        ),
        (
            "src/posix.c",
            "#include \"../include/platform.h\"\nint platform_init(void) { return 2; }\n",
        ),
        (
            "src/main.c",
            "#include \"../include/platform.h\"\nint main(void) { return platform_init(); }\n",
        ),
    ]);

    let defines_sources: Vec<&str> = result
        .edges
        .iter()
        .filter(|e| {
            e.edge_kind == EdgeKind::Defines
                && e.target_symbol == "include/platform.h::platform_init"
        })
        .map(|e| e.source_symbol.as_str())
        .collect();
    assert!(
        defines_sources.contains(&"src/win32.c::platform_init")
            && defines_sources.contains(&"src/posix.c::platform_init"),
        "both platform implementations must emit Defines edges to the header prototype: {defines_sources:?}"
    );

    let main_calls: Vec<_> = result
        .edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::Calls && e.source_symbol == "src/main.c::main")
        .collect();
    assert_eq!(main_calls.len(), 1, "expected 1 call edge: {main_calls:?}");
    assert_eq!(
        main_calls[0].target_symbol,
        "include/platform.h::platform_init"
    );
    assert_eq!(
        main_calls[0].evidence.map(|ev| ev.kind),
        Some(ResolutionKind::ImportScoped)
    );

    assert!(
        result
            .unresolved
            .iter()
            .all(|u| !matches!(u.resolution.as_ref(), Resolution::AmbiguousGlobal { .. })),
        "multi-platform header interface must not trigger AmbiguousGlobal: {:?}",
        result.unresolved
    );
}

#[test]
fn static_internal_linkage_function_never_links_to_header_prototype() {
    let result = resolve(&[
        ("api.h", "int internal_helper(void);\n"),
        (
            "impl.c",
            "#include \"api.h\"\nstatic int internal_helper(void) { return 42; }\n",
        ),
        (
            "caller.c",
            "#include \"api.h\"\nint run(void) { return internal_helper(); }\n",
        ),
    ]);

    let bad_defines: Vec<_> = result
        .edges
        .iter()
        .filter(|e| {
            e.edge_kind == EdgeKind::Defines && e.source_symbol == "impl.c::internal_helper"
        })
        .collect();
    assert!(
        bad_defines.is_empty(),
        "static TU-private function must never emit Defines edge to header prototype: {bad_defines:?}"
    );

    let caller_calls: Vec<_> = result
        .edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::Calls && e.source_symbol == "caller.c::run")
        .collect();
    assert_eq!(caller_calls.len(), 1);
    assert_eq!(
        caller_calls[0].target_symbol, "api.h::internal_helper",
        "caller must bind to the header prototype (external def), never to the static TU-private function"
    );
}
