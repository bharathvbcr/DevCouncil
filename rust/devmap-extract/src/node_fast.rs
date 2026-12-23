//! `Node::kind`, `Node::child_by_field_name` and `Node::parent` without their
//! per-call scans.
//!
//! tree-sitter answers both from static grammar tables, and its Rust binding
//! re-derives the answer every time: `kind()` measures the C string and
//! validates it as UTF-8, and `child_by_field_name` compares the name against
//! the grammar's field names one by one. The extractor asks both tens of
//! millions of times per build, always about the same few hundred strings.
//!
//! [`NodeExt`] answers from two small per-thread tables instead, and `parent()`
//! from the file's parent index. Its methods
//! carry the binding's own names and take `self` by value, so in a module that
//! imports the trait, `node.kind()` on a `Node` resolves here: a by-value
//! receiver is tried before the inherent `&self` method. On a `&Node` the
//! inherent method still wins. Either way the answer is the same, so a module
//! that does not import the trait is slower and never wrong.

use std::cell::Cell;
use std::ffi::{c_char, CStr};
use tree_sitter::{ffi, Node};

/// Slots per table. A file's grammar has a few hundred kinds and at most a
/// hundred or so field names, so a direct-mapped table this size rarely evicts.
const SLOTS: usize = 1024;

/// One kind name: its address in the grammar's symbol table, and its text.
type KindSlot = Cell<Option<(*const c_char, &'static str)>>;

/// One resolved field name.
#[derive(Clone, Copy)]
struct FieldSlot {
    language: *const ffi::TSLanguage,
    name: *const u8,
    len: usize,
    /// Zero when the grammar has no such field, as tree-sitter reports it.
    id: u16,
}

thread_local! {
    static KINDS: [KindSlot; SLOTS] = const { [const { Cell::new(None) }; SLOTS] };
    static FIELDS: [Cell<Option<FieldSlot>>; SLOTS] =
        const { [const { Cell::new(None) }; SLOTS] };
}

#[inline]
fn slot_of(key: usize) -> usize {
    ((key as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 54) as usize
}

const _: () = assert!(SLOTS == 1 << (64 - 54));

/// See the module documentation. The names shadow the inherent methods.
pub(crate) trait NodeExt<'tree>: Copy {
    /// `Node::kind()`.
    fn kind(self) -> &'static str;

    /// `Node::child_by_field_name(name)`.
    ///
    /// `'static` because the table is keyed by the name's address, which only
    /// a string that is never freed keeps for itself.
    fn child_by_field_name(self, name: &'static str) -> Option<Node<'tree>>;

    /// `Node::parent()`, read from the file's parent index while the tree is
    /// being extracted. The binding descends from the root on every call, so a
    /// climb in a large file costs its depth times its width without this. An
    /// ancestor walk that may run long still belongs to `bounded_parent`, which
    /// also watches the deadline.
    fn parent(self) -> Option<Node<'tree>>;
}

impl<'tree> NodeExt<'tree> for Node<'tree> {
    #[inline]
    fn kind(self) -> &'static str {
        // SAFETY: the raw node is a live `Node`'s, so its tree is alive.
        let name = unsafe { ffi::ts_node_type(self.into_raw()) };
        KINDS.with(|slots| {
            let slot = &slots[slot_of(name as usize)];
            match slot.get() {
                Some((cached, text)) if std::ptr::eq(cached, name) => text,
                _ => {
                    // SAFETY: the same call and lifetime the binding's
                    // `Node::kind` relies on: a NUL-terminated string in the
                    // grammar's static symbol table. Every grammar this crate
                    // parses with is linked in, so the address stays its own.
                    let text = unsafe { CStr::from_ptr(name) }
                        .to_str()
                        .expect("grammar kind names are UTF-8");
                    slot.set(Some((name, text)));
                    text
                }
            }
        })
    }

    #[inline]
    fn parent(self) -> Option<Node<'tree>> {
        crate::parent_index::parent(self).unwrap_or_else(|| Node::parent(&self))
    }

    #[inline]
    fn child_by_field_name(self, name: &'static str) -> Option<Node<'tree>> {
        let raw = self.into_raw();
        // SAFETY: the raw node is a live `Node`'s, so its tree is alive, and
        // the language is only compared and passed back to tree-sitter.
        let language = unsafe { ffi::ts_node_language(raw) };
        let id = FIELDS.with(|slots| {
            let key = (name.as_ptr() as usize) ^ (language as usize).rotate_left(17) ^ name.len();
            let slot = &slots[slot_of(key)];
            match slot.get() {
                Some(hit)
                    if std::ptr::eq(hit.name, name.as_ptr())
                        && std::ptr::eq(hit.language, language)
                        && hit.len == name.len() =>
                {
                    hit.id
                }
                _ => {
                    // SAFETY: `language` is the live tree's, and the pointer
                    // and length are one Rust string's.
                    let id = unsafe {
                        ffi::ts_language_field_id_for_name(
                            language,
                            name.as_ptr().cast::<c_char>(),
                            name.len() as u32,
                        )
                    };
                    slot.set(Some(FieldSlot {
                        language,
                        name: name.as_ptr(),
                        len: name.len(),
                        id,
                    }));
                    id
                }
            }
        });
        if id == 0 {
            return None;
        }
        // SAFETY: a child of a live node, null when there is none; it belongs
        // to the same tree and so has the same lifetime.
        unsafe {
            let child = ffi::ts_node_child_by_field_id(raw, id);
            (!child.id.is_null()).then(|| Node::from_raw(child))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::treesitter::{grammar_for, GRAMMAR_LANGUAGE_KEYS};

    /// Every grammar, over a source that is mostly errors in most of them, with
    /// the tables warm from the grammar before: the shadowing methods and the
    /// binding's agree on every node, for fields the grammar has and lacks.
    #[test]
    fn both_lookups_agree_with_the_binding_for_every_grammar() {
        const FIELDS: &[&str] = &[
            "name",
            "body",
            "type",
            "function",
            "value",
            "left",
            "right",
            "arguments",
            "parameters",
            "receiver",
            "operator",
            "nam",
            "names",
            "",
            "no such field",
        ];
        let source = "package p\nclass A { int f(a, b) { return g(a.b, \"x\"); } }\n\
                      fn h(x: T) -> U { let y = x.z(1); y }\ndef k(self, q=1):\n    q = w(q)\n";
        for _ in 0..2 {
            for &key in GRAMMAR_LANGUAGE_KEYS {
                let Some((_, language)) = grammar_for(key) else {
                    continue;
                };
                let mut parser = tree_sitter::Parser::new();
                parser.set_language(&language).unwrap();
                let tree = parser.parse(source, None).unwrap();
                let mut stack = vec![tree.root_node()];
                while let Some(node) = stack.pop() {
                    assert_eq!(NodeExt::kind(node), Node::kind(&node), "{key}");
                    assert_eq!(NodeExt::parent(node), Node::parent(&node), "{key}");
                    for &field in FIELDS {
                        assert_eq!(
                            NodeExt::child_by_field_name(node, field),
                            Node::child_by_field_name(&node, field),
                            "{key} {field:?} on {}",
                            Node::kind(&node)
                        );
                    }
                    stack.extend(node.children(&mut node.walk()));
                }
            }
        }
    }
}
