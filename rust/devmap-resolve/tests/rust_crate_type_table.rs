//! Regression tests for the crate-scoped Rust type and trait resolution table:
//! 1. Tuple-struct `self.0` projections (and negative enum-variant check).
//! 2. Split-file `impl` blocks using `use super::*` across crates with colliding
//!    struct names (`State`, `Store`, `Window`).
//! 3. Intra-crate ambiguity abstention.
//! 4. `#[derive(Clone)]` (and `#[cfg_attr(..., derive(Clone))]`) gating
//!    `rust_member_miss` without suppressing genuine missing members.
//! 5. External `tree_sitter::Node`/`Tree` collisions (`use`, glob `use`, and
//!    qualified path) staying out of `unresolved_member`.
//! 6. Rust literal receivers classifying as `UnresolvedClass::Builtin` while
//!    preserving repo-local extension-trait calls on literals and `std` types.
//! 7. Deterministic resolution across reversed extraction order.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::model::{ResolutionResult, UnresolvedClass, UnresolvedKind};
use devmap_resolve::Resolver;

fn resolve_files(files: &[(&str, &str)]) -> ResolutionResult {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).unwrap()
}

fn call_targets(res: &ResolutionResult, source_file: &str) -> Vec<(String, String)> {
    let mut targets: Vec<(String, String)> = res
        .edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::Calls && e.source_file == source_file)
        .map(|e| (e.target_file.clone(), e.target_symbol.clone()))
        .collect();
    targets.sort();
    targets
}

fn unresolved_call_classes<'a>(
    res: &'a ResolutionResult,
    source_file: &str,
    callee: &str,
) -> Vec<&'a UnresolvedClass> {
    res.unresolved
        .iter()
        .filter(|u| {
            u.kind == UnresolvedKind::Call
                && u.source_file == source_file
                && u.callee_name == callee
        })
        .map(|u| &u.class)
        .collect()
}

#[test]
fn tuple_struct_self_zero_and_nested_projections_resolve() {
    let res = resolve_files(&[(
        "src/lib.rs",
        r#"
use std::sync::Arc;

pub struct Inner;
impl Inner {
    pub fn execute(&self) {}
}

pub struct Metrics;
impl Metrics {
    pub fn record(&self) {}
}

pub struct Wrapper(pub Inner, Arc<Metrics>);
impl Wrapper {
    pub fn run(&self) {
        self.0.execute();
        self.1.record();
    }
}

pub struct Outer(pub Wrapper);
impl Outer {
    pub fn drive(&self) {
        self.0.0.execute();
    }
}

pub enum NotATupleStruct {
    Variant(Inner),
}
impl NotATupleStruct {
    pub fn check(&self) {
        // Enums cannot project `.0`; extraction must not fabricate field `0` on an enum.
        let _ = self;
    }
}
"#,
    )]);

    let targets = call_targets(&res, "src/lib.rs");
    assert!(
        targets
            .iter()
            .any(|(_, sym)| sym.ends_with("::Inner.execute")),
        "expected self.0.execute() to resolve to Inner::execute, got: {targets:?}"
    );
    assert!(
        targets
            .iter()
            .any(|(_, sym)| sym.ends_with("::Metrics.record")),
        "expected self.1.record() through Arc<Metrics> to resolve to Metrics::record, got: {targets:?}"
    );
    let execute_count = targets
        .iter()
        .filter(|(_, sym)| sym.ends_with("::Inner.execute"))
        .count();
    assert_eq!(
        execute_count, 2,
        "expected both self.0.execute() and self.0.0.execute() to resolve, got: {targets:?}"
    );

    // Confirm enum variant did not emit a field `0` Type reference owned by NotATupleStruct.
    let ext = extract_file(
        "src/lib.rs",
        "pub struct Inner; pub enum NotATupleStruct { Variant(Inner) }",
    );
    let enum_zero_field = ext.references.iter().any(|r| {
        r.assigned_to.as_deref() == Some("0")
            && r.enclosing_symbol
                .as_deref()
                .is_some_and(|s| s.ends_with("::NotATupleStruct"))
    });
    assert!(
        !enum_zero_field,
        "enum tuple variant must not fabricate struct field `0`"
    );
}

#[test]
fn split_file_impl_with_use_super_star_resolves_within_owning_crate_despite_cross_crate_collisions()
{
    let res = resolve_files(&[
        // Crate alpha: State declared in state.rs, impl split into state/ops.rs via `use super::*`
        (
            "crates/alpha/src/lib.rs",
            r#"
pub mod engine;
pub mod state;
"#,
        ),
        (
            "crates/alpha/src/engine.rs",
            r#"
pub struct Engine;
impl Engine {
    pub fn alpha_tick(&self) {}
}
"#,
        ),
        (
            "crates/alpha/src/state.rs",
            r#"
mod ops;
use crate::engine::Engine;

pub struct State {
    pub engine: Engine,
}

pub struct Store(pub Engine);

impl State {
    pub fn base_alpha(&self) {}
}
"#,
        ),
        (
            "crates/alpha/src/state/ops.rs",
            r#"
use super::*;

impl State {
    pub fn run_ops(&self) {
        self.engine.alpha_tick();
        self.base_alpha();
    }
}

impl Store {
    pub fn run_store(&self) {
        self.0.alpha_tick();
    }
}
"#,
        ),
        // Crate beta: colliding struct names `State`, `Store`, and `Engine`!
        (
            "crates/beta/src/lib.rs",
            r#"
pub mod engine;
pub mod state;
"#,
        ),
        (
            "crates/beta/src/engine.rs",
            r#"
pub struct Engine;
impl Engine {
    pub fn beta_tick(&self) {}
}
"#,
        ),
        (
            "crates/beta/src/state.rs",
            r#"
use crate::engine::Engine;

pub struct State {
    pub engine: Engine,
}

pub struct Store(pub Engine);
"#,
        ),
    ]);

    let alpha_ops_targets = call_targets(&res, "crates/alpha/src/state/ops.rs");
    assert!(
        alpha_ops_targets.iter().any(|(f, sym)| {
            f == "crates/alpha/src/engine.rs" && sym.ends_with("::Engine.alpha_tick")
        }),
        "expected self.engine.alpha_tick() and self.0.alpha_tick() in alpha/state/ops.rs to resolve to alpha's Engine::alpha_tick, got: {alpha_ops_targets:?}"
    );
    let alpha_tick_count = alpha_ops_targets
        .iter()
        .filter(|(f, sym)| {
            f == "crates/alpha/src/engine.rs" && sym.ends_with("::Engine.alpha_tick")
        })
        .count();
    assert_eq!(
        alpha_tick_count, 2,
        "expected both split-file self.engine.alpha_tick() and tuple-struct self.0.alpha_tick() to resolve, got: {alpha_ops_targets:?}"
    );
    assert!(
        alpha_ops_targets.iter().any(|(f, sym)| {
            f == "crates/alpha/src/state.rs" && sym.ends_with("::State.base_alpha")
        }),
        "expected bare self.base_alpha() in split-file impl to resolve, got: {alpha_ops_targets:?}"
    );
}

#[test]
fn derived_clone_and_cfg_attr_derive_do_not_enter_unresolved_member() {
    let res = resolve_files(&[
        (
            "src/lib.rs",
            r#"
pub mod consumer;

#[derive(Debug, Clone)]
pub struct Config {
    pub retries: u32,
}

#[cfg_attr(feature = "extra", derive(std::clone::Clone))]
pub enum Mode {
    Fast,
    Slow,
}

pub struct PlainNoDerive;

pub struct Dummy;
impl Dummy {
    pub fn clone(&self) {}
    pub fn nonexistent(&self) {}
}
"#,
        ),
        (
            "src/consumer.rs",
            r#"
use crate::{Config, Mode, PlainNoDerive};

pub fn use_types(cfg: &Config, mode: &Mode, plain: &PlainNoDerive) {
    let _ = cfg.clone();
    let _ = mode.clone();
    let _ = cfg.nonexistent();
    let _ = plain.clone();
}
"#,
        ),
    ]);

    let clone_classes = unresolved_call_classes(&res, "src/consumer.rs", "clone");
    // cfg.clone() and mode.clone() are derived -> Builtin; plain.clone() has no derive -> UnresolvedMember.
    let builtin_count = clone_classes
        .iter()
        .filter(|c| matches!(c, UnresolvedClass::Builtin))
        .count();
    let member_miss_count = clone_classes
        .iter()
        .filter(|c| matches!(c, UnresolvedClass::UnresolvedMember))
        .count();
    assert_eq!(
        builtin_count, 2,
        "expected derived Clone calls on Config and Mode to classify as Builtin, got: {clone_classes:?}"
    );
    assert_eq!(
        member_miss_count, 1,
        "expected only PlainNoDerive::clone() to classify as UnresolvedMember, got: {clone_classes:?}"
    );

    let missing_classes = unresolved_call_classes(&res, "src/consumer.rs", "nonexistent");
    assert_eq!(
        missing_classes,
        vec![&UnresolvedClass::UnresolvedMember],
        "genuine missing method on derived struct must still report UnresolvedMember"
    );
}

#[test]
fn external_tree_sitter_node_and_tree_never_enter_unresolved_member() {
    let res = resolve_files(&[
        (
            "crates/graph/src/lib.rs",
            r#"
pub struct Node;
pub struct Tree;

impl Node {
    pub fn graph_only(&self) {}
}
pub struct FakeOther;
impl FakeOther {
    pub fn child_by_field_name(&self, _name: &str) {}
    pub fn walk(&self) {}
    pub fn root_node(&self) {}
}
"#,
        ),
        (
            "crates/extract/src/lib.rs",
            r#"
pub mod explicit_use;
pub mod glob_use;
pub mod qualified_param;
"#,
        ),
        (
            "crates/extract/src/explicit_use.rs",
            r#"
use tree_sitter::Node;

pub fn inspect(node: Node) {
    let _ = node.child_by_field_name("name");
    let _ = node.walk();
}
"#,
        ),
        (
            "crates/extract/src/glob_use.rs",
            r#"
use tree_sitter::*;

pub fn root(tree: &Tree) {
    let _ = tree.root_node();
}
"#,
        ),
        (
            "crates/extract/src/qualified_param.rs",
            r#"
pub fn inspect_qualified(node: tree_sitter::Node) {
    let _ = node.child_by_field_name("body");
}
"#,
        ),
    ]);

    for (file, callee) in [
        ("crates/extract/src/explicit_use.rs", "child_by_field_name"),
        ("crates/extract/src/explicit_use.rs", "walk"),
        ("crates/extract/src/glob_use.rs", "root_node"),
        (
            "crates/extract/src/qualified_param.rs",
            "child_by_field_name",
        ),
    ] {
        let classes = unresolved_call_classes(&res, file, callee);
        assert!(
            !classes.is_empty(),
            "expected unresolved row for external {callee} in {file}"
        );
        for class in &classes {
            assert_ne!(
                *class,
                &UnresolvedClass::UnresolvedMember,
                "external tree_sitter call {callee} in {file} must not enter UnresolvedMember, got: {classes:?}"
            );
        }
    }
}

#[test]
fn rust_literal_receivers_classify_as_builtin_while_preserving_extension_traits() {
    let res = resolve_files(&[(
        "src/lib.rs",
        r##"
pub trait StrExt {
    fn custom_ext(&self) -> usize;
}

impl StrExt for str {
    fn custom_ext(&self) -> usize {
        1
    }
}

pub trait VecExt {
    fn custom_vec_ext(&self) -> usize;
}

impl VecExt for Vec<u8> {
    fn custom_vec_ext(&self) -> usize {
        2
    }
}

pub struct Decoy;
impl Decoy {
    pub fn to_string(&self) {}
    pub fn trim(&self) {}
    pub fn len(&self) {}
    pub fn checked_add(&self, _n: u32) {}
    pub fn is_ascii(&self) {}
    pub fn then_some(&self, _v: i32) {}
}

pub fn exercise(buf: &Vec<u8>) {
    let _ = "hello".to_string();
    let _ = r#"raw"#.trim();
    let _ = b"bytes".len();
    let _ = 42u32.checked_add(1);
    let _ = 'a'.is_ascii();
    let _ = true.then_some(1);
    let _ = "hello".custom_ext();
    let _ = buf.custom_vec_ext();
}
"##,
    )]);

    for callee in [
        "to_string",
        "trim",
        "len",
        "checked_add",
        "is_ascii",
        "then_some",
    ] {
        let classes = unresolved_call_classes(&res, "src/lib.rs", callee);
        assert_eq!(
            classes,
            vec![&UnresolvedClass::Builtin],
            "literal receiver call `.{callee}()` must classify as Builtin, got: {classes:?}"
        );
    }

    let targets = call_targets(&res, "src/lib.rs");
    assert!(
        targets
            .iter()
            .any(|(_, sym)| sym.ends_with("::str.custom_ext")),
        "repo-local extension trait on literal must still resolve, got: {targets:?}"
    );
    assert!(
        targets
            .iter()
            .any(|(_, sym)| sym.ends_with("::Vec.custom_vec_ext")),
        "repo-local extension trait on Vec must still resolve, got: {targets:?}"
    );
}

#[test]
fn crate_scoped_rust_type_table_is_order_independent_and_deterministic() {
    let files = [
        ("crates/a/src/lib.rs", "pub mod state; pub mod dep;"),
        (
            "crates/a/src/dep.rs",
            "pub struct Dep; impl Dep { pub fn go(&self) {} }",
        ),
        (
            "crates/a/src/state.rs",
            "mod ops; use crate::dep::Dep; #[derive(Clone)] pub struct State(pub Dep);",
        ),
        (
            "crates/a/src/state/ops.rs",
            "use super::*; impl State { pub fn run(&self) { self.0.go(); let _ = self.clone(); } }",
        ),
        ("crates/b/src/lib.rs", "pub mod state;"),
        ("crates/b/src/state.rs", "pub struct State(pub u32);"),
    ];
    let mut rev = files;
    rev.reverse();

    let forward = resolve_files(&files);
    let backward = resolve_files(&rev);

    assert_eq!(forward.edges.len(), backward.edges.len());
    assert_eq!(forward.unresolved.len(), backward.unresolved.len());
    assert_eq!(
        call_targets(&forward, "crates/a/src/state/ops.rs"),
        call_targets(&backward, "crates/a/src/state/ops.rs")
    );
}

#[test]
fn intra_crate_ambiguous_struct_names_abstain_instead_of_guessing() {
    let res = resolve_files(&[
        ("src/lib.rs", "pub mod a; pub mod b; pub mod split;"),
        (
            "src/a.rs",
            r#"
pub struct EngineA;
impl EngineA { pub fn tick_a(&self) {} }
pub struct State { pub engine: EngineA }
"#,
        ),
        (
            "src/b.rs",
            r#"
pub struct EngineB;
impl EngineB { pub fn tick_b(&self) {} }
pub struct State { pub engine: EngineB }
"#,
        ),
        (
            "src/split.rs",
            r#"
// No `use` bringing either `State` into scope; two `State` structs exist in the
// same crate, so the crate-scoped table must abstain rather than guess one.
impl State {
    pub fn run(&self) {
        self.engine.tick_a();
    }
}
"#,
        ),
    ]);

    let targets = call_targets(&res, "src/split.rs");
    assert!(
        !targets.iter().any(|(_, sym)| sym.ends_with("::EngineA.tick_a")),
        "intra-crate ambiguity on `State` must abstain instead of binding to EngineA::tick_a, got: {targets:?}"
    );
}

#[test]
fn super_glob_inherits_parent_external_imports_without_unresolved_member() {
    let res = resolve_files(&[
        ("src/lib.rs", "mod local;\nmod parser;\n"),
        (
            "src/local.rs",
            r#"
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
"#,
        ),
        (
            "src/parser.rs",
            r#"
mod child;
use tree_sitter::{Node, Tree};
"#,
        ),
        (
            "src/parser/child.rs",
            r#"
use super::*;

pub fn inspect(node: Node, tree: &Tree) {
    let _ = node.child_by_field_name("name");
    let _ = tree.root_node();
}
"#,
        ),
    ]);

    for callee in ["child_by_field_name", "root_node"] {
        let classes = unresolved_call_classes(&res, "src/parser/child.rs", callee);
        assert!(
            !classes
                .iter()
                .any(|c| matches!(c, UnresolvedClass::UnresolvedMember)),
            "external tree_sitter::{callee} inherited via use super::* must not classify as unresolved_member, got: {classes:?}"
        );
    }
    assert_eq!(
        unresolved_call_classes(&res, "src/local.rs", "missing_local"),
        vec![&UnresolvedClass::UnresolvedMember],
        "local struct Node missing member must still classify as unresolved_member"
    );
}
