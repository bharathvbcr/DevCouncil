//! Rust type paths: `Type::assoc_fn()`, `Self::assoc_fn()` and `self.m()`
//! reach the `impl` of the type the written name denotes, by scope alone.
//!
//! Measured against rust-analyzer's SCIP index on this repository, the shape
//! was the largest single miss (1,504 caller/callee pairs): `Store::open_in_memory()`
//! beside two `Store` structs, `Corpus::open(..)` imported by a grouped `use`
//! from another crate, `Resolver::new()` reached through `use devmap_resolve::*;`.
//! `type_methods` is keyed by the bare type name, so the older rung refused any
//! name whose hits spanned two files.
//!
//! Every test here that asserts an edge was run against the tree before the
//! rung existed and failed there; every test that asserts the *absence* of an
//! edge guards a choice the rung must not make.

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

/// `(caller symbol suffix, callee symbol suffix)` of every `Calls` edge.
fn calls(result: &ResolutionResult) -> Vec<(String, String)> {
    let mut rows: Vec<_> = result
        .edges
        .iter()
        .filter(|edge| edge.edge_kind == EdgeKind::Calls)
        .map(|edge| (edge.source_symbol.clone(), edge.target_symbol.clone()))
        .collect();
    rows.sort();
    rows.dedup();
    rows
}

fn has_call(result: &ResolutionResult, caller: &str, callee: &str) -> bool {
    calls(result)
        .iter()
        .any(|(from, to)| from.ends_with(caller) && to.ends_with(callee))
}

fn calls_into(result: &ResolutionResult, callee_file: &str) -> Vec<(String, String)> {
    calls(result)
        .into_iter()
        .filter(|(_, to)| to.starts_with(callee_file))
        .collect()
}

/// `self: Pin<&mut Self>` in one method of a file wrote a file-wide `self`
/// type, so every other `self.m()` in the file was "a Pin, which declares no
/// member". A `struct Pin` anywhere in the corpus made that a refusal.
#[test]
fn a_pinned_self_in_one_method_does_not_type_every_self_in_the_file() {
    let result = resolve(&[
        (
            "src/slot.rs",
            "\
pub struct Slot;
impl Slot {
    pub fn set(&self) {
        self.set_result();
    }
    pub fn set_result(&self) {}
}
pub struct Writer;
impl Writer {
    pub fn poll(self: Pin<&mut Self>) {}
}
",
        ),
        (
            "tests/probe.rs",
            "struct Pin;\nimpl Pin { fn go(&self) {} }\n",
        ),
    ]);
    assert!(
        has_call(&result, "Slot.set", "Slot.set_result"),
        "`self.set_result()` is a method of the enclosing `impl Slot`; got {:?}",
        calls(&result)
    );
}

/// The `impl` that declares a method may sit in another file of the crate, and
/// a second crate may declare a `Store` of its own with the same method.
#[test]
fn self_reaches_an_impl_in_another_file_of_the_same_crate_only() {
    let result = resolve(&[
        ("one/src/lib.rs", "pub mod db;\npub mod pending;\n"),
        (
            "one/src/db.rs",
            "\
pub struct Store;
impl Store {
    pub fn open(&self) {
        self.reject();
        Self::validate();
    }
}
",
        ),
        (
            "one/src/pending.rs",
            "\
use crate::db::Store;
impl Store {
    pub fn reject(&self) {}
    pub fn validate() {}
}
",
        ),
        (
            "two/src/lib.rs",
            "\
pub struct Store;
impl Store {
    pub fn reject(&self) {}
    pub fn validate() {}
}
",
        ),
    ]);
    assert!(
        has_call(&result, "Store.open", "one/src/pending.rs::Store.reject"),
        "`self.reject()`: {:?}",
        calls(&result)
    );
    assert!(
        has_call(&result, "Store.open", "one/src/pending.rs::Store.validate"),
        "`Self::validate()`: {:?}",
        calls(&result)
    );
    assert!(
        calls_into(&result, "two/src/lib.rs").is_empty(),
        "the other crate's `Store` is not this one; got {:?}",
        calls(&result)
    );
}

/// Two types of one name, told apart by what the caller's file imports.
#[test]
fn a_type_path_call_follows_the_import_not_the_name() {
    let result = resolve(&[
        (
            "one/src/lib.rs",
            "pub struct Store;\nimpl Store {\n    pub fn open() {}\n}\n",
        ),
        (
            "two/src/lib.rs",
            "pub struct Store;\nimpl Store {\n    pub fn open() {}\n}\n",
        ),
        (
            "one/tests/t.rs",
            "use one::Store;\n\nfn t() {\n    Store::open();\n}\n",
        ),
    ]);
    assert!(
        has_call(&result, "t", "one/src/lib.rs::Store.open"),
        "`use one::Store;` names the first crate's type; got {:?}",
        calls(&result)
    );
    assert!(
        calls_into(&result, "two/src/lib.rs").is_empty(),
        "no edge into the crate the file does not import; got {:?}",
        calls(&result)
    );
}

/// One file that declares `Store` in one inline module and imports another
/// `Store` in a second. The lane's per-file table could not say which a site
/// means and abstained; §13 R-use-scope says the module a `use` is written in
/// is the one it binds in, so `mod b`'s `Store` is the imported one and `mod a`'s
/// declaration is not in `mod b`'s scope. (The abstention encoded the table's
/// limit, not rustc: this compiles, and `go` calls `other::Store::open`.)
#[test]
fn a_module_reads_its_own_use_beside_a_namesake_declared_in_a_sibling_module() {
    let result = resolve(&[
        (
            "other/src/lib.rs",
            "pub struct Store;\nimpl Store {\n    pub fn open() {}\n}\n",
        ),
        (
            "app/src/lib.rs",
            "\
mod a {
    pub struct Store;
    impl Store {
        pub fn open() {}
    }
}
mod b {
    use other::Store;
    pub fn go() {
        Store::open();
    }
}
",
        ),
    ]);
    assert!(
        has_call(&result, "go", "other/src/lib.rs::Store.open"),
        "`mod b` imports `other::Store`; got {:?}",
        calls(&result)
    );
    assert!(
        !has_call(&result, "go", "app/src/lib.rs::Store.open"),
        "`mod a`'s `Store` is not in `mod b`'s scope; got {:?}",
        calls(&result)
    );
}

/// A renaming import spells the declared type another way; the `impl` is
/// keyed by the declared name.
#[test]
fn a_renamed_import_still_names_the_declared_type() {
    let result = resolve(&[
        (
            "one/src/lib.rs",
            "pub struct Store;\nimpl Store {\n    pub fn open() {}\n}\n",
        ),
        (
            "two/src/lib.rs",
            "pub struct Store;\nimpl Store {\n    pub fn open() {}\n}\n",
        ),
        (
            "one/tests/t.rs",
            "use one::Store as Db;\n\nfn t() {\n    Db::open();\n}\n",
        ),
    ]);
    assert!(
        has_call(&result, "t", "one/src/lib.rs::Store.open"),
        "got {:?}",
        calls(&result)
    );
}

/// A type declared in the caller's own file shadows a namesake elsewhere.
#[test]
fn a_type_declared_in_the_callers_file_is_the_one_it_means() {
    let result = resolve(&[
        (
            "lib/src/lib.rs",
            "pub struct Budget;\nimpl Budget {\n    pub fn default() {}\n}\n",
        ),
        (
            "tool/src/diskio.rs",
            "\
struct Budget;
impl Budget {
    fn default() {}
}
fn judge() {
    Budget::default();
}
",
        ),
    ]);
    assert!(
        has_call(&result, "judge", "tool/src/diskio.rs::Budget.default"),
        "got {:?}",
        calls(&result)
    );
    assert!(
        calls_into(&result, "lib/src/lib.rs").is_empty(),
        "got {:?}",
        calls(&result)
    );
}

/// `use devmap_resolve::*;` reaches what the crate root *re-exports*, not only
/// what it declares.
#[test]
fn a_glob_of_a_crate_root_reaches_what_it_reexports() {
    let result = resolve(&[
        (
            "kit/src/lib.rs",
            "mod resolver;\npub use resolver::*;\n",
        ),
        (
            "kit/src/resolver.rs",
            "pub struct Resolver;\nimpl Resolver {\n    pub fn new() -> Self {\n        Resolver\n    }\n}\n",
        ),
        (
            "other/src/lib.rs",
            "pub struct Resolver;\nimpl Resolver {\n    pub fn new() -> Self {\n        Resolver\n    }\n}\n",
        ),
        (
            "kit/tests/t.rs",
            "use kit::*;\n\nfn t() {\n    let _r = Resolver::new();\n}\n",
        ),
    ]);
    assert!(
        has_call(&result, "t", "kit/src/resolver.rs::Resolver.new"),
        "got {:?}",
        calls(&result)
    );
    assert!(
        calls_into(&result, "other/src/lib.rs").is_empty(),
        "got {:?}",
        calls(&result)
    );
}

/// `use crate::treesitter::{get_node_text}` where `treesitter` only re-exports
/// the function through a `pub(crate) use leaf::*;`.
#[test]
fn a_named_import_through_a_barrels_private_glob_reaches_the_declaration() {
    let result = resolve(&[
        ("kit/src/lib.rs", "pub mod barrel;\nmod user;\n"),
        (
            "kit/src/barrel.rs",
            "mod leaf;\npub(crate) use self::leaf::*;\n",
        ),
        ("kit/src/barrel/leaf.rs", "pub(crate) fn node_text() {}\n"),
        (
            "kit/src/user.rs",
            "use crate::barrel::{node_text};\n\nfn go() {\n    node_text();\n}\n",
        ),
    ]);
    assert!(
        has_call(&result, "go", "kit/src/barrel/leaf.rs::node_text"),
        "got {:?}",
        calls(&result)
    );
}

/// A cycle of glob re-exports must terminate and bind nothing.
#[test]
fn cyclic_glob_reexports_terminate_and_bind_nothing() {
    let result = resolve(&[
        ("kit/src/lib.rs", "mod a;\nmod b;\n"),
        ("kit/src/a.rs", "pub use crate::b::*;\n"),
        ("kit/src/b.rs", "pub use crate::a::*;\n"),
        (
            "kit/src/user.rs",
            "use crate::a::*;\n\nfn go() {\n    Missing::new();\n}\n",
        ),
    ]);
    assert!(calls(&result).is_empty(), "got {:?}", calls(&result));
}

/// A type declared twice under glob imports is no answer.
#[test]
fn two_globs_that_both_publish_the_name_bind_nothing() {
    let result = resolve(&[
        (
            "a/src/lib.rs",
            "pub struct Thing;\nimpl Thing {\n    pub fn new() {}\n}\n",
        ),
        (
            "b/src/lib.rs",
            "pub struct Thing;\nimpl Thing {\n    pub fn new() {}\n}\n",
        ),
        (
            "c/src/lib.rs",
            "use a::*;\nuse b::*;\n\nfn go() {\n    Thing::new();\n}\n",
        ),
    ]);
    assert!(
        !has_call(&result, "go", "Thing.new"),
        "an ambiguous glob must not pick one; got {:?}",
        calls(&result)
    );
}

/// A method written on the type and a trait method of the same name on the
/// same type are two declarations; which one `Type::name()` means is a
/// question about types this rung does not ask.
#[test]
fn an_inherent_and_a_trait_associated_fn_of_one_name_abstain() {
    let result = resolve(&[(
        "src/lib.rs",
        "\
pub struct Foo;
pub trait Make {
    fn make() -> Self;
}
impl Foo {
    pub fn make() -> Self {
        Foo
    }
}
impl Make for Foo {
    fn make() -> Self {
        Foo
    }
}
fn go() {
    Foo::make();
}
",
    )]);
    let into_foo: Vec<_> = calls(&result)
        .into_iter()
        .filter(|(from, to)| from.ends_with("::go") && to.contains("Foo.make"))
        .collect();
    assert!(
        into_foo.len() <= 1,
        "at most one declaration may be bound, never both; got {into_foo:?}"
    );
}

/// `devmap_store::Store::open(..)`: a crate-qualified type path whose `impl`
/// sits in a different file of that crate than the struct, beside a namesake
/// type in another crate.
#[test]
fn a_crate_qualified_type_path_finds_the_impl_in_another_file() {
    let result = resolve(&[
        (
            "store/src/lib.rs",
            "mod db;\nmod open;\npub use db::Store;\n",
        ),
        ("store/src/db.rs", "pub struct Store;\n"),
        (
            "store/src/open.rs",
            "use crate::db::Store;\nimpl Store {\n    pub fn open() {}\n}\n",
        ),
        (
            "other/src/lib.rs",
            "pub struct Store;\nimpl Store {\n    pub fn open() {}\n}\n",
        ),
        (
            "cli/src/main.rs",
            "fn go() {\n    store::Store::open();\n}\n",
        ),
    ]);
    assert!(
        has_call(&result, "go", "store/src/open.rs::Store.open"),
        "got {:?}",
        calls(&result)
    );
    assert!(
        calls_into(&result, "other/src/lib.rs").is_empty(),
        "got {:?}",
        calls(&result)
    );
}

/// `crate::barrel::node_text()`: a module path whose module only re-exports
/// the function.
#[test]
fn a_module_path_to_a_function_a_barrel_reexports_reaches_the_declaration() {
    let result = resolve(&[
        ("kit/src/lib.rs", "pub mod barrel;\nmod user;\n"),
        (
            "kit/src/barrel.rs",
            "mod leaf;\npub(crate) use self::leaf::*;\n",
        ),
        ("kit/src/barrel/leaf.rs", "pub(crate) fn node_text() {}\n"),
        (
            "kit/src/user.rs",
            "fn go() {\n    crate::barrel::node_text();\n}\n",
        ),
    ]);
    assert!(
        has_call(&result, "go", "kit/src/barrel/leaf.rs::node_text"),
        "got {:?}",
        calls(&result)
    );
}

/// A one-letter type declared in the caller's own file is a type like any
/// other; the same letter as the calling fn's generic parameter is not.
#[test]
fn a_one_letter_type_is_a_type_unless_the_caller_declares_it_generic() {
    let result = resolve(&[
        (
            "tests/t.rs",
            "\
struct F;
impl F {
    fn new() -> F {
        F
    }
    fn hole() -> F {
        Self::new()
    }
}
trait Make {
    fn new() -> Self;
}
fn t() {
    F::hole();
}
fn generic<F: Make>() {
    F::new();
}
",
        ),
        (
            "tests/u.rs",
            "struct F;\nimpl F {\n    fn new() -> F {\n        F\n    }\n    fn hole() -> F {\n        F\n    }\n}\n",
        ),
    ]);
    assert!(
        has_call(&result, "::t", "tests/t.rs::F.hole"),
        "got {:?}",
        calls(&result)
    );
    assert!(
        has_call(&result, "F.hole", "tests/t.rs::F.new"),
        "got {:?}",
        calls(&result)
    );
    assert!(
        !calls(&result)
            .iter()
            .any(|(from, to)| from.ends_with("::generic") && to.contains("F.new")),
        "`F` in `generic<F: Make>` is the type parameter; got {:?}",
        calls(&result)
    );
}

/// A generic parameter spelled like a type is not that type.
#[test]
fn a_generic_parameter_is_not_the_struct_of_the_same_name() {
    let result = resolve(&[(
        "src/lib.rs",
        "\
pub struct Item;
impl Item {
    pub fn create() {}
}
pub trait Factory {
    fn create() -> Self;
}
fn go<Item: Factory>() {
    Item::create();
}
",
    )]);
    assert!(
        !has_call(&result, "::go", "Item.create"),
        "`Item` is the function's own type parameter here; got {:?}",
        calls(&result)
    );
}

/// An impl generated by a macro is invisible to the extractor: no edge, no
/// crash, and no neighbouring type's method taken in its place.
#[test]
fn a_macro_generated_impl_is_not_guessed() {
    let result = resolve(&[
        (
            "src/lib.rs",
            "\
macro_rules! gen {
    () => {
        impl Widget {
            pub fn built() {}
        }
    };
}
pub struct Widget;
gen!();
fn go() {
    Widget::built();
}
",
        ),
        (
            "src/other.rs",
            "pub struct Gadget;\nimpl Gadget {\n    pub fn built() {}\n}\n",
        ),
    ]);
    assert!(
        calls_into(&result, "src/other.rs").is_empty(),
        "got {:?}",
        calls(&result)
    );
}

fn simulate_schema_102_payload(ext: &mut Extraction) {
    if let Some(facts) = ext.rust_scope_facts.as_mut() {
        facts.method_impls.clear();
        facts.cfg_attr_spans.clear();
        if let Some(macros) = facts.macros.as_mut() {
            macros.facts_version = 1;
        }
    }
}

#[test]
fn legacy_schema_102_payload_must_not_fail_open_on_trait_or_dyn_dispatch() {
    let mut assoc_exts = vec![
        extract_file(
            "src/a.rs",
            "pub struct Store;\npub trait Hidden {\n    fn secret() -> u8;\n}\nimpl Hidden for Store {\n    fn secret() -> u8 { 7 }\n}\n",
        ),
        extract_file(
            "src/lib.rs",
            "mod a;\nuse crate::a::Store;\npub fn caller() -> u8 {\n    Store::secret()\n}\n",
        ),
    ];
    simulate_schema_102_payload(&mut assoc_exts[0]);
    let mut resolver = Resolver::new();
    resolver.index_extractions(&assoc_exts);
    let assoc_res = resolver.resolve_all(&assoc_exts).unwrap();
    assert!(
        calls(&assoc_res).is_empty(),
        "schema-102 payload must abstain instead of binding Hidden::secret: {:?}",
        calls(&assoc_res)
    );

    let mut dyn_ext = extract_file(
        "src/lib.rs",
        "pub trait TA { fn m(&self) -> u8; }\n\
         pub trait TB { fn m(&self) -> u8; }\n\
         pub struct S;\n\
         impl TA for S { fn m(&self) -> u8 { 1 } }\n\
         impl TB for S { fn m(&self) -> u8 { 2 } }\n\
         pub fn caller(x: &dyn TA) -> u8 { x.m() }\n",
    );
    simulate_schema_102_payload(&mut dyn_ext);
    let dyn_exts = vec![dyn_ext];
    let mut dyn_resolver = Resolver::new();
    dyn_resolver.index_extractions(&dyn_exts);
    let dyn_res = dyn_resolver.resolve_all(&dyn_exts).unwrap();
    assert!(
        !calls(&dyn_res).iter().any(|(_, t)| t.contains('@')),
        "schema-102 payload must not dispatch dyn TA to impl TB: {:?}",
        calls(&dyn_res)
    );
}

#[test]
fn glob_shadowing_abstains_regardless_of_block_or_module_glob_order() {
    let r1 = resolve(&[
        ("src/a.rs", "pub struct S;\nimpl S { pub fn new() {} }\n"),
        (
            "src/lib.rs",
            "mod a;\npub fn caller() {\n    use crate::a::*;\n    use external_dep::*;\n    S::new();\n}\n",
        ),
    ]);
    let r2 = resolve(&[
        ("src/a.rs", "pub struct S;\nimpl S { pub fn new() {} }\n"),
        (
            "src/lib.rs",
            "mod a;\npub fn caller() {\n    use external_dep::*;\n    use crate::a::*;\n    S::new();\n}\n",
        ),
    ]);
    assert_eq!(calls(&r1), calls(&r2));
    assert!(calls(&r1).is_empty(), "got {:?}", calls(&r1));

    let mod_glob = resolve(&[
        ("src/a.rs", "pub struct S;\nimpl S { pub fn new() {} }\n"),
        (
            "src/b.rs",
            "macro_rules! mk { () => { pub struct S; }; }\nmk!();\n",
        ),
        (
            "src/lib.rs",
            "mod a;\nmod b;\nuse crate::a::*;\nuse crate::b::*;\npub fn caller() {\n    S::new();\n}\n",
        ),
    ]);
    assert!(
        calls(&mod_glob).is_empty(),
        "module glob beside incomplete macro glob must abstain: {:?}",
        calls(&mod_glob)
    );
}

#[test]
fn cfg_gated_local_struct_beside_outer_use_abstains() {
    let res = resolve(&[
        (
            "src/other.rs",
            "pub struct Store;\nimpl Store { pub fn tag() -> u8 { 2 } }\n",
        ),
        (
            "src/lib.rs",
            "mod other;\nuse crate::other::Store;\n\
             pub fn caller() -> u8 {\n\
                 #[cfg(feature = \"x\")]\n\
                 struct Store;\n\
                 #[cfg(feature = \"x\")]\n\
                 impl Store { fn tag() -> u8 { 1 } }\n\
                 Store::tag()\n\
             }\n",
        ),
    ]);
    assert!(
        calls(&res).is_empty(),
        "cfg-gated local struct conflicting with outer `use other::Store` must abstain: {:?}",
        calls(&res)
    );
}

#[test]
fn non_cfg_generic_inherent_impls_do_not_collapse() {
    let res = resolve(&[(
        "src/lib.rs",
        "pub struct Foo<T>(T);\n\
         impl Foo<u8> {\n    pub fn make() -> Self { Foo(0) }\n}\n\
         impl Foo<u16> {\n    pub fn make() -> Self { Foo(0) }\n}\n\
         pub fn caller() {\n    let _ = Foo::<u16>::make();\n}\n",
    )]);
    assert!(
        calls(&res).is_empty(),
        "two non-cfg inherent impls must not collapse via one_cfg_identity: {:?}",
        calls(&res)
    );
}

#[test]
fn qualified_external_trait_and_unknown_trait_with_external_glob_do_not_match() {
    let ext_trait = resolve(&[
        ("src/a.rs", "pub trait MyTrait { fn make() -> u8; }\n"),
        (
            "src/s.rs",
            "pub struct S;\nimpl external_crate::MyTrait for S {\n    fn make() -> u8 { 9 }\n}\n",
        ),
        (
            "src/lib.rs",
            "mod a;\nmod s;\nuse crate::a::MyTrait;\nuse crate::s::S;\npub fn caller() -> u8 {\n    S::make()\n}\n",
        ),
    ]);
    assert!(calls(&ext_trait).is_empty(), "got {:?}", calls(&ext_trait));

    let ext_glob = resolve(&[
        ("src/a.rs", "pub trait Make { fn make() -> u8; }\n"),
        ("src/b.rs", "pub trait Make { fn make() -> u8; }\n"),
        (
            "src/s.rs",
            "pub struct S;\nimpl crate::a::Make for S {\n    fn make() -> u8 { 1 }\n}\n",
        ),
        (
            "src/lib.rs",
            "mod a;\nmod b;\nmod s;\nuse external_dep::*;\nuse crate::s::S;\npub fn caller() -> u8 {\n    S::make()\n}\n",
        ),
    ]);
    assert!(calls(&ext_glob).is_empty(), "got {:?}", calls(&ext_glob));
}

#[test]
fn value_ref_to_assoc_fn_checks_trait_in_scope() {
    let res = resolve(&[
        (
            "src/a.rs",
            "pub struct Store;\npub trait SecretTrait {\n    fn build() -> Self;\n}\nimpl SecretTrait for Store {\n    fn build() -> Self { Store }\n}\n",
        ),
        (
            "src/lib.rs",
            "mod a;\nuse crate::a::Store;\npub fn caller() -> fn() -> Store {\n    Store::build\n}\n",
        ),
    ]);
    let refs: Vec<_> = res
        .edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::References && e.source_symbol == "src/lib.rs::caller")
        .collect();
    assert!(
        !refs.iter().any(|e| e.target_symbol.ends_with("Store.build")),
        "value-ref Store::build must not bind SecretTrait::build when SecretTrait is out of scope: {refs:?}"
    );
}

#[test]
fn self_dot_m_prefers_cross_file_inherent_and_checks_trait_default_scope() {
    let r_inherent = resolve(&[
        ("src/lib.rs", "pub mod a;\npub mod b;\n"),
        (
            "src/a.rs",
            "pub struct S;\n\
             pub trait T { fn helper(&self); }\n\
             impl T for S {\n    fn helper(&self) {}\n}\n\
             impl S {\n    pub fn caller(&self) {\n        self.helper();\n    }\n}\n",
        ),
        (
            "src/b.rs",
            "use crate::a::S;\nimpl S {\n    pub fn helper(&self) {}\n}\n",
        ),
    ]);
    assert!(
        has_call(&r_inherent, "src/a.rs::S.caller", "src/b.rs::S.helper")
            && !has_call(&r_inherent, "src/a.rs::S.caller", "src/a.rs::S.helper"),
        "expected inherent b.rs::S.helper, got {:?}",
        calls(&r_inherent)
    );

    let r_default = resolve(&[
        ("src/lib.rs", "pub mod a;\npub mod b;\npub mod traits;\n"),
        (
            "src/traits.rs",
            "pub trait HiddenTrait {\n    fn helper(&self) {}\n}\n",
        ),
        (
            "src/b.rs",
            "use crate::a::S;\nuse crate::traits::HiddenTrait;\nimpl HiddenTrait for S {}\n",
        ),
        (
            "src/a.rs",
            "pub struct S;\nimpl S {\n    pub fn caller(&self) {\n        self.helper();\n    }\n}\n",
        ),
    ]);
    assert!(
        calls(&r_default).is_empty(),
        "self.helper() must not dispatch to HiddenTrait default when HiddenTrait is not in scope: {:?}",
        calls(&r_default)
    );
}

#[test]
fn type_path_self_method_and_aliased_value_ref_enforce_visibility() {
    let r_method_vis = resolve(&[
        (
            "crate_a/src/lib.rs",
            "pub struct Store;\nimpl Store {\n    pub(crate) fn secret() -> u8 { 1 }\n    fn private_only() -> u8 { 2 }\n}\n",
        ),
        (
            "crate_b/src/lib.rs",
            "use crate_a::Store;\npub fn caller() -> u8 {\n    Store::secret() + Store::private_only()\n}\n",
        ),
    ]);
    assert!(
        calls(&r_method_vis).is_empty(),
        "2d0 must enforce method visibility across crates: {:?}",
        calls(&r_method_vis)
    );

    let r_type_vis = resolve(&[
        (
            "crate_a/src/lib.rs",
            "pub(crate) struct HiddenStore;\nimpl HiddenStore {\n    pub fn open() -> u8 { 1 }\n}\n",
        ),
        (
            "crate_b/src/lib.rs",
            "use crate_a::HiddenStore;\npub fn caller() -> u8 {\n    HiddenStore::open()\n}\n",
        ),
    ]);
    assert!(
        calls(&r_type_vis).is_empty(),
        "2d0 must enforce type visibility across crates: {:?}",
        calls(&r_type_vis)
    );

    let r_self_vis = resolve(&[
        ("src/lib.rs", "pub mod a;\npub mod b;\n"),
        (
            "src/a.rs",
            "pub struct S;\nimpl S {\n    pub fn caller(&self) {\n        self.restricted();\n    }\n}\n",
        ),
        ("src/b.rs", "mod sub;\n"),
        (
            "src/b/sub.rs",
            "use crate::a::S;\nimpl S {\n    pub(super) fn restricted(&self) {}\n}\n",
        ),
    ]);
    assert!(
        calls(&r_self_vis).is_empty(),
        "self.restricted() must enforce pub(super) visibility: {:?}",
        calls(&r_self_vis)
    );

    let r_alias_ref = resolve(&[
        (
            "crate_a/src/lib.rs",
            "pub(crate) struct HiddenStore;\nimpl HiddenStore {\n    pub fn open() -> u8 { 1 }\n}\n",
        ),
        (
            "crate_b/src/lib.rs",
            "use crate_a::HiddenStore as Alias;\npub fn caller() -> fn() -> u8 {\n    Alias::open\n}\n",
        ),
    ]);
    let alias_refs: Vec<_> = r_alias_ref
        .edges
        .iter()
        .filter(|e| {
            e.edge_kind == EdgeKind::References && e.source_symbol == "crate_b/src/lib.rs::caller"
        })
        .collect();
    assert!(
        !alias_refs
            .iter()
            .any(|e| e.target_symbol.ends_with("HiddenStore.open")),
        "aliased value-ref Alias::open must enforce target type visibility: {alias_refs:?}"
    );
}
