//! A Rust call written as a module path names the module the path names.
//!
//! `crate::resolver::Resolver::resolve_all()` in `ledger/bindings.rs` is a
//! caller of `Resolver::resolve_all`. The receiver arrives as the path
//! `crate::resolver::Resolver`, not as an import binding and not as a bare
//! type, so the ladder classified it `module_path` and the callee kept no
//! inbound edge. The same hole drops `crate::work::helper()`, a file-level
//! `super::helper()` whose parent module declares `helper`, and a sibling
//! crate spelled by its `use` name.
//!
//! The rung binds only a path the module system can place on exactly one
//! indexed file. A popped prefix, a `mod.rs`/`name.rs` pair, a crate name two
//! directories claim, and a path that is also a child module all abstain.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::model::ResolutionResult;
use devmap_resolve::Resolver;

fn resolve(files: &[(&str, &str)]) -> (Vec<Extraction>, ResolutionResult) {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    (extractions, resolution)
}

fn call_edges<'a>(
    result: &'a ResolutionResult,
    callee_suffix: &str,
) -> Vec<&'a devmap_resolve::model::ResolvedEdge> {
    result
        .edges
        .iter()
        .filter(|edge| {
            edge.edge_kind == EdgeKind::Calls && edge.target_symbol.ends_with(callee_suffix)
        })
        .collect()
}

fn classes_of(result: &ResolutionResult, name: &str) -> Vec<String> {
    let mut found: Vec<String> = result
        .unresolved
        .iter()
        .filter(|row| row.callee_name == name)
        .map(|row| row.class.label().to_string())
        .collect();
    found.sort();
    found.dedup();
    found
}

const BINDINGS: &str = "\
pub fn bind() {
    crate::resolver::Resolver::resolve_all();
}
";

const RESOLVER: &str = "\
pub struct Resolver;

impl Resolver {
    pub fn resolve_all() {}
}
";

#[test]
fn a_full_crate_path_to_an_associated_function_is_a_caller() {
    let (_, result) = resolve(&[
        (
            "crates/thing/src/lib.rs",
            "pub mod ledger;\npub mod resolver;\n",
        ),
        ("crates/thing/src/ledger/mod.rs", "pub mod bindings;\n"),
        ("crates/thing/src/ledger/bindings.rs", BINDINGS),
        ("crates/thing/src/resolver.rs", RESOLVER),
    ]);

    let edges = call_edges(&result, "resolve_all");
    assert_eq!(
        edges.len(),
        1,
        "bindings.rs calls Resolver::resolve_all by its crate path; got {edges:?}"
    );
    let edge = edges[0];
    assert_eq!(edge.source_file, "crates/thing/src/ledger/bindings.rs");
    assert_eq!(edge.target_file, "crates/thing/src/resolver.rs");
    assert!(
        classes_of(&result, "resolve_all").is_empty(),
        "a path that resolved is not also an unresolved module path: {:?}",
        classes_of(&result, "resolve_all")
    );
    assert_eq!(
        format!("{:?}", edge.evidence.expect("resolver evidence").kind),
        "ReceiverType",
        "the path's last segment is the type that declares the method"
    );
}

#[test]
fn a_full_crate_path_to_a_free_function_names_that_module() {
    let (_, result) = resolve(&[
        (
            "crates/thing/src/lib.rs",
            "pub mod ledger;\npub mod work;\n",
        ),
        (
            "crates/thing/src/ledger/bindings.rs",
            "pub fn bind() {\n    crate::work::helper();\n}\n",
        ),
        ("crates/thing/src/work.rs", "pub fn helper() {}\n"),
        ("src/work.rs", "pub fn helper() {}\n"),
    ]);

    let edges = call_edges(&result, "::helper");
    assert_eq!(
        edges.len(),
        1,
        "`crate::` is the workspace member's own crate, not a same-named file \
         at the repository root; got {edges:?}"
    );
    assert_eq!(edges[0].source_file, "crates/thing/src/ledger/bindings.rs");
    assert_eq!(edges[0].target_file, "crates/thing/src/work.rs");
}

#[test]
fn a_file_level_super_call_names_the_parent_module() {
    let (_, result) = resolve(&[
        ("src/deep/mod.rs", "pub fn helper() {}\n"),
        (
            "src/deep/leaf.rs",
            "pub fn helper() {}\n\npub fn run() {\n    super::helper();\n}\n",
        ),
    ]);

    let edges = call_edges(&result, "::helper");
    assert_eq!(
        edges.len(),
        1,
        "file-level `super::helper()` names the parent module's helper, not \
         this file's; got {edges:?}"
    );
    assert_eq!(edges[0].source_file, "src/deep/leaf.rs");
    assert_eq!(edges[0].target_file, "src/deep/mod.rs");
}

#[test]
fn an_inline_super_path_to_a_type_names_this_file() {
    let (_, result) = resolve(&[(
        "crates/thing/src/work.rs",
        "pub struct Thing;\nimpl Thing {\n    pub fn build() -> Self { Self }\n}\n\n\
         #[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        \
         super::Thing::build();\n    }\n}\n",
    )]);

    let edges = call_edges(&result, "build");
    assert_eq!(
        edges.len(),
        1,
        "`super::Thing::build()` inside `mod tests` spends one `super` on the \
         inline module and names this file's `Thing`; got {edges:?}"
    );
    assert_eq!(edges[0].target_file, "crates/thing/src/work.rs");
    assert_eq!(edges[0].source_file, "crates/thing/src/work.rs");
}

#[test]
fn a_sibling_crate_path_names_that_crates_root() {
    let (_, result) = resolve(&[
        (
            "crates/thing/src/ledger/bindings.rs",
            "pub fn bind() {\n    other_crate::Resolver::resolve_all();\n}\n",
        ),
        (
            "crates/other-crate/src/lib.rs",
            "pub struct Resolver;\nimpl Resolver {\n    pub fn resolve_all() {}\n}\n",
        ),
        (
            "crates/decoy/src/lib.rs",
            "pub struct Resolver;\nimpl Resolver {\n    pub fn resolve_all() {}\n}\n",
        ),
    ]);

    let edges = call_edges(&result, "resolve_all");
    assert_eq!(edges.len(), 1, "got {edges:?}");
    assert_eq!(edges[0].target_file, "crates/other-crate/src/lib.rs");
    assert_eq!(edges[0].source_file, "crates/thing/src/ledger/bindings.rs");
}

#[test]
fn a_child_module_path_from_the_crate_root_names_that_child() {
    let (_, result) = resolve(&[
        (
            "src/lib.rs",
            "pub mod work;\n\npub fn run() {\n    work::helper();\n}\n",
        ),
        ("src/work.rs", "pub fn helper() {}\n"),
        ("src/work/helper.rs", "pub fn helper() {}\n"),
    ]);

    let edges = call_edges(&result, "::helper");
    assert_eq!(
        edges.len(),
        1,
        "`work::helper()` in the crate root names `work.rs`, not a function \
         nested under that module; got {edges:?}"
    );
    assert_eq!(edges[0].target_file, "src/work.rs");
}

#[test]
fn a_nested_file_does_not_treat_a_sibling_as_its_child() {
    let (_, result) = resolve(&[
        ("src/lib.rs", "pub mod ledger;\n"),
        (
            "src/ledger/mod.rs",
            "pub mod bindings;\npub fn helper() {}\n",
        ),
        (
            "src/ledger/bindings.rs",
            "pub fn bind() {\n    helper::run();\n}\n",
        ),
        ("src/ledger/helper.rs", "pub fn run() {}\n"),
    ]);

    assert!(
        call_edges(&result, "::run").is_empty(),
        "`helper::run()` in `bindings.rs` is not the sibling `ledger/helper.rs`; \
         that path would be `super::helper`. got {:?}",
        call_edges(&result, "::run")
    );
}

#[test]
fn a_missing_crate_path_stays_a_module_path() {
    let (_, result) = resolve(&[(
        "crates/thing/src/ledger/bindings.rs",
        "pub fn bind() {\n    crate::missing::helper();\n}\n",
    )]);

    assert!(call_edges(&result, "::helper").is_empty());
    assert_eq!(
        classes_of(&result, "helper"),
        vec!["module_path".to_string()]
    );
}

#[test]
fn a_std_path_stays_external() {
    let (_, result) = resolve(&[(
        "crates/thing/src/ledger/bindings.rs",
        "pub fn bind(body: &str) {\n    std::fs::write(\"out.txt\", body);\n}\n",
    )]);

    assert!(call_edges(&result, "write").is_empty());
    assert_eq!(classes_of(&result, "write"), vec!["external".to_string()]);
}

#[test]
fn a_local_that_shares_a_crate_name_is_not_a_path() {
    // `Holder::take` gives `take` a namesake the local could own; without
    // one the member is `no_namesake` whatever the receiver is.
    let (_, result) = resolve(&[
        (
            "crates/thing/src/work.rs",
            "use serde_json::Value;\n\npub fn go() {\n    let serde_json = build();\n    \
             serde_json.take();\n}\n",
        ),
        (
            "crates/thing/src/holder.rs",
            "pub struct Holder;\nimpl Holder {\n    pub fn take(&self) {}\n}\n",
        ),
    ]);

    assert_eq!(
        classes_of(&result, "take"),
        vec!["uninferred_receiver".to_string()]
    );
}

#[test]
fn both_module_file_shapes_abstain() {
    let (_, result) = resolve(&[
        (
            "src/lib.rs",
            "pub fn run() {\n    crate::work::helper();\n}\n",
        ),
        ("src/work.rs", "pub fn helper() {}\n"),
        ("src/work/mod.rs", "pub fn helper() {}\n"),
    ]);

    assert!(
        call_edges(&result, "::helper").is_empty(),
        "a path that is both `work.rs` and `work/mod.rs` has no single target; \
         got {:?}",
        call_edges(&result, "::helper")
    );
    assert_eq!(
        classes_of(&result, "helper"),
        vec!["module_path".to_string()]
    );
}

#[test]
fn two_crates_with_one_name_abstain() {
    let (_, result) = resolve(&[
        (
            "crates/thing/src/ledger/bindings.rs",
            "pub fn bind() {\n    shared::Resolver::resolve_all();\n}\n",
        ),
        (
            "crates/a/shared/src/lib.rs",
            "pub struct Resolver;\nimpl Resolver {\n    pub fn resolve_all() {}\n}\n",
        ),
        (
            "vendor/shared/src/lib.rs",
            "pub struct Resolver;\nimpl Resolver {\n    pub fn resolve_all() {}\n}\n",
        ),
    ]);

    assert!(
        call_edges(&result, "resolve_all").is_empty(),
        "two indexed crates named `shared` are not a path to either; got {:?}",
        call_edges(&result, "resolve_all")
    );
}

#[test]
fn a_declared_child_module_wins_over_a_crate_of_the_same_name() {
    let (_, result) = resolve(&[
        (
            "src/lib.rs",
            "pub mod shared;\n\npub fn run() {\n    shared::helper();\n}\n",
        ),
        ("src/shared.rs", "pub fn helper() {}\n"),
        ("vendor/shared/src/lib.rs", "pub fn helper() {}\n"),
    ]);

    let edges = call_edges(&result, "::helper");
    assert_eq!(
        edges.len(),
        1,
        "`mod shared` puts the child module in scope ahead of the extern crate; \
         got {edges:?}"
    );
    assert_eq!(edges[0].target_file, "src/shared.rs");
}

#[test]
fn an_undeclared_child_file_and_a_crate_of_the_same_name_abstain() {
    let (_, result) = resolve(&[
        ("src/lib.rs", "pub fn run() {\n    shared::helper();\n}\n"),
        ("src/shared.rs", "pub fn helper() {}\n"),
        ("vendor/shared/src/lib.rs", "pub fn helper() {}\n"),
    ]);

    assert!(
        call_edges(&result, "::helper").is_empty(),
        "without `mod shared`, the child file and the crate are both plausible \
         and neither may be chosen; got {:?}",
        call_edges(&result, "::helper")
    );
}

#[test]
fn a_file_level_super_type_path_does_not_name_this_file() {
    let (_, result) = resolve(&[(
        "src/deep/leaf.rs",
        "pub struct Thing;\nimpl Thing {\n    pub fn build() {}\n}\n\n\
         pub fn run() {\n    super::Thing::build();\n}\n",
    )]);

    assert!(
        call_edges(&result, "build").is_empty(),
        "file-level `super::Thing` is the parent module's `Thing`, not this \
         file's; got {:?}",
        call_edges(&result, "build")
    );
}

#[test]
fn repeated_inherent_impls_are_one_caller_not_a_fanout() {
    let (_, result) = resolve(&[
        (
            "src/ledger/bindings.rs",
            "pub fn bind() {\n    crate::resolver::Resolver::resolve_all();\n}\n",
        ),
        (
            "src/resolver.rs",
            "pub struct Resolver;\nimpl Resolver {\n    pub fn resolve_all() {}\n}\n\
             impl Resolver {\n    pub fn resolve_all() {}\n}\n",
        ),
    ]);

    let edges = call_edges(&result, "resolve_all");
    assert_eq!(
        edges.len(),
        1,
        "two impls of one method share one graph identity, so the path is one \
         caller of that identity and not a fan-out; got {edges:?}"
    );
    assert_eq!(edges[0].target_file, "src/resolver.rs");
    assert_eq!(
        edges[0].target_symbol,
        "src/resolver.rs::Resolver.resolve_all"
    );
}

#[test]
fn a_hostile_path_does_not_bind_and_does_not_panic() {
    let huge = format!("crate::{}", "seg::".repeat(10_000));
    let source = format!("pub fn bind() {{\n    {huge}helper();\n}}\n");
    let (_, result) = resolve(&[
        ("src/lib.rs", &source),
        ("src/seg.rs", "pub fn helper() {}\n"),
    ]);

    assert!(
        call_edges(&result, "::helper").is_empty(),
        "a path longer than the indexed tree is not a prefix of a real module"
    );
    let classes = classes_of(&result, "helper");
    assert!(
        classes.iter().all(|class| class == "module_path"),
        "when the call is extracted it stays a module path, never a caller; \
         got {classes:?}"
    );
}

#[test]
fn another_language_with_the_same_name_is_not_the_rust_target() {
    let (_, result) = resolve(&[
        (
            "src/lib.rs",
            "pub fn run() {\n    crate::work::helper();\n}\n",
        ),
        ("src/work.rs", "pub fn helper() {}\n"),
        (
            "pkg/work.cpp",
            "void helper() {}\nnamespace work { void helper() {} }\n",
        ),
    ]);

    let edges = call_edges(&result, "::helper");
    assert_eq!(edges.len(), 1, "got {edges:?}");
    assert_eq!(edges[0].target_file, "src/work.rs");

    let (_, cpp) = resolve(&[
        ("pkg/call.cpp", "void run() { work::helper(); }\n"),
        ("src/work.rs", "pub fn helper() {}\n"),
    ]);
    assert!(
        call_edges(&cpp, "helper").is_empty(),
        "a C++ `work::helper()` is not the Rust function of that name; got {:?}",
        call_edges(&cpp, "helper")
    );
}

#[test]
fn python_and_go_qualified_calls_still_follow_their_imports() {
    let (_, python) = resolve(&[
        (
            "app.py",
            "import helpers\n\ndef run():\n    return helpers.do()\n",
        ),
        ("helpers.py", "def do():\n    return 1\n"),
    ]);
    let py: Vec<_> = python
        .edges
        .iter()
        .filter(|edge| edge.edge_kind == EdgeKind::Calls)
        .map(|edge| {
            format!(
                "{}::{}->{}",
                edge.source_file,
                edge.source_symbol.rsplit("::").next().unwrap_or(""),
                edge.target_symbol
            )
        })
        .collect();
    assert!(
        py.iter().any(|row| row.contains("helpers.py")),
        "python `helpers.do()` still resolves through its import; got {py:?}"
    );

    let (_, go) = resolve(&[
        (
            "app/main.go",
            "package main\nimport \"example.com/m/internal/svc\"\nfunc main() { svc.Do() }\n",
        ),
        ("internal/svc/s.go", "package svc\nfunc Do() {}\n"),
    ]);
    assert!(
        go.edges.iter().any(|edge| {
            edge.edge_kind == EdgeKind::Calls && edge.target_symbol.ends_with("::Do")
        }),
        "a Go package-qualified call still resolves into the imported package"
    );
}

// A path whose root is a crate name or a `use`-imported module, with no `::`
// left in the receiver once the callee is split off. `dc_grep::build_index()`
// reduces to the receiver `dc_grep`, and the rung above fired only for a
// receiver that still contained `::` — so every call into a sibling crate's
// root, and every `module::f()` through `use other_crate::module`, was filed
// as an uninferred receiver with the crate name as its "value".

const GLOB_LIB: &str = "\
pub fn matches(pattern: &str, name: &str) -> bool {
    pattern == name
}
";

#[test]
fn a_lib_calls_a_sibling_crate_root_function_by_crate_name() {
    let (_, result) = resolve(&[
        (
            "rust/dc-verify/src/lib.rs",
            "pub fn classify_scope(p: &str, c: &str) -> bool {\n    \
             dc_glob::matches(p, c)\n}\n",
        ),
        ("rust/dc-glob/src/lib.rs", GLOB_LIB),
        ("rust/other/src/lib.rs", GLOB_LIB),
    ]);

    let edges = call_edges(&result, "::matches");
    assert_eq!(
        edges.len(),
        1,
        "`dc_glob::matches` names the crate `dc-glob`'s root; got {edges:?}"
    );
    assert_eq!(edges[0].source_file, "rust/dc-verify/src/lib.rs");
    assert_eq!(edges[0].target_file, "rust/dc-glob/src/lib.rs");
    assert!(
        classes_of(&result, "matches").is_empty(),
        "a bound call is not also an uninferred receiver: {:?}",
        classes_of(&result, "matches")
    );
}

#[test]
fn a_bin_calls_its_own_lib_by_crate_name_through_a_reexport() {
    let (_, result) = resolve(&[
        (
            "rust/dc-grep/src/bin/dcgrep.rs",
            "use dc_grep::IndexRequest;\n\nfn index(r: &IndexRequest) {\n    \
             dc_grep::build_index(r);\n}\n",
        ),
        (
            "rust/dc-grep/src/lib.rs",
            "mod index;\npub use index::{IndexRequest, build_index};\n",
        ),
        (
            "rust/dc-grep/src/index.rs",
            "pub struct IndexRequest;\npub fn build_index(r: &IndexRequest) {}\n",
        ),
        ("rust/elsewhere/src/index.rs", "pub fn build_index() {}\n"),
    ]);

    let edges = call_edges(&result, "::build_index");
    assert_eq!(
        edges.len(),
        1,
        "the bin's `dc_grep::build_index` reaches the declaration its crate root \
         re-exports; got {edges:?}"
    );
    assert_eq!(edges[0].source_file, "rust/dc-grep/src/bin/dcgrep.rs");
    assert_eq!(edges[0].target_file, "rust/dc-grep/src/index.rs");
}

#[test]
fn a_lib_calls_through_a_use_imported_sibling_crate_module() {
    let (_, result) = resolve(&[
        (
            "rust/devmap-cli/src/session.rs",
            "use devmap_serve::session_log;\n\nfn build_report(db: &str) {\n    \
             let live = session_log::read_live(db);\n}\n",
        ),
        ("rust/devmap-serve/src/lib.rs", "pub mod session_log;\n"),
        (
            "rust/devmap-serve/src/session_log.rs",
            "pub fn read_live(db: &str) {}\n",
        ),
        (
            "rust/devmap-cli/src/session_log.rs",
            "pub fn read_live(db: &str) {}\n",
        ),
    ]);

    let edges = call_edges(&result, "::read_live");
    assert_eq!(
        edges.len(),
        1,
        "`use devmap_serve::session_log; session_log::read_live()` names the \
         sibling crate's module, not a same-named file in this crate; got {edges:?}"
    );
    assert_eq!(edges[0].source_file, "rust/devmap-cli/src/session.rs");
    assert_eq!(edges[0].target_file, "rust/devmap-serve/src/session_log.rs");
}

#[test]
fn a_module_imported_from_super_is_not_the_parent_file() {
    let (_, result) = resolve(&[
        (
            "rust/store/src/workbench/mod.rs",
            "mod automation;\nmod enhancements;\n\nfn mutate() {}\n",
        ),
        (
            "rust/store/src/workbench/automation.rs",
            "use super::{enhancements};\n\npub fn prepare() {\n    enhancements::mutate();\n}\n",
        ),
        (
            "rust/store/src/workbench/enhancements.rs",
            "pub fn mutate() {}\n",
        ),
    ]);

    let edges = call_edges(&result, "::mutate");
    assert_eq!(
        edges.len(),
        1,
        "`use super::{{enhancements}}` binds the module, so `enhancements::mutate` \
         is not the parent's own `mutate`; got {edges:?}"
    );
    assert_eq!(
        edges[0].target_file,
        "rust/store/src/workbench/enhancements.rs"
    );
}

#[test]
fn a_local_named_like_a_crate_is_still_a_value() {
    let (_, result) = resolve(&[
        (
            "rust/app/src/lib.rs",
            "pub fn run() {\n    let dc_glob = make();\n    dc_glob.matches(\"a\", \"b\");\n}\n",
        ),
        ("rust/dc-glob/src/lib.rs", GLOB_LIB),
    ]);

    assert!(
        call_edges(&result, "::matches").is_empty(),
        "a local `dc_glob` is a value, not the crate; got {:?}",
        call_edges(&result, "::matches")
    );
}

#[test]
fn a_type_the_crate_root_reexports_names_its_declaring_file() {
    let (_, result) = resolve(&[
        (
            "rust/app/src/lib.rs",
            "pub fn run() {\n    other_crate::Resolver::resolve_all();\n}\n",
        ),
        (
            "rust/other-crate/src/lib.rs",
            "mod resolver;\npub use resolver::Resolver;\n",
        ),
        (
            "rust/other-crate/src/resolver.rs",
            "pub struct Resolver;\nimpl Resolver {\n    pub fn resolve_all() {}\n}\n",
        ),
        (
            "rust/decoy/src/resolver.rs",
            "pub struct Resolver;\nimpl Resolver {\n    pub fn resolve_all() {}\n}\n",
        ),
    ]);

    let edges = call_edges(&result, "resolve_all");
    assert_eq!(edges.len(), 1, "got {edges:?}");
    assert_eq!(edges[0].target_file, "rust/other-crate/src/resolver.rs");
}

#[test]
fn a_crate_name_is_its_library_when_it_also_has_a_main() {
    let (_, result) = resolve(&[
        (
            "rust/app/src/lib.rs",
            "pub fn run() {\n    dc_glob::matches(\"a\", \"b\");\n}\n",
        ),
        ("rust/dc-glob/src/lib.rs", GLOB_LIB),
        ("rust/dc-glob/src/main.rs", "fn main() {}\n"),
    ]);

    let edges = call_edges(&result, "::matches");
    assert_eq!(
        edges.len(),
        1,
        "a binary is not addressable by crate name, so lib.rs + main.rs is one \
         target; got {edges:?}"
    );
    assert_eq!(edges[0].target_file, "rust/dc-glob/src/lib.rs");
}

#[test]
fn an_import_alias_shadows_a_crate_of_the_same_name() {
    let (_, result) = resolve(&[
        (
            "rust/app/src/lib.rs",
            "use crate::shim as dc_glob;\n\npub fn run() {\n    dc_glob::matches(\"a\", \"b\");\n}\n",
        ),
        ("rust/app/src/shim.rs", GLOB_LIB),
        ("rust/dc-glob/src/lib.rs", GLOB_LIB),
    ]);

    let edges = call_edges(&result, "::matches");
    assert!(
        edges
            .iter()
            .all(|edge| edge.target_file != "rust/dc-glob/src/lib.rs"),
        "`use crate::shim as dc_glob` makes `dc_glob` the alias, not the crate; \
         got {edges:?}"
    );
}

#[test]
fn a_bare_crate_root_two_directories_claim_abstains() {
    let (_, result) = resolve(&[
        (
            "rust/app/src/lib.rs",
            "pub fn run() {\n    shared::matches(\"a\", \"b\");\n}\n",
        ),
        ("crates/shared/src/lib.rs", GLOB_LIB),
        ("vendor/shared/src/lib.rs", GLOB_LIB),
    ]);

    assert!(
        call_edges(&result, "::matches").is_empty(),
        "two crates named `shared` are not a path to either; got {:?}",
        call_edges(&result, "::matches")
    );
}

fn ref_edges<'a>(
    result: &'a ResolutionResult,
    target_suffix: &str,
) -> Vec<&'a devmap_resolve::model::ResolvedEdge> {
    result
        .edges
        .iter()
        .filter(|edge| {
            matches!(edge.edge_kind, EdgeKind::References | EdgeKind::Implements)
                && edge.target_symbol.ends_with(target_suffix)
        })
        .collect()
}

fn is_module_path_resolution(edge: &devmap_resolve::model::ResolvedEdge) -> bool {
    edge.evidence.as_ref().is_some_and(|ev| {
        matches!(
            format!("{:?}", ev.kind).as_str(),
            "ImportScoped" | "SameFile"
        )
    })
}

#[test]
fn a_crate_path_enum_reference_resolves_to_the_enum() {
    let (_, result) = resolve(&[
        (
            "crates/thing/src/lib.rs",
            "pub mod engine;\npub mod query_match;\n",
        ),
        (
            "crates/thing/src/query_match.rs",
            "pub enum StartQuery {\n    Qualified { name: u32 },\n    Path,\n}\n",
        ),
        (
            "crates/thing/src/engine.rs",
            "pub fn check(q: crate::query_match::StartQuery) -> bool {\n    \
             matches!(q, crate::query_match::StartQuery::Qualified { .. })\n}\n",
        ),
        (
            "src/query_match.rs",
            "pub enum StartQuery {\n    Qualified { name: u32 },\n}\n",
        ),
    ]);

    let edges = ref_edges(&result, "::StartQuery");
    assert!(
        !edges.is_empty(),
        "`crate::query_match::StartQuery` should resolve to the enum; got {edges:?}"
    );
    assert!(
        edges.iter().all(|edge| {
            edge.source_file == "crates/thing/src/engine.rs"
                && edge.target_file == "crates/thing/src/query_match.rs"
                && is_module_path_resolution(edge)
        }),
        "all `StartQuery` edges should target the workspace crate's enum via module path; got {edges:?}"
    );
    assert!(
        !classes_of(&result, "StartQuery").contains(&"module_path".to_string()),
        "resolved enum references should not stay unresolved as module_path: {:?}",
        classes_of(&result, "StartQuery")
    );
}

#[test]
fn a_crate_path_trait_reference_resolves_to_the_trait() {
    let (_, result) = resolve(&[
        (
            "crates/thing/src/lib.rs",
            "pub mod engine;\npub mod runner;\n",
        ),
        (
            "crates/thing/src/runner.rs",
            "pub trait Runner {\n    fn run(&self);\n}\n",
        ),
        (
            "crates/thing/src/engine.rs",
            "pub fn invoke(r: &dyn crate::runner::Runner) {\n    r.run();\n}\n",
        ),
        (
            "src/runner.rs",
            "pub trait Runner {\n    fn run(&self);\n}\n",
        ),
    ]);

    let edges = ref_edges(&result, "::Runner");
    assert!(
        !edges.is_empty(),
        "`crate::runner::Runner` should resolve to the trait; got {edges:?}"
    );
    assert!(
        edges.iter().all(|edge| {
            edge.source_file == "crates/thing/src/engine.rs"
                && edge.target_file == "crates/thing/src/runner.rs"
                && is_module_path_resolution(edge)
        }),
        "all `Runner` edges should target `runner.rs` via module path; got {edges:?}"
    );
    assert!(
        !classes_of(&result, "Runner").contains(&"module_path".to_string()),
        "resolved trait references should not stay unresolved as module_path: {:?}",
        classes_of(&result, "Runner")
    );
}

#[test]
fn a_super_path_enum_and_trait_reference_resolves_to_parent_module() {
    let (_, result) = resolve(&[
        (
            "src/deep/mod.rs",
            "pub mod leaf;\npub enum Mode {\n    Fast,\n}\npub trait Worker {\n    fn go(&self);\n}\n",
        ),
        (
            "src/deep/leaf.rs",
            "pub struct Job;\n\
             impl super::Worker for Job {\n    fn go(&self) {}\n}\n\
             pub fn pick(m: super::Mode) -> bool {\n    matches!(m, super::Mode::Fast)\n}\n",
        ),
        (
            "src/decoy.rs",
            "pub enum Mode {\n    Fast,\n}\npub trait Worker {\n    fn go(&self);\n}\n",
        ),
    ]);

    let mode_edges = ref_edges(&result, "::Mode");
    assert!(
        !mode_edges.is_empty()
            && mode_edges
                .iter()
                .all(|e| e.target_file == "src/deep/mod.rs" && is_module_path_resolution(e)),
        "`super::Mode` should resolve to `src/deep/mod.rs`; got {mode_edges:?}"
    );

    let worker_edges = ref_edges(&result, "::Worker");
    assert!(
        !worker_edges.is_empty()
            && worker_edges
                .iter()
                .all(|e| e.target_file == "src/deep/mod.rs" && is_module_path_resolution(e)),
        "`super::Worker` should resolve to `src/deep/mod.rs`; got {worker_edges:?}"
    );
}

#[test]
fn a_self_path_enum_and_trait_reference_resolves_in_current_module() {
    let (_, result) = resolve(&[
        (
            "src/lib.rs",
            "pub enum Mode {\n    Fast,\n}\n\
             pub trait Worker {\n    fn go(&self);\n}\n\
             pub struct Job;\n\
             impl self::Worker for Job {\n    fn go(&self) {}\n}\n\
             pub fn pick(m: self::Mode) -> bool {\n    matches!(m, self::Mode::Fast)\n}\n",
        ),
        (
            "src/decoy.rs",
            "pub enum Mode {\n    Fast,\n}\npub trait Worker {\n    fn go(&self);\n}\n",
        ),
    ]);

    let mode_edges = ref_edges(&result, "::Mode");
    assert!(
        !mode_edges.is_empty()
            && mode_edges
                .iter()
                .all(|e| e.target_file == "src/lib.rs" && is_module_path_resolution(e)),
        "`self::Mode` should resolve in `src/lib.rs`; got {mode_edges:?}"
    );

    let worker_edges = ref_edges(&result, "::Worker");
    assert!(
        !worker_edges.is_empty()
            && worker_edges
                .iter()
                .all(|e| e.target_file == "src/lib.rs" && is_module_path_resolution(e)),
        "`self::Worker` should resolve in `src/lib.rs`; got {worker_edges:?}"
    );
}

#[test]
fn an_inline_module_enum_and_trait_reference_resolves() {
    let (_, result) = resolve(&[
        (
            "crates/thing/src/lib.rs",
            "pub mod inner {\n\
                 pub enum Status {\n        Ready,\n    }\n\
                 pub trait Check {\n        fn ok(&self) -> bool;\n    }\n\
             }\n\
             pub struct Probe;\n\
             impl inner::Check for Probe {\n    fn ok(&self) -> bool { true }\n}\n\
             pub fn inspect(s: crate::inner::Status) -> bool {\n    \
                 matches!(s, inner::Status::Ready)\n}\n",
        ),
        (
            "src/decoy.rs",
            "pub enum Status {\n    Ready,\n}\npub trait Check {\n    fn ok(&self) -> bool;\n}\n",
        ),
    ]);

    let status_edges = ref_edges(&result, "Status");
    assert!(
        !status_edges.is_empty()
            && status_edges.iter().all(|e| {
                e.target_file == "crates/thing/src/lib.rs" && is_module_path_resolution(e)
            }),
        "inline module `Status` should resolve in `crates/thing/src/lib.rs`; got {status_edges:?}"
    );

    let check_edges = ref_edges(&result, "Check");
    assert!(
        !check_edges.is_empty()
            && check_edges.iter().all(|e| {
                e.target_file == "crates/thing/src/lib.rs" && is_module_path_resolution(e)
            }),
        "inline module `Check` should resolve in `crates/thing/src/lib.rs`; got {check_edges:?}"
    );
}

#[test]
fn a_reexported_enum_and_trait_reference_resolves_to_declaring_file() {
    let (_, result) = resolve(&[
        (
            "rust/app/src/lib.rs",
            "pub struct Impl;\n\
             impl other_crate::Runner for Impl {\n    fn run(&self) {}\n}\n\
             pub fn handle(s: other_crate::Status) -> bool {\n    \
                 matches!(s, other_crate::Status::Ok)\n}\n",
        ),
        (
            "rust/other-crate/src/lib.rs",
            "mod types;\npub use types::{Runner, Status};\n",
        ),
        (
            "rust/other-crate/src/types.rs",
            "pub enum Status {\n    Ok,\n}\npub trait Runner {\n    fn run(&self);\n}\n",
        ),
        (
            "rust/decoy/src/types.rs",
            "pub enum Status {\n    Ok,\n}\npub trait Runner {\n    fn run(&self);\n}\n",
        ),
    ]);

    let status_edges = ref_edges(&result, "::Status");
    assert!(
        !status_edges.is_empty()
            && status_edges.iter().all(|e| {
                e.target_file == "rust/other-crate/src/types.rs" && is_module_path_resolution(e)
            }),
        "re-exported `Status` should resolve to declaring file; got {status_edges:?}"
    );

    let runner_edges = ref_edges(&result, "::Runner");
    assert!(
        !runner_edges.is_empty()
            && runner_edges.iter().all(|e| {
                e.target_file == "rust/other-crate/src/types.rs" && is_module_path_resolution(e)
            }),
        "re-exported `Runner` should resolve to declaring file; got {runner_edges:?}"
    );
}

#[test]
fn restricted_visibility_enum_and_trait_references_stay_hidden() {
    let (_, result) = resolve(&[
        ("src/lib.rs", "pub mod a;\npub mod b;\n"),
        ("src/a/mod.rs", "pub mod secret;\n"),
        (
            "src/a/secret.rs",
            "pub(super) enum HiddenEnum {\n    A,\n}\n\
             pub(in crate::a) trait HiddenTrait {\n    fn f(&self);\n}\n",
        ),
        (
            "src/b.rs",
            "pub struct S;\n\
             impl crate::a::secret::HiddenTrait for S {\n    fn f(&self) {}\n}\n\
             pub fn use_hidden(e: crate::a::secret::HiddenEnum) -> bool {\n    \
                 matches!(e, crate::a::secret::HiddenEnum::A)\n}\n",
        ),
    ]);

    assert!(
        ref_edges(&result, "::HiddenEnum").is_empty(),
        "`pub(super)` enum outside visible scope must not emit an edge; got {:?}",
        ref_edges(&result, "::HiddenEnum")
    );
    assert!(
        ref_edges(&result, "::HiddenTrait").is_empty(),
        "`pub(in crate::a)` trait outside visible scope must not emit an edge; got {:?}",
        ref_edges(&result, "::HiddenTrait")
    );
}

#[test]
fn a_qualified_call_does_not_bind_to_an_enum_or_trait() {
    let (_, result) = resolve(&[
        (
            "crates/thing/src/lib.rs",
            "pub mod types;\npub mod caller;\n",
        ),
        (
            "crates/thing/src/types.rs",
            "pub enum Kind {\n    A,\n}\npub trait Service {\n    fn call(&self);\n}\n",
        ),
        (
            "crates/thing/src/caller.rs",
            "pub fn bad_calls() {\n    crate::types::Kind();\n    crate::types::Service();\n}\n",
        ),
    ]);

    assert!(
        call_edges(&result, "::Kind").is_empty(),
        "a call expression must not bind to an enum; got {:?}",
        call_edges(&result, "::Kind")
    );
    assert!(
        call_edges(&result, "::Service").is_empty(),
        "a call expression must not bind to a trait; got {:?}",
        call_edges(&result, "::Service")
    );
}

#[test]
fn a_crate_path_factory_call_types_a_chained_method() {
    let (_, result) = resolve(&[
        (
            "crates/thing/src/lib.rs",
            "pub mod factory;\npub mod caller;\npub mod decoy;\n",
        ),
        (
            "crates/thing/src/factory.rs",
            "pub struct Client;\n\
             impl Client {\n    pub fn send(&self) {}\n}\n\
             pub fn make_client() -> Client {\n    Client\n}\n",
        ),
        (
            "crates/thing/src/caller.rs",
            "pub fn run() {\n    crate::factory::make_client().send();\n}\n",
        ),
        (
            "crates/thing/src/decoy.rs",
            "pub struct Other;\nimpl Other {\n    pub fn send(&self) {}\n}\n",
        ),
    ]);

    let edges = call_edges(&result, "Client.send");
    assert_eq!(
        edges.len(),
        1,
        "`crate::factory::make_client().send()` should resolve through factory return type; got {edges:?}"
    );
    assert_eq!(edges[0].source_file, "crates/thing/src/caller.rs");
    assert_eq!(edges[0].target_file, "crates/thing/src/factory.rs");
    assert!(
        classes_of(&result, "send").is_empty(),
        "resolved chained method should not remain unresolved: {:?}",
        classes_of(&result, "send")
    );
}

#[test]
fn a_private_module_factory_call_does_not_type_a_chained_method() {
    let (_, result) = resolve(&[
        (
            "crates/thing/src/lib.rs",
            "pub mod secret;\npub mod caller;\npub mod decoy;\n",
        ),
        (
            "crates/thing/src/secret.rs",
            "pub struct Client;\n\
             impl Client {\n    pub fn send(&self) {}\n}\n\
             fn hidden_factory() -> Client {\n    Client\n}\n",
        ),
        (
            "crates/thing/src/caller.rs",
            "pub fn run() {\n    crate::secret::hidden_factory().send();\n}\n",
        ),
        (
            "crates/thing/src/decoy.rs",
            "pub struct Other;\nimpl Other {\n    pub fn send(&self) {}\n}\n",
        ),
    ]);

    assert!(
        call_edges(&result, "hidden_factory").is_empty(),
        "private sibling factory must stay unresolved; got {:?}",
        call_edges(&result, "hidden_factory")
    );
    assert!(
        call_edges(&result, "Client.send").is_empty(),
        "chained method on private sibling factory must not resolve; got {:?}",
        call_edges(&result, "Client.send")
    );
}

#[test]
fn a_crate_path_result_factory_unwraps_only_with_try_operator() {
    let (_, result) = resolve(&[
        (
            "crates/thing/src/lib.rs",
            "pub mod factory;\npub mod caller;\npub mod decoy;\n",
        ),
        (
            "crates/thing/src/factory.rs",
            "pub struct Client;\n\
             impl Client {\n    pub fn send(&self) {}\n    pub fn ping(&self) {}\n}\n\
             pub fn try_make_client() -> Result<Client, ()> {\n    Ok(Client)\n}\n",
        ),
        (
            "crates/thing/src/caller.rs",
            "pub fn run() -> Result<(), ()> {\n\
                 crate::factory::try_make_client()?.send();\n\
                 crate::factory::try_make_client().ping();\n\
                 Ok(())\n\
             }\n",
        ),
        (
            "crates/thing/src/decoy.rs",
            "pub struct Other;\nimpl Other {\n    pub fn send(&self) {}\n    pub fn ping(&self) {}\n}\n",
        ),
    ]);

    let send_edges = call_edges(&result, "Client.send");
    assert_eq!(
        send_edges.len(),
        1,
        "`crate::factory::try_make_client()?.send()` should unwrap Result via `?`; got {send_edges:?}"
    );
    assert!(
        call_edges(&result, "Client.ping").is_empty(),
        "`crate::factory::try_make_client().ping()` without `?` must not unwrap Result; got {:?}",
        call_edges(&result, "Client.ping")
    );
}

#[test]
fn a_structured_receiver_chain_resolves_rust_module_factory_roots() {
    use devmap_extract::model::{ReceiverChain, ReceiverChainStep, ReceiverChainStepKind};

    let mut extractions: Vec<Extraction> = [
        (
            "crates/thing/src/lib.rs",
            "pub mod factory;\npub mod secret;\npub mod caller;\npub mod decoy;\n",
        ),
        (
            "crates/thing/src/factory.rs",
            "pub struct Session;\n\
             impl Session {\n    pub fn commit(&self) {}\n}\n\
             pub struct Client;\n\
             impl Client {\n    pub fn session(&self) -> Session { Session }\n    pub fn send(&self) {}\n    pub fn flush(&self) {}\n    pub fn ping(&self) {}\n}\n\
             pub fn make_client() -> Client {\n    Client\n}\n\
             pub fn try_make_client() -> Result<Client, ()> {\n    Ok(Client)\n}\n",
        ),
        (
            "crates/thing/src/secret.rs",
            "use crate::factory::Client;\n\
             fn hidden_factory() -> Client {\n    Client\n}\n",
        ),
        (
            "crates/thing/src/caller.rs",
            "pub fn run() {\n\
                 crate::factory::make_client().send();\n\
                 crate::factory::make_client().session().commit();\n\
                 crate::factory::try_make_client()?.flush();\n\
                 crate::factory::try_make_client().ping();\n\
                 crate::secret::hidden_factory().ping();\n\
             }\n",
        ),
        (
            "crates/thing/src/decoy.rs",
            "pub struct Other;\nimpl Other {\n    pub fn send(&self) {}\n    pub fn flush(&self) {}\n    pub fn commit(&self) {}\n    pub fn ping(&self) {}\n}\n",
        ),
    ]
    .iter()
    .map(|(path, source)| extract_file(path, source))
    .collect();

    // Populate structured ReceiverChain on the caller's chained method calls so
    // `resolve_structured_receiver_chain` handles them directly.
    let caller_ext = extractions
        .iter_mut()
        .find(|ext| ext.file_path == "crates/thing/src/caller.rs")
        .expect("caller extraction");
    let mut populated = 0usize;
    for call in &mut caller_ext.calls {
        match (call.callee_name.as_str(), call.receiver_expr.as_deref()) {
            ("send", Some("crate::factory.make_client")) => {
                call.receiver_chain = Some(ReceiverChain::value_chain(vec![
                    ReceiverChainStep {
                        kind: ReceiverChainStepKind::Root,
                        name: "crate::factory".to_string(),
                    },
                    ReceiverChainStep {
                        kind: ReceiverChainStepKind::MethodCall,
                        name: "make_client".to_string(),
                    },
                ]));
                populated += 1;
            }
            ("commit", Some("crate::factory.make_client.session")) => {
                call.receiver_chain = Some(ReceiverChain::value_chain(vec![
                    ReceiverChainStep {
                        kind: ReceiverChainStepKind::Root,
                        name: "crate::factory".to_string(),
                    },
                    ReceiverChainStep {
                        kind: ReceiverChainStepKind::MethodCall,
                        name: "make_client".to_string(),
                    },
                    ReceiverChainStep {
                        kind: ReceiverChainStepKind::MethodCall,
                        name: "session".to_string(),
                    },
                ]));
                populated += 1;
            }
            ("flush", Some("crate::factory.try_make_client?")) => {
                call.receiver_chain = Some(ReceiverChain::value_chain(vec![
                    ReceiverChainStep {
                        kind: ReceiverChainStepKind::Root,
                        name: "crate::factory".to_string(),
                    },
                    ReceiverChainStep {
                        kind: ReceiverChainStepKind::MethodCall,
                        name: "try_make_client?".to_string(),
                    },
                ]));
                populated += 1;
            }
            ("ping", Some("crate::factory.try_make_client")) => {
                call.receiver_chain = Some(ReceiverChain::value_chain(vec![
                    ReceiverChainStep {
                        kind: ReceiverChainStepKind::Root,
                        name: "crate::factory".to_string(),
                    },
                    ReceiverChainStep {
                        kind: ReceiverChainStepKind::MethodCall,
                        name: "try_make_client".to_string(),
                    },
                ]));
                populated += 1;
            }
            ("ping", Some("crate::secret.hidden_factory")) => {
                call.receiver_chain = Some(ReceiverChain::value_chain(vec![
                    ReceiverChainStep {
                        kind: ReceiverChainStepKind::Root,
                        name: "crate::secret".to_string(),
                    },
                    ReceiverChainStep {
                        kind: ReceiverChainStepKind::MethodCall,
                        name: "hidden_factory".to_string(),
                    },
                ]));
                populated += 1;
            }
            _ => {}
        }
    }
    assert_eq!(
        populated, 5,
        "all five chained calls should be populated with ReceiverChain"
    );

    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let result = resolver.resolve_all(&extractions).unwrap();

    assert_eq!(
        call_edges(&result, "Client.send").len(),
        1,
        "`crate::factory::make_client().send()` should resolve through structured chain root dispatch"
    );
    assert_eq!(
        call_edges(&result, "Session.commit").len(),
        1,
        "`crate::factory::make_client().session().commit()` should advance past root factory hop to downstream method hop"
    );
    assert_eq!(
        call_edges(&result, "Client.flush").len(),
        1,
        "`crate::factory::try_make_client()?.flush()` should unwrap Result when step records `?`"
    );
    assert!(
        call_edges(&result, "Client.ping").is_empty(),
        "un-unwrapped Result factory and private sibling factory must not resolve; got {:?}",
        call_edges(&result, "Client.ping")
    );
}

#[test]
fn a_structured_receiver_chain_preserves_rust_static_type_roots() {
    use devmap_extract::model::{ReceiverChain, ReceiverChainStep, ReceiverChainStepKind};

    let mut extractions: Vec<Extraction> = [
        (
            "crates/thing/src/lib.rs",
            "pub mod factory;\npub mod caller;\npub mod decoy;\n",
        ),
        (
            "crates/thing/src/factory.rs",
            "pub struct Client;\n\
             impl Client {\n    pub fn create() -> Client { Client }\n    pub fn send(&self) {}\n}\n",
        ),
        (
            "crates/thing/src/caller.rs",
            "pub fn run() {\n    Client::create().send();\n}\n",
        ),
        (
            "crates/thing/src/decoy.rs",
            "pub struct Other;\nimpl Other {\n    pub fn send(&self) {}\n}\n",
        ),
    ]
    .iter()
    .map(|(path, source)| extract_file(path, source))
    .collect();

    let caller_ext = extractions
        .iter_mut()
        .find(|ext| ext.file_path == "crates/thing/src/caller.rs")
        .expect("caller extraction");
    let send_call = caller_ext
        .calls
        .iter_mut()
        .find(|call| call.callee_name == "send")
        .expect("send call");
    send_call.receiver_chain = Some(ReceiverChain::value_chain(vec![
        ReceiverChainStep {
            kind: ReceiverChainStepKind::Root,
            name: "Client".to_string(),
        },
        ReceiverChainStep {
            kind: ReceiverChainStepKind::MethodCall,
            name: "create".to_string(),
        },
    ]));

    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let result = resolver.resolve_all(&extractions).unwrap();

    assert_eq!(
        call_edges(&result, "Client.send").len(),
        1,
        "uppercase Rust static type root `Client::create().send()` should fall through to static type dispatch; got {:?}",
        call_edges(&result, "Client.send")
    );
}
