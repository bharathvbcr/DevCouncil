//! Rust path qualifier preservation in heritage clauses and `TypeQualifier`
//! records across parameter, field, return, and local type positions.

use devmap_extract::extract_file;
use devmap_extract::model::{ReferenceKind, RUST_MACRO_FACTS_VERSION};

#[test]
fn rust_impl_trait_preserves_module_qualifiers_on_receiver_expr() {
    let source = r#"
pub struct Diagnostic;
pub struct Bar;

impl std::fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Ok(())
    }
}

impl crate::foo::MyTrait for Bar {}
impl crate::foo::GenericTrait<u32> for Bar {}
impl ::other_crate::api::Service for Bar {}
impl LocalTrait for Bar {}
"#;
    let ext = extract_file("src/lib.rs", source);
    let heritage: Vec<(&str, Option<&str>)> = ext
        .references
        .iter()
        .filter(|r| r.kind == ReferenceKind::HeritageInterface)
        .map(|r| (r.name.as_str(), r.receiver_expr.as_deref()))
        .collect();

    assert!(
        heritage.contains(&("Display", Some("std::fmt"))),
        "expected Display with qualifier std::fmt; got {heritage:?}"
    );
    assert!(
        heritage.contains(&("MyTrait", Some("crate::foo"))),
        "expected MyTrait with qualifier crate::foo; got {heritage:?}"
    );
    assert!(
        heritage.contains(&("GenericTrait", Some("crate::foo"))),
        "expected GenericTrait with qualifier crate::foo; got {heritage:?}"
    );
    assert!(
        heritage.contains(&("Service", Some("::other_crate::api"))),
        "expected Service with qualifier ::other_crate::api; got {heritage:?}"
    );
    assert!(
        heritage.contains(&("LocalTrait", None)),
        "expected unqualified LocalTrait with receiver_expr None; got {heritage:?}"
    );
}

#[test]
fn rust_type_qualifiers_emitted_across_param_field_return_and_local_positions() {
    let source = r#"
pub struct Watcher {
    stop_rx: std::sync::mpsc::Receiver<()>,
    item: crate::foo::Bar,
}

pub fn watch(
    stop_rx: &std::sync::mpsc::Receiver<()>,
    sink: &dyn std::fmt::Display,
) -> std::fmt::Result {
    let local_item: crate::foo::Bar = make_bar();
    let _ = (stop_rx, sink, local_item);
    Ok(())
}

pub trait Runner {
    fn run(&self, rx: std::sync::mpsc::Receiver<()>) -> crate::foo::Output;
}
"#;
    let ext = extract_file("src/watcher.rs", source);

    let type_qualifiers: Vec<(&str, Option<&str>, usize)> = ext
        .references
        .iter()
        .filter(|r| r.kind == ReferenceKind::TypeQualifier)
        .map(|r| (r.name.as_str(), r.assigned_to.as_deref(), r.span.start_byte))
        .collect();

    // Helper: assert at least `expected_count` TypeQualifier records with `expected_qual`
    // (and optional `assigned_to`).
    let count_tq = |expected_qual: &str, expected_assigned: Option<&str>| -> usize {
        type_qualifiers
            .iter()
            .filter(|(qual, assigned, _)| *qual == expected_qual && *assigned == expected_assigned)
            .count()
    };

    // Field position: `stop_rx: std::sync::mpsc::Receiver<()>` and `item: crate::foo::Bar`
    // Parameter position: `stop_rx: &std::sync::mpsc::Receiver<()>` and `sink: &dyn std::fmt::Display`
    assert_eq!(
        count_tq("std::sync::mpsc", Some("stop_rx")),
        2,
        "expected TypeQualifier for field `stop_rx` and param `stop_rx`; got {type_qualifiers:?}"
    );
    assert_eq!(
        count_tq("crate::foo", Some("item")),
        1,
        "expected TypeQualifier for field `item`; got {type_qualifiers:?}"
    );
    assert_eq!(
        count_tq("std::fmt", Some("sink")),
        1,
        "expected TypeQualifier for param `sink: &dyn std::fmt::Display`; got {type_qualifiers:?}"
    );
    // Return position: `-> std::fmt::Result` on fn and `-> crate::foo::Output` on trait method
    assert_eq!(
        count_tq("std::fmt", None),
        1,
        "expected TypeQualifier for return type `-> std::fmt::Result`; got {type_qualifiers:?}"
    );
    assert_eq!(
        count_tq("crate::foo", None),
        1,
        "expected TypeQualifier for trait return type `-> crate::foo::Output`; got {type_qualifiers:?}"
    );
    // Local `let` annotation position: `let local_item: crate::foo::Bar = make_bar();`
    assert_eq!(
        count_tq("crate::foo", Some("local_item")),
        1,
        "expected TypeQualifier for local `local_item`; got {type_qualifiers:?}"
    );
    // Every AST `Type` leaf for `Receiver` carries `receiver_expr: Some("std::sync::mpsc")`
    // or is paired with a `TypeQualifier` via `assigned_to`.
    let receiver_types: Vec<_> = ext
        .references
        .iter()
        .filter(|r| r.kind == ReferenceKind::Type && r.name == "Receiver")
        .collect();
    assert!(
        receiver_types.len() >= 3,
        "expected Receiver Type references across field, fn param, and trait param; got {receiver_types:?}"
    );
    assert!(
        receiver_types.iter().all(|r| {
            r.receiver_expr.as_deref() == Some("std::sync::mpsc")
                || r.assigned_to.as_deref() == Some("stop_rx")
        }),
        "every Receiver Type reference must carry std::sync::mpsc provenance; got {receiver_types:?}"
    );
}

#[test]
fn rust_extraction_records_current_qualifier_facts_version() {
    let ext = extract_file("src/lib.rs", "pub struct S;\n");
    let facts_version = ext
        .rust_scope_facts
        .as_ref()
        .and_then(|f| f.macros.as_ref())
        .map(|m| m.facts_version);
    const { assert!(RUST_MACRO_FACTS_VERSION >= 3) };
    assert_eq!(facts_version, Some(RUST_MACRO_FACTS_VERSION));
}
