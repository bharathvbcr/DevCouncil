//! A bounded, extraction-scoped index of syntax-tree parents.
//!
//! tree-sitter reconstructs `Node::parent()` from the root. The extractor asks
//! for the same ancestors from many independent language rules, making this a
//! large cost even on ordinary source. A cursor supplies the same links in one
//! walk. Misses retain tree-sitter's answer and the existing deadline checks.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::rc::Rc;
use std::time::Instant;
use tree_sitter::{ffi, Node};

/// Nodes one index covers. A file's source is capped at 1 MiB, and real code
/// parses to a node for every two or three bytes, so this covers every file the
/// extractor admits except a file of bare punctuation.
const MAX_LINKS: usize = 1 << 19;
const MAX_ACTIVE_TREES: usize = 8;

/// Fast non-cryptographic hasher for tree-sitter `Node::id()` arena pointers
/// and `(usize, usize)` byte spans.
///
/// `Node::id()` is an aligned pointer whose low bits are zero and high bits
/// are shared within an arena. A 64-bit Fibonacci multiply plus high-to-low
/// xorshift mixes entropy into both the low bucket bits and the top 7 H2 tag
/// bits used by `hashbrown`'s SwissTable.
#[derive(Default)]
pub(crate) struct NodeIdHasher(u64);

impl Hasher for NodeIdHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        for &b in bytes {
            h = h.wrapping_mul(0x517cc1b727220a95).wrapping_add(b as u64);
        }
        self.0 = h;
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        let mut h = (self.0 ^ (i as u64)).wrapping_mul(0x517cc1b727220a95);
        h ^= h >> 32;
        self.0 = h;
    }
}

pub(crate) type NodeIdBuildHasher = BuildHasherDefault<NodeIdHasher>;

struct Frame {
    owner: Rc<()>,
    tree: *const ffi::TSTree,
    /// The walked nodes in pre-order.
    nodes: Vec<Links>,
    /// `Node::id()` to a position in `nodes`.
    positions: HashMap<usize, u32, NodeIdBuildHasher>,
    scopes: Option<ScopeMemo>,
}

/// [`Links`] position meaning "no such node".
const NONE: u32 = u32::MAX;

/// One node, with its parent and previous sibling as the cursor walk saw them.
///
/// `Node::prev_sibling()` is rebuilt from the parent the same way `parent()`
/// is from the root, and its cost grows with the sibling run it steps through:
/// walking back over 12,000 consecutive `//` lines to reach an item's
/// attributes took 2.4 s, and 6,000 lines 0.6 s. The walk already passes every
/// sibling in order, so it records the link for free.
///
/// The links are positions rather than nodes, and the tree pointer every node
/// of a frame shares is left out: 32 bytes a node, so indexing the largest
/// admissible file costs less than an eighth of it did when each link was a
/// whole `TSNode`.
#[derive(Clone, Copy)]
struct Links {
    context: [u32; 4],
    id: *const std::ffi::c_void,
    parent: u32,
    prev_sibling: u32,
}

/// What the climb from one ancestor answers for the callable holding it.
#[derive(Clone)]
pub(crate) struct Scope {
    /// The ancestor itself names the callable, rather than one further up.
    pub(crate) names_callable: bool,
    /// The qualified name of the innermost callable at or above the ancestor.
    pub(crate) qualified: Option<Rc<str>>,
}

/// [`Scope`] per ancestor, for one reading of the frame's tree. Held here so
/// that it is dropped with the tree its node ids come from.
struct ScopeMemo {
    source: *const str,
    file_symbol_name: String,
    scopes: HashMap<usize, Scope, NodeIdBuildHasher>,
}

thread_local! {
    static FRAMES: RefCell<Vec<Frame>> = const { RefCell::new(Vec::new()) };
}

/// The borrow pins the tree until its links are removed; Rc also prevents
/// moving the guard to another thread and retiring the wrong thread's cache.
struct ParentIndex<'tree> {
    _root: Node<'tree>,
    owner: Rc<()>,
}

impl<'tree> ParentIndex<'tree> {
    fn new(root: Node<'tree>, deadline: Instant) -> Self {
        let guard = Self {
            _root: root,
            owner: Rc::new(()),
        };
        if FRAMES.with(|frames| frames.borrow().len() >= MAX_ACTIVE_TREES) {
            return guard;
        }
        let expected = root.descendant_count().min(MAX_LINKS);
        let mut nodes: Vec<Links> = Vec::with_capacity(expected);
        let mut positions =
            HashMap::with_capacity_and_hasher(expected, NodeIdBuildHasher::default());
        let mut ancestors: Vec<u32> = Vec::new();
        // The sibling the cursor left to reach the node it is on now.
        let mut prev_sibling = NONE;
        let mut cursor = root.walk();
        'walk: loop {
            if nodes.len() >= MAX_LINKS
                || (nodes.len().is_multiple_of(256) && Instant::now() >= deadline)
            {
                break;
            }
            let raw = cursor.node().into_raw();
            let mut position = nodes.len() as u32;
            positions.insert(raw.id as usize, position);
            nodes.push(Links {
                context: raw.context,
                id: raw.id,
                parent: ancestors.last().copied().unwrap_or(NONE),
                prev_sibling,
            });
            if cursor.goto_first_child() {
                ancestors.push(position);
                prev_sibling = NONE;
                continue;
            }
            loop {
                if cursor.goto_next_sibling() {
                    prev_sibling = position;
                    break;
                }
                if !cursor.goto_parent() {
                    break 'walk;
                }
                // The cursor is on the node whose children just ran out.
                match ancestors.pop() {
                    Some(parent) => position = parent,
                    None => break 'walk,
                }
            }
        }
        FRAMES.with(|frames| {
            frames.borrow_mut().push(Frame {
                owner: guard.owner.clone(),
                tree: root.into_raw().tree,
                nodes,
                positions,
                scopes: None,
            })
        });
        guard
    }
}

impl Drop for ParentIndex<'_> {
    fn drop(&mut self) {
        // Remove by ownership, not stack position. Nested extraction, unwinding,
        // and even out-of-order guard drops cannot resurrect a retired tree.
        FRAMES.with(|frames| {
            frames
                .borrow_mut()
                .retain(|frame| !Rc::ptr_eq(&frame.owner, &self.owner))
        });
    }
}

/// The guard cannot escape this function (including through `mem::forget`).
/// This scoped API is what makes the borrowed raw-node cache safe to expose.
pub(crate) fn with_index<R>(
    tree: &tree_sitter::Tree,
    deadline: Instant,
    work: impl FnOnce() -> R,
) -> R {
    let _guard = ParentIndex::new(tree.root_node(), deadline);
    work()
}

/// Outer None means uncached; inner None is the cached root's real parent.
pub(crate) fn parent(node: Node<'_>) -> Option<Option<Node<'_>>> {
    cached_link(node, |links| links.parent)
}

/// Outer None means uncached; inner None means the node is its parent's first
/// child (or the root).
pub(crate) fn prev_sibling(node: Node<'_>) -> Option<Option<Node<'_>>> {
    cached_link(node, |links| links.prev_sibling)
}

/// `node.prev_sibling()`, answered from the index when the node is in it and
/// by tree-sitter when it is not. The same answer either way; only the cost
/// differs.
pub(crate) fn prev_sibling_of(node: Node<'_>) -> Option<Node<'_>> {
    prev_sibling(node).unwrap_or_else(|| node.prev_sibling())
}

/// `node.prev_named_sibling()`, stepping back through [`prev_sibling_of`].
pub(crate) fn prev_named_sibling_of(node: Node<'_>) -> Option<Node<'_>> {
    let mut sibling = prev_sibling_of(node);
    while let Some(candidate) = sibling {
        if candidate.is_named() {
            return Some(candidate);
        }
        sibling = prev_sibling_of(candidate);
    }
    None
}

fn cached_link(node: Node<'_>, pick: impl Fn(&Links) -> u32) -> Option<Option<Node<'_>>> {
    let tree = node.into_raw().tree;
    with_frame(tree, |frame| {
        let links = &frame.nodes[*frame.positions.get(&node.id())? as usize];
        // `NONE` is past every position, so it reads back as no node.
        let linked = frame.nodes.get(pick(links) as usize);
        Some(linked.map(|linked| {
            // SAFETY: entries come only from live cursor Nodes. A guard
            // borrows their immutable Tree and removes them before that
            // borrow ends. The checked tree identity matches the input
            // Node, so the returned Node may use the input's lifetime. The
            // fields are the ones that Node had: `tree` is the frame's own.
            debug_assert!(!linked.id.is_null());
            unsafe {
                Node::from_raw(ffi::TSNode {
                    context: linked.context,
                    id: linked.id,
                    tree,
                })
            }
        }))
    })
}

/// Run `read` on the innermost live frame of `tree`, if there is one.
fn with_frame<R>(
    tree: *const ffi::TSTree,
    read: impl FnOnce(&mut Frame) -> Option<R>,
) -> Option<R> {
    FRAMES.with(|frames| {
        let mut frames = frames.borrow_mut();
        let frame = frames.iter_mut().rev().find(|frame| frame.tree == tree)?;
        read(frame)
    })
}

/// The remembered [`Scope`] of `ancestor`, if this tree's frame holds one for
/// the same source text and file name.
pub(crate) fn scope(ancestor: Node<'_>, source: &str, file_symbol_name: &str) -> Option<Scope> {
    with_frame(ancestor.into_raw().tree, |frame| {
        let memo = frame.scopes.as_ref()?;
        if !memo.reads(source, file_symbol_name) {
            return None;
        }
        memo.scopes.get(&ancestor.id()).cloned()
    })
}

/// Remember `scope` for `ancestor` until its tree is dropped. The first reading
/// of a tree is the one kept: a caller asking under another file name (the
/// scope lookups that pass an empty one) is answered by climbing.
pub(crate) fn remember_scope(
    ancestor: Node<'_>,
    source: &str,
    file_symbol_name: &str,
    scope: Scope,
) {
    with_frame(ancestor.into_raw().tree, |frame| {
        let memo = frame.scopes.get_or_insert_with(|| ScopeMemo {
            source: std::ptr::from_ref(source),
            file_symbol_name: file_symbol_name.to_string(),
            scopes: HashMap::default(),
        });
        if memo.reads(source, file_symbol_name) {
            memo.scopes.insert(ancestor.id(), scope);
        }
        Some(())
    });
}

impl ScopeMemo {
    /// The source is compared by address and length: it is borrowed for as long
    /// as its tree is being read, so the address is its identity.
    fn reads(&self, source: &str, file_symbol_name: &str) -> bool {
        std::ptr::eq(self.source, source) && self.file_symbol_name == file_symbol_name
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn tree(source: &str) -> tree_sitter::Tree {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .unwrap();
        parser.parse(source, None).unwrap()
    }

    #[test]
    fn every_cached_parent_matches_the_native_tree_including_errors() {
        for source in [
            "fn f(a:i32) { let b = a; g(b); }",
            "fn ((((",
            "",
            "fn f() { ((())) }",
            "// comment\nstruct S { x: usize }\n",
        ] {
            let tree = tree(source);
            let root = tree.root_node();
            let guard = ParentIndex::new(root, Instant::now() + Duration::from_secs(5));
            let mut nodes = vec![root];
            while let Some(node) = nodes.pop() {
                let cached = parent(node).expect("small tree is fully cached");
                assert_eq!(cached, node.parent());
                assert_eq!(
                    cached.map(|p| p.byte_range()),
                    node.parent().map(|p| p.byte_range())
                );
                nodes.extend(node.children(&mut node.walk()));
            }
            drop(guard);
            assert!(parent(root).is_none());
        }
    }

    #[test]
    fn every_cached_previous_sibling_matches_the_native_tree_including_errors() {
        for source in [
            "fn f(a:i32) { let b = a; g(b); }",
            "fn ((((",
            "",
            "fn f() { ((())) }",
            "// comment\nstruct S { x: usize }\n",
            "// a\n// b\n/* c */\n#[inline]\n// d\n#[cfg(test)]\npub fn f() {}\nfn g() {}\n",
            "impl S {\n    /// doc\n    #[must_use]\n    fn a(&self) {}\n    fn b(&self) {}\n}\n",
            "fn f() { let x = [1, 2, /* c */ 3]; x.iter().map(|y| y + 1); }",
            "#[derive(Debug)] struct A; #[ unclosed fn h(",
        ] {
            let tree = tree(source);
            let root = tree.root_node();
            let guard = ParentIndex::new(root, Instant::now() + Duration::from_secs(5));
            let mut nodes = vec![root];
            let mut checked = 0;
            while let Some(node) = nodes.pop() {
                let cached = prev_sibling(node).expect("small tree is fully cached");
                assert_eq!(
                    cached,
                    node.prev_sibling(),
                    "{source:?} at {:?}",
                    node.byte_range()
                );
                assert_eq!(prev_sibling_of(node), node.prev_sibling());
                assert_eq!(prev_named_sibling_of(node), node.prev_named_sibling());
                checked += 1;
                nodes.extend(node.children(&mut node.walk()));
            }
            assert_eq!(checked, root.descendant_count());
            drop(guard);
            assert!(prev_sibling(root).is_none());
            // Uncached: the same answer from tree-sitter.
            let last = root.child(root.child_count().saturating_sub(1) as u32);
            if let Some(last) = last {
                assert_eq!(prev_sibling_of(last), last.prev_sibling());
            }
        }
    }

    /// The link is recorded by the walk, so stepping back over a long run of
    /// comments is one lookup per step. Counted as lookups that missed the
    /// index (the slow path), not timed.
    #[test]
    fn a_long_comment_run_is_walked_back_from_the_index() {
        let comments: String = (0..12_000).map(|n| format!("// line {n}\n")).collect();
        let source = format!("{comments}#[inline]\npub fn f() {{}}\n");
        let tree = tree(&source);
        let root = tree.root_node();
        let guard = ParentIndex::new(root, Instant::now() + Duration::from_secs(60));
        let item = root.child((root.child_count() - 1) as u32).unwrap();
        assert_eq!(item.kind(), "function_item");
        let mut steps = 0;
        let mut sibling = Some(item);
        while let Some(node) = sibling {
            assert!(
                prev_sibling(node).is_some(),
                "step {steps} missed the index"
            );
            sibling = prev_sibling_of(node);
            steps += 1;
        }
        // The item, its attribute, and every comment line.
        assert_eq!(steps, 12_002);
        drop(guard);
    }

    #[test]
    fn tree_identity_nesting_unwind_and_out_of_order_retirement_are_isolated() {
        let first = tree("fn a() {}");
        let second = tree("fn b() { c(); }");
        let first_guard =
            ParentIndex::new(first.root_node(), Instant::now() + Duration::from_secs(5));
        assert!(parent(second.root_node()).is_none());
        let second_guard =
            ParentIndex::new(second.root_node(), Instant::now() + Duration::from_secs(5));
        drop(first_guard);
        assert!(parent(first.root_node()).is_none());
        assert_eq!(parent(second.root_node()), Some(None));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _nested =
                ParentIndex::new(first.root_node(), Instant::now() + Duration::from_secs(5));
            panic!("retire on unwind");
        }));
        assert!(result.is_err());
        assert!(parent(first.root_node()).is_none());
        assert_eq!(parent(second.root_node()), Some(None));
        drop(second_guard);
        assert!(parent(second.root_node()).is_none());
    }

    #[test]
    fn expired_index_build_is_a_cache_miss_and_never_an_invented_root() {
        let tree = tree("fn a() { b(); }");
        let _guard = ParentIndex::new(tree.root_node(), Instant::now());
        assert!(parent(tree.root_node().child(0).unwrap()).is_none());
    }

    #[test]
    fn capacity_and_nested_depth_are_bounded_with_native_fallback() {
        let tree = tree(&";".repeat(MAX_LINKS + 128));
        let root = tree.root_node();
        let guard = ParentIndex::new(root, Instant::now() + Duration::from_secs(5));
        FRAMES.with(|frames| assert_eq!(frames.borrow().last().unwrap().nodes.len(), MAX_LINKS));
        let last = root.child((root.child_count() - 1) as u32).unwrap();
        assert!(
            parent(last).is_none(),
            "the capped tail is an explicit cache miss"
        );
        assert_eq!(
            super::super::treesitter::bounded_parent(last),
            last.parent()
        );
        let mut guards = vec![guard];
        for _ in 0..MAX_ACTIVE_TREES + 4 {
            guards.push(ParentIndex::new(root, Instant::now()));
        }
        FRAMES.with(|frames| assert_eq!(frames.borrow().len(), MAX_ACTIVE_TREES));
        drop(guards);
        assert!(parent(root).is_none());
    }

    #[test]
    fn concurrent_scopes_and_tree_allocator_reuse_cannot_share_parents() {
        std::thread::scope(|threads| {
            for lane in 0..8 {
                threads.spawn(move || {
                    for round in 0..64 {
                        let source = format!("fn f{lane}_{round}() {{ other(); }}");
                        let tree = tree(&source);
                        let root = tree.root_node();
                        with_index(&tree, Instant::now() + Duration::from_secs(5), || {
                            let node = root.child(0).unwrap();
                            assert_eq!(parent(node), Some(node.parent()));
                        });
                        assert!(parent(root).is_none());
                    }
                });
            }
        });
    }
}
