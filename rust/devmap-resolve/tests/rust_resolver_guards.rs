//! Regression tests for Rust resolver guards:
//! 1. Unbound Rust `TypeQualifier` paths (e.g. `std::...`, `core::...`,
//!    `alloc::...`, unbound external crate prefixes) abstain instead of falling
//!    through to bare-name resolution.
//! 2. Rust `ReferenceKind::HeritageInterface` admits `SymbolKind::Trait` only,
//!    never `Struct`, `Enum`, or `Class`.
//! 3. `RustOrigin::Absent` declines `Resolution::UniqueGlobal`, while valid
//!    same-file, explicit `use`, and glob `use` Rust references continue to
//!    resolve.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::model::ResolutionResult;
use devmap_resolve::Resolver;

fn resolve(files: &[(&str, &str)]) -> ResolutionResult {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).unwrap()
}

fn edges_between(
    result: &ResolutionResult,
    source_file: &str,
    target_file: &str,
) -> Vec<(EdgeKind, String, String)> {
    result
        .edges
        .iter()
        .filter(|e| e.source_file == source_file && e.target_file == target_file)
        .map(|e| {
            (
                e.edge_kind,
                e.source_symbol.clone(),
                e.target_symbol.clone(),
            )
        })
        .collect()
}

#[test]
fn impl_std_fmt_display_does_not_bind_to_local_struct_display() {
    let result = resolve(&[
        ("cli/src/lib.rs", "mod claude;\nmod progress;\n"),
        (
            "cli/src/progress.rs",
            "pub(super) struct Display {\n    pub enabled: bool,\n}\n",
        ),
        (
            "cli/src/claude.rs",
            "pub struct Diagnostic;\n\
             impl std::fmt::Display for Diagnostic {\n\
                 fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {\n\
                     let _ = f;\n\
                     Ok(())\n\
                 }\n\
             }\n",
        ),
    ]);
    let bogus = edges_between(&result, "cli/src/claude.rs", "cli/src/progress.rs");
    assert!(
        bogus.is_empty(),
        "impl std::fmt::Display must not emit Implements or References edges to struct Display: {bogus:?}"
    );
}

#[test]
fn std_sync_mpsc_receiver_does_not_bind_to_cross_crate_enum_receiver() {
    let result = resolve(&[
        (
            "resolve/src/jvm_tables.rs",
            "pub enum Receiver {\n    NotExtension,\n    Unseen,\n}\n",
        ),
        (
            "serve/src/watcher.rs",
            "fn poll_stop(stop_rx: &std::sync::mpsc::Receiver<()>) -> bool {\n\
                 stop_rx.try_recv().is_ok()\n\
             }\n",
        ),
    ]);
    let bogus = edges_between(&result, "serve/src/watcher.rs", "resolve/src/jvm_tables.rs");
    assert!(
        bogus.is_empty(),
        "std::sync::mpsc::Receiver must not emit References edge to cross-crate enum Receiver: {bogus:?}"
    );
}

#[test]
fn unbound_rust_type_qualifiers_abstain_instead_of_bare_name_fallback() {
    let result = resolve(&[(
        "src/lib.rs",
        "pub struct LocalType;\n\
             pub struct Pin;\n\
             pub struct Arc;\n\
             pub struct ForeignThing;\n\
             pub fn f(\n\
                 _a: std::pin::Pin<&mut LocalType>,\n\
                 _b: core::pin::Pin<&mut LocalType>,\n\
                 _c: alloc::sync::Arc<LocalType>,\n\
                 _d: external_dep::ForeignThing,\n\
             ) {}\n",
    )]);
    let targets: Vec<_> = result
        .edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::References && e.source_symbol == "src/lib.rs::f")
        .map(|e| e.target_symbol.as_str())
        .collect();
    assert!(
        !targets
            .iter()
            .any(|t| t.ends_with("::Pin") || t.ends_with("::Arc") || t.ends_with("::ForeignThing")),
        "unbound Rust qualified types must not fall through to same-file bare names: {targets:?}"
    );
    assert!(
        targets.iter().any(|t| t.ends_with("::LocalType")),
        "bare in-scope LocalType should still resolve: {targets:?}"
    );
}

#[test]
fn rust_heritage_interface_never_resolves_to_struct_or_enum() {
    // Even with a single workspace-wide struct or enum of the same name (same-file,
    // imported, or globally unique), HeritageInterface must only admit Trait.
    let result = resolve(&[
        ("src/lib.rs", "mod defs;\nmod user;\n"),
        (
            "src/defs.rs",
            "pub struct UniqueStruct;\n\
             pub enum UniqueEnum { A }\n",
        ),
        (
            "src/user.rs",
            "use crate::defs::UniqueStruct;\n\
             pub struct Target;\n\
             pub struct LocalStruct;\n\
             impl LocalStruct for Target {}\n\
             impl UniqueStruct for Target {}\n\
             impl UniqueEnum for Target {}\n",
        ),
    ]);
    let impl_edges: Vec<_> = result
        .edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::Implements)
        .map(|e| (e.source_symbol.as_str(), e.target_symbol.as_str()))
        .collect();
    assert!(
        impl_edges.is_empty(),
        "Rust HeritageInterface must never bind to Struct or Enum: {impl_edges:?}"
    );
}

#[test]
fn valid_in_scope_rust_traits_and_types_still_resolve() {
    let result = resolve(&[
        (
            "src/lib.rs",
            "pub mod traits;\npub mod glob_mod;\npub mod user;\n",
        ),
        (
            "src/traits.rs",
            "pub trait ExplicitTrait {\n    fn run(&self);\n}\n\
             pub struct ExplicitType;\n",
        ),
        (
            "src/glob_mod.rs",
            "pub trait GlobTrait {\n    fn step(&self);\n}\n\
             pub struct GlobType;\n",
        ),
        (
            "src/user.rs",
            "use crate::traits::{ExplicitTrait, ExplicitType};\n\
             use crate::glob_mod::*;\n\
             pub trait LocalTrait {\n    fn local(&self);\n}\n\
             pub struct Widget;\n\
             impl LocalTrait for Widget {\n    fn local(&self) {}\n}\n\
             impl ExplicitTrait for Widget {\n    fn run(&self) {}\n}\n\
             impl GlobTrait for Widget {\n    fn step(&self) {}\n}\n\
             pub fn use_types(_a: ExplicitType, _b: GlobType, _c: Widget) {}\n",
        ),
    ]);
    let impls: Vec<_> = result
        .edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::Implements)
        .map(|e| (e.source_symbol.as_str(), e.target_symbol.as_str()))
        .collect();
    assert!(
        impls.contains(&("src/user.rs::Widget", "src/user.rs::LocalTrait")),
        "same-file trait impl must resolve: {impls:?}"
    );
    assert!(
        impls.contains(&("src/user.rs::Widget", "src/traits.rs::ExplicitTrait")),
        "explicitly imported trait impl must resolve: {impls:?}"
    );
    assert!(
        impls.contains(&("src/user.rs::Widget", "src/glob_mod.rs::GlobTrait")),
        "glob-imported trait impl must resolve: {impls:?}"
    );

    let refs: Vec<_> = result
        .edges
        .iter()
        .filter(|e| {
            e.edge_kind == EdgeKind::References && e.source_symbol == "src/user.rs::use_types"
        })
        .map(|e| e.target_symbol.as_str())
        .collect();
    assert!(
        refs.contains(&"src/traits.rs::ExplicitType"),
        "explicitly imported type must resolve: {refs:?}"
    );
    assert!(
        refs.contains(&"src/glob_mod.rs::GlobType"),
        "glob-imported type must resolve: {refs:?}"
    );
    assert!(
        refs.contains(&"src/user.rs::Widget"),
        "same-file type must resolve: {refs:?}"
    );
}

#[test]
fn real_devcouncil_files_emit_zero_fabricated_display_or_receiver_edges() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let rust_root = manifest_dir.parent().expect("rust/ workspace root");
    let claude = std::fs::read_to_string(rust_root.join("devmap-cli/src/claude.rs"))
        .expect("read claude.rs");
    let progress = std::fs::read_to_string(rust_root.join("devmap-cli/src/progress.rs"))
        .expect("read progress.rs");
    let watcher = std::fs::read_to_string(rust_root.join("devmap-serve/src/watcher.rs"))
        .expect("read watcher.rs");
    let jvm_tables =
        std::fs::read_to_string(rust_root.join("devmap-resolve/src/resolver/jvm_tables.rs"))
            .expect("read jvm_tables.rs");

    let result = resolve(&[
        ("rust/devmap-cli/src/claude.rs", &claude),
        ("rust/devmap-cli/src/progress.rs", &progress),
        ("rust/devmap-serve/src/watcher.rs", &watcher),
        (
            "rust/devmap-resolve/src/resolver/jvm_tables.rs",
            &jvm_tables,
        ),
    ]);

    let display_edges: Vec<_> = result
        .edges
        .iter()
        .filter(|e| {
            e.source_file == "rust/devmap-cli/src/claude.rs"
                && e.target_file == "rust/devmap-cli/src/progress.rs"
                && e.target_symbol.ends_with("::Display")
                && matches!(e.edge_kind, EdgeKind::Implements | EdgeKind::References)
        })
        .collect();
    assert!(
        display_edges.is_empty(),
        "claude.rs must emit zero Implements/References edges to progress.rs::Display: {display_edges:?}"
    );

    let receiver_edges: Vec<_> = result
        .edges
        .iter()
        .filter(|e| {
            e.source_file == "rust/devmap-serve/src/watcher.rs"
                && e.target_file == "rust/devmap-resolve/src/resolver/jvm_tables.rs"
                && e.target_symbol.ends_with("::Receiver")
                && e.edge_kind == EdgeKind::References
        })
        .collect();
    assert!(
        receiver_edges.is_empty(),
        "watcher.rs must emit zero References edges to jvm_tables.rs::Receiver: {receiver_edges:?}"
    );
}

#[test]
fn rust_accuracy_runner_emits_zero_unresolved_rows_for_scoped_path_prefixes() {
    use devmap_resolve::model::UnresolvedClass;

    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let rust_root = manifest_dir.parent().expect("rust/ workspace root");
    let runner_path = rust_root.join("testdata/accuracy/rust/callers/src/runner.rs");
    let runner = std::fs::read_to_string(&runner_path).expect("read runner.rs");

    let result = resolve(&[("callers/src/runner.rs", &runner)]);

    let prefix_unresolved: Vec<_> = result
        .unresolved
        .iter()
        .filter(|u| {
            u.source_file == "callers/src/runner.rs"
                && matches!(
                    u.callee_name.as_str(),
                    "handlers" | "alpha" | "beta" | "gamma" | "delta"
                )
                && matches!(
                    u.class,
                    UnresolvedClass::ModulePath | UnresolvedClass::External { .. }
                )
        })
        .collect();
    assert!(
        prefix_unresolved.is_empty(),
        "intermediate scoped-path prefixes in runner.rs must produce zero module_path or external unresolved rows: {prefix_unresolved:?}"
    );
}
