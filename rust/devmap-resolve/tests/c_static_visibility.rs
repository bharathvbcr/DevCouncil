//! C/C++ translation-unit-private `static` free functions are invisible to
//! callers in other files (`ft-e9b2c165`), while same-file calls, non-`static`
//! definitions, header `static inline` helpers, and C++ `static` class methods
//! remain reachable.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::model::ResolutionResult;
use devmap_resolve::Resolver;

fn resolve_extractions(extractions: &[Extraction]) -> ResolutionResult {
    let mut resolver = Resolver::new();
    resolver.index_extractions(extractions);
    resolver.resolve_all(extractions).unwrap()
}

fn resolve(all: &[(&str, &str)]) -> ResolutionResult {
    let extractions: Vec<Extraction> = all
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    resolve_extractions(&extractions)
}

fn call_edges_from(result: &ResolutionResult, from_file: &str) -> Vec<(String, String, String)> {
    result
        .edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::Calls && e.source_file == from_file)
        .map(|e| {
            (
                e.source_symbol.clone(),
                e.target_file.clone(),
                e.target_symbol.clone(),
            )
        })
        .collect()
}

#[test]
fn cross_file_c_static_free_function_is_hidden() {
    let result = resolve(&[
        ("c/main.c", "int run(void) { return tu_helper(); }\n"),
        ("c/lib.c", "static int tu_helper(void) { return 42; }\n"),
    ]);
    let edges = call_edges_from(&result, "c/main.c");
    assert!(
        edges.is_empty(),
        "c/main.c must not bind static c/lib.c::tu_helper: {edges:?}"
    );
}

#[test]
fn cross_file_cpp_static_free_function_is_hidden() {
    let result = resolve(&[
        ("cpp/main.cpp", "int run() { return cpp_tu_helper(); }\n"),
        ("cpp/lib.cpp", "static int cpp_tu_helper() { return 42; }\n"),
    ]);
    let edges = call_edges_from(&result, "cpp/main.cpp");
    assert!(
        edges.is_empty(),
        "cpp/main.cpp must not bind static cpp/lib.cpp::cpp_tu_helper: {edges:?}"
    );
}

#[test]
fn same_file_c_and_cpp_static_free_functions_keep_binding() {
    let result = resolve(&[
        (
            "c/unit.c",
            "static int local_c(void) { return 1; }\nint entry_c(void) { return local_c(); }\n",
        ),
        (
            "cpp/unit.cpp",
            "static int local_cpp() { return 2; }\nint entry_cpp() { return local_cpp(); }\n",
        ),
    ]);
    assert!(
        call_edges_from(&result, "c/unit.c")
            .iter()
            .any(|(_, tf, ts)| tf == "c/unit.c" && ts == "c/unit.c::local_c"),
        "same-file C static call: {:?}",
        call_edges_from(&result, "c/unit.c")
    );
    assert!(
        call_edges_from(&result, "cpp/unit.cpp")
            .iter()
            .any(|(_, tf, ts)| tf == "cpp/unit.cpp" && ts == "cpp/unit.cpp::local_cpp"),
        "same-file C++ static call: {:?}",
        call_edges_from(&result, "cpp/unit.cpp")
    );
}

#[test]
fn non_static_c_function_beside_other_file_static_binds_the_non_static() {
    let result = resolve(&[
        ("c/main.c", "int run(void) { return shared_fn(); }\n"),
        ("c/priv.c", "static int shared_fn(void) { return 1; }\n"),
        ("c/pub.c", "int shared_fn(void) { return 2; }\n"),
    ]);
    let edges = call_edges_from(&result, "c/main.c");
    assert_eq!(
        edges,
        vec![(
            "c/main.c::run".to_string(),
            "c/pub.c".to_string(),
            "c/pub.c::shared_fn".to_string(),
        )],
        "c/priv.c's static must not make c/pub.c::shared_fn ambiguous"
    );
}

#[test]
fn header_static_inline_helper_stays_visible_cross_file() {
    let result = resolve(&[
        (
            "c/util.h",
            "static inline int hdr_helper(void) { return 7; }\n",
        ),
        (
            "c/main.c",
            "#include \"util.h\"\nint run(void) { return hdr_helper(); }\n",
        ),
    ]);
    assert!(
        call_edges_from(&result, "c/main.c")
            .iter()
            .any(|(_, tf, ts)| tf == "c/util.h" && ts == "c/util.h::hdr_helper"),
        "header static inline must stay visible to includers: {:?}",
        call_edges_from(&result, "c/main.c")
    );
}

#[test]
fn cpp_static_class_method_stays_visible_cross_file() {
    let result = resolve(&[
        (
            "cpp/widget.hpp",
            "class Widget {\npublic:\n  static int make() { return 1; }\n};\n",
        ),
        (
            "cpp/user.cpp",
            "#include \"widget.hpp\"\nint run() { return Widget::make(); }\n",
        ),
    ]);
    assert!(
        call_edges_from(&result, "cpp/user.cpp")
            .iter()
            .any(|(_, tf, ts)| tf == "cpp/widget.hpp" && ts == "cpp/widget.hpp::Widget.make"),
        "C++ static class method has external linkage: {:?}",
        call_edges_from(&result, "cpp/user.cpp")
    );
}

#[test]
fn durable_json_round_trip_preserves_tu_private_statics() {
    let raw = [
        extract_file("c/main.c", "int run(void) { return hidden_fn(); }\n"),
        extract_file("c/lib.c", "static int hidden_fn(void) { return 9; }\n"),
    ];
    let reloaded: Vec<Extraction> = raw
        .iter()
        .map(|ext| {
            let json = serde_json::to_string(&ext.for_durable_store()).expect("serialize");
            serde_json::from_str(&json).expect("deserialize")
        })
        .collect();
    assert!(
        reloaded[1]
            .tu_private_statics
            .contains(&"c/lib.c::hidden_fn".to_string()),
        "tu_private_statics must survive durable store JSON round-trip: {:?}",
        reloaded[1].tu_private_statics
    );
    let result = resolve_extractions(&reloaded);
    let edges = call_edges_from(&result, "c/main.c");
    assert!(
        edges.is_empty(),
        "reloaded extraction must keep static hidden cross-file: {edges:?}"
    );
}

#[test]
fn module_handle_import_rung_does_not_bind_cross_file_tu_private_static() {
    // `#include "lib.cpp"` files `import_bindings["cpp/main.cpp"]["cpp"] -> ("cpp/lib.cpp", "cpp")`.
    // Calling `cpp::tu_hidden()` hits rung 2b (`resolve_all.rs` module-handle lookup) and must
    // still decline the TU-private `static` function in `cpp/lib.cpp`.
    let result = resolve(&[
        (
            "cpp/main.cpp",
            "#include \"lib.cpp\"\nint run() { return cpp::tu_hidden(); }\n",
        ),
        ("cpp/lib.cpp", "static int tu_hidden() { return 42; }\n"),
    ]);
    let edges = call_edges_from(&result, "cpp/main.cpp");
    assert!(
        edges.is_empty(),
        "module-handle import rung must not bind cross-file static cpp/lib.cpp::tu_hidden: {edges:?}"
    );
}

#[test]
fn reference_and_route_import_rungs_do_not_bind_cross_file_tu_private_static() {
    use devmap_extract::model::{ExtractedImport, ExtractedReference, ReferenceKind, Span};

    let mut caller = extract_file("c/main.c", "int run(void) { return 0; }\n");
    caller.imports.push(ExtractedImport {
        raw_import: "#include \"lib.c\"".to_string(),
        module_specifier: "lib.c".to_string(),
        imported_names: vec!["tu_hidden".to_string()],
        local_names: vec!["tu_hidden".to_string()],
        alias: None,
        span: Span {
            start_byte: 0,
            end_byte: 1,
        },
        path_load: None,
    });
    caller.references.push(ExtractedReference {
        name: "tu_hidden".to_string(),
        kind: ReferenceKind::Type,
        span: Span {
            start_byte: 0,
            end_byte: 1,
        },
        enclosing_symbol: Some("c/main.c::run".to_string()),
        assigned_to: None,
        receiver_expr: None,
        receiver_chain: None,
        access_mode: None,
    });

    let lib = extract_file("c/lib.c", "static int tu_hidden(void) { return 42; }\n");
    let result = resolve_extractions(&[caller, lib]);
    let ref_edges: Vec<_> = result
        .edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::References && e.source_file == "c/main.c")
        .collect();
    assert!(
        ref_edges.is_empty(),
        "reference import rung must not bind cross-file static c/lib.c::tu_hidden: {ref_edges:?}"
    );
}
