//! Adversarial round for Wave 9 lane K (`lane/rust-visibility`, card
//! ft-1b21e9b6 part 1): Rust restricted-visibility and crate boundaries.
//!
//! Every test asserts the semantics rustc has. A true edge a test expects is a
//! call rustc accepts, checked on a scratch crate (see the `rustc:` line of each
//! doc comment). A failing test is a break. The classification against main
//! (`782b9f16`) is in the commit message: a test red on the lane and green on
//! main is a lane-introduced lost true edge; a test red on both is pre-existing.
//!
//! Result at lane head `b1a22348` against `782b9f16`: eight tests lose a true edge
//! main binds, i.e. lane-introduced lost edges (k01, k03, k04, k07g, k10, k20g are green on main and red on the
//! lane; k11 and k30 lose a true edge main binds but are red on main for another
//! assertion); thirteen more are red on both for a reason the lane did not touch. Every `#[ignore]`
//! reason says which. Note that a call reaches the lane's check only through the
//! bare-name rung or `rust_qualified_call`; a `mod x;` + `x::f()` or `use x::*;`
//! is bound by the import rung first and never sees the predicate.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_extract::{ProjectManifests, RustCrateManifest};
use devmap_resolve::model::ResolutionResult;
use devmap_resolve::Resolver;

fn owned(files: &[(&str, &str)]) -> Vec<(String, String)> {
    files
        .iter()
        .map(|(path, source)| (path.to_string(), source.to_string()))
        .collect()
}

fn extract(files: &[(String, String)]) -> Vec<Extraction> {
    files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect()
}

fn reload(extraction: &Extraction) -> Extraction {
    let json = serde_json::to_string(&extraction.for_durable_store()).unwrap();
    serde_json::from_str(&json).unwrap()
}

fn manifest(dir: &str, lib: Option<&str>, bins: &[&str]) -> RustCrateManifest {
    RustCrateManifest {
        dir: dir.to_string(),
        names: vec![dir.rsplit('/').next().unwrap_or(dir).to_string()],
        lib_path: lib.map(str::to_string),
        bin_paths: bins.iter().map(|bin| bin.to_string()).collect(),
        dependencies: Vec::new(),
    }
}

fn resolve_extractions(
    extractions: &[Extraction],
    crates: &[RustCrateManifest],
) -> ResolutionResult {
    let mut resolver = Resolver::new();
    if !crates.is_empty() {
        resolver.index_project_manifests(&ProjectManifests {
            rust_crates: crates.to_vec(),
            ..ProjectManifests::default()
        });
    }
    resolver.index_extractions(extractions);
    resolver.resolve_all(extractions).unwrap()
}

fn resolve(files: &[(&str, &str)]) -> ResolutionResult {
    resolve_extractions(&extract(&owned(files)), &[])
}

fn resolve_with(files: &[(&str, &str)], crates: &[RustCrateManifest]) -> ResolutionResult {
    resolve_extractions(&extract(&owned(files)), crates)
}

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

fn unresolved_reasons(resolution: &ResolutionResult, source: &str, name: &str) -> Vec<String> {
    resolution
        .unresolved
        .iter()
        .filter(|row| row.source_file == source && row.callee_name == name)
        .map(|row| format!("{:?}", row.resolution))
        .collect()
}

fn assert_binds(resolution: &ResolutionResult, caller: &str, name: &str, target: &str) {
    assert_eq!(
        call_files(resolution, caller, name),
        vec![target.to_string()],
        "{caller} calls `{name}` in {target}, which rustc accepts; edges {:?}; unresolved {:?}",
        call_targets(resolution, caller),
        unresolved_reasons(resolution, caller, name)
    );
}

fn assert_hidden(resolution: &ResolutionResult, caller: &str, name: &str) {
    assert!(
        call_files(resolution, caller, name).is_empty(),
        "{caller} cannot name `{name}` (rustc rejects it); edges {:?}",
        call_targets(resolution, caller)
    );
}

// ---------------------------------------------------------------------------
// pub(self) / pub(in self): visible to the module and its descendants
// ---------------------------------------------------------------------------

/// rustc: yes. A `pub(self)` item is private to its module, which includes the
/// module's descendants: a child that writes `use super::*;` names it.
#[test]
fn k01_pub_self_fn_reaches_a_child_module_through_a_super_glob() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub mod a;\n"),
        (
            "pkg/src/a/mod.rs",
            "mod child;\npub(self) fn helper() -> i32 {\n    1\n}\n",
        ),
        (
            "pkg/src/a/child.rs",
            "pub fn go() {\n    super::helper();\n}\n",
        ),
    ]);
    assert_binds(
        &resolution,
        "pkg/src/a/child.rs",
        "helper",
        "pkg/src/a/mod.rs",
    );
}

/// rustc: yes. `pub(in self)` is `pub(self)`.
#[test]
fn k02_pub_in_self_fn_reaches_a_child_module_through_a_super_glob() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub mod a;\n"),
        (
            "pkg/src/a/mod.rs",
            "mod child;\npub(in self) fn helper() -> i32 {\n    1\n}\n",
        ),
        (
            "pkg/src/a/child.rs",
            "pub fn go() {\n    super::helper();\n}\n",
        ),
    ]);
    assert_binds(
        &resolution,
        "pkg/src/a/child.rs",
        "helper",
        "pkg/src/a/mod.rs",
    );
}

/// rustc: yes. The same through a leaf-file module `a.rs` with children in `a/`.
#[test]
fn k03_pub_self_fn_of_a_leaf_file_reaches_its_nested_children() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub mod a;\n"),
        (
            "pkg/src/a.rs",
            "mod child;\npub(self) fn helper() -> i32 {\n    1\n}\n",
        ),
        (
            "pkg/src/a/child.rs",
            "pub fn go() {\n    super::helper();\n}\n",
        ),
    ]);
    assert_binds(&resolution, "pkg/src/a/child.rs", "helper", "pkg/src/a.rs");
}

// ---------------------------------------------------------------------------
// pub(super) with a parent the directory convention cannot find
// ---------------------------------------------------------------------------

/// rustc: yes. `lib.rs` and `main.rs` both write `mod util;`, so `util.rs` is
/// compiled into both crates; in each, `pub(super)` reaches the crate root, which
/// is the file that declares it.
#[test]
fn k04_pub_super_fn_of_a_file_both_lib_and_main_declare_binds_in_its_declarer() {
    let resolution = resolve(&[
        (
            "pkg/src/lib.rs",
            "mod util;\npub fn from_lib() {\n    crate::util::helper();\n}\n",
        ),
        (
            "pkg/src/main.rs",
            "mod util;\nfn main() {\n    crate::util::helper();\n}\n",
        ),
        (
            "pkg/src/util.rs",
            "pub(super) fn helper() -> i32 {\n    1\n}\n",
        ),
    ]);
    assert_binds(&resolution, "pkg/src/lib.rs", "helper", "pkg/src/util.rs");
    assert_binds(&resolution, "pkg/src/main.rs", "helper", "pkg/src/util.rs");
}

/// rustc: yes. The same through a glob, which sends the call to the bare-name rung.
#[test]
fn k05_pub_super_fn_of_a_dual_declared_file_binds_through_a_glob() {
    let resolution = resolve(&[
        (
            "pkg/src/lib.rs",
            "mod util;\nuse util::*;\npub fn from_lib() {\n    helper();\n}\n",
        ),
        (
            "pkg/src/main.rs",
            "mod util;\nuse util::*;\nfn main() {\n    helper();\n}\n",
        ),
        (
            "pkg/src/util.rs",
            "pub(super) fn helper() -> i32 {\n    1\n}\n",
        ),
    ]);
    assert_binds(&resolution, "pkg/src/lib.rs", "helper", "pkg/src/util.rs");
    assert_binds(&resolution, "pkg/src/main.rs", "helper", "pkg/src/util.rs");
}

/// rustc: yes. `tests/common/mod.rs` is a child of the crate root `tests/a.rs`,
/// and `pub(super)` there reaches the whole test crate.
#[test]
fn k06_pub_super_fn_of_tests_common_binds_in_the_test_that_declares_it() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub fn lib_fn() {}\n"),
        (
            "pkg/tests/common/mod.rs",
            "pub(super) fn helper() -> i32 {\n    1\n}\n",
        ),
        (
            "pkg/tests/a.rs",
            "mod common;\n#[test]\nfn t() {\n    crate::common::helper();\n}\n",
        ),
    ]);
    assert_binds(
        &resolution,
        "pkg/tests/a.rs",
        "helper",
        "pkg/tests/common/mod.rs",
    );
}

/// rustc: yes. `#[path = "impls/x_impl.rs"] mod x;` makes `lib.rs` the parent of
/// `x_impl.rs`, so `pub(super)` reaches the crate root and its call `x::helper()`.
#[test]
fn k07_pub_super_fn_of_a_path_attribute_module_binds_in_the_declaring_file() {
    let resolution = resolve(&[
        (
            "pkg/src/lib.rs",
            "#[path = \"impls/x_impl.rs\"]\nmod x;\npub fn go() {\n    crate::x::helper();\n}\n",
        ),
        (
            "pkg/src/impls/x_impl.rs",
            "pub(super) fn helper() -> i32 {\n    1\n}\n",
        ),
    ]);
    assert_binds(
        &resolution,
        "pkg/src/lib.rs",
        "helper",
        "pkg/src/impls/x_impl.rs",
    );
}

/// rustc: yes. `src/bin/x/main.rs` is the parent of `src/bin/x/util.rs`.
#[test]
fn k08_pub_super_fn_under_a_bin_target_binds_in_the_bin_root() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub fn lib_fn() {}\n"),
        (
            "pkg/src/bin/x/main.rs",
            "mod util;\nfn main() {\n    crate::util::tool();\n}\n",
        ),
        (
            "pkg/src/bin/x/util.rs",
            "pub(super) fn tool() -> i32 {\n    1\n}\n",
        ),
    ]);
    assert_binds(
        &resolution,
        "pkg/src/bin/x/main.rs",
        "tool",
        "pkg/src/bin/x/util.rs",
    );
}

/// rustc: yes. A non-mod parent `a.rs` with children in `a/`: `pub(super)` of
/// `a/b.rs` reaches `a.rs` and `a/c.rs`, and not the crate's other modules.
#[test]
fn k09_pub_super_fn_with_a_leaf_file_parent_binds_inside_that_parent_tree() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub mod a;\npub mod far;\n"),
        (
            "pkg/src/a.rs",
            "mod b;\nmod c;\npub fn go() {\n    crate::a::b::helper();\n}\n",
        ),
        (
            "pkg/src/a/b.rs",
            "pub(super) fn helper() -> i32 {\n    1\n}\n",
        ),
        (
            "pkg/src/a/c.rs",
            "pub fn go2() {\n    super::b::helper();\n}\n",
        ),
        (
            "pkg/src/far.rs",
            "pub fn go3() {\n    crate::a::b::helper();\n}\n",
        ),
    ]);
    assert_binds(&resolution, "pkg/src/a.rs", "helper", "pkg/src/a/b.rs");
    assert_hidden(&resolution, "pkg/src/far.rs", "helper");
}

// ---------------------------------------------------------------------------
// pub(in path)
// ---------------------------------------------------------------------------

/// rustc: yes. `pub(in crate)` is `pub(crate)`. With a library and a binary, the
/// path `crate` names the root of whichever crate compiles the file.
#[test]
fn k10_pub_in_crate_fn_binds_across_its_own_crate_when_a_main_rs_exists() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub mod util;\npub mod user;\n"),
        (
            "pkg/src/util.rs",
            "pub(in crate) fn helper() -> i32 {\n    1\n}\n",
        ),
        (
            "pkg/src/user.rs",
            "pub fn go() {\n    crate::util::helper();\n}\n",
        ),
        ("pkg/src/main.rs", "fn main() {}\n"),
    ]);
    assert_binds(&resolution, "pkg/src/user.rs", "helper", "pkg/src/util.rs");
}

/// rustc: yes. `pub(in super::super)` names the grandparent.
#[test]
fn k11_pub_in_super_super_fn_reaches_the_grandparent_tree() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub mod a;\npub mod far;\n"),
        ("pkg/src/a/mod.rs", "pub mod b;\npub mod x;\n"),
        ("pkg/src/a/b/mod.rs", "pub mod c;\n"),
        (
            "pkg/src/a/b/c.rs",
            "pub(in super::super) fn helper() -> i32 {\n    1\n}\n",
        ),
        (
            "pkg/src/a/x.rs",
            "pub fn go() {\n    crate::a::b::c::helper();\n}\n",
        ),
        (
            "pkg/src/far.rs",
            "pub fn go2() {\n    crate::a::b::c::helper();\n}\n",
        ),
    ]);
    assert_binds(&resolution, "pkg/src/a/x.rs", "helper", "pkg/src/a/b/c.rs");
    assert_hidden(&resolution, "pkg/src/far.rs", "helper");
}

/// rustc: yes. `a` is the leaf file `a.rs` with children in `a/`.
#[test]
fn k12_pub_in_path_of_a_leaf_file_module_reaches_its_children_and_not_a_prefix_sibling() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub mod a;\npub mod ab;\n"),
        ("pkg/src/a.rs", "pub mod b;\npub mod c;\n"),
        (
            "pkg/src/a/b.rs",
            "pub(in crate::a) fn helper() -> i32 {\n    1\n}\n",
        ),
        (
            "pkg/src/a/c.rs",
            "pub fn go() {\n    crate::a::b::helper();\n}\n",
        ),
        (
            "pkg/src/ab.rs",
            "pub fn go2() {\n    crate::a::b::helper();\n}\n",
        ),
    ]);
    assert_binds(&resolution, "pkg/src/a/c.rs", "helper", "pkg/src/a/b.rs");
    assert_hidden(&resolution, "pkg/src/ab.rs", "helper");
}

// ---------------------------------------------------------------------------
// Crate identity
// ---------------------------------------------------------------------------

/// rustc: yes. Seventy integration tests each write `mod common;`; each names the
/// shared module's `pub(crate)` fn. The walk from `common/mod.rs` to its crate
/// roots must reach all seventy.
#[test]
fn k13_seventy_tests_that_share_one_common_module_all_bind_its_pub_crate_fn() {
    let mut files: Vec<(String, String)> = vec![
        (
            "pkg/src/lib.rs".to_string(),
            "pub fn lib_fn() {}\n".to_string(),
        ),
        (
            "pkg/tests/common/mod.rs".to_string(),
            "pub(crate) fn shared_helper() -> i32 {\n    1\n}\n".to_string(),
        ),
    ];
    let mut callers = Vec::new();
    for index in 0..70 {
        let path = format!("pkg/tests/t{index:02}.rs");
        files.push((
            path.clone(),
            "mod common;\n#[test]\nfn t() {\n    crate::common::shared_helper();\n}\n".to_string(),
        ));
        callers.push(path);
    }
    let resolution = resolve_extractions(&extract(&files), &[]);
    let lost: Vec<&String> = callers
        .iter()
        .filter(|caller| {
            call_files(&resolution, caller, "shared_helper")
                != vec!["pkg/tests/common/mod.rs".to_string()]
        })
        .collect();
    assert!(
        lost.is_empty(),
        "{} of 70 tests lost their edge to the shared module: {:?}",
        lost.len(),
        lost
    );
}

/// rustc: yes. `build.rs` pulls a library module in with `#[path]`; the module's
/// `pub(crate)` fn is the build script's own.
#[test]
fn k14_build_rs_names_a_pub_crate_fn_of_a_module_it_pulls_in_by_path() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "mod config;\npub fn lib_go() {\n    crate::config::load();\n}\n"),
        ("pkg/src/config.rs", "pub(crate) fn load() -> i32 {\n    1\n}\n"),
        (
            "pkg/build.rs",
            "#[path = \"src/config.rs\"]\nmod config;\nfn main() {\n    crate::config::load();\n}\n",
        ),
    ]);
    assert_binds(&resolution, "pkg/src/lib.rs", "load", "pkg/src/config.rs");
    assert_binds(&resolution, "pkg/build.rs", "load", "pkg/src/config.rs");
}

/// rustc: yes. `build.rs` declares `mod helper;`, which is `pkg/helper.rs`.
#[test]
fn k15_build_rs_names_a_pub_crate_fn_of_its_own_helper_module() {
    let resolution = resolve_with(
        &[
            ("pkg/src/lib.rs", "pub fn lib_fn() {}\n"),
            (
                "pkg/build.rs",
                "mod helper;\nfn main() {\n    crate::helper::generate();\n}\n",
            ),
            (
                "pkg/helper.rs",
                "pub(crate) fn generate() -> i32 {\n    1\n}\n",
            ),
        ],
        &[manifest("pkg", None, &[])],
    );
    assert_binds(&resolution, "pkg/build.rs", "generate", "pkg/helper.rs");
}

/// rustc: yes. `examples/x/main.rs` with a sibling module file.
#[test]
fn k16_an_example_directory_target_names_its_sibling_modules_pub_crate_fn() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub fn lib_fn() {}\n"),
        (
            "pkg/examples/x/main.rs",
            "mod util;\nfn main() {\n    crate::util::demo();\n}\n",
        ),
        (
            "pkg/examples/x/util.rs",
            "pub(crate) fn demo() -> i32 {\n    1\n}\n",
        ),
        ("pkg/examples/y.rs", "fn main() {\n    demo();\n}\n"),
    ]);
    assert_binds(
        &resolution,
        "pkg/examples/x/main.rs",
        "demo",
        "pkg/examples/x/util.rs",
    );
    assert_hidden(&resolution, "pkg/examples/y.rs", "demo");
}

/// rustc: yes. A package nested inside another package's directory is its own
/// package: its `tests/t.rs` names its own `tests/common` module.
#[test]
fn k17_a_package_nested_inside_another_packages_directory_keeps_its_own_test_crates() {
    let resolution = resolve_with(
        &[
            (
                "outer/src/lib.rs",
                "pub fn outer_fn() {\n    inner::util::inner_helper();\n}\n",
            ),
            ("outer/inner/src/lib.rs", "pub mod util;\n"),
            (
                "outer/inner/src/util.rs",
                "pub(crate) fn inner_helper() -> i32 {\n    1\n}\n",
            ),
            (
                "outer/inner/tests/t.rs",
                "mod common;\n#[test]\nfn t() {\n    crate::common::test_helper();\n}\n",
            ),
            (
                "outer/inner/tests/common/mod.rs",
                "pub(crate) fn test_helper() -> i32 {\n    1\n}\n",
            ),
        ],
        &[
            manifest("outer", None, &[]),
            manifest("outer/inner", None, &[]),
        ],
    );
    assert_binds(
        &resolution,
        "outer/inner/tests/t.rs",
        "test_helper",
        "outer/inner/tests/common/mod.rs",
    );
    assert_hidden(&resolution, "outer/src/lib.rs", "inner_helper");
}

/// rustc: yes. `[[bin]] path = "src/cli/main.rs"` makes a binary whose modules
/// sit under the library's `src/`.
#[test]
fn k18_a_bin_with_a_custom_path_under_the_libs_src_names_its_modules_pub_crate_fn() {
    let resolution = resolve_with(
        &[
            ("pkg/src/lib.rs", "pub mod api;\n"),
            ("pkg/src/api.rs", "pub fn go() {\n    parse_args();\n}\n"),
            (
                "pkg/src/cli/main.rs",
                "mod args;\nfn main() {\n    crate::args::parse_args();\n}\n",
            ),
            (
                "pkg/src/cli/args.rs",
                "pub(crate) fn parse_args() -> i32 {\n    1\n}\n",
            ),
        ],
        &[manifest("pkg", None, &["pkg/src/cli/main.rs"])],
    );
    assert_binds(
        &resolution,
        "pkg/src/cli/main.rs",
        "parse_args",
        "pkg/src/cli/args.rs",
    );
    assert_hidden(&resolution, "pkg/src/api.rs", "parse_args");
}

/// rustc: yes. `[lib] path = "core/lib.rs"` roots the library one directory down.
#[test]
fn k19_a_lib_with_a_custom_path_names_its_modules_pub_crate_fn() {
    let resolution = resolve_with(
        &[
            ("pkg/core/lib.rs", "pub mod a;\npub mod b;\n"),
            (
                "pkg/core/a.rs",
                "pub(crate) fn helper() -> i32 {\n    1\n}\n",
            ),
            (
                "pkg/core/b.rs",
                "pub fn go() {\n    crate::a::helper();\n}\n",
            ),
            (
                "pkg/tests/t.rs",
                "#[test]\nfn t() {\n    pkg::a::helper();\n}\n",
            ),
        ],
        &[manifest("pkg", Some("pkg/core/lib.rs"), &[])],
    );
    assert_binds(&resolution, "pkg/core/b.rs", "helper", "pkg/core/a.rs");
    assert_hidden(&resolution, "pkg/tests/t.rs", "helper");
}

/// rustc: yes. A custom `[[test]] path = "it/main.rs"` (a manifest field the
/// index does not carry) pulls a library module in by `#[path]`, so the module's
/// `pub(crate)` fn is the test crate's own. Called by `crate::util::helper()`.
#[test]
fn k20_a_custom_path_test_names_a_pub_crate_fn_of_a_path_module_by_crate_path() {
    let resolution = resolve_with(
        &[
            ("pkg/src/lib.rs", "mod util;\npub fn lib_go() {\n    crate::util::helper();\n}\n"),
            ("pkg/src/util.rs", "pub(crate) fn helper() -> i32 {\n    1\n}\n"),
            (
                "pkg/it/main.rs",
                "#[path = \"../src/util.rs\"]\nmod util;\n#[test]\nfn t() {\n    crate::util::helper();\n}\n",
            ),
        ],
        &[manifest("pkg", None, &[])],
    );
    assert_binds(&resolution, "pkg/it/main.rs", "helper", "pkg/src/util.rs");
}

/// rustc: yes. The same test crate reaches the fn through `use util::*;`: the
/// glob is not resolved by the import rung, so the bare-name rung decides.
#[test]
fn k20g_a_custom_path_test_names_a_pub_crate_fn_of_a_path_module_through_a_glob() {
    let resolution = resolve_with(
        &[
            ("pkg/src/lib.rs", "mod util;\npub fn lib_go() {\n    crate::util::helper();\n}\n"),
            ("pkg/src/util.rs", "pub(crate) fn helper() -> i32 {\n    1\n}\n"),
            (
                "pkg/it/main.rs",
                "#[path = \"../src/util.rs\"]\nmod util;\nuse util::*;\n#[test]\nfn t() {\n    helper();\n}\n",
            ),
        ],
        &[manifest("pkg", None, &[])],
    );
    assert_binds(&resolution, "pkg/it/main.rs", "helper", "pkg/src/util.rs");
}

/// rustc: yes. A bench pulls a library module in by `#[path]` and names its
/// `pub(crate)` fn through `use util::*;`.
#[test]
fn k21g_a_bench_names_a_pub_crate_fn_of_a_path_module_through_a_glob() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "mod util;\npub fn lib_go() {\n    crate::util::helper();\n}\n"),
        ("pkg/src/util.rs", "pub(crate) fn helper() -> i32 {\n    1\n}\n"),
        (
            "pkg/benches/b.rs",
            "#[path = \"../src/util.rs\"]\nmod util;\nuse util::*;\nfn main() {\n    helper();\n}\n",
        ),
    ]);
    assert_binds(&resolution, "pkg/benches/b.rs", "helper", "pkg/src/util.rs");
}

/// rustc: yes. The same bench through `crate::util::helper()`.
#[test]
fn k21_a_bench_names_a_pub_crate_fn_of_a_path_module_by_crate_path() {
    let resolution = resolve(&[
        (
            "pkg/src/lib.rs",
            "mod util;\npub fn lib_go() {\n    crate::util::helper();\n}\n",
        ),
        (
            "pkg/src/util.rs",
            "pub(crate) fn helper() -> i32 {\n    1\n}\n",
        ),
        (
            "pkg/benches/b.rs",
            "#[path = \"../src/util.rs\"]\nmod util;\nfn main() {\n    crate::util::helper();\n}\n",
        ),
    ]);
    assert_binds(&resolution, "pkg/benches/b.rs", "helper", "pkg/src/util.rs");
    assert_binds(&resolution, "pkg/src/lib.rs", "helper", "pkg/src/util.rs");
}

/// rustc: yes. A script directory with no manifest: `main.rs` and its module are
/// both unowned and name each other's `pub(crate)` fn.
#[test]
fn k22_unowned_script_and_its_module_name_each_others_pub_crate_fn() {
    let resolution = resolve(&[
        (
            "scripts/gen/main.rs",
            "mod helpers;\nfn main() {\n    crate::helpers::emit();\n}\n",
        ),
        (
            "scripts/gen/helpers.rs",
            "pub(crate) fn emit() -> i32 {\n    1\n}\n",
        ),
    ]);
    assert_binds(
        &resolution,
        "scripts/gen/main.rs",
        "emit",
        "scripts/gen/helpers.rs",
    );
}

/// rustc: yes. A vendored copy of a crate under `third_party/` keeps its own
/// crate: each tree names its own `pub(crate)` fn and no other tree's.
#[test]
fn k23_a_vendored_crate_copy_keeps_its_pub_crate_names_to_itself() {
    let resolution = resolve(&[
        (
            "crates/foo/src/lib.rs",
            "pub mod util;\npub fn go() {\n    foo_helper();\n}\n",
        ),
        (
            "crates/foo/src/util.rs",
            "pub(crate) fn foo_helper() -> i32 {\n    1\n}\n",
        ),
        (
            "third_party/foo/src/lib.rs",
            "pub mod util;\npub fn go() {\n    vendored_helper();\n    foo_helper();\n}\n",
        ),
        (
            "third_party/foo/src/util.rs",
            "pub(crate) fn vendored_helper() -> i32 {\n    2\n}\n",
        ),
    ]);
    assert_binds(
        &resolution,
        "crates/foo/src/lib.rs",
        "foo_helper",
        "crates/foo/src/util.rs",
    );
    assert_binds(
        &resolution,
        "third_party/foo/src/lib.rs",
        "vendored_helper",
        "third_party/foo/src/util.rs",
    );
    assert_hidden(&resolution, "third_party/foo/src/lib.rs", "foo_helper");
}

/// rustc: yes. A file both `lib.rs` and `main.rs` declare is compiled into both,
/// so each crate names its `pub(crate)` fn.
#[test]
fn k24_a_file_declared_by_lib_and_main_binds_its_pub_crate_fn_from_both() {
    let resolution = resolve(&[
        (
            "pkg/src/lib.rs",
            "mod util;\npub fn from_lib() {\n    crate::util::helper();\n}\n",
        ),
        (
            "pkg/src/main.rs",
            "mod util;\nfn main() {\n    crate::util::helper();\n}\n",
        ),
        (
            "pkg/src/util.rs",
            "pub(crate) fn helper() -> i32 {\n    1\n}\n",
        ),
    ]);
    assert_binds(&resolution, "pkg/src/lib.rs", "helper", "pkg/src/util.rs");
    assert_binds(&resolution, "pkg/src/main.rs", "helper", "pkg/src/util.rs");
}

// ---------------------------------------------------------------------------
// Qualified calls and re-exports within one crate
// ---------------------------------------------------------------------------

/// rustc: yes. `crate::a::f()`, `super::f()` and `self::m::f()` all name a
/// `pub(crate)` fn of the caller's own crate.
#[test]
fn k25_crate_super_and_self_paths_bind_a_pub_crate_fn_of_the_same_crate() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub mod a;\npub mod deep;\n"),
        ("pkg/src/a.rs", "pub(crate) fn f_crate() -> i32 {\n    1\n}\n"),
        ("pkg/src/deep/mod.rs", "pub mod leaf;\npub(crate) fn f_super() -> i32 {\n    2\n}\npub mod m;\npub fn via_self() {\n    self::m::f_self();\n}\n"),
        (
            "pkg/src/deep/leaf.rs",
            "pub fn go() {\n    crate::a::f_crate();\n    super::f_super();\n}\n",
        ),
        ("pkg/src/deep/m.rs", "pub(crate) fn f_self() -> i32 {\n    3\n}\n"),
    ]);
    assert_binds(
        &resolution,
        "pkg/src/deep/leaf.rs",
        "f_crate",
        "pkg/src/a.rs",
    );
    assert_binds(
        &resolution,
        "pkg/src/deep/leaf.rs",
        "f_super",
        "pkg/src/deep/mod.rs",
    );
    assert_binds(
        &resolution,
        "pkg/src/deep/mod.rs",
        "f_self",
        "pkg/src/deep/m.rs",
    );
}

/// rustc: no. `other_crate::f()` where `f` is `pub(crate)` in the other crate.
#[test]
fn k26_a_named_other_crate_pub_crate_fn_is_not_bound() {
    let resolution = resolve(&[
        ("a/src/lib.rs", "pub mod util;\n"),
        (
            "a/src/util.rs",
            "pub(crate) fn secret() -> i32 {\n    1\n}\n",
        ),
        ("b/src/lib.rs", "pub fn go() {\n    a::util::secret();\n}\n"),
    ]);
    assert_hidden(&resolution, "b/src/lib.rs", "secret");
}

/// rustc: yes. `pub(crate) use` re-exports a `pub(crate)` fn inside the crate; a
/// sibling module calls it by the facade path.
#[test]
#[ignore = "attack: pre-existing, red on 782b9f16 too: crate::f() through a pub(crate) use facade is not resolved"]
fn k27_a_pub_crate_use_facade_binds_the_pub_crate_fn_inside_its_crate() {
    let resolution = resolve(&[
        (
            "pkg/src/lib.rs",
            "mod a;\npub(crate) use a::b::helper;\npub mod user;\n",
        ),
        ("pkg/src/a/mod.rs", "pub mod b;\n"),
        (
            "pkg/src/a/b.rs",
            "pub(crate) fn helper() -> i32 {\n    1\n}\n",
        ),
        (
            "pkg/src/user.rs",
            "pub fn go() {\n    crate::helper();\n}\n",
        ),
    ]);
    assert_binds(&resolution, "pkg/src/user.rs", "helper", "pkg/src/a/b.rs");
}

/// rustc: yes. An associated fn marked `pub(crate)` called by type path from a
/// module of the same crate.
#[test]
fn k28_a_pub_crate_associated_fn_binds_inside_its_crate() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub mod gadget;\npub mod user;\n"),
        (
            "pkg/src/gadget.rs",
            "pub struct Gadget;\nimpl Gadget {\n    pub(crate) fn build() -> Gadget {\n        Gadget\n    }\n}\n",
        ),
        (
            "pkg/src/user.rs",
            "use crate::gadget::Gadget;\npub fn go() {\n    Gadget::build();\n}\n",
        ),
    ]);
    assert_eq!(
        call_targets(&resolution, "pkg/src/user.rs"),
        vec!["pkg/src/gadget.rs::Gadget.build".to_string()],
        "unresolved {:?}",
        unresolved_reasons(&resolution, "pkg/src/user.rs", "build")
    );
}

// ---------------------------------------------------------------------------
// Parity: cold, mixed (edited file fresh) and fully reloaded
// ---------------------------------------------------------------------------

fn rows(resolution: &ResolutionResult) -> Vec<String> {
    let mut rows: Vec<String> = resolution
        .edges
        .iter()
        .map(|edge| format!("{edge:?}"))
        .collect();
    rows.sort();
    rows
}

/// A third test that starts declaring `mod common;` changes the crate set of an
/// unchanged file: the edges of a build that reloads every unchanged file and
/// freshly extracts only the edited one must equal a cold build's.
#[test]
fn k29_adding_a_mod_declaration_to_a_third_test_matches_a_cold_build() {
    let before = owned(&[
        ("pkg/src/lib.rs", "pub fn lib_fn() {}\n"),
        (
            "pkg/tests/common/mod.rs",
            "pub(crate) fn shared() -> i32 {\n    1\n}\n",
        ),
        (
            "pkg/tests/a.rs",
            "mod common;\n#[test]\nfn t() {\n    crate::common::shared();\n}\n",
        ),
        ("pkg/tests/b.rs", "#[test]\nfn t() {\n    shared();\n}\n"),
    ]);
    let mut after = before.clone();
    after[3].1 = "mod common;\n#[test]\nfn t() {\n    crate::common::shared();\n}\n".to_string();

    let before_extractions = extract(&before);
    let cold_after = extract(&after);
    let mixed: Vec<Extraction> = after
        .iter()
        .enumerate()
        .map(|(index, (path, source))| {
            if before[index].1 == *source {
                reload(&before_extractions[index])
            } else {
                extract_file(path, source)
            }
        })
        .collect();
    let reloaded: Vec<Extraction> = cold_after.iter().map(reload).collect();

    let cold_edges = resolve_extractions(&cold_after, &[]);
    assert_eq!(rows(&cold_edges), rows(&resolve_extractions(&mixed, &[])));
    assert_eq!(
        rows(&cold_edges),
        rows(&resolve_extractions(&reloaded, &[]))
    );
    assert_binds(
        &cold_edges,
        "pkg/tests/b.rs",
        "shared",
        "pkg/tests/common/mod.rs",
    );
    let before_edges = resolve_extractions(&before_extractions, &[]);
    assert_hidden(&before_edges, "pkg/tests/b.rs", "shared");
}

/// Cold and reloaded agree on a fixture that mixes the shapes above: `pub(self)`,
/// a dual-declared `pub(super)` module, a `#[path]` module and a shared test
/// module.
#[test]
fn k30_a_reloaded_build_matches_a_cold_build_over_every_restricted_shape() {
    let files = owned(&[
        ("pkg/src/lib.rs", "mod util;\nmod a;\n#[path = \"impls/x_impl.rs\"]\nmod x;\npub fn go() {\n    crate::util::helper();\n    crate::x::xhelper();\n}\n"),
        ("pkg/src/main.rs", "mod util;\nfn main() {\n    crate::util::helper();\n}\n"),
        ("pkg/src/util.rs", "pub(super) fn helper() -> i32 {\n    1\n}\n"),
        ("pkg/src/impls/x_impl.rs", "pub(super) fn xhelper() -> i32 {\n    1\n}\n"),
        ("pkg/src/a/mod.rs", "mod child;\npub(self) fn own() -> i32 {\n    1\n}\n"),
        ("pkg/src/a/child.rs", "pub fn go() {\n    super::own();\n}\n"),
        ("pkg/tests/common/mod.rs", "pub(crate) fn shared() -> i32 {\n    1\n}\n"),
        ("pkg/tests/a.rs", "mod common;\n#[test]\nfn t() {\n    crate::common::shared();\n}\n"),
    ]);
    let cold = extract(&files);
    let reloaded: Vec<Extraction> = cold.iter().map(reload).collect();
    let cold_result = resolve_extractions(&cold, &[]);
    assert_eq!(
        rows(&cold_result),
        rows(&resolve_extractions(&reloaded, &[]))
    );
    // And the cold build keeps every edge rustc accepts.
    assert_binds(&cold_result, "pkg/src/lib.rs", "helper", "pkg/src/util.rs");
    assert_binds(
        &cold_result,
        "pkg/src/lib.rs",
        "xhelper",
        "pkg/src/impls/x_impl.rs",
    );
    assert_binds(
        &cold_result,
        "pkg/src/a/child.rs",
        "own",
        "pkg/src/a/mod.rs",
    );
    assert_binds(
        &cold_result,
        "pkg/tests/a.rs",
        "shared",
        "pkg/tests/common/mod.rs",
    );
}

/// rustc: yes. The glob form of k01: `use super::*;` names a `pub(self)` fn of
/// the parent.
#[test]
fn k01g_pub_self_fn_reaches_a_child_module_through_a_super_glob() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub mod a;\n"),
        (
            "pkg/src/a/mod.rs",
            "mod child;\npub(self) fn helper() -> i32 {\n    1\n}\n",
        ),
        (
            "pkg/src/a/child.rs",
            "use super::*;\npub fn go() {\n    helper();\n}\n",
        ),
    ]);
    assert_binds(
        &resolution,
        "pkg/src/a/child.rs",
        "helper",
        "pkg/src/a/mod.rs",
    );
}

/// rustc: yes (the `#[path]` form of k13 with a glob). Seventy tests each pull
/// `tests/common/mod.rs` in by `#[path]` and name its `pub(crate)` fn through
/// `use common::*;`. The walk from the shared module to its crate roots must
/// reach all seventy declarers.
#[test]
fn k31_seventy_tests_that_pull_one_module_in_by_path_all_bind_its_pub_crate_fn() {
    let mut files: Vec<(String, String)> = vec![
        (
            "pkg/src/lib.rs".to_string(),
            "pub fn lib_fn() {}\n".to_string(),
        ),
        (
            "pkg/tests/common/mod.rs".to_string(),
            "pub(crate) fn shared_helper() -> i32 {\n    1\n}\n".to_string(),
        ),
    ];
    let mut callers = Vec::new();
    for index in 0..70 {
        let path = format!("pkg/tests/t{index:02}.rs");
        files.push((
            path.clone(),
            "#[path = \"common/mod.rs\"]\nmod common;\nuse common::*;\n#[test]\nfn t() {\n    shared_helper();\n}\n"
                .to_string(),
        ));
        callers.push(path);
    }
    let resolution = resolve_extractions(&extract(&files), &[]);
    let lost: Vec<&String> = callers
        .iter()
        .filter(|caller| {
            call_files(&resolution, caller, "shared_helper")
                != vec!["pkg/tests/common/mod.rs".to_string()]
        })
        .collect();
    assert!(
        lost.is_empty(),
        "{} of 70 tests lost their edge to the shared module: {:?}",
        lost.len(),
        lost
    );
}

// ---------------------------------------------------------------------------
// Glob forms of the crate-identity tests. `crate::x::f()` from a tests/,
// examples/, build.rs or src/bin/<x>/main.rs root is not resolved by 782b9f16 or
// by the lane (it resolves against the literal `src`), so the qualified forms
// above never reach the lane's predicate from those roots. `mod x; use x::*;`
// does reach it, and is what these pin.
// ---------------------------------------------------------------------------

/// rustc: yes (scratch crate v06). The glob form of k06.
#[test]
fn k06g_pub_super_fn_of_tests_common_binds_through_a_glob() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub fn lib_fn() {}\n"),
        (
            "pkg/tests/common/mod.rs",
            "pub(super) fn helper() -> i32 {\n    1\n}\n",
        ),
        (
            "pkg/tests/a.rs",
            "mod common;\nuse common::*;\n#[test]\nfn t() {\n    helper();\n}\n",
        ),
    ]);
    assert_binds(
        &resolution,
        "pkg/tests/a.rs",
        "helper",
        "pkg/tests/common/mod.rs",
    );
}

/// rustc: yes (scratch crate v07g). The glob form of k07.
#[test]
fn k07g_pub_super_fn_of_a_path_attribute_module_binds_through_a_glob() {
    let resolution = resolve(&[
        (
            "pkg/src/lib.rs",
            "#[path = \"impls/x_impl.rs\"]\nmod x;\nuse x::*;\npub fn go() {\n    helper();\n}\n",
        ),
        (
            "pkg/src/impls/x_impl.rs",
            "pub(super) fn helper() -> i32 {\n    1\n}\n",
        ),
    ]);
    assert_binds(
        &resolution,
        "pkg/src/lib.rs",
        "helper",
        "pkg/src/impls/x_impl.rs",
    );
}

/// rustc: yes (scratch crate v08). The glob form of k08.
#[test]
fn k08g_pub_super_fn_under_a_bin_directory_target_binds_through_a_glob() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub fn lib_fn() {}\n"),
        (
            "pkg/src/bin/x/main.rs",
            "mod util;\nuse util::*;\nfn main() {\n    tool();\n}\n",
        ),
        (
            "pkg/src/bin/x/util.rs",
            "pub(super) fn tool() -> i32 {\n    1\n}\n",
        ),
    ]);
    assert_binds(
        &resolution,
        "pkg/src/bin/x/main.rs",
        "tool",
        "pkg/src/bin/x/util.rs",
    );
}

/// rustc: yes (scratch crate v14g). The glob form of k14.
#[test]
fn k14g_build_rs_names_a_pub_crate_fn_of_a_path_module_through_a_glob() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "mod config;\npub fn lib_go() {\n    crate::config::load();\n}\n"),
        ("pkg/src/config.rs", "pub(crate) fn load() -> i32 {\n    1\n}\n"),
        (
            "pkg/build.rs",
            "#[path = \"src/config.rs\"]\nmod config;\nuse config::*;\nfn main() {\n    load();\n}\n",
        ),
    ]);
    assert_binds(&resolution, "pkg/build.rs", "load", "pkg/src/config.rs");
}

/// rustc: yes (scratch crate v14g). The glob form of k15.
#[test]
fn k15g_build_rs_names_a_pub_crate_fn_of_its_own_helper_module_through_a_glob() {
    let resolution = resolve_with(
        &[
            ("pkg/src/lib.rs", "pub fn lib_fn() {}\n"),
            (
                "pkg/build.rs",
                "mod helper;\nuse helper::*;\nfn main() {\n    generate();\n}\n",
            ),
            (
                "pkg/helper.rs",
                "pub(crate) fn generate() -> i32 {\n    1\n}\n",
            ),
        ],
        &[manifest("pkg", None, &[])],
    );
    assert_binds(&resolution, "pkg/build.rs", "generate", "pkg/helper.rs");
}

/// rustc: yes (scratch crate v14g). The glob form of k16.
#[test]
fn k16g_an_example_directory_target_names_its_sibling_modules_pub_crate_fn_through_a_glob() {
    let resolution = resolve(&[
        ("pkg/src/lib.rs", "pub fn lib_fn() {}\n"),
        (
            "pkg/examples/x/main.rs",
            "mod util;\nuse util::*;\nfn main() {\n    demo();\n}\n",
        ),
        (
            "pkg/examples/x/util.rs",
            "pub(crate) fn demo() -> i32 {\n    1\n}\n",
        ),
        ("pkg/examples/y.rs", "fn main() {\n    demo();\n}\n"),
    ]);
    assert_binds(
        &resolution,
        "pkg/examples/x/main.rs",
        "demo",
        "pkg/examples/x/util.rs",
    );
    assert_hidden(&resolution, "pkg/examples/y.rs", "demo");
}

/// rustc: yes (scratch crate v14g). The glob form of k17.
#[test]
fn k17g_a_nested_package_keeps_its_own_test_crates_through_a_glob() {
    let resolution = resolve_with(
        &[
            ("outer/src/lib.rs", "pub fn outer_fn() {}\n"),
            ("outer/inner/src/lib.rs", "pub fn inner_fn() {}\n"),
            (
                "outer/inner/tests/t.rs",
                "mod common;\nuse common::*;\n#[test]\nfn t() {\n    test_helper();\n}\n",
            ),
            (
                "outer/inner/tests/common/mod.rs",
                "pub(crate) fn test_helper() -> i32 {\n    1\n}\n",
            ),
            (
                "outer/tests/o.rs",
                "#[test]\nfn o() {\n    test_helper();\n}\n",
            ),
        ],
        &[
            manifest("outer", None, &[]),
            manifest("outer/inner", None, &[]),
        ],
    );
    assert_binds(
        &resolution,
        "outer/inner/tests/t.rs",
        "test_helper",
        "outer/inner/tests/common/mod.rs",
    );
    assert_hidden(&resolution, "outer/tests/o.rs", "test_helper");
}

/// rustc: yes (scratch crate v14g). The glob form of k22.
#[test]
fn k22g_unowned_script_and_its_module_name_each_others_pub_crate_fn_through_a_glob() {
    let resolution = resolve(&[
        (
            "scripts/gen/main.rs",
            "mod helpers;\nuse helpers::*;\nfn main() {\n    emit();\n}\n",
        ),
        (
            "scripts/gen/helpers.rs",
            "pub(crate) fn emit() -> i32 {\n    1\n}\n",
        ),
    ]);
    assert_binds(
        &resolution,
        "scripts/gen/main.rs",
        "emit",
        "scripts/gen/helpers.rs",
    );
}
