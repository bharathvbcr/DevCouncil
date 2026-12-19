//! A typed receiver whose type does not declare the member is
//! `unresolved_member`, not a bare-name guess and not `uninferred_receiver`.

use devmap_extract::{extract_file, Extraction};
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

fn classes_for(result: &ResolutionResult, callee: &str) -> Vec<String> {
    result
        .unresolved
        .iter()
        .filter(|row| row.callee_name == callee)
        .map(|row| row.class.label().to_string())
        .collect()
}

fn assert_unresolved_member(source_path: &str, source: &str, callee: &str) {
    let result = resolve(&[(source_path, source)]);
    let classes = classes_for(&result, callee);
    assert_eq!(
        classes,
        vec!["unresolved_member".to_string()],
        "{source_path} {callee}: {:?}",
        result
            .unresolved
            .iter()
            .map(|row| (&row.source_symbol, &row.callee_name, row.class.label()))
            .collect::<Vec<_>>()
    );
}

#[test]
fn a_go_typed_receiver_missing_the_member_is_unresolved_member() {
    assert_unresolved_member(
        "use.go",
        "package p\n\ntype Reader struct{}\n\nfunc (r *Reader) Read() string { return \"\" }\n\nfunc use(r *Reader) {\n\tr.Missing()\n}\n",
        "Missing",
    );
}

#[test]
fn a_swift_typed_receiver_missing_the_member_is_unresolved_member() {
    assert_unresolved_member(
        "use.swift",
        "struct Box { func size() -> Int { 1 } }\nfunc use(b: Box) { _ = b.missing() }\n",
        "missing",
    );
}

#[test]
fn a_kotlin_typed_receiver_missing_the_member_is_unresolved_member() {
    assert_unresolved_member(
        "use.kt",
        "class Box { fun size(): Int = 1 }\nfun use(b: Box) { b.missing() }\n",
        "missing",
    );
}

#[test]
fn a_rust_typed_receiver_missing_the_member_is_unresolved_member() {
    assert_unresolved_member(
        "use.rs",
        "struct Box;\nimpl Box { fn size(&self) -> i32 { 1 } }\nfn use_box(b: &Box) { b.missing(); }\n",
        "missing",
    );
}

#[test]
fn a_typescript_typed_receiver_missing_the_member_is_unresolved_member() {
    assert_unresolved_member(
        "use.ts",
        "class Box { size(): number { return 1 } }\nfunction use(b: Box) { return b.missing() }\n",
        "missing",
    );
}

#[test]
fn a_python_typed_receiver_missing_the_member_is_unresolved_member() {
    assert_unresolved_member(
        "use.py",
        "class Box:\n    def size(self):\n        return 1\n\ndef use(b: Box):\n    return b.missing()\n",
        "missing",
    );
}

#[test]
fn an_untyped_receiver_is_not_relabelled_unresolved_member() {
    let result = resolve(&[("use.ts", "function use(b) { return b.missing() }\n")]);
    let classes = classes_for(&result, "missing");
    assert!(
        !classes.iter().any(|class| class == "unresolved_member"),
        "no indexed type was named: {classes:?}"
    );
}

#[test]
fn a_rust_derived_clone_call_is_not_unresolved_member() {
    let result = resolve(&[(
        "use.rs",
        "\
#[derive(Clone)]
pub struct Config;

pub struct Manual;
impl Manual {
    pub fn clone(&self) -> Self { Manual }
}

pub fn dup(c: &Config, m: &Manual) {
    let _ = c.clone();
    let _ = m.clone();
}
",
    )]);
    let classes = classes_for(&result, "clone");
    assert!(
        !classes.iter().any(|class| class == "unresolved_member"),
        "derived Clone::clone must not classify as unresolved_member: {classes:?}"
    );
    assert!(
        result
            .edges
            .iter()
            .any(|e| e.source_symbol == "use.rs::dup" && e.target_symbol == "use.rs::Manual.clone"),
        "explicit Manual::clone must still resolve"
    );
}

#[test]
fn imported_tree_sitter_node_and_tree_via_super_glob_are_not_unresolved_member() {
    let result = resolve(&[
        ("src/lib.rs", "mod local;\nmod parser;\n"),
        (
            "src/local.rs",
            "\
pub struct Node;
pub struct Tree;

pub struct Helper;
impl Helper {
    pub fn child_by_field_name(&self, _k: &str) {}
    pub fn root_node(&self) {}
    pub fn missing_local(&self) {}
}

pub fn call_local(n: &Node) {
    n.missing_local();
}
",
        ),
        (
            "src/parser.rs",
            "\
mod child;
use tree_sitter::{Node, Tree};
",
        ),
        (
            "src/parser/child.rs",
            "\
use super::*;

pub fn inspect(node: Node, tree: &Tree) {
    let _ = node.child_by_field_name(\"name\");
    let _ = tree.root_node();
}
",
        ),
    ]);
    for callee in ["child_by_field_name", "root_node"] {
        let classes = classes_for(&result, callee);
        assert!(
            !classes.iter().any(|class| class == "unresolved_member"),
            "external tree_sitter::{callee} via use super::* must not classify as unresolved_member: {classes:?}"
        );
    }
    assert_eq!(
        classes_for(&result, "missing_local"),
        vec!["unresolved_member".to_string()],
        "local struct Node missing member must still classify as unresolved_member"
    );
}

