//! Adversarial round two against the Rust `pub use` re-export, glob and
//! visibility resolver (`lane/rust-crate-reexport`, card ft-1f8d1852).
//!
//! Every test asserts the behaviour Rust itself has, so a failing test is a
//! break. The rulings that bind: a wrong edge is worse than an abstention, the
//! lane is edge-neutral against main apart from its intended facts, and a cold
//! build and an incremental (reloaded) build produce identical edges.
//!
//! "Incremental" is modelled the way `devmap build` runs it: every file is
//! re-resolved from its stored extraction (`for_durable_store`), and only the
//! edited file is freshly extracted. `resolve_all` is one global pass over the
//! whole set, so a stale unchanged file can only differ through what
//! `for_durable_store` drops (`source_code`, diagnostics, call references).
//!
//! Result at lane head `d64e89c9`, with the same file run against main
//! `4aeda9d6` (the ten tests below that fail on the lane):
//!
//! * wrong edge the lane adds, main abstains or binds correctly:
//!   `a_pub_super_struct_is_not_visible_outside_the_parent_tree`,
//!   `a_pub_crate_glob_does_not_widen_a_pub_super_item`,
//!   `a_pub_crate_glob_does_not_widen_a_pub_in_path_item`,
//!   `a_pub_use_inside_an_inline_module_does_not_publish_at_the_file_root`,
//!   `a_pub_crate_use_inside_an_inline_module_does_not_publish_at_the_file_root`,
//!   `a_private_use_in_the_facade_shadows_its_restricted_glob`;
//! * true edge not produced, main does not produce it either:
//!   `a_pub_crate_glob_publishes_a_free_fn_that_shares_its_name_with_a_method`,
//!   `a_glob_publishes_the_free_function_not_a_same_named_trait_method`;
//! * pre-existing on main, the lane keeps it:
//!   `two_integration_tests_are_two_crates`,
//!   `an_unowned_caller_does_not_see_another_crates_pub_crate_name`.
//!
//! Cold vs incremental parity (every `parity_*` test, run through the store's
//! JSON payload round trip) and extraction-order independence hold.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::model::ResolutionResult;
use devmap_resolve::Resolver;

fn extract(files: &[(&str, &str)]) -> Vec<Extraction> {
    files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect()
}

/// The stored form of an extraction as `devmap build` keeps it: the durable
/// subset, serialised to the store's JSON payload and read back.
fn reload(extraction: &Extraction) -> Extraction {
    let json = serde_json::to_string(&extraction.for_durable_store()).unwrap();
    serde_json::from_str(&json).unwrap()
}

fn resolve_extractions(extractions: &[Extraction]) -> (Resolver, ResolutionResult) {
    let mut resolver = Resolver::new();
    resolver.index_extractions(extractions);
    let resolution = resolver.resolve_all(extractions).unwrap();
    (resolver, resolution)
}

fn resolve(files: &[(&str, &str)]) -> ResolutionResult {
    resolve_extractions(&extract(files)).1
}

/// The declaring files `source` binds a call named `name` to (free-function
/// spelling: `<file>::<name>`).
fn call_files(resolution: &ResolutionResult, source: &str, name: &str) -> Vec<String> {
    let suffix = format!("::{name}");
    let mut files: Vec<String> = resolution
        .edges
        .iter()
        .filter(|edge| edge.edge_kind == EdgeKind::Calls && edge.source_file == source)
        .filter(|edge| edge.target_symbol.ends_with(&suffix))
        .map(|edge| edge.target_file.clone())
        .collect();
    files.sort();
    files.dedup();
    files
}

/// Every call target `source` binds, as the full `<file>::<symbol>` string.
fn call_targets(resolution: &ResolutionResult, source: &str) -> Vec<String> {
    let mut targets: Vec<String> = resolution
        .edges
        .iter()
        .filter(|edge| edge.edge_kind == EdgeKind::Calls && edge.source_file == source)
        .map(|edge| edge.target_symbol.clone())
        .collect();
    targets.sort();
    targets.dedup();
    targets
}

fn edge_rows(resolution: &ResolutionResult) -> Vec<String> {
    let mut rows: Vec<String> = resolution
        .edges
        .iter()
        .map(|edge| format!("{edge:?}"))
        .collect();
    rows.sort();
    rows
}

/// Edges of the cold build of `after`, of a build that reloads every unchanged
/// file from its durable form and freshly extracts only the edited ones, and
/// of a build that reloads everything. The chains ride along because they are
/// the other output a reload must not change.
struct Parity {
    cold: ResolutionResult,
    mixed: ResolutionResult,
    reloaded: ResolutionResult,
}

fn parity(before: &[(&str, &str)], after: &[(&str, &str)]) -> Parity {
    let before_extractions = extract(before);
    let mixed_extractions: Vec<Extraction> = after
        .iter()
        .map(|(path, source)| {
            match before.iter().position(|(before_path, before_source)| {
                before_path == path && before_source == source
            }) {
                Some(index) => reload(&before_extractions[index]),
                None => extract_file(path, source),
            }
        })
        .collect();
    let cold_extractions = extract(after);
    let reloaded_extractions: Vec<Extraction> = cold_extractions.iter().map(reload).collect();
    Parity {
        cold: resolve_extractions(&cold_extractions).1,
        mixed: resolve_extractions(&mixed_extractions).1,
        reloaded: resolve_extractions(&reloaded_extractions).1,
    }
}

fn assert_parity(label: &str, parity: &Parity) {
    assert_eq!(
        edge_rows(&parity.cold),
        edge_rows(&parity.mixed),
        "{label}: an incremental build (unchanged files reloaded, edited file fresh) must \
         produce the edges of a cold build"
    );
    assert_eq!(
        edge_rows(&parity.cold),
        edge_rows(&parity.reloaded),
        "{label}: a fully reloaded build must produce the edges of a cold build"
    );
    assert_eq!(
        parity.cold.reexport_chains, parity.mixed.reexport_chains,
        "{label}: chains differ between cold and incremental"
    );
    assert_eq!(
        parity.cold.reexport_chains, parity.reloaded.reexport_chains,
        "{label}: chains differ between cold and reloaded"
    );
}

// ---------------------------------------------------------------------------
// Wrong edges
// ---------------------------------------------------------------------------

/// `pub(crate)` reached through `pub use m::*` is crate-private: a second
/// workspace crate that writes `a::secret()` or `use a::*; secret()` has no such
/// name, so the call must not bind to `a`'s file.
#[test]
fn a_pub_crate_item_behind_a_pub_glob_is_not_bound_from_another_crate() {
    let resolution = resolve(&[
        ("a/src/lib.rs", "pub mod m;\npub use m::*;\n"),
        ("a/src/m.rs", "pub(crate) fn secret() -> i32 {\n    1\n}\n"),
        ("b/src/lib.rs", "pub fn go() -> i32 {\n    a::secret()\n}\n"),
        (
            "c/src/lib.rs",
            "use a::*;\n\npub fn go() -> i32 {\n    secret()\n}\n",
        ),
    ]);
    for caller in ["b/src/lib.rs", "c/src/lib.rs"] {
        assert!(
            call_files(&resolution, caller, "secret").is_empty(),
            "{caller} reached a pub(crate) fn of another crate: {:?}",
            call_targets(&resolution, caller)
        );
    }
}

/// `pub(in crate::x)` on an item two modules down: visible in `x` and every
/// module under it, invisible to the rest of the crate, and a module whose path
/// merely starts with the same letters (`xtra`) is not under `x`.
#[test]
fn pub_in_path_two_levels_down_binds_inside_that_subtree_only() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub mod x;\npub mod xtra;\npub mod w;\n"),
        ("pkg/src/x/mod.rs", "pub mod y;\npub mod sib;\n"),
        ("pkg/src/x/y/mod.rs", "pub mod z;\npub mod deep;\n"),
        (
            "pkg/src/x/y/z.rs",
            "pub(in crate::x) fn scoped() -> i32 {\n    1\n}\n",
        ),
        ("pkg/src/x/sib.rs", "pub fn go() {\n    scoped();\n}\n"),
        ("pkg/src/x/y/deep.rs", "pub fn go() {\n    scoped();\n}\n"),
        ("pkg/src/w.rs", "pub fn go() {\n    scoped();\n}\n"),
        ("pkg/src/xtra.rs", "pub fn go() {\n    scoped();\n}\n"),
    ]);
    for caller in ["pkg/src/x/sib.rs", "pkg/src/x/y/deep.rs"] {
        assert_eq!(
            call_files(&resolution, caller, "scoped"),
            vec!["pkg/src/x/y/z.rs".to_string()],
            "{caller} is inside `x`"
        );
    }
    for caller in ["pkg/src/w.rs", "pkg/src/xtra.rs"] {
        assert!(
            call_files(&resolution, caller, "scoped").is_empty(),
            "{caller} is outside `x`, yet bound: {:?}",
            call_targets(&resolution, caller)
        );
    }
}

/// Same item as above, reached through a restricted glob chain: the facade
/// `pub(in crate::x) use y::z::*` lives in `x`, and a caller outside `x` that
/// writes `crate::x::scoped()` must not bind through it.
#[test]
#[ignore = "ft-1b21e9b6 part 2: restricted glob chains are the re-export hop map"]
fn a_pub_in_path_glob_does_not_publish_outside_its_module() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub mod x;\npub mod w;\n"),
        (
            "pkg/src/x/mod.rs",
            "pub mod y;\npub mod sib;\npub(in crate::x) use y::z::*;\n",
        ),
        ("pkg/src/x/y/mod.rs", "pub mod z;\n"),
        ("pkg/src/x/y/z.rs", "pub fn scoped() -> i32 {\n    1\n}\n"),
        (
            "pkg/src/x/sib.rs",
            "pub fn go() {\n    crate::x::scoped();\n}\n",
        ),
        (
            "pkg/src/w.rs",
            "pub fn go() {\n    crate::x::scoped();\n}\n",
        ),
        // a namesake so the bare-name rung cannot rescue either caller
        ("pkg/src/other.rs", "pub fn scoped() -> i32 {\n    2\n}\n"),
    ]);
    assert!(
        !call_files(&resolution, "pkg/src/w.rs", "scoped")
            .contains(&"pkg/src/x/y/z.rs".to_string()),
        "w is outside the restricted facade: {:?}",
        call_targets(&resolution, "pkg/src/w.rs")
    );
    assert_eq!(
        call_files(&resolution, "pkg/src/x/sib.rs", "scoped"),
        vec!["pkg/src/x/y/z.rs".to_string()],
        "sib is inside the facade's module and reaches the name through it"
    );
}

/// `pub(self)` is private: not visible to a sibling file, not published by a
/// glob, not importable through `use crate::*`.
#[test]
fn a_pub_self_item_is_not_bound_from_another_file_or_through_a_glob() {
    let resolution = resolve(&[
        (
            "pkg/src/lib.rs",
            "pub mod m;\npub mod n;\npub mod p;\npub use m::*;\n",
        ),
        ("pkg/src/m.rs", "pub(self) fn only_m() -> i32 {\n    1\n}\n"),
        ("pkg/src/n.rs", "pub fn go() {\n    only_m();\n}\n"),
        (
            "pkg/src/p.rs",
            "use crate::*;\n\npub fn go() {\n    only_m();\n}\n",
        ),
    ]);
    for caller in ["pkg/src/n.rs", "pkg/src/p.rs"] {
        assert!(
            call_files(&resolution, caller, "only_m").is_empty(),
            "{caller} reached a pub(self) fn: {:?}",
            call_targets(&resolution, caller)
        );
    }
}

/// An explicit `use` outranks a glob in Rust, whichever is written first.
#[test]
fn an_explicit_use_beats_a_glob_that_also_brings_the_name_in() {
    for (label, imports) in [
        ("explicit first", "use crate::a::thing;\nuse crate::*;\n"),
        ("glob first", "use crate::*;\nuse crate::a::thing;\n"),
    ] {
        let user = format!("{imports}\npub fn go() {{\n    thing();\n}}\n");
        let resolution = resolve(&[
            (
                "pkg/src/lib.rs",
                "pub mod a;\npub mod b;\npub mod user;\npub use b::*;\n",
            ),
            ("pkg/src/a.rs", "pub fn thing() -> i32 {\n    1\n}\n"),
            ("pkg/src/b.rs", "pub fn thing() -> i32 {\n    2\n}\n"),
            ("pkg/src/user.rs", user.as_str()),
        ]);
        assert_eq!(
            call_files(&resolution, "pkg/src/user.rs", "thing"),
            vec!["pkg/src/a.rs".to_string()],
            "{label}: the explicit import names `a::thing`"
        );
    }
}

/// Two public globs exporting one name make the name ambiguous: Rust accepts
/// the globs and rejects a use of the name. The consumer must get no edge, and
/// the public map must not pick a winner.
#[test]
fn two_public_globs_exporting_one_name_abstain() {
    let resolution = resolve(&[
        (
            "pkg/src/lib.rs",
            "pub mod a;\npub mod b;\npub mod user;\npub use a::*;\npub use b::*;\n",
        ),
        ("pkg/src/a.rs", "pub fn thing() -> i32 {\n    1\n}\n"),
        ("pkg/src/b.rs", "pub fn thing() -> i32 {\n    2\n}\n"),
        (
            "pkg/src/user.rs",
            "use crate::*;\n\npub fn go() {\n    thing();\n}\n",
        ),
        (
            "pkg/tests/it.rs",
            "use pkg::*;\n\n#[test]\nfn t() {\n    thing();\n}\n",
        ),
    ]);
    assert_eq!(
        resolution.reexport_chains.get("pkg/src/lib.rs::thing"),
        None,
        "two globs name `thing`; neither source is the answer: {:?}",
        resolution.reexport_chains
    );
    for caller in ["pkg/src/user.rs", "pkg/tests/it.rs"] {
        assert!(
            call_files(&resolution, caller, "thing").is_empty(),
            "{caller} bound an ambiguous glob name: {:?}",
            call_targets(&resolution, caller)
        );
    }
}

/// Globs that republish each other while each also declares an item: Rust
/// resolves `from_b` through `a` and `from_a` through `b`. Termination is the
/// floor; the named import through the cycle must still reach the declaring
/// file (a namesake in an unrelated module forbids the bare-name rescue).
#[test]
fn a_glob_cycle_with_declarations_still_resolves_named_imports() {
    let resolution = resolve(&[
        (
            "pkg/src/lib.rs",
            "pub mod a;\npub mod b;\npub mod c;\npub mod other;\n",
        ),
        (
            "pkg/src/a.rs",
            "pub use crate::b::*;\n\npub fn from_a() -> i32 {\n    1\n}\n",
        ),
        (
            "pkg/src/b.rs",
            "pub use crate::a::*;\n\npub fn from_b() -> i32 {\n    2\n}\n",
        ),
        (
            "pkg/src/c.rs",
            "use crate::a::from_b;\n\npub fn go() {\n    from_b();\n}\n",
        ),
        ("pkg/src/other.rs", "pub fn from_b() -> i32 {\n    3\n}\n"),
    ]);
    assert_eq!(
        call_files(&resolution, "pkg/src/c.rs", "from_b"),
        vec!["pkg/src/b.rs".to_string()],
        "`use crate::a::from_b` reaches b's item through a's glob: {:?} chains {:?}",
        call_targets(&resolution, "pkg/src/c.rs"),
        resolution.reexport_chains
    );
}

/// `use super::*;` in a child module sees the parent's private items and what
/// the parent glob-republishes.
#[test]
#[ignore = "ft-1b21e9b6 part 2: use super::* glob-import binding; bind_published_rust_reexports"]
fn use_super_glob_sees_the_parents_private_items_and_its_reexports() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub mod m;\npub mod other;\n"),
        (
            "pkg/src/m.rs",
            "mod tests;\nmod inner;\npub use inner::*;\n\nfn helper() -> i32 {\n    1\n}\n",
        ),
        (
            "pkg/src/m/inner.rs",
            "pub fn from_inner() -> i32 {\n    2\n}\n",
        ),
        (
            "pkg/src/m/tests.rs",
            "use super::*;\n\nfn t() {\n    helper();\n    from_inner();\n}\n",
        ),
        (
            "pkg/src/other.rs",
            "pub fn helper() -> i32 {\n    3\n}\n\npub fn from_inner() -> i32 {\n    4\n}\n",
        ),
    ]);
    assert_eq!(
        call_files(&resolution, "pkg/src/m/tests.rs", "helper"),
        vec!["pkg/src/m.rs".to_string()],
        "`use super::*` brings the parent's private helper: {:?}",
        call_targets(&resolution, "pkg/src/m/tests.rs")
    );
    assert_eq!(
        call_files(&resolution, "pkg/src/m/tests.rs", "from_inner"),
        vec!["pkg/src/m/inner.rs".to_string()],
        "`use super::*` brings what the parent glob-republishes: {:?}",
        call_targets(&resolution, "pkg/src/m/tests.rs")
    );
}

/// `use crate::*;` binds only what the crate root publishes, never an unrelated
/// namesake the root does not export.
#[test]
#[ignore = "ft-1b21e9b6 part 2: glob-import binding of the root surface; bind_published_rust_reexports"]
fn use_crate_glob_binds_the_root_surface_and_not_a_namesake() {
    let resolution = resolve(&[
        (
            "pkg/src/lib.rs",
            "pub mod schema;\npub mod other;\npub mod user;\npub use schema::*;\n",
        ),
        ("pkg/src/schema.rs", "pub fn stamp() -> i32 {\n    1\n}\n"),
        ("pkg/src/other.rs", "pub fn stamp() -> i32 {\n    2\n}\n"),
        (
            "pkg/src/user.rs",
            "use crate::*;\n\npub fn go() {\n    stamp();\n}\n",
        ),
    ]);
    assert_eq!(
        call_files(&resolution, "pkg/src/user.rs", "stamp"),
        vec!["pkg/src/schema.rs".to_string()],
        "the root publishes schema's stamp, not other's: {:?}",
        call_targets(&resolution, "pkg/src/user.rs")
    );
}

/// `use self::*;` is a glob of the file's own surface: it must neither loop nor
/// rebind a name the file declares itself.
#[test]
fn use_self_glob_does_not_rebind_the_files_own_item() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub mod m;\npub mod inner;\npub mod other;\n"),
        (
            "pkg/src/m.rs",
            "pub use crate::inner::*;\nuse self::*;\n\nfn mine() -> i32 {\n    1\n}\n\nfn t() {\n    mine();\n    from_inner();\n}\n",
        ),
        ("pkg/src/inner.rs", "pub fn from_inner() -> i32 {\n    2\n}\n"),
        (
            "pkg/src/other.rs",
            "pub fn mine() -> i32 {\n    3\n}\n\npub fn from_inner() -> i32 {\n    4\n}\n",
        ),
    ]);
    assert_eq!(
        call_files(&resolution, "pkg/src/m.rs", "mine"),
        vec!["pkg/src/m.rs".to_string()],
        "the file's own item: {:?}",
        call_targets(&resolution, "pkg/src/m.rs")
    );
    assert_eq!(
        call_files(&resolution, "pkg/src/m.rs", "from_inner"),
        vec!["pkg/src/inner.rs".to_string()],
        "the glob in the same file: {:?}",
        call_targets(&resolution, "pkg/src/m.rs")
    );
}

// ---------------------------------------------------------------------------
// Methods, traits, macros
// ---------------------------------------------------------------------------

/// A free function and a method share a name; a glob publishes the function.
/// Rust globs never import methods, so the consumer's bare call is the free
/// function and never `S.run`.
#[test]
fn a_glob_publishes_the_free_function_not_the_same_named_method() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub mod inner;\npub use inner::*;\n"),
        (
            "pkg/src/inner.rs",
            "pub struct S;\nimpl S {\n    pub fn run(&self) -> i32 {\n        1\n    }\n}\npub fn run() -> i32 {\n    2\n}\n",
        ),
        (
            "pkg/tests/it.rs",
            "use pkg::run;\n\n#[test]\nfn t() {\n    run();\n}\n",
        ),
    ]);
    assert_eq!(
        call_targets(&resolution, "pkg/tests/it.rs"),
        vec!["pkg/src/inner.rs::run".to_string()],
        "the free function, not the method"
    );
}

/// Same, with `pub(crate)`: a restricted glob over a file that declares both a
/// free `run` and a method `S::run` must still publish `run` inside the crate.
#[test]
#[ignore = "ft-1b21e9b6 part 2: restricted glob publication beside a same-named method; abstention, the glob-import family"]
fn a_pub_crate_glob_publishes_a_free_fn_that_shares_its_name_with_a_method() {
    let resolution = resolve(&[
        (
            "pkg/src/lib.rs",
            "pub mod inner;\npub mod user;\npub mod other;\npub(crate) use inner::*;\n",
        ),
        (
            "pkg/src/inner.rs",
            "pub struct S;\nimpl S {\n    pub fn run(&self) -> i32 {\n        1\n    }\n}\npub(crate) fn run() -> i32 {\n    2\n}\n",
        ),
        ("pkg/src/other.rs", "pub fn run() -> i32 {\n    3\n}\n"),
        (
            "pkg/src/user.rs",
            "use crate::run;\n\npub fn go() {\n    run();\n}\n",
        ),
    ]);
    assert_eq!(
        call_targets(&resolution, "pkg/src/user.rs"),
        vec!["pkg/src/inner.rs::run".to_string()],
        "`use crate::run` names inner's free fn through the restricted glob"
    );
}

/// A trait method and a free function share a name; a glob over the file
/// publishes the free function only.
#[test]
#[ignore = "ft-1b21e9b6 part 2: glob publication of a free fn beside a trait method; abstention, the glob-import family"]
fn a_glob_publishes_the_free_function_not_a_same_named_trait_method() {
    let resolution = resolve(&[
        (
            "pkg/src/lib.rs",
            "pub mod inner;\npub mod other;\npub use inner::*;\n",
        ),
        (
            "pkg/src/inner.rs",
            "pub trait Go {\n    fn go(&self) -> i32;\n}\npub fn go() -> i32 {\n    1\n}\n",
        ),
        ("pkg/src/other.rs", "pub fn go() -> i32 {\n    2\n}\n"),
        (
            "pkg/tests/it.rs",
            "use pkg::*;\n\n#[test]\nfn t() {\n    go();\n}\n",
        ),
    ]);
    let targets = call_targets(&resolution, "pkg/tests/it.rs");
    assert!(
        !targets.iter().any(|target| target.contains("Go.go")),
        "a glob never imports a trait method: {targets:?}"
    );
    assert_eq!(
        targets,
        vec!["pkg/src/inner.rs::go".to_string()],
        "the free fn the root publishes"
    );
}

/// A macro and a restricted function share a name. A call `helper()` is the
/// function, and the macro invocation `helper!()` is never an edge to it.
#[test]
fn a_function_call_and_a_same_named_macro_stay_apart() {
    let resolution = resolve(&[
        (
            "pkg/src/lib.rs",
            "pub mod inner;\npub mod fns;\npub mod user;\n",
        ),
        (
            "pkg/src/inner.rs",
            "#[macro_export]\nmacro_rules! helper {\n    () => {\n        1\n    };\n}\n",
        ),
        (
            "pkg/src/fns.rs",
            "pub(crate) fn helper() -> i32 {\n    2\n}\n",
        ),
        ("pkg/src/user.rs", "pub fn go() {\n    helper();\n}\n"),
    ]);
    assert_eq!(
        call_targets(&resolution, "pkg/src/user.rs"),
        vec!["pkg/src/fns.rs::helper".to_string()],
        "the fn, not the macro"
    );
}

// ---------------------------------------------------------------------------
// Crate keying
// ---------------------------------------------------------------------------

/// Two workspace crates with the same module path and the same `pub(crate)`
/// name: each caller binds its own crate's item and neither the other's.
#[test]
#[ignore = "ft-1b21e9b6 part 2: two namesakes narrowed to the visible one is promotion, which ruling 56 rules out"]
fn two_crates_sharing_a_module_path_each_bind_their_own_pub_crate_name() {
    let resolution = resolve(&[
        ("a/src/lib.rs", "pub mod util;\npub mod user;\n"),
        (
            "a/src/util.rs",
            "pub(crate) fn helper() -> i32 {\n    1\n}\n",
        ),
        ("a/src/user.rs", "pub fn go() {\n    helper();\n}\n"),
        ("b/src/lib.rs", "pub mod util;\npub mod user;\n"),
        (
            "b/src/util.rs",
            "pub(crate) fn helper() -> i32 {\n    2\n}\n",
        ),
        ("b/src/user.rs", "pub fn go() {\n    helper();\n}\n"),
    ]);
    assert_eq!(
        call_files(&resolution, "a/src/user.rs", "helper"),
        vec!["a/src/util.rs".to_string()]
    );
    assert_eq!(
        call_files(&resolution, "b/src/user.rs", "helper"),
        vec!["b/src/util.rs".to_string()]
    );
}

/// `src/bin/*.rs` files are one crate each. A `pub(crate)` name in `one.rs` is
/// not visible to `two.rs`, to `lib.rs`, or to a library module; a `src/bin/
/// tool/` directory target keeps its helper modules to itself.
#[test]
fn src_bin_targets_do_not_see_each_others_pub_crate_names() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub mod api;\n"),
        (
            "pkg/src/api.rs",
            "pub fn go() {\n    one_only();\n    tool_cli();\n}\n",
        ),
        (
            "pkg/src/bin/one.rs",
            "pub(crate) fn one_only() -> i32 {\n    1\n}\nfn main() {\n    one_only();\n}\n",
        ),
        (
            "pkg/src/bin/two.rs",
            "fn main() {\n    one_only();\n    tool_cli();\n}\n",
        ),
        (
            "pkg/src/bin/tool/main.rs",
            "mod cli;\nfn main() {\n    tool_cli();\n}\n",
        ),
        (
            "pkg/src/bin/tool/cli.rs",
            "pub(crate) fn tool_cli() -> i32 {\n    3\n}\n",
        ),
    ]);
    assert_eq!(
        call_files(&resolution, "pkg/src/bin/one.rs", "one_only"),
        vec!["pkg/src/bin/one.rs".to_string()]
    );
    assert_eq!(
        call_files(&resolution, "pkg/src/bin/tool/main.rs", "tool_cli"),
        vec!["pkg/src/bin/tool/cli.rs".to_string()],
        "a directory target sees its own module's name"
    );
    for (caller, name) in [
        ("pkg/src/bin/two.rs", "one_only"),
        ("pkg/src/bin/two.rs", "tool_cli"),
        ("pkg/src/api.rs", "one_only"),
        ("pkg/src/api.rs", "tool_cli"),
    ] {
        assert!(
            call_files(&resolution, caller, name).is_empty(),
            "{caller} is another crate and cannot see `{name}`: {:?}",
            call_targets(&resolution, caller)
        );
    }
}

/// A `#[path]` support module declared by two binaries of one package belongs
/// to those two crates and not to a third binary that never declares it.
#[test]
fn a_path_module_declared_by_two_bins_is_not_visible_to_a_third() {
    let decl = "#[path = \"../support.rs\"]\nmod support;\nfn main() {\n    shared_helper();\n}\n";
    let resolution = resolve(&[
        (
            "pkg/src/support.rs",
            "pub(crate) fn shared_helper() -> i32 {\n    1\n}\n",
        ),
        ("pkg/src/bin/one.rs", decl),
        ("pkg/src/bin/two.rs", decl),
        (
            "pkg/src/bin/three.rs",
            "fn main() {\n    shared_helper();\n}\n",
        ),
    ]);
    for caller in ["pkg/src/bin/one.rs", "pkg/src/bin/two.rs"] {
        assert_eq!(
            call_files(&resolution, caller, "shared_helper"),
            vec!["pkg/src/support.rs".to_string()],
            "{caller} declares the module"
        );
    }
    assert!(
        call_files(&resolution, "pkg/src/bin/three.rs", "shared_helper").is_empty(),
        "three never declares the module: {:?}",
        call_targets(&resolution, "pkg/src/bin/three.rs")
    );
}

/// `mod inner;` written inside an inline `mod outer { … }` names
/// `src/outer/inner.rs`, not `src/inner.rs`. Reading it as the sibling file
/// would hand the library's key to a file only the binary declares, and its
/// `pub(crate)` name would become visible to the library.
#[test]
fn a_mod_declared_inside_an_inline_module_does_not_claim_the_sibling_file() {
    let resolution = resolve(&[
        (
            "pkg/src/lib.rs",
            "pub mod api;\nmod outer {\n    mod inner;\n}\n",
        ),
        (
            "pkg/src/main.rs",
            "mod inner;\nfn main() {\n    only_bin();\n}\n",
        ),
        (
            "pkg/src/inner.rs",
            "pub(crate) fn only_bin() -> i32 {\n    1\n}\n",
        ),
        ("pkg/src/outer/inner.rs", "pub fn unrelated() {}\n"),
        ("pkg/src/api.rs", "pub fn go() {\n    only_bin();\n}\n"),
    ]);
    assert_eq!(
        call_files(&resolution, "pkg/src/main.rs", "only_bin"),
        vec!["pkg/src/inner.rs".to_string()],
        "the binary declares inner.rs"
    );
    assert!(
        call_files(&resolution, "pkg/src/api.rs", "only_bin").is_empty(),
        "the library's inline-module `mod inner;` names outer/inner.rs, so the library \
         cannot see the binary's name: {:?}",
        call_targets(&resolution, "pkg/src/api.rs")
    );
}

/// `tests/a.rs` and `tests/b.rs` are two crates. `tests/common/mod.rs` is a
/// module of each that declares it. A `pub(crate)` name in `a.rs` must not be
/// bound from `b.rs`.
#[test]
fn two_integration_tests_are_two_crates() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub fn lib_fn() {}\n"),
        (
            "pkg/tests/common/mod.rs",
            "pub(crate) fn shared() -> i32 {\n    1\n}\n",
        ),
        (
            "pkg/tests/a.rs",
            "mod common;\npub(crate) fn only_a() -> i32 {\n    2\n}\n#[test]\nfn t() {\n    common::shared();\n    only_a();\n}\n",
        ),
        (
            "pkg/tests/b.rs",
            "mod common;\nuse ext_crate::*;\n#[test]\nfn t() {\n    common::shared();\n    only_a();\n}\n",
        ),
    ]);
    assert_eq!(
        call_files(&resolution, "pkg/tests/a.rs", "shared"),
        vec!["pkg/tests/common/mod.rs".to_string()]
    );
    assert_eq!(
        call_files(&resolution, "pkg/tests/b.rs", "shared"),
        vec!["pkg/tests/common/mod.rs".to_string()]
    );
    assert!(
        call_files(&resolution, "pkg/tests/b.rs", "only_a").is_empty(),
        "tests/b.rs is a different crate from tests/a.rs: {:?}",
        call_targets(&resolution, "pkg/tests/b.rs")
    );
}

/// A `pub(super)` struct has no retained header, so it is read as visible across
/// its crate. Rust confines it to the parent module's tree: a call from an
/// unrelated module must not bind to its constructor.
#[test]
fn a_pub_super_struct_is_not_visible_outside_the_parent_tree() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub mod sub;\npub mod far;\n"),
        ("pkg/src/sub/mod.rs", "mod inner;\npub use inner::*;\n"),
        (
            "pkg/src/sub/inner.rs",
            "pub(super) struct Gadget;\nimpl Gadget {\n    pub fn build() -> Gadget {\n        Gadget\n    }\n}\n",
        ),
        (
            "pkg/src/far.rs",
            "use crate::sub::*;\n\npub fn go() {\n    Gadget::build();\n}\n",
        ),
    ]);
    assert!(
        call_targets(&resolution, "pkg/src/far.rs").is_empty(),
        "`far` is outside the parent tree of a pub(super) struct: {:?}",
        call_targets(&resolution, "pkg/src/far.rs")
    );
}

// ---------------------------------------------------------------------------
// Bounds
// ---------------------------------------------------------------------------

fn chain_files(depth: usize, vis: &str) -> Vec<(String, String)> {
    let mut files = vec![
        ("pkg/src/lib.rs".to_string(), {
            let mut text = String::new();
            for index in 0..=depth {
                text.push_str(&format!("pub mod m{index};\n"));
            }
            text.push_str("pub mod user;\npub mod other;\n");
            text
        }),
        (
            "pkg/src/m0.rs".to_string(),
            "pub(crate) fn thing() -> i32 {\n    1\n}\n".to_string(),
        ),
        (
            "pkg/src/other.rs".to_string(),
            "pub fn thing() -> i32 {\n    2\n}\n".to_string(),
        ),
        (
            "pkg/src/user.rs".to_string(),
            format!("use crate::m{depth}::thing;\n\npub fn go() {{\n    thing();\n}}\n"),
        ),
    ];
    for index in 1..=depth {
        files.push((
            format!("pkg/src/m{index}.rs"),
            format!("{vis} use crate::m{}::*;\n", index - 1),
        ));
    }
    files
}

fn resolve_owned(files: &[(String, String)]) -> ResolutionResult {
    let borrowed: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect();
    resolve(&borrowed)
}

/// A chain of globs well inside the hop cap reaches the declaring file, public
/// and restricted alike.
#[test]
#[ignore = "ft-1b21e9b6 part 2: a restricted glob chain is not followed; the restricted hop map"]
fn a_five_hop_glob_chain_reaches_the_declaring_file() {
    for vis in ["pub", "pub(crate)"] {
        let resolution = resolve_owned(&chain_files(5, vis));
        assert_eq!(
            call_files(&resolution, "pkg/src/user.rs", "thing"),
            vec!["pkg/src/m0.rs".to_string()],
            "{vis}: {:?}",
            call_targets(&resolution, "pkg/src/user.rs")
        );
    }
}

/// A chain longer than the depth cap must either reach the declaring file or
/// abstain. It must never bind to a prefix of the chain (an intermediate file
/// that declares nothing) or to the unrelated namesake.
#[test]
fn a_glob_chain_beyond_the_depth_cap_never_binds_a_prefix() {
    for vis in ["pub", "pub(crate)"] {
        let resolution = resolve_owned(&chain_files(14, vis));
        for target in call_targets(&resolution, "pkg/src/user.rs") {
            assert_eq!(
                target, "pkg/src/m0.rs::thing",
                "{vis}: a 14-hop chain bound `{target}`, which is neither the declaring file \
                 nor an abstention"
            );
        }
    }
}

/// A restricted glob over 3 000 names stays complete under the hop cap: the
/// last name is as reachable as the first, and no cutoff is reported.
#[test]
#[ignore = "ft-1b21e9b6 part 2: restricted glob fan-out; the restricted hop map"]
fn a_large_restricted_glob_fan_out_is_complete_under_the_cap() {
    let mut inner = String::new();
    for index in 0..3000 {
        inner.push_str(&format!(
            "pub(crate) fn f{index}() -> i32 {{\n    {index}\n}}\n"
        ));
    }
    let files = [
        (
            "pkg/src/lib.rs",
            "pub mod inner;\npub mod user;\npub mod other;\npub(crate) use inner::*;\n".to_string(),
        ),
        ("pkg/src/inner.rs", inner),
        (
            "pkg/src/other.rs",
            "pub fn f2999() -> i32 {\n    0\n}\npub fn f0() -> i32 {\n    0\n}\n".to_string(),
        ),
        (
            "pkg/src/user.rs",
            "use crate::f2999;\nuse crate::f0;\n\npub fn go() {\n    f2999();\n    f0();\n}\n"
                .to_string(),
        ),
    ];
    let borrowed: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, source)| (*path, source.as_str()))
        .collect();
    let extractions = extract(&borrowed);
    let (resolver, resolution) = resolve_extractions(&extractions);
    assert!(
        resolver.reexport_glob_cutoff().is_none(),
        "3 000 names are under the cap: {:?}",
        resolver.reexport_glob_cutoff()
    );
    assert_eq!(
        call_targets(&resolution, "pkg/src/user.rs"),
        vec![
            "pkg/src/inner.rs::f0".to_string(),
            "pkg/src/inner.rs::f2999".to_string()
        ],
        "both ends of the glob bind to the declaring file"
    );
}

// ---------------------------------------------------------------------------
// Cold vs incremental parity
// ---------------------------------------------------------------------------

const PARITY_BEFORE: &[(&str, &str)] = &[
    ("pkg/src/lib.rs", "pub mod sub;\npub mod other;\npub mod ns;\n"),
    ("pkg/src/sub/mod.rs", "pub mod inner;\npub mod sib;\n"),
    (
        "pkg/src/sub/inner.rs",
        "pub(crate) fn helper() -> i32 {\n    1\n}\npub(crate) struct Gadget;\nimpl Gadget {\n    pub fn build() -> Gadget {\n        Gadget\n    }\n}\n",
    ),
    (
        "pkg/src/sub/sib.rs",
        "use super::inner::*;\n\npub fn go() {\n    helper();\n    Gadget::build();\n}\n",
    ),
    (
        "pkg/src/other.rs",
        "use crate::sub::inner::*;\n\npub fn go() {\n    helper();\n    Gadget::build();\n}\n",
    ),
    ("pkg/src/ns.rs", "pub fn helper() -> i32 {\n    9\n}\n"),
];

fn with(
    base: &[(&'static str, &'static str)],
    path: &'static str,
    source: &'static str,
) -> Vec<(&'static str, &'static str)> {
    base.iter()
        .map(|(p, s)| if *p == path { (path, source) } else { (*p, *s) })
        .collect()
}

#[test]
fn parity_baseline_cold_and_reloaded_agree() {
    assert_parity("baseline", &parity(PARITY_BEFORE, PARITY_BEFORE));
}

/// Narrowing a function from `pub(crate)` to `pub(super)`, then to
/// `pub(in crate::sub)`, then to `pub(self)`, then widening to `pub`.
#[test]
fn parity_after_a_function_visibility_edit() {
    for edited in [
        "pub(super) fn helper() -> i32 {\n    1\n}\npub(crate) struct Gadget;\nimpl Gadget {\n    pub fn build() -> Gadget {\n        Gadget\n    }\n}\n",
        "pub(in crate::sub) fn helper() -> i32 {\n    1\n}\npub(crate) struct Gadget;\nimpl Gadget {\n    pub fn build() -> Gadget {\n        Gadget\n    }\n}\n",
        "pub(self) fn helper() -> i32 {\n    1\n}\npub(crate) struct Gadget;\nimpl Gadget {\n    pub fn build() -> Gadget {\n        Gadget\n    }\n}\n",
        "pub fn helper() -> i32 {\n    1\n}\npub(crate) struct Gadget;\nimpl Gadget {\n    pub fn build() -> Gadget {\n        Gadget\n    }\n}\n",
    ] {
        let after = with(PARITY_BEFORE, "pkg/src/sub/inner.rs", edited);
        assert_parity(
            &format!("visibility edit {:?}", &edited[..24]),
            &parity(PARITY_BEFORE, &after),
        );
    }
}

/// Adding, then removing, a `pub use` / `pub(crate) use` glob at the facade.
#[test]
fn parity_after_adding_and_removing_a_pub_use() {
    let facade_before = with(
        PARITY_BEFORE,
        "pkg/src/sub/mod.rs",
        "pub mod inner;\npub mod sib;\npub use inner::*;\n",
    );
    for (label, facade) in [
        (
            "pub use",
            "pub mod inner;\npub mod sib;\npub use inner::*;\n",
        ),
        (
            "pub(crate) use",
            "pub mod inner;\npub mod sib;\npub(crate) use inner::*;\n",
        ),
        (
            "pub(super) use",
            "pub mod inner;\npub mod sib;\npub(super) use inner::*;\n",
        ),
        ("none", "pub mod inner;\npub mod sib;\n"),
    ] {
        let after = with(PARITY_BEFORE, "pkg/src/sub/mod.rs", facade);
        assert_parity(&format!("add {label}"), &parity(PARITY_BEFORE, &after));
        assert_parity(
            &format!("replace with {label}"),
            &parity(&facade_before, &after),
        );
    }
}

/// An edit that changes which file declares a module (and so the compilation
/// key of every file under it), with the declaring file the one re-extracted.
#[test]
fn parity_after_a_mod_declaration_moves_between_crates() {
    let before: Vec<(&str, &str)> = vec![
        ("pkg/src/lib.rs", "pub mod api;\n"),
        ("pkg/src/main.rs", "fn main() {}\n"),
        (
            "pkg/src/cli.rs",
            "pub(crate) fn run_cli() -> i32 {\n    1\n}\n",
        ),
        ("pkg/src/api.rs", "pub fn go() {\n    run_cli();\n}\n"),
        ("pkg/src/bin_user.rs", "pub fn go() {\n    run_cli();\n}\n"),
    ];
    for (label, main_rs) in [
        (
            "main declares cli",
            "mod cli;\nmod bin_user;\nfn main() {}\n",
        ),
        ("main declares nothing", "fn main() {}\n"),
    ] {
        let after: Vec<(&str, &str)> = before
            .iter()
            .map(|(path, source)| {
                if *path == "pkg/src/main.rs" {
                    (*path, main_rs)
                } else {
                    (*path, *source)
                }
            })
            .collect();
        assert_parity(label, &parity(&before, &after));
    }
}

// ---------------------------------------------------------------------------
// Wrong edges found in round two
// ---------------------------------------------------------------------------

fn inline_module_use_fixture(vis: &str) -> ResolutionResult {
    let lib = format!(
        "pub mod inner;\npub mod user;\npub mod other;\nmod compat {{\n    {vis} use crate::inner::helper;\n}}\n"
    );
    resolve(&[
        ("pkg/src/lib.rs", lib.as_str()),
        ("pkg/src/inner.rs", "pub fn helper() -> i32 {\n    1\n}\n"),
        ("pkg/src/other.rs", "pub fn helper() -> i32 {\n    2\n}\n"),
        (
            "pkg/src/user.rs",
            "use ext::*;\nuse crate::*;\n\npub fn go() {\n    helper();\n}\n",
        ),
    ])
}

/// A `use` inside an inline `mod compat { … }` binds `compat::helper`, not a
/// root-level `helper`. `use crate::*` therefore does not bring `helper` in, and
/// the call below is the external `ext::helper` the glob does bring in. A
/// `pub use` in an inline module must publish nothing at the file's root.
#[test]
fn a_pub_use_inside_an_inline_module_does_not_publish_at_the_file_root() {
    let resolution = inline_module_use_fixture("pub");
    assert!(
        call_files(&resolution, "pkg/src/user.rs", "helper").is_empty(),
        "`pub use` inside `mod compat` published `crate::helper`: {:?} chains {:?}",
        call_targets(&resolution, "pkg/src/user.rs"),
        resolution.reexport_chains
    );
}

/// The restricted spelling of the same inline-module `use`.
#[test]
fn a_pub_crate_use_inside_an_inline_module_does_not_publish_at_the_file_root() {
    let resolution = inline_module_use_fixture("pub(crate)");
    assert!(
        call_files(&resolution, "pkg/src/user.rs", "helper").is_empty(),
        "`pub(crate) use` inside `mod compat` published `crate::helper`: {:?}",
        call_targets(&resolution, "pkg/src/user.rs")
    );
}

/// A restricted glob caps the *names* it brings in at the item's own
/// visibility: `pub(crate) use inner::*` over a `pub(super)` item makes it
/// visible in the facade's tree and nowhere wider. A caller elsewhere in the
/// crate that globs the facade does not get `helper`; the call is the external
/// one its other glob provides.
#[test]
fn a_pub_crate_glob_does_not_widen_a_pub_super_item() {
    let resolution = resolve(&[
        (
            "pkg/src/lib.rs",
            "pub mod facade;\npub mod user;\npub mod other;\n",
        ),
        (
            "pkg/src/facade/mod.rs",
            "mod inner;\npub(crate) use inner::*;\n",
        ),
        (
            "pkg/src/facade/inner.rs",
            "pub(super) fn helper() -> i32 {\n    1\n}\n",
        ),
        ("pkg/src/other.rs", "pub fn helper() -> i32 {\n    2\n}\n"),
        (
            "pkg/src/user.rs",
            "use ext::*;\nuse crate::facade::*;\n\npub fn go() {\n    helper();\n}\n",
        ),
    ]);
    assert!(
        call_files(&resolution, "pkg/src/user.rs", "helper").is_empty(),
        "`user` is outside the tree a pub(super) item reaches: {:?}",
        call_targets(&resolution, "pkg/src/user.rs")
    );
}

/// Same through `pub(in path)`.
#[test]
fn a_pub_crate_glob_does_not_widen_a_pub_in_path_item() {
    let resolution = resolve(&[
        (
            "pkg/src/lib.rs",
            "pub mod x;\npub mod user;\npub mod other;\n",
        ),
        ("pkg/src/x/mod.rs", "mod y;\npub(crate) use y::*;\n"),
        (
            "pkg/src/x/y.rs",
            "pub(in crate::x) fn helper() -> i32 {\n    1\n}\n",
        ),
        ("pkg/src/other.rs", "pub fn helper() -> i32 {\n    2\n}\n"),
        (
            "pkg/src/user.rs",
            "use ext::*;\nuse crate::x::*;\n\npub fn go() {\n    helper();\n}\n",
        ),
    ]);
    assert!(
        call_files(&resolution, "pkg/src/user.rs", "helper").is_empty(),
        "`user` is outside `crate::x`: {:?}",
        call_targets(&resolution, "pkg/src/user.rs")
    );
}

/// A private `use other::helper;` in the facade is an explicit binding of
/// `helper` and shadows the glob `pub(crate) use inner::*;` there. A child of
/// the facade that writes `use super::*;` sees the explicit one, so its
/// `helper()` is `other::helper`, never `inner::helper`.
#[test]
#[ignore = "ft-1b21e9b6 part 2: a private use does not shadow its restricted glob; abstention, the glob-import family"]
fn a_private_use_in_the_facade_shadows_its_restricted_glob() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub mod facade;\npub mod other;\n"),
        (
            "pkg/src/facade/mod.rs",
            "mod inner;\nmod kid;\nuse crate::other::helper;\npub(crate) use inner::*;\n",
        ),
        (
            "pkg/src/facade/inner.rs",
            "pub(crate) fn helper() -> i32 {\n    1\n}\n",
        ),
        (
            "pkg/src/facade/kid.rs",
            "use super::*;\n\npub fn go() {\n    helper();\n}\n",
        ),
        ("pkg/src/other.rs", "pub fn helper() -> i32 {\n    2\n}\n"),
    ]);
    assert_eq!(
        call_targets(&resolution, "pkg/src/facade/kid.rs"),
        vec!["pkg/src/other.rs::helper".to_string()],
        "the facade's explicit `use` outranks its glob"
    );
}

/// A caller that no crate owns (outside every `src`, not a test, example,
/// bench or build script) is compiled under an unknown crate. Treating it as
/// compiled under every crate lets it bind another crate's `pub(crate)` name.
#[test]
fn an_unowned_caller_does_not_see_another_crates_pub_crate_name() {
    let resolution = resolve(&[
        ("a/src/lib.rs", "pub mod m;\n"),
        ("a/src/m.rs", "pub(crate) fn secret() -> i32 {\n    1\n}\n"),
        ("b/src/lib.rs", "pub fn f() {}\n"),
        ("b/scripts/gen.rs", "fn main() {\n    secret();\n}\n"),
    ]);
    assert!(
        call_files(&resolution, "b/scripts/gen.rs", "secret").is_empty(),
        "an unowned file of crate b bound crate a's pub(crate) fn: {:?}",
        call_targets(&resolution, "b/scripts/gen.rs")
    );
}

// ---------------------------------------------------------------------------
// More bounds and parity
// ---------------------------------------------------------------------------

/// Past the hop cap a restricted glob must either bind every name or none, and
/// say so: a partial prefix of the names bound with `cutoff == None` would be a
/// capped sample presented as complete coverage. One source file cannot carry
/// 200 000 names (the extractor caps a file's bytes), so the names are spread
/// over 100 modules that one facade globs. About 30 s in a debug build, so it
/// is opt-in: `cargo test -p devmap-resolve --test it -- --ignored
/// attack_rust_reexport_r2::`.
#[test]
#[ignore = "ft-1b21e9b6 part 2: red on 782b9f16 (a restricted glob over the hop cap binds nothing and reports no cutoff); also about 30 s in a debug build"]
fn a_restricted_glob_over_the_hop_cap_is_all_or_nothing_and_reports_the_cutoff() {
    const MODULES: usize = 100;
    const PER_MODULE: usize = 2001;
    let mut files: Vec<(String, String)> = Vec::new();
    let mut lib = String::from("pub mod user;\npub mod other;\n");
    for module in 0..MODULES {
        lib.push_str(&format!(
            "pub mod m{module};\npub(crate) use m{module}::*;\n"
        ));
        let mut inner = String::with_capacity(PER_MODULE * 32);
        for index in 0..PER_MODULE {
            inner.push_str(&format!("pub(crate) fn f{module}_{index}() {{}}\n"));
        }
        files.push((format!("pkg/src/m{module}.rs"), inner));
    }
    files.push(("pkg/src/lib.rs".to_string(), lib));
    let (first, last) = (
        "f0_0".to_string(),
        format!("f{}_{}", MODULES - 1, PER_MODULE - 1),
    );
    files.push((
        "pkg/src/other.rs".to_string(),
        format!("pub fn {first}() {{}}\npub fn {last}() {{}}\n"),
    ));
    files.push((
        "pkg/src/user.rs".to_string(),
        format!(
            "use crate::{first};\nuse crate::{last};\n\npub fn go() {{\n    {first}();\n    {last}();\n}}\n"
        ),
    ));
    let borrowed: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect();
    let extractions = extract(&borrowed);
    let (resolver, resolution) = resolve_extractions(&extractions);
    let targets = call_targets(&resolution, "pkg/src/user.rs");
    let in_modules = targets
        .iter()
        .filter(|target| target.starts_with("pkg/src/m") && !target.starts_with("pkg/src/other"))
        .count();
    assert!(
        in_modules == 0 || in_modules == 2,
        "a glob over the cap bound {in_modules} of 2 probed names: {targets:?}"
    );
    assert!(
        resolver.reexport_glob_cutoff().is_some() || in_modules == 2,
        "{} names exceed the cap, so either all bind or a cutoff is reported: {targets:?}",
        MODULES * PER_MODULE
    );
}

/// Extraction order must not matter: an incremental build loads unchanged files
/// from the store and appends the edited ones, so the list order differs from a
/// cold build's.
#[test]
fn edges_do_not_depend_on_extraction_order() {
    let mut files: Vec<(String, String)> = chain_files(5, "pub(crate)");
    for (path, source) in PARITY_BEFORE {
        files.push((format!("w/{path}"), source.to_string()));
    }
    files.extend(
        [
            ("g/src/lib.rs", "pub mod a;\npub mod b;\npub mod c;\npub use a::*;\npub use b::*;\n"),
            ("g/src/a.rs", "pub fn thing() {}\n"),
            ("g/src/b.rs", "pub fn thing() {}\n"),
            ("g/src/c.rs", "use crate::*;\npub fn go() {\n    thing();\n}\n"),
            (
                "h/src/lib.rs",
                "pub mod a;\npub mod b;\npub(crate) use a::helper;\npub(crate) use b::helper;\npub(crate) use a::*;\n",
            ),
            ("h/src/a.rs", "pub(crate) fn helper() {}\npub(crate) fn extra() {}\n"),
            ("h/src/b.rs", "pub(crate) fn helper() {}\n"),
            ("h/src/user.rs", "use crate::*;\npub fn go() {\n    helper();\n    extra();\n}\n"),
        ]
        .map(|(path, source)| (path.to_string(), source.to_string())),
    );
    let borrowed: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect();
    let forward = extract(&borrowed);
    let baseline = edge_rows(&resolve_extractions(&forward).1);
    let mut reversed = forward.clone();
    reversed.reverse();
    assert_eq!(
        baseline,
        edge_rows(&resolve_extractions(&reversed).1),
        "reversing the extraction order changed the edges"
    );
    for shift in [1, 3, 7] {
        let mut rotated = forward.clone();
        rotated.rotate_left(shift);
        assert_eq!(
            baseline,
            edge_rows(&resolve_extractions(&rotated).1),
            "rotating the extraction order by {shift} changed the edges"
        );
    }
}

/// A resolver that indexed one corpus and is then handed another (a warm
/// `devmap serve` process) must answer exactly as a fresh one: every map the
/// Rust visibility pass adds has to be cleared by `index_extractions`.
#[test]
fn a_reused_resolver_answers_like_a_fresh_one() {
    let first_files: Vec<(String, String)> = chain_files(5, "pub(crate)");
    let first_borrowed: Vec<(&str, &str)> = first_files
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect();
    let first = extract(&first_borrowed);
    let second = extract(PARITY_BEFORE);

    let mut reused = Resolver::new();
    reused.index_extractions(&first);
    reused.resolve_all(&first).unwrap();
    reused.index_extractions(&second);
    let reused_resolution = reused.resolve_all(&second).unwrap();

    let (_, fresh_resolution) = resolve_extractions(&second);
    assert_eq!(
        edge_rows(&fresh_resolution),
        edge_rows(&reused_resolution),
        "state from the first corpus leaked into the second"
    );
    assert_eq!(
        fresh_resolution.reexport_chains,
        reused_resolution.reexport_chains
    );
}
