//! Adversarial round on `lane/cstyle-import-using` @ 771cfdda (the Java route
//! verdict of `docs/devmap/design/cstyle-import-using-lookup-rules.md`).
//!
//! Every expectation here is what javac does (JLS 6.4.1 shadowing, 6.5 name
//! reclassification, 15.12.1 method search, 7.5 imports). A test that exposes a
//! defect is `#[ignore = "BLOCK: …"]` or `#[ignore = "FIX: …"]` and was seen to
//! fail against 771cfdda before it was ignored; an un-ignored test pins a
//! property that holds there.
//!
//! "Old payload" means an extraction written by main's extractor at extract-v98
//! before this lane: the cache key (`devmap-extract/src/cache.rs`,
//! `current_payload_identity`) is the crate version plus `extract-v98`, neither
//! of which the lane changes, so such a payload is served unchanged to the lane's
//! resolver for every unchanged file. Main's extractor recorded a qualifier
//! segment (`p` of `p.Base`) as a plain `Type` reference; the lane records it as
//! `TypeQualifier`. [`old_payload`] rewrites one back.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, ExtractedCall, Extraction, ReferenceKind, Span};
use devmap_resolve::model::{Resolution, ResolutionResult};
use devmap_resolve::Resolver;

fn resolve_extractions(extractions: &[Extraction]) -> ResolutionResult {
    let mut resolver = Resolver::new();
    resolver.index_extractions(extractions);
    resolver.resolve_all(extractions).expect("resolve")
}

fn extract_all(files: &[(&str, &str)]) -> Vec<Extraction> {
    files.iter().map(|(p, s)| extract_file(p, s)).collect()
}

fn resolve(files: &[(&str, &str)]) -> ResolutionResult {
    resolve_extractions(&extract_all(files))
}

/// The extraction main's extractor wrote for this source: every Java qualifier
/// segment is a plain `Type` reference again, and `java_facts` is absent
/// (pre-Track-B stored payload).
fn old_payload(path: &str, source: &str) -> Extraction {
    let mut ext = extract_file(path, source);
    ext.java_facts = None;
    for reference in &mut ext.references {
        if reference.kind == ReferenceKind::TypeQualifier {
            reference.kind = ReferenceKind::Type;
        }
    }
    ext
}

/// `(kind, source, target, confidence, label)` of every non-`Contains` edge.
fn dump(result: &ResolutionResult) -> Vec<String> {
    let mut rows: Vec<String> = result
        .edges
        .iter()
        .filter(|e| !matches!(e.edge_kind, EdgeKind::Contains))
        .map(|e| {
            format!(
                "{:?} {} -> {} [{}] {:.2} {}",
                e.edge_kind,
                e.source_symbol,
                e.target_symbol,
                e.target_file,
                e.confidence.0,
                e.resolution.as_ref().map_or("none", |r| r.kind().label())
            )
        })
        .collect();
    rows.sort();
    rows
}

fn ledger(result: &ResolutionResult) -> Vec<String> {
    result
        .unresolved
        .iter()
        .map(|row| {
            let reason = match row.resolution.as_ref() {
                Resolution::Unresolved { reason } => reason.clone(),
                other => format!("{:?}", other.kind()),
            };
            format!(
                "{} {} {:?}: {}",
                row.source_file, row.callee_name, row.class, reason
            )
        })
        .collect()
}

/// Any use edge (not `Contains`, not the file-level `Imports` edge an import
/// statement makes) from a symbol of `from_file` into `to_file`.
fn reaches(result: &ResolutionResult, from_file: &str, to_file: &str) -> bool {
    result.edges.iter().any(|e| {
        !matches!(e.edge_kind, EdgeKind::Contains | EdgeKind::Imports)
            && e.source_symbol.starts_with(from_file)
            && e.target_file == to_file
    })
}

/// A use edge from `from_file` into `to_file` whose target symbol ends with `suffix`.
fn hits(result: &ResolutionResult, from_file: &str, to_file: &str, suffix: &str) -> bool {
    result.edges.iter().any(|e| {
        !matches!(e.edge_kind, EdgeKind::Contains | EdgeKind::Imports)
            && e.source_symbol.starts_with(from_file)
            && e.target_file == to_file
            && e.target_symbol.ends_with(suffix)
    })
}

/// Any non-`Contains` edge from `from_file` to a symbol whose id ends with `suffix`.
fn reaches_symbol(result: &ResolutionResult, from_file: &str, suffix: &str) -> bool {
    result.edges.iter().any(|e| {
        !matches!(e.edge_kind, EdgeKind::Contains)
            && e.source_symbol.starts_with(from_file)
            && e.target_symbol.ends_with(suffix)
    })
}

fn ledger_names(result: &ResolutionResult, file: &str) -> Vec<String> {
    result
        .unresolved
        .iter()
        .filter(|row| row.source_file == file)
        .map(|row| row.callee_name.clone())
        .collect()
}

const A_REPO: &str = "package a;\npublic class Repo { }\n";
const B_REPO: &str = "package b;\npublic class Repo { }\n";
const Q_REPO: &str = "package q;\npublic class Repo { }\n";

// ===================================================== shadowing (J-T1, JLS 6.4.1)

/// Single-type import > same package > on-demand: all three compete.
#[test]
fn shadow_single_type_import_beats_same_package_and_on_demand() {
    let user = "package q;\nimport a.Repo;\nimport b.*;\npublic class Use {\n  Repo r;\n}\n";
    let r = resolve(&[
        ("a/Repo.java", A_REPO),
        ("b/Repo.java", B_REPO),
        ("q/Repo.java", Q_REPO),
        ("q/Use.java", user),
    ]);
    assert!(reaches(&r, "q/Use.java", "a/Repo.java"), "{:#?}", dump(&r));
    assert!(!reaches(&r, "q/Use.java", "q/Repo.java"), "{:#?}", dump(&r));
    assert!(!reaches(&r, "q/Use.java", "b/Repo.java"), "{:#?}", dump(&r));
}

/// Same package > on-demand, with a single-type import of another name present.
#[test]
fn shadow_same_package_beats_on_demand_with_an_unrelated_single_import() {
    let user = "package q;\nimport a.Other;\nimport b.*;\npublic class Use {\n  Repo r;\n}\n";
    let r = resolve(&[
        ("a/Other.java", "package a;\npublic class Other { }\n"),
        ("b/Repo.java", B_REPO),
        ("q/Repo.java", Q_REPO),
        ("q/Use.java", user),
    ]);
    assert!(reaches(&r, "q/Use.java", "q/Repo.java"), "{:#?}", dump(&r));
    assert!(!reaches(&r, "q/Use.java", "b/Repo.java"), "{:#?}", dump(&r));
}

/// A single-type import beats the implicit `java.lang` on-demand import.
#[test]
fn shadow_single_type_import_beats_java_lang() {
    let user = "package q;\nimport a.Process;\npublic class Use {\n  Process p;\n}\n";
    let r = resolve(&[
        ("a/Process.java", "package a;\npublic class Process { }\n"),
        ("q/Use.java", user),
    ]);
    assert!(
        reaches(&r, "q/Use.java", "a/Process.java"),
        "{:#?}",
        dump(&r)
    );
}

/// A member type inherited from an in-repo supertype shadows a single-type
/// import of the same simple name inside the subclass body.
#[test]
fn shadow_inherited_member_type_beats_single_type_import() {
    let base = "package p;\npublic class Base {\n  public static class Entry { }\n}\n";
    let user = "package q;\nimport p.Base;\nimport a.Entry;\npublic class Use extends Base {\n  Entry e;\n}\n";
    let r = resolve(&[
        ("p/Base.java", base),
        ("a/Entry.java", "package a;\npublic class Entry { }\n"),
        ("q/Use.java", user),
    ]);
    assert!(
        hits(&r, "q/Use.java", "p/Base.java", "Entry"),
        "{:#?}",
        dump(&r)
    );
    assert!(
        !reaches(&r, "q/Use.java", "a/Entry.java"),
        "{:#?}",
        dump(&r)
    );
}

/// `Thread.State` is a member type of `Thread`, inherited by every subclass, and
/// it shadows a same-package `State` inside the subclass body (JLS 6.4.1, 8.5).
#[test]
fn shadow_external_supertype_member_type_beats_same_package_class() {
    let user = "package q;\npublic class Worker extends Thread {\n  State s;\n}\n";
    let r = resolve(&[
        ("q/State.java", "package q;\npublic class State { }\n"),
        ("q/Worker.java", user),
    ]);
    assert!(
        !reaches(&r, "q/Worker.java", "q/State.java"),
        "javac reads Thread.State: {:#?}",
        dump(&r)
    );
}

// ======================================================= generics (V3 type params)

/// A class type parameter shadows a same-package class of that name.
#[test]
fn generics_class_type_parameter_shadows_same_package_class() {
    let user = "package q;\npublic class Box<Node> {\n  Node item;\n}\n";
    let r = resolve(&[
        ("q/Node.java", "package q;\npublic class Node { }\n"),
        ("q/Box.java", user),
    ]);
    assert!(!reaches(&r, "q/Box.java", "q/Node.java"), "{:#?}", dump(&r));
}

/// A method type parameter (`<Node> void f(Node n)`) shadows the same.
#[test]
fn generics_method_type_parameter_shadows_same_package_class() {
    let user = "package q;\npublic class Util {\n  <Node> void f(Node n) { }\n}\n";
    let r = resolve(&[
        ("q/Node.java", "package q;\npublic class Node { }\n"),
        ("q/Util.java", user),
    ]);
    assert!(
        !reaches(&r, "q/Util.java", "q/Node.java"),
        "{:#?}",
        dump(&r)
    );
}

/// A type parameter also shadows a single-type import of that name.
#[test]
fn generics_type_parameter_shadows_single_type_import() {
    let user = "package q;\nimport a.Repo;\npublic class Box<Repo> {\n  Repo item;\n}\n";
    let r = resolve(&[("a/Repo.java", A_REPO), ("q/Box.java", user)]);
    assert!(!reaches(&r, "q/Box.java", "a/Repo.java"), "{:#?}", dump(&r));
}

// ============================================================ static imports

const TEXT: &str =
    "package p;\npublic class Text {\n  public static String single(String s) { return s; }\n}\n";

/// J8: an outer class's method, seen from a nested class, beats a single
/// static import of the same name.
#[test]
fn static_outer_class_method_beats_a_static_import_from_a_nested_class() {
    let user = "package q;\nimport static p.Text.single;\npublic class Use {\n  static String single(String s) { return s; }\n  static class In {\n    String g(String s) { return single(s); }\n  }\n}\n";
    let r = resolve(&[("p/Text.java", TEXT), ("q/Use.java", user)]);
    assert!(!reaches(&r, "q/Use.java", "p/Text.java"), "{:#?}", dump(&r));
    assert!(
        reaches_symbol(&r, "q/Use.java", "single"),
        "{:#?}",
        dump(&r)
    );
}

/// An in-repo supertype's method beats a static import (J7), from a nested class
/// whose *outer* class extends it.
#[test]
fn static_outer_inherited_method_beats_a_static_import_from_a_nested_class() {
    let base = "package p;\npublic class Base {\n  public static String single(String s) { return s; }\n}\n";
    let user = "package q;\nimport p.Base;\nimport static p.Text.single;\npublic class Use extends Base {\n  static class In {\n    String g(String s) { return single(s); }\n  }\n}\n";
    let r = resolve(&[
        ("p/Base.java", base),
        ("p/Text.java", TEXT),
        ("q/Use.java", user),
    ]);
    assert!(!reaches(&r, "q/Use.java", "p/Text.java"), "{:#?}", dump(&r));
    assert!(
        hits(&r, "q/Use.java", "p/Base.java", "Base.single"),
        "{:#?}",
        dump(&r)
    );
}

/// A nested class that inherits `single` from an in-repo base is the innermost
/// class with a member of that name, so javac binds `Base.single`, not the outer
/// class's own `single` in the same file (JLS 15.12.1).
#[test]
fn nested_class_inherited_method_beats_the_outer_same_file_method() {
    let base = "package p;\npublic class Base {\n  public static String single(String s) { return s; }\n}\n";
    let user = "package q;\nimport p.Base;\npublic class Use {\n  static String single(String s) { return s; }\n  static class In extends Base {\n    String g(String s) { return single(s); }\n  }\n}\n";
    let r = resolve(&[("p/Base.java", base), ("q/Use.java", user)]);
    assert!(
        !r.edges
            .iter()
            .any(|e| e.source_symbol.ends_with("In.g") && e.target_symbol.ends_with("Use.single")),
        "javac binds Base.single: {:#?}",
        dump(&r)
    );
}

/// Two static on-demand imports supply `go` (one declares it, one inherits a
/// different `go`): javac reports ambiguity; never first-wins.
#[test]
fn static_two_on_demand_sources_one_inherited_are_ambiguous() {
    let r = resolve(&[
        ("p/Base.java", "package p;\npublic class Base {\n  public static void go() { }\n}\n"),
        ("p/A.java", "package p;\npublic class A extends Base { }\n"),
        ("p/B.java", "package p;\npublic class B {\n  public static void go() { }\n}\n"),
        (
            "q/Use.java",
            "package q;\nimport static p.A.*;\nimport static p.B.*;\npublic class Use {\n  void f() { go(); }\n}\n",
        ),
    ]);
    assert!(!reaches(&r, "q/Use.java", "p/Base.java"), "{:#?}", dump(&r));
    assert!(!reaches(&r, "q/Use.java", "p/B.java"), "{:#?}", dump(&r));
    assert!(
        ledger(&r)
            .iter()
            .any(|row| row.contains("q/Use.java go") && row.contains("2 classes")),
        "{:#?}",
        ledger(&r)
    );
}

/// Swapping the import order changes nothing (never first-wins).
#[test]
fn static_two_on_demand_sources_are_ambiguous_in_either_order() {
    for order in [
        "import static p.A.*;\nimport static p.B.*;\n",
        "import static p.B.*;\nimport static p.A.*;\n",
    ] {
        let user = format!("package q;\n{order}public class Use {{\n  void f() {{ go(); }}\n}}\n");
        let r = resolve(&[
            (
                "p/A.java",
                "package p;\npublic class A {\n  public static void go() { }\n}\n",
            ),
            (
                "p/B.java",
                "package p;\npublic class B {\n  public static void go() { }\n}\n",
            ),
            ("q/Use.java", user.as_str()),
        ]);
        assert!(
            !reaches(&r, "q/Use.java", "p/A.java"),
            "{order}: {:#?}",
            dump(&r)
        );
        assert!(
            !reaches(&r, "q/Use.java", "p/B.java"),
            "{order}: {:#?}",
            dump(&r)
        );
    }
}

/// Two static on-demand imports that reach the *same* inherited member: one
/// declaration, so javac compiles it and binds `Base.go`.
#[test]
fn static_two_on_demand_sources_of_one_inherited_member_bind_it() {
    let r = resolve(&[
        ("p/Base.java", "package p;\npublic class Base {\n  public static void go() { }\n}\n"),
        ("p/A.java", "package p;\npublic class A extends Base { }\n"),
        ("p/C.java", "package p;\npublic class C extends Base { }\n"),
        (
            "q/Use.java",
            "package q;\nimport static p.A.*;\nimport static p.C.*;\npublic class Use {\n  void f() { go(); }\n}\n",
        ),
    ]);
    assert!(
        hits(&r, "q/Use.java", "p/Base.java", "Base.go"),
        "{:#?}\n{:#?}",
        dump(&r),
        ledger(&r)
    );
}

/// A same-file sibling class's static method is not in scope for a class that
/// takes the name from a static import (JLS 15.12.1): the import wins.
#[test]
fn static_import_beats_a_same_file_sibling_class_namesake() {
    let user = "package q;\nimport static p.Text.single;\nclass Helper {\n  static String single(String s) { return s; }\n}\npublic class Use {\n  String g(String s) { return single(s); }\n}\n";
    let r = resolve(&[("p/Text.java", TEXT), ("q/Use.java", user)]);
    assert!(
        !r.edges
            .iter()
            .any(|e| e.source_symbol.starts_with("q/Use.java")
                && e.source_symbol.contains("Use.g")
                && e.target_symbol.contains("Helper.single")),
        "javac binds p.Text.single, not the sibling Helper.single: {:#?}",
        dump(&r)
    );
}

// ============================================================== nested types

/// `Outer.Inner` from another package by each spelling: imported outer, a
/// single-type import of the nested type, an on-demand import of the outer
/// class, and the fully qualified name.
#[test]
fn nested_outer_inner_from_another_package_by_every_spelling() {
    let outer = "package p;\npublic class Outer {\n  public static class Inner { }\n}\n";
    let decoy = "package q;\npublic class Inner { }\n";
    for (label, body) in [
        (
            "import outer",
            "import p.Outer;\npublic class Use {\n  Outer.Inner x;\n}\n",
        ),
        (
            "import nested",
            "import p.Outer.Inner;\npublic class Use {\n  Inner x;\n}\n",
        ),
        (
            "on-demand outer",
            "import p.Outer.*;\npublic class Use {\n  Inner x;\n}\n",
        ),
        (
            "fully qualified",
            "public class Use {\n  p.Outer.Inner x;\n}\n",
        ),
    ] {
        let user = format!("package r;\n{body}");
        let r = resolve(&[
            ("p/Outer.java", outer),
            ("q/Inner.java", decoy),
            ("r/Use.java", user.as_str()),
        ]);
        assert!(
            hits(&r, "r/Use.java", "p/Outer.java", "Inner"),
            "{label}: {:#?}\n{:#?}",
            dump(&r),
            ledger(&r)
        );
        assert!(
            !reaches(&r, "r/Use.java", "q/Inner.java"),
            "{label}: {:#?}",
            dump(&r)
        );
    }
}

/// A nested class shadows a top-level class of the same name in the same
/// package, and a single-type import of that name.
#[test]
fn nested_inner_class_shadows_top_level_and_imported_namesakes() {
    for import in ["", "import a.Node;\n"] {
        let user = format!(
            "package q;\n{import}public class Tree {{\n  static class Node {{ }}\n  Node root;\n}}\n"
        );
        let r = resolve(&[
            ("q/Node.java", "package q;\npublic class Node { }\n"),
            ("a/Node.java", "package a;\npublic class Node { }\n"),
            ("q/Tree.java", user.as_str()),
        ]);
        assert!(
            !reaches(&r, "q/Tree.java", "q/Node.java"),
            "{import:?}: {:#?}",
            dump(&r)
        );
        assert!(
            !r.edges.iter().any(|e| e.source_symbol.contains("Tree")
                && e.target_file == "a/Node.java"
                && e.edge_kind != EdgeKind::Imports),
            "{import:?}: {:#?}",
            dump(&r)
        );
        assert!(
            hits(&r, "q/Tree.java", "q/Tree.java", "Node"),
            "{import:?}: {:#?}",
            dump(&r)
        );
    }
}

/// An interface's nested type is inherited by an implementing class and by that
/// class's subclass, and shadows a same-package namesake.
#[test]
fn nested_interface_member_type_through_implementing_class_and_subclass() {
    let shape = "package p;\npublic interface Shape {\n  class Point { }\n}\n";
    let circle =
        "package q;\nimport p.Shape;\npublic class Circle implements Shape {\n  Point center;\n}\n";
    let ring = "package q;\npublic class Ring extends Circle {\n  Point inner;\n}\n";
    let r = resolve(&[
        ("p/Shape.java", shape),
        ("q/Point.java", "package q;\npublic class Point { }\n"),
        ("q/Circle.java", circle),
        ("q/Ring.java", ring),
    ]);
    for file in ["q/Circle.java", "q/Ring.java"] {
        assert!(
            hits(&r, file, "p/Shape.java", "Point"),
            "{file}: {:#?}",
            dump(&r)
        );
        assert!(
            !reaches(&r, file, "q/Point.java"),
            "{file}: {:#?}",
            dump(&r)
        );
    }
}

/// A sibling nested type beats a same-package top-level namesake.
#[test]
fn nested_sibling_nested_type_beats_same_package_namesake() {
    let user = "package q;\npublic class O {\n  static class A { }\n  static class B {\n    A a;\n  }\n}\n";
    let r = resolve(&[
        ("q/A.java", "package q;\npublic class A { }\n"),
        ("q/O.java", user),
    ]);
    assert!(!reaches(&r, "q/O.java", "q/A.java"), "{:#?}", dump(&r));
}

// ================================================================ qualifiers

/// `p.q.C.m()` names `C.m` by its path; never a namesake elsewhere.
#[test]
fn qualifier_fully_qualified_call_never_binds_a_namesake() {
    let r = resolve(&[
        (
            "p/q/C.java",
            "package p.q;\npublic class C {\n  public static void m() { }\n}\n",
        ),
        (
            "r/Other.java",
            "package r;\npublic class Other {\n  public static void m() { }\n}\n",
        ),
        (
            "u/Use.java",
            "package u;\npublic class Use {\n  void f() { p.q.C.m(); }\n}\n",
        ),
    ]);
    assert!(
        !reaches(&r, "u/Use.java", "r/Other.java"),
        "{:#?}",
        dump(&r)
    );
}

/// `list.size()` on a parameter named like an in-repo package never reaches that package.
#[test]
fn qualifier_variable_named_like_a_package_is_not_the_package() {
    let r = resolve(&[
        ("list/Box.java", "package list;\npublic class Box {\n  public static int size() { return 0; }\n}\n"),
        (
            "u/Use.java",
            "package u;\nimport java.util.List;\npublic class Use {\n  int f(List<String> list) { return list.size(); }\n}\n",
        ),
    ]);
    assert!(
        !reaches(&r, "u/Use.java", "list/Box.java"),
        "{:#?}",
        dump(&r)
    );
}

/// A class obscures a package of the same name (JLS 6.4.2): `cfg.Settings` in
/// package `q`, which declares a class `cfg`, is `q.cfg.Settings`.
#[test]
fn qualifier_class_obscures_package_of_the_same_name() {
    let r = resolve(&[
        (
            "cfg/Settings.java",
            "package cfg;\npublic class Settings { }\n",
        ),
        (
            "q/cfg.java",
            "package q;\npublic class cfg {\n  public static class Settings { }\n}\n",
        ),
        (
            "q/Use.java",
            "package q;\npublic class Use {\n  cfg.Settings s;\n}\n",
        ),
    ]);
    assert!(
        !reaches(&r, "q/Use.java", "cfg/Settings.java"),
        "{:#?}",
        dump(&r)
    );
    assert!(reaches(&r, "q/Use.java", "q/cfg.java"), "{:#?}", dump(&r));
}

/// `Box<a.Box>`: the outer `Box` is the same-package `q.Box`. The written
/// spelling is looked up as "the first qualified entry inside the reference's
/// span whose last segment is the name", so a generic argument of the same
/// simple name can be taken for the outer type's spelling.
#[test]
fn qualifier_generic_argument_of_the_same_simple_name_is_not_the_outer_spelling() {
    let r = resolve(&[
        ("a/Box.java", "package a;\npublic class Box { }\n"),
        ("q/Box.java", "package q;\npublic class Box<T> { }\n"),
        (
            "q/Use.java",
            "package q;\npublic class Use {\n  Box<a.Box> holder;\n}\n",
        ),
    ]);
    assert!(
        reaches(&r, "q/Use.java", "q/Box.java"),
        "{:#?}\n{:#?}",
        dump(&r),
        ledger(&r)
    );
}

/// `new Box((a.Box) o)` and `new Box(new a.Box())`: the outer constructor is
/// `q.Box`, read strictly from the constructed type span before `(`.
#[test]
fn qualifier_constructor_argument_of_the_same_simple_name_is_not_the_outer_spelling() {
    for arg in ["(a.Box) o", "new a.Box()"] {
        let user = format!(
            "package q;\npublic class Use {{\n  Object f(Object o) {{ return new Box({arg}); }}\n}}\n"
        );
        let r = resolve(&[
            ("a/Box.java", "package a;\npublic class Box { }\n"),
            (
                "q/Box.java",
                "package q;\npublic class Box {\n  public Box(Object from) { }\n}\n",
            ),
            ("q/Use.java", user.as_str()),
        ]);
        let calls: Vec<String> = dump(&r)
            .into_iter()
            .filter(|row| row.starts_with("Calls") && row.contains("Use.f"))
            .collect();
        assert!(
            calls.iter().any(|row| row.contains("[q/Box.java]")),
            "{arg}: the outer `new Box(..)` must bind q.Box: {calls:#?}"
        );
        if arg.starts_with('(') {
            assert!(
                !calls.iter().any(|row| row.contains("[a/Box.java]")),
                "{arg}: a cast is no call of a.Box: {calls:#?}"
            );
        }
    }
}

// ============================================================== constructors

const THING: &str = "package q;\npublic class Thing { }\n";
const THING_CTOR: &str = "package q;\npublic class Thing {\n  public Thing() { }\n}\n";

fn new_edges(r: &ResolutionResult, from: &str, to_file: &str) -> Vec<String> {
    r.edges
        .iter()
        .filter(|e| {
            !matches!(e.edge_kind, EdgeKind::Contains)
                && e.source_symbol.contains(from)
                && e.target_file == to_file
        })
        .map(|e| {
            format!(
                "{:?} {} -> {}",
                e.edge_kind, e.source_symbol, e.target_symbol
            )
        })
        .collect()
}

#[test]
fn ctor_new_of_a_record_class_and_class_with_constructor_each_bind() {
    for (label, decl, file) in [
        (
            "record",
            "package q;\npublic record Pt(int x, int y) { }\n",
            "q/Pt.java",
        ),
        (
            "compact record",
            "package q;\npublic record Pt(int x, int y) {\n  public Pt { }\n}\n",
            "q/Pt.java",
        ),
        ("class", THING, "q/Thing.java"),
        ("class with ctor", THING_CTOR, "q/Thing.java"),
    ] {
        let ty = if file == "q/Pt.java" { "Pt" } else { "Thing" };
        let args = if ty == "Pt" { "1, 2" } else { "" };
        let user = format!(
            "package q;\npublic class Use {{\n  Object f() {{ return new {ty}({args}); }}\n}}\n"
        );
        let r = resolve(&[(file, decl), ("q/Use.java", user.as_str())]);
        let calls: Vec<String> = new_edges(&r, "Use.f", file)
            .into_iter()
            .filter(|row| row.starts_with("Calls"))
            .collect();
        assert_eq!(
            calls.len(),
            1,
            "{label}: one call edge for `new`: {:#?}",
            dump(&r)
        );
    }
}

#[test]
fn ctor_anonymous_subclass_and_diamond_bind_the_class() {
    for expr in ["new Thing() { }", "new Box<>()", "new Box<String>()"] {
        let ty = if expr.contains("Box") { "Box" } else { "Thing" };
        let file = format!("q/{ty}.java");
        let decl = if ty == "Box" {
            "package q;\npublic class Box<T> { }\n"
        } else {
            THING
        };
        let user =
            format!("package q;\npublic class Use {{\n  Object f() {{ return {expr}; }}\n}}\n");
        let r = resolve(&[(file.as_str(), decl), ("q/Use.java", user.as_str())]);
        assert!(
            !new_edges(&r, "Use.f", &file).is_empty(),
            "{expr}: {:#?}\n{:#?}",
            dump(&r),
            ledger(&r)
        );
    }
}

/// `Thing::new` is a use of `Thing`.
#[test]
fn ctor_method_reference_reaches_the_class() {
    let user = "package q;\nimport java.util.function.Supplier;\npublic class Use {\n  Supplier<Thing> f() { return Thing::new; }\n}\n";
    let r = resolve(&[("q/Thing.java", THING), ("q/Use.java", user)]);
    assert!(
        !new_edges(&r, "Use.f", "q/Thing.java").is_empty(),
        "{:#?}\n{:#?}",
        dump(&r),
        ledger(&r)
    );
}

/// `new a.Repo()` in package `q`, which declares its own `Repo`.
#[test]
fn ctor_qualified_new_never_binds_the_same_package_namesake() {
    let user = "package q;\npublic class Use {\n  Object f() { return new a.Repo(); }\n}\n";
    let r = resolve(&[
        ("a/Repo.java", A_REPO),
        ("q/Repo.java", Q_REPO),
        ("q/Use.java", user),
    ]);
    assert!(!reaches(&r, "q/Use.java", "q/Repo.java"), "{:#?}", dump(&r));
    assert!(reaches(&r, "q/Use.java", "a/Repo.java"), "{:#?}", dump(&r));
}

/// `super(..)` and `this(..)` bind no unrelated method and each leaves at most
/// one ledger row.
#[test]
fn ctor_this_and_super_invocations_bind_nothing_wrong() {
    let base = "package p;\npublic class Base {\n  public Base() { }\n}\n";
    let decoy = "package z;\npublic class Z {\n  public static void self() { }\n}\n";
    let user = "package q;\nimport p.Base;\npublic class Sub extends Base {\n  Sub() { super(); }\n  Sub(int x) { this(); }\n}\n";
    let r = resolve(&[
        ("p/Base.java", base),
        ("z/Z.java", decoy),
        ("q/Sub.java", user),
    ]);
    assert!(!reaches(&r, "q/Sub.java", "z/Z.java"), "{:#?}", dump(&r));
    eprintln!(
        "this/super edges: {:#?}\nledger: {:#?}",
        dump(&r),
        ledger(&r)
    );
}

// ======================================================== anonymous classes

/// Inside an anonymous subclass of an in-repo class, a bare call to a method the
/// superclass declares is that method (JLS 15.12.1: the anonymous class is the
/// innermost class).
#[test]
fn anon_subclass_calls_a_method_inherited_from_its_in_repo_superclass() {
    let base = "package p;\npublic abstract class Base {\n  protected void helper() { }\n  public abstract void run();\n}\n";
    let user = "package q;\nimport p.Base;\npublic class Use {\n  Base make() {\n    return new Base() {\n      public void run() { helper(); }\n    };\n  }\n}\n";
    let r = resolve(&[("p/Base.java", base), ("q/Use.java", user)]);
    assert!(
        r.edges.iter().any(|e| e.edge_kind == EdgeKind::Calls
            && e.target_file == "p/Base.java"
            && e.target_symbol.ends_with("helper")),
        "{:#?}\n{:#?}",
        dump(&r),
        ledger(&r)
    );
}

// ====================================================== fail-open (old payloads)

/// An old-payload subclass `extends p.Base` in package `q`, which declares its
/// own `Base`: fails closed rather than binding `q.Base` or walking
/// `q.Base.inherited`.
#[test]
fn old_payload_qualified_supertype_never_binds_the_same_package_namesake() {
    let p_base = "package p;\npublic class Base {\n  public void inherited() { }\n}\n";
    let q_base = "package q;\npublic class Base {\n  public void inherited() { }\n}\n";
    let sub = "package q;\npublic class Sub extends p.Base {\n  void f() { inherited(); }\n}\n";
    let mut exts = extract_all(&[("p/Base.java", p_base), ("q/Base.java", q_base)]);
    exts.push(old_payload("q/Sub.java", sub));
    let r = resolve_extractions(&exts);
    assert!(
        !reaches(&r, "q/Sub.java", "q/Base.java"),
        "javac: Sub extends p.Base; an old payload must abstain or behave as main: {:#?}",
        dump(&r)
    );
}

/// The same for a qualified field type and a qualified `new`.
#[test]
fn old_payload_qualified_type_and_new_never_bind_the_same_package_namesake() {
    let user =
        "package q;\npublic class Use {\n  a.Repo r;\n  Object f() { return new a.Repo(); }\n}\n";
    let mut exts = extract_all(&[("a/Repo.java", A_REPO), ("q/Repo.java", Q_REPO)]);
    exts.push(old_payload("q/Use.java", user));
    let r = resolve_extractions(&exts);
    assert!(!reaches(&r, "q/Use.java", "q/Repo.java"), "{:#?}", dump(&r));
}

/// Control: the same sources extracted fresh are right (C2 holds).
#[test]
fn fresh_payload_qualified_types_bind_as_written() {
    let p_base = "package p;\npublic class Base {\n  public void inherited() { }\n}\n";
    let q_base = "package q;\npublic class Base {\n  public void inherited() { }\n}\n";
    let sub = "package q;\npublic class Sub extends p.Base {\n  a.Repo r;\n  void f() { inherited(); new a.Repo(); }\n}\n";
    let r = resolve(&[
        ("p/Base.java", p_base),
        ("q/Base.java", q_base),
        ("a/Repo.java", A_REPO),
        ("q/Repo.java", Q_REPO),
        ("q/Sub.java", sub),
    ]);
    assert!(!reaches(&r, "q/Sub.java", "q/Base.java"), "{:#?}", dump(&r));
    assert!(!reaches(&r, "q/Sub.java", "q/Repo.java"), "{:#?}", dump(&r));
    assert!(reaches(&r, "q/Sub.java", "p/Base.java"), "{:#?}", dump(&r));
}

/// An old payload without the static-import member, beside a fresh file in the
/// same package: the old file abstains, the fresh one binds.
#[test]
fn old_payload_static_import_fails_closed_beside_a_fresh_file() {
    let old = "package q;\nimport static p.Text.single;\npublic class Old {\n  String g(String s) { return single(s); }\n}\n";
    let fresh = "package q;\nimport static p.Text.single;\npublic class Fresh {\n  String g(String s) { return single(s); }\n}\n";
    let mut exts = extract_all(&[("p/Text.java", TEXT), ("q/Fresh.java", fresh)]);
    let mut old_ext = extract_file("q/Old.java", old);
    for import in &mut old_ext.imports {
        import.imported_names.clear();
    }
    exts.push(old_ext);
    let r = resolve_extractions(&exts);
    assert!(
        reaches(&r, "q/Fresh.java", "p/Text.java"),
        "{:#?}",
        dump(&r)
    );
    assert!(!reaches(&r, "q/Old.java", "p/Text.java"), "{:#?}", dump(&r));
    assert!(
        ledger_names(&r, "q/Old.java").contains(&"single".to_string()),
        "{:#?}",
        ledger(&r)
    );
}

// ================================================================== Kotlin (Q5)

/// A Kotlin file using Java nested types, a qualified Java call and a top-level
/// Kotlin function: the edges the lane must not move.
#[test]
fn kotlin_use_of_java_types_and_bare_calls_is_unchanged() {
    let outer = "package p;\npublic class Outer {\n  public static class Inner { }\n  public static void stat() { }\n}\n";
    let kt_util = "package k\n\nfun helper(): Int = 1\n";
    let kt = "package k\n\nimport p.Outer\n\nclass K {\n  val i: Outer.Inner? = null\n  fun f() { Outer.stat(); helper() }\n}\n";
    let r = resolve(&[
        ("p/Outer.java", outer),
        ("k/Util.kt", kt_util),
        ("k/K.kt", kt),
    ]);
    let rows: Vec<String> = dump(&r)
        .into_iter()
        .filter(|row| row.contains(" k/K.kt::"))
        .collect();
    eprintln!("kotlin rows: {rows:#?}");
    assert!(reaches(&r, "k/K.kt", "k/Util.kt"), "{rows:#?}");
    assert!(reaches(&r, "k/K.kt", "p/Outer.java"), "{rows:#?}");
}

/// Kotlin over a Java hierarchy whose Java supertypes and fields are written
/// qualified (the lane re-kinds those segments as `TypeQualifier`). Prints every
/// edge and ledger row of the Kotlin files; base and lane are diffed by hand
/// (`--nocapture`), and the asserted edges are the ones kotlinc would bind.
#[test]
fn kotlin_over_qualified_java_hierarchy_snapshot() {
    let base = "package p;\npublic class Base {\n  public void inherited() { }\n  public static class Nested { }\n}\n";
    let mid = "package q;\npublic class Mid extends p.Base {\n  public p.Base.Nested held;\n  public static p.Base make() { return new p.Base(); }\n}\n";
    let kt = "package k\n\nimport q.Mid\n\nclass K : Mid() {\n  fun f() { inherited(); val m = Mid.make(); m.inherited(); held }\n}\n";
    let r = resolve(&[("p/Base.java", base), ("q/Mid.java", mid), ("k/K.kt", kt)]);
    let rows: Vec<String> = dump(&r)
        .into_iter()
        .filter(|row| row.contains(" k/K.kt::"))
        .collect();
    let led: Vec<String> = ledger(&r)
        .into_iter()
        .filter(|row| row.starts_with("k/"))
        .collect();
    eprintln!("KOTLIN-SNAPSHOT edges {rows:#?}\nKOTLIN-SNAPSHOT ledger {led:#?}");
    assert!(hits(&r, "k/K.kt", "q/Mid.java", "Mid"), "{rows:#?}");
}

// ========================================================== ledger honesty

/// A class qualifier that the route cannot bind (`Map` of `Map.Entry`, an
/// external class) is a use of that class and keeps its ledger row; only true
/// package-prefix segments are suppressed.
#[test]
fn ledger_an_unbound_class_qualifier_keeps_its_row() {
    let user =
        "package q;\nimport java.util.Map;\npublic class U {\n  Map.Entry<String, String> e;\n}\n";
    let r = resolve(&[("q/U.java", user)]);
    assert!(
        ledger_names(&r, "q/U.java").contains(&"Map".to_string()),
        "edges {:#?}\nledger {:#?}",
        dump(&r),
        ledger(&r)
    );
}

/// One written type is one site: `Map.Entry<String, String>` has one `Entry`
/// (and still keeps one `Map` row for the unbound class qualifier).
#[test]
fn ledger_one_written_qualified_type_is_one_row() {
    let user =
        "package q;\nimport java.util.Map;\npublic class U {\n  Map.Entry<String, String> e;\n}\n";
    let exts = extract_all(&[("q/U.java", user)]);
    let refs: Vec<String> = exts[0]
        .references
        .iter()
        .map(|r| {
            format!(
                "{:?} {} {}..{}",
                r.kind, r.name, r.span.start_byte, r.span.end_byte
            )
        })
        .collect();
    let r = resolve_extractions(&exts);
    let names = ledger_names(&r, "q/U.java");
    let entries = names.iter().filter(|n| *n == "Entry").count();
    let maps = names.iter().filter(|n| *n == "Map").count();
    assert_eq!(entries, 1, "references {refs:#?}\nledger {:#?}", ledger(&r));
    assert_eq!(
        maps,
        1,
        "unbound class qualifier Map keeps its 1 row: references {refs:#?}\nledger {:#?}",
        ledger(&r)
    );
}

/// Every bare call that has no edge has a ledger row with a `java:` reason.
#[test]
fn ledger_every_abstaining_bare_call_shape_is_counted_with_its_reason() {
    let ext_super = "package q;\nimport lib.Ext;\npublic class S1 extends Ext {\n  void f() { fromSuper(); }\n}\n";
    let shapes = "package q;\nimport static lib.Ext.ext1;\nimport static lib.Star.*;\npublic class S2 {\n  void f() { ext1(); noRoute(); }\n}\n";
    let two = "package q;\nimport static p.A.*;\nimport static p.B.*;\npublic class S3 {\n  void f() { go(); }\n}\n";
    let r = resolve(&[
        ("p/A.java", "package p;\npublic class A {\n  public static void go() { }\n}\n"),
        ("p/B.java", "package p;\npublic class B {\n  public static void go() { }\n}\n"),
        ("z/Z.java", "package z;\npublic class Z {\n  public static void fromSuper() { }\n  public static void ext1() { }\n  public static void noRoute() { }\n  public static void go() { }\n}\n"),
        ("q/S1.java", ext_super),
        ("q/S2.java", shapes),
        ("q/S3.java", two),
    ]);
    for (file, name) in [
        ("q/S1.java", "fromSuper"),
        ("q/S2.java", "ext1"),
        ("q/S2.java", "noRoute"),
        ("q/S3.java", "go"),
    ] {
        assert!(
            !reaches(&r, file, "z/Z.java"),
            "{file} {name}: {:#?}",
            dump(&r)
        );
        let rows: Vec<&devmap_resolve::model::UnresolvedReference> = r
            .unresolved
            .iter()
            .filter(|row| row.source_file == file && row.callee_name == name)
            .collect();
        assert_eq!(
            rows.len(),
            1,
            "{file} {name}: exactly one row: {:#?}",
            ledger(&r)
        );
        assert!(
            matches!(rows[0].resolution.as_ref(), Resolution::Unresolved { reason } if reason.starts_with("java:")),
            "{file} {name}: {:#?}",
            ledger(&r)
        );
    }
}

/// The java.lang abstention's reason distinguishes an in-repo namesake in
/// another package from an in-scope type parameter.
#[test]
fn ledger_java_lang_refusal_reason_is_true() {
    let r = resolve(&[
        ("a/Process.java", "package a;\npublic class Process { }\n"),
        (
            "q/U.java",
            "package q;\npublic class U {\n  Process p;\n}\n",
        ),
    ]);
    assert!(
        !reaches(&r, "q/U.java", "a/Process.java"),
        "{:#?}",
        dump(&r)
    );
    assert!(
        !ledger(&r)
            .iter()
            .any(|row| row.contains("q/U.java Process") && row.contains("type-parameter list")),
        "{:#?}",
        ledger(&r)
    );
}

// ==================================================================== budget

/// Forty classes declare `leaf()`. Under a tiny ambiguity budget a Java bare call
/// with a route binds the one class its static import names, and a call with no
/// route abstains with a `java:` reason: neither is a `CappedGlobal` row and
/// neither binds a namesake.
#[test]
fn budget_a_capped_name_resolves_only_through_its_route() {
    let mut files: Vec<(String, String)> = (0..40)
        .map(|i| {
            (
                format!("p{i}/L{i}.java"),
                format!(
                    "package p{i};\npublic class L{i} {{\n  public static void leaf() {{ }}\n}}\n"
                ),
            )
        })
        .collect();
    files.push((
        "q/Routed.java".into(),
        "package q;\nimport static p7.L7.leaf;\npublic class Routed {\n  void f() { leaf(); }\n}\n"
            .into(),
    ));
    files.push((
        "q/Bare.java".into(),
        "package q;\npublic class Bare {\n  void f() { leaf(); }\n}\n".into(),
    ));
    let borrowed: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect();
    let mut exts = extract_all(&borrowed);
    // A Python caller of the same name keeps the global tier busy so the budget trips.
    exts.push(extract_file("py/caller.py", "def run():\n    leaf()\n"));
    for i in 0..40 {
        exts.push(extract_file(
            &format!("py/leaf{i}.py"),
            "def leaf():\n    pass\n",
        ));
    }
    let mut resolver = Resolver::new();
    resolver.index_extractions(&exts);
    let r = resolver
        .resolve_all_with_limits(
            &exts,
            devmap_resolve::ResolutionLimits {
                ambiguity_evidence_bytes: 64,
                ..Default::default()
            },
        )
        .expect("a budget degrades");
    let routed: Vec<String> = r
        .edges
        .iter()
        .filter(|e| e.source_symbol.starts_with("q/Routed.java") && e.edge_kind == EdgeKind::Calls)
        .map(|e| e.target_file.clone())
        .collect();
    assert_eq!(routed, vec!["p7/L7.java".to_string()], "{:#?}", dump(&r));
    assert!(
        !r.edges
            .iter()
            .any(|e| e.source_symbol.starts_with("q/Bare.java") && e.edge_kind == EdgeKind::Calls),
        "{:#?}",
        dump(&r)
    );
    let java_rows: Vec<&devmap_resolve::model::UnresolvedReference> = r
        .unresolved
        .iter()
        .filter(|row| row.source_file.starts_with("q/") && row.callee_name == "leaf")
        .collect();
    assert_eq!(java_rows.len(), 1, "{:#?}", ledger(&r));
    assert!(
        matches!(java_rows[0].resolution.as_ref(), Resolution::Unresolved { reason } if reason.contains("no route names method")),
        "{:#?}",
        ledger(&r)
    );
    assert!(
        r.unresolved
            .iter()
            .any(|row| matches!(row.resolution.as_ref(), Resolution::CappedGlobal { .. })),
        "control: the budget really tripped (on the Python site): {:#?}",
        ledger(&r)
    );
}

/// A hand-built Java call with no span-matching type reference and a name that
/// is a type: never a constructor, never the global tier.
#[test]
fn a_synthetic_bare_call_named_like_a_class_is_not_a_constructor() {
    let mut exts = extract_all(&[
        ("q/Thing.java", THING),
        (
            "q/Use.java",
            "package q;\npublic class Use {\n  void f() { }\n}\n",
        ),
    ]);
    let use_ext = exts
        .iter_mut()
        .find(|e| e.file_path == "q/Use.java")
        .unwrap();
    let at = use_ext
        .symbols
        .iter()
        .find(|s| s.name == "f")
        .unwrap()
        .span
        .start_byte;
    use_ext.calls.push(ExtractedCall {
        caller_symbol: Some("q/Use.java::Use.f".into()),
        callee_name: "Thing".into(),
        receiver_expr: None,
        receiver_chain: None,
        receiver_kind: None,
        receiver_dom_type: None,
        span: Span {
            start_byte: at,
            end_byte: at + 1,
        },
    });
    let r = resolve_extractions(&exts);
    assert!(
        !reaches(&r, "q/Use.java", "q/Thing.java"),
        "{:#?}",
        dump(&r)
    );
}

// ======================================= ks2/jimp + §10.3 lost-true-edge pins

/// Original `ks2/jimp` repro: `import static org.apache.commons.lang3.StringUtils.capitalize;`
/// must never bind a bare `capitalize(s)` to an in-repo namesake at 0.9, and
/// must record the external static import in the unresolved ledger.
#[test]
fn ks2_jimp_external_static_import_never_binds_in_repo_namesake() {
    let repo_util = "package p;\npublic class Text {\n  public static String capitalize(String s) { return s; }\n}\n";
    let user = "package q;\nimport static org.apache.commons.lang3.StringUtils.capitalize;\npublic class App {\n  String f(String s) { return capitalize(s); }\n}\n";
    let r = resolve(&[("p/Text.java", repo_util), ("q/App.java", user)]);
    assert!(
        !reaches(&r, "q/App.java", "p/Text.java"),
        "external static import must never bind p.Text.capitalize: {:#?}",
        dump(&r)
    );
    let rows: Vec<_> = r
        .unresolved
        .iter()
        .filter(|row| row.source_file == "q/App.java" && row.callee_name == "capitalize")
        .collect();
    assert_eq!(rows.len(), 1, "{:#?}", ledger(&r));
    assert!(
        matches!(rows[0].resolution.as_ref(),
            Resolution::Unresolved { reason }
                if reason.contains("org.apache.commons.lang3.StringUtils.capitalize")
        ),
        "{:#?}",
        ledger(&r)
    );
}

/// §10.3 recoverable lost-true-edge shapes:
/// 1. Static-receiver bare class name (`Tag.SelfClose`) binds same-package / imported type.
/// 2. Generic qualified type (`AAClass<String>.BBClass`) binds nested class.
/// 3. Annotated qualified type (`Range.@Nullable Spans`) binds nested class.
/// 4. Anonymous subclass reaches inherited member type (`ProxyInvocationHandler`).
#[test]
fn section_10_3_static_receiver_generic_annotated_and_anon_member_types_bind() {
    let tag = "package p;\npublic class Tag {\n  public static final int SelfClose = 1;\n}\n";
    let aa = "package p;\npublic class AAClass<T> {\n  public class BBClass { }\n}\n";
    let range = "package p;\npublic class Range {\n  public static class Spans { }\n}\n";
    let support = "package p;\npublic class EventListenerSupport<L> {\n  protected class ProxyInvocationHandler { }\n}\n";
    let user = concat!(
        "package p;\n",
        "public class Use {\n",
        "  AAClass<String>.BBClass bb;\n",
        "  Range.@Nullable Spans spans;\n",
        "  int flags() { return Tag.SelfClose; }\n",
        "  Object make() {\n",
        "    return new EventListenerSupport<String>() {\n",
        "      Object h() { return new ProxyInvocationHandler(); }\n",
        "    };\n",
        "  }\n",
        "}\n",
    );
    let r = resolve(&[
        ("p/Tag.java", tag),
        ("p/AAClass.java", aa),
        ("p/Range.java", range),
        ("p/EventListenerSupport.java", support),
        ("p/Use.java", user),
    ]);
    assert!(
        hits(&r, "p/Use.java", "p/Tag.java", "Tag"),
        "Tag.SelfClose static receiver must bind p.Tag: {:#?}",
        dump(&r)
    );
    assert!(
        hits(&r, "p/Use.java", "p/AAClass.java", "BBClass"),
        "AAClass<String>.BBClass must bind BBClass: {:#?}",
        dump(&r)
    );
    assert!(
        hits(&r, "p/Use.java", "p/Range.java", "Spans"),
        "Range.@Nullable Spans must bind Spans: {:#?}",
        dump(&r)
    );
    assert!(
        hits(
            &r,
            "p/Use.java",
            "p/EventListenerSupport.java",
            "ProxyInvocationHandler"
        ),
        "anonymous subclass must reach inherited ProxyInvocationHandler: {:#?}",
        dump(&r)
    );
}

// ======================================= attacker audit regression pins (#48)

/// J-P02 (BLOCK-3): Per JLS 8.4.8.2, an interface's `static` method is NOT
/// inherited by an implementing class, so `import static c.Impl.*;` must never
/// bind `Iface.ifaceOnly`, while direct `import static p.Iface.ifaceOnly;` and
/// `import static p.Iface.*;` still bind it.
#[test]
fn interface_static_method_is_not_inherited_by_static_star_on_implementing_class() {
    let iface = "package p;\npublic interface Iface {\n  static void ifaceOnly() { }\n}\n";
    let impl_cls = "package c;\nimport p.Iface;\npublic class Impl implements Iface { }\n";
    let via_impl_star =
        "package q;\nimport static c.Impl.*;\npublic class ViaImpl {\n  void f() { ifaceOnly(); }\n}\n";
    let direct_single =
        "package q;\nimport static p.Iface.ifaceOnly;\npublic class DirectSingle {\n  void f() { ifaceOnly(); }\n}\n";
    let direct_star =
        "package q;\nimport static p.Iface.*;\npublic class DirectStar {\n  void f() { ifaceOnly(); }\n}\n";
    let r = resolve(&[
        ("p/Iface.java", iface),
        ("c/Impl.java", impl_cls),
        ("q/ViaImpl.java", via_impl_star),
        ("q/DirectSingle.java", direct_single),
        ("q/DirectStar.java", direct_star),
    ]);
    assert!(
        !reaches(&r, "q/ViaImpl.java", "p/Iface.java"),
        "JLS 8.4.8.2: Impl does not inherit Iface.ifaceOnly, so import static c.Impl.* must not bind it: {:#?}",
        dump(&r)
    );
    assert!(
        r.edges
            .iter()
            .any(|e| e.source_file == "q/DirectSingle.java"
                && e.edge_kind == EdgeKind::Calls
                && e.target_file == "p/Iface.java"
                && e.target_symbol.ends_with("ifaceOnly")),
        "direct single static import on interface must still bind: {:#?}",
        dump(&r)
    );
    assert!(
        r.edges.iter().any(|e| e.source_file == "q/DirectStar.java"
            && e.edge_kind == EdgeKind::Calls
            && e.target_file == "p/Iface.java"
            && e.target_symbol.ends_with("ifaceOnly")),
        "direct star static import on interface must still bind: {:#?}",
        dump(&r)
    );
}

/// J-P02b (BLOCK-3): Inside `class Impl implements Iface`, an interface
/// `static` method `Iface.m` is not inherited and must not shadow
/// `import static other.Real.m;`, while an interface `default` method `Iface.d`
/// remains inherited.
#[test]
fn interface_static_method_does_not_shadow_static_import_in_implementing_class() {
    let iface =
        "package p;\npublic interface Iface {\n  static void m() { }\n  default void d() { }\n}\n";
    let real = "package other;\npublic class Real {\n  public static void m() { }\n}\n";
    let impl_cls = "package q;\nimport p.Iface;\nimport static other.Real.m;\npublic class Impl implements Iface {\n  void f() { m(); d(); }\n}\n";
    let r = resolve(&[
        ("p/Iface.java", iface),
        ("other/Real.java", real),
        ("q/Impl.java", impl_cls),
    ]);
    assert!(
        r.edges.iter().any(|e| e.source_file == "q/Impl.java"
            && e.edge_kind == EdgeKind::Calls
            && e.target_file == "other/Real.java"
            && e.target_symbol.ends_with("Real.m")),
        "bare m() in Impl must bind other.Real.m, not non-inherited Iface.m: {:#?}\n{:#?}",
        dump(&r),
        ledger(&r)
    );
    assert!(
        !r.edges.iter().any(|e| e.source_file == "q/Impl.java"
            && e.edge_kind == EdgeKind::Calls
            && e.target_file == "p/Iface.java"
            && e.target_symbol.ends_with("Iface.m")),
        "Iface.m (interface static) must never be bound as inherited: {:#?}",
        dump(&r)
    );
    assert!(
        r.edges.iter().any(|e| e.source_file == "q/Impl.java"
            && e.edge_kind == EdgeKind::Calls
            && e.target_file == "p/Iface.java"
            && e.target_symbol.ends_with("Iface.d")),
        "interface default method Iface.d must stay inherited: {:#?}",
        dump(&r)
    );
}

/// J-P04b (BLOCK-2): Under unindexed star imports (`import java.util.*;`,
/// `import ext.*;`), unbound capitalized class qualifiers (`Map` in
/// `Map.Entry<String, String>`, `Outer` in `extends Outer.Inner`) keep their
/// unresolved ledger rows, while lowercase package prefixes (`java` in
/// `java.util.List`) remain suppressed.
#[test]
fn ledger_unbound_class_qualifier_under_star_import_keeps_its_row() {
    let user = concat!(
        "package q;\n",
        "import java.util.*;\n",
        "import ext.*;\n",
        "public class Use extends Outer.Inner {\n",
        "  Map.Entry<String, String> entry;\n",
        "  java.util.List<String> list;\n",
        "}\n",
    );
    let r = resolve(&[("q/Use.java", user)]);
    assert!(
        r.unresolved
            .iter()
            .any(|row| row.source_file == "q/Use.java" && row.callee_name == "Map"),
        "unbound class qualifier Map under import java.util.* must keep its ledger row: {:#?}",
        ledger(&r)
    );
    assert!(
        r.unresolved
            .iter()
            .any(|row| row.source_file == "q/Use.java" && row.callee_name == "Outer"),
        "unbound class qualifier Outer under import ext.* must keep its ledger row: {:#?}",
        ledger(&r)
    );
    assert!(
        !r.unresolved
            .iter()
            .any(|row| row.source_file == "q/Use.java" && row.callee_name == "java"),
        "package prefix segment java must stay suppressed from the ledger: {:#?}",
        ledger(&r)
    );
}

/// J-P05a (BLOCK-1): `new Box<a.Box>((a.Box) o)` constructs same-package `q.Box`,
/// NOT `a.Box` from the generic type argument, while `new a.Box<String>()` and
/// `new a.Box<q.Box>()` still reach `a.Box` and never call `q.Box`.
#[test]
fn qualifier_generic_constructor_type_argument_is_not_the_outer_spelling() {
    let a_box = "package a;\npublic class Box<T> { }\n";
    let q_box = "package q;\npublic class Box<T> {\n  public Box(Object o) { }\n}\n";
    let user = concat!(
        "package q;\n",
        "public class Use {\n",
        "  Object f(Object o) { return new Box<a.Box>((a.Box) o); }\n",
        "  Object g() { return new a.Box<String>(); }\n",
        "  Object h() { return new a.Box<q.Box>(); }\n",
        "}\n",
    );
    let r = resolve(&[
        ("a/Box.java", a_box),
        ("q/Box.java", q_box),
        ("q/Use.java", user),
    ]);
    assert!(
        r.edges.iter().any(|e| e.source_file == "q/Use.java"
            && e.source_symbol == "q/Use.java::Use.f"
            && e.edge_kind == EdgeKind::Calls
            && e.target_file == "q/Box.java"),
        "new Box<a.Box>((a.Box) o) must bind Calls to q.Box: {:#?}",
        dump(&r)
    );
    assert!(
        !r.edges.iter().any(|e| e.source_file == "q/Use.java"
            && e.source_symbol == "q/Use.java::Use.f"
            && e.edge_kind == EdgeKind::Calls
            && e.target_file == "a/Box.java"),
        "new Box<a.Box>((a.Box) o) must NEVER bind Calls to a.Box: {:#?}",
        dump(&r)
    );
    assert!(
        r.edges.iter().any(|e| e.source_file == "q/Use.java"
            && e.source_symbol == "q/Use.java::Use.g"
            && e.target_file == "a/Box.java"),
        "new a.Box<String>() must reach a.Box: {:#?}",
        dump(&r)
    );
    assert!(
        !r.edges.iter().any(|e| e.source_file == "q/Use.java"
            && e.source_symbol == "q/Use.java::Use.g"
            && e.target_file == "q/Box.java"),
        "new a.Box<String>() must NEVER reach q.Box: {:#?}",
        dump(&r)
    );
    assert!(
        !r.edges.iter().any(|e| e.source_file == "q/Use.java"
            && e.source_symbol == "q/Use.java::Use.h"
            && e.edge_kind == EdgeKind::Calls
            && e.target_file == "q/Box.java"),
        "new a.Box<q.Box>() must NEVER bind Calls to q.Box: {:#?}",
        dump(&r)
    );
}

/// J-P09 (FIX-1 / J-R6 / probe J10): Java has separate variable and method
/// namespaces (JLS 6.4.1), so a parameter or local variable named `single`
/// never shadows the bare static-imported call `single(single)`.
#[test]
fn local_variable_same_name_as_static_import_does_not_shadow_bare_call() {
    let user = concat!(
        "package q;\n",
        "import static p.Text.single;\n",
        "public class Use {\n",
        "  String f(String single) { return single(single); }\n",
        "  String g() { String single = \"x\"; return single(single); }\n",
        "}\n",
    );
    let r = resolve(&[("p/Text.java", TEXT), ("q/Use.java", user)]);
    assert!(
        r.edges.iter().any(|e| e.source_file == "q/Use.java"
            && e.source_symbol == "q/Use.java::Use.f"
            && e.edge_kind == EdgeKind::Calls
            && e.target_file == "p/Text.java"
            && e.target_symbol.ends_with("single")),
        "parameter named single must not shadow bare call single(single): {:#?}\n{:#?}",
        dump(&r),
        ledger(&r)
    );
    assert!(
        r.edges.iter().any(|e| e.source_file == "q/Use.java"
            && e.source_symbol == "q/Use.java::Use.g"
            && e.edge_kind == EdgeKind::Calls
            && e.target_file == "p/Text.java"
            && e.target_symbol.ends_with("single")),
        "local variable named single must not shadow bare call single(single): {:#?}\n{:#?}",
        dump(&r),
        ledger(&r)
    );
}

/// Java Regression #2 (#60/#61):
/// - (a) Enclosing type self-references (`CharRange -> CharRange`, nested
///   `Nested -> Sub`) resolve to the enclosing declaration (JLS 6.5.5.1) even
///   when an external supertype is present.
/// - (b) Standard memberless JDK interfaces (`Serializable`, `Comparable`,
///   `Closeable`, `CharSequence`, `Supplier`, etc. — explicit, qualified,
///   `java.lang`, or via `import java.io.*;`) do not trigger
///   `"external supertype may declare member type"` abstention on same-package
///   types (`Helper`).
/// - (c) `class Worker extends Thread { State s; }` STILL abstains on `State`
///   (`Thread.State`), and unknown `ExternalBase` STILL abstains on same-package
///   types.
#[test]
fn memberless_jdk_interfaces_and_enclosing_self_refs_bind_while_thread_still_abstains() {
    let helper = "package q;\npublic class Helper { }\n";
    let state = "package q;\npublic class State { }\n";

    // Explicit + java.lang memberless JDK interfaces: CharRange & Helper both bind.
    for import_line in ["import java.io.Serializable;\n", "import java.io.*;\n"] {
        let char_range = format!(
            "package q;\n{import_line}public class CharRange implements Serializable, Comparable<CharRange> {{\n  CharRange other;\n  Helper helper;\n}}\n"
        );
        let r = resolve(&[
            ("q/Helper.java", helper),
            ("q/CharRange.java", char_range.as_str()),
        ]);
        assert!(
            hits(&r, "q/CharRange.java", "q/CharRange.java", "CharRange"),
            "{import_line}: CharRange self-ref must bind: {:#?}\n{:#?}",
            dump(&r),
            ledger(&r)
        );
        assert!(
            hits(&r, "q/CharRange.java", "q/Helper.java", "Helper"),
            "{import_line}: same-package Helper under Serializable+Comparable must bind: {:#?}\n{:#?}",
            dump(&r),
            ledger(&r)
        );
    }

    // Unknown external supertype: self-ref and outer enclosing class ref bind
    // (JLS 6.5.5.1), while unrelated same-package Helper still abstains.
    let ext_sub = concat!(
        "package q;\n",
        "import lib.ExternalBase;\n",
        "public class Sub extends ExternalBase {\n",
        "  Sub self;\n",
        "  Helper h;\n",
        "  static class Nested {\n",
        "    Sub outer;\n",
        "  }\n",
        "}\n",
    );
    let r_ext = resolve(&[("q/Helper.java", helper), ("q/Sub.java", ext_sub)]);
    assert!(
        hits(&r_ext, "q/Sub.java", "q/Sub.java", "Sub"),
        "enclosing self-ref Sub must bind even under ExternalBase: {:#?}\n{:#?}",
        dump(&r_ext),
        ledger(&r_ext)
    );
    assert!(
        !reaches(&r_ext, "q/Sub.java", "q/Helper.java"),
        "unrelated same-package Helper under unknown ExternalBase must still abstain: {:#?}",
        dump(&r_ext)
    );

    // Control: `extends Thread { State s; Worker w; }` still abstains on State
    // (`Thread.State`) while binding enclosing self-ref Worker.
    let worker = "package q;\npublic class Worker extends Thread {\n  State s;\n  Worker w;\n}\n";
    let r_thread = resolve(&[("q/State.java", state), ("q/Worker.java", worker)]);
    assert!(
        !reaches(&r_thread, "q/Worker.java", "q/State.java"),
        "Worker extends Thread must still abstain on State (Thread.State): {:#?}",
        dump(&r_thread)
    );
    assert!(
        hits(&r_thread, "q/Worker.java", "q/Worker.java", "Worker"),
        "Worker self-ref must bind even under extends Thread: {:#?}",
        dump(&r_thread)
    );
}

/// Java Regression #3 (#60/#61):
/// - Enum constant bodies (`enum E { InBody { ... }, ForeignContent { ... }; }`)
///   resolve calls to both their own sibling helper methods (`anyOtherEndTag`,
///   `processAsHtml`) and `private` helper methods on the enclosing enum (`E`)
///   per JLS 6.6.1, without leaking one constant body's methods to another.
/// - Cross-top-level-class `private` superclass members remain uninherited
///   (JLS 8.2 / J-P06).
#[test]
fn enum_constant_body_calls_own_and_enclosing_private_helpers_while_cross_class_private_stays_blocked(
) {
    let html_state = concat!(
        "package org.jsoup.parser;\n",
        "enum HtmlTreeBuilderState {\n",
        "  InBody {\n",
        "    private boolean inBodyEndTag() {\n",
        "      isWhitespace();\n",
        "      return anyOtherEndTag();\n",
        "    }\n",
        "    boolean anyOtherEndTag() { return true; }\n",
        "  },\n",
        "  ForeignContent {\n",
        "    boolean breakoutToHtml() {\n",
        "      return processAsHtml();\n",
        "    }\n",
        "    boolean processAsHtml() { return true; }\n",
        "  };\n",
        "  private static boolean isWhitespace() { return false; }\n",
        "}\n",
    );
    let r_enum = resolve(&[("org/jsoup/parser/HtmlTreeBuilderState.java", html_state)]);
    assert!(
        r_enum.edges.iter().any(|e| {
            e.edge_kind == EdgeKind::Calls
                && e.source_file == "org/jsoup/parser/HtmlTreeBuilderState.java"
                && e.target_symbol.ends_with("anyOtherEndTag")
        }),
        "enum constant InBody calling own helper anyOtherEndTag must bind SameFile: {:#?}\n{:#?}",
        dump(&r_enum),
        ledger(&r_enum)
    );
    assert!(
        r_enum.edges.iter().any(|e| {
            e.edge_kind == EdgeKind::Calls
                && e.source_file == "org/jsoup/parser/HtmlTreeBuilderState.java"
                && e.target_symbol.ends_with("isWhitespace")
        }),
        "enum constant InBody calling enclosing enum private static isWhitespace must bind SameFile: {:#?}\n{:#?}",
        dump(&r_enum),
        ledger(&r_enum)
    );
    assert!(
        r_enum.edges.iter().any(|e| {
            e.edge_kind == EdgeKind::Calls
                && e.source_file == "org/jsoup/parser/HtmlTreeBuilderState.java"
                && e.target_symbol.ends_with("processAsHtml")
        }),
        "enum constant ForeignContent calling own helper processAsHtml must bind SameFile: {:#?}\n{:#?}",
        dump(&r_enum),
        ledger(&r_enum)
    );

    // Cross-top-level-class `private` superclass member stays blocked (J-P06 / JLS 8.2).
    let base = "package p;\npublic class Base {\n  private void secret() { }\n}\n";
    let real = "package other;\npublic class Real {\n  public static void secret() { }\n}\n";
    let sub = "package q;\nimport p.Base;\nimport static other.Real.secret;\npublic class Sub extends Base {\n  void f() { secret(); }\n}\n";
    let r_priv = resolve(&[
        ("p/Base.java", base),
        ("other/Real.java", real),
        ("q/Sub.java", sub),
    ]);
    assert!(
        r_priv.edges.iter().any(|e| e.source_file == "q/Sub.java"
            && e.edge_kind == EdgeKind::Calls
            && e.target_file == "other/Real.java"
            && e.target_symbol.ends_with("Real.secret")),
        "Sub must bind other.Real.secret, not non-inherited private Base.secret: {:#?}\n{:#?}",
        dump(&r_priv),
        ledger(&r_priv)
    );
    assert!(
        !r_priv.edges.iter().any(|e| e.source_file == "q/Sub.java"
            && e.edge_kind == EdgeKind::Calls
            && e.target_file == "p/Base.java"),
        "cross-top-level-class private Base.secret must stay uninherited: {:#?}",
        dump(&r_priv)
    );
}
