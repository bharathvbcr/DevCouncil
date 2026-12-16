//! Tests for Rust primitive/slice binder typing, direct constructor/macro/literal
//! receiver typing, `std::`/`core::`/`alloc::` `@mod` external classification,
//! `Result`/`Drop` prelude shadow refinement, and repo-local extension-trait guards.

use devmap_extract::extract_file;
use devmap_extract::model::Extraction;
use devmap_resolve::model::{ResolutionResult, UnresolvedClass};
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

fn unresolved_classes<'a>(
    res: &'a ResolutionResult,
    callee: &str,
    receiver_substr: &str,
) -> Vec<&'a UnresolvedClass> {
    res.unresolved
        .iter()
        .filter(|row| {
            row.callee_name == callee
                && row
                    .receiver
                    .as_deref()
                    .is_some_and(|r| r.contains(receiver_substr))
        })
        .map(|row| &row.class)
        .collect()
}

#[test]
fn direct_constructor_macro_and_literal_bindings_classify_as_builtin_or_external() {
    let res = resolve(&[(
        "src/direct.rs",
        r#"
use std::collections::BTreeMap;

pub struct Decoy;
impl Decoy {
    pub fn push(&mut self, _v: &str) {}
    pub fn push_str(&mut self, _v: &str) {}
    pub fn is_empty(&self) -> bool { false }
    pub fn insert(&mut self, _k: usize, _v: usize) {}
}

pub fn drive() {
    let mut lines = Vec::new();
    lines.push("a");

    let mut owned = String::from("hi");
    owned.push_str("!");

    let mut macro_vec = vec!["x"];
    macro_vec.push("y");

    let mut formatted = format!("hello {}", 1);
    formatted.push_str("!");

    let literal = "abc";
    let _ = literal.is_empty();

    let mut map = BTreeMap::new();
    map.insert(1, 2);
}
"#,
    )]);

    assert_eq!(
        unresolved_classes(&res, "push", "lines"),
        vec![&UnresolvedClass::Builtin],
        "Vec::new() direct receiver should classify as Builtin: {:?}",
        res.unresolved
    );
    assert_eq!(
        unresolved_classes(&res, "push_str", "owned"),
        vec![&UnresolvedClass::Builtin],
        "String::from() direct receiver should classify as Builtin: {:?}",
        res.unresolved
    );
    assert_eq!(
        unresolved_classes(&res, "push", "macro_vec"),
        vec![&UnresolvedClass::Builtin],
        "vec![] direct receiver should classify as Builtin: {:?}",
        res.unresolved
    );
    assert_eq!(
        unresolved_classes(&res, "push_str", "formatted"),
        vec![&UnresolvedClass::Builtin],
        "format!() direct receiver should classify as Builtin: {:?}",
        res.unresolved
    );
    assert_eq!(
        unresolved_classes(&res, "is_empty", "literal"),
        vec![&UnresolvedClass::Builtin],
        "string literal direct receiver should classify as Builtin: {:?}",
        res.unresolved
    );
    let map_classes = unresolved_classes(&res, "insert", "map");
    assert!(
        map_classes
            .iter()
            .all(|c| matches!(c, UnresolvedClass::External { .. }))
            && !map_classes.is_empty(),
        "BTreeMap::new() direct receiver should classify as External, got {map_classes:?}"
    );
}

#[test]
fn primitive_and_slice_receivers_classify_as_builtin() {
    let res = resolve(&[(
        "src/prims.rs",
        r#"
pub struct Decoy;
impl Decoy {
    pub fn is_empty(&self) -> bool { false }
    pub fn saturating_sub(&self, _n: usize) -> usize { 0 }
    pub fn len(&self) -> usize { 0 }
}

pub fn inspect(callee_name: &str, count: usize, bytes: &[u8]) {
    let _ = callee_name.is_empty();
    let _ = count.saturating_sub(1);
    let _ = bytes.len();
    let local_ref: &str = callee_name;
    let _ = local_ref.is_empty();
}
"#,
    )]);

    assert_eq!(
        unresolved_classes(&res, "is_empty", "callee_name"),
        vec![&UnresolvedClass::Builtin],
        "&str parameter receiver should classify as Builtin: {:?}",
        res.unresolved
    );
    assert_eq!(
        unresolved_classes(&res, "saturating_sub", "count"),
        vec![&UnresolvedClass::Builtin],
        "usize parameter receiver should classify as Builtin: {:?}",
        res.unresolved
    );
    assert_eq!(
        unresolved_classes(&res, "len", "bytes"),
        vec![&UnresolvedClass::Builtin],
        "&[u8] slice parameter receiver should classify as Builtin: {:?}",
        res.unresolved
    );
    assert_eq!(
        unresolved_classes(&res, "is_empty", "local_ref"),
        vec![&UnresolvedClass::Builtin],
        "typed local &str receiver should classify as Builtin: {:?}",
        res.unresolved
    );
}

#[test]
fn std_core_alloc_qualified_direct_receivers_classify_as_external_without_imports() {
    let res = resolve(&[(
        "src/qualified.rs",
        r#"
pub struct Decoy;
impl Decoy {
    pub fn arg(&mut self, _a: &str) -> &mut Self { self }
    pub fn write_str(&mut self, _s: &str) {}
}

pub fn run_param(cmd_param: &mut std::process::Command) {
    cmd_param.arg("status");
}

pub fn run_ctor() {
    let mut cmd_local = std::process::Command::new("git");
    cmd_local.arg("status");
}

pub fn run_core(fmt_param: &mut core::fmt::Formatter<'_>) {
    fmt_param.write_str("ok");
}
"#,
    )]);

    assert_eq!(
        unresolved_classes(&res, "arg", "cmd_param"),
        vec![&UnresolvedClass::External {
            module: "std".to_string()
        }],
        "std::process::Command parameter receiver should classify as External without use imports: {:?}",
        res.unresolved
    );
    assert_eq!(
        unresolved_classes(&res, "arg", "cmd_local"),
        vec![&UnresolvedClass::External {
            module: "std".to_string()
        }],
        "std::process::Command::new() direct receiver should classify as External without use imports: {:?}",
        res.unresolved
    );
    assert_eq!(
        unresolved_classes(&res, "write_str", "fmt_param"),
        vec![&UnresolvedClass::External {
            module: "core".to_string()
        }],
        "core::fmt::Formatter parameter receiver should classify as External without use imports: {:?}",
        res.unresolved
    );
}

#[test]
fn result_type_alias_and_drop_method_do_not_veto_prelude_type_or_heritage() {
    let res = resolve(&[
        (
            "src/com.rs",
            r#"
pub struct MyErr;
pub type Result<T> = std::result::Result<T, MyErr>;

pub struct ComDropTarget;
impl ComDropTarget {
    #[allow(non_snake_case)]
    pub fn Drop(&self) {}
}
"#,
        ),
        (
            "src/use_prelude.rs",
            r#"
pub struct Guard;

impl Drop for Guard {
    fn drop(&mut self) {}
}

pub fn take_drop<T: Drop>(_t: T) {}
pub fn produce() -> Result<i32, ()> { Ok(1) }
"#,
        ),
    ]);

    let result_refs: Vec<_> = res
        .unresolved
        .iter()
        .filter(|r| r.source_file == "src/use_prelude.rs" && r.callee_name == "Result")
        .collect();
    assert!(
        !result_refs.is_empty()
            && result_refs
                .iter()
                .all(|r| r.class == UnresolvedClass::Builtin),
        "Result type references should classify as Builtin when only a Result type alias exists: {result_refs:?}"
    );

    let drop_refs: Vec<_> = res
        .unresolved
        .iter()
        .filter(|r| r.source_file == "src/use_prelude.rs" && r.callee_name == "Drop")
        .collect();
    assert!(
        drop_refs.len() >= 2
            && drop_refs
                .iter()
                .all(|r| r.class == UnresolvedClass::Builtin),
        "Drop Type and HeritageInterface references should classify as Builtin when only a Method named Drop exists: {drop_refs:?}"
    );

    // Positive shadowing control: real struct/trait declarations still veto Builtin.
    let shadowed = resolve(&[
        (
            "src/shadow_a.rs",
            r#"
pub struct Result;
pub trait Drop {}
"#,
        ),
        (
            "src/shadow_b.rs",
            r#"
pub struct Result;
pub trait Drop {}
"#,
        ),
        (
            "src/consumer.rs",
            r#"
pub struct Holder;
impl Drop for Holder {}
pub fn make() -> Result { loop {} }
"#,
        ),
    ]);
    for row in shadowed.unresolved.iter().filter(|r| {
        r.source_file == "src/consumer.rs" && matches!(r.callee_name.as_str(), "Result" | "Drop")
    }) {
        assert_ne!(
            row.class,
            UnresolvedClass::Builtin,
            "real corpus struct/trait declarations must continue to veto Builtin: {row:?}"
        );
    }
}

#[test]
fn negative_direct_receivers_with_local_extension_traits_never_classify_as_builtin_or_external() {
    let res = resolve(&[(
        "src/ext_guard.rs",
        r#"
use std::path::{Path, PathBuf};

pub trait StrExt {
    fn shout(&self) -> String;
}
impl StrExt for str {
    fn shout(&self) -> String { String::new() }
}
impl StrExt for String {
    fn shout(&self) -> String { String::new() }
}

pub trait PathExt {
    fn clean_rel(&self) -> String;
}
impl PathExt for Path {
    fn clean_rel(&self) -> String { String::new() }
}
impl PathExt for PathBuf {
    fn clean_rel(&self) -> String { String::new() }
}

pub trait CmdExtA {
    fn output_locked(&mut self);
}
pub trait CmdExtB {
    fn output_locked(&mut self);
}
impl CmdExtA for std::process::Command {
    fn output_locked(&mut self) {}
}
impl CmdExtB for std::process::Command {
    fn output_locked(&mut self) {}
}

pub fn drive(s_param: &str, owned_param: String, p_param: &Path, pb_param: PathBuf, cmd_param: &mut std::process::Command) {
    let _ = s_param.shout();
    let _ = owned_param.shout();
    let lit = "hi";
    let _ = lit.shout();
    let _ = p_param.clean_rel();
    let _ = pb_param.clean_rel();
    cmd_param.output_locked();
    let mut cmd_local = std::process::Command::new("git");
    cmd_local.output_locked();
}
"#,
    )]);

    for callee in ["shout", "clean_rel", "output_locked"] {
        for row in res.unresolved.iter().filter(|r| r.callee_name == callee) {
            assert!(
                !matches!(
                    row.class,
                    UnresolvedClass::Builtin | UnresolvedClass::External { .. }
                ),
                "direct receiver call `{callee}` with repo-local extension trait must never be Builtin/External: {row:?}"
            );
        }
    }
}

#[test]
fn review_guardrails_macro_origin_nested_args_shadowing_fallible_ctor_and_concrete_slice_ext() {
    let res = resolve(&[
        (
            "src/local_macro.rs",
            r#"
macro_rules! format {
    () => { Hidden };
}
pub fn use_local_macro() {
    let x = format!();
    let _ = x.custom_hidden();
}
"#,
        ),
        (
            "src/namespaced_macro.rs",
            r#"
pub fn use_namespaced_macro() {
    let x = other::format!("hi");
    let _ = x.custom_namespaced();
}
"#,
        ),
        (
            "src/nested_and_shadowed.rs",
            r#"
pub fn nested_arg() {
    let x = Some(String::new());
    let _ = x.custom_option_ext();
}

pub fn shadowed_let() {
    let x = std::process::Command::new("a");
    let _ = x.arg("b");
    let x = ();
    let _ = x.custom_unit_ext();
}

pub fn fallible_cstring() {
    let x = std::ffi::CString::new("a");
    let _ = x.custom_result_ext();
}
"#,
        ),
        (
            "src/slice_ext.rs",
            r#"
pub trait SliceExtA {
    fn slice_custom(&self) -> usize { 1 }
}
pub trait SliceExtB {
    fn slice_custom(&self) -> usize { 2 }
}
impl SliceExtA for [u8] {}
impl SliceExtB for [u8] {}

pub fn drive_slice(bytes: &[u8]) {
    let _ = bytes.slice_custom();
}
"#,
        ),
    ]);

    for callee in [
        "custom_hidden",
        "custom_namespaced",
        "custom_option_ext",
        "custom_unit_ext",
        "custom_result_ext",
        "slice_custom",
    ] {
        let rows: Vec<_> = res
            .unresolved
            .iter()
            .filter(|r| r.callee_name == callee)
            .collect();
        assert!(
            !rows.is_empty(),
            "expected unresolved row for `{callee}` (must stay fail-open, not Builtin/External)"
        );
        for row in rows {
            assert!(
                !matches!(
                    row.class,
                    UnresolvedClass::Builtin | UnresolvedClass::External { .. }
                ),
                "review guardrail `{callee}` must never classify as Builtin or External: {row:?}"
            );
        }
    }
}
