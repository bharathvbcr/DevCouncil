//! Rust calls whose callee the file's own scopes or a chain of globs name, and
//! that used to end without an edge or on the corpus-unique guess.
//!
//! Each rule is stated with the build error that makes it safe, and each has a
//! control: the nearest shape where the answer is not proven keeps no edge.
//!
//! * `use anyhow::anyhow;` binds the crate's macro and leaves the path root
//!   `anyhow` the crate, so `bail!` beside it is still anyhow's.
//! * A `use` under a `cfg` that covers the whole scope it is written in is in
//!   every build that has a use in that scope.
//! * Two declarations of one name in two modules of a file: the scope walk
//!   names the one in scope.
//! * A glob of a module publishes what that module's own globs bring, and a
//!   file in that chain whose only item macros are the std `thread_local!` is
//!   held whole: the macro declares the statics it names and nothing else.
//! * A statement macro of the crate whose definition, and whose tokens at the
//!   invocation, hold nothing that can declare a name leaves its scope known.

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

fn resolve(files: &[(&str, &str)]) -> ResolutionResult {
    let extractions = extract(files);
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).unwrap()
}

/// A crate at the root whose manifest names `dependencies`, each
/// `(name the code writes, package)`.
fn resolve_with_dependencies(
    dependencies: &[(&str, Option<&str>)],
    files: &[(&str, &str)],
) -> ResolutionResult {
    let extractions = extract(files);
    let manifests = devmap_extract::ProjectManifests {
        rust_crates: vec![devmap_extract::RustCrateManifest {
            dir: String::new(),
            names: vec!["app".to_string()],
            dependencies: dependencies
                .iter()
                .map(|(name, package)| devmap_extract::RustDependency {
                    name: name.to_string(),
                    package: package.map(str::to_string),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut resolver = Resolver::new();
    resolver.index_project_manifests(&manifests);
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).unwrap()
}

/// `(target, tier)` of every `Calls` edge out of a caller whose name ends with
/// `caller`.
fn calls_from(result: &ResolutionResult, caller: &str) -> Vec<(String, &'static str)> {
    let mut rows: Vec<_> = result
        .edges
        .iter()
        .filter(|edge| edge.edge_kind == EdgeKind::Calls && edge.source_symbol.ends_with(caller))
        .map(|edge| {
            let tier = match edge.resolution.as_deref() {
                Some(Resolution::SameFile { .. }) => "SameFile",
                Some(Resolution::ImportScoped { .. }) => "ImportScoped",
                Some(Resolution::UniqueGlobal { .. }) => "UniqueGlobal",
                Some(Resolution::SamePackage { .. }) => "SamePackage",
                _ => "other",
            };
            (edge.target_symbol.clone(), tier)
        })
        .collect();
    rows.sort();
    rows.dedup();
    rows
}

fn has(result: &ResolutionResult, caller: &str, target: &str, tier: &str) -> bool {
    calls_from(result, caller)
        .iter()
        .any(|(to, how)| to == target && *how == tier)
}

// ------------------------------------------------- `use anyhow::anyhow;`

const ANYHOW_USER: &str = "\
use anyhow::{anyhow, bail, Result};

fn helper() -> u8 {
    1
}

pub fn run(flag: bool) -> Result<u8> {
    bail!(\"no\");
    let _ = anyhow!(\"x\");
    Ok(helper())
}
";

#[test]
fn importing_the_anyhow_macro_leaves_bail_anyhows() {
    let result = resolve_with_dependencies(&[("anyhow", None)], &[("src/lib.rs", ANYHOW_USER)]);
    assert!(
        has(&result, "::run", "src/lib.rs::helper", "SameFile"),
        "`use anyhow::anyhow;` binds a macro, not the path root; got {:?}",
        calls_from(&result, "::run")
    );
}

/// Control: under a manifest that says `anyhow` is another package, `use
/// anyhow::anyhow;` may bind a module of that package, and `bail` is then no
/// macro the index knows.
#[test]
fn a_renamed_anyhow_dependency_keeps_the_root_in_doubt() {
    let result = resolve_with_dependencies(
        &[("anyhow", Some("not-anyhow"))],
        &[("src/lib.rs", ANYHOW_USER)],
    );
    assert!(
        calls_from(&result, "::run").is_empty(),
        "got {:?}",
        calls_from(&result, "::run")
    );
}

/// Control: a module of the crate named `anyhow` is what `anyhow::bail` may
/// name, whatever else is imported.
#[test]
fn a_module_named_anyhow_keeps_the_root_in_doubt() {
    let result = resolve_with_dependencies(
        &[("anyhow", None)],
        &[
            ("src/lib.rs", "mod anyhow;\nmod user;\n"),
            (
                "src/anyhow.rs",
                "#[macro_export]\nmacro_rules! bail { ($($t:tt)+) => { use $($t)+; }; }\n",
            ),
            (
                "src/user.rs",
                "use anyhow::{anyhow, bail};\nfn helper() -> u8 {\n    1\n}\npub fn run() -> u8 {\n    bail!(crate::other);\n    helper()\n}\n",
            ),
        ],
    );
    assert!(
        calls_from(&result, "user.rs::run").is_empty(),
        "got {:?}",
        calls_from(&result, "user.rs::run")
    );
}

/// Control: `alloc::alloc` is a module, so the same shape with another root
/// name is not taken for a macro import.
#[test]
fn a_use_of_a_module_named_like_its_crate_still_shadows_the_root() {
    let result = resolve_with_dependencies(
        &[],
        &[(
            "src/lib.rs",
            "extern crate alloc;\nuse alloc::alloc;\nfn helper() -> u8 {\n    1\n}\npub fn run() -> u8 {\n    alloc::vec![1u8];\n    helper()\n}\n",
        )],
    );
    assert!(
        calls_from(&result, "::run").is_empty(),
        "got {:?}",
        calls_from(&result, "::run")
    );
}

// ------------------------------------------- a `cfg` over the whole scope

#[test]
fn a_named_use_of_the_parent_in_a_gated_test_module_binds() {
    let result = resolve(&[(
        "src/lib.rs",
        "\
fn helper(x: u8) -> u8 {
    x
}

#[cfg(test)]
mod tests {
    use super::helper;

    fn t() -> u8 {
        helper(1)
    }
}
",
    )]);
    assert!(
        has(&result, "::t", "src/lib.rs::helper", "SameFile"),
        "the gate covers the module, the `use` and the call alike; got {:?}",
        calls_from(&result, "::t")
    );
}

#[test]
fn a_named_use_in_a_test_fn_of_a_gated_module_beside_a_glob_binds() {
    let result = resolve(&[(
        "src/lib.rs",
        "\
fn helper(x: u8) -> u8 {
    x
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t() -> u8 {
        use super::helper;
        helper(1)
    }
}
",
    )]);
    assert!(
        has(&result, "::t", "src/lib.rs::helper", "SameFile"),
        "got {:?}",
        calls_from(&result, "::t")
    );
}

/// Control: a gate written on the `use` itself is narrower than the scope, so
/// the import may be absent where the call is compiled.
#[test]
fn a_use_gated_on_its_own_stays_unbound() {
    let result = resolve(&[(
        "src/lib.rs",
        "\
fn helper(x: u8) -> u8 {
    x
}

mod tests {
    #[cfg(unix)]
    use super::helper;

    fn t() -> u8 {
        helper(1)
    }
}
",
    )]);
    assert!(
        calls_from(&result, "::t").is_empty(),
        "got {:?}",
        calls_from(&result, "::t")
    );
}

/// Control: two modules of one name under different gates are variants of each
/// other, and a `use` in either is read as gated.
#[test]
fn a_use_in_a_module_with_a_cfg_twin_stays_unbound() {
    let result = resolve(&[(
        "src/lib.rs",
        "\
fn helper(x: u8) -> u8 {
    x
}

#[cfg(unix)]
mod imp {
    use super::helper;
    pub fn t() -> u8 {
        helper(1)
    }
}

#[cfg(windows)]
mod imp {
    use super::helper;
    pub fn t() -> u8 {
        helper(2)
    }
}
",
    )]);
    assert!(
        calls_from(&result, "::t").is_empty(),
        "got {:?}",
        calls_from(&result, "::t")
    );
}

// --------------------------------- one name, two modules of the same file

const TWO_SCRATCHES: &str = "\
pub fn top() -> u8 {
    0
}

mod first {
    fn scratch() -> u8 {
        1
    }
    pub fn a() -> u8 {
        scratch()
    }
}

mod second {
    use super::*;
    fn scratch() -> u8 {
        2
    }
    pub fn b() -> u8 {
        scratch() + top()
    }
}

mod third {
    use super::first_pub::scratch;
    pub fn c() -> u8 {
        scratch()
    }
}

mod first_pub {
    pub fn scratch() -> u8 {
        3
    }
}

mod fourth {
    pub fn d() -> u8 {
        scratch()
    }
}
";

#[test]
fn a_name_declared_in_two_modules_binds_the_one_in_scope() {
    let result = resolve(&[
        ("src/lib.rs", TWO_SCRATCHES),
        ("src/other.rs", "pub fn scratch() -> u8 {\n    9\n}\n"),
    ]);
    let extraction = extract_file("src/lib.rs", TWO_SCRATCHES);
    // The three declarations, in source order: `first`, `second`, `first_pub`.
    let mut declared: Vec<(usize, String)> = extraction
        .symbols
        .iter()
        .filter(|symbol| symbol.name == "scratch")
        .map(|symbol| (symbol.span.start_byte, symbol.qualified_name.clone()))
        .collect();
    declared.sort();
    assert_eq!(declared.len(), 3, "{declared:?}");
    let (in_first, in_second, in_first_pub) = (&declared[0].1, &declared[1].1, &declared[2].1);
    assert_eq!(
        calls_from(&result, "::a"),
        vec![(in_first.clone(), "SameFile")]
    );
    assert!(
        has(&result, "::b", in_second, "SameFile")
            && !has(&result, "::b", in_first, "SameFile")
            && !has(&result, "::b", in_first_pub, "SameFile"),
        "a module's own item outranks nothing else here; got {:?}",
        calls_from(&result, "::b")
    );
    assert_eq!(
        calls_from(&result, "::c"),
        vec![(in_first_pub.clone(), "SameFile")],
        "a `use` of a module of this file names that module's declaration"
    );
    assert!(
        calls_from(&result, "::d").is_empty(),
        "no `scratch` is in scope in `fourth`; got {:?}",
        calls_from(&result, "::d")
    );
}

#[test]
fn a_type_declared_in_two_modules_binds_the_one_in_scope() {
    let source = "\
mod first {
    pub struct Fixture;
    pub fn a(_f: &Fixture) {}
}

mod second {
    pub struct Fixture;
    pub fn b(_f: &Fixture) {}
}
";
    let result = resolve(&[("src/lib.rs", source)]);
    let extraction = extract_file("src/lib.rs", source);
    let mut declared: Vec<(usize, String)> = extraction
        .symbols
        .iter()
        .filter(|symbol| symbol.name == "Fixture")
        .map(|symbol| (symbol.span.start_byte, symbol.qualified_name.clone()))
        .collect();
    declared.sort();
    assert_eq!(declared.len(), 2, "{declared:?}");
    let references = |from: &str| -> Vec<String> {
        result
            .edges
            .iter()
            .filter(|edge| {
                edge.edge_kind == EdgeKind::References && edge.source_symbol.ends_with(from)
            })
            .map(|edge| edge.target_symbol.clone())
            .collect()
    };
    assert_eq!(references("::a"), vec![declared[0].1.clone()]);
    assert_eq!(references("::b"), vec![declared[1].1.clone()]);
}

// ------------------------------------------------ a glob through the parent

/// `user.rs` writes `use super::*;`, the parent re-exports its children by
/// glob, and the callee is declared in a sibling. A second `from_a` elsewhere
/// in the corpus takes the corpus-unique guess away, so only the glob chain
/// can answer.
fn glob_tree<'a>(
    lib: &'a str,
    parent: &'a str,
    a: &'a str,
    extra: &[(&'a str, &'a str)],
) -> Vec<(&'a str, &'a str)> {
    let mut files = vec![
        ("src/lib.rs", lib),
        ("src/elsewhere.rs", "pub fn from_a() -> u8 {\n    7\n}\n"),
        ("src/p.rs", parent),
        ("src/p/a.rs", a),
        (
            "src/p/user.rs",
            "use super::*;\npub(crate) fn user() -> u8 {\n    from_a()\n}\n",
        ),
    ];
    files.extend_from_slice(extra);
    files
}

const LIB: &str = "mod p;\nmod elsewhere;\n";
const PARENT: &str =
    "mod a;\nmod user;\npub(crate) use self::a::*;\npub(crate) use self::user::*;\n";
const A_PLAIN: &str = "pub(crate) fn from_a() -> u8 {\n    1\n}\n";
/// The declaring file holds a `thread_local!`, as an item.
const A_WITH_THREAD_LOCAL: &str = "\
use std::cell::Cell;
thread_local! {
    static DEPTH: Cell<u8> = const { Cell::new(0) };
}
pub(crate) fn from_a() -> u8 {
    DEPTH.with(|d| d.get())
}
";

fn proven() -> Vec<(String, &'static str)> {
    vec![("src/p/a.rs::from_a".to_string(), "ImportScoped")]
}

#[test]
fn a_glob_of_the_parent_reaches_a_sibling_the_parent_re_exports() {
    let result = resolve(&glob_tree(LIB, PARENT, A_PLAIN, &[]));
    assert_eq!(calls_from(&result, "::user"), proven());
}

/// The std `thread_local!` declares the statics it names and nothing else, so a
/// file whose only item macros are that one is held whole.
#[test]
fn a_thread_local_in_the_chain_leaves_it_whole() {
    let result = resolve(&glob_tree(LIB, PARENT, A_WITH_THREAD_LOCAL, &[]));
    assert_eq!(calls_from(&result, "::user"), proven());
    // In the parent, and written through `std::`.
    let parent = format!("{PARENT}std::thread_local! {{\n    static SEEN: u8 = 0;\n}}\n");
    let result = resolve(&glob_tree(LIB, &parent, A_PLAIN, &[]));
    assert_eq!(calls_from(&result, "::user"), proven());
}

/// Control: any other item macro may declare a `from_a` of its own.
#[test]
fn another_item_macro_in_the_chain_keeps_the_name_unproven() {
    let a = "mk_items!();\npub(crate) fn from_a() -> u8 {\n    1\n}\n";
    let result = resolve(&glob_tree(LIB, PARENT, a, &[]));
    assert!(
        calls_from(&result, "::user").is_empty(),
        "got {:?}",
        calls_from(&result, "::user")
    );
    let a = format!("{A_WITH_THREAD_LOCAL}mk_items!();\n");
    let result = resolve(&glob_tree(LIB, PARENT, &a, &[]));
    assert!(
        calls_from(&result, "::user").is_empty(),
        "got {:?}",
        calls_from(&result, "::user")
    );
}

/// Control: a `thread_local` the crate defines, imports from elsewhere, or may
/// get from a `#[macro_use]` crate is not known to be the std one; nor is the
/// std one in scope by itself in a `#![no_std]` crate.
#[test]
fn a_thread_local_that_may_be_rebound_keeps_the_chain_opaque() {
    for (why, lib, extra) in [
        (
            "defined in the crate",
            "macro_rules! thread_local { ($($t:tt)*) => { pub(crate) fn from_a() -> u8 { 9 } }; }\nmod p;\nmod elsewhere;\n",
            None,
        ),
        (
            "imported from another crate",
            "mod p;\nmod elsewhere;\nmod importer;\n",
            Some(("src/importer.rs", "use dep::thread_local;\n")),
        ),
        (
            "a `#[macro_use]` crate",
            "#[macro_use]\nextern crate dep;\nmod p;\nmod elsewhere;\n",
            None,
        ),
        ("no std prelude", "#![no_std]\nmod p;\nmod elsewhere;\n", None),
    ] {
        let extra: Vec<(&str, &str)> = extra.into_iter().collect();
        let result = resolve(&glob_tree(lib, PARENT, A_WITH_THREAD_LOCAL, &extra));
        assert!(
            calls_from(&result, "::user").is_empty(),
            "{why}: got {:?}",
            calls_from(&result, "::user")
        );
    }
}

/// Control: the statics a `thread_local!` names are names of its module. One
/// called like the callee is a second publisher (in a sibling) or shadows the
/// glob (in the parent), and the symbol table holds neither.
#[test]
fn a_thread_local_static_of_the_same_name_keeps_the_name_unproven() {
    let statics = "thread_local! {\n    pub(crate) static from_a: u8 = 0;\n}\n";
    let parent_with_b = "mod a;\nmod b;\nmod user;\npub(crate) use self::a::*;\npub(crate) use self::b::*;\npub(crate) use self::user::*;\n";
    let result = resolve(&glob_tree(
        LIB,
        parent_with_b,
        A_PLAIN,
        &[("src/p/b.rs", statics)],
    ));
    assert!(
        calls_from(&result, "::user").is_empty(),
        "a sibling's static: got {:?}",
        calls_from(&result, "::user")
    );
    let parent = format!("{PARENT}{statics}");
    let result = resolve(&glob_tree(LIB, &parent, A_PLAIN, &[]));
    assert!(
        calls_from(&result, "::user").is_empty(),
        "the parent's static: got {:?}",
        calls_from(&result, "::user")
    );
}

/// Control: two siblings that both declare the name make the glob ambiguous,
/// whatever else is known.
#[test]
fn two_siblings_that_declare_the_name_bind_neither() {
    let parent = "mod a;\nmod b;\nmod user;\npub(crate) use self::a::*;\npub(crate) use self::b::*;\npub(crate) use self::user::*;\n";
    let result = resolve(&glob_tree(LIB, parent, A_PLAIN, &[("src/p/b.rs", A_PLAIN)]));
    assert!(
        calls_from(&result, "::user").is_empty(),
        "got {:?}",
        calls_from(&result, "::user")
    );
}

// ------------------------------------- a macro of the crate that declares nothing

const OUTLN: &str = "\
macro_rules! outln {
    ($($argument:tt)*) => {
        $crate::write_stdout(format_args!(\"{}\\n\", format_args!($($argument)*)))
    };
}
pub fn write_stdout(_a: std::fmt::Arguments<'_>) {}
";

/// `head` is written above `run`, `statement` is the first statement of `run`,
/// which then calls the module's `helper`.
fn macro_user(head: &str, statement: &str) -> String {
    format!(
        "{head}\nfn helper() -> u8 {{\n    1\n}}\n\npub fn run() -> u8 {{\n    {statement}\n    helper()\n}}\n"
    )
}

fn run_calls_helper(files: &[(&str, &str)]) -> bool {
    let result = resolve(files);
    has(&result, "user.rs::run", "src/user.rs::helper", "SameFile")
}

#[test]
fn a_statement_macro_of_the_crate_that_declares_nothing_leaves_the_scope_known() {
    let lib = format!("{OUTLN}mod user;\n");
    for statement in [
        "outln!(\"x {}\", 1);",
        "outln!();",
        "outln!(\"{}\", format!(\"{}\", 2));",
    ] {
        let user = macro_user("", statement);
        assert!(
            run_calls_helper(&[("src/lib.rs", &lib), ("src/user.rs", &user)]),
            "{statement}"
        );
    }
}

/// Controls: each is the nearest shape in which the macro, or what it is
/// handed, may declare a `helper` in `run`'s body.
#[test]
fn a_macro_that_may_declare_keeps_the_scope_unknown() {
    let user = |statement: &str| macro_user("", statement);
    let cases: Vec<(&str, String, String)> = vec![
        (
            "the definition writes an item",
            "macro_rules! outln { ($($a:tt)*) => { fn helper() -> u8 { 2 } }; }\nmod user;\n"
                .to_string(),
            user("outln!(1);"),
        ),
        (
            "the definition passes its tokens on and is handed an item",
            "macro_rules! outln { ($($a:tt)*) => { $($a)* }; }\nmod user;\n".to_string(),
            user("outln!(fn helper() -> u8 { 2 });"),
        ),
        (
            "the definition passes its tokens on and is handed a `use`",
            "macro_rules! outln { ($($a:tt)*) => { $($a)* }; }\nmod user;\nmod other;\n"
                .to_string(),
            user("outln!(use crate::other::helper;);"),
        ),
        (
            "the definition invokes a macro that writes an item",
            "macro_rules! inner { () => { fn helper() -> u8 { 2 } }; }\nmacro_rules! outln { ($($a:tt)*) => { inner!() }; }\nmod user;\n"
                .to_string(),
            user("outln!(1);"),
        ),
        (
            "it is handed an invocation of a macro that writes an item",
            format!("macro_rules! inner {{ () => {{ fn helper() -> u8 {{ 2 }} }}; }}\n{OUTLN}mod user;\n"),
            user("outln!(\"{}\", inner!());"),
        ),
        (
            "a second definition of the name in the crate writes an item",
            format!("{OUTLN}mod user;\nmod loud;\n"),
            user("outln!(1);"),
        ),
        (
            "a `use` of the crate binds the name from elsewhere",
            format!("{OUTLN}mod user;\nmod importer;\n"),
            user("outln!(1);"),
        ),
        (
            "a glob the index cannot follow is in scope",
            format!("{OUTLN}mod user;\n"),
            macro_user("use dep::*;", "outln!(1);"),
        ),
        (
            "the macro is not one the crate defines",
            "mod user;\n".to_string(),
            user("outln!(1);"),
        ),
    ];
    for (why, lib, user) in &cases {
        let files: Vec<(&str, &str)> = vec![
            ("src/lib.rs", lib),
            ("src/user.rs", user),
            ("src/other.rs", "pub fn helper() -> u8 {\n    3\n}\n"),
            (
                "src/loud.rs",
                "macro_rules! outln { () => { fn helper() -> u8 { 4 } }; }\n",
            ),
            (
                "src/importer.rs",
                "use dep::outln;\npub fn i() {\n    outln!();\n}\n",
            ),
        ];
        // `loud.rs` and `importer.rs` belong to the crate only where `lib`
        // mounts them, but the facts are per crate directory, so they are left
        // out of the other cases.
        let files: Vec<(&str, &str)> = files
            .into_iter()
            .filter(|(path, _)| match *path {
                "src/loud.rs" => lib.contains("mod loud;"),
                "src/importer.rs" => lib.contains("mod importer;"),
                _ => true,
            })
            .collect();
        let result = resolve(&files);
        assert!(
            calls_from(&result, "user.rs::run")
                .iter()
                .all(|(to, _)| to != "src/user.rs::helper"),
            "{why}: got {:?}",
            calls_from(&result, "user.rs::run")
        );
    }
}
