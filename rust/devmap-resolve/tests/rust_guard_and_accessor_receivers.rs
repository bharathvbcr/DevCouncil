//! Rust values read out of a standard container: a lock guard, a `RefCell`
//! borrow, an opened `Option`, an element, a map value.
//!
//! Every method has a namesake on a second type, so only the container's
//! declared contents can bind the call.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::model::ResolutionResult;
use devmap_resolve::Resolver;

const TYPES: &str = "\
pub struct Store;\nimpl Store {\n    pub fn hit(&self) {}\n    pub fn clone(&self) {}\n    pub fn is_some(&self) {}\n    pub fn len(&self) {}\n}\n\
pub struct Decoy;\nimpl Decoy {\n    pub fn hit(&self) {}\n    pub fn clone(&self) {}\n    pub fn is_some(&self) {}\n    pub fn len(&self) {}\n}\n";

const HOLDER: &str = "\
use std::cell::RefCell;\nuse std::collections::{BTreeMap, HashMap};\nuse std::sync::{Arc, Mutex, RwLock};\nuse crate::types::Store;\n\
pub struct Holder {\n    pub store: Mutex<Store>,\n    pub shared: Arc<RwLock<Store>>,\n    pub cell: RefCell<Store>,\n    pub opt: Option<Box<Store>>,\n    pub arcs: Option<Arc<Store>>,\n    pub items: Vec<Store>,\n    pub map: HashMap<String, Store>,\n    pub tree: BTreeMap<u32, Arc<Store>>,\n    pub foreign: Mutex<other::Store>,\n    pub open: Option<Store>,\n    pub last: Option<Store>,\n}\n\
impl Holder {
    pub fn open(&self) -> Result<u8, u8> { Ok(1) }
    pub fn pool(&self) -> &Mutex<Store> { &self.store }
    pub fn shared_lock(&self) -> &Arc<RwLock<Store>> { &self.shared }
    pub fn foreign_pool(&self) -> &Mutex<other::Store> { &self.foreign }
}
pub struct Pair(pub Mutex<Store>, pub u8);
pub struct Generic<Store> {
    pub inner: Mutex<Store>,
}
";

fn resolve(files: &[(&str, &str)]) -> ResolutionResult {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, body)| extract_file(path, body))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).expect("resolution")
}

/// The methods of `Store` and `Decoy` that `body`, a method of `Holder` in
/// another file than its fields, calls.
fn calls_in(signature: &str, body: &str) -> Vec<String> {
    let uses = format!(
        "use crate::holder::{{Generic, Holder, Pair}};\nuse crate::types::Store;\nuse std::collections::HashMap;\nuse std::sync::Mutex;\n\
         impl Holder {{\n    fn probe({signature}) {{\n        {body}\n    }}\n}}\n"
    );
    calls_from(
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"p\"\nversion = \"0.1.0\"\n",
            ),
            ("src/lib.rs", "mod holder;\nmod types;\nmod uses;\n"),
            ("src/types.rs", TYPES),
            ("src/holder.rs", HOLDER),
            ("src/uses.rs", &uses),
        ],
        "src/uses.rs",
    )
}

fn calls_from(files: &[(&str, &str)], from: &str) -> Vec<String> {
    let mut calls: Vec<String> = resolve(files)
        .edges
        .iter()
        .filter(|edge| edge.edge_kind == EdgeKind::Calls && edge.source_file == from)
        .filter(|edge| edge.target_file == "src/types.rs")
        .map(|edge| {
            edge.target_symbol
                .rsplit("::")
                .next()
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    calls.sort();
    calls.dedup();
    calls
}

#[track_caller]
fn binds(signature: &str, body: &str) {
    assert_eq!(calls_in(signature, body), ["Store.hit"], "{body}");
}

#[track_caller]
fn binds_nothing(signature: &str, body: &str) {
    assert!(
        calls_in(signature, body).is_empty(),
        "{body}: {:?}",
        calls_in(signature, body)
    );
}

#[test]
fn a_guard_taken_from_a_field_is_the_value_it_guards() {
    for body in [
        "self.store.lock().unwrap().hit();",
        "self.store.lock().expect(\"poisoned\").hit();",
        "self.shared.read().unwrap().hit();",
        "self.shared.write().unwrap().hit();",
        "self.cell.borrow().hit();",
        "self.cell.borrow_mut().hit();",
        "let g = self.store.lock().unwrap(); g.hit();",
        "let mut g = self.shared.write().unwrap(); g.hit();",
        "let g = self.cell.borrow(); g.hit();",
        "if let Ok(g) = self.store.lock() { g.hit(); }",
    ] {
        binds("&self", body);
    }
    binds(
        "&self, other: &Holder",
        "other.store.lock().unwrap().hit();",
    );
    binds(
        "&self, other: &Holder",
        "let g = other.store.lock().unwrap(); g.hit();",
    );
    binds("&self, pair: &Pair", "pair.0.lock().unwrap().hit();");
    binds("&self, m: &Mutex<Store>", "m.lock().unwrap().hit();");
}

#[test]
fn an_opened_option_an_element_and_a_map_value_are_what_the_container_holds() {
    for body in [
        "self.opt.as_ref().unwrap().hit();",
        "self.opt.as_mut().unwrap().hit();",
        "if let Some(s) = &self.opt { s.hit(); }",
        "if let Some(s) = self.opt.as_ref() { s.hit(); }",
        "let Some(s) = self.opt.as_ref() else { return }; let _ = s; self.opt.as_ref().unwrap().hit();",
        "match &self.opt { Some(s) => s.hit(), None => {} }",
        "self.items[0].hit();",
        "self.items.first().unwrap().hit();",
        "self.items.last().unwrap().hit();",
        "self.items.get(3).unwrap().hit();",
        "if let Some(s) = self.items.first() { s.hit(); }",
        "let s = &self.items[0]; self.items[0].hit(); let _ = s;",
        "self.map.get(\"k\").unwrap().hit();",
        "self.map[\"k\"].hit();",
        "self.tree.get(&1).unwrap().hit();",
        "if let Some(s) = self.map.get(\"k\") { s.hit(); }",
        "if let Some(s) = self.tree.get(&1) { s.hit(); }",
        // A field that shares an accessor's name.
        "self.last.as_ref().unwrap().hit();",
        "if let Some(s) = &self.last { s.hit(); }",
    ] {
        binds("&mut self", body);
    }
    binds(
        "&self, m: &HashMap<String, Store>",
        "m.get(\"k\").unwrap().hit();",
    );
    binds("&self, o: Option<&Store>", "o.unwrap().hit();");
}

#[test]
fn an_access_that_does_not_reach_the_value_types_nothing() {
    for body in [
        // Not unwrapped: a `LockResult`, an `Option`.
        "self.store.lock().hit();",
        "self.opt.as_ref().is_some();",
        "self.opt.is_some();",
        "self.map.get(\"k\").is_some();",
        "self.items.first().is_some();",
        // The container's own methods.
        "self.items.len();",
        "self.map.len();",
        // Another container's method.
        "self.store.read().unwrap().hit();",
        "self.shared.lock().unwrap().hit();",
        "self.store.borrow().hit();",
        "self.cell.lock().unwrap().hit();",
        // A map's iterator yields pairs, and a range a slice.
        "self.map.iter().next().unwrap().hit();",
        "self.items[1..].hit();",
        "if let Some(s) = self.map.iter().next() { s.hit(); }",
        // The value of a method that shares the field's name.
        "self.open().unwrap().hit();",
        // A type of another crate that only shares the name.
        "self.foreign.lock().unwrap().hit();",
        // The `Arc`'s own `clone` and `as_ref`.
        "self.arcs.as_ref().unwrap().clone();",
        "if let Some(s) = self.tree.get(&1) { s.clone(); }",
        "if let Ok(s) = &self.opt { s.hit(); }",
    ] {
        binds_nothing("&self", body);
    }
    binds_nothing("&self, g: &Generic<u8>", "g.inner.lock().unwrap().hit();");
}

#[test]
fn a_local_shadowing_the_container_is_not_the_container() {
    let map = "&self, m: &HashMap<String, Store>";
    binds_nothing(map, "let m = other(); m.get(\"k\").unwrap().hit();");
    binds_nothing(
        map,
        "let m = other(); if let Some(s) = m.get(\"k\") { s.hit(); }",
    );
    binds_nothing(map, "run(|m| m.get(\"k\").unwrap().hit());");
    let holder = "&self, other: &Holder";
    binds_nothing(
        holder,
        "let other = make(); let g = other.store.lock().unwrap(); g.hit();",
    );
    // The guard's own name rebound before the call.
    binds_nothing(
        "&self",
        "let g = self.store.lock().unwrap(); let g = make(); g.hit();",
    );
}

/// The parameter a nearer binder shadows never answers for it: a loop variable,
/// a closure's parameter, a pattern or a block's `let` is typed by itself.
#[test]
fn a_binder_that_shadows_a_container_parameter_is_typed_by_itself() {
    let calls = |signature: &str, body: &str| {
        calls_from(
            &[
                (
                    "Cargo.toml",
                    "[package]\nname = \"p\"\nversion = \"0.1.0\"\n",
                ),
                ("src/lib.rs", "mod types;\nmod uses;\n"),
                ("src/types.rs", TYPES),
                (
                    "src/uses.rs",
                    &format!(
                        "use crate::types::{{Decoy, Store}};\nuse std::collections::HashMap;\nuse std::sync::Mutex;\n\
                         pub struct InStore {{ pub inner: Mutex<Store>, pub items: Vec<Store> }}\n\
                         pub struct InDecoy {{ pub inner: Mutex<Decoy>, pub items: Vec<Decoy> }}\n\
                         fn probe({signature}) {{\n    {body}\n}}\n"
                    ),
                ),
            ],
            "src/uses.rs",
        )
    };
    // The parameter holds a `Store`, what shadows it a `Decoy`.
    let shadowed = [
        (
            "o: Option<Store>, xs: Vec<Option<Decoy>>",
            &[
                "for o in xs { o.unwrap().hit(); }",
                "xs.into_iter().for_each(|o| o.unwrap().hit());",
                "let f = |o: Option<Decoy>| { o.unwrap().hit(); };",
                "let f = |o: Option<Decoy>| if let Some(x) = &o { x.hit(); };",
                "let o: Option<Decoy> = None; if let Some(x) = &o { x.hit(); }",
                "if let Some(o) = xs.pop() { o.unwrap().hit(); }",
            ][..],
        ),
        (
            "m: &Mutex<Store>, k: &Mutex<Decoy>",
            &[
                "let f = |m: &Mutex<Decoy>| m.lock().unwrap().hit();",
                "let f = |m: &Mutex<Decoy>| { let g = m.lock().unwrap(); g.hit(); };",
                "{ let m: &Mutex<Decoy> = k; m.lock().unwrap().hit(); }",
                "{ let m: &Mutex<Decoy> = k; let g = m.lock().unwrap(); g.hit(); }",
            ][..],
        ),
        (
            "h: HashMap<u8, Store>",
            &[
                "let f = |h: HashMap<u8, Decoy>| if let Some(x) = h.get(&1) { x.hit(); };",
                "let f = |h: HashMap<u8, Decoy>| h[&1].hit();",
            ][..],
        ),
        (
            "v: Vec<Store>, xs: Vec<Vec<Decoy>>",
            &[
                "for v in xs { v[0].hit(); }",
                "for v in xs { v.first().unwrap().hit(); }",
                "for v in xs { if let Some(x) = v.get(1) { x.hit(); } }",
            ][..],
        ),
        (
            "o: &InStore, xs: Vec<InDecoy>, k: &InDecoy",
            &[
                "for o in xs { o.inner.lock().unwrap().hit(); }",
                "for o in xs { o.items[0].hit(); }",
                "for o in xs { let g = o.inner.lock().unwrap(); g.hit(); }",
                "let f = |o: &InDecoy| o.inner.lock().unwrap().hit();",
                "let f = |o: &InDecoy| { let g = o.inner.lock().unwrap(); g.hit(); };",
                "{ let o: &InDecoy = k; o.inner.lock().unwrap().hit(); }",
                "{ let o: &InDecoy = k; if let Some(x) = o.items.first() { x.hit(); } }",
            ][..],
        ),
    ];
    for (signature, bodies) in shadowed {
        for body in bodies {
            let found = calls(signature, body);
            assert!(
                !found.contains(&"Store.hit".to_string()),
                "{signature} | {body}: {found:?}"
            );
        }
    }
    // Not shadowed, or shadowed only where the use is not.
    for (signature, body) in [
        ("o: Option<Store>", "let f = || o.unwrap().hit();"),
        (
            "o: Option<Store>, xs: Vec<Option<Decoy>>",
            "for o in xs {} o.unwrap().hit();",
        ),
        (
            "k: &InStore",
            "let o: &InStore = k; if let Some(x) = o.items.first() { x.hit(); }",
        ),
        (
            "k: &InStore",
            "let f = || { let o: &InStore = k; let g = o.inner.lock().unwrap(); g.hit(); };",
        ),
        (
            "o: &InStore, c: bool",
            "if let Some(x) = &o.other { x.go(); } else if let Some(x) = o.items.first() { x.hit(); }",
        ),
        (
            "o: &InStore, xs: Vec<Option<Decoy>>",
            "if let Some(o) = xs.first() {} else if let Some(x) = o.items.first() { x.hit(); }",
        ),
        (
            "o: &InStore, k: &InDecoy",
            "{ let o = k; } let g = o.inner.lock().unwrap(); g.hit();",
        ),
    ] {
        assert_eq!(
            calls(signature, body),
            ["Store.hit"],
            "{signature} | {body}"
        );
    }
    // After the inner block ends, `o` refers to the outer parameter `&InStore`
    // again; the chain walker resolves it via its site-local binding without
    // leaking the inner block's `&InDecoy` (which is tested on line 276).
    assert_eq!(
        calls(
            "o: &InStore, k: &InDecoy",
            "{ let o: &InDecoy = k; } o.inner.lock().unwrap().hit();",
        ),
        ["Store.hit"]
    );
    // What the nearer binder states is what is read.
    for (signature, body) in [
        (
            "o: Option<Store>, xs: Vec<Option<Decoy>>",
            "for o in xs { o.unwrap().hit(); }",
        ),
        (
            "m: &Mutex<Store>",
            "let f = |m: &Mutex<Decoy>| m.lock().unwrap().hit();",
        ),
        (
            "o: &InStore, xs: Vec<InDecoy>",
            "for o in xs { o.inner.lock().unwrap().hit(); }",
        ),
    ] {
        assert_eq!(
            calls(signature, body),
            ["Decoy.hit"],
            "{signature} | {body}"
        );
    }
}

#[test]
fn a_container_the_corpus_declares_itself_is_not_the_standard_one() {
    let calls = calls_from(
        &[
            ("src/lib.rs", "mod own;\nmod types;\nmod uses;\n"),
            ("src/types.rs", TYPES),
            (
                "src/own.rs",
                "pub struct Mutex<T>(T);\nimpl<T> Mutex<T> {\n    pub fn lock(&self) -> Result<u8, u8> { Ok(1) }\n}\n",
            ),
            (
                "src/uses.rs",
                "use crate::own::Mutex;\nuse crate::types::Store;\npub struct H { store: Mutex<Store> }\nimpl H {\n    fn go(&self) { self.store.lock().unwrap().hit(); }\n}\n",
            ),
        ],
        "src/uses.rs",
    );
    assert!(calls.is_empty(), "{calls:?}");
}

/// `self.items[i].parts[j]` and `self.items[i][j]` end in a bracket too, and
/// neither is an element of `items`.
#[test]
fn an_index_past_the_first_element_is_not_that_element() {
    for body in [
        "self.items[0].parts[1].hit();",
        "self.items[0][1].hit();",
        "self.map[\"k\"].parts[1].hit();",
        "let s = &self.items[0][1]; s.hit();",
    ] {
        binds_nothing("&self", body);
    }
    binds("&self, at: [usize; 2]", "self.items[at[0]].hit();");
}

/// `Vec::get` takes a range too, and hands out a slice for it.
#[test]
fn a_range_handed_to_get_reads_no_element() {
    for body in [
        "self.items.get(0..2).unwrap().len();",
        "self.items.get(1..).unwrap().len();",
        "let s = self.items.get(..2).unwrap(); s.len();",
        "if let Some(s) = self.items.get_mut(..) { s.len(); }",
    ] {
        binds_nothing("&mut self", body);
    }
    binds("&self", "self.items.get(1).unwrap().hit();");
}

#[test]
fn method_returned_locks_and_unwrap_or_else_poison_recovery_resolve() {
    for body in [
        "self.store.lock().unwrap_or_else(|e| e.into_inner()).hit();",
        "self.shared.read().unwrap_or_else(|e| e.into_inner()).hit();",
        "self.shared.write().unwrap_or_else(|e| e.into_inner()).hit();",
        "let g = self.store.lock().unwrap_or_else(|e| e.into_inner()); g.hit();",
        "self.pool().lock().unwrap().hit();",
        "self.pool().lock().expect(\"poisoned\").hit();",
        "self.pool().lock().unwrap_or_else(|e| e.into_inner()).hit();",
        "self.shared_lock().read().unwrap().hit();",
        "self.shared_lock().write().unwrap_or_else(|e| e.into_inner()).hit();",
    ] {
        binds("&self", body);
    }
    binds(
        "&self, m: &Mutex<Store>",
        "m.lock().unwrap_or_else(|e| e.into_inner()).hit();",
    );
    binds(
        "&self, m: &Mutex<Store>",
        "let g = m.lock().unwrap_or_else(|e| e.into_inner()); g.hit();",
    );
    // Negative guardrails: un-unwrapped lock, wrong lock method, or foreign inner type.
    for body in [
        "self.pool().lock().hit();",
        "self.pool().read().unwrap().hit();",
        "self.shared_lock().lock().unwrap().hit();",
        "self.foreign_pool().lock().unwrap().hit();",
        "self.foreign_pool().lock().unwrap_or_else(|e| e.into_inner()).hit();",
    ] {
        binds_nothing("&self", body);
    }
}

#[test]
fn local_expect_unwrap_and_unwrap_or_else_rebinding_preserves_inner_type() {
    for body in [
        "let o = o.expect(\"present\"); o.hit();",
        "let o = o.unwrap(); o.hit();",
        "let o = o.unwrap_or_else(|| Store); o.hit();",
    ] {
        binds("&self, o: Option<Store>", body);
    }
    for body in [
        "let r = r.expect(\"ok\"); r.hit();",
        "let r = r.unwrap(); r.hit();",
        "let r = r.unwrap_or_else(|_| Store); r.hit();",
    ] {
        binds("&self, r: Result<Store, u8>", body);
    }
}
