//! Regression tests for unified `UniqueGlobal` scope guards across calls,
//! references, and route bindings (Swift module/method/nested-type guards and
//! Python same-file guard).

use devmap_extract::extract_file;
use devmap_extract::model::{
    EdgeKind, ExtractedReference, ExtractedRoute, Extraction, ReferenceKind, Span,
};
use devmap_resolve::model::{Resolution, ResolutionKind, ResolutionResult, UnresolvedKind};
use devmap_resolve::Resolver;

fn resolve_files(files: &[(&str, &str)]) -> ResolutionResult {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    resolve_extractions(&extractions)
}

fn resolve_extractions(extractions: &[Extraction]) -> ResolutionResult {
    let mut resolver = Resolver::new();
    resolver.index_extractions(extractions);
    resolver.resolve_all(extractions).unwrap()
}

#[test]
fn swift_cross_module_bare_reference_abstains() {
    // `SecretToken` is declared in module `InternalKit`, which `App` does not
    // import. A bare type reference in `Sources/App/Main.swift` must NOT bind
    // across Swift modules via `UniqueGlobal`.
    let result = resolve_files(&[
        (
            "Sources/InternalKit/Token.swift",
            "public struct SecretToken {}\n",
        ),
        (
            "Sources/App/Main.swift",
            "func makeToken(t: SecretToken) {}\n",
        ),
    ]);
    let leaked: Vec<_> = result
        .edges
        .iter()
        .filter(|edge| {
            edge.source_file == "Sources/App/Main.swift"
                && edge.target_file == "Sources/InternalKit/Token.swift"
        })
        .collect();
    assert!(
        leaked.is_empty(),
        "cross-module Swift bare reference must abstain, got {leaked:?}"
    );
}

#[test]
fn swift_out_of_scope_method_reference_abstains() {
    // `Owner.secretMethod` is a method on `Owner`. A bare reference to
    // `secretMethod` from an unrelated class `Other` in the same module must
    // NOT bind via `UniqueGlobal`.
    let mut owner_ext = extract_file(
        "Sources/App/Owner.swift",
        "class Owner {\n    func secretMethod() {}\n}\n",
    );
    let mut other_ext = extract_file(
        "Sources/App/Other.swift",
        "class Other {\n    func run() {}\n}\n",
    );
    // Attach a bare non-Name reference (e.g. Decorator / TypeQualifier / Callback-style
    // reference that reaches the UniqueGlobal reference rung) to `secretMethod`
    // inside `Other.run`.
    other_ext.references.push(ExtractedReference {
        name: "secretMethod".to_string(),
        kind: ReferenceKind::Decorator,
        enclosing_symbol: Some("Sources/App/Other.swift::Other.run".to_string()),
        receiver_expr: None,
        assigned_to: None,
        access_mode: None,
        span: Span {
            start_byte: 0,
            end_byte: 12,
        },
    });
    // Keep `owner_ext` mutable warning-free
    let _ = &mut owner_ext;

    let result = resolve_extractions(&[owner_ext, other_ext]);
    let leaked: Vec<_> = result
        .edges
        .iter()
        .filter(|edge| {
            edge.source_file == "Sources/App/Other.swift"
                && edge.target_file == "Sources/App/Owner.swift"
                && edge.target_symbol.contains("secretMethod")
        })
        .collect();
    assert!(
        leaked.is_empty(),
        "out-of-scope Swift method reference must abstain, got {leaked:?}"
    );
}

#[test]
fn python_cross_file_route_binding_abstains() {
    // `handlers.py` defines `health_check`, while `routes.py` registers a route
    // naming `health_check` without importing it. Python has no implicit
    // cross-file globals, so `bind_route_reference` must abstain rather than
    // emit a cross-file `UniqueGlobal` edge.
    let handlers_ext = extract_file("pkg/handlers.py", "def health_check():\n    return 'ok'\n");
    let mut routes_ext = extract_file("pkg/routes.py", "# route registration without import\n");
    routes_ext.routes.push(ExtractedRoute {
        http_method: "GET".to_string(),
        path_pattern: "/health".to_string(),
        handler_name: "health_check".to_string(),
        handler_inline: false,
        framework: "fastapi".to_string(),
        middleware: None,
        span: Span {
            start_byte: 0,
            end_byte: 10,
        },
    });

    let result = resolve_extractions(&[handlers_ext, routes_ext]);
    let leaked: Vec<_> = result
        .edges
        .iter()
        .filter(|edge| {
            edge.source_file == "pkg/routes.py"
                && edge.target_file == "pkg/handlers.py"
                && matches!(edge.edge_kind, EdgeKind::HandlesRoute | EdgeKind::Registers)
                && edge
                    .resolution
                    .as_deref()
                    .is_some_and(|r| r.kind() == ResolutionKind::UniqueGlobal)
        })
        .collect();
    assert!(
        leaked.is_empty(),
        "cross-file Python route binding must not emit UniqueGlobal edge, got {leaked:?}"
    );
    assert!(
        result.unresolved.iter().any(|u| {
            u.source_file == "pkg/routes.py"
                && u.kind == UnresolvedKind::Route
                && u.callee_name == "health_check"
                && matches!(*u.resolution, Resolution::Unresolved { .. })
        }),
        "abstained Python route binding should be recorded in the unresolved ledger"
    );
}
