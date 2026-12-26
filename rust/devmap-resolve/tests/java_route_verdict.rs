//! The Java route verdict (design note `cstyle-import-using-lookup-rules.md`,
//! J-R1..J-R5 and J-T1; Fable rulings Q1, Q4, Q5).
//!
//! A bare Java call reaches a method through the enclosing-type chain or a static
//! import, and a type through an import or its own package. An in-repo
//! declaration that merely shares the spelling is never the answer. Every expected
//! edge in this file was checked against javac/javap in
//! `docs/devmap/design/probes/cstyle-import-using/java` (probe ids in comments);
//! the B-numbers are the DevMap baseline cases of
//! `docs/devmap/design/probes/cstyle-import-using/baseline`.
//!
//! Each of B1, B2, B7, B8, B9 and B11 fails on `dbd0193a` (the baseline run
//! records the wrong or missing edge); the others pin the rules that must not
//! move.

use devmap_extract::extract_file;
use devmap_extract::model::Confidence;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::model::{Resolution, ResolutionResult};
use devmap_resolve::Resolver;

fn resolve_extractions(extractions: &[Extraction]) -> ResolutionResult {
    let mut resolver = Resolver::new();
    resolver.index_extractions(extractions);
    resolver.resolve_all(extractions).expect("resolve")
}

fn resolve(files: &[(&str, &str)]) -> ResolutionResult {
    let extractions: Vec<Extraction> = files.iter().map(|(p, s)| extract_file(p, s)).collect();
    resolve_extractions(&extractions)
}

/// `(kind, source symbol, target symbol, confidence, resolution label)`.
fn edges(result: &ResolutionResult) -> Vec<(EdgeKind, String, String, Confidence, String)> {
    let mut rows: Vec<_> = result
        .edges
        .iter()
        .filter(|e| !matches!(e.edge_kind, EdgeKind::Contains))
        .map(|e| {
            (
                e.edge_kind,
                e.source_symbol.clone(),
                e.target_symbol.clone(),
                e.confidence,
                e.resolution
                    .as_ref()
                    .map_or("none", |r| r.kind().label())
                    .to_string(),
            )
        })
        .collect();
    rows.sort_by(|a, b| (&a.1, &a.2).cmp(&(&b.1, &b.2)));
    rows
}

/// An edge of `kind` from a symbol starting `from` to a symbol starting `to`.
fn has(result: &ResolutionResult, kind: EdgeKind, from: &str, to: &str) -> bool {
    result.edges.iter().any(|e| {
        e.edge_kind == kind && e.source_symbol.starts_with(from) && e.target_symbol.starts_with(to)
    })
}

/// Any edge, of any kind, from `from` into the file `to_file`.
fn reaches(result: &ResolutionResult, from: &str, to_file: &str) -> bool {
    result.edges.iter().any(|e| {
        !matches!(e.edge_kind, EdgeKind::Contains)
            && e.source_symbol.starts_with(from)
            && e.target_file == to_file
    })
}

fn reasons(result: &ResolutionResult) -> Vec<String> {
    result
        .unresolved
        .iter()
        .filter_map(|row| match row.resolution.as_ref() {
            Resolution::Unresolved { reason } if reason.starts_with("java:") => {
                Some(reason.clone())
            }
            _ => None,
        })
        .collect()
}

const TEXT: &str = "package p;\npublic class Text {\n  public static String single(String s) { return s; }\n  public static String other(String s) { return s; }\n}\n";

// ----------------------------------------------------------------- J-R5 no route

/// B1 / J0: another package's method is not reachable by a bare name.
#[test]
fn b1_a_bare_call_with_no_route_binds_nothing() {
    let user = "package q;\npublic class Use {\n  String g(String s) { return single(s); }\n}\n";
    let r = resolve(&[("p/Text.java", TEXT), ("q/Use.java", user)]);
    assert!(
        !reaches(&r, "q/Use.java", "p/Text.java"),
        "{:#?}",
        edges(&r)
    );
    assert!(
        reasons(&r)
            .iter()
            .any(|reason| reason.contains("no route names method \"single\"")),
        "the abstention names its shape: {:?}",
        reasons(&r)
    );
}

/// B7: an unrelated import does not make an unrelated name reachable.
#[test]
fn b7_an_import_of_another_name_is_not_a_route_for_this_one() {
    let user = "package q;\nimport static lib.Ext.capitalize;\npublic class Use {\n  String g(String s) { return capitalize(s) + other(s); }\n}\n";
    let r = resolve(&[("p/Text.java", TEXT), ("q/Use.java", user)]);
    assert!(
        !reaches(&r, "q/Use.java", "p/Text.java"),
        "{:#?}",
        edges(&r)
    );
}

// ------------------------------------------------- J-R2 single static import

/// B2 / J1: `import static lib.Ext.single` names `lib.Ext.single`, outside the
/// scanned root; the in-repo `Text.single` is not it.
#[test]
fn b2_a_single_static_import_of_an_external_class_binds_no_namesake() {
    let user = "package q;\nimport static lib.Ext.single;\npublic class Use {\n  String g(String s) { return single(s); }\n}\n";
    let r = resolve(&[("p/Text.java", TEXT), ("q/Use.java", user)]);
    assert!(
        !reaches(&r, "q/Use.java", "p/Text.java"),
        "{:#?}",
        edges(&r)
    );
    assert!(
        reasons(&r).iter().any(|reason| reason
            .contains("static import lib.Ext.single names a declaration outside the index")),
        "{:?}",
        reasons(&r)
    );
}

/// B4 / J2: `import static p.Text.single` binds the in-repo method, through the
/// import (ImportScoped), not through a name count.
#[test]
fn b4_a_single_static_import_of_an_in_repo_class_binds_through_the_import() {
    let user = "package q;\nimport static p.Text.single;\npublic class Use {\n  String g(String s) { return single(s); }\n}\n";
    let r = resolve(&[("p/Text.java", TEXT), ("q/Use.java", user)]);
    let found: Vec<_> = edges(&r)
        .into_iter()
        .filter(|e| e.0 == EdgeKind::Calls && e.2 == "p/Text.java::Text.single")
        .collect();
    assert_eq!(found.len(), 1, "{:#?}", edges(&r));
    assert_eq!(found[0].4, "ImportScoped", "{:?}", found[0]);
}

/// J5a, J5b: a single static import beats an on-demand one, in either order.
#[test]
fn j5_a_single_static_import_beats_a_static_on_demand_import() {
    let ext2 = "package p;\npublic class Other {\n  public static String single(String s) { return s; }\n}\n";
    let a = "package q;\nimport static p.Other.*;\nimport static p.Text.single;\npublic class Use {\n  String g(String s) { return single(s); }\n}\n";
    let b = "package q;\nimport static p.Text.*;\nimport static p.Other.single;\npublic class Use {\n  String g(String s) { return single(s); }\n}\n";
    let ra = resolve(&[
        ("p/Text.java", TEXT),
        ("p/Other.java", ext2),
        ("q/Use.java", a),
    ]);
    assert!(
        has(
            &ra,
            EdgeKind::Calls,
            "q/Use.java::Use.g",
            "p/Text.java::Text.single"
        ),
        "{:#?}",
        edges(&ra)
    );
    assert!(
        !reaches(&ra, "q/Use.java", "p/Other.java"),
        "{:#?}",
        edges(&ra)
    );
    let rb = resolve(&[
        ("p/Text.java", TEXT),
        ("p/Other.java", ext2),
        ("q/Use.java", b),
    ]);
    assert!(
        has(
            &rb,
            EdgeKind::Calls,
            "q/Use.java::Use.g",
            "p/Other.java::Other.single"
        ),
        "{:#?}",
        edges(&rb)
    );
    assert!(
        !reaches(&rb, "q/Use.java", "p/Text.java"),
        "{:#?}",
        edges(&rb)
    );
}

// ------------------------------------------------- J-R3 static on-demand import

/// B8 / J4: `import static p.Text.*` binds the in-repo method. On `dbd0193a` the
/// star was filed as an unindexed import and vetoed the true edge.
#[test]
fn b8_a_static_on_demand_import_of_an_in_repo_class_binds() {
    let user = "package q;\nimport static p.Text.*;\npublic class Use {\n  String g(String s) { return single(s); }\n}\n";
    let r = resolve(&[("p/Text.java", TEXT), ("q/Use.java", user)]);
    assert!(
        has(
            &r,
            EdgeKind::Calls,
            "q/Use.java::Use.g",
            "p/Text.java::Text.single"
        ),
        "{:#?}",
        edges(&r)
    );
}

/// B3 / J3: a static on-demand import of an external class abstains: it may
/// supply the name.
#[test]
fn b3_a_static_on_demand_import_of_an_external_class_abstains() {
    let user = "package q;\nimport static lib.Ext.*;\npublic class Use {\n  String g(String s) { return single(s); }\n}\n";
    let r = resolve(&[("p/Text.java", TEXT), ("q/Use.java", user)]);
    assert!(
        !reaches(&r, "q/Use.java", "p/Text.java"),
        "{:#?}",
        edges(&r)
    );
    assert!(
        reasons(&r).iter().any(
            |reason| reason.contains("static on-demand import names a class outside the index")
        ),
        "{:?}",
        reasons(&r)
    );
}

/// J5c: two in-repo static on-demand sources that both declare the name tie
/// (javac: "reference to single is ambiguous", or merged overloads that the
/// call's missing arity cannot choose between).
#[test]
fn j5_two_static_on_demand_sources_declaring_the_name_abstain() {
    let ext2 = "package p;\npublic class Other {\n  public static String single(String s) { return s; }\n}\n";
    let user = "package q;\nimport static p.Text.*;\nimport static p.Other.*;\npublic class Use {\n  String g(String s) { return single(s); }\n}\n";
    let r = resolve(&[
        ("p/Text.java", TEXT),
        ("p/Other.java", ext2),
        ("q/Use.java", user),
    ]);
    assert!(
        !reaches(&r, "q/Use.java", "p/Text.java"),
        "{:#?}",
        edges(&r)
    );
    assert!(
        !reaches(&r, "q/Use.java", "p/Other.java"),
        "{:#?}",
        edges(&r)
    );
}

/// An unindexed static on-demand import beside an in-repo one: the unindexed class
/// may declare an overload (J5d), so the in-repo candidate is not bound.
#[test]
fn j5_an_unindexed_static_on_demand_import_beside_an_in_repo_one_abstains() {
    let user = "package q;\nimport static p.Text.*;\nimport static lib.Ext.*;\npublic class Use {\n  String g(String s) { return single(s); }\n}\n";
    let r = resolve(&[("p/Text.java", TEXT), ("q/Use.java", user)]);
    assert!(
        !reaches(&r, "q/Use.java", "p/Text.java"),
        "{:#?}",
        edges(&r)
    );
}

// ------------------------------------------- J-R1 enclosing chain and inheritance

/// J7: a method inherited from an in-repo supertype is the call, and a static
/// import of the same name is not consulted.
#[test]
fn j7_an_inherited_in_repo_method_shadows_a_static_import() {
    let base = "package p;\npublic class Base {\n  public static String single(String s) { return s; }\n}\n";
    let user = "package q;\nimport static lib.Ext.single;\npublic class Use extends p.Base {\n  String g(String s) { return single(s); }\n}\n";
    let r = resolve(&[("p/Base.java", base), ("q/Use.java", user)]);
    let found: Vec<_> = edges(&r)
        .into_iter()
        .filter(|e| e.0 == EdgeKind::Calls && e.2 == "p/Base.java::Base.single")
        .collect();
    assert_eq!(found.len(), 1, "{:#?}", edges(&r));
    assert_eq!(found[0].4, "ReceiverType", "{:?}", found[0]);
}

/// A supertype outside the index may declare the name, so the in-repo namesake
/// of another class is not bound. Counted as its own shape.
#[test]
fn an_external_supertype_in_the_chain_makes_the_call_ambiguous_and_is_counted() {
    let user = "package q;\npublic class Use extends lib.Base {\n  String g(String s) { return single(s); }\n}\n";
    let r = resolve(&[("p/Text.java", TEXT), ("q/Use.java", user)]);
    assert!(
        !reaches(&r, "q/Use.java::Use.g", "p/Text.java"),
        "{:#?}",
        edges(&r)
    );
    assert!(
        reasons(&r)
            .iter()
            .any(|reason| reason.contains("a supertype outside the index")),
        "{:?}",
        reasons(&r)
    );
}

/// J6a: the class's own method wins over a static import of the same name.
#[test]
fn j6_the_enclosing_classs_own_method_shadows_a_static_import() {
    let user = "package q;\nimport static lib.Ext.single;\npublic class Use {\n  static String single(String s) { return s; }\n  String g(String s) { return single(s); }\n}\n";
    let r = resolve(&[("p/Text.java", TEXT), ("q/Use.java", user)]);
    assert!(
        has(
            &r,
            EdgeKind::Calls,
            "q/Use.java::Use.g",
            "q/Use.java::Use.single"
        ),
        "{:#?}",
        edges(&r)
    );
    assert!(
        !reaches(&r, "q/Use.java", "p/Text.java"),
        "{:#?}",
        edges(&r)
    );
}

// ------------------------------------------------------------- J-T1 types

/// B9 / J9g: `import lib.Repo` names a class outside the root. On `dbd0193a` the
/// unique-basename stem rung turned it into an `Imports` edge and a `Calls` edge
/// to the in-repo `p/Repo.java` at 1.0.
#[test]
fn b9_a_single_type_import_of_an_external_class_never_binds_the_in_repo_namesake() {
    let repo = "package p;\npublic class Repo { }\n";
    let user = "package q;\nimport lib.Repo;\npublic class Use {\n  Object g() { return new Repo(); }\n}\n";
    let r = resolve(&[("p/Repo.java", repo), ("q/Use.java", user)]);
    assert!(
        !reaches(&r, "q/Use.java", "p/Repo.java"),
        "{:#?}",
        edges(&r)
    );
}

/// B12 / J9a-like: `import p.Repo` binds, through the import.
#[test]
fn b12_a_single_type_import_of_an_in_repo_class_binds() {
    let repo = "package p;\npublic class Repo { }\n";
    let user =
        "package q;\nimport p.Repo;\npublic class Use {\n  Object g() { return new Repo(); }\n}\n";
    let r = resolve(&[("p/Repo.java", repo), ("q/Use.java", user)]);
    assert!(
        has(
            &r,
            EdgeKind::Calls,
            "q/Use.java::Use.g",
            "p/Repo.java::Repo"
        ),
        "{:#?}",
        edges(&r)
    );
    assert!(
        has(&r, EdgeKind::Imports, "q/Use.java", "p/Repo.java"),
        "{:#?}",
        edges(&r)
    );
}

/// B11 / J9f: a type of another package with no import is not reachable. On
/// `dbd0193a` the global rung bound both the constructor call and the type
/// reference at 0.9.
#[test]
fn b11_a_type_of_another_package_without_an_import_binds_nothing() {
    let repo = "package p;\npublic class Repo { }\n";
    let user = "package q;\npublic class Use {\n  Object g() { return new Repo(); }\n}\n";
    let r = resolve(&[("p/Repo.java", repo), ("q/Use.java", user)]);
    assert!(
        !reaches(&r, "q/Use.java", "p/Repo.java"),
        "{:#?}",
        edges(&r)
    );
    assert!(
        reasons(&r)
            .iter()
            .any(|reason| reason.contains("no route names type \"Repo\"")),
        "{:?}",
        reasons(&r)
    );
}

/// J9b: a type-on-demand import of an external package loses to the same package.
#[test]
fn j9b_the_same_package_beats_a_type_on_demand_import() {
    let repo = "package p;\npublic class Repo { }\n";
    let user =
        "package p;\nimport lib.*;\npublic class Use {\n  Object g() { return new Repo(); }\n}\n";
    let r = resolve(&[("p/Repo.java", repo), ("p/Use.java", user)]);
    assert!(
        has(
            &r,
            EdgeKind::Calls,
            "p/Use.java::Use.g",
            "p/Repo.java::Repo"
        ),
        "{:#?}",
        edges(&r)
    );
}

/// B10: with no same-package type, a type-on-demand import of an external package
/// may supply the type: abstain.
#[test]
fn b10_a_type_on_demand_import_of_an_external_package_abstains() {
    let repo = "package p;\npublic class Repo { }\n";
    let user =
        "package q;\nimport lib.*;\npublic class Use {\n  Object g() { return new Repo(); }\n}\n";
    let r = resolve(&[("p/Repo.java", repo), ("q/Use.java", user)]);
    assert!(
        !reaches(&r, "q/Use.java", "p/Repo.java"),
        "{:#?}",
        edges(&r)
    );
}

// ------------------------------------------------ the default (unnamed) package

/// Files with no `package` header share the unnamed package: a same-package type
/// and an inherited method bind there, and still no further.
#[test]
fn the_unnamed_package_binds_its_own_types_and_inherited_methods() {
    let base = "public class Base {\n  static String helper(String s) { return s; }\n}\n";
    let repo = "public class Repo { }\n";
    let user = "public class Use extends Base {\n  Object g(String s) { helper(s); return new Repo(); }\n}\n";
    let r = resolve(&[("Base.java", base), ("Repo.java", repo), ("Use.java", user)]);
    assert!(
        has(
            &r,
            EdgeKind::Calls,
            "Use.java::Use.g",
            "Base.java::Base.helper"
        ),
        "{:#?}",
        edges(&r)
    );
    assert!(
        has(&r, EdgeKind::Calls, "Use.java::Use.g", "Repo.java::Repo"),
        "{:#?}",
        edges(&r)
    );
    // The card's repro shape: a default-package file importing statically from a
    // library, with an unrelated in-repo `single`.
    let text = "public class Text {\n  static String single(String s) { return s; }\n}\n";
    let user2 = "import static org.apache.commons.lang3.StringUtils.single;\npublic class Use2 {\n  String g(String s) { return single(s); }\n}\n";
    let r2 = resolve(&[("Text.java", text), ("Use2.java", user2)]);
    assert!(!reaches(&r2, "Use2.java", "Text.java"), "{:#?}", edges(&r2));
}

// ----------------------------------------------- fail closed on an old payload

/// An extraction from before extract-v98 M1 has `import static` with no member in
/// `imported_names`: what the import names is unknown, so even a name it would
/// have bound abstains, and the reason says why.
#[test]
fn a_payload_without_the_static_import_member_fails_closed() {
    let user = "package q;\nimport static p.Text.single;\npublic class Use {\n  String g(String s) { return single(s); }\n}\n";
    let mut extractions: Vec<Extraction> = vec![
        extract_file("p/Text.java", TEXT),
        extract_file("q/Use.java", user),
    ];
    // Sanity: with the member present, the edge binds.
    let bound = resolve_extractions(&extractions);
    assert!(
        has(
            &bound,
            EdgeKind::Calls,
            "q/Use.java::Use.g",
            "p/Text.java::Text.single"
        ),
        "{:#?}",
        edges(&bound)
    );
    for import in &mut extractions[1].imports {
        import.imported_names.clear();
    }
    let old = resolve_extractions(&extractions);
    assert!(
        !reaches(&old, "q/Use.java::Use.g", "p/Text.java"),
        "{:#?}",
        edges(&old)
    );
    assert!(
        reasons(&old)
            .iter()
            .any(|reason| reason.contains("before extract-v98 M1")),
        "{:?}",
        reasons(&old)
    );
}

/// A secret file keeps a statement up to its first comment. The members the
/// extractor read still bind, and without them the file abstains.
#[test]
fn a_static_import_with_a_comment_binds_in_a_secret_file() {
    for (path, named) in [
        ("q/Use.java", "single"),
        ("secrets/Use.java", "single"),
        ("q/Use.java", "*"),
        ("secrets/Use.java", "*"),
    ] {
        let user = format!("package q;\nimport static /* why */ p.Text.{named};\npublic class Use {{\n  String g(String s) {{ return single(s); }}\n}}\n");
        let mut extractions: Vec<Extraction> =
            vec![extract_file("p/Text.java", TEXT), extract_file(path, &user)];
        let kept = extractions[1].imports[0].raw_import.contains("p.Text");
        assert_eq!(kept, path == "q/Use.java", "premise");
        let from = format!("{path}::Use.g");
        let bound = resolve_extractions(&extractions);
        assert!(
            has(&bound, EdgeKind::Calls, &from, "p/Text.java::Text.single"),
            "{path} {named}: {:#?}",
            edges(&bound)
        );
        extractions[1].imports[0].imported_names.clear();
        let old = resolve_extractions(&extractions);
        assert!(!reaches(&old, &from, "p/Text.java"), "{:#?}", edges(&old));
        assert!(
            reasons(&old)
                .iter()
                .any(|reason| reason.contains("before extract-v98 M1")),
            "{path} {named}: {:?}",
            reasons(&old)
        );
    }
}

// ---------------------------------------------------------- what must not move

/// Kotlin keeps the global-namesake rung: nothing in this change touches it.
#[test]
fn kotlin_bare_calls_are_unchanged() {
    let lib = "package a\n\nfun single(s: String): String = s\n";
    let user = "package b\n\nfun g(s: String): String = single(s)\n";
    let r = resolve(&[("a/Lib.kt", lib), ("b/Use.kt", user)]);
    let found: Vec<_> = edges(&r)
        .into_iter()
        .filter(|e| e.0 == EdgeKind::Calls && e.2.starts_with("a/Lib.kt"))
        .collect();
    assert_eq!(found.len(), 1, "{:#?}", edges(&r));
    assert_eq!(found[0].4, "UniqueGlobal", "{:?}", found[0]);
}

// ------------------------------------------------ review findings (C2, C3, N4, N5)

/// The resolution carried by the first edge of `kind` from a symbol starting `from`
/// to one starting `to`.
fn resolution_of(
    result: &ResolutionResult,
    kind: EdgeKind,
    from: &str,
    to: &str,
) -> Option<Resolution> {
    result
        .edges
        .iter()
        .find(|e| {
            e.edge_kind == kind
                && e.source_symbol.starts_with(from)
                && e.target_symbol.starts_with(to)
        })
        .and_then(|e| e.resolution.as_deref().cloned())
}

const BASE: &str =
    "package p;\npublic class Base {\n  public static String single(String s) { return s; }\n}\n";
const REPO: &str = "package p;\npublic class Repo { }\n";

/// C2: a supertype written with its package (`extends p.Base`) is a heritage edge.
/// The route verdict used to cut the spelling to `Base` and ask a bare-name question
/// of a file in package `q`, so base's `UniqueGlobal` heritage edge was lost.
#[test]
fn c2_a_qualified_supertype_with_no_import_keeps_its_heritage_edge() {
    let user = "package q;\npublic class Use extends p.Base { }\n";
    let r = resolve(&[("p/Base.java", BASE), ("q/Use.java", user)]);
    assert!(
        has(
            &r,
            EdgeKind::Extends,
            "q/Use.java::Use",
            "p/Base.java::Base"
        ),
        "{:#?}",
        edges(&r)
    );
}

/// C2: the same for an interface and for a nested qualified name.
#[test]
fn c2_a_qualified_interface_and_a_qualified_nested_type_keep_their_edges() {
    let iface = "package p;\npublic interface Shape { }\n";
    let outer = "package p;\npublic class Outer {\n  public static class Inner { }\n}\n";
    let user = "package q;\npublic class Use implements p.Shape {\n  p.Outer.Inner field;\n}\n";
    let r = resolve(&[
        ("p/Shape.java", iface),
        ("p/Outer.java", outer),
        ("q/Use.java", user),
    ]);
    assert!(
        has(
            &r,
            EdgeKind::Implements,
            "q/Use.java::Use",
            "p/Shape.java::Shape"
        ),
        "{:#?}",
        edges(&r)
    );
    assert!(
        has(
            &r,
            EdgeKind::References,
            "q/Use.java::Use",
            "p/Outer.java::Outer.Inner"
        ),
        "{:#?}",
        edges(&r)
    );
}

/// C2: a qualified field type (`p.Repo r;`) reaches the class.
#[test]
fn c2_a_qualified_type_use_with_no_import_keeps_its_edge() {
    let user =
        "package q;\npublic class Use {\n  p.Repo r;\n  Object g() { return new p.Repo(); }\n}\n";
    let r = resolve(&[("p/Repo.java", REPO), ("q/Use.java", user)]);
    assert!(
        reaches(&r, "q/Use.java::Use", "p/Repo.java"),
        "{:#?}",
        edges(&r)
    );
    assert!(
        reaches(&r, "q/Use.java::Use.g", "p/Repo.java"),
        "{:#?}",
        edges(&r)
    );
}

/// C2: a qualifier that names another package is not the in-repo namesake: the
/// spelling is `lib.Repo`, so `p.Repo` is not it.
#[test]
fn c2_a_qualified_type_of_another_package_binds_no_namesake() {
    let user = "package q;\npublic class Use extends lib.Repo { }\n";
    let r = resolve(&[("p/Repo.java", REPO), ("q/Use.java", user)]);
    assert!(
        !reaches(&r, "q/Use.java", "p/Repo.java"),
        "{:#?}",
        edges(&r)
    );
}

/// C3: a bare call that an in-repo supertype answers is `ReceiverType`, whatever
/// static imports the file also has. The static-import label (and its
/// `imported_from`) used to be put on every bind that was not in the same file.
#[test]
fn c3_an_inherited_method_is_receiver_type_beside_a_static_on_demand_import() {
    let user = "package q;\nimport static lib.Ext.*;\npublic class Use extends p.Base {\n  String g(String s) { return single(s); }\n}\n";
    let r = resolve(&[("p/Base.java", BASE), ("q/Use.java", user)]);
    let found = resolution_of(
        &r,
        EdgeKind::Calls,
        "q/Use.java::Use.g",
        "p/Base.java::Base.single",
    );
    assert!(
        matches!(found, Some(Resolution::ReceiverType { .. })),
        "{found:?}\n{:#?}",
        edges(&r)
    );
}

/// C3: the same, with an in-repo static on-demand import that does not declare the name.
#[test]
fn c3_an_inherited_method_beside_an_in_repo_static_star_import_is_not_import_scoped() {
    let other = "package p;\npublic class Other {\n  public static String different(String s) { return s; }\n}\n";
    let user = "package q;\nimport static p.Other.*;\npublic class Use extends p.Base {\n  String g(String s) { return single(s); }\n}\n";
    let r = resolve(&[
        ("p/Base.java", BASE),
        ("p/Other.java", other),
        ("q/Use.java", user),
    ]);
    let found = resolution_of(
        &r,
        EdgeKind::Calls,
        "q/Use.java::Use.g",
        "p/Base.java::Base.single",
    );
    assert!(
        matches!(found, Some(Resolution::ReceiverType { .. })),
        "{found:?}\n{:#?}",
        edges(&r)
    );
}

/// C3: a bind through a static on-demand import names the import that supplied it,
/// not the first static star of the file.
#[test]
fn c3_a_static_star_bind_names_the_star_that_supplied_the_method() {
    let other = "package p;\npublic class Other {\n  public static String different(String s) { return s; }\n}\n";
    let user = "package q;\nimport static p.Other.*;\nimport static p.Text.*;\npublic class Use {\n  String g(String s) { return single(s); }\n}\n";
    let r = resolve(&[
        ("p/Text.java", TEXT),
        ("p/Other.java", other),
        ("q/Use.java", user),
    ]);
    let found = resolution_of(
        &r,
        EdgeKind::Calls,
        "q/Use.java::Use.g",
        "p/Text.java::Text.single",
    );
    match found {
        Some(Resolution::ImportScoped { imported_from, .. }) => {
            assert_eq!(imported_from, "p.Text.*", "{:#?}", edges(&r));
        }
        other => panic!("expected ImportScoped, got {other:?}\n{:#?}", edges(&r)),
    }
}

/// N4: a type reference no route answers is counted with the route's reason, not
/// the generic "no resolution rung matched" one.
#[test]
fn n4_an_unbound_type_reference_carries_the_route_reason_into_the_ledger() {
    let user = "package q;\npublic class Use {\n  Repo r;\n}\n";
    let r = resolve(&[("p/Repo.java", REPO), ("q/Use.java", user)]);
    assert!(
        !reaches(&r, "q/Use.java", "p/Repo.java"),
        "{:#?}",
        edges(&r)
    );
    assert!(
        reasons(&r)
            .iter()
            .any(|reason| reason.contains("no route names type \"Repo\"")),
        "{:?}",
        r.unresolved
            .iter()
            .map(|row| (&row.callee_name, &row.resolution))
            .collect::<Vec<_>>()
    );
}

/// N5: `import lib.*;` in package `p` does not make a same-package bind an import
/// bind: the type is in the file's own package.
#[test]
fn n5_a_same_package_type_is_same_package_beside_an_on_demand_import() {
    let user =
        "package p;\nimport lib.*;\npublic class Use {\n  Object g() { return new Repo(); }\n}\n";
    let r = resolve(&[("p/Repo.java", REPO), ("p/Use.java", user)]);
    let found = resolution_of(
        &r,
        EdgeKind::Calls,
        "p/Use.java::Use.g",
        "p/Repo.java::Repo",
    );
    assert!(
        matches!(found, Some(Resolution::SamePackage { .. })),
        "{found:?}\n{:#?}",
        edges(&r)
    );
}

/// N5 control: a type reached only through the on-demand import is `ImportScoped`.
#[test]
fn n5_a_type_reached_through_an_on_demand_import_is_import_scoped() {
    let user =
        "package q;\nimport p.*;\npublic class Use {\n  Object g() { return new Repo(); }\n}\n";
    let r = resolve(&[("p/Repo.java", REPO), ("q/Use.java", user)]);
    let found = resolution_of(
        &r,
        EdgeKind::Calls,
        "q/Use.java::Use.g",
        "p/Repo.java::Repo",
    );
    assert!(
        matches!(found, Some(Resolution::ImportScoped { .. })),
        "{found:?}\n{:#?}",
        edges(&r)
    );
}

/// J-T1 premise: Java records a `new T(..)` as a call named `T` and, inside the same
/// span, a `Type` reference named `T`. The constructor route depends on it.
#[test]
fn j_t1_a_new_expression_emits_a_type_reference_inside_the_call_span() {
    let user =
        "package q;\nimport p.Repo;\npublic class Use {\n  Object g() { return new Repo(); }\n}\n";
    let ext = extract_file("q/Use.java", user);
    let call = ext
        .calls
        .iter()
        .find(|call| call.callee_name == "Repo" && call.receiver_expr.is_none())
        .expect("a bare call named Repo");
    assert!(
        ext.references.iter().any(|reference| {
            reference.kind == devmap_extract::model::ReferenceKind::Type
                && reference.name == "Repo"
                && call.span.start_byte <= reference.span.start_byte
                && reference.span.end_byte <= call.span.end_byte
        }),
        "{:#?}",
        ext.references
    );
}

/// Rank 7: a `java.lang` spelling is claimed for the JDK only where main's rule
/// (`claims_java_lang`) allows it. A file that declares a type-parameter list may
/// mean a type parameter by `Record`, so the ledger reason does not say `java.lang`.
#[test]
fn rank7_a_java_lang_spelling_beside_a_type_parameter_list_is_not_claimed() {
    let generic = "package q;\npublic class Box<Record> {\n  Record held;\n}\n";
    let r = resolve(&[("q/Box.java", generic)]);
    let all = reasons(&r);
    assert!(
        all.iter()
            .any(|reason| reason.contains("in-scope type parameter")),
        "{all:?}"
    );
    assert!(
        !all.iter()
            .any(|reason| reason.contains("names java.lang.Record")),
        "{all:?}"
    );
    // Control: with no matching type parameter the JDK claim is the reason.
    let plain = "package q;\npublic class Box {\n  Record held;\n}\n";
    let r = resolve(&[("q/Box.java", plain)]);
    assert!(
        reasons(&r)
            .iter()
            .any(|reason| reason.contains("names java.lang.Record")),
        "{:?}",
        reasons(&r)
    );
}

// ------------------------------------------------------- self-attack on the qualifier

/// A qualified spelling beats a same-package namesake: `p.Repo` is `p`'s, not `q`'s.
#[test]
fn attack_a_qualified_type_is_not_the_same_package_namesake() {
    let own = "package q;\npublic class Repo { }\n";
    let user = "package q;\npublic class Use {\n  p.Repo wanted;\n}\n";
    let r = resolve(&[
        ("p/Repo.java", REPO),
        ("q/Repo.java", own),
        ("q/Use.java", user),
    ]);
    assert!(
        reaches(&r, "q/Use.java::Use", "p/Repo.java"),
        "{:#?}",
        edges(&r)
    );
    assert!(
        !reaches(&r, "q/Use.java::Use", "q/Repo.java"),
        "{:#?}",
        edges(&r)
    );
}

/// A qualifier that names another package binds nothing in-repo, namesake or not.
#[test]
fn attack_a_qualified_external_type_never_binds_the_same_package_namesake() {
    let own = "package q;\npublic class Repo { }\n";
    let user = "package q;\npublic class Use {\n  lib.Repo wanted;\n  Object g() { return new lib.Repo(); }\n}\n";
    let r = resolve(&[("q/Repo.java", own), ("q/Use.java", user)]);
    assert!(
        !reaches(&r, "q/Use.java::Use", "q/Repo.java"),
        "{:#?}",
        edges(&r)
    );
}

/// A nested type written through its imported outer class.
#[test]
fn attack_an_outer_qualified_nested_type_binds_through_the_outer_import() {
    let outer = "package p;\npublic class Outer {\n  public static class Inner { }\n}\n";
    let user = "package q;\nimport p.Outer;\npublic class Use {\n  Outer.Inner f;\n}\n";
    let r = resolve(&[("p/Outer.java", outer), ("q/Use.java", user)]);
    assert!(
        has(
            &r,
            EdgeKind::References,
            "q/Use.java::Use",
            "p/Outer.java::Outer.Inner"
        ),
        "{:#?}",
        edges(&r)
    );
}

/// Qualified generics, arrays and annotations: each keeps the qualifier, and
/// type arguments and comma-separated names never fuse into one spelling.
#[test]
fn attack_qualified_generic_array_and_sibling_names_resolve_as_written() {
    let user = "package q;\npublic class Use extends p.Base<String> implements p.Shape,p.Other {\n  p.Repo[] many;\n  java.util.Map<String,p.Repo> byName;\n}\n";
    let iface = "package p;\npublic interface Shape { }\n";
    let other = "package p;\npublic interface Other { }\n";
    let r = resolve(&[
        ("p/Base.java", BASE),
        ("p/Shape.java", iface),
        ("p/Other.java", other),
        ("p/Repo.java", REPO),
        ("q/Use.java", user),
    ]);
    assert!(
        has(
            &r,
            EdgeKind::Extends,
            "q/Use.java::Use",
            "p/Base.java::Base"
        ),
        "{:#?}",
        edges(&r)
    );
    assert!(
        has(
            &r,
            EdgeKind::Implements,
            "q/Use.java::Use",
            "p/Shape.java::Shape"
        ),
        "{:#?}",
        edges(&r)
    );
    assert!(
        has(
            &r,
            EdgeKind::Implements,
            "q/Use.java::Use",
            "p/Other.java::Other"
        ),
        "{:#?}",
        edges(&r)
    );
    assert!(
        reaches(&r, "q/Use.java::Use", "p/Repo.java"),
        "{:#?}",
        edges(&r)
    );
}

/// A qualifier segment is not a use of a type of that name: a class named like the
/// package must not gain an edge from `p.Repo`.
#[test]
fn attack_a_package_segment_is_not_a_use_of_a_class_named_like_it() {
    let decoy = "package z;\npublic class p { }\n";
    let user = "package q;\npublic class Use {\n  p.Repo wanted;\n}\n";
    let r = resolve(&[
        ("p/Repo.java", REPO),
        ("z/p.java", decoy),
        ("q/Use.java", user),
    ]);
    assert!(
        !reaches(&r, "q/Use.java::Use", "z/p.java"),
        "{:#?}",
        edges(&r)
    );
}

// ------------------------------------------- corpus findings (commons-lang, jsoup)

/// A nested class reaches the methods of its outer classes by a bare name: javac binds
/// them through the enclosing scope whether the nested class is `static` (static
/// members only) or an inner class (all of them), so in a program that compiles the
/// outer method is the call. commons-lang's `FastDatePrinter.TwoDigitNumberField`
/// calling the outer `appendDigits` was a true edge the first route verdict dropped
/// (it took the Kotlin `inner` doubt, V9, for Java).
#[test]
fn corpus_a_nested_class_binds_a_method_of_its_outer_class() {
    let source = "package p;\npublic class Outer implements java.io.Serializable {\n  static void helper() { }\n  static final class Nested { void go() { helper(); } }\n  class Inner { void go() { helper(); } }\n}\n";
    let r = resolve(&[("p/Outer.java", source)]);
    assert!(
        has(
            &r,
            EdgeKind::Calls,
            "p/Outer.java::Nested.go",
            "p/Outer.java::Outer.helper"
        ),
        "{:#?}",
        edges(&r)
    );
    assert!(
        has(
            &r,
            EdgeKind::Calls,
            "p/Outer.java::Inner.go",
            "p/Outer.java::Outer.helper"
        ),
        "{:#?}",
        edges(&r)
    );
}

/// A nested class that extends its own outer class (commons-lang's `JsonToStringStyle`)
/// binds the method it inherits from it.
#[test]
fn corpus_a_nested_class_binds_a_method_inherited_from_its_outer_class() {
    let source = "package p;\npublic abstract class Style implements java.io.Serializable {\n  void fieldEnd() { }\n  private static final class Json extends Style {\n    void detail() { fieldEnd(); }\n  }\n}\n";
    let r = resolve(&[("p/Style.java", source)]);
    assert!(
        has(
            &r,
            EdgeKind::Calls,
            "p/Style.java::Json.detail",
            "p/Style.java::Style.fieldEnd"
        ),
        "{:#?}",
        edges(&r)
    );
}

/// `Outer.Inner x;` uses `Outer`: a class qualifier is a mention of that class, so the
/// edge the Type leaf carried before the qualifier became its own reference kind stays;
/// a package qualifier (`p`) names no class and carries none.
#[test]
fn corpus_a_class_qualifier_of_a_nested_type_is_still_a_use_of_the_class() {
    let outer = "package p;\npublic class Outer {\n  public static class Inner { }\n  public static Outer make() { return null; }\n}\n";
    let user = "package q;\nimport p.Outer;\npublic class Use {\n  Outer.Inner viaImport;\n  p.Outer.Inner viaPath;\n}\n";
    let r = resolve(&[("p/Outer.java", outer), ("q/Use.java", user)]);
    assert!(
        has(
            &r,
            EdgeKind::References,
            "q/Use.java::Use",
            "p/Outer.java::Outer.Inner"
        ),
        "{:#?}",
        edges(&r)
    );
    // Exactly `Outer`, not a prefix match that `Outer.Inner` would also satisfy.
    assert!(
        r.edges.iter().any(|e| e.edge_kind == EdgeKind::References
            && e.source_symbol == "q/Use.java::Use"
            && e.target_symbol == "p/Outer.java::Outer"),
        "{:#?}",
        edges(&r)
    );
}

/// A nested class extends a nested class its outer class inherits (commons-lang's
/// `AtomicInitializer.Builder extends AbstractBuilder`, a member type of
/// `AbstractConcurrentInitializer`): the supertype is named through the enclosing
/// class's own supertype, and the method it declares is the call.
#[test]
fn corpus_a_supertype_named_through_the_outer_classs_supertype_binds() {
    let abs = "package p;\npublic abstract class Abs<T> {\n  public abstract static class AbstractBuilder<B> {\n    public Object getCloser() { return null; }\n  }\n}\n";
    let user = "package p;\npublic class At<T> extends Abs<T> {\n  public static class Builder<I> extends AbstractBuilder<I> {\n    Object get() { return getCloser(); }\n  }\n}\n";
    let r = resolve(&[("p/Abs.java", abs), ("p/At.java", user)]);
    assert!(
        has(
            &r,
            EdgeKind::Calls,
            "p/At.java::Builder.get",
            "p/Abs.java::AbstractBuilder.getCloser"
        ),
        "{:#?}\n{:?}",
        edges(&r),
        reasons(&r)
    );
    assert!(
        has(
            &r,
            EdgeKind::Extends,
            "p/At.java::Builder",
            "p/Abs.java::Abs.AbstractBuilder"
        ),
        "{:#?}",
        edges(&r)
    );
}

/// A class declared inside a method body is used by name in that body: the edge is
/// to that local class, in the same file.
#[test]
fn corpus_a_local_class_used_in_its_own_method_binds() {
    let user = "package p;\npublic class T {\n  void m() {\n    class Local { }\n    Object o = Local.class;\n    Local l = new Local();\n  }\n}\n";
    let r = resolve(&[("p/T.java", user)]);
    assert!(
        reaches(&r, "p/T.java::T.m", "p/T.java"),
        "{:#?}\n{:?}",
        edges(&r),
        reasons(&r)
    );
    assert!(
        r.edges
            .iter()
            .any(|e| e.target_symbol.ends_with("Local") && e.source_symbol == "p/T.java::T.m"),
        "{:#?}",
        edges(&r)
    );
}

/// Two nested classes of one simple name keep their own supertypes: the heritage
/// reference names its declarer by simple name only, so it is attributed by span.
#[test]
fn corpus_nested_classes_of_one_name_keep_their_own_supertypes() {
    let one = "package p;\npublic class Base1 {\n  void one() { }\n}\n";
    let two = "package p;\npublic class Base2 {\n  void two() { }\n}\n";
    let outer = "package p;\npublic class Outer {\n  public static class A {\n    public static class Builder extends Base1 {\n      void g() { one(); }\n    }\n  }\n  public static class B {\n    public static class Builder extends Base2 {\n      void g() { two(); }\n    }\n  }\n}\n";
    let r = resolve(&[
        ("p/Base1.java", one),
        ("p/Base2.java", two),
        ("p/Outer.java", outer),
    ]);
    let calls: Vec<_> = r
        .edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::Calls && e.source_symbol.starts_with("p/Outer.java"))
        .map(|e| e.target_symbol.clone())
        .collect();
    assert!(
        calls.contains(&"p/Base1.java::Base1.one".to_string()),
        "{calls:?}\n{:#?}",
        edges(&r)
    );
    assert!(
        calls.contains(&"p/Base2.java::Base2.two".to_string()),
        "{calls:?}\n{:#?}",
        edges(&r)
    );
    assert_eq!(calls.len(), 2, "{calls:?}");
}

/// A local class named as the qualifier of one of its own nested types
/// (`Local.Inner` inside the method that declares `Local`) is a use of the class.
#[test]
fn corpus_a_local_class_used_as_a_qualifier_binds() {
    let user = "package p;\npublic class T {\n  void m() {\n    class Local {\n      class Inner { }\n    }\n    Object o = Local.Inner.class;\n  }\n}\n";
    let r = resolve(&[("p/T.java", user)]);
    assert!(
        r.edges.iter().any(|e| e.edge_kind == EdgeKind::References
            && e.source_symbol == "p/T.java::T.m"
            && e.target_symbol.ends_with("::Local")),
        "{:#?}",
        edges(&r)
    );
}

// ------------------------------------------------ Java super & method references

/// Multi-package `super.run()` and `super::run` resolve through package-aware
/// `jvm_heritage` even when another package declares a base class with the same
/// simple name (`com.foo.BaseService` vs `com.bar.BaseService`).
#[test]
fn java_super_dispatches_via_package_aware_jvm_heritage_with_duplicate_base_names() {
    let foo_base = "package com.foo;\npublic class BaseService {\n  public void run() { }\n  public void step() { }\n}\n";
    let bar_base = "package com.bar;\npublic class BaseService {\n  public void run() { }\n  public void step() { }\n}\n";
    let child = "package com.foo;\npublic class ChildService extends BaseService {\n  @Override\n  public void run() {\n    super.run();\n    Runnable r = super::step;\n  }\n}\n";
    let r = resolve(&[
        ("com/foo/BaseService.java", foo_base),
        ("com/bar/BaseService.java", bar_base),
        ("com/foo/ChildService.java", child),
    ]);
    let mut calls: Vec<_> = r
        .edges
        .iter()
        .filter(|e| {
            e.edge_kind == EdgeKind::Calls
                && e.source_symbol == "com/foo/ChildService.java::ChildService.run"
        })
        .map(|e| e.target_symbol.clone())
        .collect();
    calls.sort();
    assert_eq!(
        calls,
        vec![
            "com/foo/BaseService.java::BaseService.run".to_string(),
            "com/foo/BaseService.java::BaseService.step".to_string(),
        ],
        "both super.run() and super::step must bind to com.foo.BaseService: {:#?}",
        edges(&r)
    );
    assert!(
        !reaches(&r, "com/foo/ChildService.java", "com/bar/BaseService.java"),
        "must never bind to com.bar.BaseService: {:#?}",
        edges(&r)
    );
}

/// `super` dispatch skips `private` methods on the superclass and abstains with
/// zero self-edges.
#[test]
fn java_super_skips_private_base_methods_with_zero_self_edges() {
    let base = "package com.foo;\npublic class Base {\n  private void secret() { }\n}\n";
    let child = "package com.foo;\npublic class Child extends Base {\n  public void secret() {\n    super.secret();\n  }\n}\n";
    let r = resolve(&[("com/foo/Base.java", base), ("com/foo/Child.java", child)]);
    assert!(
        !r.edges.iter().any(|e| {
            e.edge_kind == EdgeKind::Calls && e.source_symbol == "com/foo/Child.java::Child.secret"
        }),
        "super.secret() must not bind to private base method or self: {:#?}",
        edges(&r)
    );
    assert!(
        r.unresolved.iter().any(|u| {
            matches!(
                u.resolution.as_ref(),
                Resolution::Unresolved { reason }
                    if reason.contains("superclass dispatch requires a proven base declaration")
            )
        }),
        "must abstain via super guard: {:?}",
        r.unresolved
    );
}

/// Qualified `Interface.super.m()` binds to an implemented interface default
/// method (even with duplicate interface names across packages) and skips
/// `interface static` methods.
#[test]
fn java_qualified_interface_super_binds_default_and_skips_interface_static() {
    let iface_a = "package com.a;\npublic interface Auditable {\n  default void log() { }\n  static void staticOnly() { }\n}\n";
    let iface_b = "package com.b;\npublic interface Auditable {\n  default void log() { }\n}\n";
    let service = "package com.c;\nimport com.a.Auditable;\npublic class Service implements Auditable {\n  public void log() {\n    Auditable.super.log();\n    Auditable.super.staticOnly();\n  }\n}\n";
    let r = resolve(&[
        ("com/a/Auditable.java", iface_a),
        ("com/b/Auditable.java", iface_b),
        ("com/c/Service.java", service),
    ]);
    assert!(
        has(
            &r,
            EdgeKind::Calls,
            "com/c/Service.java::Service.log",
            "com/a/Auditable.java::Auditable.log"
        ),
        "Auditable.super.log() must bind to com.a.Auditable.log: {:#?}",
        edges(&r)
    );
    assert!(
        !reaches(&r, "com/c/Service.java", "com/b/Auditable.java"),
        "must not bind to com.b.Auditable: {:#?}",
        edges(&r)
    );
    assert!(
        !has(
            &r,
            EdgeKind::Calls,
            "com/c/Service.java::Service.log",
            "com/a/Auditable.java::Auditable.staticOnly"
        ),
        "interface static method must never be selected as a super target: {:#?}",
        edges(&r)
    );
    assert!(
        !has(
            &r,
            EdgeKind::Calls,
            "com/c/Service.java::Service.log",
            "com/c/Service.java::Service.log"
        ),
        "zero self-edges: {:#?}",
        edges(&r)
    );
}

/// When an enclosing class extends an unindexed/external base class, `super.m()`
/// fails closed with zero self-edges.
#[test]
fn java_super_abstains_on_external_base_class_with_zero_self_edges() {
    let child = "package com.foo;\npublic class Child extends ExternalBase {\n  public void run() {\n    super.run();\n  }\n}\n";
    let r = resolve(&[("com/foo/Child.java", child)]);
    assert!(
        !r.edges.iter().any(|e| {
            e.edge_kind == EdgeKind::Calls && e.source_symbol == "com/foo/Child.java::Child.run"
        }),
        "must abstain on external base with zero self-edges: {:#?}",
        edges(&r)
    );
}

/// Pre-`JavaFacts` cached payloads lacking `jvm_heritage` rows fall back cleanly
/// to abstention with zero self-edges.
#[test]
fn java_super_abstains_cleanly_on_pre_java_facts_payload_without_heritage() {
    let base = "package com.foo;\npublic class Base {\n  public void run() { }\n}\n";
    let child = "package com.foo;\npublic class Child extends Base {\n  public void run() {\n    super.run();\n  }\n}\n";
    let mut base_ext = extract_file("com/foo/Base.java", base);
    let mut child_ext = extract_file("com/foo/Child.java", child);
    base_ext.java_facts = None;
    child_ext.java_facts = None;
    child_ext.references.retain(|reference| {
        !matches!(
            reference.kind,
            devmap_extract::model::ReferenceKind::Heritage
                | devmap_extract::model::ReferenceKind::HeritageInterface
        )
    });
    let r = resolve_extractions(&[base_ext, child_ext]);
    assert!(
        !r.edges.iter().any(|e| {
            e.edge_kind == EdgeKind::Calls && e.source_symbol == "com/foo/Child.java::Child.run"
        }),
        "missing jvm_heritage rows must abstain with zero self-edges: {:#?}",
        edges(&r)
    );
}

/// Cross-file static method reference (`MathUtil::add`) resolves both the call
/// edge and the type reference edge via `static_receiver_sites`, and non-array
/// constructor reference (`Box::new`) resolves while array `Box[]::new` does not.
#[test]
fn java_cross_file_method_and_constructor_references_resolve() {
    let util = "package com.fx.util;\npublic class MathUtil {\n  public static int add(int a, int b) { return a + b; }\n}\n";
    let box_cls = "package com.fx.util;\npublic class Box {\n  public Box() { }\n}\n";
    let caller = "package com.fx.app;\nimport com.fx.util.MathUtil;\nimport com.fx.util.Box;\nimport java.util.function.IntBinaryOperator;\nimport java.util.function.IntFunction;\nimport java.util.function.Supplier;\npublic class App {\n  void run() {\n    IntBinaryOperator op = MathUtil::add;\n    Supplier<Box> ctor = Box::new;\n    IntFunction<Box[]> arr = Box[]::new;\n  }\n}\n";
    let r = resolve(&[
        ("com/fx/util/MathUtil.java", util),
        ("com/fx/util/Box.java", box_cls),
        ("com/fx/app/App.java", caller),
    ]);
    assert!(
        has(
            &r,
            EdgeKind::Calls,
            "com/fx/app/App.java::App.run",
            "com/fx/util/MathUtil.java::MathUtil.add"
        ),
        "MathUtil::add must emit Calls edge: {:#?}",
        edges(&r)
    );
    assert!(
        has(
            &r,
            EdgeKind::References,
            "com/fx/app/App.java::App.run",
            "com/fx/util/MathUtil.java::MathUtil"
        ),
        "MathUtil::add must resolve MathUtil via static_receiver_sites: {:#?}",
        edges(&r)
    );
    let box_calls = r
        .edges
        .iter()
        .filter(|e| {
            e.edge_kind == EdgeKind::Calls
                && e.source_symbol == "com/fx/app/App.java::App.run"
                && e.target_symbol == "com/fx/util/Box.java::Box"
        })
        .count();
    assert_eq!(
        box_calls,
        1,
        "Box::new must emit exactly one constructor edge and Box[]::new zero: {:#?}",
        edges(&r)
    );
}
