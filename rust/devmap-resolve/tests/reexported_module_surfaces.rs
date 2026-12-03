//! A module surface republished under another name — Rust's `pub use`, and the
//! glob form of it in every language that has one.
//!
//! `reexport_chains.rs` established the rule this file extends: a chain is
//! recorded where the export *names the module it came from*, and nowhere else.
//! `export { x } from './m'` carries that evidence; Python's
//! `from .impl import thing` does not, because the extractor records it as an
//! import. Two shapes carry it and were still dropped.
//!
//! **Rust `pub use`.** The extractor emitted no `ExtractedExport` at all for a
//! `use_declaration`, public or not, so `compute_reexport_chains` never saw a
//! single Rust re-export. That is the canonical Rust library layout: `lib.rs`
//! republishes the crate surface and every consumer imports through the crate
//! root. Measured on this repository — `devmap-store/src/lib.rs` carries
//! `pub use schema::*;`, and `tests/migration_ladder.rs` imports
//! `CURRENT_SCHEMA_VERSION` through it. The graph gave that constant six
//! callers, all in `db.rs`, which names `crate::schema::` directly. The test
//! that guards the migration ladder against a schema change had no edge to the
//! schema at all.
//!
//! **The glob.** `export * from './impl'` already produced an export record
//! with `exported_name: "*"`, so the hop map held `src/index.js::*` pointing at
//! `("src/impl.js", "*")`. No file declares a symbol literally named `*`, so the
//! walk could never terminate and every such chain was silently dropped. The
//! extractor cannot expand a glob — it sees one file and a glob names whatever
//! *another* file declares — so it states the glob and the resolver, which
//! holds the whole-corpus symbol table, turns it into one hop per name.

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

fn chain<'a>(resolution: &'a ResolutionResult, key: &str) -> Option<&'a str> {
    resolution.reexport_chains.get(key).map(String::as_str)
}

fn resolve_kept(files: &[(&str, &str)]) -> (Resolver, ResolutionResult) {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    (resolver, resolution)
}

fn call_files<'a>(resolution: &'a ResolutionResult, source: &str, name: &str) -> Vec<&'a str> {
    let suffix = format!("::{name}");
    resolution
        .edges
        .iter()
        .filter(|edge| edge.edge_kind == EdgeKind::Calls && edge.source_file == source)
        .filter(|edge| edge.target_symbol.ends_with(&suffix))
        .map(|edge| edge.target_file.as_str())
        .collect()
}

/// The named case: `pub use schema::stamp;` states where `stamp` is declared.
#[test]
fn a_rust_pub_use_names_where_a_symbol_comes_from() {
    let (_, resolution) = resolve(&[
        ("src/schema.rs", "pub fn stamp() -> i32 {\n    22\n}\n"),
        ("src/lib.rs", "pub mod schema;\npub use schema::stamp;\n"),
    ]);
    assert_eq!(
        chain(&resolution, "src/lib.rs::stamp"),
        Some("src/schema.rs::stamp"),
        "`pub use schema::stamp` names the declaring module: {:?}",
        resolution.reexport_chains
    );
}

/// A private `use` is not a re-export and must record nothing.
///
/// `use schema::stamp;` brings the name into scope for *this file only*. A
/// consumer importing it from here would not compile, so a chain through it
/// would be a route the language does not have. This is the boundary that
/// keeps the map evidence-bound: the visibility is the evidence, and it is
/// read rather than assumed.
#[test]
fn a_private_rust_use_is_not_a_reexport() {
    let (_, resolution) = resolve(&[
        ("src/schema.rs", "pub fn stamp() -> i32 {\n    22\n}\n"),
        ("src/lib.rs", "pub mod schema;\nuse schema::stamp;\n"),
    ]);
    assert!(
        resolution.reexport_chains.is_empty(),
        "a private `use` publishes nothing: {:?}",
        resolution.reexport_chains
    );
}

/// `pub(crate) use` is likewise not a public surface.
///
/// It is still a re-export *within* the crate, but the name it publishes is not
/// reachable from outside it. Recording it would be the same overreach as
/// recording a private `use`, one crate wider.
#[test]
fn a_crate_visible_use_is_not_a_public_reexport() {
    let (_, resolution) = resolve(&[
        ("src/schema.rs", "pub fn stamp() -> i32 {\n    22\n}\n"),
        (
            "src/lib.rs",
            "pub mod schema;\npub(crate) use schema::stamp;\n",
        ),
    ]);
    assert!(
        resolution.reexport_chains.is_empty(),
        "`pub(crate)` does not republish across the crate boundary: {:?}",
        resolution.reexport_chains
    );
}

/// A rename republishes under the new name and asks the module for the old one.
#[test]
fn a_renaming_rust_pub_use_follows_the_source_name() {
    let (_, resolution) = resolve(&[
        ("src/schema.rs", "pub fn stamp() -> i32 {\n    22\n}\n"),
        (
            "src/lib.rs",
            "pub mod schema;\npub use schema::stamp as version_stamp;\n",
        ),
    ]);
    assert_eq!(
        chain(&resolution, "src/lib.rs::version_stamp"),
        Some("src/schema.rs::stamp"),
        "the published name is the alias, the asked-for name is the original: {:?}",
        resolution.reexport_chains
    );
}

/// `pub use schema::*;` — the shape `devmap-store/src/lib.rs` actually uses.
#[test]
fn a_rust_glob_reexport_expands_to_every_declared_name() {
    let (_, resolution) = resolve(&[
        (
            "src/schema.rs",
            "pub fn stamp() -> i32 {\n    22\n}\n\npub fn ladder() -> i32 {\n    5\n}\n",
        ),
        ("src/lib.rs", "pub mod schema;\npub use schema::*;\n"),
    ]);
    assert_eq!(
        chain(&resolution, "src/lib.rs::stamp"),
        Some("src/schema.rs::stamp"),
        "a glob republishes every name the module declares: {:?}",
        resolution.reexport_chains
    );
    assert_eq!(
        chain(&resolution, "src/lib.rs::ladder"),
        Some("src/schema.rs::ladder"),
        "including the second one: {:?}",
        resolution.reexport_chains
    );
}

/// The same defect in JavaScript, which is how it was found to be a class
/// rather than one language's case. Both spellings reach the same map, so one
/// expansion fixes both.
#[test]
fn a_javascript_star_reexport_expands_to_every_declared_name() {
    let (_, resolution) = resolve(&[
        ("src/impl.js", "export function thing() {\n  return 1;\n}\n"),
        ("src/index.js", "export * from './impl';\n"),
    ]);
    assert_eq!(
        chain(&resolution, "src/index.js::thing"),
        Some("src/impl.js::thing"),
        "`export *` republishes every declared name: {:?}",
        resolution.reexport_chains
    );
}

/// An explicit re-export outranks a glob that also covers the name.
///
/// `pub use a::thing; pub use b::*;` publishes `a`'s `thing` — that is the
/// language's rule, and it is the one that matters here because binding the
/// consumer to `b` would be a *confident* edge to the wrong file, which is
/// worse than the ambiguity this map exists to remove.
#[test]
fn an_explicit_reexport_outranks_a_glob_covering_the_same_name() {
    let (_, resolution) = resolve(&[
        ("src/a.rs", "pub fn thing() -> i32 {\n    1\n}\n"),
        ("src/b.rs", "pub fn thing() -> i32 {\n    2\n}\n"),
        (
            "src/lib.rs",
            "pub mod a;\npub mod b;\npub use a::thing;\npub use b::*;\n",
        ),
    ]);
    assert_eq!(
        chain(&resolution, "src/lib.rs::thing"),
        Some("src/a.rs::thing"),
        "the name the author wrote wins over the one a glob swept in: {:?}",
        resolution.reexport_chains
    );
}

/// A glob through a glob, which is what a crate root republishing a module that
/// itself republishes looks like. The expansion reaches a fixpoint rather than
/// stopping after one round.
#[test]
fn a_glob_through_a_glob_still_reaches_the_declaring_file() {
    let (_, resolution) = resolve(&[
        ("src/deep.rs", "pub fn thing() -> i32 {\n    1\n}\n"),
        ("src/mid.rs", "pub mod deep;\npub use deep::*;\n"),
        ("src/lib.rs", "pub mod mid;\npub use mid::*;\n"),
    ]);
    assert_eq!(
        chain(&resolution, "src/lib.rs::thing"),
        Some("src/deep.rs::thing"),
        "two globs still name the declaring file: {:?}",
        resolution.reexport_chains
    );
    assert_eq!(
        chain(&resolution, "src/mid.rs::thing"),
        Some("src/deep.rs::thing"),
        "and the intermediate surface is published too: {:?}",
        resolution.reexport_chains
    );
}

/// Two files globbing each other must record nothing, the same rule the named
/// cycle already follows. A glob makes the cycle easy to write by accident, so
/// it is pinned rather than assumed to inherit the behaviour.
#[test]
fn mutually_globbing_files_produce_no_chain() {
    let (_, resolution) = resolve(&[
        ("src/a.rs", "pub mod b;\npub use b::*;\n"),
        ("src/b.rs", "pub mod a;\npub use a::*;\n"),
    ]);
    assert!(
        resolution.reexport_chains.is_empty(),
        "neither file declares anything, so there is no terminal to record: {:?}",
        resolution.reexport_chains
    );
}

/// A glob naming a module outside the corpus records nothing.
///
/// `pub use serde::*;` cannot be expanded — the declaring file is not indexed —
/// and inventing an endpoint for it would manufacture graph structure. This is
/// the same refusal `a_reexport_from_outside_the_corpus_records_no_chain`
/// already pins for the named form.
#[test]
fn a_glob_from_outside_the_corpus_records_no_chain() {
    let (_, resolution) = resolve(&[("src/lib.rs", "pub use serde::*;\n")]);
    assert!(
        resolution.reexport_chains.is_empty(),
        "an unindexed module has no declared names to republish: {:?}",
        resolution.reexport_chains
    );
}

/// The case this whole file was opened for, in the layout it actually occurs
/// in: an integration test importing a constant through the crate root.
///
/// `rust/devmap-store/tests/migration_ladder.rs` writes
/// `use devmap_store::{Store, CURRENT_SCHEMA_VERSION};`, and
/// `devmap-store/src/lib.rs` publishes that constant with `pub use schema::*;`.
/// The graph gave `CURRENT_SCHEMA_VERSION` six callers, every one of them in
/// `db.rs` — the single file naming `crate::schema::` directly — so the test
/// that guards the migration ladder against a schema change had no edge to the
/// schema, and `devmap_affected_tests` could not name it at any depth.
///
/// Four things had to hold for that edge to exist, and none of them did: the
/// `pub use` had to be recorded as an export, the glob had to expand, a bare
/// module path had to resolve, and the *crate name* had to name its own root.
/// A `tests/` file has no `src` ancestor, so the crate-relative rung fell back
/// to a literal `src` and answered nothing.
#[test]
fn an_integration_test_reaches_a_constant_through_the_crate_root() {
    let (_, resolution) = resolve(&[
        (
            "rust/devmap-store/src/schema.rs",
            "pub const CURRENT_SCHEMA_VERSION: i32 = 22;\n",
        ),
        (
            "rust/devmap-store/src/lib.rs",
            "pub mod schema;\npub use schema::*;\n",
        ),
        (
            "rust/devmap-store/tests/migration_ladder.rs",
            "use devmap_store::CURRENT_SCHEMA_VERSION;\n\n#[test]\nfn ladder() {\n    assert_eq!(CURRENT_SCHEMA_VERSION, 22);\n}\n",
        ),
    ]);
    let targets: Vec<&str> = resolution
        .edges
        .iter()
        .filter(|edge| edge.source_file == "rust/devmap-store/tests/migration_ladder.rs")
        .filter(|edge| edge.target_symbol.ends_with("::CURRENT_SCHEMA_VERSION"))
        .map(|edge| edge.target_file.as_str())
        .collect();
    assert!(
        targets.contains(&"rust/devmap-store/src/schema.rs"),
        "the test that guards the schema must have an edge to it; got {targets:?}\n\
         chains: {:?}",
        resolution.reexport_chains
    );
}

/// A deep cross-crate path lands on the module that declares the name, not on
/// the crate root — the same walk `crate::` already does.
#[test]
fn a_deep_cross_crate_path_lands_on_the_declaring_module() {
    let (_, resolution) = resolve(&[
        (
            "rust/devmap-store/src/schema.rs",
            "pub const CURRENT_SCHEMA_VERSION: i32 = 22;\n",
        ),
        ("rust/devmap-store/src/lib.rs", "pub mod schema;\n"),
        (
            "rust/devmap-store/tests/ladder.rs",
            "use devmap_store::schema::CURRENT_SCHEMA_VERSION;\n\nfn go() -> i32 {\n    CURRENT_SCHEMA_VERSION\n}\n",
        ),
    ]);
    let targets: Vec<&str> = resolution
        .edges
        .iter()
        .filter(|edge| edge.source_file == "rust/devmap-store/tests/ladder.rs")
        .filter(|edge| edge.target_symbol.ends_with("::CURRENT_SCHEMA_VERSION"))
        .map(|edge| edge.target_file.as_str())
        .collect();
    assert!(
        targets.contains(&"rust/devmap-store/src/schema.rs"),
        "the named module answers directly, with no chain needed; got {targets:?}"
    );
}

/// Two indexed directories claiming one crate name abstain rather than pick.
///
/// A vendored copy beside its original is the common way this happens, and
/// picking either would be a confident edge decided by sort order. This is the
/// same rule the unique-basename rung follows, and the reason either can be
/// trusted at all: neither ever picks a winner.
#[test]
fn two_crates_of_the_same_name_resolve_to_neither() {
    let (_, resolution) = resolve(&[
        (
            "a/thing/src/lib.rs",
            "pub fn only_here() -> i32 {\n    1\n}\n",
        ),
        (
            "b/thing/src/lib.rs",
            "pub fn only_here() -> i32 {\n    2\n}\n",
        ),
        (
            "c/user/src/lib.rs",
            "use thing::only_here;\n\npub fn go() -> i32 {\n    only_here()\n}\n",
        ),
    ]);
    // The import names a crate this corpus indexes twice, and the bare name
    // has two namesakes. Neither the import nor the bare-name rung may pick
    // one (S2): no edge to either crate, and the call is still reported as an
    // index gap, not as an external package.
    let named: Vec<&str> = resolution
        .edges
        .iter()
        .filter(|edge| edge.source_file == "c/user/src/lib.rs")
        .filter(|edge| edge.target_symbol.ends_with("::only_here"))
        .map(|edge| edge.target_file.as_str())
        .collect();
    assert!(
        named.is_empty(),
        "an ambiguous crate name must not produce an edge; got {named:?}"
    );
    let row = resolution
        .unresolved
        .iter()
        .find(|row| row.source_file == "c/user/src/lib.rs" && row.callee_name == "only_here")
        .expect("the call is still reported, or this asserts nothing");
    assert!(
        matches!(
            row.class,
            devmap_resolve::model::UnresolvedClass::Unresolved
        ),
        "an import of an indexed crate is an index gap, got {:?}",
        row.class
    );
}

/// A crate carrying both a `lib.rs` and a `main.rs` is one crate with one root,
/// not two claimants of the same name. Pinned because the abstention above is
/// keyed on the *root*, and keying it on the file would have made every binary
/// crate with a library ambiguous with itself.
#[test]
fn a_crate_with_both_a_lib_and_a_main_is_not_ambiguous_with_itself() {
    let (_, resolution) = resolve(&[
        (
            "rust/tool/src/lib.rs",
            "pub mod helper;\npub use helper::*;\n",
        ),
        (
            "rust/tool/src/helper.rs",
            "pub fn work() -> i32 {\n    1\n}\n",
        ),
        ("rust/tool/src/main.rs", "fn main() {}\n"),
        (
            "rust/tool/tests/it.rs",
            "use tool::work;\n\n#[test]\nfn t() {\n    work();\n}\n",
        ),
    ]);
    let targets: Vec<&str> = resolution
        .edges
        .iter()
        .filter(|edge| edge.source_file == "rust/tool/tests/it.rs")
        .filter(|edge| edge.target_symbol.ends_with("::work"))
        .map(|edge| edge.target_file.as_str())
        .collect();
    assert!(
        targets.contains(&"rust/tool/src/helper.rs"),
        "the crate still resolves, through its glob re-export; got {targets:?}\n\
         chains: {:?}",
        resolution.reexport_chains
    );
}

/// The guard on reading a bare Rust path as `self::`-relative.
///
/// Uniform paths make `use schema::stamp;` and `use serde::Serialize;`
/// syntactically identical — one names a child module, the other an external
/// crate — and only the corpus can tell them apart. The arm therefore accepts a
/// candidate solely when it is an **indexed file next to the importer**, so an
/// external crate resolves to nothing exactly as it did before. Pinned here
/// because the failure mode is silent: a wrong binding is a confident edge to
/// an unrelated file, which is worse than the missing one it replaced.
#[test]
fn an_external_crate_path_binds_to_nothing() {
    let (_, resolution) = resolve(&[
        ("src/schema.rs", "pub fn stamp() -> i32 {\n    22\n}\n"),
        (
            "src/lib.rs",
            "pub mod schema;\nuse serde::Serialize;\npub use schema::stamp;\n",
        ),
    ]);
    assert_eq!(
        chain(&resolution, "src/lib.rs::stamp"),
        Some("src/schema.rs::stamp"),
        "the local module still resolves: {:?}",
        resolution.reexport_chains
    );
    assert!(
        !resolution
            .edges
            .iter()
            .any(|edge| edge.target_symbol.ends_with("::Serialize")),
        "`serde` names no indexed file, so it binds to none"
    );
}

/// A name a glob would sweep in from a module that does not declare it is not
/// published by that module, and the expansion must not invent it.
///
/// This is the boundary between "expand what the target publishes" and "expand
/// every name in the corpus". A glob over an *empty* module publishes nothing,
/// and a consumer of an unrelated name gets no chain through it.
#[test]
fn a_glob_over_a_module_that_declares_nothing_publishes_nothing() {
    let (_, resolution) = resolve(&[
        ("src/empty.rs", "// nothing here\n"),
        ("src/other.rs", "pub fn thing() -> i32 {\n    1\n}\n"),
        (
            "src/lib.rs",
            "pub mod empty;\npub mod other;\npub use empty::*;\n",
        ),
    ]);
    assert_eq!(
        chain(&resolution, "src/lib.rs::thing"),
        None,
        "`other` was never re-exported, so the glob over `empty` must not \
         publish its name: {:?}",
        resolution.reexport_chains
    );
}

/// The property the whole thing exists for, end to end: a consumer that reaches
/// a symbol *only* through a glob re-export gets an edge to the file that
/// declares it, not to the surface it came through.
#[test]
fn a_consumer_through_a_glob_binds_to_the_declaring_file() {
    let (_, resolution) = resolve(&[
        ("src/impl.js", "export function thing() {\n  return 1;\n}\n"),
        ("src/index.js", "export * from './impl';\n"),
        (
            "src/app.js",
            "import { thing } from './index';\nexport function go() {\n  return thing();\n}\n",
        ),
    ]);
    let bound: Vec<&str> = resolution
        .edges
        .iter()
        .filter(|edge| edge.source_file == "src/app.js")
        .filter(|edge| edge.target_symbol.ends_with("::thing"))
        .map(|edge| edge.target_file.as_str())
        .collect();
    assert!(
        bound.contains(&"src/impl.js"),
        "the call lands on the declaring file, not the barrel: {bound:?}"
    );
    assert!(
        !bound.contains(&"src/index.js"),
        "and not on the surface it came through: {bound:?}"
    );
}
/// `pub(crate) use` is not a public chain, and a caller in the same crate
/// still binds the name to the file that declares it.
#[test]
fn a_pub_crate_use_binds_inside_the_crate_and_stays_off_the_public_chain() {
    let (_, resolution) = resolve(&[
        ("pkg/src/schema.rs", "pub fn stamp() -> i32 {\n    22\n}\n"),
        (
            "pkg/src/lib.rs",
            "pub mod schema;\npub mod caller;\npub(crate) use schema::stamp;\n",
        ),
        (
            "pkg/src/caller.rs",
            "use crate::stamp;\npub fn go() {\n    stamp();\n}\n",
        ),
    ]);
    assert_eq!(
        chain(&resolution, "pkg/src/lib.rs::stamp"),
        None,
        "pub(crate) stays off the public chain: {:?}",
        resolution.reexport_chains
    );
    let bound = call_files(&resolution, "pkg/src/caller.rs", "stamp");
    assert!(
        bound.contains(&"pkg/src/schema.rs"),
        "the same-crate call lands on the declaring file: {bound:?}"
    );
}

/// The shape measured in this repository: `pub(crate) use self::scope_locals::*`
/// in a facade, and a sibling module imports the name through that facade.
#[test]
fn a_pub_crate_glob_through_a_facade_binds_to_the_declaring_file() {
    let (_, resolution) = resolve(&[
        (
            "pkg/src/scope_locals.rs",
            "pub(crate) fn get_node_text() -> i32 {\n    1\n}\n",
        ),
        (
            "pkg/src/treesitter.rs",
            "pub(crate) use self::scope_locals::*;\n",
        ),
        (
            "pkg/src/lib.rs",
            "pub mod scope_locals;\npub mod treesitter;\npub mod langcalls;\n",
        ),
        (
            "pkg/src/langcalls.rs",
            "use crate::treesitter::get_node_text;\npub fn go() {\n    get_node_text();\n}\n",
        ),
    ]);
    assert_eq!(
        chain(&resolution, "pkg/src/treesitter.rs::get_node_text"),
        None,
        "the facade glob is not a public re-export: {:?}",
        resolution.reexport_chains
    );
    let bound = call_files(&resolution, "pkg/src/langcalls.rs", "get_node_text");
    assert!(
        bound.contains(&"pkg/src/scope_locals.rs"),
        "the bare call follows the crate-local glob: {bound:?}"
    );
}

#[test]
fn a_pub_crate_glob_of_a_child_module_binds_the_caller() {
    let (_, resolution) = resolve(&[
        (
            "pkg/src/inner.rs",
            "pub(crate) fn helper() -> i32 {\n    1\n}\n",
        ),
        ("pkg/src/facade.rs", "pub(crate) use self::inner::*;\n"),
        ("pkg/src/lib.rs", "pub mod facade;\npub mod caller;\n"),
        (
            "pkg/src/caller.rs",
            "use crate::facade::helper;\npub fn go() {\n    helper();\n}\n",
        ),
    ]);
    let bound = call_files(&resolution, "pkg/src/caller.rs", "helper");
    assert!(
        bound.contains(&"pkg/src/inner.rs"),
        "helper is declared in inner, reached through the facade: {bound:?}"
    );
    assert_eq!(chain(&resolution, "pkg/src/facade.rs::helper"), None);
}

/// A qualified path sets a receiver, so the bare-name global rung cannot
/// invent an edge the restricted hop refused.
#[test]
fn a_pub_crate_use_does_not_bind_across_crates() {
    let (_, resolution) = resolve(&[
        ("pkg/src/schema.rs", "pub fn stamp() -> i32 {\n    22\n}\n"),
        (
            "pkg/src/lib.rs",
            "pub mod schema;\npub(crate) use schema::stamp;\n",
        ),
        ("other/src/lib.rs", "pub fn go() {\n    pkg::stamp();\n}\n"),
    ]);
    let bound = call_files(&resolution, "other/src/lib.rs", "stamp");
    assert!(
        bound.is_empty(),
        "another crate cannot import a pub(crate) name: {bound:?}"
    );
}

#[test]
fn a_private_use_does_not_bind_a_second_file() {
    let (_, resolution) = resolve(&[
        ("pkg/src/schema.rs", "pub fn stamp() -> i32 {\n    22\n}\n"),
        ("pkg/src/lib.rs", "pub mod schema;\nuse schema::stamp;\n"),
        (
            "pkg/src/caller.rs",
            "pub fn go() {\n    crate::stamp();\n}\n",
        ),
    ]);
    assert!(resolution.reexport_chains.is_empty());
    let bound = call_files(&resolution, "pkg/src/caller.rs", "stamp");
    assert!(
        bound.is_empty(),
        "a private use is not a re-export: {bound:?}"
    );
}

#[test]
fn a_pub_self_use_does_not_bind_a_second_file() {
    let (_, resolution) = resolve(&[
        ("pkg/src/schema.rs", "pub fn stamp() -> i32 {\n    22\n}\n"),
        (
            "pkg/src/lib.rs",
            "pub mod schema;\npub(self) use schema::stamp;\n",
        ),
        (
            "pkg/src/caller.rs",
            "pub fn go() {\n    crate::stamp();\n}\n",
        ),
    ]);
    let bound = call_files(&resolution, "pkg/src/caller.rs", "stamp");
    assert!(
        bound.is_empty(),
        "pub(self) stays in the file that wrote it: {bound:?}"
    );
}

#[test]
fn two_pub_crate_globs_of_one_name_stay_unbound() {
    let (_, resolution) = resolve(&[
        ("pkg/src/a.rs", "pub(crate) fn thing() -> i32 {\n    1\n}\n"),
        ("pkg/src/b.rs", "pub(crate) fn thing() -> i32 {\n    2\n}\n"),
        (
            "pkg/src/lib.rs",
            "pub(crate) use a::*;\npub(crate) use b::*;\n",
        ),
        (
            "pkg/src/caller.rs",
            "pub fn go() {\n    crate::thing();\n}\n",
        ),
    ]);
    let bound = call_files(&resolution, "pkg/src/caller.rs", "thing");
    assert!(
        bound.is_empty(),
        "two globs leave the name with no source: {bound:?}"
    );
}

/// Rust lets a named use shadow a glob in one scope, but the extractor records
/// no inline-module scope for a `use` and a name may sit in another namespace,
/// so a restricted glob and a restricted explicit use of one identifier abstain
/// rather than pick. This gives up the true edge to the named use.
#[test]
fn an_explicit_pub_crate_use_and_a_restricted_glob_of_one_name_abstain() {
    let (_, resolution) = resolve(&[
        ("pkg/src/a.rs", "pub(crate) fn thing() -> i32 {\n    1\n}\n"),
        ("pkg/src/b.rs", "pub(crate) fn thing() -> i32 {\n    2\n}\n"),
        (
            "pkg/src/lib.rs",
            "pub(crate) use a::thing;\npub(crate) use b::*;\n",
        ),
        (
            "pkg/src/caller.rs",
            "use crate::thing;\npub fn go() {\n    thing();\n}\n",
        ),
    ]);
    let bound = call_files(&resolution, "pkg/src/caller.rs", "thing");
    assert!(
        bound.is_empty(),
        "a collision binds neither source: {bound:?}"
    );
}

#[test]
fn a_facades_own_item_wins_over_its_glob() {
    let (_, resolution) = resolve(&[
        (
            "pkg/src/inner.rs",
            "pub(crate) fn helper() -> i32 {\n    1\n}\n",
        ),
        (
            "pkg/src/facade.rs",
            "pub(crate) fn helper() -> i32 {\n    2\n}\npub(crate) use self::inner::*;\n",
        ),
        ("pkg/src/lib.rs", "pub mod facade;\n"),
        (
            "pkg/src/caller.rs",
            "use crate::facade::helper;\npub fn go() {\n    helper();\n}\n",
        ),
    ]);
    let bound = call_files(&resolution, "pkg/src/caller.rs", "helper");
    assert_eq!(
        bound,
        vec!["pkg/src/facade.rs"],
        "the facade's own helper shadows the glob: {bound:?}"
    );
}

#[test]
fn a_pub_crate_glob_of_a_glob_reaches_the_declaring_file() {
    let (_, resolution) = resolve(&[
        (
            "pkg/src/inner.rs",
            "pub(crate) fn helper() -> i32 {\n    1\n}\n",
        ),
        ("pkg/src/mid.rs", "pub(crate) use inner::*;\n"),
        ("pkg/src/facade.rs", "pub(crate) use mid::*;\n"),
        ("pkg/src/lib.rs", "pub mod facade;\n"),
        (
            "pkg/src/caller.rs",
            "use crate::facade::helper;\npub fn go() {\n    helper();\n}\n",
        ),
    ]);
    let bound = call_files(&resolution, "pkg/src/caller.rs", "helper");
    assert_eq!(
        bound,
        vec!["pkg/src/inner.rs"],
        "the fixpoint follows the inner glob: {bound:?}"
    );
}

#[test]
fn a_pub_crate_reexport_cycle_records_nothing() {
    let (_, resolution) = resolve(&[
        ("pkg/src/a.rs", "pub(crate) use b::thing;\n"),
        ("pkg/src/b.rs", "pub(crate) use a::thing;\n"),
        ("pkg/src/lib.rs", "pub mod a;\npub mod b;\n"),
        (
            "pkg/src/caller.rs",
            "pub fn go() {\n    crate::a::thing();\n}\n",
        ),
    ]);
    assert!(resolution.reexport_chains.is_empty());
    let bound = call_files(&resolution, "pkg/src/caller.rs", "thing");
    assert!(bound.is_empty(), "a cycle has no terminal: {bound:?}");
}

/// A private child is not republished. The call is qualified so a unique
/// private function cannot bind through the bare-name rung inside the crate.
#[test]
fn a_pub_crate_glob_does_not_publish_a_private_child() {
    let (_, resolution) = resolve(&[
        (
            "pkg/src/inner.rs",
            "fn secret() -> i32 {\n    1\n}\npub(crate) fn visible() -> i32 {\n    2\n}\n",
        ),
        ("pkg/src/facade.rs", "pub(crate) use self::inner::*;\n"),
        ("pkg/src/lib.rs", "pub mod facade;\n"),
        (
            "pkg/src/caller.rs",
            "pub fn go() {\n    crate::facade::secret();\n    crate::facade::visible();\n}\n",
        ),
    ]);
    let private_fn_files = call_files(&resolution, "pkg/src/caller.rs", "secret");
    assert!(
        private_fn_files.is_empty(),
        "a private fn is not a glob name: {private_fn_files:?}"
    );
    let visible = call_files(&resolution, "pkg/src/caller.rs", "visible");
    assert_eq!(
        visible,
        vec!["pkg/src/inner.rs"],
        "the pub(crate) sibling in the same glob does bind: {visible:?}"
    );
}

#[test]
fn a_pub_use_glob_does_not_publish_a_pub_crate_item() {
    let (_, resolution) = resolve(&[
        (
            "pkg/src/inner.rs",
            "pub(crate) fn shut() -> i32 {\n    1\n}\npub fn open() -> i32 {\n    2\n}\n",
        ),
        ("pkg/src/lib.rs", "pub mod inner;\npub use inner::*;\n"),
        (
            "other/src/lib.rs",
            "pub fn go() {\n    pkg::shut();\n    pkg::open();\n}\n",
        ),
    ]);
    assert_eq!(
        chain(&resolution, "pkg/src/lib.rs::open"),
        Some("pkg/src/inner.rs::open"),
        "the public sibling stays on the public chain: {:?}",
        resolution.reexport_chains
    );
    assert_eq!(
        chain(&resolution, "pkg/src/lib.rs::shut"),
        None,
        "pub use * does not republish pub(crate): {:?}",
        resolution.reexport_chains
    );
    assert!(
        call_files(&resolution, "other/src/lib.rs", "shut").is_empty(),
        "an outside crate cannot call the restricted name"
    );
    let open = call_files(&resolution, "other/src/lib.rs", "open");
    assert_eq!(
        open,
        vec!["pkg/src/inner.rs"],
        "the public name still binds: {open:?}"
    );
}

#[test]
fn a_library_pub_crate_name_is_not_visible_to_main_or_a_bin_target() {
    let (_, resolution) = resolve(&[
        (
            "pkg/src/schema.rs",
            "pub(crate) fn stamp() -> i32 {\n    22\n}\n",
        ),
        (
            "pkg/src/lib.rs",
            "pub mod schema;\npub(crate) use schema::stamp;\n",
        ),
        (
            "pkg/src/caller.rs",
            "use crate::stamp;\npub fn go() {\n    stamp();\n}\n",
        ),
        ("pkg/src/main.rs", "pub fn go() {\n    pkg::stamp();\n}\n"),
        (
            "pkg/src/bin/tool.rs",
            "pub fn go() {\n    pkg::stamp();\n}\n",
        ),
    ]);
    let inside = call_files(&resolution, "pkg/src/caller.rs", "stamp");
    assert_eq!(
        inside,
        vec!["pkg/src/schema.rs"],
        "the library still sees its own pub(crate) name: {inside:?}"
    );
    assert!(
        call_files(&resolution, "pkg/src/main.rs", "stamp").is_empty(),
        "src/main.rs is a different compilation crate"
    );
    assert!(
        call_files(&resolution, "pkg/src/bin/tool.rs", "stamp").is_empty(),
        "src/bin/tool.rs is a different compilation crate"
    );
}

#[test]
fn pub_super_binds_inside_the_parent_module_only() {
    let (_, resolution) = resolve(&[
        (
            "pkg/src/sub/inner.rs",
            "pub fn helper() -> i32 {\n    1\n}\n",
        ),
        (
            "pkg/src/sub/facade.rs",
            "pub(super) use self::inner::helper;\n",
        ),
        (
            "pkg/src/sub.rs",
            "pub mod facade;\npub mod inner;\npub mod sibling;\n",
        ),
        (
            "pkg/src/sub/sibling.rs",
            "pub fn go() {\n    crate::sub::facade::helper();\n}\n",
        ),
        ("pkg/src/lib.rs", "pub mod sub;\npub mod caller;\n"),
        (
            "pkg/src/caller.rs",
            "pub fn go() {\n    crate::sub::facade::helper();\n}\n",
        ),
    ]);
    let sibling = call_files(&resolution, "pkg/src/sub/sibling.rs", "helper");
    assert_eq!(
        sibling,
        vec!["pkg/src/sub/inner.rs"],
        "a sibling under the parent module can see pub(super): {sibling:?}"
    );
    assert!(
        call_files(&resolution, "pkg/src/caller.rs", "helper").is_empty(),
        "a cousin outside the parent module cannot"
    );
}

#[test]
fn pub_in_path_binds_inside_that_module_only() {
    let (resolver, resolution) = resolve_kept(&[
        ("pkg/src/schema.rs", "pub fn helper() -> i32 {\n    1\n}\n"),
        (
            "pkg/src/lib.rs",
            "pub mod schema;\npub mod sub;\npub mod outside;\npub(in crate::sub) use schema::helper;\n",
        ),
        (
            "pkg/src/sub.rs",
            "pub mod sibling;\n",
        ),
        (
            "pkg/src/sub/sibling.rs",
            "pub fn go() {\n    crate::helper();\n}\n",
        ),
        (
            "pkg/src/outside.rs",
            "pub fn go() {\n    crate::helper();\n}\n",
        ),
    ]);
    let sibling = call_files(&resolution, "pkg/src/sub/sibling.rs", "helper");
    assert_eq!(
        sibling,
        vec!["pkg/src/schema.rs"],
        "pub(in crate::sub) is visible under sub: {sibling:?}"
    );
    assert!(
        call_files(&resolution, "pkg/src/outside.rs", "helper").is_empty(),
        "a module the path does not name cannot see it"
    );
    assert_eq!(
        resolver.reexport_glob_cutoff(),
        None,
        "these fixtures are under the hop cap"
    );
}

/// Eight glob steps reach the declaration. The ninth is past
/// `REEXPORT_CHAIN_MAX_DEPTH` and records nothing. Depth exhaustion is not
/// a cutoff; the hop cap is.
#[test]
fn a_restricted_glob_chain_stops_at_the_depth_cap_without_a_cutoff() {
    let mut files: Vec<(String, String)> = Vec::new();
    files.push((
        "pkg/src/m0.rs".to_string(),
        "pub(crate) fn item() -> i32 {\n    1\n}\n".to_string(),
    ));
    for step in 1..=9 {
        files.push((
            format!("pkg/src/m{step}.rs"),
            format!("pub(crate) use m{}::*;\n", step - 1),
        ));
    }
    files.push((
        "pkg/src/lib.rs".to_string(),
        "pub fn go() {\n    crate::m8::item();\n    crate::m9::item();\n}\n".to_string(),
    ));
    let borrowed: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect();
    let (resolver, resolution) = resolve_kept(&borrowed);
    let bound = call_files(&resolution, "pkg/src/lib.rs", "item");
    assert_eq!(
        bound,
        vec!["pkg/src/m0.rs"],
        "the eighth glob still reaches the declaration, and the ninth adds no second edge: {bound:?}\n\
         chains: {:?}",
        resolution.reexport_chains
    );
    assert_eq!(
        resolver.reexport_glob_cutoff(),
        None,
        "stopping at depth is not the hop-cap cutoff"
    );
}

#[test]
fn a_grouped_pub_crate_use_binds_each_name() {
    let (_, resolution) = resolve(&[
        (
            "pkg/src/schema.rs",
            "pub fn stamp() -> i32 {\n    1\n}\npub fn other() -> i32 {\n    2\n}\n",
        ),
        (
            "pkg/src/lib.rs",
            "pub mod schema;\npub(crate) use schema::{stamp, other};\n",
        ),
        (
            "pkg/src/caller.rs",
            "use crate::stamp;\nuse crate::other;\npub fn go() {\n    stamp();\n    other();\n}\n",
        ),
    ]);
    assert_eq!(
        call_files(&resolution, "pkg/src/caller.rs", "stamp"),
        vec!["pkg/src/schema.rs"]
    );
    assert_eq!(
        call_files(&resolution, "pkg/src/caller.rs", "other"),
        vec!["pkg/src/schema.rs"]
    );
    assert!(resolution.reexport_chains.is_empty());
}

#[test]
fn a_renamed_pub_crate_use_binds_the_alias_to_the_source() {
    let (_, resolution) = resolve(&[
        ("pkg/src/schema.rs", "pub fn stamp() -> i32 {\n    1\n}\n"),
        (
            "pkg/src/lib.rs",
            "pub mod schema;\npub(crate) use schema::stamp as mark;\n",
        ),
        (
            "pkg/src/caller.rs",
            "use crate::mark;\npub fn go() {\n    mark();\n}\n",
        ),
    ]);
    assert_eq!(
        call_files(&resolution, "pkg/src/caller.rs", "stamp"),
        vec!["pkg/src/schema.rs"],
        "the alias asks the declaring file for the original name"
    );
    assert_eq!(chain(&resolution, "pkg/src/lib.rs::mark"), None);
}

/// `use missing::thing` does not compile, so a glob in the same file must not
/// supply `thing` in its place.
#[test]
fn an_unresolved_explicit_pub_crate_use_blocks_a_glob() {
    let (_, resolution) = resolve(&[
        ("pkg/src/b.rs", "pub(crate) fn thing() -> i32 {\n    2\n}\n"),
        (
            "pkg/src/lib.rs",
            "pub(crate) use missing::thing;\npub(crate) use b::*;\n",
        ),
        (
            "pkg/src/caller.rs",
            "pub fn go() {\n    crate::thing();\n}\n",
        ),
    ]);
    assert!(
        call_files(&resolution, "pkg/src/caller.rs", "thing").is_empty(),
        "the explicit use owns the name even though its module is not indexed"
    );
}

/// A `src/bin` target is its own compilation crate. Its `pub(crate)` name is
/// visible to a module of that binary and not to the library.
#[test]
fn a_bin_target_sees_its_own_pub_crate_name_and_not_the_librarys() {
    let (_, resolution) = resolve(&[
        (
            "pkg/src/lib.rs",
            "pub fn go() {\n    crate::bin::tool::stamp();\n}\n",
        ),
        ("pkg/src/bin/tool.rs", "pub(crate) use helper::stamp;\n"),
        (
            "pkg/src/bin/tool/helper.rs",
            "pub(crate) fn stamp() -> i32 {\n    1\n}\n",
        ),
        (
            "pkg/src/bin/tool/caller.rs",
            "pub fn go() {\n    super::stamp();\n}\n",
        ),
    ]);
    assert_eq!(
        call_files(&resolution, "pkg/src/bin/tool/caller.rs", "stamp"),
        vec!["pkg/src/bin/tool/helper.rs"],
        "modules of one binary share its pub(crate) surface"
    );
    assert!(
        call_files(&resolution, "pkg/src/lib.rs", "stamp").is_empty(),
        "the library cannot call the binary's pub(crate) name"
    );
}

/// `pub(crate) use child::*` publishes `child`'s module `point` inside the
/// crate. The public module-glob map stays empty, so another crate's
/// `pkg::point` does not walk through it.
#[test]
fn a_pub_crate_glob_is_a_module_path_inside_the_crate_only() {
    let (_, resolution) = resolve(&[
        ("pkg/src/lib.rs", "pub(crate) use child::*;\n"),
        ("pkg/src/child.rs", "pub mod point;\n"),
        (
            "pkg/src/child/point.rs",
            "pub(crate) fn stamp() -> i32 {\n    1\n}\n",
        ),
        (
            "pkg/src/caller.rs",
            "pub fn go() {\n    crate::point::stamp();\n}\n",
        ),
        (
            "other/src/lib.rs",
            "pub fn go() {\n    pkg::point::stamp();\n}\n",
        ),
    ]);
    assert_eq!(
        call_files(&resolution, "pkg/src/caller.rs", "stamp"),
        vec!["pkg/src/child/point.rs"],
        "crate::point walks the restricted glob to the child module"
    );
    assert!(
        call_files(&resolution, "other/src/lib.rs", "stamp").is_empty(),
        "another crate does not walk a pub(crate) module glob"
    );
    assert_eq!(chain(&resolution, "pkg/src/lib.rs::point"), None);
    assert_eq!(chain(&resolution, "pkg/src/lib.rs::stamp"), None);
}

/// `pub use inner::*;` re-exports a `pub(crate)` item at the item's own
/// visibility, so a caller inside the crate reaches it through the root. The
/// public chain stays empty and an outside crate still cannot name it.
#[test]
fn a_pub_use_glob_of_a_pub_crate_item_binds_inside_the_crate_only() {
    let (_, resolution) = resolve(&[
        (
            "pkg/src/lib.rs",
            "pub mod inner;\npub mod a;\npub use inner::*;\n",
        ),
        (
            "pkg/src/inner.rs",
            "pub(crate) fn shut() -> i32 {\n    1\n}\n",
        ),
        ("pkg/src/a.rs", "pub fn go() {\n    crate::shut();\n}\n"),
        ("other/src/lib.rs", "pub fn go() {\n    pkg::shut();\n}\n"),
    ]);
    assert_eq!(
        call_files(&resolution, "pkg/src/a.rs", "shut"),
        vec!["pkg/src/inner.rs"],
        "crate::shut() resolves inside the crate: {:?}",
        resolution.reexport_chains
    );
    assert_eq!(chain(&resolution, "pkg/src/lib.rs::shut"), None);
    assert!(
        call_files(&resolution, "other/src/lib.rs", "shut").is_empty(),
        "an outside crate cannot name the pub(crate) item"
    );
}

/// The same demotion for `pub(super)`: the glob republishes the name inside the
/// item's parent module and nowhere else.
#[test]
fn a_pub_use_glob_of_a_pub_super_item_binds_inside_the_parent_tree_only() {
    let (_, resolution) = resolve(&[
        ("pkg/src/lib.rs", "pub mod sub;\npub mod other;\n"),
        (
            "pkg/src/sub/mod.rs",
            "pub mod inner;\npub mod sibling;\npub use inner::*;\n",
        ),
        (
            "pkg/src/sub/inner.rs",
            "pub(super) fn shut() -> i32 {\n    1\n}\n",
        ),
        (
            "pkg/src/sub/sibling.rs",
            "pub fn go() {\n    super::shut();\n}\n",
        ),
        (
            "pkg/src/other.rs",
            "pub fn go() {\n    crate::sub::shut();\n}\n",
        ),
    ]);
    assert_eq!(
        call_files(&resolution, "pkg/src/sub/sibling.rs", "shut"),
        vec!["pkg/src/sub/inner.rs"],
        "a module under the parent sees the name"
    );
    assert!(
        call_files(&resolution, "pkg/src/other.rs", "shut").is_empty(),
        "a module outside the parent does not"
    );
}

/// `for_durable_store` drops `source_code`, so an item header read from source
/// binds in a cold build and not after a reload. A struct has no `signature`;
/// the two builds must still agree.
#[test]
fn a_reloaded_extraction_binds_the_same_edges_as_a_cold_one() {
    let files: &[(&str, &str)] = &[
        (
            "pkg/src/lib.rs",
            "pub mod inner;\npub mod a;\npub(crate) use inner::Gadget;\npub(crate) use inner::make;\n",
        ),
        (
            "pkg/src/inner.rs",
            "pub(crate) struct Gadget;\nimpl Gadget {\n    pub fn new() -> Gadget {\n        Gadget\n    }\n}\npub(crate) fn make() -> i32 {\n    1\n}\n",
        ),
        (
            "pkg/src/a.rs",
            "pub fn go() {\n    crate::Gadget::new();\n    crate::make();\n}\n",
        ),
    ];
    let cold: Vec<Extraction> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let durable: Vec<Extraction> = cold.iter().map(Extraction::for_durable_store).collect();
    let edges = |extractions: &[Extraction]| {
        let mut resolver = Resolver::new();
        resolver.index_extractions(extractions);
        let resolution = resolver.resolve_all(extractions).unwrap();
        let mut rows: Vec<String> = resolution
            .edges
            .iter()
            .map(|edge| format!("{edge:?}"))
            .collect();
        rows.sort();
        (rows, resolution)
    };
    let (cold_rows, cold_resolution) = edges(&cold);
    let (durable_rows, durable_resolution) = edges(&durable);
    assert_eq!(
        cold_rows, durable_rows,
        "a reloaded extraction must bind what a cold one binds"
    );
    for resolution in [&cold_resolution, &durable_resolution] {
        assert_eq!(
            call_files(resolution, "pkg/src/a.rs", "make"),
            vec!["pkg/src/inner.rs"],
            "a pub(crate) fn header survives the reload in its signature"
        );
        assert!(
            resolution
                .edges
                .iter()
                .any(|edge| edge.edge_kind == EdgeKind::Calls
                    && edge.source_file == "pkg/src/a.rs"
                    && edge.target_symbol == "pkg/src/inner.rs::Gadget.new"),
            "a struct with no retained header is read as crate-confined in both builds"
        );
    }
}

fn resolve_with_manifest(
    files: &[(&str, &str)],
    dir: &str,
    names: &[&str],
    lib_path: Option<&str>,
) -> (Vec<Extraction>, ResolutionResult) {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_project_manifests(&devmap_extract::ProjectManifests {
        rust_crates: vec![devmap_extract::RustCrateManifest {
            dir: dir.to_string(),
            names: names.iter().map(|name| name.to_string()).collect(),
            lib_path: lib_path.map(str::to_string),
            bin_paths: Vec::new(),
            dependencies: Vec::new(),
        }],
        ..Default::default()
    });
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    (extractions, resolution)
}

/// A package at the repository root has no `src` ancestor for `tests/it.rs`,
/// so the root fell back to the literal `src` and the integration test shared
/// the library's compilation crate. It is a separate crate and cannot import
/// the library's `pub(crate)` re-export.
#[test]
fn an_integration_test_does_not_see_the_librarys_pub_crate_names() {
    let (_, resolution) = resolve_with_manifest(
        &[
            (
                "src/lib.rs",
                "mod helpers;\nmod user;\npub(crate) use helpers::helper as aid;\n",
            ),
            ("src/helpers.rs", "pub fn helper() -> i32 {\n    1\n}\n"),
            (
                "src/user.rs",
                "use crate::aid;\npub fn go() {\n    aid();\n}\n",
            ),
            (
                "tests/it.rs",
                "use crate::aid;\n#[test]\nfn t() {\n    aid();\n}\n",
            ),
            (
                "examples/demo.rs",
                "use crate::aid;\nfn main() {\n    aid();\n}\n",
            ),
            (
                "benches/b.rs",
                "use crate::aid;\nfn main() {\n    aid();\n}\n",
            ),
            ("build.rs", "use crate::aid;\nfn main() {\n    aid();\n}\n"),
        ],
        "",
        &["mycrate"],
        None,
    );
    assert_eq!(
        call_files(&resolution, "src/user.rs", "helper"),
        vec!["src/helpers.rs"],
        "the library imports its own pub(crate) name"
    );
    for caller in [
        "tests/it.rs",
        "examples/demo.rs",
        "benches/b.rs",
        "build.rs",
    ] {
        assert!(
            call_files(&resolution, caller, "helper").is_empty(),
            "{caller} is its own crate and cannot import a pub(crate) name"
        );
    }
}

/// `src/cli.rs` declared by `main.rs` is a module of the binary, not of the
/// library that sits beside it. A module both roots declare is in both.
#[test]
fn a_binary_module_is_keyed_by_the_root_that_declares_it() {
    let (_, resolution) = resolve(&[
        ("pkg/src/lib.rs", "pub mod api;\npub mod shared;\n"),
        ("pkg/src/main.rs", "mod cli;\nmod cmd;\nmod shared;\n"),
        (
            "pkg/src/cli.rs",
            "mod inner;\npub(crate) use inner::run as run_cli;\n",
        ),
        ("pkg/src/cli/inner.rs", "pub fn run() -> i32 {\n    1\n}\n"),
        (
            "pkg/src/cmd.rs",
            "use crate::cli::run_cli;\npub fn go() {\n    run_cli();\n}\n",
        ),
        (
            "pkg/src/api.rs",
            "use crate::cli::run_cli;\nuse crate::shared::mark;\npub fn go() {\n    run_cli();\n    mark();\n}\n",
        ),
        (
            "pkg/src/shared.rs",
            "mod leaf;\npub(crate) use leaf::stamp as mark;\n",
        ),
        ("pkg/src/shared/leaf.rs", "pub fn stamp() -> i32 {\n    2\n}\n"),
    ]);
    assert_eq!(
        call_files(&resolution, "pkg/src/cmd.rs", "run"),
        vec!["pkg/src/cli/inner.rs"],
        "a module of the binary imports the binary's pub(crate) name"
    );
    assert!(
        call_files(&resolution, "pkg/src/api.rs", "run").is_empty(),
        "the library cannot import a module only the binary declares"
    );
    assert_eq!(
        call_files(&resolution, "pkg/src/api.rs", "stamp"),
        vec!["pkg/src/shared/leaf.rs"],
        "a module both roots declare is visible from the library"
    );
}

/// `pub use items::*;` over a `pub(crate)` enum: the enum has no `signature`,
/// so its header is not retained. The glob still brings the name into the
/// crate, in a cold build and a reloaded one alike.
#[test]
fn a_pub_use_glob_of_a_headerless_pub_crate_item_binds_in_both_builds() {
    let files: &[(&str, &str)] = &[
        (
            "pkg/src/lib.rs",
            "pub mod items;\npub mod a;\npub use items::*;\n",
        ),
        (
            "pkg/src/items.rs",
            "pub(crate) enum Action {\n    Run,\n}\nimpl Action {\n    pub fn run() -> i32 {\n        1\n    }\n}\n",
        ),
        (
            "pkg/src/a.rs",
            "use crate::Action;\npub fn go() {\n    Action::run();\n}\n",
        ),
    ];
    let cold: Vec<Extraction> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let durable: Vec<Extraction> = cold.iter().map(Extraction::for_durable_store).collect();
    for extractions in [&cold, &durable] {
        let mut resolver = Resolver::new();
        resolver.index_extractions(extractions);
        let resolution = resolver.resolve_all(extractions).unwrap();
        assert_eq!(
            call_files(&resolution, "pkg/src/a.rs", "Action.run"),
            vec!["pkg/src/items.rs"],
            "the crate reaches the glob-published pub(crate) enum"
        );
    }
}

/// A manifest that puts the source root at the package directory
/// (`[lib] path = "lib.rs"`) makes `pkg/tests/it.rs` a file under that root.
/// It is still a crate of its own, so the library's `pub(crate)` re-export is
/// not one it can import.
#[test]
fn a_package_dir_source_root_keeps_tests_out_of_the_librarys_crate() {
    let (_, resolution) = resolve_with_manifest(
        &[
            (
                "pkg/lib.rs",
                "mod helpers;\nmod user;\npub(crate) use helpers::helper as aid;\n",
            ),
            ("pkg/helpers.rs", "pub fn helper() -> i32 {\n    1\n}\n"),
            (
                "pkg/user.rs",
                "use crate::aid;\npub fn go() {\n    aid();\n}\n",
            ),
            (
                "pkg/tests/it.rs",
                "use crate::aid;\n#[test]\nfn t() {\n    aid();\n}\n",
            ),
            (
                "pkg/examples/demo.rs",
                "use crate::aid;\nfn main() {\n    aid();\n}\n",
            ),
            (
                "pkg/build.rs",
                "use crate::aid;\nfn main() {\n    aid();\n}\n",
            ),
        ],
        "pkg",
        &["pkg"],
        Some("pkg/lib.rs"),
    );
    assert_eq!(
        call_files(&resolution, "pkg/user.rs", "helper"),
        vec!["pkg/helpers.rs"],
        "a module of the library imports the library's pub(crate) name"
    );
    for caller in ["pkg/tests/it.rs", "pkg/examples/demo.rs", "pkg/build.rs"] {
        assert!(
            call_files(&resolution, caller, "helper").is_empty(),
            "{caller} is a crate of its own and cannot import a pub(crate) name"
        );
    }
}

/// A glob publishes a file-level declaration, never a method. `pub use
/// traversal::*` puts a method named `reason` on the crate root's chain map, and
/// a `pub(crate) use crate::*` facade must not carry it on as an importable
/// name.
#[test]
fn a_restricted_glob_does_not_carry_a_method_as_an_importable_name() {
    let (_, resolution) = resolve(&[
        (
            "pkg/src/lib.rs",
            "pub mod traversal;\npub mod mid;\npub mod facade;\npub mod third;\n",
        ),
        (
            "pkg/src/traversal.rs",
            "pub struct Report;\nimpl Report {\n    pub fn reason(&self) -> i32 {\n        1\n    }\n}\n",
        ),
        ("pkg/src/mid.rs", "pub use crate::traversal::*;\n"),
        ("pkg/src/facade.rs", "pub(crate) use crate::mid::*;\n"),
        (
            "pkg/src/third.rs",
            "use crate::facade::reason;\npub fn t() {\n    reason();\n}\n",
        ),
    ]);
    assert!(
        call_files(&resolution, "pkg/src/third.rs", "reason").is_empty(),
        "a method is not a name a use can import"
    );
}

/// A file that publishes `name` through `pub use crate::b::*` and also names it
/// in `pub(crate) use crate::a::name` has two answers for it, and a caller's
/// scope and namespace decide which. Neither is published: a direct importer and
/// one reading through a second restricted re-export are both left unbound,
/// where either `a` or `b` would be a guess.
#[test]
fn a_restricted_use_and_a_public_glob_of_one_name_abstain() {
    let (_, resolution) = resolve(&[
        (
            "pkg/src/lib.rs",
            "pub mod a;\npub mod b;\npub mod facade;\npub mod facade2;\npub mod user;\npub mod user0;\n",
        ),
        ("pkg/src/a.rs", "pub fn name() -> i32 {\n    1\n}\n"),
        ("pkg/src/b.rs", "pub fn name() -> i32 {\n    2\n}\n"),
        (
            "pkg/src/facade.rs",
            "pub use crate::b::*;\npub(crate) use crate::a::name;\n",
        ),
        ("pkg/src/facade2.rs", "pub(crate) use crate::facade::name;\n"),
        (
            "pkg/src/user.rs",
            "use crate::facade2::name;\npub fn go() -> i32 {\n    name()\n}\n",
        ),
        (
            "pkg/src/user0.rs",
            "use crate::facade::name;\npub fn go0() -> i32 {\n    name()\n}\n",
        ),
    ]);
    assert!(
        call_files(&resolution, "pkg/src/user.rs", "name").is_empty(),
        "two restricted hops over a collision bind neither source"
    );
    assert!(
        call_files(&resolution, "pkg/src/user0.rs", "name").is_empty(),
        "one hop over a collision binds neither source"
    );
    assert_eq!(chain(&resolution, "pkg/src/facade.rs::name"), None);
}

/// The extractor records no inline-module scope for a `use`, so a
/// `pub(crate) use` inside `mod inner { … }` looks like one at the file root.
/// With a public glob publishing the same name, that collision abstains rather
/// than letting the inner use take the name from the glob.
#[test]
fn an_inline_module_use_and_a_public_glob_of_one_name_abstain() {
    let (_, resolution) = resolve(&[
        (
            "pkg/src/lib.rs",
            "pub mod a;\npub mod b;\npub mod facade;\npub mod user;\n",
        ),
        ("pkg/src/a.rs", "pub fn name() -> i32 {\n    1\n}\n"),
        ("pkg/src/b.rs", "pub fn name() -> i32 {\n    2\n}\n"),
        (
            "pkg/src/facade.rs",
            "pub use crate::b::*;\nmod inner {\n    pub(crate) use crate::a::name;\n}\n",
        ),
        (
            "pkg/src/user.rs",
            "use crate::facade::name;\npub fn go() -> i32 {\n    name()\n}\n",
        ),
    ]);
    assert!(
        call_files(&resolution, "pkg/src/user.rs", "name").is_empty(),
        "the inner use is not the file root's answer, and neither is the glob's"
    );
}

/// A struct and a function share an identifier in different namespaces. The
/// restricted `use` of the struct beside a glob that brings in the function must
/// not send a `Name()` call to the struct.
#[test]
fn a_restricted_use_of_a_struct_beside_a_glob_fn_of_the_same_name_abstains() {
    let (_, resolution) = resolve(&[
        (
            "pkg/src/lib.rs",
            "pub mod a;\npub mod b;\npub mod facade;\npub mod user;\n",
        ),
        ("pkg/src/a.rs", "pub struct Name {\n    pub x: i32,\n}\n"),
        ("pkg/src/b.rs", "pub fn Name() -> i32 {\n    2\n}\n"),
        (
            "pkg/src/facade.rs",
            "pub use crate::b::*;\npub(crate) use crate::a::Name;\n",
        ),
        (
            "pkg/src/user.rs",
            "use crate::facade::Name;\npub fn go() -> i32 {\n    Name()\n}\n",
        ),
    ]);
    assert!(
        call_files(&resolution, "pkg/src/user.rs", "Name").is_empty(),
        "the struct is not what `Name()` calls, and the glob's fn is not certain"
    );
}

/// A module and a function share an identifier. Which one a caller means is not
/// decidable from the `use`, so the collision abstains; this gives up the true
/// edge to the glob's function.
#[test]
fn a_restricted_use_of_a_module_beside_a_glob_fn_of_the_same_name_abstains() {
    let (_, resolution) = resolve(&[
        (
            "pkg/src/lib.rs",
            "pub mod a;\npub mod b;\npub mod facade;\npub mod user;\n",
        ),
        ("pkg/src/a.rs", "pub mod foo;\n"),
        ("pkg/src/a/foo.rs", "pub fn deep() -> i32 {\n    1\n}\n"),
        ("pkg/src/b.rs", "pub fn foo() -> i32 {\n    2\n}\n"),
        (
            "pkg/src/facade.rs",
            "pub use crate::b::*;\npub(crate) use crate::a::foo;\n",
        ),
        (
            "pkg/src/user.rs",
            "use crate::facade::foo;\npub fn go() -> i32 {\n    foo()\n}\n",
        ),
    ]);
    assert!(
        call_files(&resolution, "pkg/src/user.rs", "foo").is_empty(),
        "a collision binds neither the module's nor the glob's name"
    );
}

/// A `pub(in …)` the index cannot place still names the identifier. It
/// collides with the public glob the same way a resolvable one does.
#[test]
fn an_unplaceable_pub_in_use_and_a_public_glob_of_one_name_abstain() {
    let (_, resolution) = resolve(&[
        (
            "pkg/src/lib.rs",
            "pub mod a;\npub mod b;\npub mod facade;\npub mod user;\n",
        ),
        ("pkg/src/a.rs", "pub fn name() -> i32 {\n    1\n}\n"),
        ("pkg/src/b.rs", "pub fn name() -> i32 {\n    2\n}\n"),
        (
            "pkg/src/facade.rs",
            "pub use crate::b::*;\npub(in crate::missing) use crate::a::name;\n",
        ),
        (
            "pkg/src/user.rs",
            "use crate::facade::name;\npub fn go() -> i32 {\n    name()\n}\n",
        ),
    ]);
    assert!(
        call_files(&resolution, "pkg/src/user.rs", "name").is_empty(),
        "an unresolvable restriction does not hand the name to the glob"
    );
}

/// A public glob and a restricted glob that publish one name from two items
/// leave the name with no source: Rust rejects the use, so neither is recorded.
#[test]
fn a_public_and_a_restricted_glob_of_one_name_stay_unbound() {
    let (_, resolution) = resolve(&[
        (
            "pkg/src/lib.rs",
            "pub mod a;\npub mod b;\npub mod caller;\npub use a::*;\npub(crate) use b::*;\n",
        ),
        ("pkg/src/a.rs", "pub(crate) fn x() -> i32 {\n    1\n}\n"),
        ("pkg/src/b.rs", "pub(crate) fn x() -> i32 {\n    2\n}\n"),
        ("pkg/src/caller.rs", "pub fn go() {\n    crate::x();\n}\n"),
    ]);
    assert!(
        call_files(&resolution, "pkg/src/caller.rs", "x").is_empty(),
        "two sources, no name"
    );
}

/// The collision rule holds for a restricted glob as it does for a public one:
/// `mod inner { pub(crate) use crate::a::name; }` reads like a root-level use
/// of `name`, and the `pub(crate) use crate::b::*;` beside it also publishes it.
#[test]
fn an_inline_module_use_and_a_restricted_glob_of_one_name_abstain() {
    let (_, resolution) = resolve(&[
        (
            "pkg/src/lib.rs",
            "pub mod a;\npub mod b;\npub mod facade;\npub mod user;\n",
        ),
        ("pkg/src/a.rs", "pub fn name() -> i32 {\n    1\n}\n"),
        ("pkg/src/b.rs", "pub fn name() -> i32 {\n    2\n}\n"),
        (
            "pkg/src/facade.rs",
            "pub(crate) use crate::b::*;\nmod inner {\n    pub(crate) use crate::a::name;\n}\n",
        ),
        (
            "pkg/src/user.rs",
            "use crate::facade::name;\npub fn go() -> i32 {\n    name()\n}\n",
        ),
    ]);
    assert!(
        call_files(&resolution, "pkg/src/user.rs", "name").is_empty(),
        "neither the inner use nor the restricted glob owns the name"
    );
}

/// A struct and a fn share an identifier; the restricted glob brings the fn and
/// a restricted use names the struct. `Name()` is not a call of the struct.
#[test]
fn a_restricted_use_of_a_struct_beside_a_restricted_glob_fn_abstains() {
    let (_, resolution) = resolve(&[
        (
            "pkg/src/lib.rs",
            "pub mod a;\npub mod b;\npub mod facade;\npub mod user;\n",
        ),
        ("pkg/src/a.rs", "pub struct Name {\n    pub x: i32,\n}\n"),
        ("pkg/src/b.rs", "pub fn Name() -> i32 {\n    2\n}\n"),
        (
            "pkg/src/facade.rs",
            "pub(crate) use crate::b::*;\npub(crate) use crate::a::Name;\n",
        ),
        (
            "pkg/src/user.rs",
            "use crate::facade::Name;\npub fn go() -> i32 {\n    Name()\n}\n",
        ),
    ]);
    assert!(
        call_files(&resolution, "pkg/src/user.rs", "Name").is_empty(),
        "the struct is not what `Name()` calls, and the glob's fn is not certain"
    );
}

/// A re-export over a name that collided has no source to follow, whichever
/// kind of glob caused the collision.
#[test]
fn a_re_export_over_a_collided_name_binds_nothing() {
    for glob in ["pub use crate::b::*;", "pub(crate) use crate::b::*;"] {
        let facade = format!("{glob}\npub(crate) use crate::a::name;\n");
        let (_, resolution) = resolve(&[
            (
                "pkg/src/lib.rs",
                "pub mod a;\npub mod b;\npub mod facade;\npub mod facade2;\npub mod user;\n",
            ),
            ("pkg/src/a.rs", "pub fn name() -> i32 {\n    1\n}\n"),
            ("pkg/src/b.rs", "pub fn name() -> i32 {\n    2\n}\n"),
            ("pkg/src/facade.rs", facade.as_str()),
            ("pkg/src/facade2.rs", "pub use crate::facade::name;\n"),
            (
                "pkg/src/user.rs",
                "use crate::facade2::name;\npub fn go() -> i32 {\n    name()\n}\n",
            ),
        ]);
        assert!(
            call_files(&resolution, "pkg/src/user.rs", "name").is_empty(),
            "{glob}: a re-export of a collided name has no source"
        );
        assert_eq!(
            chain(&resolution, "pkg/src/facade2.rs::name"),
            None,
            "{glob}"
        );
    }
}

/// A restricted glob that brings in a module and a restricted `use` that names
/// the same identifier give a path through the glob two answers.
#[test]
fn a_restricted_use_beside_a_restricted_module_glob_abstains() {
    let (_, resolution) = resolve(&[
        (
            "pkg/src/lib.rs",
            "pub mod child;\npub mod other;\npub mod caller;\npub(crate) use crate::child::*;\npub(crate) use crate::other::point;\n",
        ),
        ("pkg/src/child.rs", "pub mod point;\n"),
        (
            "pkg/src/child/point.rs",
            "pub(crate) fn stamp() -> i32 {\n    1\n}\n",
        ),
        ("pkg/src/other.rs", "pub mod point;\n"),
        (
            "pkg/src/other/point.rs",
            "pub(crate) fn stamp() -> i32 {\n    2\n}\n",
        ),
        (
            "pkg/src/caller.rs",
            "pub fn go() {\n    crate::point::stamp();\n}\n",
        ),
    ]);
    assert!(
        call_files(&resolution, "pkg/src/caller.rs", "stamp").is_empty(),
        "the glob and the explicit use both name `point`"
    );
}

/// A `pub use self::entry::*;` re-export of a `pub const` (the exact
/// `treesitter::DEFAULT_PARSE_BUDGET` / `entry.rs` shape in this repo) binds
/// both qualified references (`treesitter::DEFAULT_PARSE_BUDGET` and
/// `crate::treesitter::DEFAULT_PARSE_BUDGET`) to the declaring file.
#[test]
fn a_glob_reexport_of_a_pub_const_binds_qualified_references() {
    let (_, resolution) = resolve(&[
        ("pkg/src/lib.rs", "pub mod treesitter;\npub mod caller;\n"),
        (
            "pkg/src/treesitter.rs",
            "mod entry;\npub use self::entry::*;\n",
        ),
        (
            "pkg/src/treesitter/entry.rs",
            "pub const DEFAULT_PARSE_BUDGET: usize = 5000;\n",
        ),
        (
            "pkg/src/caller.rs",
            "use crate::treesitter;\npub fn budget_a() -> usize { treesitter::DEFAULT_PARSE_BUDGET }\npub fn budget_b() -> usize { crate::treesitter::DEFAULT_PARSE_BUDGET }\n",
        ),
    ]);
    let refs: Vec<(&str, &str)> = resolution
        .edges
        .iter()
        .filter(|edge| {
            edge.edge_kind == EdgeKind::References
                && edge.source_file == "pkg/src/caller.rs"
                && edge.target_symbol.ends_with("::DEFAULT_PARSE_BUDGET")
        })
        .map(|edge| (edge.target_file.as_str(), edge.target_symbol.as_str()))
        .collect();
    assert_eq!(
        refs,
        vec![
            ("pkg/src/treesitter/entry.rs", "pkg/src/treesitter/entry.rs::DEFAULT_PARSE_BUDGET"),
            ("pkg/src/treesitter/entry.rs", "pkg/src/treesitter/entry.rs::DEFAULT_PARSE_BUDGET"),
        ],
        "both qualified references should bind to the declaring entry.rs const; got refs={refs:?}, edges={:?}",
        resolution.edges
    );
}
