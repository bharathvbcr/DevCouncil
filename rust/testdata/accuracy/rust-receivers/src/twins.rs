use crate::dup_a;
use crate::dup_b::{open_b, Store};

/// Typed by the callee's own `Store`, which this file does not import.
pub fn callee_scope() -> u32 {
    let store = dup_a::open_a();
    store.save()
}

pub fn caller_scope() -> u32 {
    let store = open_b();
    store.save()
}

pub fn written() -> u32 {
    let store: Store = open_b();
    store.save()
}
