//! Unit tests covering every Rust 0.9-tier dead-code resolution and exemption fix:
//! - struct & enum-variant field reads (direct, inside macros, destructuring patterns)
//! - #[repr(C)] FFI layout field exemption
//! - trait implementation member exemption
//! - #[serde(...)] field exemption
//! - pub use re-export exemption (inline and cross-file)
//! - implicit format-string identifier captures (`format!("{NAME}")`)
//! - #[test] / #[cfg(test)] helpers (inline, external `#[cfg(test)] mod ...;`, #[ignore], #[cfg_attr(not(test), allow(dead_code))])
//! - method calls through `&T` and `let Some(x) = x else { ... };` on crate-private structs

use devmap_analyze::{analyze_liveness, DeadSymbolReport};
use devmap_extract::extract_file;
use devmap_resolve::Resolver;

fn analyze_rust(files: &[(&str, &str)]) -> Vec<DeadSymbolReport> {
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).expect("resolve");
    let projected: Vec<_> = extractions
        .into_iter()
        .map(|ext| ext.into_liveness_projection())
        .collect();
    analyze_liveness(&projected, &resolution)
}

fn dead_names(reports: &[DeadSymbolReport]) -> Vec<String> {
    reports
        .iter()
        .filter(|r| !r.is_exempt && r.confidence > 0.0)
        .map(|d| format!("{}::{}", d.file_path, d.symbol_name))
        .collect()
}

#[test]
fn rust_field_reads_macros_and_destructuring_keep_fields_live() {
    let src = r#"
struct Record {
    direct: u32,
    in_macro: u32,
    in_bracket_macro: u32,
    destructured: u32,
    unread: u32,
}

enum Event {
    Done { code: u32 },
}

macro_rules! take_vals {
    ($($e:expr),*) => { ($($e,)*) };
}

pub fn run(x: u32) -> (u32, String) {
    let r = Record {
        direct: x,
        in_macro: x + 1,
        in_bracket_macro: x + 2,
        destructured: x + 3,
        unread: x + 4,
    };
    let e = Event::Done { code: x + 5 };
    let a = r.direct;
    let s = format!("{}", r.in_macro);
    let _t = take_vals![r.in_bracket_macro];
    let Record { destructured, .. } = r;
    let c = match e {
        Event::Done { code } => code,
    };
    (a + destructured + c, s)
}
"#;
    let report = analyze_rust(&[("src/lib.rs", src)]);
    let dead = dead_names(&report);
    for live in [
        "src/lib.rs::Record.direct",
        "src/lib.rs::Record.in_macro",
        "src/lib.rs::Record.in_bracket_macro",
        "src/lib.rs::Record.destructured",
        "src/lib.rs::Event.code",
    ] {
        assert!(
            !dead.iter().any(|d| d == live),
            "expected {live} to be live, dead={dead:?}"
        );
    }
    assert!(
        dead.iter().any(|d| d == "src/lib.rs::Record.unread"),
        "expected unread field to be reported dead, dead={dead:?}"
    );
}

#[test]
fn rust_repr_c_trait_impl_serde_and_pub_use_are_exempt() {
    let lib = r#"
mod inner;
pub use inner::reexported_cross_file;

mod inline_mod {
    pub(crate) fn reexported_inline() -> u32 { 1 }
}
pub use inline_mod::reexported_inline;

#[repr(C)]
struct AbiHeader {
    magic: u32,
    pad: u32,
}

struct WireMsg {
    #[serde(rename = "wire_id")]
    id: u32,
}

pub trait Hook {
    fn on_event(&self) -> u32;
}
struct HookImpl;
impl Hook for HookImpl {
    fn on_event(&self) -> u32 { 9 }
}

pub fn entry() {
    let _h = AbiHeader { magic: 1, pad: 0 };
    let _w = WireMsg { id: 2 };
    let _k = HookImpl;
}
"#;
    let inner = r#"
pub(crate) fn reexported_cross_file() -> u32 { 42 }
"#;
    let report = analyze_rust(&[("src/lib.rs", lib), ("src/inner.rs", inner)]);
    let dead = dead_names(&report);
    for exempt in [
        "src/lib.rs::AbiHeader.pad",
        "src/lib.rs::WireMsg.id",
        "src/lib.rs::HookImpl.on_event",
        "src/lib.rs::reexported_inline",
        "src/inner.rs::reexported_cross_file",
    ] {
        assert!(
            !dead.iter().any(|d| d == exempt),
            "expected {exempt} to be exempt, dead={dead:?}"
        );
    }
}

#[test]
fn rust_implicit_format_captures_keep_constants_live() {
    let src = r#"
const GREETING: &str = "hello";
const UNUSED_CONST: &str = "unused";

pub fn greet() -> String {
    format!("{GREETING}, world!")
}
"#;
    let report = analyze_rust(&[("src/lib.rs", src)]);
    let dead = dead_names(&report);
    assert!(
        !dead.iter().any(|d| d == "src/lib.rs::GREETING"),
        "expected GREETING to be live via format! capture, dead={dead:?}"
    );
    assert!(
        dead.iter().any(|d| d == "src/lib.rs::UNUSED_CONST"),
        "expected UNUSED_CONST to be dead, dead={dead:?}"
    );
}

#[test]
fn rust_cfg_test_inline_external_and_ignore_helpers_are_exempt() {
    let lib = r#"
#[cfg(test)]
mod ext_tests;

#[cfg_attr(not(test), allow(dead_code))]
fn gated_helper() -> u32 { 7 }

#[cfg(test)]
mod inline_tests {
    fn inline_helper() -> u32 { super::gated_helper() }

    #[test]
    #[ignore]
    fn ignored_case() {
        assert_eq!(inline_helper(), 7);
    }
}
"#;
    let ext_tests = r#"
fn external_helper() -> u32 { 9 }

#[test]
#[ignore]
fn ignored_external_case() {
    assert_eq!(external_helper(), 9);
}
"#;
    let report = analyze_rust(&[("src/lib.rs", lib), ("src/ext_tests.rs", ext_tests)]);
    let dead = dead_names(&report);
    for exempt in [
        "src/lib.rs::gated_helper",
        "src/lib.rs::inline_helper",
        "src/ext_tests.rs::external_helper",
    ] {
        assert!(
            !dead.iter().any(|d| d == exempt),
            "expected {exempt} to be exempt, dead={dead:?}"
        );
    }
}

#[test]
fn rust_ref_param_and_let_else_method_calls_on_crate_private_struct() {
    let src = r#"
pub(crate) struct PrivateView {
    n: u32,
}

impl PrivateView {
    fn via_ref(&self) -> u32 { self.n }
    fn via_let_else(&self) -> u32 { self.n + 1 }
    fn genuinely_unused(&self) -> u32 { self.n + 2 }
}

pub fn render(direct: &PrivateView, maybe: Option<&PrivateView>) -> u32 {
    let a = direct.via_ref();
    let Some(view) = maybe else {
        return a;
    };
    a + view.via_let_else()
}
"#;
    let report = analyze_rust(&[("src/lib.rs", src)]);
    let dead = dead_names(&report);
    assert!(
        !dead.iter().any(|d| d == "src/lib.rs::PrivateView.via_ref"),
        "expected PrivateView.via_ref to be live, dead={dead:?}"
    );
    assert!(
        !dead
            .iter()
            .any(|d| d == "src/lib.rs::PrivateView.via_let_else"),
        "expected PrivateView.via_let_else to be live, dead={dead:?}"
    );
    assert!(
        dead.iter()
            .any(|d| d == "src/lib.rs::PrivateView.genuinely_unused"),
        "expected PrivateView.genuinely_unused to be dead, dead={dead:?}"
    );
}

/// `Event::Record { .. }` reads the variant's field, not the field of a struct
/// that happens to be called `Record`.
#[test]
fn a_variant_pattern_does_not_read_a_same_named_struct() {
    let src = r#"
struct Record { code: u32 }

enum Event { Record { code: u32 } }

pub fn run(x: u32) -> u32 {
    let _r = Record { code: x };
    match (Event::Record { code: x }) {
        Event::Record { code } => code,
    }
}
"#;
    let dead = dead_names(&analyze_rust(&[("src/lib.rs", src)]));
    assert!(
        dead.iter().any(|d| d == "src/lib.rs::Record.code"),
        "nothing reads the struct's field: {dead:?}"
    );
    assert!(
        !dead.iter().any(|d| d == "src/lib.rs::Event.code"),
        "the pattern reads the variant's field: {dead:?}"
    );
}

/// `{limit}` names the local, so the constant it hides is still unread.
#[test]
fn a_format_capture_of_a_local_does_not_read_the_item_it_hides() {
    let src = r#"
#[allow(non_upper_case_globals)]
const limit: u32 = 7;

pub fn show(x: u32) -> String {
    let limit = x;
    format!("{limit}")
}
"#;
    let dead = dead_names(&analyze_rust(&[("src/lib.rs", src)]));
    assert!(
        dead.iter().any(|d| d == "src/lib.rs::limit"),
        "the capture reads the local: {dead:?}"
    );
}

/// A test-only `mod` makes test files of the modules its file declares, and a
/// file that production code mounts too stays production code.
#[test]
fn a_test_only_mount_reaches_nested_modules_and_yields_to_a_plain_one() {
    let lib = "#[cfg(test)]\nmod suite;\npub mod kept;\n";
    let suite = "mod helpers;\n";
    let helper = "fn unused_helper() -> u32 { 1 }\n";
    let report = analyze_rust(&[
        ("src/lib.rs", lib),
        ("src/main.rs", "#[cfg(test)]\nmod kept;\nfn main() {}\n"),
        ("src/suite/mod.rs", suite),
        ("src/suite/helpers.rs", helper),
        ("src/kept.rs", "fn unused_in_production() -> u32 { 1 }\n"),
    ]);
    let dead = dead_names(&report);
    assert_eq!(
        dead,
        ["src/kept.rs::unused_in_production"],
        "only the file every mount of which is test-only is a test file"
    );
}

/// `pub use inner::*` cannot republish what is not already public, so it
/// vouches for nothing.
#[test]
fn a_glob_reexport_does_not_vouch_for_a_private_item() {
    let report = analyze_rust(&[
        ("src/lib.rs", "mod inner;\npub use inner::*;\n"),
        ("src/inner.rs", "fn private_and_unused() -> u32 { 1 }\n"),
    ]);
    assert_eq!(dead_names(&report), ["src/inner.rs::private_and_unused"]);
}

/// The author's `cfg_attr(not(test), allow(dead_code))` clears the helper
/// itself. It is production code all the same, so what it calls is called.
#[test]
fn a_waived_helper_still_calls_what_it_calls() {
    let src = r#"
#[cfg_attr(not(test), allow(dead_code))]
fn waived() -> u32 { reached() }

fn reached() -> u32 { 1 }

#[cfg_attr(not(test), allow(unused_variables))]
fn not_waived() -> u32 { 2 }
"#;
    assert_eq!(
        dead_names(&analyze_rust(&[("src/lib.rs", src)])),
        ["src/lib.rs::not_waived"]
    );
}
