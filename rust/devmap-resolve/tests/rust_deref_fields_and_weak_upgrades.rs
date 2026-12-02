//! Rust receivers typed through `Arc`/`Rc`/`Box` fields and `Weak::upgrade`.
//!
//! The ojas/tessl audit (2026-10-06, §7) found `GpuBuffer::map_host` missing
//! as a caller of `GpuRuntime::host_access` in tessl. The call is
//! `let runtime = self.inner.runtime.upgrade().ok_or_else(..)?;
//! runtime.host_access()` with `runtime: Weak<GpuRuntime>`, and three things
//! each broke it on its own (measured 2026-12-01 on fixtures):
//!
//! * a field written `Arc<T>`, `Rc<T>` or `Box<T>` was typed by its head, so
//!   `self.rt.host_access()` on `rt: Arc<GpuRuntime>` bound nothing while the
//!   same call on a parameter of that type resolved;
//! * nothing typed the `T` a `Weak<T>` upgrade yields once unwrapped;
//! * a field of a struct declared in another file was invisible to the chain.
//!
//! The negatives pin what must stay unbound: a `Weak<T>` has no `T` methods,
//! and an upgrade nothing unwraps is an `Option`.

use devmap_extract::extract_file;
use devmap_extract::model::Extraction;
use devmap_resolve::model::ResolutionResult;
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

fn calls(result: &ResolutionResult, source: &str, target_suffix: &str) -> bool {
    result.edges.iter().any(|edge| {
        edge.source_symbol == source
            && format!("{:?}", edge.edge_kind) == "Calls"
            && edge.target_symbol.ends_with(target_suffix)
    })
}

const RUNTIME: &str = "\
pub struct GpuRuntime;
impl GpuRuntime {
    pub fn host_access(&self) -> u32 { 1 }
    pub fn is_some(&self) -> bool { true }
    pub fn strong_count(&self) -> usize { 1 }
}
";

fn buffer(body: &str) -> String {
    format!(
        "use std::sync::{{Arc, Weak}};
use crate::runtime::GpuRuntime;
pub struct Inner {{ pub runtime: Weak<GpuRuntime>, pub rt: Arc<GpuRuntime>, pub boxed: Box<GpuRuntime> }}
pub struct GpuBuffer {{ inner: Arc<Inner>, rt: Arc<GpuRuntime> }}
impl GpuBuffer {{
    {body}
}}
"
    )
}

fn binds(body: &str, target: &str) -> bool {
    let source = buffer(body);
    let result = resolve(&[("src/runtime.rs", RUNTIME), ("src/buffer.rs", &source)]);
    calls(&result, "src/buffer.rs::GpuBuffer.map_host", target)
}

#[test]
fn the_audited_weak_upgrade_reaches_its_target() {
    assert!(binds(
        "pub fn map_host(&self) -> Result<u32, String> { let runtime = self.inner.runtime.upgrade().ok_or_else(|| \"gone\".to_string())?; Ok(runtime.host_access()) }",
        "GpuRuntime.host_access",
    ));
}

#[test]
fn every_unwrapped_upgrade_shape_reaches_its_target() {
    for body in [
        "pub fn map_host(&self) -> u32 { let runtime = self.inner.runtime.upgrade().unwrap(); runtime.host_access() }",
        "pub fn map_host(&self) -> u32 { let runtime = self.inner.runtime.upgrade().expect(\"live\"); runtime.host_access() }",
        "pub fn map_host(&self) -> Option<u32> { let runtime = self.inner.runtime.upgrade()?; Some(runtime.host_access()) }",
        "pub fn map_host(&self) -> Result<u32, &'static str> { let runtime = self.inner.runtime.upgrade().ok_or(\"gone\")?; Ok(runtime.host_access()) }",
        "pub fn map_host(&self) -> u32 { self.inner.runtime.upgrade().unwrap().host_access() }",
        "pub fn map_host(&self, w: Weak<GpuRuntime>) -> Option<u32> { let r = w.upgrade()?; Some(r.host_access()) }",
        "pub fn map_host(&self, w: &Weak<GpuRuntime>) -> u32 { w.upgrade().unwrap().host_access() }",
        "pub fn map_host(&self, w: &Weak<GpuRuntime>) -> Option<u32> { Some(w.upgrade()?.host_access()) }",
    ] {
        assert!(binds(body, "GpuRuntime.host_access"), "unbound: {body}");
    }
}

#[test]
fn a_field_behind_arc_rc_or_box_is_its_operand() {
    for body in [
        "pub fn map_host(&self) -> u32 { self.rt.host_access() }",
        "pub fn map_host(&self) -> u32 { self.inner.rt.host_access() }",
        "pub fn map_host(&self) -> u32 { self.inner.boxed.host_access() }",
    ] {
        assert!(binds(body, "GpuRuntime.host_access"), "unbound: {body}");
    }
}

#[test]
fn a_weak_has_no_methods_of_its_target_and_an_unwrapped_option_none() {
    assert!(
        !binds(
            "pub fn map_host(&self) -> usize { self.inner.runtime.strong_count() }",
            "GpuRuntime.strong_count",
        ),
        "a call on the Weak itself is Weak::strong_count, never the target's"
    );
    assert!(
        !binds(
            "pub fn map_host(&self) -> bool { let r = self.inner.runtime.upgrade(); r.is_some() }",
            "GpuRuntime.is_some",
        ),
        "an upgrade nothing unwrapped is an Option; Option::is_some is not the target's"
    );
}

#[test]
fn a_field_of_a_struct_declared_in_another_file_types_the_chain() {
    let inner = "use std::sync::{Arc, Weak};\nuse crate::runtime::GpuRuntime;\npub struct Inner { pub runtime: Weak<GpuRuntime>, pub rt: Arc<GpuRuntime> }\n";
    let buffer = "use std::sync::Arc;\nuse crate::inner::Inner;\npub struct GpuBuffer { inner: Arc<Inner> }\nimpl GpuBuffer {\n    pub fn map_host(&self) -> Result<u32, String> { let runtime = self.inner.runtime.upgrade().ok_or_else(|| \"gone\".to_string())?; Ok(runtime.host_access()) }\n    pub fn direct(&self) -> u32 { self.inner.rt.host_access() }\n}\n";
    let result = resolve(&[
        ("src/runtime.rs", RUNTIME),
        ("src/inner.rs", inner),
        ("src/buffer.rs", buffer),
    ]);
    assert!(calls(
        &result,
        "src/buffer.rs::GpuBuffer.map_host",
        "GpuRuntime.host_access"
    ));
    assert!(calls(
        &result,
        "src/buffer.rs::GpuBuffer.direct",
        "GpuRuntime.host_access"
    ));
}

/// `Arc<T>` and `Rc<T>` answer `clone`, `clone_from` and `as_ref`
/// themselves: method lookup reaches `&Arc<T>` (where `Clone` and `AsRef`
/// are implemented) before it derefs to `T`, and `Arc::clone` never calls
/// `T::clone`. Seeing through the pointer for those three would draw an
/// edge to a method that does not run.
const CLONE_RUNTIME: &str = "\
pub struct GpuRuntime;
impl Clone for GpuRuntime {
    fn clone(&self) -> Self { GpuRuntime }
}
impl GpuRuntime {
    pub fn host_access(&self) -> u32 { 1 }
    pub fn as_ref(&self) -> &Self { self }
}
";

fn binds_on_clone_runtime(body: &str, target: &str) -> bool {
    let source = buffer(body);
    let result = resolve(&[
        ("src/runtime.rs", CLONE_RUNTIME),
        ("src/buffer.rs", &source),
    ]);
    calls(&result, "src/buffer.rs::GpuBuffer.map_host", target)
}

#[test]
fn a_shared_pointers_own_methods_are_not_its_operands() {
    for (body, method) in [
        ("pub fn map_host(&self) -> Arc<GpuRuntime> { self.rt.clone() }", "GpuRuntime.clone"),
        ("pub fn map_host(&self) -> Arc<GpuRuntime> { self.inner.rt.clone() }", "GpuRuntime.clone"),
        ("pub fn map_host(&self, rt: Arc<GpuRuntime>) -> Arc<GpuRuntime> { rt.clone() }", "GpuRuntime.clone"),
        ("pub fn map_host(&self, rt: &Arc<GpuRuntime>) -> Arc<GpuRuntime> { rt.clone() }", "GpuRuntime.clone"),
        ("pub fn map_host(&self, rt: std::rc::Rc<GpuRuntime>) -> std::rc::Rc<GpuRuntime> { rt.clone() }", "GpuRuntime.clone"),
        ("pub fn map_host(&self) -> Arc<GpuRuntime> { let rt = Arc::new(GpuRuntime {}); rt.clone() }", "GpuRuntime.clone"),
        ("pub fn map_host(&self) -> Arc<GpuRuntime> { let rt: Arc<GpuRuntime> = Arc::new(GpuRuntime {}); rt.clone() }", "GpuRuntime.clone"),
        ("pub fn map_host(&self) -> Arc<GpuRuntime> { let rt = self.rt.clone(); rt.clone() }", "GpuRuntime.clone"),
        ("pub fn map_host(&self) -> Arc<GpuRuntime> { let rt = Arc::clone(&self.rt); rt.clone() }", "GpuRuntime.clone"),
        ("pub fn map_host(&self) -> u32 { self.rt.as_ref().host_access() }", "GpuRuntime.as_ref"),
    ] {
        assert!(!binds_on_clone_runtime(body, method), "{method} bound through the pointer: {body}");
    }
}

#[test]
fn a_box_clone_and_a_values_clone_still_reach_the_operand() {
    for body in [
        // `Box<T: Clone>::clone` clones the box's contents through `T::clone`.
        "pub fn map_host(&self, b: Box<GpuRuntime>) -> Box<GpuRuntime> { b.clone() }",
        "pub fn map_host(&self, r: &GpuRuntime) -> GpuRuntime { r.clone() }",
    ] {
        assert!(
            binds_on_clone_runtime(body, "GpuRuntime.clone"),
            "unbound: {body}"
        );
    }
    // And every other method still sees through the pointer.
    assert!(binds_on_clone_runtime(
        "pub fn map_host(&self, rt: Arc<GpuRuntime>) -> u32 { rt.host_access() }",
        "GpuRuntime.host_access",
    ));
}

/// `let r = self.rt.clone()` is a value of `self.rt`'s type: `Clone`
/// returns `Self`. So is `Arc::clone(&self.rt)`.
#[test]
fn a_local_bound_by_a_clone_has_the_type_it_cloned() {
    for body in [
        "pub fn map_host(&self) -> u32 { let r = self.rt.clone(); r.host_access() }",
        "pub fn map_host(&self) -> u32 { let r = self.inner.rt.clone(); r.host_access() }",
        "pub fn map_host(&self) -> u32 { let r = Arc::clone(&self.rt); r.host_access() }",
        "pub fn map_host(&self, rt: &Arc<GpuRuntime>) -> u32 { let r = rt.clone(); r.host_access() }",
        "pub fn map_host(&self, rt: std::rc::Rc<GpuRuntime>) -> u32 { let r = std::rc::Rc::clone(&rt); r.host_access() }",
    ] {
        assert!(binds(body, "GpuRuntime.host_access"), "unbound: {body}");
    }
}

/// A field's wrapper slot (`model::RUST_HELD_BY`) and `Weak` upgrade slot
/// (`model::RUST_UPGRADE_SLOT`) are facts for typing a receiver, not uses of
/// a type: the field's own reference already names the type it holds. Resolved
/// as references, the first drew an edge to an in-repo `Arc` namesake or
/// filed `Arc` in the ledger, and the second drew a second edge to the
/// target from the same span.
#[test]
fn a_fields_wrapper_and_upgrade_slots_are_not_references() {
    let shadow = "pub struct Arc;\npub struct Weak;\n";
    // `Arc` is not imported, so the in-repo `Arc` namesake is a candidate for
    // a slot that names it.
    let holder = "use crate::runtime::GpuRuntime;\npub struct Holder { pub rt: std::sync::Arc<GpuRuntime>, pub w: std::sync::Weak<GpuRuntime>, pub b: Box<std::sync::Arc<GpuRuntime>> }\n";
    let extractions: Vec<Extraction> = [
        ("src/runtime.rs", RUNTIME),
        ("src/shadow.rs", shadow),
        ("src/holder.rs", holder),
    ]
    .iter()
    .map(|(path, source)| extract_file(path, source))
    .collect();
    let is_slot = devmap_extract::model::is_receiver_slot;
    let slots = extractions
        .iter()
        .flat_map(|ext| &ext.references)
        .filter(|reference| is_slot(reference))
        .count();
    assert!(
        slots >= 3,
        "the fixture must carry slot references: {slots}"
    );
    let mut stripped = extractions.clone();
    for ext in &mut stripped {
        ext.references.retain(|reference| !is_slot(reference));
    }
    let answer = |extractions: &[Extraction]| {
        let mut resolver = Resolver::new();
        resolver.index_extractions(extractions);
        let result = resolver.resolve_all(extractions).unwrap();
        let mut edges: Vec<String> = result
            .edges
            .iter()
            .map(|edge| {
                format!(
                    "{} -{:?}-> {}",
                    edge.source_symbol, edge.edge_kind, edge.target_symbol
                )
            })
            .collect();
        edges.sort();
        let mut rows: Vec<String> = result
            .unresolved
            .iter()
            .map(|row| format!("{} {:?} {}", row.source_symbol, row.kind, row.callee_name))
            .collect();
        rows.sort();
        (edges, rows)
    };
    assert_eq!(answer(&extractions), answer(&stripped));
}

/// A `Weak<T>` upgrade is an `Arc<T>` (or an `Rc<T>`) once unwrapped, so its
/// own `clone` is the pointer's, exactly as on an `Arc<T>` field.
#[test]
fn an_upgraded_weak_answers_clone_as_the_pointer_it_is() {
    for body in [
        "pub fn map_host(&self) -> Option<Arc<GpuRuntime>> { let rt = self.inner.runtime.upgrade()?; Some(rt.clone()) }",
        "pub fn map_host(&self) -> Option<Arc<GpuRuntime>> { Some(self.inner.runtime.upgrade()?.clone()) }",
        "pub fn map_host(&self) -> Arc<GpuRuntime> { self.inner.runtime.upgrade().unwrap().clone() }",
        "pub fn map_host(&self, w: Weak<GpuRuntime>) -> Option<Arc<GpuRuntime>> { let r = w.upgrade()?; Some(r.clone()) }",
    ] {
        assert!(
            !binds_on_clone_runtime(body, "GpuRuntime.clone"),
            "GpuRuntime.clone bound through an upgraded pointer: {body}"
        );
    }
    assert!(binds_on_clone_runtime(
        "pub fn map_host(&self) -> Option<u32> { let rt = self.inner.runtime.upgrade()?; Some(rt.host_access()) }",
        "GpuRuntime.host_access",
    ));
}

/// A clone of a local that is itself a clone of a pointer is the same pointer:
/// the chain is followed through every binding, not one.
#[test]
fn a_clone_of_a_cloned_pointer_is_still_the_pointer() {
    for body in [
        "pub fn map_host(&self) -> Arc<GpuRuntime> { let a = self.rt.clone(); let b = a.clone(); b.clone() }",
        "pub fn map_host(&self) -> Arc<GpuRuntime> { let a = Arc::clone(&self.rt); let b = a.clone(); let c = b.clone(); c.clone() }",
    ] {
        assert!(
            !binds_on_clone_runtime(body, "GpuRuntime.clone"),
            "GpuRuntime.clone bound through a cloned pointer: {body}"
        );
    }
    assert!(binds_on_clone_runtime(
        "pub fn map_host(&self) -> u32 { let a = self.rt.clone(); let b = a.clone(); b.host_access() }",
        "GpuRuntime.host_access",
    ));
}

/// Every wrapper a value is held through is read, not only the outermost:
/// `Box<Arc<T>>::clone` clones the `Arc`, so `T::clone` does not run.
#[test]
fn a_pointer_inside_a_box_still_answers_its_own_clone() {
    let holder = |body: &str| {
        format!(
            "use std::sync::Arc;
use crate::runtime::GpuRuntime;
pub struct GpuBuffer {{ ba: Box<Arc<GpuRuntime>>, ab: Arc<Box<GpuRuntime>>, bb: Box<Box<GpuRuntime>> }}
impl GpuBuffer {{
    {body}
}}
"
        )
    };
    let binds_here = |body: &str, target: &str| {
        let source = holder(body);
        let result = resolve(&[
            ("src/runtime.rs", CLONE_RUNTIME),
            ("src/buffer.rs", &source),
        ]);
        calls(&result, "src/buffer.rs::GpuBuffer.map_host", target)
    };
    for body in [
        "pub fn map_host(&self) -> Box<Arc<GpuRuntime>> { self.ba.clone() }",
        "pub fn map_host(&self) -> Arc<Box<GpuRuntime>> { self.ab.clone() }",
        "pub fn map_host(&self, b: Box<Arc<GpuRuntime>>) -> Box<Arc<GpuRuntime>> { b.clone() }",
        "pub fn map_host(&self) -> Box<Arc<GpuRuntime>> { let b = Box::new(Arc::new(GpuRuntime {})); b.clone() }",
    ] {
        assert!(
            !binds_here(body, "GpuRuntime.clone"),
            "GpuRuntime.clone bound through a nested pointer: {body}"
        );
    }
    for (body, target) in [
        (
            "pub fn map_host(&self) -> Box<Box<GpuRuntime>> { self.bb.clone() }",
            "GpuRuntime.clone",
        ),
        (
            "pub fn map_host(&self) -> u32 { self.ba.host_access() }",
            "GpuRuntime.host_access",
        ),
    ] {
        assert!(binds_here(body, target), "unbound: {body}");
    }
}

/// A struct the file imports from outside the index is not the in-repo struct
/// that happens to share its name: its fields are unknown.
#[test]
fn a_struct_imported_from_outside_the_index_is_not_its_namesake() {
    let namesake = "use std::sync::Arc;\nuse crate::runtime::GpuRuntime;\npub struct Inner { pub rt: Arc<GpuRuntime> }\n";
    let buffer = "use some_external_crate::Inner;\npub struct GpuBuffer { inner: Inner }\nimpl GpuBuffer {\n    pub fn map_host(&self) -> u32 { self.inner.rt.host_access() }\n}\n";
    let result = resolve(&[
        ("src/runtime.rs", RUNTIME),
        ("src/inner.rs", namesake),
        ("src/buffer.rs", buffer),
    ]);
    assert!(
        !calls(
            &result,
            "src/buffer.rs::GpuBuffer.map_host",
            "GpuRuntime.host_access"
        ),
        "an external Inner's field was typed from the in-repo namesake"
    );
}

/// A method called `upgrade` is not a `Weak` upgrade unless its receiver is a
/// `Weak`: `conn.upgrade()?` on a user type returns that type, whose own
/// `clone` runs.
#[test]
fn a_user_method_called_upgrade_is_not_a_weak_upgrade() {
    let conn = "pub struct Conn;
impl Clone for Conn {
    fn clone(&self) -> Self { Conn }
}
impl Conn {
    pub fn upgrade(&self) -> Option<Conn> { Some(Conn) }
    pub fn run(&self) -> Option<Conn> { let c = self.upgrade()?; Some(c.clone()) }
}
pub fn drive(conn: &Conn) -> Option<Conn> { let c = conn.upgrade()?; Some(c.clone()) }
";
    let result = resolve(&[("src/conn.rs", conn)]);
    // Whether the value of a user method through `?` is typed is another
    // rung's question; what this one must never do is answer the call as a
    // pointer's own `clone`, which files it external and hides the edge.
    for caller in ["src/conn.rs::drive", "src/conn.rs::Conn.run"] {
        let answered_as_pointer = result.unresolved.iter().any(|row| {
            row.source_symbol == caller
                && row.callee_name == "clone"
                && format!("{:?}", row.resolution).contains("held through")
        });
        assert!(
            !answered_as_pointer,
            "{caller}: a Conn's clone was answered as a pointer's"
        );
    }
}

/// `let rt = rt.clone();` — the shadowing clone before a `move` closure — is
/// still the pointer it cloned.
#[test]
fn a_shadowing_clone_of_a_pointer_is_still_the_pointer() {
    assert!(
        !binds_on_clone_runtime(
            "pub fn map_host(&self, rt: Arc<GpuRuntime>) -> Arc<GpuRuntime> { let rt = rt.clone(); rt.clone() }",
            "GpuRuntime.clone",
        ),
        "GpuRuntime.clone bound through a shadowing clone of an Arc"
    );
    assert!(binds_on_clone_runtime(
        "pub fn map_host(&self) -> u32 { let rt = self.rt.clone(); let rt = rt.clone(); rt.host_access() }",
        "GpuRuntime.host_access",
    ));
}

/// A glob import from outside the index does not hide a struct the file
/// reaches through a glob of an indexed module.
#[test]
fn an_external_glob_beside_a_local_one_keeps_the_local_struct() {
    let inner = "use std::sync::Arc;\nuse crate::runtime::GpuRuntime;\npub struct Inner { pub rt: Arc<GpuRuntime> }\n";
    let buffer = "use some_external_crate::prelude::*;\nuse crate::inner::*;\npub struct GpuBuffer { inner: Inner }\nimpl GpuBuffer {\n    pub fn map_host(&self) -> u32 { self.inner.rt.host_access() }\n}\n";
    let result = resolve(&[
        ("src/runtime.rs", RUNTIME),
        ("src/inner.rs", inner),
        ("src/buffer.rs", buffer),
    ]);
    assert!(calls(
        &result,
        "src/buffer.rs::GpuBuffer.map_host",
        "GpuRuntime.host_access"
    ));
}

/// The ledger row for a call a nested pointer answers names the wrapper that
/// answered it, not the whole chain.
#[test]
fn a_nested_pointers_row_names_the_wrapper_that_answered() {
    let source = "use std::sync::Arc;
use crate::runtime::GpuRuntime;
pub struct GpuBuffer { ba: Box<Arc<GpuRuntime>> }
impl GpuBuffer {
    pub fn map_host(&self) -> Box<Arc<GpuRuntime>> { self.ba.clone() }
}
";
    let result = resolve(&[("src/runtime.rs", CLONE_RUNTIME), ("src/buffer.rs", source)]);
    let row = result
        .unresolved
        .iter()
        .find(|row| row.callee_name == "clone" && row.source_symbol.ends_with("map_host"))
        .expect("the clone call is a ledger row");
    let reason = format!("{:?}", row.resolution);
    assert!(
        reason.contains("std::sync::Arc") && !reason.contains("Box/Arc"),
        "{reason}"
    );
}

/// A shadowing clone (`let g = Arc::clone(&g);`) of a local whose own hint
/// is a wrapper constructor keeps the `g.clone()` hint: forwarding the outer
/// `Arc::new()` shape, which has lost the type `open` returns, typed the
/// receiver `Arc` and cost the edge. The shape of ojas-wgpu's stress test.
#[test]
fn a_shadowing_clone_does_not_take_a_wrapper_constructors_hint() {
    let runtime = "pub trait Module { fn host_access(&self) -> u32; }
pub struct GpuRuntime;
impl Module for GpuRuntime { fn host_access(&self) -> u32 { 1 } }
";
    let source = "use std::sync::Arc;
use crate::runtime::{GpuRuntime, Module};
fn open() -> GpuRuntime { GpuRuntime }
fn work(g: &GpuRuntime) -> u32 { g.host_access() }
fn watch<T>(f: impl FnOnce() -> T) -> T { f() }
fn drive() {
    watch(|| {
        let g = Arc::new(open());
        let bad = {
            let g = Arc::clone(&g);
            std::thread::spawn(move || {
                let _y = g.host_access();
            })
        };
        work(&g)
    });
}
";
    let extraction = devmap_extract::extract_file("src/drive.rs", source);
    let shadow: Vec<_> = extraction
        .local_bindings
        .iter()
        .filter(|binding| binding.name == "g" && binding.held_by.is_some())
        .map(|binding| binding.initializer.as_deref())
        .collect();
    assert!(
        !shadow.is_empty() && shadow.iter().all(|shape| *shape == Some("g.clone()")),
        "{shadow:?}"
    );
    let result = resolve(&[("src/runtime.rs", runtime), ("src/drive.rs", source)]);
    assert!(calls(
        &result,
        "src/drive.rs::drive",
        "GpuRuntime.host_access"
    ));
}

/// A clone of a local built by a wrapped associated call
/// (`Arc::new(BandCell::new())`) still takes that call's hint, shadowed or
/// not: the shape of ojas-simd's `close_waits_for_a_running_band` and tessl's
/// `prepare_commit`. Only a wrapper's own call is refused as a hint.
#[test]
fn a_clone_of_a_wrapped_associated_value_takes_its_hint() {
    let cell = "pub struct BandCell;
impl BandCell {
    pub fn new() -> Self { BandCell }
    pub fn run(&self) -> u32 { 1 }
    pub fn close(&self) -> u32 { 2 }
}
";
    let source = "use std::sync::Arc;
use crate::cell::BandCell;
fn drive() {
    let cell = Arc::new(BandCell::new());
    let worker = {
        let cell = Arc::clone(&cell);
        std::thread::spawn(move || cell.run())
    };
    let cb = Arc::clone(&cell);
    std::thread::spawn(move || cb.close());
}
";
    let result = resolve(&[("src/cell.rs", cell), ("src/drive.rs", source)]);
    assert!(calls(&result, "src/drive.rs::drive", "BandCell.run"));
    assert!(calls(&result, "src/drive.rs::drive", "BandCell.close"));
}
