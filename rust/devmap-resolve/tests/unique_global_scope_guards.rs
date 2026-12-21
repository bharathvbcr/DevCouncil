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

#[test]
fn django_qualified_route_binds_through_module_import() {
    // `urls.py` imports `views` as a module (`from . import views`) and maps
    // `path("x/", views.x)`. The Python same-file guard on `UniqueGlobal` must
    // NOT stop this route from binding to `app/views.py::x`, or live views
    // would be reported dead.
    let result = resolve_files(&[
        ("app/views.py", "def x(request):\n    return 'ok'\n"),
        (
            "app/urls.py",
            "from django.urls import path\n\
             from . import views\n\n\
             urlpatterns = [\n\
                 path(\"x/\", views.x),\n\
             ]\n",
        ),
    ]);
    let route_edges: Vec<_> = result
        .edges
        .iter()
        .filter(|edge| edge.edge_kind == EdgeKind::HandlesRoute)
        .collect();
    assert_eq!(
        route_edges.len(),
        1,
        "expected one HandlesRoute edge for path(\"x/\", views.x), got {route_edges:?}; unresolved={:?}",
        result.unresolved
    );
    assert_eq!(route_edges[0].source_file, "app/urls.py");
    assert_eq!(route_edges[0].source_symbol, "app/urls.py::ANY x/");
    assert_eq!(route_edges[0].target_file, "app/views.py");
    assert_eq!(route_edges[0].target_symbol, "app/views.py::x");
    assert_eq!(
        route_edges[0].resolution.as_deref().map(Resolution::kind),
        Some(ResolutionKind::ImportScoped)
    );
}

#[test]
fn django_qualified_routes_disambiguate_two_imported_view_modules() {
    let result = resolve_files(&[
        ("app/views_a.py", "def detail(request):\n    return 'a'\n"),
        ("app/views_b.py", "def detail(request):\n    return 'b'\n"),
        (
            "app/urls.py",
            "from django.urls import path\n\
             from . import views_a, views_b\n\n\
             urlpatterns = [\n\
                 path(\"a/\", views_a.detail),\n\
                 path(\"b/\", views_b.detail),\n\
             ]\n",
        ),
    ]);
    let mut route_edges: Vec<(&str, &str)> = result
        .edges
        .iter()
        .filter(|edge| edge.edge_kind == EdgeKind::HandlesRoute)
        .map(|edge| (edge.source_symbol.as_str(), edge.target_symbol.as_str()))
        .collect();
    route_edges.sort();
    assert_eq!(
        route_edges,
        vec![
            ("app/urls.py::ANY a/", "app/views_a.py::detail"),
            ("app/urls.py::ANY b/", "app/views_b.py::detail"),
        ],
        "expected each qualified Django route to bind to its own imported module"
    );
}

#[test]
fn django_aliased_dotted_and_cbv_routes_bind() {
    let result = resolve_files(&[
        (
            "app/views.py",
            "def aliased(request):\n\
                 return 'a'\n\n\
             class ItemView:\n\
                 @classmethod\n\
                 def as_view(cls):\n\
                     return cls\n",
        ),
        ("app/other.py", "def dotted(request):\n    return 'd'\n"),
        (
            "app/urls.py",
            "from django.urls import path\n\
             from . import views as v\n\
             import app.other\n\n\
             urlpatterns = [\n\
                 path(\"a/\", v.aliased),\n\
                 path(\"items/\", v.ItemView.as_view()),\n\
                 path(\"d/\", app.other.dotted),\n\
             ]\n",
        ),
    ]);
    let mut route_edges: Vec<(&str, &str)> = result
        .edges
        .iter()
        .filter(|edge| edge.edge_kind == EdgeKind::HandlesRoute)
        .map(|edge| (edge.source_symbol.as_str(), edge.target_symbol.as_str()))
        .collect();
    route_edges.sort();
    assert_eq!(
        route_edges,
        vec![
            ("app/urls.py::ANY a/", "app/views.py::aliased"),
            ("app/urls.py::ANY d/", "app/other.py::dotted"),
            ("app/urls.py::ANY items/", "app/views.py::ItemView"),
        ],
        "expected aliased, CBV .as_view(), and dotted module Django routes to bind; unresolved={:?}",
        result.unresolved
    );
}

#[test]
fn django_qualified_route_follows_package_reexport() {
    let result = resolve_files(&[
        (
            "app/views/items.py",
            "def list_items(request):\n    return []\n",
        ),
        ("app/views/__init__.py", "from .items import list_items\n"),
        (
            "app/urls.py",
            "from django.urls import path\n\
             from . import views\n\n\
             urlpatterns = [\n\
                 path(\"items/\", views.list_items),\n\
             ]\n",
        ),
    ]);
    let route_edges: Vec<_> = result
        .edges
        .iter()
        .filter(|edge| edge.edge_kind == EdgeKind::HandlesRoute)
        .collect();
    assert_eq!(
        route_edges.len(),
        1,
        "expected HandlesRoute edge through views/__init__.py re-export, got {route_edges:?}; unresolved={:?}",
        result.unresolved
    );
    assert_eq!(route_edges[0].target_file, "app/views/items.py");
    assert_eq!(
        route_edges[0].target_symbol,
        "app/views/items.py::list_items"
    );
    assert_eq!(
        route_edges[0].resolution.as_deref().map(Resolution::kind),
        Some(ResolutionKind::ImportScoped)
    );
}

#[test]
fn rust_blanket_method_requires_declared_crate_dep_and_trait_in_scope() {
    use devmap_extract::{ProjectManifests, RustCrateManifest, RustDependency, RustDependencyPath};

    let tauri_lib = "\
pub trait CapabilityBuilder {
    fn build(self) -> u32;
}
impl<T: Sized> CapabilityBuilder for T {
    fn build(self) -> u32 { 1 }
}
pub struct LocalCap;
pub fn same_crate(c: LocalCap) -> u32 {
    c.build()
}
";
    // Unrelated crate (no Cargo dep on `tauri`): `.build()` must abstain.
    let wry_lib = "\
pub struct WebViewBuilder;
pub fn make(b: WebViewBuilder) -> u32 {
    b.build()
}
";
    // Dependent crate WITHOUT importing `CapabilityBuilder`: `.build()` must abstain.
    let app_no_import = "\
pub struct AppBuilder;
pub fn make_without_trait(b: AppBuilder) -> u32 {
    b.build()
}
";
    // Dependent crate WITH `use tauri::CapabilityBuilder;`: `.build()` may bind.
    let app_with_import = "\
use tauri::CapabilityBuilder;
pub struct WiredBuilder;
pub fn make_with_trait(b: WiredBuilder) -> u32 {
    b.build()
}
";

    let files = [
        ("tauri/src/lib.rs", tauri_lib),
        ("wry/src/lib.rs", wry_lib),
        ("app_no_import/src/lib.rs", app_no_import),
        ("app_with_import/src/lib.rs", app_with_import),
    ];
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();
    let manifests = ProjectManifests {
        rust_crates: vec![
            RustCrateManifest {
                dir: "tauri".to_string(),
                names: vec!["tauri".to_string()],
                ..RustCrateManifest::default()
            },
            RustCrateManifest {
                dir: "wry".to_string(),
                names: vec!["wry".to_string()],
                ..RustCrateManifest::default()
            },
            RustCrateManifest {
                dir: "app_no_import".to_string(),
                names: vec!["app_no_import".to_string()],
                dependencies: vec![RustDependency {
                    name: "tauri".to_string(),
                    path: Some(RustDependencyPath {
                        base: "app_no_import".to_string(),
                        path: "../tauri".to_string(),
                        inherited: false,
                    }),
                    ..RustDependency::default()
                }],
                ..RustCrateManifest::default()
            },
            RustCrateManifest {
                dir: "app_with_import".to_string(),
                names: vec!["app_with_import".to_string()],
                dependencies: vec![RustDependency {
                    name: "tauri".to_string(),
                    path: Some(RustDependencyPath {
                        base: "app_with_import".to_string(),
                        path: "../tauri".to_string(),
                        inherited: false,
                    }),
                    ..RustDependency::default()
                }],
                ..RustCrateManifest::default()
            },
        ],
        ..ProjectManifests::default()
    };
    let mut resolver = Resolver::new();
    resolver.index_project_manifests(&manifests);
    resolver.index_extractions(&extractions);
    let result = resolver.resolve_all(&extractions).unwrap();

    let has_call = |from: &str, to: &str| {
        result
            .edges
            .iter()
            .any(|e| e.source_symbol == from && e.target_symbol == to)
    };
    assert!(
        has_call("tauri/src/lib.rs::same_crate", "tauri/src/lib.rs::T.build"),
        "same-crate blanket impl with trait in scope must bind; edges={:?}",
        result.edges
    );
    assert!(
        !has_call("wry/src/lib.rs::make", "tauri/src/lib.rs::T.build"),
        "unrelated crate without Cargo dep must not bind cross-crate blanket impl; edges={:?}",
        result.edges
    );
    assert!(
        !has_call(
            "app_no_import/src/lib.rs::make_without_trait",
            "tauri/src/lib.rs::T.build"
        ),
        "dependent crate without blanket trait in scope must not bind; edges={:?}",
        result.edges
    );
    assert!(
        has_call(
            "app_with_import/src/lib.rs::make_with_trait",
            "tauri/src/lib.rs::T.build"
        ),
        "dependent crate with blanket trait in scope must bind; edges={:?}",
        result.edges
    );
}

#[test]
fn rust_absent_bare_call_declines_in_owned_file_but_allows_unowned_include_fragment() {
    // `tauri/src/ipc/channel.rs` declares `pub fn plugin()`.
    // An owned file in another crate (or even the same crate) that has a bare
    // call/attribute `#![plugin(app)]` or `plugin()` with `RustOrigin::Absent`
    // must NOT bind via `UniqueGlobal`.
    // Meanwhile, an unowned `include!` fragment (outside `src/` and not
    // declared via `mod`) preserves the explicit unowned-fragment exception.
    let result = resolve_files(&[
        ("tauri/src/lib.rs", "pub mod ipc;\n"),
        ("tauri/src/ipc/mod.rs", "pub mod channel;\n"),
        (
            "tauri/src/ipc/channel.rs",
            "pub fn plugin() {}\n",
        ),
        (
            "other/src/lib.rs",
            "#![plugin(app)]\npub fn boot() { plugin(); }\n",
        ),
        (
            "fragments/included.rs",
            "pub fn from_fragment() { plugin(); }\n",
        ),
    ]);

    let has_call = |from_file: &str, to: &str| {
        result.edges.iter().any(|e| {
            e.source_file == from_file
                && e.edge_kind == EdgeKind::Calls
                && e.target_symbol == to
        })
    };
    assert!(
        !has_call("other/src/lib.rs", "tauri/src/ipc/channel.rs::plugin"),
        "owned Rust file with RustOrigin::Absent bare call must abstain; edges={:?}",
        result.edges
    );
    assert!(
        has_call("fragments/included.rs", "tauri/src/ipc/channel.rs::plugin"),
        "unowned include! fragment must preserve the bare-call UniqueGlobal exception; edges={:?}",
        result.edges
    );
}

#[test]
fn rust_unproven_external_glob_declines_unique_global_while_in_repo_glob_binds() {
    // `tao/src/platform/windows.rs` declares `pub type HWND = isize; pub type HMENU = isize;`.
    // `muda/src/platform/windows.rs` glob-imports an external crate
    // (`use windows_sys::Win32::Foundation::*;`) and references `HWND` and `HMENU`.
    // Because no in-repo glob in scope resolves to `tao/src/platform/windows.rs`,
    // `UniqueGlobal` must abstain.
    // Meanwhile, `tao/src/user.rs` glob-imports `use crate::platform::windows::*;`,
    // which resolves to `tao/src/platform/windows.rs`, so `HWND` still binds.
    let result = resolve_files(&[
        ("tao/src/lib.rs", "pub mod platform;\npub mod user;\n"),
        ("tao/src/platform/mod.rs", "pub mod windows;\n"),
        (
            "tao/src/platform/windows.rs",
            "pub type HWND = isize;\npub type HMENU = isize;\n",
        ),
        (
            "tao/src/user.rs",
            "use crate::platform::windows::*;\npub fn take_local(_w: HWND) {}\n",
        ),
        ("muda/src/lib.rs", "pub mod platform;\n"),
        ("muda/src/platform/mod.rs", "pub mod windows;\n"),
        (
            "muda/src/platform/windows.rs",
            "use windows_sys::Win32::Foundation::*;\npub fn attach(_w: HWND, _m: HMENU) {}\n",
        ),
    ]);

    let has_ref = |from_file: &str, to_sym: &str| {
        result.edges.iter().any(|e| {
            e.source_file == from_file
                && e.edge_kind == EdgeKind::References
                && e.target_symbol == to_sym
        })
    };
    assert!(
        !has_ref(
            "muda/src/platform/windows.rs",
            "tao/src/platform/windows.rs::HWND"
        ),
        "external glob import must not bind HWND across crates via UniqueGlobal; edges={:?}",
        result.edges
    );
    assert!(
        !has_ref(
            "muda/src/platform/windows.rs",
            "tao/src/platform/windows.rs::HMENU"
        ),
        "external glob import must not bind HMENU across crates via UniqueGlobal; edges={:?}",
        result.edges
    );
    assert!(
        has_ref("tao/src/user.rs", "tao/src/platform/windows.rs::HWND"),
        "in-repo glob import resolving to target_file must still bind; edges={:?}",
        result.edges
    );
}
