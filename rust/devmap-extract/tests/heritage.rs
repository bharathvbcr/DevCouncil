//! W1.2 — supertypes are extracted, per language, from measured node kinds.
//!
//! `ReferenceKind::Heritage`, `EdgeKind::Extends` and `EdgeKind::Implements`
//! were all declared and none produced. The consumer side was already written —
//! `resolver.rs` reads `Heritage` to set `prefer_types` — so the variant was
//! dead on the producer side only, and a superclass name arrived as
//! `ReferenceKind::Name`, indistinguishable from any other identifier. A method
//! reached only through its base type therefore had no inbound edge, which made
//! every override a candidate `extracted` false positive.
//!
//! **Every node kind here was read off a real parse**, not recalled. The
//! per-language matrix below is the record of that: it is the test that fails
//! when a grammar renames `superclass` to `extends_clause`, which is exactly
//! the silent regression an identity fixture cannot catch.

use devmap_extract::extract_file;
use devmap_extract::model::ReferenceKind;

/// `(label, path, source, expected extends, expected implements)`.
///
/// Sources are minimal on purpose: each exercises one grammar's heritage
/// clause and nothing else, so a failure names the grammar rather than
/// something incidental about the fixture.
/// One row of [`MATRIX`]: label, path, source, expected `extends`, expected
/// `implements`.
///
/// Named rather than written inline for two reasons that both apply: clippy
/// refuses a tuple this wide, and at the use site five anonymous fields — two
/// of them `&[&str]` — say nothing about which is which.
type HeritageCase = (
    &'static str,
    &'static str,
    &'static str,
    &'static [&'static str],
    &'static [&'static str],
);

const MATRIX: &[HeritageCase] = &[
    (
        "typescript separates the two clauses",
        "W.ts",
        "class W extends Base implements IFace { m(): void {} }\n",
        &["Base"],
        &["IFace"],
    ),
    (
        "tsx behaves as typescript",
        "W.tsx",
        "class W extends Base implements IFace { m(): void {} }\n",
        &["Base"],
        &["IFace"],
    ),
    (
        "javascript has no implements clause",
        "W.js",
        "class W extends Base { m() {} }\n",
        &["Base"],
        &[],
    ),
    (
        "python states no relation, so both bases are Extends",
        "w.py",
        "class W(Base, Mixin):\n    def m(self):\n        pass\n",
        &["Base", "Mixin"],
        &[],
    ),
    (
        "java names superclass and super_interfaces apart",
        "W.java",
        "class W extends Base implements IFace { void m() {} }\n",
        &["Base"],
        &["IFace"],
    ),
    (
        "csharp uses one base_list for both",
        "W.cs",
        "class W : Base, IFace { void M() {} }\n",
        &["Base", "IFace"],
        &[],
    ),
    (
        "cpp drops the access specifier",
        "w.cpp",
        "class W : public Base { void m(); };\n",
        &["Base"],
        &[],
    ),
    (
        "ruby has a superclass node",
        "w.rb",
        "class W < Base\n  def m; end\nend\n",
        &["Base"],
        &[],
    ),
    (
        "php names base_clause and class_interface_clause apart",
        "w.php",
        "<?php\nclass W extends Base implements IFace { function m() {} }\n",
        &["Base"],
        &["IFace"],
    ),
    (
        "swift uses one inheritance_specifier per supertype",
        "w.swift",
        "class W: Base, IFace { func m() {} }\n",
        &["Base", "IFace"],
        &[],
    ),
    (
        "kotlin strips the constructor call",
        "w.kt",
        "class W : Base(), IFace { override fun m() {} }\n",
        &["Base", "IFace"],
        &[],
    ),
    (
        "scala folds `with` into extends_clause",
        "w.scala",
        "class W extends Base with IFace { def m(): Unit = () }\n",
        &["Base", "IFace"],
        &[],
    ),
    (
        "dart names superclass and interfaces apart",
        "w.dart",
        "class W extends Base implements IFace { void m() {} }\n",
        &["Base"],
        &["IFace"],
    ),
    (
        "rust attributes the impl to the type, not the block",
        "w.rs",
        "impl Doer for Thing { fn go(&self) {} }\n",
        &[],
        &["Doer"],
    ),
    (
        "objc takes the second identifier as the superclass",
        "w.m",
        "@interface W : Base <IFace>\n@end\n",
        &["Base"],
        &["IFace"],
    ),
    (
        "solidity uses one inheritance_specifier per supertype",
        "w.sol",
        "contract W is Base, IFace { function m() public {} }\n",
        &["Base", "IFace"],
        &[],
    ),
    (
        "go embeds a type by omitting the field name",
        "w.go",
        "package p\n\ntype Reader interface { Read() string }\n\ntype Widget struct {\n\tReader\n\tName string\n}\n",
        &["Reader"],
        &[],
    ),
];

fn named(path: &str, source: &str, kind: ReferenceKind) -> Vec<String> {
    let mut names: Vec<String> = extract_file(path, source)
        .references
        .into_iter()
        .filter(|r| r.kind == kind)
        .map(|r| r.name)
        .collect();
    names.sort();
    names.dedup();
    names
}

#[test]
fn every_language_extracts_its_heritage_clause() {
    for (label, path, source, extends, implements) in MATRIX {
        let mut want_extends: Vec<String> = extends.iter().map(|s| s.to_string()).collect();
        want_extends.sort();
        let mut want_implements: Vec<String> = implements.iter().map(|s| s.to_string()).collect();
        want_implements.sort();

        assert_eq!(
            named(path, source, ReferenceKind::Heritage),
            want_extends,
            "{label}: extends"
        );
        assert_eq!(
            named(path, source, ReferenceKind::HeritageInterface),
            want_implements,
            "{label}: implements"
        );
    }
}

/// The declaring type is carried, so the edge has both endpoints.
///
/// Without it the resolver falls back to the file path as the source symbol,
/// and the graph says the *file* extends `Base` — an edge whose source is not
/// a type at all.
#[test]
fn a_heritage_reference_names_the_type_that_declares_it() {
    let extraction = extract_file("W.java", "class W extends Base { void m() {} }\n");
    let heritage = extraction
        .references
        .iter()
        .find(|r| r.kind == ReferenceKind::Heritage)
        .expect("a heritage reference");
    assert_eq!(
        heritage.enclosing_symbol.as_deref(),
        Some("W.java::W"),
        "the declaring type is the edge's source endpoint"
    );
}

/// An inherent `impl` names no supertype.
///
/// `impl Thing { … }` and `impl Doer for Thing { … }` are the same node kind;
/// only the second has a `trait` field. Without that discriminator every
/// inherent impl in a Rust codebase would emit a self-edge.
#[test]
fn an_inherent_rust_impl_emits_no_heritage() {
    let extraction = extract_file("w.rs", "impl Thing { fn go(&self) {} }\n");
    assert!(
        !extraction.references.iter().any(|r| matches!(
            r.kind,
            ReferenceKind::Heritage | ReferenceKind::HeritageInterface
        )),
        "an inherent impl declares no supertype: {:?}",
        extraction.references
    );
}

/// A class with no heritage clause emits none.
///
/// The OFF direction for the whole matrix: an extractor that emitted a
/// reference for every class would satisfy every assertion above.
#[test]
fn a_class_without_a_supertype_emits_no_heritage() {
    for (path, source) in [
        ("W.ts", "class W { m(): void {} }\n"),
        ("w.py", "class W:\n    def m(self):\n        pass\n"),
        ("W.java", "class W { void m() {} }\n"),
        ("w.rb", "class W\n  def m; end\nend\n"),
        (
            "w.go",
            "package p\n\ntype Widget struct {\n\tName string\n}\n\ntype I interface {\n\tRead() string\n}\n",
        ),
    ] {
        let extraction = extract_file(path, source);
        assert!(
            !extraction.references.iter().any(|r| matches!(
                r.kind,
                ReferenceKind::Heritage | ReferenceKind::HeritageInterface
            )),
            "{path} names no supertype: {:?}",
            extraction.references
        );
    }
}

/// A type is never its own supertype.
///
/// Python's `argument_list` also carries keyword arguments such as
/// `metaclass=…`, and a self-reference would make a class extend itself — an
/// edge that turns every such class into a one-node cycle for W1.1's SCC pass.
#[test]
fn a_type_is_never_its_own_supertype() {
    let extraction = extract_file("w.py", "class W(W):\n    def m(self):\n        pass\n");
    assert!(
        !extraction
            .references
            .iter()
            .any(|r| r.kind == ReferenceKind::Heritage && r.name == "W"),
        "a self-referential base is dropped: {:?}",
        extraction.references
    );
}

/// Decoration a grammar leaves attached is stripped, and only that.
#[test]
fn generic_arguments_and_qualifiers_are_stripped_from_a_supertype() {
    assert_eq!(
        named(
            "W.java",
            "class W extends com.example.Base<String> { void m() {} }\n",
            ReferenceKind::Heritage
        ),
        vec!["Base".to_string()],
        "the resolver indexes symbols by their own name, so a qualified \
         supertype must be looked up by its last segment"
    );
}

/// A qualified JS/TS base keeps its qualifier, one segment per reference.
///
/// `React.Component` and `import { Component } from 'some-lib'` both reduced
/// to a bare `Component`, so liveness could not tell React's class-component
/// contract from a library type of the same name. Python's `attribute` base was
/// already recorded per segment over one span, innermost first; a JS/TS
/// `member_expression` now is too, and generic arguments stay out.
#[test]
fn a_qualified_js_base_is_recorded_per_segment_innermost_first() {
    for path in ["W.ts", "W.tsx", "W.js"] {
        let source = if path == "W.js" {
            "class W extends React.Component { m() {} }\n"
        } else {
            "class W extends React.Component<Props> { m(): void {} }\n"
        };
        let extraction = extract_file(path, source);
        let heritage: Vec<(&str, usize)> = extraction
            .references
            .iter()
            .filter(|r| r.kind == ReferenceKind::Heritage)
            .map(|r| (r.name.as_str(), r.span.start_byte))
            .collect();
        let names: Vec<&str> = heritage.iter().map(|(name, _)| *name).collect();
        assert_eq!(names, ["Component", "React"], "{path}: {heritage:?}");
        assert_eq!(
            heritage[0].1, heritage[1].1,
            "{path}: one span, so the segments read back as one written base"
        );
    }
}

/// A Go embedding names the type, not the package, the pointer, or a named field.
#[test]
fn a_go_embedding_names_the_type_only() {
    let source = "package p\n\ntype Widget struct {\n\t*pkg.Reader\n\tio.Closer\n\tName string\n}\n\ntype Read interface { Read() string }\n\ntype ReadWriter interface {\n\tRead\n\tWrite\n\t~int | string\n}\n";
    let extraction = extract_file("w.go", source);
    let mut names: Vec<String> = extraction
        .references
        .iter()
        .filter(|r| {
            matches!(
                r.kind,
                ReferenceKind::Heritage | ReferenceKind::HeritageInterface
            )
        })
        .map(|r| r.name.clone())
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "Closer".to_string(),
            "Read".to_string(),
            "Reader".to_string(),
            "Write".to_string(),
        ],
        "the package, the pointer and the named field are not supertypes: {:?}",
        extraction.references
    );
}

fn python_bases(source: &str) -> Vec<(String, usize)> {
    extract_file("w.py", source)
        .references
        .iter()
        .filter(|r| r.kind == ReferenceKind::Heritage)
        .map(|r| (r.name.clone(), r.span.start_byte))
        .collect()
}

/// A positional base that names no class keeps its position as the opaque
/// marker; keyword arguments and `**kw` are not bases; parentheses and a
/// subscript are stripped to the name they wrap.
#[test]
fn a_python_base_no_name_denotes_is_an_opaque_marker_in_position() {
    use devmap_extract::model::OPAQUE_BASE;
    let names = |source: &str| -> Vec<String> {
        python_bases(source)
            .into_iter()
            .map(|(name, _)| name)
            .collect()
    };
    assert_eq!(
        names("class W(*mixins, Base, make(), A if c else B, (Paren), Gen[int], **kw, metaclass=M):\n    pass\n"),
        [OPAQUE_BASE, "Base", OPAQUE_BASE, OPAQUE_BASE, "Paren", "Gen"]
    );
    // An attribute whose object is not a plain name is not a dotted base.
    assert_eq!(names("class W(f().Base):\n    pass\n"), [OPAQUE_BASE]);
}

/// A dotted Python base is one reference per segment over one span, the
/// member first and then the qualifier from the root down, whatever the
/// segments' spelling — an upper-case root must not sort ahead of its member.
#[test]
fn a_dotted_python_base_keeps_member_first_then_qualifier_root_down() {
    let bases = python_bases("class W(Zed.mid.base):\n    pass\n");
    let names: Vec<&str> = bases.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["base", "Zed", "mid"], "{bases:?}");
    assert!(bases.iter().all(|(_, start)| *start == bases[0].1));
}

/// A Java type written with its package or outer class records each qualifier segment
/// as a `TypeQualifier` reference and only the last segment as a `Type` use. The
/// resolver reads the spelling the author wrote (`p.Outer.Inner`) from those, so a
/// qualified supertype or field type keeps its edge; two names that merely sit one
/// byte apart (`Map<String,Repo>`, `implements A,B`) are never read as one.
#[test]
fn a_java_qualified_type_records_its_qualifier_segments_as_qualifiers() {
    let source = "package q;\nclass W extends p.Base implements p.I,J {\n  p.Outer.Inner f;\n  java.util.Map<String,Repo> m;\n}\n";
    let extraction = extract_file("q/W.java", source);
    let names = |kind: ReferenceKind| -> Vec<String> {
        let mut found: Vec<String> = extraction
            .references
            .iter()
            .filter(|reference| reference.kind == kind)
            .map(|reference| reference.name.clone())
            .collect();
        found.sort();
        found
    };
    assert_eq!(
        names(ReferenceKind::TypeQualifier),
        ["Outer", "java", "p", "p", "p", "util"],
        "{:#?}",
        extraction.references
    );
    for bare in ["Base", "Inner", "Map", "String", "Repo", "J", "I"] {
        assert!(
            names(ReferenceKind::Type).iter().any(|name| name == bare),
            "{bare} stays a Type use: {:?}",
            names(ReferenceKind::Type)
        );
    }
    for segment in ["p", "Outer", "java", "util"] {
        assert!(
            !names(ReferenceKind::Type)
                .iter()
                .any(|name| name == segment),
            "{segment} is a qualifier, not a Type use: {:?}",
            names(ReferenceKind::Type)
        );
    }
}

/// Generic and annotated qualified types (`AAClass<String>.BBClass`,
/// `Range.@Nullable Spans`), scoped type parameters, constructor type spans,
/// anonymous subclass heritage, and `private` member tracking all populate
/// `Extraction::java_facts` and round-trip cleanly through durable JSON.
#[test]
fn java_facts_capture_generic_annotated_types_type_params_ctors_and_anon_subclasses() {
    let source = concat!(
        "package q;\n",
        "public class Box<Node extends Base> extends AAClass<String>.BBClass {\n",
        "  Range.@Nullable Spans spans;\n",
        "  private void secret() {}\n",
        "  protected void visible() {}\n",
        "  <Item> Object make(Object o) {\n",
        "    Object a = new Box((a.Box) o);\n",
        "    return new Base() { public void run() { visible(); } };\n",
        "  }\n",
        "}\n",
    );
    let extraction = extract_file("q/Box.java", source);
    let facts = extraction
        .java_facts
        .as_ref()
        .expect("fresh Java extraction sets java_facts");

    let spellings: Vec<&str> = facts
        .qualified_types
        .iter()
        .map(|q| q.spelling.as_str())
        .collect();
    assert!(
        spellings.contains(&"AAClass.BBClass"),
        "generic qualified type missing: {spellings:?}"
    );
    assert!(
        spellings.contains(&"Range.Spans"),
        "annotated qualified type missing: {spellings:?}"
    );
    assert!(
        spellings.contains(&"a.Box"),
        "cast qualified type missing: {spellings:?}"
    );

    let tp_names: Vec<&str> = facts
        .type_parameters
        .iter()
        .map(|tp| tp.name.as_str())
        .collect();
    assert_eq!(tp_names, ["Node", "Item"], "{:?}", facts.type_parameters);
    // Class type param spans the class; method type param spans only the method.
    assert!(facts.type_parameters[0].scope_start < facts.type_parameters[1].scope_start);
    assert!(facts.type_parameters[1].scope_end < facts.type_parameters[0].scope_end);

    // `new Box((a.Box) o)` constructor type span covers only `Box`, strictly before `(`.
    let new_box_start = source.find("new Box(").unwrap();
    let ctor = facts
        .constructor_type_spans
        .iter()
        .find(|c| c.call_start == new_box_start)
        .expect("ctor type span for new Box");
    assert_eq!(&source[ctor.type_start..ctor.type_end], "Box");

    // Anonymous subclass `new Base() { ... }` records supertype `Base`.
    assert_eq!(facts.anonymous_subclasses.len(), 1);
    assert_eq!(facts.anonymous_subclasses[0].supertype, "Base");
    let body_text =
        &source[facts.anonymous_subclasses[0].body_start..facts.anonymous_subclasses[0].body_end];
    assert!(body_text.contains("visible()"), "{body_text:?}");

    // `private` method is tracked; `protected` method is not.
    assert!(
        facts
            .private_members
            .iter()
            .any(|m| m.ends_with("Box.secret")),
        "{:?}",
        facts.private_members
    );
    assert!(
        !facts
            .private_members
            .iter()
            .any(|m| m.ends_with("Box.visible")),
        "{:?}",
        facts.private_members
    );

    // Durable store JSON round-trip preserves `java_facts`.
    let durable = extraction.for_durable_store();
    let json = serde_json::to_string(&durable).expect("serialize");
    let reloaded: devmap_extract::model::Extraction =
        serde_json::from_str(&json).expect("deserialize");
    assert_eq!(reloaded.java_facts.as_ref(), Some(facts));
}

#[test]
fn ts_abstract_class_and_interface_extract_heritage() {
    for path in ["abs.ts", "abs.tsx"] {
        let extraction = extract_file(
            path,
            "abstract class AbsDerived extends Base implements IFace { abstract m(): void; }\n\
             interface SubFace extends IFace, OtherFace { x: number; }\n",
        );
        let extends: Vec<(Option<&str>, &str)> = extraction
            .references
            .iter()
            .filter(|r| r.kind == ReferenceKind::Heritage)
            .map(|r| (r.enclosing_symbol.as_deref(), r.name.as_str()))
            .collect();
        let implements: Vec<(Option<&str>, &str)> = extraction
            .references
            .iter()
            .filter(|r| r.kind == ReferenceKind::HeritageInterface)
            .map(|r| (r.enclosing_symbol.as_deref(), r.name.as_str()))
            .collect();
        let abs_id = format!("{path}::AbsDerived");
        let sub_id = format!("{path}::SubFace");
        assert!(
            extends.contains(&(Some(abs_id.as_str()), "Base")),
            "{path}: abstract class extends Base missing: {extends:?}"
        );
        assert!(
            implements.contains(&(Some(abs_id.as_str()), "IFace")),
            "{path}: abstract class implements IFace missing: {implements:?}"
        );
        assert!(
            extends.contains(&(Some(sub_id.as_str()), "IFace"))
                && extends.contains(&(Some(sub_id.as_str()), "OtherFace")),
            "{path}: interface extends missing: {extends:?}"
        );
    }
}

#[test]
fn rust_trait_supertraits_extract_heritage_and_ignore_lifetimes() {
    let extraction = extract_file(
        "traits.rs",
        "trait SubTrait<'a>: BaseTrait + 'static + 'a + Send { fn run(&self); }\n",
    );
    let extends: Vec<(Option<&str>, &str)> = extraction
        .references
        .iter()
        .filter(|r| r.kind == ReferenceKind::Heritage)
        .map(|r| (r.enclosing_symbol.as_deref(), r.name.as_str()))
        .collect();
    assert!(
        extends.contains(&(Some("traits.rs::SubTrait"), "BaseTrait")),
        "missing BaseTrait supertrait: {extends:?}"
    );
    assert!(
        extends.contains(&(Some("traits.rs::SubTrait"), "Send")),
        "missing Send supertrait: {extends:?}"
    );
    assert!(
        !extends
            .iter()
            .any(|(_, name)| matches!(*name, "static" | "a")),
        "lifetime bounds must not emit heritage references: {extends:?}"
    );
}

#[test]
fn swift_extension_emits_anchor_type_ref_and_conformance_without_phantom_type() {
    let extraction = extract_file(
        "ext.swift",
        "extension Person: Greeter {\n    func greet() -> String { \"hi\" }\n}\n",
    );
    let syms: Vec<&str> = extraction
        .symbols
        .iter()
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert!(
        syms.contains(&"ext.swift::extension.Person"),
        "expected extension anchor symbol: {syms:?}"
    );
    assert!(
        !syms.contains(&"ext.swift::Person"),
        "must not emit phantom ext.swift::Person symbol: {syms:?}"
    );
    assert!(
        syms.contains(&"ext.swift::Person.greet"),
        "extension method must still be owned by Person: {syms:?}"
    );
    assert!(
        extraction.references.iter().any(|r| {
            r.kind == ReferenceKind::Type
                && r.name == "Person"
                && r.enclosing_symbol.as_deref() == Some("ext.swift::extension.Person")
        }),
        "expected Type reference from anchor to Person: {:?}",
        extraction.references
    );
    assert!(
        extraction.references.iter().any(|r| {
            r.kind == ReferenceKind::Heritage
                && r.name == "Greeter"
                && r.enclosing_symbol.as_deref() == Some("ext.swift::extension.Person")
        }),
        "expected Heritage reference from anchor to Greeter: {:?}",
        extraction.references
    );
    assert!(
        !extraction
            .references
            .iter()
            .any(|r| r.enclosing_symbol.as_deref() == Some("ext.swift::Person")),
        "no reference may be attributed to phantom ext.swift::Person: {:?}",
        extraction.references
    );
}

#[test]
fn swift_empty_extension_emits_no_anchor_and_multiple_extensions_disambiguate() {
    let empty = extract_file("empty.swift", "extension Person {\n    // nothing\n}\n");
    assert!(
        !empty
            .symbols
            .iter()
            .any(|s| s.qualified_name.contains("extension.")),
        "empty extension with no conformances or members must not emit an anchor: {:?}",
        empty.symbols
    );

    let multi = extract_file(
        "multi.swift",
        "extension Person: Equatable {}\nextension Person: Hashable {}\n",
    );
    let anchors: Vec<&str> = multi
        .symbols
        .iter()
        .filter(|s| s.name.starts_with("extension."))
        .map(|s| s.qualified_name.as_str())
        .collect();
    assert_eq!(
        anchors,
        vec![
            "multi.swift::extension.Person",
            "multi.swift::extension.Person#2"
        ],
        "multiple extensions of the same type in one file must have distinct anchor IDs"
    );
}
