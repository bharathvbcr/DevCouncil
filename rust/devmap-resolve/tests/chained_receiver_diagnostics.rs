//! Chained receiver unification and per-hop `UninferredReceiver` diagnostics.
//!
//! Verifies that:
//! - Failed chained receivers never fall through to the root binding's type
//!   (no fabricated `ReceiverType` edges, no false `UnresolvedMember` on root).
//! - Unresolved chained calls report the exact failed intermediate hop and
//!   last known receiver type in `Resolution::Unresolved { reason }`.
//! - Rust `?`-suffixed chained and direct receivers (`input.kind?`, `val?`)
//!   return `UninferredHop` instead of falling through to the root binding.
//! - `Builtin` and `NoNamesake` precedence and Rust `std::`/`core::`/`alloc::`
//!   extension-trait guardrails remain intact.
//! - Multi-language chain parity holds across Rust, JS/TS, Python, PHP, C++,
//!   Swift, Kotlin, and Ruby.

use devmap_extract::{extract_file, Extraction};
use devmap_resolve::model::{Resolution, ResolutionResult, UnresolvedClass};
use devmap_resolve::Resolver;

fn resolve(files: &[(&str, &str)]) -> ResolutionResult {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).unwrap()
}

fn unresolved_reason(row: &devmap_resolve::model::UnresolvedReference) -> &str {
    match row.resolution.as_ref() {
        Resolution::Unresolved { reason } => reason.as_str(),
        other => panic!("expected Resolution::Unresolved, got {other:?}"),
    }
}

/// Failing-before-fix repro from the task specification:
/// `o.get_path().join("b").exists()` must emit ZERO edges to `Outer.exists`
/// and record an `UninferredReceiver` diagnostic naming the `join` hop on `PathBuf`.
#[test]
fn rust_chained_receiver_never_fabricates_root_edge_and_names_failed_hop() {
    let src = r#"
use std::path::PathBuf;

pub struct Outer;

impl Outer {
    pub fn get_path(&self) -> PathBuf {
        PathBuf::from("a")
    }

    pub fn exists(&self) -> bool {
        true
    }
}

pub fn demo(o: &Outer) -> bool {
    o.get_path().join("b").exists()
}
"#;
    let result = resolve(&[("src/lib.rs", src)]);

    let fabricated = result
        .edges
        .iter()
        .filter(|e| {
            e.source_symbol == "src/lib.rs::demo" && e.target_symbol.ends_with("Outer.exists")
        })
        .collect::<Vec<_>>();
    assert!(
        fabricated.is_empty(),
        "o.get_path().join(\"b\").exists() must not fabricate an edge to Outer.exists: {fabricated:?}"
    );

    let exists_rows: Vec<_> = result
        .unresolved
        .iter()
        .filter(|u| u.source_symbol == "src/lib.rs::demo" && u.callee_name == "exists")
        .collect();
    assert_eq!(
        exists_rows.len(),
        1,
        "expected exactly one unresolved row for exists, got: {exists_rows:?}"
    );
    let row = exists_rows[0];
    assert_eq!(
        row.class,
        UnresolvedClass::UninferredReceiver,
        "expected UninferredReceiver, got {:?}",
        row.class
    );
    let reason = unresolved_reason(row);
    assert!(
        reason.contains("join") && reason.contains("PathBuf"),
        "expected reason to name failed hop `join` on `PathBuf`, got: {reason}"
    );
}

/// Regression test: `dir.path.to_str().unwrap()` must emit `UninferredReceiver`
/// (or `NoNamesake` when no namesake exists) naming the failed hop, never
/// `UnresolvedMember` attributed to `TempDir`.
#[test]
fn rust_dir_path_to_str_unwrap_is_not_unresolved_member_on_tempdir() {
    let src = r#"
pub struct TempDir {
    pub path: ExternalPath,
}

impl TempDir {
    pub fn close(&self) {}
}

// Provide namesakes so the miss lands in UninferredReceiver rather than NoNamesake.
pub struct Dummy;
impl Dummy {
    pub fn to_str(&self) -> &str { "" }
    pub fn unwrap(&self) {}
}

pub fn check(dir: &TempDir) {
    let _ = dir.path.to_str().unwrap();
}
"#;
    let result = resolve(&[("src/lib.rs", src)]);

    let unwrap_rows: Vec<_> = result
        .unresolved
        .iter()
        .filter(|u| u.source_symbol == "src/lib.rs::check" && u.callee_name == "unwrap")
        .collect();
    assert_eq!(
        unwrap_rows.len(),
        1,
        "expected one unwrap row: {unwrap_rows:?}"
    );
    let row = unwrap_rows[0];
    assert_eq!(
        row.class,
        UnresolvedClass::UninferredReceiver,
        "dir.path.to_str().unwrap() must not classify as UnresolvedMember on TempDir: {:?}",
        row.class
    );
    let reason = unresolved_reason(row);
    assert!(
        reason.contains("to_str") && reason.contains("ExternalPath"),
        "expected reason to name failed hop `to_str` on `ExternalPath`, got: {reason}"
    );

    // Without any `unwrap` namesake in the corpus, `NoNamesake` precedence holds.
    let no_namesake_src = r#"
pub struct TempDir {
    pub path: ExternalPath,
}

pub fn check(dir: &TempDir) {
    let _ = dir.path.to_str().unwrap();
}
"#;
    let no_namesake_res = resolve(&[("src/lib.rs", no_namesake_src)]);
    let row = no_namesake_res
        .unresolved
        .iter()
        .find(|u| u.source_symbol == "src/lib.rs::check" && u.callee_name == "unwrap")
        .expect("expected unresolved row for unwrap");
    assert_eq!(
        row.class,
        UnresolvedClass::NoNamesake,
        "NoNamesake precedence must be preserved when no namesake exists"
    );
    let reason = unresolved_reason(row);
    assert!(
        reason.contains("to_str") && reason.contains("ExternalPath"),
        "expected hop diagnostic even under NoNamesake, got: {reason}"
    );
}

/// Regression test: Rust `?`-suffixed chained (`input.kind?.as_deref()`) and
/// direct (`val?.as_deref()`) receivers must return `UninferredHop` instead of
/// falling through to the root binding (`Input` / `CustomResult`).
#[test]
fn rust_try_suffixed_chained_and_direct_receivers_do_not_leak_root_binding() {
    let src = r#"
pub struct CustomResult;

pub struct Input {
    pub kind: CustomResult,
}

impl Input {
    pub fn as_deref(&self) -> Option<&str> {
        None
    }
}

pub fn check_chained(input: &Input) -> Option<()> {
    let _ = input.kind?.as_deref();
    Some(())
}

pub fn check_direct(val: CustomResult) -> Option<()> {
    let _ = val?.as_deref();
    Some(())
}
"#;
    let result = resolve(&[("src/lib.rs", src)]);

    // Neither call may fabricate an edge to Input.as_deref.
    let bad_edges: Vec<_> = result
        .edges
        .iter()
        .filter(|e| {
            matches!(
                e.source_symbol.as_str(),
                "src/lib.rs::check_chained" | "src/lib.rs::check_direct"
            ) && e.target_symbol.ends_with("Input.as_deref")
        })
        .collect();
    assert!(
        bad_edges.is_empty(),
        "failed `?` unwrap must not leak root binding and fabricate edge: {bad_edges:?}"
    );

    let chained_row = result
        .unresolved
        .iter()
        .find(|u| u.source_symbol == "src/lib.rs::check_chained" && u.callee_name == "as_deref")
        .expect("expected unresolved row for input.kind?.as_deref()");
    assert_eq!(chained_row.class, UnresolvedClass::UninferredReceiver);
    let chained_reason = unresolved_reason(chained_row);
    assert!(
        chained_reason.contains('?') && chained_reason.contains("CustomResult"),
        "expected chained `?` reason to mention `?` and `CustomResult`, got: {chained_reason}"
    );

    let direct_row = result
        .unresolved
        .iter()
        .find(|u| u.source_symbol == "src/lib.rs::check_direct" && u.callee_name == "as_deref")
        .expect("expected unresolved row for val?.as_deref()");
    assert_eq!(direct_row.class, UnresolvedClass::UninferredReceiver);
    let direct_reason = unresolved_reason(direct_row);
    assert!(
        direct_reason.contains('?') && direct_reason.contains("CustomResult"),
        "expected direct `?` reason to mention `?` and `CustomResult`, got: {direct_reason}"
    );
}

/// Requirement 5: Verified repo-local prelude return types keep `Builtin`
/// precedence, while unverified `std::`/`core::`/`alloc::` extension-trait
/// chains stay fail-open (`UninferredReceiver`).
#[test]
fn rust_builtin_precedence_and_extension_trait_guardrails_preserved() {
    let src = r#"
pub struct Store;

impl Store {
    pub fn open() -> Result<Store, String> {
        Ok(Store)
    }
}

pub struct Decoy;
impl Decoy {
    pub fn unwrap(&self) {}
}

pub trait PathExt {
    fn custom_ext(&self);
}

impl PathExt for std::path::Path {
    fn custom_ext(&self) {}
}

pub fn use_store() {
    // Verified repo-local prelude return type (`Result<Store, String>`):
    // `.unwrap()` must preserve `Builtin` classification.
    let _ = Store::open().unwrap();
}

pub fn use_std_ext(p: &std::path::Path) {
    // Unverified stdlib chain targeting a repo-local extension trait method
    // must never be misclassified as `Builtin` or `UnresolvedMember`.
    p.join("a").custom_ext();
}
"#;
    let result = resolve(&[("src/lib.rs", src)]);

    let unwrap_row = result
        .unresolved
        .iter()
        .find(|u| u.source_symbol == "src/lib.rs::use_store" && u.callee_name == "unwrap")
        .expect("expected unresolved row for Store::open().unwrap()");
    assert_eq!(
        unwrap_row.class,
        UnresolvedClass::Builtin,
        "verified repo-local Result return must preserve Builtin precedence"
    );

    let ext_row = result
        .unresolved
        .iter()
        .find(|u| u.source_symbol == "src/lib.rs::use_std_ext" && u.callee_name == "custom_ext")
        .expect("expected unresolved row for p.join(\"a\").custom_ext()");
    assert_eq!(
        ext_row.class,
        UnresolvedClass::UninferredReceiver,
        "std:: chain targeting repo-local extension trait must stay UninferredReceiver"
    );
    let reason = unresolved_reason(ext_row);
    assert!(
        reason.contains("join"),
        "expected failed hop `join` in reason, got: {reason}"
    );
}

/// Multi-language parity across Rust, JS/TS, Python, PHP, C++, Swift, Kotlin,
/// and Ruby: resolving chains still produce `ReceiverType` edges, and failing
/// intermediate hops never fabricate edges back to the root type.
#[test]
fn multi_language_chain_parity_and_no_root_leak() {
    // 1. TypeScript fluent chain + broken chain
    let ts_res = resolve(&[(
        "app.ts",
        r#"
class Leaf {
    run(): void {}
}
class Mid {
    leaf(): Leaf { return new Leaf(); }
}
class Root {
    mid(): Mid { return new Mid(); }
    run(): void {}
}
function demo(r: Root) {
    r.mid().leaf().run();
    r.mid().unknownStep().run();
}
"#,
    )]);
    assert!(
        ts_res
            .edges
            .iter()
            .any(|e| e.source_symbol == "app.ts::demo" && e.target_symbol == "app.ts::Leaf.run"),
        "TS resolving chain must still reach Leaf.run"
    );
    assert!(
        !ts_res
            .edges
            .iter()
            .any(|e| e.source_symbol == "app.ts::demo" && e.target_symbol == "app.ts::Root.run"),
        "TS broken chain must not leak Root binding and fabricate Root.run"
    );
    let ts_unres = ts_res
        .unresolved
        .iter()
        .find(|u| u.source_symbol == "app.ts::demo" && u.callee_name == "run")
        .expect("expected unresolved row for TS broken chain");
    assert!(
        unresolved_reason(ts_unres).contains("unknownStep"),
        "TS broken chain reason should name unknownStep: {}",
        unresolved_reason(ts_unres)
    );

    // 2. Python chain
    let py_res = resolve(&[(
        "app.py",
        r#"
class Leaf:
    def run(self):
        pass

class Root:
    leaf: Leaf

    def __init__(self, leaf: Leaf):
        self.leaf = leaf
    def run(self):
        pass

def demo(r: Root):
    r.leaf.run()
    r.missing.step.run()
"#,
    )]);
    assert!(
        py_res
            .edges
            .iter()
            .any(|e| e.source_symbol == "app.py::demo" && e.target_symbol == "app.py::Leaf.run"),
        "Python resolving chain must reach Leaf.run"
    );
    assert!(
        !py_res
            .edges
            .iter()
            .any(|e| e.source_symbol == "app.py::demo" && e.target_symbol == "app.py::Root.run"),
        "Python broken chain must not fabricate Root.run"
    );

    // 3. PHP arrow chain
    let php_res = resolve(&[(
        "app.php",
        r#"<?php
class Leaf {
    public function run(): void {}
}
class Root {
    public Leaf $leaf;
    public function run(): void {}
}
function demo(Root $r): void {
    $r->leaf->run();
    $r->missing->step->run();
}
"#,
    )]);
    assert!(
        php_res
            .edges
            .iter()
            .any(|e| e.source_symbol == "app.php::demo" && e.target_symbol == "app.php::Leaf.run"),
        "PHP arrow chain must reach Leaf.run"
    );
    assert!(
        !php_res
            .edges
            .iter()
            .any(|e| e.source_symbol == "app.php::demo" && e.target_symbol == "app.php::Root.run"),
        "PHP broken arrow chain must not fabricate Root.run"
    );

    // 4. C++ arrow chain
    let cpp_res = resolve(&[(
        "app.cpp",
        r#"
struct Leaf {
    void run() {}
};
struct Root {
    Leaf* leaf;
    void run() {}
};
void demo(Root* r) {
    r->leaf->run();
    r->missing->step->run();
}
"#,
    )]);
    assert!(
        cpp_res
            .edges
            .iter()
            .any(|e| e.source_symbol == "app.cpp::demo" && e.target_symbol == "app.cpp::Leaf.run"),
        "C++ arrow chain must reach Leaf.run"
    );
    assert!(
        !cpp_res
            .edges
            .iter()
            .any(|e| e.source_symbol == "app.cpp::demo" && e.target_symbol == "app.cpp::Root.run"),
        "C++ broken arrow chain must not fabricate Root.run"
    );

    // 5. Swift chain
    let swift_res = resolve(&[(
        "app.swift",
        r#"
struct Leaf {
    func run() {}
}
struct Root {
    let leaf: Leaf
    func run() {}
}
func demo(r: Root) {
    r.leaf.run()
    r.missing.step.run()
}
"#,
    )]);
    assert!(
        swift_res
            .edges
            .iter()
            .any(|e| e.source_symbol == "app.swift::demo"
                && e.target_symbol == "app.swift::Leaf.run"),
        "Swift chain must reach Leaf.run"
    );
    assert!(
        !swift_res
            .edges
            .iter()
            .any(|e| e.source_symbol == "app.swift::demo"
                && e.target_symbol == "app.swift::Root.run"),
        "Swift broken chain must not fabricate Root.run"
    );

    // 6. Kotlin chain
    let kt_res = resolve(&[(
        "app.kt",
        r#"
class Leaf {
    fun run() {}
}
class Root(val leaf: Leaf) {
    fun run() {}
}
fun demo(r: Root) {
    r.leaf.run()
    r.missing.step.run()
}
"#,
    )]);
    assert!(
        kt_res
            .edges
            .iter()
            .any(|e| e.source_symbol == "app.kt::demo" && e.target_symbol == "app.kt::Leaf.run"),
        "Kotlin chain must reach Leaf.run"
    );
    assert!(
        !kt_res
            .edges
            .iter()
            .any(|e| e.source_symbol == "app.kt::demo" && e.target_symbol == "app.kt::Root.run"),
        "Kotlin broken chain must not fabricate Root.run"
    );

    // 7. Ruby zero-arg property chain
    let rb_res = resolve(&[(
        "app.rb",
        r#"
class Leaf
  def run
  end
end

class Root
  def leaf
    Leaf.new
  end

  def run
  end
end

def demo
  r = Root.new
  r.leaf.run
  r.missing.step.run
end
"#,
    )]);
    assert!(
        !rb_res
            .edges
            .iter()
            .any(|e| e.source_symbol == "app.rb::demo" && e.target_symbol == "app.rb::Root.run"),
        "Ruby broken chain must not fabricate Root.run"
    );
}

/// Whether `result` has a call or read edge from `source` to `target`.
fn reaches(result: &ResolutionResult, source: &str, target: &str) -> bool {
    result.edges.iter().any(|edge| {
        edge.source_symbol.ends_with(source)
            && edge.target_symbol.ends_with(target)
            && !matches!(edge.edge_kind, devmap_extract::model::EdgeKind::Contains)
    })
}

#[test]
fn rust_derived_clone_keeps_the_chain_on_its_type() {
    let result = resolve(&[(
        "src/lib.rs",
        r#"
#[derive(Clone)]
pub struct Input<'h> { h: &'h str }
impl<'h> Input<'h> {
    pub fn span(self, a: u8) -> Input<'h> { self }
    pub fn anchored(self, a: u8) -> Input<'h> { self }
}
pub fn derived(input: &Input<'_>) { let r = input.clone().span(1).anchored(2); }

pub struct Copied;
pub struct Shell;
impl Shell {
    pub fn clone(&self) -> Copied { Copied }
    pub fn seal(&self) {}
}
impl Copied { pub fn seal(&self) {} }
pub fn written(shell: &Shell) { shell.clone().seal(); }
"#,
    )]);
    assert!(reaches(&result, "::derived", "Input.span"));
    assert!(reaches(&result, "::derived", "Input.anchored"));
    // A type that writes its own `clone` says what it returns.
    assert!(reaches(&result, "::written", "Copied.seal"));
    assert!(!reaches(&result, "::written", "Shell.seal"));
}

/// `tower::ServiceExt::ready` hands the service back. Without that import, a
/// `ready` the type does not declare says nothing.
#[test]
fn rust_tower_ready_hands_the_service_back() {
    let source = |import: &str| {
        format!(
            r#"
{import}
pub struct Compression<S> {{ inner: S }}
impl<S> Compression<S> {{
    pub fn new(inner: S) -> Self {{ Self {{ inner }} }}
    pub fn call(&mut self, request: u8) {{}}
}}
pub async fn serve(svc: u8) {{
    let mut service = Compression::new(svc);
    service.ready().await.unwrap().call(1);
}}
"#
        )
    };
    let with = resolve(&[("src/lib.rs", &source("use tower::{Service, ServiceExt};"))]);
    assert!(reaches(&with, "::serve", "Compression.call"));
    let without = resolve(&[("src/lib.rs", &source(""))]);
    assert!(!reaches(&without, "::serve", "Compression.call"));
}

/// A builder's method often has the name of the field it sets. The text of the
/// receiver reads both the same; the calls say which one it is.
#[test]
fn rust_called_hop_is_not_the_field_of_the_same_name() {
    let result = resolve(&[(
        "src/lib.rs",
        r#"
#[derive(Clone)]
pub struct Input { anchored: Anchored, span: Span }
pub struct Anchored;
pub struct Span;
impl Span { pub fn start(&self) {} }
impl Anchored { pub fn start(&self) {} }
impl Input {
    pub fn anchored(self, mode: Anchored) -> Input { self }
    pub fn span(self, a: u8) -> Input { self }
    pub fn start(&self) {}
}
pub fn call(input: &Input) { input.clone().anchored(Anchored).span(1); }
pub fn called(input: Input) { input.span(1).start(); }
pub fn read(input: &Input) { input.span.start(); }
pub fn in_macro(input: Input) { assert!(input.span(1).start()); }
"#,
    )]);
    assert!(reaches(&result, "::call", "Input.span"));
    assert!(reaches(&result, "::called", "Input.start"));
    assert!(!reaches(&result, "::called", "Span.start"));
    assert!(reaches(&result, "::read", "Span.start"));
    assert!(!reaches(&result, "::read", "Input.start"));
    assert!(reaches(&result, "::in_macro", "Input.start"));
    assert!(!reaches(&result, "::in_macro", "Span.start"));
}

/// A called hop is its field after all when a macro made the accessor from the
/// field, or when what it returns is an associated type.
#[test]
fn rust_accessor_without_a_type_of_its_own_is_read_as_its_field() {
    let result = resolve(&[(
        "src/lib.rs",
        r#"
pub struct Block;
impl Block { pub fn submit(&self) {} }
pub struct Sync { block: Block }
impl Sync {
    unsafe_pinned!(block: Block);
    pub fn submit(&self) { self.block().submit(); }
}
methods! { fn all(&self) { self.block().submit() } }
pub trait Engine { type Config; fn config(&self) -> &Self::Config; }
pub struct Padding;
impl Padding { pub fn mode(&self) {} }
pub struct General { config: Padding }
impl Engine for General { type Config = Padding; fn config(&self) -> &Self::Config { &self.config } }
pub struct Simd { inner: General }
impl Simd { pub fn decode(&self) { self.inner.config().mode(); } }
"#,
    )]);
    assert!(reaches(&result, "Sync.submit", "Block.submit"));
    assert!(reaches(&result, "Simd.decode", "Padding.mode"));
}

#[test]
fn rust_called_closure_binding_is_read_inside_a_macro() {
    let result = resolve(&[(
        "src/lib.rs",
        r#"
pub struct Stats { pub hits: bool }
pub struct Report { pub stats: Stats }
pub fn make(x: u8) -> Report { todo!() }
pub fn check() { let run = || make(1); assert!(run().stats.hits); }
"#,
    )]);
    assert!(reaches(&result, "::check", "Report.stats"));
    assert!(reaches(&result, "::check", "Stats.hits"));
}

/// `&mut dfa::Builder` while other modules have a `Builder` too: every hop
/// returns "Builder", and the path says whose.
#[test]
fn rust_path_qualified_parameter_type_picks_among_namesakes() {
    let result = resolve(&[
        ("src/lib.rs", "pub mod dfa;\npub mod nfa;\npub mod user;\n"),
        (
            "src/dfa.rs",
            r#"
pub struct Builder;
impl Builder {
    pub fn syntax(&mut self, a: u8) -> &mut Builder { self }
    pub fn thompson(&mut self, a: u8) -> &mut Builder { self }
    pub fn dense(&mut self, a: u8) -> &mut Builder { self }
}
"#,
        ),
        (
            "src/nfa.rs",
            r#"
pub struct Builder;
impl Builder {
    pub fn syntax(&mut self, a: u8) -> &mut Builder { self }
    pub fn thompson(&mut self, a: u8) -> &mut Builder { self }
}
"#,
        ),
        (
            "src/user.rs",
            r#"
use crate::dfa;
pub fn configure(builder: &mut dfa::Builder) { builder.syntax(1).thompson(2).dense(3); }
"#,
        ),
    ]);
    assert!(reaches(&result, "::configure", "src/dfa.rs::Builder.dense"));
    assert!(!reaches(
        &result,
        "::configure",
        "src/nfa.rs::Builder.thompson"
    ));
}

/// The rule for namesakes is about a value of a known type. A path such as
/// `Error::from` may name none of them: here it is the standard library's, and
/// the end of `denied` runs nothing this repository declares.
#[test]
fn rust_constructor_path_shared_by_namesakes_stays_unread() {
    let error = r#"
pub struct Error;
impl From<u8> for Error { fn from(x: u8) -> Self { Error } }
impl std::fmt::Display for Error {}
"#;
    let result = resolve(&[
        ("src/a.rs", error),
        ("src/b.rs", error),
        (
            "src/progress.rs",
            "pub struct Display;\nimpl Drop for Display { fn drop(&mut self) {} }\n",
        ),
        (
            "src/user.rs",
            r#"
fn refused() {
    use std::io::{Error, ErrorKind};
    let denied = Error::from(ErrorKind::NotFound);
}
"#,
        ),
    ]);
    assert!(!reaches(&result, "::refused", ".drop"));
}

/// A receiver longer than 64 characters is stored cut. The calls before it
/// carry the rest, a change of type and a `?` included.
#[test]
fn a_cut_receiver_is_read_from_the_calls_of_its_chain() {
    let long = ".configuration_alpha(1)".repeat(8);
    let rust = format!(
        r#"
pub struct Wide {{ pub part: Part }}
pub struct Part {{ pub size: u8 }}
impl Wide {{
    pub fn configuration_alpha(self, a: u8) -> Self {{ self }}
    pub fn attempt(self) -> Result<Wide, u8> {{ Ok(self) }}
    pub fn split(self) -> Part {{ todo!() }}
    pub fn finish(self) {{}}
}}
impl Part {{ pub fn finish(self) {{}} }}
pub fn kept(w: Wide) {{ w{long}.finish(); }}
pub fn changed(w: Wide) {{ w{long}.split().finish(); }}
pub fn tried(w: Wide) -> Result<(), u8> {{ w{long}.attempt()?.finish(); Ok(()) }}
pub fn read(w: Wide) -> u8 {{ w{long}.part.size }}
pub fn unknown(w: Wide) {{ w{long}.missing().finish(); }}
"#
    );
    let result = resolve(&[("src/lib.rs", rust.as_str())]);
    assert!(reaches(&result, "::kept", "Wide.finish"));
    assert!(reaches(&result, "::changed", "Part.finish"));
    assert!(!reaches(&result, "::changed", "Wide.finish"));
    assert!(reaches(&result, "::tried", "Wide.finish"));
    assert!(reaches(&result, "::read", "Part.size"));
    assert!(!reaches(&result, "::unknown", "Wide.finish"));
    assert!(!reaches(&result, "::unknown", "Part.finish"));

    let ts = format!(
        r#"
class Leaf {{ finish(): void {{}} }}
class Wide {{
  configuration_alpha(a: number): Wide {{ return this; }}
  split(): Leaf {{ return new Leaf(); }}
  finish(): void {{}}
}}
function kept(w: Wide) {{ w{long}.finish(); }}
function changed(w: Wide) {{ w{long}.split().finish(); }}
"#
    );
    let result = resolve(&[("app.ts", ts.as_str())]);
    assert!(reaches(&result, "::kept", "Wide.finish"));
    assert!(reaches(&result, "::changed", "Leaf.finish"));
    assert!(!reaches(&result, "::changed", "Wide.finish"));
}

/// Without written return types, a chain of one class's own methods is taken
/// to stay on that class. One call is no such chain, and neither is one with a
/// method the class does not declare.
#[test]
fn an_unannotated_fluent_chain_stays_on_its_class() {
    let result = resolve(&[(
        "app.ts",
        r#"
class Builder {
  add() { return this; }
  finish() {}
}
function chained(b: Builder) { b.add().add().add().finish(); }
function foreign(b: Builder) { b.add().missing().finish(); }
"#,
    )]);
    assert!(reaches(&result, "::chained", "Builder.finish"));
    assert!(!reaches(&result, "::foreign", "Builder.finish"));
}

#[test]
fn rust_iterator_and_option_hops_hand_out_what_they_hold() {
    let result = resolve(&[(
        "src/lib.rs",
        r#"
pub struct Command { rule: Option<Rule> }
pub struct Rule { start: Spec }
pub struct Spec;
impl Spec { pub fn time(&self) {} }
impl Command {
    pub fn children(&self) -> impl Iterator<Item = &Command> { todo!() }
    pub fn version(&self) {}
    pub fn rule(&self) -> Spec { Spec }
}
pub fn first(cmd: &Command) { cmd.children().next().unwrap().version(); }
pub fn held(cmd: &Command) { cmd.rule.as_ref().unwrap().start.time(); }
pub fn in_macro(cmd: &Command) { assert!(cmd.rule.as_ref().unwrap().start.time()); }
"#,
    )]);
    assert!(reaches(&result, "::first", "Command.version"));
    for source in ["::held", "::in_macro"] {
        assert!(reaches(&result, source, "Rule.start"), "{source}");
        assert!(reaches(&result, source, "Spec.time"), "{source}");
    }
}

/// A blanket impl answers for a value of any type, so a chain that cannot be
/// typed still reaches its method.
#[test]
fn rust_blanket_method_is_reached_past_an_untyped_hop() {
    let result = resolve(&[(
        "src/lib.rs",
        r#"
pub trait Collect { fn collect_cloned(self); }
impl<T> Collect for T where T: Iterator { fn collect_cloned(self) {} }
pub struct Fields { items: Vec<u8> }
impl Fields { pub fn unwrap(&self) {} }
pub fn run(fields: &Fields) { fields.items.iter().filter(|f| true).collect_cloned(); }
"#,
    )]);
    assert!(reaches(&result, "::run", "T.collect_cloned"));
}

/// `cfg_net! { fn io(&self) .. }` declares a method the index does not have.
/// The chain has no type after it, so the call is bound by the name alone, and
/// only when one method in the repository has it.
#[test]
fn rust_method_hidden_in_an_item_macro_leaves_the_next_call_to_its_unique_name() {
    let builder = r#"
pub struct Builder { hidden: u8 }
impl Builder {
    pub fn workers(&mut self, n: u8) -> &mut Self { self }
    cfg_unstable! {
        pub fn hidden(&mut self) -> &mut Self { self }
    }
    pub fn on_poll(&mut self) -> &mut Self { self }
}
pub fn hooked(b: &mut Builder) { b.workers(1).hidden().on_poll(); }
pub fn unhidden(b: &mut Builder) { b.workers(1).missing().on_poll(); }
"#;
    let result = resolve(&[("src/lib.rs", builder)]);
    let edge = result
        .edges
        .iter()
        .find(|edge| {
            edge.source_symbol.ends_with("::hooked") && edge.target_symbol.ends_with(".on_poll")
        })
        .expect("on_poll is the only method of its name");
    assert!(matches!(
        edge.resolution.as_deref(),
        Some(Resolution::UniqueGlobal { .. })
    ));
    assert!(!reaches(&result, "::unhidden", "Builder.on_poll"));

    let other = "pub struct Other;\nimpl Other { pub fn on_poll(&self) {} }\n";
    let result = resolve(&[("src/lib.rs", builder), ("src/other.rs", other)]);
    assert!(!reaches(&result, "::hooked", ".on_poll"));
}

/// Swift's `Box<T>` is the type that declares it, not Rust's deref wrapper.
#[test]
fn swift_generic_return_type_is_its_head() {
    let result = resolve(&[(
        "a.swift",
        r#"
struct Box<T> {
  func me() -> Box<T> { self }
  func m() {}
}
struct Int2 { func m() {} }
func f(x: Box<Int2>) { x.me().m() }
"#,
    )]);
    assert!(reaches(&result, "::f", "Box.m"));
    assert!(!reaches(&result, "::f", "Int2.m"));
}

/// Syntax trees have a field `by_ref`. In a struct a macro declares it is not
/// indexed, and it is still not `Iterator::by_ref`, which hands the value back.
#[test]
fn rust_field_named_by_ref_is_not_the_iterator_method() {
    let result = resolve(&[(
        "src/lib.rs",
        r#"
ast_struct! { pub struct PatIdent { pub by_ref: Option<Token![ref]> } }
impl Clone for PatIdent {
    fn clone(&self) -> Self { PatIdent { by_ref: self.by_ref.clone() } }
}
pub struct Lines { at: usize }
impl Lines { pub fn advance(&mut self) {} }
pub fn called(lines: &mut Lines) { lines.by_ref().advance(); }
"#,
    )]);
    assert!(!reaches(&result, "PatIdent.clone", "PatIdent.clone"));
    assert!(reaches(&result, "::called", "Lines.advance"));
}

/// Kotlin's `x!!` is the value of `x`.
#[test]
fn kotlin_non_null_assertion_keeps_the_chain_on_its_type() {
    let result = resolve(&[(
        "a.kt",
        r#"
class Leaf { fun next(): Leaf = this
  fun other(): Other = Other()
  fun finish() {} }
class Other { fun finish() {} }
fun kept(x: Leaf) { x.next()!!.finish() }
fun changed(x: Leaf) { x.other()!!.finish() }
"#,
    )]);
    assert!(reaches(&result, "::kept", "Leaf.finish"));
    assert!(reaches(&result, "::changed", "Other.finish"));
    assert!(!reaches(&result, "::changed", "Leaf.finish"));
}

/// A chain goes on through a result that may be null: the next call is on the
/// value in it.
#[test]
fn a_chain_goes_on_through_a_nullable_result() {
    let kotlin = resolve(&[(
        "a.kt",
        r#"
class Leaf { fun me(): Leaf? = this
  fun other(): Other? = Other()
  fun finish() {} }
class Other { fun finish() {} }
fun asserted(x: Leaf) { x.me()!!.finish() }
fun safe(x: Leaf) { x.me()?.finish() }
fun changed(x: Leaf) { x.other()?.finish() }
"#,
    )]);
    assert!(reaches(&kotlin, "::asserted", "Leaf.finish"));
    assert!(reaches(&kotlin, "::safe", "Leaf.finish"));
    assert!(reaches(&kotlin, "::changed", "Other.finish"));
    assert!(!reaches(&kotlin, "::changed", "Leaf.finish"));

    let csharp = resolve(&[(
        "a.cs",
        r#"
class Leaf { public Leaf? Me() { return this; }
  public Other? Next() { return null; }
  public void Finish() {} }
class Other { public void Finish() {} }
class Use {
  void Asserted(Leaf x) { x.Me()!.Finish(); }
  void Safe(Leaf x) { x.Me()?.Finish(); }
  void Changed(Leaf x) { x.Next()!.Finish(); }
}
"#,
    )]);
    assert!(reaches(&csharp, "Use.Asserted", "Leaf.Finish"));
    assert!(reaches(&csharp, "Use.Safe", "Leaf.Finish"));
    assert!(!reaches(&csharp, "Use.Changed", "Leaf.Finish"));

    let swift = resolve(&[(
        "a.swift",
        r#"
class Leaf { func me() -> Leaf? { return self }
  func other() -> Other? { return nil }
  func finish() {} }
class Other { func finish() {} }
func kept(x: Leaf) { x.me()?.finish() }
func changed(x: Leaf) { x.other()?.finish() }
"#,
    )]);
    assert!(reaches(&swift, "::kept", "Leaf.finish"));
    assert!(!reaches(&swift, "::changed", "Leaf.finish"));
}
