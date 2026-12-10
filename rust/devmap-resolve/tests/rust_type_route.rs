//! Dedicated Rust type & heritage resolution route tests.
//!
//! Covers:
//! - Qualified stdlib abstention (`std::fmt::Display`, `std::sync::mpsc::Receiver`)
//! - Real-file regression checks on `devmap-cli/src/claude.rs` and `devmap-serve/src/watcher.rs`
//! - Qualified local trait impls without `use` (`crate::`, `super::`, `self::`, workspace crate, alias)
//! - `HeritageInterface` trait-only kind enforcement (never binds to `SymbolKind::Struct`)
//! - Qualified local type annotations across param, field, return, and local positions
//! - `RustOrigin::Absent` veto behavior on bare types and traits
//! - Pre-upgrade cached extraction fail-closed behavior

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction, ReferenceKind};
use devmap_resolve::model::ResolutionResult;
use devmap_resolve::Resolver;

fn resolve(files: &[(&str, &str)]) -> ResolutionResult {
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

fn edges_of_kind(result: &ResolutionResult, kind: EdgeKind) -> Vec<(String, String)> {
    let mut rows: Vec<_> = result
        .edges
        .iter()
        .filter(|e| e.edge_kind == kind)
        .map(|e| (e.source_symbol.clone(), e.target_symbol.clone()))
        .collect();
    rows.sort();
    rows.dedup();
    rows
}

#[test]
fn qualified_stdlib_display_and_receiver_abstain_even_with_global_namesakes() {
    let result = resolve(&[
        (
            "crate_a/src/lib.rs",
            r#"
pub struct Diagnostic;

impl std::fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Ok(())
    }
}

pub struct Watcher {
    field_rx: std::sync::mpsc::Receiver<()>,
}

pub fn watch(stop_rx: &std::sync::mpsc::Receiver<()>) -> std::sync::mpsc::Receiver<()> {
    let local_rx: std::sync::mpsc::Receiver<()> = make_rx();
    let _ = (stop_rx, local_rx);
    make_rx()
}

fn make_rx() -> std::sync::mpsc::Receiver<()> {
    loop {}
}
"#,
        ),
        (
            "crate_b/src/lib.rs",
            r#"
pub trait Display {}
pub struct Receiver;
pub struct Formatter;
"#,
        ),
    ]);

    let impl_edges = edges_of_kind(&result, EdgeKind::Implements);
    assert!(
        !impl_edges.iter().any(|(_, to)| to.ends_with("Display")),
        "std::fmt::Display must not bind to crate_b::Display; got {impl_edges:?}"
    );

    let ref_edges = edges_of_kind(&result, EdgeKind::References);
    assert!(
        !ref_edges
            .iter()
            .any(|(_, to)| to.ends_with("Display") || to.ends_with("Receiver")),
        "std::sync::mpsc::Receiver / std::fmt::Display must not bind to crate_b namesakes; got {ref_edges:?}"
    );
}

#[test]
fn real_claude_and_watcher_files_emit_no_false_display_or_receiver_edges() {
    let workspace_rust = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("rust/ workspace root");
    let claude_src = std::fs::read_to_string(workspace_rust.join("devmap-cli/src/claude.rs"))
        .expect("devmap-cli/src/claude.rs is readable");
    let watcher_src = std::fs::read_to_string(workspace_rust.join("devmap-serve/src/watcher.rs"))
        .expect("devmap-serve/src/watcher.rs is readable");

    let result = resolve(&[
        ("devmap-cli/src/claude.rs", &claude_src),
        ("devmap-serve/src/watcher.rs", &watcher_src),
        (
            "unrelated/src/lib.rs",
            "pub struct Display;\npub trait OtherDisplay {}\npub struct Receiver;\n",
        ),
        ("unrelated_trait/src/lib.rs", "pub trait Display {}\n"),
    ]);

    let false_display_impls: Vec<_> = result
        .edges
        .iter()
        .filter(|e| {
            e.source_symbol.starts_with("devmap-cli/src/claude.rs")
                && matches!(e.edge_kind, EdgeKind::Implements | EdgeKind::References)
                && e.target_symbol.ends_with("::Display")
        })
        .collect();
    assert!(
        false_display_impls.is_empty(),
        "devmap-cli/src/claude.rs must not emit Display edges to unrelated crates; got {false_display_impls:?}"
    );

    let false_receiver_refs: Vec<_> = result
        .edges
        .iter()
        .filter(|e| {
            e.source_symbol.starts_with("devmap-serve/src/watcher.rs")
                && matches!(e.edge_kind, EdgeKind::Implements | EdgeKind::References)
                && e.target_symbol.ends_with("::Receiver")
        })
        .collect();
    assert!(
        false_receiver_refs.is_empty(),
        "devmap-serve/src/watcher.rs must not emit Receiver edges to unrelated crates; got {false_receiver_refs:?}"
    );
}

#[test]
fn qualified_local_trait_impl_without_use_resolves_to_trait() {
    let result = resolve(&[
        ("src/lib.rs", "pub mod foo;\npub mod bar;\n"),
        (
            "src/foo.rs",
            r#"
pub trait MyTrait {}
pub trait GenericTrait<T> {}
pub mod nested {
    pub trait InnerTrait {}
}
"#,
        ),
        (
            "src/bar.rs",
            r#"
pub struct Bar;

impl crate::foo::MyTrait for Bar {}
impl crate::foo::GenericTrait<u32> for Bar {}
impl super::foo::MyTrait for Bar {}
impl crate::foo::nested::InnerTrait for Bar {}

use crate::foo as f;
pub struct Aliased;
impl f::MyTrait for Aliased {}
"#,
        ),
    ]);

    let impl_edges = edges_of_kind(&result, EdgeKind::Implements);
    assert!(
        impl_edges
            .iter()
            .any(|(from, to)| { from.ends_with("src/bar.rs::Bar") && to == "src/foo.rs::MyTrait" }),
        "expected crate::foo::MyTrait -> Implements src/foo.rs::MyTrait; got {impl_edges:?}"
    );
    assert!(
        impl_edges.iter().any(|(from, to)| {
            from.ends_with("src/bar.rs::Bar") && to == "src/foo.rs::GenericTrait"
        }),
        "expected crate::foo::GenericTrait<u32> -> Implements src/foo.rs::GenericTrait; got {impl_edges:?}"
    );
    assert!(
        impl_edges
            .iter()
            .any(|(from, to)| { from.ends_with("src/bar.rs::Bar") && to.ends_with("InnerTrait") }),
        "expected crate::foo::nested::InnerTrait -> Implements InnerTrait; got {impl_edges:?}"
    );
    assert!(
        impl_edges.iter().any(|(from, to)| {
            from.ends_with("src/bar.rs::Aliased") && to == "src/foo.rs::MyTrait"
        }),
        "expected aliased f::MyTrait -> Implements src/foo.rs::MyTrait; got {impl_edges:?}"
    );
}

#[test]
fn heritage_interface_never_binds_to_struct_symbol() {
    let result = resolve(&[
        ("src/lib.rs", "pub mod foo;\npub mod bar;\n"),
        ("src/foo.rs", "pub struct NotATrait;\n"),
        (
            "src/bar.rs",
            r#"
use crate::foo::NotATrait;
pub struct Bar;
pub struct Baz;

impl crate::foo::NotATrait for Bar {}
impl NotATrait for Baz {}
"#,
        ),
    ]);

    let impl_edges = edges_of_kind(&result, EdgeKind::Implements);
    assert!(
        !impl_edges.iter().any(|(_, to)| to.ends_with("NotATrait")),
        "HeritageInterface must only accept SymbolKind::Trait, never SymbolKind::Struct; got {impl_edges:?}"
    );
}

#[test]
fn qualified_local_type_annotations_resolve_across_all_positions() {
    let result = resolve(&[
        ("crate_a/src/lib.rs", "pub mod foo;\npub mod use_site;\n"),
        ("crate_a/src/foo.rs", "pub struct Item;\n"),
        (
            "crate_a/src/use_site.rs",
            r#"
pub struct Holder {
    field_item: crate::foo::Item,
}

pub fn process(param_item: &crate::foo::Item) -> crate::foo::Item {
    let local_item: crate::foo::Item = make();
    let _ = (param_item, local_item);
    make()
}

fn make() -> crate::foo::Item {
    loop {}
}
"#,
        ),
        ("crate_b/src/lib.rs", "pub struct Item;\n"),
    ]);

    let ref_edges: Vec<_> = result
        .edges
        .iter()
        .filter(|e| {
            e.edge_kind == EdgeKind::References
                && e.source_symbol.starts_with("crate_a/src/use_site.rs")
                && e.target_symbol.ends_with("::Item")
        })
        .collect();

    assert!(
        !ref_edges.is_empty(),
        "expected crate::foo::Item references to resolve"
    );
    assert!(
        ref_edges
            .iter()
            .all(|e| e.target_symbol == "crate_a/src/foo.rs::Item"),
        "all crate::foo::Item references must resolve to crate_a/src/foo.rs::Item, never crate_b; got {ref_edges:?}"
    );
    // Holder field + process param + process return + process local + make return >= 4 distinct sites
    assert!(
        ref_edges.len() >= 4,
        "expected param, field, return, and local references to resolve; got {}",
        ref_edges.len()
    );
}

#[test]
fn bare_rust_type_or_trait_with_absent_origin_declines_unique_global() {
    let result = resolve(&[
        (
            "crate_a/src/lib.rs",
            r#"
pub struct Caller;
impl GhostTrait for Caller {}
pub fn accept(_x: GhostType) {}
"#,
        ),
        (
            "crate_b/src/lib.rs",
            r#"
pub trait GhostTrait {}
pub struct GhostType;
"#,
        ),
    ]);

    let bad_edges: Vec<_> = result
        .edges
        .iter()
        .filter(|e| {
            e.source_symbol.starts_with("crate_a/src/lib.rs")
                && (e.target_symbol.ends_with("GhostTrait")
                    || e.target_symbol.ends_with("GhostType"))
        })
        .collect();
    assert!(
        bad_edges.is_empty(),
        "bare unimported Rust types/traits with RustOrigin::Absent must decline UniqueGlobal; got {bad_edges:?}"
    );
}

#[test]
fn pre_upgrade_cached_extraction_fails_closed_instead_of_unique_global() {
    let mut stale = extract_file(
        "crate_a/src/lib.rs",
        r#"
pub struct Diagnostic;
impl std::fmt::Display for Diagnostic {}
pub fn watch(_rx: &std::sync::mpsc::Receiver<()>) {}
"#,
    );
    // Simulate a pre-upgrade cached extraction (facts_version = 2) that stripped
    // heritage qualifiers and omitted TypeQualifier records.
    if let Some(macros) = stale
        .rust_scope_facts
        .as_mut()
        .and_then(|f| f.macros.as_mut())
    {
        macros.facts_version = 2;
    }
    for r in &mut stale.references {
        if r.kind == ReferenceKind::HeritageInterface {
            r.receiver_expr = None;
        }
    }
    stale
        .references
        .retain(|r| r.kind != ReferenceKind::TypeQualifier);

    let other = extract_file(
        "crate_b/src/lib.rs",
        "pub trait Display {}\npub struct Receiver;\n",
    );

    let result = resolve_extractions(&[stale, other]);
    let false_edges: Vec<_> = result
        .edges
        .iter()
        .filter(|e| {
            e.source_symbol.starts_with("crate_a/src/lib.rs")
                && (e.target_symbol.ends_with("Display") || e.target_symbol.ends_with("Receiver"))
        })
        .collect();
    assert!(
        false_edges.is_empty(),
        "pre-upgrade cached extractions must fail closed instead of falling through to UniqueGlobal; got {false_edges:?}"
    );
}
