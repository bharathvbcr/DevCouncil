//! Rust name scope for type paths: `docs/devmap/design/rust-module-visibility.md`
//! §13 (R-use-scope, R-inline, R-cfg, R-inherent), each rule pinned by the
//! rustc probe it rests on (`docs/devmap/design/probes/rust-type-paths/`).
//!
//! B1–B4 are the four repros that parked `lane/rust-type-paths` at `f7775c57`
//! (two inline modules and two `Store`s; `#[cfg]` arms; an inline-module type
//! beside a glob; an inherent `new` beside a trait's). Every test here that
//! asserts the new behaviour failed on `f7775c57`.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::model::{Resolution, ResolutionResult};
use devmap_resolve::Resolver;

fn extract(files: &[(&str, &str)]) -> Vec<Extraction> {
    files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect()
}

fn resolve_extractions(extractions: &[Extraction]) -> ResolutionResult {
    let mut resolver = Resolver::new();
    resolver.index_extractions(extractions);
    resolver.resolve_all(extractions).unwrap()
}

fn resolve(files: &[(&str, &str)]) -> ResolutionResult {
    resolve_extractions(&extract(files))
}

/// `(caller, callee)` of every `Calls` edge.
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

fn calls_from(result: &ResolutionResult, caller: &str) -> Vec<String> {
    calls(result)
        .into_iter()
        .filter(|(from, _)| from.ends_with(caller))
        .map(|(_, to)| to)
        .collect()
}

/// The ledger reasons of the unresolved calls written in `caller`.
fn reasons_of(result: &ResolutionResult, caller: &str) -> Vec<String> {
    result
        .unresolved
        .iter()
        .filter(|row| row.source_symbol.ends_with(caller))
        .filter_map(|row| match row.resolution.as_ref() {
            Resolution::Unresolved { reason } => Some(reason.clone()),
            _ => None,
        })
        .collect()
}

const STORE_A: &str =
    "pub struct Store;\nimpl Store {\n    pub fn tag() -> u8 {\n        1\n    }\n}\n";
const STORE_B: &str =
    "pub struct Store;\nimpl Store {\n    pub fn tag() -> u8 {\n        2\n    }\n}\n";

/// B1 (rustc probe us1/us1n): two inline modules, each with its own `use`.
#[test]
fn two_inline_modules_each_read_their_own_use() {
    let result = resolve(&[
        ("src/a.rs", STORE_A),
        ("src/b.rs", STORE_B),
        (
            "src/lib.rs",
            "\
mod a;
mod b;
pub mod one {
    use crate::a::Store;
    pub fn x() -> u8 {
        Store::tag()
    }
}
pub mod two {
    use crate::b::Store;
    pub fn y() -> u8 {
        Store::tag()
    }
}
",
        ),
    ]);
    assert!(
        has_call(&result, "x", "src/a.rs::Store.tag"),
        "`one` imports a::Store; got {:?}",
        calls(&result)
    );
    assert!(
        has_call(&result, "y", "src/b.rs::Store.tag"),
        "`two` imports b::Store; got {:?}",
        calls(&result)
    );
    assert!(
        !has_call(&result, "x", "src/b.rs::Store.tag")
            && !has_call(&result, "y", "src/a.rs::Store.tag"),
        "no cross edge; got {:?}",
        calls(&result)
    );
}

/// us4: a `use` in a fn body binds in that fn, not in the module.
#[test]
fn a_use_in_a_fn_body_binds_in_that_fn() {
    let result = resolve(&[
        ("src/a.rs", STORE_A),
        ("src/b.rs", STORE_B),
        (
            "src/lib.rs",
            "\
mod a;
mod b;
use a::Store;
fn f() -> u8 {
    use b::Store;
    Store::tag()
}
fn g() -> u8 {
    Store::tag()
}
",
        ),
    ]);
    assert!(
        has_call(&result, "::f", "src/b.rs::Store.tag"),
        "`f`'s own `use b::Store` (rustc: f=2); got {:?}",
        calls(&result)
    );
    assert!(
        has_call(&result, "::g", "src/a.rs::Store.tag"),
        "`g` reads the file's `use a::Store` (rustc: g=1); got {:?}",
        calls(&result)
    );
}

/// A `use` in a nested block covers only that block's byte span (`scope_at`):
/// the inner site reads `b::Store` and the outer site still reads `a::Store`.
#[test]
fn a_use_in_a_nested_block_scopes_by_byte_span() {
    let result = resolve(&[
        ("src/a.rs", STORE_A),
        ("src/b.rs", STORE_B),
        (
            "src/lib.rs",
            "\
mod a;
mod b;
use a::Store;
fn f(flag: bool) -> u8 {
    if flag {
        use b::Store;
        return Store::tag();
    }
    Store::tag()
}
",
        ),
    ]);
    assert!(
        has_call(&result, "::f", "src/a.rs::Store.tag"),
        "outer call still reads `use a::Store`: {:?}",
        calls(&result)
    );
    assert!(
        has_call(&result, "::f", "src/b.rs::Store.tag"),
        "inner call reads `use b::Store`: {:?}",
        calls(&result)
    );
}

#[test]
fn a_use_in_one_module_does_not_bind_in_the_file_scope() {
    let result = resolve(&[
        ("src/a.rs", STORE_A),
        (
            "src/lib.rs",
            "\
mod a;
mod m {
    use crate::a::Store;
    pub fn f() -> u8 {
        Store::tag()
    }
}
fn g() -> u8 {
    Store::tag()
}
",
        ),
    ]);
    assert!(
        has_call(&result, "f", "src/a.rs::Store.tag"),
        "got {:?}",
        calls(&result)
    );
    assert!(
        calls_from(&result, "g").is_empty(),
        "`m`'s `use` is not in `g`'s scope (rustc: E0433); got {:?}",
        calls(&result)
    );
}

/// us6: `use super::*;` is how a child module sees its parent's `use`.
#[test]
fn a_glob_of_the_parent_carries_the_parents_use_into_a_module() {
    let result = resolve(&[
        ("src/a.rs", STORE_A),
        ("src/b.rs", STORE_B),
        (
            "src/lib.rs",
            "\
mod a;
mod b;
use a::Store;
mod viaglob {
    use super::*;
    pub fn f() -> u8 {
        Store::tag()
    }
}
mod override_glob {
    use super::*;
    use crate::b::Store;
    pub fn g() -> u8 {
        Store::tag()
    }
}
",
        ),
    ]);
    assert!(
        has_call(&result, "f", "src/a.rs::Store.tag"),
        "the glob carries `use a::Store`; got {:?}",
        calls(&result)
    );
    assert!(
        has_call(&result, "g", "src/b.rs::Store.tag"),
        "a named `use` outranks the glob; got {:?}",
        calls(&result)
    );
}

/// Self-attack: a glob of a glob. `inner`'s `use super::*;` reaches `outer`,
/// whose own `use super::*;` reaches the file's `use a::Store;`.
#[test]
fn a_chain_of_parent_globs_reaches_the_file_scope() {
    let result = resolve(&[
        ("src/a.rs", STORE_A),
        ("src/b.rs", STORE_B),
        (
            "src/lib.rs",
            "\
mod a;
mod b;
use a::Store;
mod outer {
    use super::*;
    pub mod inner {
        use super::*;
        pub fn f() -> u8 {
            Store::tag()
        }
    }
}
",
        ),
    ]);
    assert!(
        has_call(&result, "f", "src/a.rs::Store.tag"),
        "got {:?}",
        calls(&result)
    );
}

/// Self-attack: a type an inline module declares beats the file's import of
/// the same name inside that module, and only there.
#[test]
fn a_module_that_declares_a_name_reads_its_own_beside_the_files_import() {
    let result = resolve(&[
        ("src/a.rs", STORE_A),
        (
            "src/lib.rs",
            "\
mod a;
use a::Store;
mod m {
    pub struct Store;
    impl Store {
        pub fn tag() -> u8 {
            9
        }
    }
    pub fn f() -> u8 {
        Store::tag()
    }
}
pub fn g() -> u8 {
    Store::tag()
}
",
        ),
    ]);
    let f_targets = calls_from(&result, "::f");
    assert!(
        f_targets.iter().all(|to| !to.starts_with("src/a.rs")),
        "`m` declares its own `Store`; `f` must not reach a::Store; got {:?}",
        calls(&result)
    );
    assert!(
        has_call(&result, "g", "src/a.rs::Store.tag"),
        "`g` reads the file's import; got {:?}",
        calls(&result)
    );
}

/// Self-attack: a block's own `use` that names what the module names binds.
#[test]
fn a_block_use_that_agrees_with_the_module_binds() {
    let result = resolve(&[
        ("src/a.rs", STORE_A),
        ("src/b.rs", STORE_B),
        (
            "src/lib.rs",
            "mod a;\nmod b;\nuse a::Store;\nfn f() -> u8 {\n    use a::Store;\n    Store::tag()\n}\n",
        ),
    ]);
    assert!(
        has_call(&result, "f", "src/a.rs::Store.tag"),
        "got {:?}",
        calls(&result)
    );
}

/// Found on the corpus: `#[cfg(test)] mod tests { use super::*; use crate::a::Store; … }`.
/// The gate is on the whole module, so none of its `use`s is a variant of
/// another, and the glob beside a named import is the ordinary shape.
#[test]
fn a_gated_module_with_the_path_to_itself_binds_its_uses() {
    let result = resolve(&[
        ("src/a.rs", STORE_A),
        ("src/b.rs", STORE_B),
        (
            "src/lib.rs",
            "\
mod a;
mod b;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::a::Store;
    pub fn t() -> u8 {
        Store::tag()
    }
}
",
        ),
    ]);
    assert!(
        has_call(&result, "t", "src/a.rs::Store.tag"),
        "got {:?} / {:?}",
        calls(&result),
        reasons_of(&result, "t")
    );
}

/// Found on the corpus: `use super::*;` at the top of a test module and
/// `use super::Resolver;` inside one test fn reach the one declaration, so the
/// block's own `use` is no second reading.
#[test]
fn a_block_use_and_a_module_glob_that_reach_one_declaration_bind() {
    let result = resolve(&[
        ("src/a.rs", STORE_A),
        ("src/b.rs", STORE_B),
        (
            "src/lib.rs",
            "\
mod a;
mod b;
use a::Store;
mod tests {
    use super::*;
    pub fn t() -> u8 {
        use super::Store;
        Store::tag()
    }
}
",
        ),
    ]);
    assert!(
        has_call(&result, "t", "src/a.rs::Store.tag"),
        "got {:?} / {:?}",
        calls(&result),
        reasons_of(&result, "t")
    );
}

/// Found on the corpus (Blitztree): a type declared in a sibling file's inline
/// `mod tests`, reached by `use super::tests::Scratch;` inside a test fn of a
/// child file that also has `use super::*;`.
#[test]
fn a_block_use_of_an_inline_modules_type_through_super_binds() {
    let result = resolve(&[
        ("src/lib.rs", "pub mod cleanup;\n"),
        (
            "src/cleanup.rs",
            "mod stress_tests;\nmod tests {\n    pub(super) struct Scratch(pub String);\n    impl Scratch {\n        pub fn new(tag: &str) -> Scratch {\n            Scratch(tag.into())\n        }\n    }\n}\n",
        ),
        (
            "src/cleanup/stress_tests.rs",
            "use super::*;\npub fn t() -> usize {\n    use super::tests::Scratch;\n    let s = Scratch::new(\"x\");\n    s.0.len()\n}\n",
        ),
    ]);
    assert!(
        has_call(&result, "::t", "src/cleanup.rs::Scratch.new"),
        "got {:?} / {:?}",
        calls(&result),
        reasons_of(&result, "::t")
    );
}

/// B2 (probe cf1): gated arms of one name are a variant set; no arm wins.
#[test]
fn cfg_gated_arms_of_one_name_bind_no_arm() {
    let result = resolve(&[
        ("src/a.rs", STORE_A),
        ("src/b.rs", STORE_B),
        (
            "src/lib.rs",
            "\
mod a;
mod b;
#[cfg(unix)]
use crate::a::Store;
#[cfg(windows)]
use crate::b::Store;
pub fn c() -> u8 {
    Store::tag()
}
",
        ),
    ]);
    assert!(
        calls_from(&result, "c").is_empty(),
        "each arm is live in one build only; got {:?}",
        calls(&result)
    );
    assert!(
        reasons_of(&result, "c")
            .iter()
            .any(|reason| reason == "rust_cfg_variant_import"),
        "the abstention is a ledger row with its reason; got {:?}",
        reasons_of(&result, "c")
    );
}

/// A lone gated `use` is no variant set: nothing else binds the name, so a
/// call that compiles reads it.
#[test]
fn a_lone_gated_use_still_binds() {
    let result = resolve(&[
        ("src/a.rs", STORE_A),
        (
            "src/lib.rs",
            "mod a;\n#[cfg(feature = \"x\")]\nuse crate::a::Store;\npub fn c() -> u8 {\n    Store::tag()\n}\n",
        ),
    ]);
    assert!(
        has_call(&result, "c", "src/a.rs::Store.tag"),
        "got {:?}",
        calls(&result)
    );
}

/// R-cfg 5 (probe cf2): a gated `use` beside an ungated one of the name.
#[test]
fn a_gated_use_beside_an_ungated_one_abstains_with_its_reason() {
    let result = resolve(&[
        ("src/a.rs", STORE_A),
        ("src/b.rs", STORE_B),
        (
            "src/lib.rs",
            "\
mod a;
mod b;
use crate::a::Store;
#[cfg(windows)]
use crate::b::Store;
pub fn c() -> u8 {
    Store::tag()
}
",
        ),
    ]);
    assert!(
        calls_from(&result, "c").is_empty(),
        "got {:?}",
        calls(&result)
    );
    assert!(
        reasons_of(&result, "c")
            .iter()
            .any(|reason| reason == "rust_cfg_gated_import_beside_ungated"),
        "got {:?}",
        reasons_of(&result, "c")
    );
}

/// R-cfg 6 (probe cf3): a gated named `use` beside a glob.
#[test]
fn a_gated_use_beside_a_glob_abstains_with_its_reason() {
    let result = resolve(&[
        ("src/a.rs", STORE_A),
        ("src/b.rs", STORE_B),
        (
            "src/lib.rs",
            "\
mod a;
mod b;
use crate::a::*;
#[cfg(windows)]
use crate::b::Store;
pub fn c() -> u8 {
    Store::tag()
}
",
        ),
    ]);
    assert!(
        calls_from(&result, "c").is_empty(),
        "got {:?}",
        calls(&result)
    );
    assert!(
        reasons_of(&result, "c")
            .iter()
            .any(|reason| reason == "rust_cfg_gated_import_beside_glob"),
        "got {:?}",
        reasons_of(&result, "c")
    );
}

/// Two gated inline modules of one name (probe cf4) are variants too.
#[test]
fn two_cfg_gated_modules_of_one_name_bind_no_arm() {
    let result = resolve(&[
        ("src/a.rs", STORE_A),
        ("src/b.rs", STORE_B),
        (
            "src/lib.rs",
            "\
mod a;
mod b;
#[cfg(unix)]
mod imp {
    use crate::a::Store;
    pub fn go() -> u8 {
        Store::tag()
    }
}
#[cfg(windows)]
mod imp {
    use crate::b::Store;
    pub fn go() -> u8 {
        Store::tag()
    }
}
",
        ),
    ]);
    assert!(
        calls_from(&result, "go").is_empty(),
        "each module is live in one build only; got {:?}",
        calls(&result)
    );
}

/// B3 (probe il1/il2): an inline module's type is not in the file's scope.
#[test]
fn an_inline_modules_type_is_not_in_file_scope() {
    let result = resolve(&[(
        "src/lib.rs",
        "\
use std::io::*;
mod inner {
    pub(super) struct Error;
    impl Error {
        pub(super) fn new() -> Error {
            Error
        }
    }
}
pub fn k() {
    let _ = Error::new(ErrorKind::Other, \"x\");
}
",
    )]);
    assert!(
        !has_call(&result, "k", "Error.new"),
        "`Error` at file scope is `std::io::Error`, not `inner::Error`; got {:?}",
        calls(&result)
    );
}

/// B3 without a glob (probe il2): the bare name is undeclared at file scope.
#[test]
fn an_inline_modules_type_needs_a_path_or_a_use() {
    let result = resolve(&[(
        "src/lib.rs",
        "\
mod inner {
    pub struct Error;
    impl Error {
        pub fn new() -> u8 {
            1
        }
    }
}
pub fn k() {
    let _ = Error::new();
}
pub fn via_use() {
    use self::inner::Error;
    let _ = Error::new();
}
",
    )]);
    assert!(
        calls_from(&result, "k").is_empty(),
        "got {:?}",
        calls(&result)
    );
    assert!(
        has_call(&result, "via_use", "Error.new"),
        "a `use` brings it into scope (probe il3); got {:?}",
        calls(&result)
    );
}

const B4_A: &str = "pub struct Typ;\nimpl Typ {\n    pub fn new() -> u8 {\n        1\n    }\n}\n";
const B4_B: &str = "use crate::a::Typ;\npub trait Tr {\n    fn new() -> u8;\n}\nimpl Tr for Typ {\n    fn new() -> u8 {\n        2\n    }\n}\n";

/// B4 (probes ih1/ih2): the inherent `new` outranks the trait's.
#[test]
fn an_inherent_associated_fn_outranks_a_trait_one() {
    let result = resolve(&[
        ("src/a.rs", B4_A),
        ("src/b.rs", B4_B),
        (
            "src/lib.rs",
            "mod a;\nmod b;\nuse b::Tr;\npub fn caller() -> u8 {\n    a::Typ::new()\n}\npub fn imported() -> u8 {\n    use a::Typ;\n    Typ::new()\n}\n",
        ),
    ]);
    assert!(
        has_call(&result, "caller", "src/a.rs::Typ.new"),
        "`a::Typ::new()` is the inherent one (rustc runs 1, ih1/ih2); got {:?}",
        calls(&result)
    );
    assert!(
        !has_call(&result, "caller", "src/b.rs::Typ.new"),
        "got {:?}",
        calls(&result)
    );
    assert!(
        has_call(&result, "imported", "src/a.rs::Typ.new"),
        "the same through a `use`; got {:?}",
        calls(&result)
    );
}

/// ih6: the traits in scope at the site decide among trait-only candidates.
#[test]
fn a_trait_only_associated_fn_follows_the_trait_in_scope() {
    let result = resolve(&[
        (
            "src/m.rs",
            "pub struct Typ;\npub trait T1 {\n    fn f() -> u8;\n}\npub trait T2 {\n    fn f() -> u8;\n}\n",
        ),
        (
            "src/t1.rs",
            "use crate::m::{T1, Typ};\nimpl T1 for Typ {\n    fn f() -> u8 {\n        1\n    }\n}\n",
        ),
        (
            "src/t2.rs",
            "use crate::m::{T2, Typ};\nimpl T2 for Typ {\n    fn f() -> u8 {\n        2\n    }\n}\n",
        ),
        (
            "src/lib.rs",
            "\
mod m;
mod t1;
mod t2;
mod one {
    use crate::m::{Typ, T1};
    pub fn go_one() -> u8 {
        Typ::f()
    }
}
mod two {
    use crate::m::{Typ, T2};
    pub fn go_two() -> u8 {
        Typ::f()
    }
}
",
        ),
    ]);
    let rows = calls(&result);
    assert!(
        rows.iter()
            .any(|(from, to)| from.ends_with("go_one") && to.ends_with("src/t1.rs::Typ.f")),
        "`one` imports T1; got {rows:?}"
    );
    assert!(
        rows.iter()
            .any(|(from, to)| from.ends_with("go_two") && to.ends_with("src/t2.rs::Typ.f")),
        "`two` imports T2; got {rows:?}"
    );
    assert!(
        !rows.iter().any(
            |(from, to)| (from.ends_with("go_one") && to.ends_with("t2.rs::Typ.f"))
                || (from.ends_with("go_two") && to.ends_with("t1.rs::Typ.f"))
        ),
        "no cross edge; got {rows:?}"
    );
}

/// ih5n: a trait that is not in scope at the site is not a candidate.
#[test]
fn a_trait_that_is_not_in_scope_at_the_site_abstains() {
    let result = resolve(&[
        (
            "src/m.rs",
            "pub struct Typ;\npub trait Tr {\n    fn f() -> u8;\n}\nimpl Tr for Typ {\n    fn f() -> u8 {\n        2\n    }\n}\n",
        ),
        (
            "src/lib.rs",
            "mod m;\npub fn without() -> u8 {\n    use crate::m::Typ;\n    Typ::f()\n}\n",
        ),
    ]);
    assert!(
        calls_from(&result, "without").is_empty(),
        "got {:?}",
        calls(&result)
    );
    assert!(
        reasons_of(&result, "without")
            .iter()
            .any(|reason| reason == "rust_trait_not_provably_in_scope"),
        "got {:?}",
        reasons_of(&result, "without")
    );
}

/// A prelude trait needs no `use`.
#[test]
fn a_prelude_trait_is_in_scope_without_a_use() {
    let result = resolve(&[
        (
            "src/m.rs",
            "pub struct Typ;\nimpl Default for Typ {\n    fn default() -> Typ {\n        Typ\n    }\n}\n",
        ),
        (
            "src/lib.rs",
            "mod m;\npub fn go() {\n    use crate::m::Typ;\n    let _ = Typ::default();\n}\n",
        ),
    ]);
    assert!(
        has_call(&result, "go", "src/m.rs::Typ.default"),
        "got {:?}",
        calls(&result)
    );
}

/// An external trait (`std::str::FromStr`) is in scope where the site imports
/// it by name, and not where it does not.
#[test]
fn an_external_trait_the_site_imports_by_name_is_in_scope() {
    let result = resolve(&[
        (
            "src/m.rs",
            "pub struct Typ;\nimpl std::str::FromStr for Typ {\n    type Err = ();\n    fn from_str(_s: &str) -> Result<Typ, ()> {\n        Ok(Typ)\n    }\n}\n",
        ),
        (
            "src/lib.rs",
            "mod m;\npub fn with() {\n    use crate::m::Typ;\n    use std::str::FromStr;\n    let _ = Typ::from_str(\"x\");\n}\npub fn without() {\n    use crate::m::Typ;\n    let _ = Typ::from_str(\"x\");\n}\n",
        ),
    ]);
    assert!(
        has_call(&result, "with", "src/m.rs::Typ.from_str"),
        "got {:?}",
        calls(&result)
    );
    assert!(
        calls_from(&result, "without").is_empty(),
        "got {:?}",
        calls(&result)
    );
}

/// Found on the corpus (GitPulse): the external trait is imported by the parent
/// module and the site reaches it through `use super::*;`.
#[test]
fn an_external_trait_reached_through_a_parent_glob_is_in_scope() {
    let result = resolve(&[
        (
            "src/m.rs",
            "pub struct Typ;\nimpl std::str::FromStr for Typ {\n    type Err = ();\n    fn from_str(_s: &str) -> Result<Typ, ()> {\n        Ok(Typ)\n    }\n}\n",
        ),
        (
            "src/lib.rs",
            "mod m;\nuse crate::m::Typ;\nuse std::str::FromStr;\nmod tests {\n    use super::*;\n    pub fn t() {\n        let _ = Typ::from_str(\"x\");\n    }\n}\n",
        ),
    ]);
    assert!(
        has_call(&result, "::t", "src/m.rs::Typ.from_str"),
        "got {:?} / {:?}",
        calls(&result),
        reasons_of(&result, "::t")
    );
}

/// Two inherent `f` for one written name (probe ih8: disjoint generic
/// instantiations) in two files are two graph targets, and the written name
/// says nothing about which is meant.
#[test]
fn two_inherent_candidates_abstain() {
    let result = resolve(&[
        ("src/w.rs", "pub struct W<T>(pub T);\n"),
        (
            "src/w8.rs",
            "use crate::w::W;\nimpl W<u8> {\n    pub fn f() -> u8 {\n        1\n    }\n}\n",
        ),
        (
            "src/w16.rs",
            "use crate::w::W;\nimpl W<u16> {\n    pub fn f() -> u8 {\n        2\n    }\n}\n",
        ),
        (
            "src/lib.rs",
            "mod w;\nmod w8;\nmod w16;\nuse w::W;\npub fn go() -> u8 {\n    W::f()\n}\n",
        ),
    ]);
    assert!(
        calls_from(&result, "go").is_empty(),
        "got {:?}",
        calls(&result)
    );
    assert!(
        reasons_of(&result, "go")
            .iter()
            .any(|reason| reason == "rust_two_inherent_candidates"),
        "got {:?}",
        reasons_of(&result, "go")
    );
}

/// Two cfg-gated inherent blocks of one type in ONE file give the method one
/// graph identity; non-cfg generic inherent blocks stay distinct.
#[test]
fn two_inherent_blocks_in_one_file_are_one_target() {
    let result = resolve(&[(
        "src/lib.rs",
        "\
pub struct W;
#[cfg(unix)]
impl W {
    pub fn f() -> u8 {
        1
    }
}
#[cfg(not(unix))]
impl W {
    pub fn f() -> u8 {
        2
    }
}
pub fn go() -> u8 {
    W::f()
}
",
    )]);
    assert!(
        has_call(&result, "go", "src/lib.rs::W.f"),
        "got {:?}",
        calls(&result)
    );
}

fn without_macro_facts(ext: &Extraction) -> Extraction {
    let mut ext = ext.clone();
    if let Some(facts) = ext.rust_scope_facts.as_mut() {
        facts.macros = None;
    }
    ext
}

fn without_method_impls(ext: &Extraction) -> Extraction {
    let mut ext = ext.clone();
    if let Some(facts) = ext.rust_scope_facts.as_mut() {
        facts.method_impls.clear();
    }
    ext
}

/// Partial scope facts (`macros: None` under schema 103) fail closed.
#[test]
fn a_payload_without_macro_facts_abstains() {
    let files = [
        ("src/a.rs", STORE_A),
        ("src/b.rs", STORE_B),
        (
            "src/lib.rs",
            "mod a;\nmod b;\nmod tests {\n    use crate::a::Store;\n    pub fn t() -> u8 {\n        Store::tag()\n    }\n}\n",
        ),
    ];
    let current = extract(&files);
    assert!(has_call(
        &resolve_extractions(&current),
        "t",
        "src/a.rs::Store.tag"
    ));
    let old: Vec<Extraction> = current.iter().map(without_macro_facts).collect();
    let result = resolve_extractions(&old);
    assert!(
        calls_from(&result, "t").is_empty(),
        "got {:?}",
        calls(&result)
    );
    assert!(
        reasons_of(&result, "t")
            .iter()
            .any(|reason| reason == "rust_scope_facts_missing"),
        "got {:?}",
        reasons_of(&result, "t")
    );
}

/// F-R7 fails closed: no scope facts means the payload cannot say a `use` is ungated.
#[test]
fn a_payload_without_the_scope_facts_marker_abstains() {
    let files = [
        ("src/a.rs", STORE_A),
        ("src/b.rs", STORE_B),
        (
            "src/lib.rs",
            "mod a;\nmod b;\nuse crate::a::Store;\npub fn t() -> u8 {\n    Store::tag()\n}\n",
        ),
    ];
    let current = extract(&files);
    assert!(has_call(
        &resolve_extractions(&current),
        "t",
        "src/a.rs::Store.tag"
    ));
    let old: Vec<Extraction> = current.iter().map(as_an_old_payload).collect();
    let result = resolve_extractions(&old);
    assert!(
        calls_from(&result, "t").is_empty(),
        "got {:?}",
        calls(&result)
    );
    assert!(
        reasons_of(&result, "t")
            .iter()
            .any(|reason| reason == "rust_scope_facts_missing"),
        "got {:?}",
        reasons_of(&result, "t")
    );
}

/// F-R6 fails closed: methods with no impl-kind rows cannot be ranked, so the
/// pre-field rule stands (one distinct target binds, more abstain).
#[test]
fn a_payload_without_impl_kinds_keeps_the_older_rule() {
    let files = [
        ("src/a.rs", B4_A),
        ("src/b.rs", B4_B),
        (
            "src/lib.rs",
            "mod a;\nmod b;\npub fn caller() -> u8 {\n    a::Typ::new()\n}\n",
        ),
    ];
    let current = extract(&files);
    assert!(has_call(
        &resolve_extractions(&current),
        "caller",
        "src/a.rs::Typ.new"
    ));
    let old: Vec<Extraction> = current.iter().map(without_method_impls).collect();
    let result = resolve_extractions(&old);
    let into_typ: Vec<_> = calls_from(&result, "caller")
        .into_iter()
        .filter(|to| to.contains("Typ.new"))
        .collect();
    assert!(
        into_typ.is_empty(),
        "two hits and no kinds cannot be ranked: abstain; got {into_typ:?}"
    );

    // The other half of the older rule: one distinct target binds.
    let lone = extract(&[
        ("src/a.rs", B4_A),
        (
            "src/lib.rs",
            "mod a;\npub fn caller() -> u8 {\n    a::Typ::new()\n}\n",
        ),
    ]);
    assert!(has_call(
        &resolve_extractions(&lone),
        "caller",
        "src/a.rs::Typ.new"
    ));
    let lone_old: Vec<Extraction> = lone.iter().map(without_method_impls).collect();
    assert!(
        has_call(
            &resolve_extractions(&lone_old),
            "caller",
            "src/a.rs::Typ.new"
        ),
        "one hit and no kinds binds under the older rule; got {:?}",
        calls(&resolve_extractions(&lone_old))
    );
}

/// N5: a hit with no method row, in a file that has rows, is not a payload
/// from before F-R6. The pre-F-R6 rule (one distinct target binds) is for files
/// with no rows at all; here the trait method's row is missing, so the hit
/// cannot be ranked and the trait that is not in scope must not bind.
#[test]
fn a_hit_the_method_rows_do_not_account_for_abstains() {
    let files = [
        ("src/a.rs", "pub struct Foo;\n"),
        (
            "src/b.rs",
            "use crate::a::Foo;\npub trait Tr {\n    fn make() -> u8;\n    fn other() -> u8;\n}\nimpl Tr for Foo {\n    fn make() -> u8 {\n        2\n    }\n    fn other() -> u8 {\n        3\n    }\n}\n",
        ),
        (
            "src/lib.rs",
            "mod a;\nmod b;\npub fn caller() -> u8 {\n    a::Foo::make()\n}\n",
        ),
    ];
    let current = extract(&files);
    assert!(
        calls_from(&resolve_extractions(&current), "caller").is_empty(),
        "the trait is not in scope at the site; got {:?}",
        calls(&resolve_extractions(&current))
    );
    // The same payload with `make`'s impl row gone and `other`'s kept.
    let missing_row: Vec<Extraction> = current
        .iter()
        .map(|ext| {
            let mut ext = ext.clone();
            if let Some(facts) = ext.rust_scope_facts.as_mut() {
                facts.method_impls.retain(|row| row.method_name != "make");
            }
            ext
        })
        .collect();
    let result = resolve_extractions(&missing_row);
    assert!(
        !has_call(&result, "caller", "src/b.rs::Foo.make"),
        "an unaccounted-for hit abstains rather than binding; got {:?}",
        calls(&result)
    );
    assert!(
        reasons_of(&result, "caller")
            .iter()
            .any(|reason| reason == "rust_impl_owner_not_ranked"),
        "got {:?}",
        reasons_of(&result, "caller")
    );
}

/// N1: two external traits of one name are not one trait. The `impl` names
/// `std::io::Write`; a site that imports `std::fmt::Write` has not put it in
/// scope.
#[test]
fn an_external_trait_in_scope_is_the_one_the_impl_names() {
    let a = "pub struct Sink;\n";
    let imp = |import: &str| {
        format!(
            "use crate::a::Sink;\n{import}\nimpl Write for Sink {{\n    fn flush_all() -> u8 {{\n        1\n    }}\n}}\n"
        )
    };
    let site = |import: &str| {
        format!(
            "mod a;\nmod imp;\n{import}\npub fn caller() -> u8 {{\n    a::Sink::flush_all()\n}}\n"
        )
    };
    let imp_io = imp("use std::io::Write;");
    let same = resolve(&[
        ("src/a.rs", a),
        ("src/imp.rs", imp_io.as_str()),
        ("src/lib.rs", site("use std::io::Write;").as_str()),
    ]);
    assert!(
        has_call(&same, "caller", "src/imp.rs::Sink.flush_all"),
        "the same external trait is in scope; got {:?}",
        calls(&same)
    );
    let other = resolve(&[
        ("src/a.rs", a),
        ("src/imp.rs", imp_io.as_str()),
        ("src/lib.rs", site("use std::fmt::Write;").as_str()),
    ]);
    assert!(
        !has_call(&other, "caller", "src/imp.rs::Sink.flush_all"),
        "`std::fmt::Write` is not the trait the impl names; got {:?}",
        calls(&other)
    );
}

/// N3: a resolver that met payloads from before the scope facts says so, and
/// one that did not says nothing; a rung switched off says that too.
#[test]
fn a_resolver_over_old_payloads_reports_it_and_a_fresh_one_does_not() {
    let files = [
        ("src/a.rs", STORE_A),
        (
            "src/lib.rs",
            "mod a;\nuse a::Store;\npub fn t() -> u8 {\n    Store::tag()\n}\n",
        ),
    ];
    let current = extract(&files);
    let mut fresh = Resolver::new();
    fresh.index_extractions(&current);
    assert_eq!(fresh.degraded_reason(), None);

    let warm: Vec<Extraction> = current.iter().map(as_an_old_payload).collect();
    let mut old = Resolver::new();
    old.index_extractions(&warm);
    let reason = old.degraded_reason().expect("old payloads are reported");
    assert!(
        reason.starts_with("2 Rust file(s) carry payloads from before the Rust scope facts")
            && reason.contains("devmap build --full"),
        "got {reason:?}"
    );

    let mut both = Resolver::new();
    both.disable_rung("rust_type_path");
    both.index_extractions(&warm);
    assert_eq!(
        both.degraded_reason().as_deref(),
        Some("rung `rust_type_path` disabled by `DEVMAP_DISABLE_RUNG`"),
        "a disabled rung indexes no scope facts, so no file is interim, and the reason is the rung's"
    );
}

/// `DEVMAP_DISABLE_RUNG` (read by `Resolver::new`, here set by `disable_rung`
/// so the test owns no process state) switches the rung off, says why, and an
/// unknown name is reported rather than ignored.
#[test]
fn a_disabled_rung_is_off_and_says_so() {
    let files = [
        ("src/a.rs", B4_A),
        ("src/b.rs", B4_B),
        (
            "src/lib.rs",
            "mod a;\nmod b;\nuse crate::a::Typ;\nuse crate::b::Tr;\npub fn caller() -> u8 {\n    Typ::new()\n}\n",
        ),
    ];
    let extractions = extract(&files);
    let mut on = Resolver::new();
    on.index_extractions(&extractions);
    assert!(on.disabled_rungs_reason().is_none());
    let result = on.resolve_all(&extractions).unwrap();
    assert!(has_call(&result, "::caller", "src/a.rs::Typ.new"));

    let mut off = Resolver::new();
    off.disable_rung("rust_type_path");
    off.index_extractions(&extractions);
    let result = off.resolve_all(&extractions).unwrap();
    assert_eq!(
        calls(&result),
        Vec::<(String, String)>::new(),
        "with `rust_type_path` off, `R-inherent` ranking is gone"
    );
    assert_eq!(
        off.disabled_rungs_reason().as_deref(),
        Some("rung `rust_type_path` disabled by `DEVMAP_DISABLE_RUNG`")
    );

    let mut unknown = Resolver::new();
    unknown.disable_rung("no_such_rung");
    assert!(unknown
        .disabled_rungs_reason()
        .unwrap()
        .contains("no such rung"));
}

/// An extraction as a pre-schema-103 store holds it (no `rust_scope_facts`).
fn as_an_old_payload(ext: &Extraction) -> Extraction {
    let mut ext = ext.clone();
    ext.rust_scope_facts = None;
    ext
}

/// Pre-merge review C1. The origin walk read `rust_interim_files` only for the
/// calling file, so a barrel with an old payload, reached from a fresh call
/// site, read every `#[cfg]`-gated `use` in it as ungated: a lone gated named
/// `use` beside a glob bound as if it were the answer (the fresh payload
/// abstains with `rust_cfg_gated_import_beside_glob`).
#[test]
fn an_old_payload_barrel_in_the_origin_walk_abstains() {
    // The named import `use crate::backend::Db;` is resolved through the
    // barrel's re-export (main's flat table, which ignores gates) before the
    // scope walk starts, so the walk enters the barrel through a glob.
    let lib = "mod backend;\nmod memory;\nmod sqlite;\nuse crate::backend::*;\npub fn caller() -> u8 {\n    Db::open()\n}\n";
    let files = [
        (
            "src/memory.rs",
            "pub struct Db;\nimpl Db {\n    pub fn open() -> u8 {\n        1\n    }\n}\n",
        ),
        (
            "src/sqlite.rs",
            "pub struct Db;\nimpl Db {\n    pub fn open() -> u8 {\n        2\n    }\n}\n",
        ),
        (
            "src/backend.rs",
            "pub use crate::memory::*;\n#[cfg(feature = \"sqlite\")]\npub use crate::sqlite::Db;\n",
        ),
        ("src/lib.rs", lib),
    ];
    let current = extract(&files);
    let fresh = resolve_extractions(&current);
    assert!(
        !has_call(&fresh, "caller", "src/sqlite.rs::Db.open"),
        "the fresh payload does not bind the gated arm; got {:?}",
        calls(&fresh)
    );
    let warm: Vec<Extraction> = current
        .iter()
        .map(|ext| {
            if ext.file_path == "src/backend.rs" {
                as_an_old_payload(ext)
            } else {
                ext.clone()
            }
        })
        .collect();
    let result = resolve_extractions(&warm);
    assert!(
        !has_call(&result, "caller", "src/sqlite.rs::Db.open"),
        "an old barrel cannot say its `use` is ungated; got {:?}",
        calls(&result)
    );
}

/// C1, the second half: an `impl` file with an old payload must not simply drop
/// out of the candidates. If it held the inherent `new`, the fresh file's trait
/// `new` would be the only candidate left and would bind where rustc picks the
/// inherent one.
#[test]
fn an_old_payload_impl_file_does_not_hand_the_call_to_a_trait_method() {
    let files = [
        ("src/a.rs", "pub struct Typ;\n"),
        (
            "src/inherent.rs",
            "use crate::a::Typ;\nimpl Typ {\n    pub fn new() -> u8 {\n        1\n    }\n}\n",
        ),
        (
            "src/viatrait.rs",
            "use crate::a::Typ;\npub trait Tr {\n    fn new() -> u8;\n}\nimpl Tr for Typ {\n    fn new() -> u8 {\n        2\n    }\n}\n",
        ),
        (
            "src/lib.rs",
            "mod a;\nmod inherent;\nmod viatrait;\nuse crate::viatrait::Tr;\npub fn caller() -> u8 {\n    a::Typ::new()\n}\n",
        ),
    ];
    let current = extract(&files);
    let fresh = resolve_extractions(&current);
    assert!(
        has_call(&fresh, "caller", "src/inherent.rs::Typ.new"),
        "the inherent `new` outranks the trait's; got {:?}",
        calls(&fresh)
    );
    let warm: Vec<Extraction> = current
        .iter()
        .map(|ext| {
            if ext.file_path == "src/inherent.rs" {
                as_an_old_payload(ext)
            } else {
                ext.clone()
            }
        })
        .collect();
    let result = resolve_extractions(&warm);
    assert!(
        !has_call(&result, "caller", "src/viatrait.rs::Typ.new"),
        "the trait's `new` is not the answer rustc gives; got {:?}",
        calls(&result)
    );
}

/// Pre-merge review C2. `self.m()` read the enclosing type's name at the file
/// module's scope. Here the file module imports `other::Store`, while the
/// caller sits in `mod a`, which declares its own `Store`: `self` is `a::Store`
/// and `other.rs`'s `Store` is a different type.
#[test]
fn self_in_an_inline_module_reads_the_type_in_the_callers_scope() {
    let result = resolve(&[
        (
            "src/other.rs",
            "pub struct Store;\nimpl Store {\n    pub fn helper(&self) {}\n}\n",
        ),
        (
            "src/ext.rs",
            "impl crate::a::Store {\n    pub fn helper(&self) {}\n}\n",
        ),
        (
            "src/lib.rs",
            "mod ext;\nmod other;\nuse crate::other::Store;\npub mod a {\n    pub struct Store;\n    impl Store {\n        pub fn go(&self) {\n            self.helper()\n        }\n    }\n}\n",
        ),
    ]);
    assert!(
        !has_call(&result, "Store.go", "src/other.rs::Store.helper"),
        "`self` is the module's own Store, not other::Store; got {:?}",
        calls(&result)
    );
}

/// Pre-merge review C3 (rustc probes us7 and us10). A glob in a fn body is the
/// innermost scope that names `Store`, so it outranks the module's named `use`
/// (us7) and the module's glob (us10). `g` has no block glob.
#[test]
fn a_fn_body_glob_shadows_the_modules_use_of_the_name_it_names() {
    let result = resolve(&[
        ("src/a.rs", STORE_A),
        ("src/b.rs", STORE_B),
        (
            "src/lib.rs",
            "mod a;\nmod b;\nuse a::Store;\nfn f() -> u8 {\n    use b::*;\n    Store::tag()\n}\nfn g() -> u8 {\n    Store::tag()\n}\n",
        ),
    ]);
    assert!(
        has_call(&result, "::f", "src/b.rs::Store.tag"),
        "us7: the block glob names b::Store; got {:?}",
        calls(&result)
    );
    assert!(
        !has_call(&result, "::f", "src/a.rs::Store.tag"),
        "us7: not the module's a::Store; got {:?}",
        calls(&result)
    );
    assert!(
        has_call(&result, "::g", "src/a.rs::Store.tag"),
        "us7: `g` has no block glob; got {:?}",
        calls(&result)
    );
    let both_globs = resolve(&[
        ("src/a.rs", STORE_A),
        ("src/b.rs", STORE_B),
        (
            "src/lib.rs",
            "mod a;\nmod b;\nuse a::*;\nfn f() -> u8 {\n    use b::*;\n    Store::tag()\n}\n",
        ),
    ]);
    assert!(
        has_call(&both_globs, "::f", "src/b.rs::Store.tag")
            && !has_call(&both_globs, "::f", "src/a.rs::Store.tag"),
        "us10: the block glob outranks the module glob; got {:?}",
        calls(&both_globs)
    );
}

/// us9: a block glob that does not name the type hides nothing; the lookup goes
/// outward to the module's `use`.
#[test]
fn a_fn_body_glob_that_does_not_name_the_type_hides_nothing() {
    let result = resolve(&[
        ("src/a.rs", STORE_A),
        ("src/c.rs", "pub struct Other;\n"),
        (
            "src/lib.rs",
            "mod a;\nmod c;\nuse a::Store;\nfn f() -> u8 {\n    use c::*;\n    Store::tag()\n}\n",
        ),
    ]);
    assert!(
        has_call(&result, "::f", "src/a.rs::Store.tag"),
        "us9: got {:?}",
        calls(&result)
    );
}

/// us8: a glob in a nested block covers only that block's byte span (`scope_at`):
/// `before = Store::tag()` reads outer `a::Store`, while the nested `{ use b::*; Store::tag() }`
/// reads `b::Store` (matching `rustc` `us8`). The same holds for a nested block's named `use`.
#[test]
fn a_nested_block_glob_or_use_scopes_only_its_block() {
    let glob = resolve(&[
        ("src/a.rs", STORE_A),
        ("src/b.rs", STORE_B),
        (
            "src/lib.rs",
            "mod a;\nmod b;\nuse a::Store;\nfn f() -> u8 {\n    let before = Store::tag();\n    {\n        use b::*;\n        Store::tag() + before\n    }\n}\n",
        ),
    ]);
    assert!(
        has_call(&glob, "::f", "src/a.rs::Store.tag"),
        "us8 outer call: {:?}",
        calls(&glob)
    );
    assert!(
        has_call(&glob, "::f", "src/b.rs::Store.tag"),
        "us8 block-glob call: {:?}",
        calls(&glob)
    );
    let named = resolve(&[
        ("src/a.rs", STORE_A),
        ("src/b.rs", STORE_B),
        (
            "src/lib.rs",
            "mod a;\nmod b;\nfn f() -> u8 {\n    use a::Store;\n    {\n        use b::Store;\n        Store::tag()\n    }\n}\n",
        ),
    ]);
    assert!(
        !has_call(&named, "::f", "src/a.rs::Store.tag"),
        "the site is inside the block that imports b::Store; got {:?}",
        calls(&named)
    );
}

// Two cards' tests, kept ignored until their rule is decided. Each fails on
// this head and states the answer rustc gives.

/// Card: the flat `import_bindings` table (rung 2a for bare calls, `candidates.rs`,
/// `imports.rs`, `receiver_types.rs`, `references.rs` and others) is last-wins
/// per file, so a bare `helper()` in two inline modules that import different
/// `helper`s binds both to the last one (B1's class, for a plain fn). rustc:
/// `x` calls `a::helper`, `y` calls `b::helper` (probe us1's shape).
#[test]
#[ignore = "card: flat import_bindings is last-wins per file; bare calls keep main's B1-class answer"]
fn a_bare_call_reads_its_own_modules_use() {
    let result = resolve(&[
        ("src/a.rs", "pub fn helper() -> u8 {\n    1\n}\n"),
        ("src/b.rs", "pub fn helper() -> u8 {\n    2\n}\n"),
        (
            "src/lib.rs",
            "mod a;\nmod b;\npub mod one {\n    use crate::a::helper;\n    pub fn x() -> u8 {\n        helper()\n    }\n}\npub mod two {\n    use crate::b::helper;\n    pub fn y() -> u8 {\n        helper()\n    }\n}\n",
        ),
    ]);
    assert!(
        has_call(&result, "::x", "src/a.rs::helper"),
        "got {:?}",
        calls(&result)
    );
    assert!(
        has_call(&result, "::y", "src/b.rs::helper"),
        "got {:?}",
        calls(&result)
    );
    assert!(
        !has_call(&result, "::x", "src/b.rs::helper"),
        "`one` imports a::helper, not b's; got {:?}",
        calls(&result)
    );
}

/// Card: a lone `#[cfg]`-gated named `use` beside a glob is a rule abstention
/// (§13 R-cfg 6): in-repo gated against an external glob. Two GitPulse sites
/// are its fixtures: `src-tauri/framework/wry/src/wkwebview/mod.rs`
/// (`WryWebViewParent::new(mtm)`) and `src-tauri/src/hooks/notify_adv_tests.rs`
/// (`#[cfg(unix)] use crate::alerts::bridge::Reason;` beside `use super::*;`,
/// then `Reason::from_token(token)`). Main binds both at 1.0; they are probably
/// true in the one build that compiles the file, which is unproven.
#[test]
#[ignore = "card: rule abstention (R-cfg 6), main's edge unproven; fixtures are two GitPulse sites"]
fn a_lone_gated_use_beside_a_glob_that_names_nothing_indexed_binds() {
    let result = resolve(&[
        (
            "src/bridge.rs",
            "pub struct Reason;\nimpl Reason {\n    pub fn from_token(_t: &str) -> Option<Reason> {\n        None\n    }\n}\n",
        ),
        (
            "src/lib.rs",
            "mod bridge;\nmod hooks {\n    pub fn helper() {}\n}\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[cfg(unix)]\n    use crate::bridge::Reason;\n    pub fn t() -> bool {\n        Reason::from_token(\"x\").is_none()\n    }\n}\n",
        ),
    ]);
    assert!(
        has_call(&result, "::t", "src/bridge.rs::Reason.from_token"),
        "got {:?} / {:?}",
        calls(&result),
        reasons_of(&result, "::t")
    );
}
