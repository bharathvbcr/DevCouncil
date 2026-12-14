//! End-to-end resolution tests for TypeScript abstract classes & interfaces,
//! Rust supertraits, and cross-file Swift extension declarer rebinding.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::model::{ResolutionResult, ResolvedEdge};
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

fn heritage_edges(result: &ResolutionResult) -> Vec<(String, EdgeKind, String)> {
    let mut edges: Vec<(String, EdgeKind, String)> = result
        .edges
        .iter()
        .filter(|e| matches!(e.edge_kind, EdgeKind::Extends | EdgeKind::Implements))
        .map(|e| {
            (
                e.source_symbol.clone(),
                e.edge_kind,
                e.target_symbol.clone(),
            )
        })
        .collect();
    edges.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| format!("{:?}", a.1).cmp(&format!("{:?}", b.1)))
            .then_with(|| a.2.cmp(&b.2))
    });
    edges
}

fn edges_from<'a>(result: &'a ResolutionResult, source: &str) -> Vec<&'a ResolvedEdge> {
    result
        .edges
        .iter()
        .filter(|e| {
            e.source_symbol == source
                && matches!(e.edge_kind, EdgeKind::Extends | EdgeKind::Implements)
        })
        .collect()
}

#[test]
fn typescript_abstract_class_emits_extends_and_implements() {
    let result = resolve(&[(
        "src/derived.ts",
        "export class Base { base(): void {} }\n\
         export interface IFace { run(): void; }\n\
         export abstract class AbsDerived extends Base implements IFace {\n\
           abstract run(): void;\n\
         }\n",
    )]);
    assert_eq!(
        heritage_edges(&result),
        vec![
            (
                "src/derived.ts::AbsDerived".to_string(),
                EdgeKind::Extends,
                "src/derived.ts::Base".to_string(),
            ),
            (
                "src/derived.ts::AbsDerived".to_string(),
                EdgeKind::Implements,
                "src/derived.ts::IFace".to_string(),
            ),
        ]
    );
}

#[test]
fn typescript_interface_extends_preserves_extends_and_ignores_same_named_const() {
    let result = resolve(&[(
        "src/iface.ts",
        "export interface IFace { id: string; }\n\
         export interface SubFace extends IFace { name: string; }\n",
    )]);
    assert_eq!(
        heritage_edges(&result),
        vec![(
            "src/iface.ts::SubFace".to_string(),
            EdgeKind::Extends,
            "src/iface.ts::IFace".to_string(),
        )]
    );

    // A TypeScript interface `extends` must not bind to a lone same-named `const`.
    let const_only = resolve(&[(
        "src/const_iface.ts",
        "export const IFace = { id: 'x' };\n\
         export interface SubFace extends IFace { name: string; }\n",
    )]);
    assert!(
        edges_from(&const_only, "src/const_iface.ts::SubFace").is_empty(),
        "interface extends must not bind to a same-named const: {:?}",
        heritage_edges(&const_only)
    );
}

#[test]
fn rust_trait_supertraits_emit_extends_and_ignore_lifetime_bounds() {
    let result = resolve(&[(
        "src/traits.rs",
        "pub trait BaseTrait { fn base(&self); }\n\
         pub trait SubTrait: BaseTrait + 'static { fn sub(&self); }\n",
    )]);
    assert_eq!(
        heritage_edges(&result),
        vec![(
            "src/traits.rs::SubTrait".to_string(),
            EdgeKind::Extends,
            "src/traits.rs::BaseTrait".to_string(),
        )]
    );
}

#[test]
fn swift_cross_file_extension_rebinds_source_symbol_to_canonical_declarer() {
    let ext_source = "extension Person: Greeter {\n\
                          func greet() -> String { name }\n\
                      }\n";
    let ext_extracted = extract_file("ext.swift", ext_source);
    assert!(
        ext_extracted
            .symbols
            .iter()
            .all(|s| s.qualified_name != "ext.swift::Person"),
        "extension file must not create a phantom ext.swift::Person symbol: {:?}",
        ext_extracted
            .symbols
            .iter()
            .map(|s| &s.qualified_name)
            .collect::<Vec<_>>()
    );
    let result = resolve(&[
        (
            "model.swift",
            "protocol Greeter { func greet() -> String }\n\
             struct Person { let name: String }\n",
        ),
        ("ext.swift", ext_source),
    ]);
    assert_eq!(
        heritage_edges(&result),
        vec![(
            "model.swift::Person".to_string(),
            EdgeKind::Implements,
            "model.swift::Greeter".to_string(),
        )],
        "cross-file Swift extension should rebind source_symbol to model.swift::Person"
    );
    assert!(
        !result.edges.iter().any(|e| {
            matches!(e.edge_kind, EdgeKind::Extends | EdgeKind::Implements)
                && (e.source_symbol == "ext.swift::Person"
                    || e.target_symbol == "ext.swift::Person")
        }),
        "no phantom ext.swift::Person heritage edge should appear"
    );
}

#[test]
fn swift_cross_file_extension_prefers_same_module_over_other_module_namesake() {
    let result = resolve(&[
        (
            "Sources/App/Greeter.swift",
            "protocol Greeter { func greet() -> String }\n",
        ),
        (
            "Sources/App/Model.swift",
            "struct Person { let name: String }\n",
        ),
        (
            "Sources/Other/Model.swift",
            "struct Person { let id: Int }\n",
        ),
        (
            "Sources/App/Ext.swift",
            "extension Person: Greeter {\n\
                 func greet() -> String { name }\n\
             }\n",
        ),
    ]);
    assert_eq!(
        heritage_edges(&result),
        vec![(
            "Sources/App/Model.swift::Person".to_string(),
            EdgeKind::Implements,
            "Sources/App/Greeter.swift::Greeter".to_string(),
        )]
    );
}

#[test]
fn swift_cross_file_extension_abstains_for_external_or_ambiguous_types() {
    let external = resolve(&[
        (
            "greeter.swift",
            "protocol Greeter { func greet() -> String }\n",
        ),
        (
            "ext.swift",
            "extension String: Greeter {\n\
                 func greet() -> String { self }\n\
             }\n",
        ),
    ]);
    assert!(
        heritage_edges(&external).is_empty(),
        "external stdlib extension must emit no phantom edge: {:?}",
        heritage_edges(&external)
    );

    let ambiguous = resolve(&[
        (
            "Sources/A/Model.swift",
            "struct Person { let name: String }\n",
        ),
        ("Sources/B/Model.swift", "struct Person { let id: Int }\n"),
        (
            "Sources/C/Ext.swift",
            "protocol Greeter { func greet() -> String }\n\
             extension Person: Greeter {\n\
                 func greet() -> String { \"hi\" }\n\
             }\n",
        ),
    ]);
    assert!(
        heritage_edges(&ambiguous).is_empty(),
        "ambiguous cross-file extension must abstain: {:?}",
        heritage_edges(&ambiguous)
    );
}
