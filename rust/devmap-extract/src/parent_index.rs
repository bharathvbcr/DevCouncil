//! A bounded, extraction-scoped index of syntax-tree parents.
//!
//! tree-sitter reconstructs `Node::parent()` from the root. The extractor asks
//! for the same ancestors from many independent language rules, making this a
//! large cost even on ordinary source. A cursor supplies the same links in one
//! walk. Misses retain tree-sitter's answer and the existing deadline checks.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Instant;
use tree_sitter::{ffi, Node};

const MAX_LINKS: usize = 131_072;
const MAX_ACTIVE_TREES: usize = 8;
/// Misses against a lazy frame before materializing the full `ParentIndex` map.
///
/// Ordinary files answer almost all ancestor queries from the active cursor
/// walk stack and never allocate the map. Files with long sibling runs (e.g.
/// thousands of consecutive comments) or heavy post-walk parent climbs
/// materialize the bounded map once and stay linear.
const LAZY_MATERIALIZE_THRESHOLD: usize = 64;

struct Frame {
    owner: Rc<()>,
    tree: *const ffi::TSTree,
    root: Option<ffi::TSNode>,
    deadline: Instant,
    misses: usize,
    links: Option<HashMap<usize, Links>>,
}

/// Active cursor walk state: the current node, its previous sibling, and the
/// explicit ancestor and previous-sibling stacks from the tree root.
struct ActiveWalkFrame {
    owner: Rc<()>,
    tree: *const ffi::TSTree,
    current: ffi::TSNode,
    current_prev_sibling: Option<ffi::TSNode>,
    ancestors: Vec<ffi::TSNode>,
    prev_siblings: Vec<Option<ffi::TSNode>>,
}

/// One node's parent and previous sibling, as the cursor walk saw them.
///
/// `Node::prev_sibling()` is rebuilt from the parent the same way `parent()`
/// is from the root, and its cost grows with the sibling run it steps through:
/// walking back over 12,000 consecutive `//` lines to reach an item's
/// attributes took 2.4 s, and 6,000 lines 0.6 s. The walk already passes every
/// sibling in order, so it records the link for free.
#[derive(Clone, Copy)]
struct Links {
    parent: Option<ffi::TSNode>,
    prev_sibling: Option<ffi::TSNode>,
}

thread_local! {
    static FRAMES: RefCell<Vec<Frame>> = const { RefCell::new(Vec::new()) };
    static ACTIVE_WALKS: RefCell<Vec<ActiveWalkFrame>> = const { RefCell::new(Vec::new()) };
    #[cfg(test)]
    static LAZY_MATERIALIZATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_lazy_materializations() {
    LAZY_MATERIALIZATIONS.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn lazy_materializations() -> usize {
    LAZY_MATERIALIZATIONS.with(std::cell::Cell::get)
}

fn build_links(root: Node<'_>, deadline: Instant) -> HashMap<usize, Links> {
    let mut links = HashMap::with_capacity(root.descendant_count().min(MAX_LINKS));
    let mut ancestors = Vec::new();
    // The sibling the cursor left to reach the node it is on now.
    let mut prev_sibling = None;
    let mut cursor = root.walk();
    'walk: loop {
        if links.len() >= MAX_LINKS || (links.len() % 256 == 0 && Instant::now() >= deadline) {
            break;
        }
        let node = cursor.node();
        links.insert(
            node.id(),
            Links {
                parent: ancestors.last().copied(),
                prev_sibling,
            },
        );
        if cursor.goto_first_child() {
            ancestors.push(node.into_raw());
            prev_sibling = None;
            continue;
        }
        loop {
            let left = cursor.node();
            if cursor.goto_next_sibling() {
                prev_sibling = Some(left.into_raw());
                break;
            }
            if !cursor.goto_parent() {
                break 'walk;
            }
            ancestors.pop();
        }
    }
    links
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
        let links = build_links(root, deadline);
        FRAMES.with(|frames| {
            frames.borrow_mut().push(Frame {
                owner: guard.owner.clone(),
                tree: root.into_raw().tree,
                root: Some(root.into_raw()),
                deadline,
                misses: 0,
                links: Some(links),
            })
        });
        guard
    }

    fn new_lazy(root: Node<'tree>, deadline: Instant) -> Self {
        let guard = Self {
            _root: root,
            owner: Rc::new(()),
        };
        if FRAMES.with(|frames| frames.borrow().len() >= MAX_ACTIVE_TREES) {
            return guard;
        }
        FRAMES.with(|frames| {
            frames.borrow_mut().push(Frame {
                owner: guard.owner.clone(),
                tree: root.into_raw().tree,
                root: Some(root.into_raw()),
                deadline,
                misses: 0,
                links: None,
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

/// Scoped guard publishing an iterative `TreeCursor` walk's explicit ancestor
/// and previous-sibling stacks so `parent()`, `prev_sibling()`, and hot
/// ancestor checks read directly from the walk frame without hashing.
pub(crate) struct ActiveWalkGuard<'tree> {
    _root: Node<'tree>,
    owner: Rc<()>,
}

impl<'tree> ActiveWalkGuard<'tree> {
    pub(crate) fn new(root: Node<'tree>) -> Self {
        let owner = Rc::new(());
        let raw = root.into_raw();
        ACTIVE_WALKS.with(|walks| {
            walks.borrow_mut().push(ActiveWalkFrame {
                owner: owner.clone(),
                tree: raw.tree,
                current: raw,
                current_prev_sibling: None,
                ancestors: Vec::with_capacity(64),
                prev_siblings: Vec::with_capacity(64),
            });
        });
        Self { _root: root, owner }
    }

    /// Start a sub-walk rooted at `subroot`, inheriting the ancestor chain of
    /// `subroot` from an enclosing active walk (if any) so ancestor climbs
    /// past `subroot` still hit the walk stack without probing `ParentIndex`.
    pub(crate) fn new_seeded(subroot: Node<'tree>) -> Self {
        let owner = Rc::new(());
        let raw = subroot.into_raw();
        ACTIVE_WALKS.with(|walks| {
            let mut walks = walks.borrow_mut();
            let (ancestors, prev_siblings, current_prev_sibling) = walks
                .iter()
                .rev()
                .find(|frame| frame.tree == raw.tree)
                .and_then(|frame| {
                    if frame.current.id == raw.id {
                        Some((
                            frame.ancestors.clone(),
                            frame.prev_siblings.clone(),
                            frame.current_prev_sibling,
                        ))
                    } else {
                        frame
                            .ancestors
                            .iter()
                            .rposition(|a| a.id == raw.id)
                            .map(|idx| {
                                (
                                    frame.ancestors[..idx].to_vec(),
                                    frame.prev_siblings[..idx].to_vec(),
                                    frame.prev_siblings[idx],
                                )
                            })
                    }
                })
                .unwrap_or_else(|| (Vec::with_capacity(32), Vec::with_capacity(32), None));
            walks.push(ActiveWalkFrame {
                owner: owner.clone(),
                tree: raw.tree,
                current: raw,
                current_prev_sibling,
                ancestors,
                prev_siblings,
            });
        });
        Self {
            _root: subroot,
            owner,
        }
    }

    #[inline]
    pub(crate) fn set_current(&self, node: Node<'tree>, prev_sibling: Option<Node<'tree>>) {
        let raw = node.into_raw();
        let prev = prev_sibling.map(Node::into_raw);
        ACTIVE_WALKS.with(|walks| {
            if let Some(frame) = walks
                .borrow_mut()
                .iter_mut()
                .rev()
                .find(|frame| Rc::ptr_eq(&frame.owner, &self.owner))
            {
                frame.current = raw;
                frame.current_prev_sibling = prev;
            }
        });
    }

    #[inline]
    pub(crate) fn push_ancestor(&self, node: Node<'tree>, prev_sibling: Option<Node<'tree>>) {
        let raw = node.into_raw();
        let prev = prev_sibling.map(Node::into_raw);
        ACTIVE_WALKS.with(|walks| {
            if let Some(frame) = walks
                .borrow_mut()
                .iter_mut()
                .rev()
                .find(|frame| Rc::ptr_eq(&frame.owner, &self.owner))
            {
                frame.ancestors.push(raw);
                frame.prev_siblings.push(prev);
            }
        });
    }

    #[inline]
    pub(crate) fn pop_ancestor(&self) {
        ACTIVE_WALKS.with(|walks| {
            if let Some(frame) = walks
                .borrow_mut()
                .iter_mut()
                .rev()
                .find(|frame| Rc::ptr_eq(&frame.owner, &self.owner))
            {
                frame.ancestors.pop();
                frame.prev_siblings.pop();
            }
        });
    }
}

impl Drop for ActiveWalkGuard<'_> {
    fn drop(&mut self) {
        ACTIVE_WALKS.with(|walks| {
            walks
                .borrow_mut()
                .retain(|frame| !Rc::ptr_eq(&frame.owner, &self.owner));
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

/// Like [`with_index`], but skips building the full `ParentIndex` hash map up
/// front. Queries hit the active cursor walk's ancestor stack first, and the
/// bounded hash map is materialized lazily only if enough uncached queries miss
/// the walk stack.
pub(crate) fn with_lazy_index<R>(
    tree: &tree_sitter::Tree,
    deadline: Instant,
    work: impl FnOnce() -> R,
) -> R {
    let _guard = ParentIndex::new_lazy(tree.root_node(), deadline);
    work()
}

/// Run `f` with the slice of ancestors for `node` (from root to immediate
/// parent) directly from the active walk stack when `node` is the current node
/// or one of its ancestors. Returns `None` if `node` is not on an active walk.
pub(crate) fn with_active_ancestors<'tree, R>(
    node: Node<'tree>,
    f: impl FnOnce(&[ffi::TSNode]) -> R,
) -> Option<R> {
    let raw = node.into_raw();
    ACTIVE_WALKS.with(|walks| {
        let walks = walks.borrow();
        let frame = walks.iter().rev().find(|frame| frame.tree == raw.tree)?;
        if frame.current.id == raw.id {
            return Some(f(&frame.ancestors));
        }
        let idx = frame.ancestors.iter().rposition(|anc| anc.id == raw.id)?;
        Some(f(&frame.ancestors[..idx]))
    })
}

/// Convert a raw `TSNode` borrowed from the same tree as `witness` into a
/// `Node` sharing `witness`'s lifetime.
///
/// SAFETY: callers must only pass `raw` values produced from live cursor nodes
/// of the same immutable `TSTree` as `witness`.
#[inline]
pub(crate) unsafe fn node_from_same_tree<'tree>(
    witness: Node<'tree>,
    raw: ffi::TSNode,
) -> Node<'tree> {
    debug_assert_eq!(raw.tree, witness.into_raw().tree);
    debug_assert!(!raw.id.is_null());
    unsafe { Node::from_raw(raw) }
}

/// Outer None means uncached; inner None is the cached root's real parent.
pub(crate) fn parent(node: Node<'_>) -> Option<Option<Node<'_>>> {
    cached_link(node, |links| links.parent, |parent, _| parent)
}

/// Outer None means uncached; inner None means the node is its parent's first
/// child (or the root).
pub(crate) fn prev_sibling(node: Node<'_>) -> Option<Option<Node<'_>>> {
    cached_link(node, |links| links.prev_sibling, |_, prev| prev)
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

fn cached_link(
    node: Node<'_>,
    pick: impl Fn(&Links) -> Option<ffi::TSNode>,
    pick_active: impl Fn(Option<ffi::TSNode>, Option<ffi::TSNode>) -> Option<ffi::TSNode>,
) -> Option<Option<Node<'_>>> {
    let raw = node.into_raw();
    let tree = raw.tree;
    let active_hit = ACTIVE_WALKS.with(|walks| {
        let walks = walks.borrow();
        let frame = walks.iter().rev().find(|frame| frame.tree == tree)?;
        if frame.current.id == raw.id {
            let parent = frame.ancestors.last().copied();
            return Some(pick_active(parent, frame.current_prev_sibling));
        }
        let idx = frame.ancestors.iter().rposition(|anc| anc.id == raw.id)?;
        let parent = (idx > 0).then(|| frame.ancestors[idx - 1]);
        let prev = frame.prev_siblings[idx];
        Some(pick_active(parent, prev))
    });
    if let Some(hit) = active_hit {
        return Some(hit.map(|found| {
            // SAFETY: entries come only from live cursor Nodes of the same
            // immutable Tree whose guard is still live on this thread.
            unsafe { node_from_same_tree(node, found) }
        }));
    }
    FRAMES.with(|frames| {
        let mut frames = frames.borrow_mut();
        let frame = frames.iter_mut().rev().find(|frame| frame.tree == tree)?;
        if frame.links.is_none() {
            frame.misses += 1;
            if frame.misses < LAZY_MATERIALIZE_THRESHOLD {
                return None;
            }
            let root_raw = frame.root?;
            // SAFETY: `root_raw` belongs to `tree`, which is still borrowed by
            // the live `ParentIndex` guard on this thread.
            let root = unsafe { node_from_same_tree(node, root_raw) };
            #[cfg(test)]
            LAZY_MATERIALIZATIONS.with(|count| count.set(count.get() + 1));
            frame.links = Some(build_links(root, frame.deadline));
        }
        frame
            .links
            .as_ref()
            .and_then(|links| links.get(&node.id()))
            .map(|links| {
                pick(links).map(|found| {
                    // SAFETY: entries come only from live cursor Nodes. A guard
                    // borrows their immutable Tree and removes them before that
                    // borrow ends. The checked tree identity matches the input
                    // Node, so the returned Node may use the input's lifetime.
                    // No pointer cast, transmute, or fabricated TSNode is used.
                    unsafe { node_from_same_tree(node, found) }
                })
            })
    })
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
            let last = root.child(root.child_count().saturating_sub(1));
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
        let item = root.child(root.child_count() - 1).unwrap();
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
        FRAMES.with(|frames| {
            assert_eq!(
                frames
                    .borrow()
                    .last()
                    .unwrap()
                    .links
                    .as_ref()
                    .unwrap()
                    .len(),
                MAX_LINKS
            )
        });
        let last = root.child(root.child_count() - 1).unwrap();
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

    #[test]
    fn fused_extraction_skips_eager_parent_index_materialization() {
        let rust_src = r#"
const TOPIC: &str = "events.created";
const ALIAS: &str = TOPIC;

pub struct Service {
    name: String,
}

impl Service {
    pub fn run(&self, input: &str) -> String {
        let label = format!("{}:{}:{}", self.name, ALIAS, input);
        helper(&label)
    }
}

fn helper(s: &str) -> String {
    s.to_string()
}
"#;
        let ts_src = r#"
export class Greeter {
    greet(name: string): string {
        const msg = `hello ${name}`;
        return formatMessage(msg);
    }
}
function formatMessage(s: string): string {
    return s.trim();
}
"#;
        let py_src = r#"
DEFAULT_ROUTE = "/api/v1/health"

class Handler:
    def handle(self, req):
        url = DEFAULT_ROUTE
        return dispatch(url, req)

def dispatch(url, req):
    return (url, req)
"#;
        for (path, src) in [
            ("src/service.rs", rust_src),
            ("src/greeter.ts", ts_src),
            ("src/handler.py", py_src),
        ] {
            reset_lazy_materializations();
            let extraction = crate::extract_file(path, src);
            assert!(
                !extraction.symbols.is_empty(),
                "expected symbols for {path}"
            );
            assert_eq!(
                lazy_materializations(),
                0,
                "fused extraction of {path} should not eagerly materialize ParentIndex"
            );
        }
    }

    #[test]
    fn fused_raw_literals_matches_standalone_index_literals() {
        let source = r#"
const ENDPOINT: &str = "/v1/items";
const ALIAS: &str = ENDPOINT;

#[cfg(unix)]
pub fn platform() -> &'static str {
    ALIAS
}

#[cfg(windows)]
pub fn platform() -> &'static str {
    "windows-only-endpoint"
}
"#;
        let extraction = crate::extract_file("src/lit.rs", source);
        let tree = tree(source);
        let (standalone, _) = crate::literals::index_literals(
            tree.root_node(),
            source,
            "rust",
            &extraction.symbols,
            Instant::now() + Duration::from_secs(5),
        );
        assert_eq!(extraction.literals, standalone);
    }
}
