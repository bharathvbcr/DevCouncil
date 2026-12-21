//! Who can name a restricted Rust item (`pub(crate)`, `pub(super)`,
//! `pub(in path)`, `pub(self)`): ft-1b21e9b6 part 1.
//!
//! The extractor reads all four as exported, so the bare-name rung and the
//! module-path call rung used to bind them from anywhere in the repository. The
//! eight wrong-edge tests of `attack_rust_reexport_r2` pin the shapes the card
//! names; these are the fixtures the card does not cover, plus the budget the
//! check must stay inside.
//!
//! Each test says whether it is red on `782b9f16` (the fix is what turns it
//! green) or a guard that already held there.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_extract::{ProjectManifests, RustCrateManifest};
use devmap_resolve::model::{Resolution, ResolutionResult};
use devmap_resolve::{ResolutionLimits, Resolver};

fn extract(files: &[(String, String)]) -> Vec<Extraction> {
    files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect()
}

fn owned(files: &[(&str, &str)]) -> Vec<(String, String)> {
    files
        .iter()
        .map(|(path, source)| (path.to_string(), source.to_string()))
        .collect()
}

fn resolve(files: &[(&str, &str)]) -> ResolutionResult {
    let extractions = extract(&owned(files));
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).unwrap()
}

fn bound_files(resolution: &ResolutionResult, source: &str, name: &str) -> Vec<String> {
    let suffix = format!("::{name}");
    let mut files: Vec<String> = resolution
        .edges
        .iter()
        .filter(|edge| {
            matches!(edge.edge_kind, EdgeKind::Calls | EdgeKind::References)
                && edge.source_file == source
        })
        .filter(|edge| edge.target_symbol.ends_with(&suffix))
        .map(|edge| edge.target_file.clone())
        .collect();
    files.sort();
    files.dedup();
    files
}

/// The files `source` binds a call named `name` to.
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

/// Red on 782b9f16: `pkg/tests/a.rs` binds the library's `pub(crate)` fn.
///
/// A manifest that roots the package at its own directory (`[lib] path =
/// "lib.rs"`) makes `pkg` the source root, and `pkg/tests/a.rs` lies under it.
/// A target is read against the package root first, so it is its own crate and
/// does not get the library's key from the source-root rule.
#[test]
fn a_test_target_is_not_the_library_when_the_manifest_roots_the_package_at_its_directory() {
    let extractions = extract(&owned(&[
        ("pkg/lib.rs", "pub mod util;\npub mod user;\n"),
        ("pkg/util.rs", "pub(crate) fn helper() -> i32 {\n    1\n}\n"),
        (
            "pkg/user.rs",
            "use crate::util::*;\npub fn go() {\n    helper();\n}\n",
        ),
        (
            "pkg/tests/a.rs",
            "use pkg::util::*;\n#[test]\nfn t() {\n    helper();\n}\n",
        ),
    ]));
    let mut resolver = Resolver::new();
    resolver.index_project_manifests(&ProjectManifests {
        rust_crates: vec![RustCrateManifest {
            dir: "pkg".to_string(),
            names: vec!["pkg".to_string()],
            lib_path: Some("pkg/lib.rs".to_string()),
            bin_paths: Vec::new(),
            dependencies: Vec::new(),
        }],
        ..ProjectManifests::default()
    });
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    assert_eq!(
        call_files(&resolution, "pkg/user.rs", "helper"),
        vec!["pkg/util.rs".to_string()],
        "a library module names its own crate's pub(crate) fn"
    );
    assert!(
        call_files(&resolution, "pkg/tests/a.rs", "helper").is_empty(),
        "tests/a.rs is its own crate, not the library: {:?}",
        resolution
            .edges
            .iter()
            .filter(|edge| edge.source_file == "pkg/tests/a.rs")
            .map(|edge| edge.target_symbol.clone())
            .collect::<Vec<_>>()
    );
}

/// Red on 782b9f16 for the second crate: a restricted item with no retained
/// header is visible across its own crate and nowhere else (ruling 57).
///
/// Two shapes carry no header: a struct (the extractor keeps a signature for
/// functions only) and a function whose header is past `MAX_SIGNATURE_BYTES`.
/// The reach cannot be read, so the crate is the widest it can be seen from.
/// That is strictly narrower than main, which bound it from every crate.
#[test]
fn a_restricted_item_with_no_stored_header_is_visible_across_its_own_crate_only() {
    let params: Vec<String> = (0..160).map(|index| format!("p{index}: i32")).collect();
    let wide_fn = format!(
        "pub(crate) fn wide({}) -> i32 {{\n    0\n}}\n",
        params.join(", ")
    );
    for (label, util, call) in [
        (
            "a struct constructor",
            "pub(crate) struct Gadget(pub i32);\n".to_string(),
            "Gadget",
        ),
        ("a header past the signature cap", wide_fn, "wide"),
    ] {
        let user_same = format!("use crate::util::*;\npub fn go() {{\n    {call}(1);\n}}\n");
        let user_other = format!("use a::util::*;\npub fn go() {{\n    {call}(1);\n}}\n");
        let resolution = resolve(&[
            (
                "a/src/lib.rs",
                "pub mod util;\npub mod user;\npub mod deep;\n",
            ),
            ("a/src/util.rs", util.as_str()),
            ("a/src/user.rs", user_same.as_str()),
            // A module of another subtree in the same crate: crate-wide, so it binds.
            ("a/src/deep/mod.rs", "pub mod leaf;\n"),
            ("a/src/deep/leaf.rs", user_same.as_str()),
            ("b/src/lib.rs", "pub mod user;\n"),
            ("b/src/user.rs", user_other.as_str()),
        ]);
        for caller in ["a/src/user.rs", "a/src/deep/leaf.rs"] {
            assert_eq!(
                bound_files(&resolution, caller, call),
                vec!["a/src/util.rs".to_string()],
                "{label}: {caller} is in the item's own crate"
            );
        }
        assert!(
            bound_files(&resolution, "b/src/user.rs", call).is_empty(),
            "{label}: crate b cannot name a restricted item of crate a"
        );
    }
}

/// Red on 782b9f16 for `far.rs`: `pub(super)` reaches the parent module's tree,
/// and a module elsewhere in the crate is not in it.
#[test]
fn a_pub_super_fn_binds_inside_the_parent_tree_and_not_elsewhere_in_the_crate() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub mod sub;\npub mod far;\n"),
        ("pkg/src/sub/mod.rs", "mod inner;\npub mod sibling;\n"),
        (
            "pkg/src/sub/inner.rs",
            "pub(super) fn shared() -> i32 {\n    1\n}\n",
        ),
        (
            "pkg/src/sub/sibling.rs",
            "use super::inner::*;\npub fn go() {\n    shared();\n}\n",
        ),
        (
            "pkg/src/far.rs",
            "use crate::sub::inner::*;\npub fn go() {\n    shared();\n}\n",
        ),
    ]);
    assert_eq!(
        call_files(&resolution, "pkg/src/sub/sibling.rs", "shared"),
        vec!["pkg/src/sub/inner.rs".to_string()],
        "sibling is under `sub`, the parent of inner"
    );
    assert!(
        call_files(&resolution, "pkg/src/far.rs", "shared").is_empty(),
        "far is outside `sub`"
    );
}

/// Red on 782b9f16: a binary does not see the library's `pub(crate)` names, and
/// the library does not see the binary's.
#[test]
fn a_binary_and_its_library_are_two_crates_that_share_a_source_root() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub mod core;\npub mod api;\n"),
        (
            "pkg/src/core.rs",
            "pub(crate) fn lib_only() -> i32 {\n    1\n}\n",
        ),
        (
            "pkg/src/api.rs",
            "use crate::core::*;\npub fn go() {\n    lib_only();\n}\n",
        ),
        (
            "pkg/src/main.rs",
            "mod cli;\nuse cli::*;\nuse pkg::core::*;\nfn main() {\n    lib_only();\n    bin_only();\n}\n",
        ),
        (
            "pkg/src/cli.rs",
            "pub(crate) fn bin_only() -> i32 {\n    2\n}\n",
        ),
    ]);
    assert_eq!(
        call_files(&resolution, "pkg/src/api.rs", "lib_only"),
        vec!["pkg/src/core.rs".to_string()]
    );
    assert_eq!(
        call_files(&resolution, "pkg/src/main.rs", "bin_only"),
        vec!["pkg/src/cli.rs".to_string()]
    );
    assert!(
        call_files(&resolution, "pkg/src/main.rs", "lib_only").is_empty(),
        "main.rs is the binary crate and cannot name the library's pub(crate) fn"
    );
}

/// Guard, held on 782b9f16 and kept by this lane: an unowned **callee** stays
/// visible to every crate. A file no `mod` declares and no source root holds may
/// be pulled in by `include!`, which the index cannot see, so a restricted name
/// in it is not hidden from anyone. (An unowned **caller** is the opposite, and
/// is `an_unowned_caller_does_not_see_another_crates_pub_crate_name`.)
#[test]
fn an_unowned_callee_stays_visible_to_every_crate() {
    let resolution = resolve(&[
        (
            "scripts/support.rs",
            "pub(crate) fn support_fn() -> i32 {\n    1\n}\n",
        ),
        ("a/src/lib.rs", "pub fn go() {\n    support_fn();\n}\n"),
    ]);
    assert_eq!(
        call_files(&resolution, "a/src/lib.rs", "support_fn"),
        vec!["scripts/support.rs".to_string()]
    );
}

/// Ruling 58, pinned red: a private (non-`pub`) item keeps the source-root rule,
/// so every `tests/*.rs` of every package shares the literal `"src"` view and
/// `tests/b.rs` still binds a private `fn` of `tests/a.rs`. rustc rejects it.
/// Moving private items onto the crate keys is part 2 of the card.
#[test]
fn a_private_fn_of_one_integration_test_is_not_bound_from_another() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub fn lib_fn() {}\n"),
        (
            "pkg/tests/a.rs",
            "fn only_a() -> i32 {\n    1\n}\n#[test]\nfn t() {\n    only_a();\n}\n",
        ),
        ("pkg/tests/b.rs", "#[test]\nfn t() {\n    only_a();\n}\n"),
    ]);
    assert!(
        call_files(&resolution, "pkg/tests/b.rs", "only_a").is_empty(),
        "tests/b.rs is another crate and cannot name a private fn of tests/a.rs"
    );
}

/// A parity guard, exempt from fail-first for its first assertion: main binds
/// `pub(in path)` identically in a cold build and a reloaded one, so
/// `cold == reloaded` already held on 782b9f16. What it pins is that the new
/// check reads only durable facts (`wiring`, `signature`, `imports`): a caller
/// outside the subtree gets the same answer from an extraction read back from
/// the store, with `source_code` dropped. The closing assertions about who
/// binds are the fix, and are red on 782b9f16 (checked); the red-first test for
/// `pub(in path)` proper is
/// `pub_in_path_two_levels_down_binds_inside_that_subtree_only`.
#[test]
fn a_pub_in_path_caller_outside_the_subtree_gets_the_same_answer_cold_and_reloaded() {
    let files = owned(&[
        ("pkg/src/lib.rs", "pub mod x;\npub mod xtra;\npub mod w;\n"),
        ("pkg/src/x/mod.rs", "pub mod y;\npub mod sib;\n"),
        ("pkg/src/x/y/mod.rs", "pub mod z;\n"),
        (
            "pkg/src/x/y/z.rs",
            "pub(in crate::x) fn scoped() -> i32 {\n    1\n}\n",
        ),
        (
            "pkg/src/x/sib.rs",
            "use crate::x::y::z::*;\npub fn go() {\n    scoped();\n}\n",
        ),
        (
            "pkg/src/w.rs",
            "use crate::x::y::z::*;\npub fn go() {\n    scoped();\n}\n",
        ),
        (
            "pkg/src/xtra.rs",
            "use crate::x::y::z::*;\npub fn go() {\n    scoped();\n}\n",
        ),
    ]);
    let cold = extract(&files);
    let reloaded: Vec<Extraction> = cold
        .iter()
        .map(|extraction| {
            let json = serde_json::to_string(&extraction.for_durable_store()).unwrap();
            serde_json::from_str(&json).unwrap()
        })
        .collect();
    let edges = |extractions: &[Extraction]| {
        let mut resolver = Resolver::new();
        resolver.index_extractions(extractions);
        let result = resolver.resolve_all(extractions).unwrap();
        let mut rows: Vec<String> = result
            .edges
            .iter()
            .map(|edge| format!("{edge:?}"))
            .collect();
        rows.sort();
        (rows, result)
    };
    let (cold_rows, cold_result) = edges(&cold);
    let (reloaded_rows, _) = edges(&reloaded);
    assert_eq!(
        cold_rows, reloaded_rows,
        "a reloaded build must match a cold build"
    );
    assert_eq!(
        call_files(&cold_result, "pkg/src/x/sib.rs", "scoped"),
        vec!["pkg/src/x/y/z.rs".to_string()]
    );
    assert!(call_files(&cold_result, "pkg/src/w.rs", "scoped").is_empty());
    assert!(call_files(&cold_result, "pkg/src/xtra.rs", "scoped").is_empty());
}

/// The budget. Red on 782b9f16, where all 200 callers bind.
///
/// One `pub(crate) fn helper` in crate `c0`, and 200 callers: 10 modules `c0`
/// declares, and 190 spread over 19 other crates (library modules, `src/bin/*`
/// and `tests/*`). `candidate_visits` is 1: the one shared candidate set costs
/// one visit, whoever asks. A per-file cache view would charge 200 and refuse
/// the whole resolution; the check must not touch the cache, only the survivor.
///
/// Asserts the outcome and the hard bound, not a timing.
#[test]
fn one_shared_candidate_set_serves_every_caller_and_visibility_is_checked_per_crate() {
    let mut files: Vec<(String, String)> = Vec::new();
    let go_same = "use crate::util::*;\npub fn go() {\n    helper();\n}\n".to_string();
    let go_other = "use c0::util::*;\npub fn go() {\n    helper();\n}\n".to_string();
    let mut lib = String::from("pub mod util;\n");
    for index in 0..10 {
        lib.push_str(&format!("pub mod m{index};\n"));
        files.push((format!("c0/src/m{index}.rs"), go_same.clone()));
    }
    files.push(("c0/src/lib.rs".to_string(), lib));
    files.push((
        "c0/src/util.rs".to_string(),
        "pub(crate) fn helper() -> i32 {\n    1\n}\n".to_string(),
    ));
    let mut outsiders: Vec<String> = Vec::new();
    for krate in 1..=19 {
        let mut lib = String::new();
        for index in 0..4 {
            lib.push_str(&format!("pub mod m{index};\n"));
            let path = format!("c{krate}/src/m{index}.rs");
            files.push((path.clone(), go_other.clone()));
            outsiders.push(path);
        }
        files.push((format!("c{krate}/src/lib.rs"), lib));
        for index in 0..3 {
            let bin = format!("c{krate}/src/bin/b{index}.rs");
            files.push((
                bin.clone(),
                "use c0::util::*;\nfn main() {\n    helper();\n}\n".to_string(),
            ));
            outsiders.push(bin);
            let test = format!("c{krate}/tests/t{index}.rs");
            files.push((
                test.clone(),
                "use c0::util::*;\n#[test]\nfn t() {\n    helper();\n}\n".to_string(),
            ));
            outsiders.push(test);
        }
    }
    assert_eq!(outsiders.len(), 190);

    let extractions = extract(&files);
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let limits = ResolutionLimits {
        candidate_visits: 1,
        ..ResolutionLimits::default()
    };
    let resolution = resolver
        .resolve_all_with_limits(&extractions, limits)
        .expect("one shared candidate set is one visit, not one per caller");

    for index in 0..10 {
        let caller = format!("c0/src/m{index}.rs");
        assert_eq!(
            call_files(&resolution, &caller, "helper"),
            vec!["c0/src/util.rs".to_string()],
            "{caller} is in helper's own crate"
        );
    }
    for caller in &outsiders {
        assert!(
            call_files(&resolution, caller, "helper").is_empty(),
            "{caller} is another crate than helper's"
        );
        let rows: Vec<_> = resolution
            .unresolved
            .iter()
            .filter(|row| row.source_file == *caller && row.callee_name == "helper")
            .collect();
        assert_eq!(rows.len(), 1, "{caller}: one ledger row for the call");
        match rows[0].resolution.as_ref() {
            Resolution::Unresolved { reason } => assert!(
                reason.contains("pub(crate)") && reason.contains("not visible from"),
                "{caller}: the row names the visibility: {reason}"
            ),
            other => panic!("{caller}: expected an Unresolved row, got {other:?}"),
        }
    }
}

/// Red on 782b9f16 for crate `b`. The extractor files an item of an inline
/// `mod util { … }` under its file's own namespace, so `pub(super)` there cannot
/// be told from a top-level `pub(super)`. The reach is the wider of the two: for
/// an item of `util` in the crate root file, that is the crate root's whole
/// tree. A true edge is never lost to the ambiguity; another crate still cannot
/// name it.
#[test]
fn a_pub_super_item_of_an_inline_module_reaches_its_files_tree_and_no_other_crate() {
    let resolution = resolve(&[
        (
            "a/src/lib.rs",
            "mod util {\n    pub(super) fn helper() -> i32 {\n        1\n    }\n}\npub mod api;\n",
        ),
        (
            "a/src/api.rs",
            "use crate::*;\npub fn go() {\n    helper();\n}\n",
        ),
        (
            "b/src/lib.rs",
            "use a::*;\npub fn go() {\n    helper();\n}\n",
        ),
    ]);
    assert_eq!(
        call_files(&resolution, "a/src/api.rs", "helper"),
        vec!["a/src/lib.rs".to_string()],
        "api is under the crate root that holds `mod util`"
    );
    assert!(
        call_files(&resolution, "b/src/lib.rs", "helper").is_empty(),
        "crate b is not crate a"
    );
}

#[test]
fn a_from_try_conversion_inside_from_never_emits_a_self_edge() {
    let resolution = resolve(&[(
        "src/lib.rs",
        "pub struct ErrA;\nfn fallible() -> Result<(), i32> { Err(1) }\nimpl ErrA {\n    pub fn from() -> Result<(), ErrA> {\n        fallible()?;\n        Ok(())\n    }\n}\n",
    )]);
    assert!(
        !resolution.edges.iter().any(|edge| {
            edge.edge_kind == EdgeKind::Calls
                && edge.source_symbol == "src/lib.rs::ErrA.from"
                && edge.target_symbol == "src/lib.rs::ErrA.from"
        }),
        "From::from must not emit a self-edge via `?`: {:?}",
        resolution.edges
    );
}

#[test]
fn a_restricted_type_or_value_reference_is_hidden_outside_its_visibility() {
    let resolution = resolve(&[
        ("a/src/lib.rs", "pub mod m;\npub mod user;\n"),
        (
            "a/src/m.rs",
            "pub(crate) struct CrateOnly;\npub(crate) fn crate_fn() {}\n",
        ),
        (
            "a/src/user.rs",
            "use crate::m::{CrateOnly, crate_fn};\npub fn use_crate_ref(_x: CrateOnly) { let _f = crate_fn; }\n",
        ),
        (
            "b/src/lib.rs",
            "pub fn steal(_x: CrateOnly) {\n    let _f = a::m::crate_fn;\n    let _g = crate_fn;\n}\n",
        ),
    ]);
    let leaked: Vec<_> = resolution
        .edges
        .iter()
        .filter(|edge| edge.source_file == "b/src/lib.rs" && edge.target_file == "a/src/m.rs")
        .collect();
    assert!(
        leaked.is_empty(),
        "crate b must not resolve type or value references to crate a's pub(crate) items: {leaked:?}"
    );
    assert!(
        resolution.edges.iter().any(|edge| {
            edge.source_file == "a/src/user.rs" && edge.target_symbol == "a/src/m.rs::CrateOnly"
        }),
        "crate a keeps its reference edge to CrateOnly: {:?}",
        resolution.edges
    );
}

#[test]
fn references_respect_rust_site_scope_for_block_imports_and_visibility() {
    let resolution = resolve(&[
        ("src/lib.rs", "pub mod da;\npub mod db;\npub mod user;\n"),
        ("src/da.rs", "pub fn shared_fn() {}\n"),
        ("src/db.rs", "pub fn shared_fn() {}\n"),
        (
            "src/user.rs",
            "use crate::da::*;\nfn take(_f: fn()) {}\npub fn scoped() {\n    use crate::db::shared_fn;\n    take(shared_fn);\n}\n",
        ),
    ]);
    let ref_targets: Vec<String> = resolution
        .edges
        .iter()
        .filter(|edge| edge.edge_kind == EdgeKind::References && edge.source_file == "src/user.rs")
        .map(|edge| edge.target_symbol.clone())
        .collect();
    assert_eq!(
        ref_targets,
        vec!["src/db.rs::shared_fn".to_string()],
        "block `use crate::db::shared_fn` must shadow file-level `use crate::da::*` on value references"
    );
}

#[test]
fn unknown_origin_declines_unique_global_for_both_calls_and_references() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub mod a;\npub mod user;\n"),
        (
            "pkg/src/a.rs",
            "pub fn unique_ext_fn() {}\npub struct UniqueExtType;\n",
        ),
        (
            "pkg/src/user.rs",
            r#"
macro_rules! local_mac {
    () => {};
}
fn other_fn() {
    fn same_file_block_fn() {}
}
fn take(_f: fn()) {}
pub fn caller() {
    local_mac!();
    unique_ext_fn();
    take(unique_ext_fn);
    take(same_file_block_fn);
    let _a: Option<UniqueExtType> = None;
}
"#,
        ),
    ]);
    let leaked: Vec<_> = resolution
        .edges
        .iter()
        .filter(|edge| {
            edge.source_symbol == "pkg/src/user.rs::caller"
                && (edge.target_symbol.contains("unique_ext_fn")
                    || edge.target_symbol.contains("UniqueExtType")
                    || edge.target_symbol.contains("same_file_block_fn"))
        })
        .collect();
    assert!(
        leaked.is_empty(),
        "Unknown origin (unknown macro in caller scope) must decline UniqueGlobal for both calls and references: {leaked:?}"
    );
}
