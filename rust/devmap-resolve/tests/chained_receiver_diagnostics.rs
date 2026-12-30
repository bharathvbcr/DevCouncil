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
