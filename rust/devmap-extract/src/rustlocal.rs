//! The type of a Rust local, read off its own binder when the function's text
//! states it.
//!
//! ```rust,ignore
//! fn skippable(shared: &Mutex<Collected>, rel: &str) -> bool {
//!     match shared.lock() {
//!         Ok(guard) => guard.can_skip(rel),
//!         Err(poisoned) => poisoned.into_inner().can_skip(rel),
//!     }
//! }
//! ```
//!
//! `guard` is a `MutexGuard<Collected>`, which derefs to `Collected`, so
//! `guard.can_skip` is `Collected::can_skip`. Nothing in the extraction said
//! so: the receiver-typing facts are keyed by `(scope, name)` and fed by Type
//! references carrying `assigned_to`, which can neither see a match arm nor
//! carry a generic (`Vec<Collected>` reaches them as `Vec`). The method was
//! reported dead with its caller in plain view.
//!
//! This pass answers from the **binder** — the nearest pattern that introduces
//! the name above its use — and the binder's own type node. It states only
//! what the language does:
//!
//! * a parameter or `let` with a written type has that type;
//! * `x.lock()` on a `Mutex<T>` (and `x.read()` / `x.write()` on an
//!   `RwLock<T>`), unwrapped by `?`, `.unwrap()`, `.expect(..)` or an `Ok(g)`
//!   pattern, is a guard that derefs to `T`;
//! * the loop variable of `for x in xs` — through `&xs`, `&mut xs`,
//!   `.iter()`, `.iter_mut()` or `.into_iter()` — over a `Vec<T>`,
//!   `VecDeque<T>`, `HashSet<T>`, `BTreeSet<T>`, `[T; N]` or `[T]` is a `T`.
//!
//! `Arc`, `Rc` and `Box` are seen through on the way, because they are
//! `Deref` (see [`crate::deref`]). `Mutex` itself is not: a `Mutex<T>` has no
//! `T` methods until it is locked, and a `Result` has none until it is
//! unwrapped, so a lock that is never unwrapped types nothing. Anything else —
//! a closure parameter, a destructuring pattern, an untyped `let` whose value
//! is not one of these shapes — answers `None`, which leaves the existing facts
//! to answer exactly as before.

use crate::treesitter::{bounded_parent, get_node_text, rust_type_name};
use std::collections::HashMap;
use tree_sitter::Node;

/// How many ancestors a binder search climbs, and how deep a type is peeled.
///
/// Both walks are over one function's syntax, so the bound is never reached by
/// real code; it is here so an adversarial nesting cannot become unbounded
/// work. Past it the local is simply untyped.
const MAX_CLIMB: usize = 256;
const MAX_PEEL: usize = 16;
const MAX_PATTERN_NODES: usize = 1024;
/// How many hops a type may follow through other locals: `guard` is typed by
/// `shared`, which is typed by its parameter. Two is what the shapes above
/// need; more would be inference this pass does not claim.
const MAX_HOPS: usize = 2;

/// One block's `let`s: binding name → `(let start byte, binder)` in source
/// order. `None` is a `let` that binds the name in a shape this pass does not
/// read: it still shadows.
type BlockLets<'tree> = HashMap<String, Vec<(usize, Option<Binder<'tree>>)>>;

/// One file's binder index.
///
/// Asked once per use site, and a file can hold thousands of sites in one
/// block, so a block's `let`s are read **once** — on the first question that
/// reaches the block — and answered from the index after that. Scanning the
/// block per site is quadratic, and on a 4,000-call function it spent the
/// whole extraction deadline.
pub(crate) struct Binders<'tree, 'src> {
    source: &'src str,
    /// Block id → that block's `let`s; see [`BlockLets`].
    blocks: HashMap<usize, BlockLets<'tree>>,
}

impl<'tree, 'src> Binders<'tree, 'src> {
    pub(crate) fn new(source: &'src str) -> Self {
        Self {
            source,
            blocks: HashMap::new(),
        }
    }

    /// The nominal type `name` has at `use_node`, when its binder states it.
    /// `scope` is the callable the binding belongs to; the search never climbs
    /// past it.
    ///
    /// Reduced by [`rust_type_name`], the same reduction a parameter's
    /// written type gets, so `&'a Store` answers `Store` here exactly as it
    /// does from the `(scope, name)` facts — the raw text would carry the
    /// lifetime and stop resolving.
    pub(crate) fn binder_type(
        &mut self,
        use_node: Node<'tree>,
        name: &str,
        scope: Node<'tree>,
    ) -> Option<String> {
        type_of_local(self, use_node, name, scope, 0).and_then(|ty| {
            rust_type_name(ty, self.source, 0).or_else(|| {
                // A `vec![Hidden]` element is written as a value expression,
                // and a capitalised identifier there names the type.
                (ty.kind() == "identifier").then(|| get_node_text(ty, self.source))
            })
        })
    }

    /// What the binder says about `name` that only the whole corpus can turn
    /// into a type, as an initializer shape the resolver reads:
    ///
    /// * `T::f()` / `T::f()?` — the value of an associated-function call, and
    ///   whether a `?`, `.unwrap()` or `.expect(..)` unwrapped it. The
    ///   resolver types the binding `T` when `f`'s declared return type says
    ///   so; `T::new()` keeps its old reading when no `new` is indexed.
    /// * `|f|k|p` — parameter `p` of a closure passed as argument `k` of a
    ///   call to the bare function `f`, typed by `f`'s declared closure type.
    ///
    /// Neither shape can collide with the shapes the `(scope, name)` facts
    /// write — `T::new`, `T{..}`, `recv.method`, a bare name.
    pub(crate) fn binder_hint(
        &mut self,
        use_node: Node<'tree>,
        name: &str,
        scope: Node<'tree>,
    ) -> Option<String> {
        self.hint_at(use_node, name, scope, 0)
    }

    /// [`Self::binder_hint`], `hops` clones deep. A local bound to a clone of
    /// another local (`let b = a.clone()`) has that local's type, so it takes
    /// that local's hint (`self.rt.clone()`, `FeedbackState::new()`): the
    /// resolver could not follow `a.clone()` itself, because it no longer
    /// knows which `a` was meant. A value wrapper's own call stays `a.clone()`:
    /// `Arc::new(open())` reads as `Arc::new()`, which has lost the type
    /// `open` returns, while the resolver can still type `a` itself.
    fn hint_at(
        &mut self,
        use_node: Node<'tree>,
        name: &str,
        scope: Node<'tree>,
        hops: usize,
    ) -> Option<String> {
        if !is_plain_ident(name) || hops > MAX_CLONE_HOPS {
            return None;
        }
        let source = self.source;
        match binder_of(self, use_node, name, scope)? {
            Binder::Value(value) => self.value_hint(value, scope, hops),
            Binder::ClosureParam(closure, index) => closure_argument_hint(closure, index, source),
            Binder::EnumVariant(pat) => enum_variant_hint(pat, source),
            Binder::StructField(val, field_node) => {
                let field = get_node_text(field_node, source);
                let base = self.resolve_path_chain(val, scope, hops + 1)?;
                Some(format!("{base}.{field}{}", crate::model::RUST_CLONE_OF))
            }
            Binder::TupleElem(scrutinee, idx, elem_unwrapped) => {
                self.tuple_elem_hint(scrutinee, idx, elem_unwrapped, scope, hops + 1)
            }
            Binder::OkPattern(scrutinee, _) => self
                .elem_expr_hint(scrutinee, scope, hops + 1)
                .map(|path| format!("{path}()")),
            Binder::Typed(_) | Binder::Loop(_) => None,
        }
    }

    fn value_hint(
        &mut self,
        value: Node<'tree>,
        scope: Node<'tree>,
        hops: usize,
    ) -> Option<String> {
        let source = self.source;
        let (inner, unwrapped) = strip_unwrap(value, source);
        match inner.kind() {
            "block" => {
                let tail = block_tail_expr(inner)?;
                return self.value_hint(tail, scope, hops);
            }
            "if_expression" => {
                return self.if_expr_hint(inner, scope, hops);
            }
            "match_expression" => {
                return self.match_expr_hint(inner, scope, hops);
            }
            _ => {}
        }
        if let Some(hint) = wrapped_value_hint(inner, source) {
            return Some(hint);
        }
        // Before `associated_call_hint`, which would read
        // `Arc::clone(&x)` as the value of a function `Arc::clone`.
        if let Some(hint) = (!unwrapped).then(|| clone_of_hint(inner, source)).flatten() {
            let forwarded = cloned_local(inner, source)
                .and_then(|(node, local)| self.hint_at(node, &local, scope, hops + 1))
                .filter(|shape| !names_a_value_wrapper(shape));
            return Some(forwarded.unwrap_or(hint));
        }
        associated_call_hint(inner, unwrapped, source)
            .or_else(|| weak_upgrade_hint(inner, unwrapped, source))
            .or_else(|| method_call_hint(inner, unwrapped, source))
    }

    fn if_expr_hint(
        &mut self,
        if_expr: Node<'tree>,
        scope: Node<'tree>,
        hops: usize,
    ) -> Option<String> {
        let consequence = if_expr.child_by_field_name("consequence")?;
        let alternative = if_expr.child_by_field_name("alternative")?;
        let alt_body = alternative.named_child(0)?;
        let h1 = self.value_hint(consequence, scope, hops)?;
        let h2 = self.value_hint(alt_body, scope, hops)?;
        if h1 == h2 {
            return Some(h1);
        }
        // If both branches construct the same nominal type via different
        // constructors (e.g. `T::with_id(..)` vs `T::new(..)`), both yield `T`.
        let t1 = hint_nominal_type(&h1)?;
        let t2 = hint_nominal_type(&h2)?;
        (t1 == t2).then(|| format!("{t1}{{..}}"))
    }

    fn match_expr_hint(
        &mut self,
        match_expr: Node<'tree>,
        scope: Node<'tree>,
        hops: usize,
    ) -> Option<String> {
        let body = match_expr.child_by_field_name("body")?;
        let mut cursor = body.walk();
        let mut agreed: Option<String> = None;
        for arm in body.named_children(&mut cursor) {
            if arm.kind() != "match_arm" {
                continue;
            }
            let value = arm.child_by_field_name("value")?;
            if is_diverging_expr(value, self.source) {
                continue;
            }
            let h = self.value_hint(value, scope, hops)?;
            match &agreed {
                None => agreed = Some(h),
                Some(prev) if prev == &h => {}
                Some(prev) => {
                    let t1 = hint_nominal_type(prev)?;
                    let t2 = hint_nominal_type(&h)?;
                    if t1 != t2 {
                        return None;
                    }
                    agreed = Some(format!("{t1}{{..}}"));
                }
            }
        }
        agreed
    }

    /// Resolve an expression like `windows.0.borrow()` or `window.webviews`
    /// into a dotted path chain, expanding destructured struct fields, guard
    /// locals, and collection element bindings.
    fn resolve_path_chain(
        &mut self,
        mut expr: Node<'tree>,
        scope: Node<'tree>,
        hops: usize,
    ) -> Option<String> {
        if hops > MAX_PEEL {
            return None;
        }
        let source = self.source;
        for _ in 0..MAX_PEEL {
            match expr.kind() {
                "parenthesized_expression" | "reference_expression" | "try_expression" => {
                    expr = expr
                        .child_by_field_name("value")
                        .or_else(|| expr.named_child(0))?;
                }
                "call_expression" => {
                    let (recv, method, _) = method_call(expr, source)?;
                    if matches!(
                        method.as_str(),
                        "borrow"
                            | "borrow_mut"
                            | "lock"
                            | "read"
                            | "write"
                            | "unwrap"
                            | "expect"
                            | "as_ref"
                            | "as_mut"
                            | "as_deref"
                            | "as_deref_mut"
                            | "clone"
                            | "cloned"
                            | "copied"
                    ) {
                        expr = recv;
                    } else {
                        return None;
                    }
                }
                _ => break,
            }
        }
        match expr.kind() {
            "identifier" => {
                let name = get_node_text(expr, source);
                if !is_plain_ident(&name) {
                    return None;
                }
                match binder_of(self, expr, &name, scope) {
                    Some(Binder::StructField(val, field_node)) => {
                        let field = get_node_text(field_node, source);
                        let base = self.resolve_path_chain(val, scope, hops + 1)?;
                        Some(format!("{base}.{field}"))
                    }
                    Some(Binder::Value(val)) => {
                        self.resolve_path_chain(val, scope, hops + 1).or(Some(name))
                    }
                    Some(Binder::OkPattern(scrutinee, _)) => self
                        .elem_expr_hint(scrutinee, scope, hops + 1)
                        .or(Some(name)),
                    _ => Some(name),
                }
            }
            "self" => Some("self".to_string()),
            "field_expression" => {
                let value = expr.child_by_field_name("value")?;
                let field = get_node_text(expr.child_by_field_name("field")?, source);
                if !is_plain_ident(&field) && !field.chars().all(|c| c.is_ascii_digit()) {
                    return None;
                }
                let base = self.resolve_path_chain(value, scope, hops + 1)?;
                Some(format!("{base}.{field}"))
            }
            _ => None,
        }
    }

    /// Turn a collection lookup expression (`map.get(&k)`, `vec.iter().find(...)`,
    /// `windows.0.borrow().get(&id)`) into `{chain}.<elem>`.
    fn elem_expr_hint(
        &mut self,
        mut expr: Node<'tree>,
        scope: Node<'tree>,
        hops: usize,
    ) -> Option<String> {
        if hops > MAX_PEEL {
            return None;
        }
        let source = self.source;
        for _ in 0..MAX_PEEL {
            match expr.kind() {
                "parenthesized_expression" | "reference_expression" | "try_expression" => {
                    expr = expr
                        .child_by_field_name("value")
                        .or_else(|| expr.named_child(0))?;
                }
                "call_expression" => {
                    let (recv, method, _) = method_call(expr, source)?;
                    if matches!(
                        method.as_str(),
                        "cloned" | "copied" | "clone" | "unwrap" | "expect" | "as_ref" | "as_mut"
                    ) {
                        expr = recv;
                    } else {
                        break;
                    }
                }
                _ => break,
            }
        }
        let (recv, method, _) = method_call(expr, source)?;
        match method.as_str() {
            "get" | "get_mut" | "remove" | "first" | "first_mut" | "last" | "last_mut" | "pop" => {
                let base = self.resolve_path_chain(recv, scope, hops + 1)?;
                Some(format!("{base}{}", crate::model::RUST_ELEM_SLOT))
            }
            "find" | "next" => {
                let (iter_recv, iter_method, _) = method_call(recv, source)?;
                if matches!(
                    iter_method.as_str(),
                    "iter" | "iter_mut" | "into_iter" | "values" | "values_mut"
                ) {
                    let base = self.resolve_path_chain(iter_recv, scope, hops + 1)?;
                    Some(format!("{base}{}", crate::model::RUST_ELEM_SLOT))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Resolve an element destructured from a tuple pattern, e.g.
    /// `let w = map.get(&id).map(|w| (w.inner.clone(), w.webviews.iter().find(...).cloned()));`
    /// `if let Some((Some(window), Some(webview))) = w { ... }`.
    fn tuple_elem_hint(
        &mut self,
        mut scrutinee: Node<'tree>,
        idx: usize,
        elem_unwrapped: bool,
        scope: Node<'tree>,
        hops: usize,
    ) -> Option<String> {
        if hops > MAX_PEEL {
            return None;
        }
        let source = self.source;
        if scrutinee.kind() == "identifier" {
            let local = get_node_text(scrutinee, source);
            if let Some(Binder::Value(val)) = binder_of(self, scrutinee, &local, scope) {
                scrutinee = val;
            }
        }
        // `recv.map(|p| ... (e0, e1, ...))`
        if let Some((recv, method, args)) = method_call(scrutinee, source) {
            if method == "map" {
                let mut acursor = args.walk();
                let closure = args
                    .named_children(&mut acursor)
                    .find(|ch| ch.kind() == "closure_expression")?;
                let params = closure.child_by_field_name("parameters")?;
                let mut pcursor = params.walk();
                let param_node = params
                    .named_children(&mut pcursor)
                    .find(|ch| !ch.kind().ends_with("comment"))?;
                let param_name = get_node_text(param_node, source);
                if !is_plain_ident(&param_name) {
                    return None;
                }
                let mut body = closure.child_by_field_name("body")?;
                if body.kind() == "block" {
                    body = block_tail_expr(body)?;
                }
                if body.kind() != "tuple_expression" {
                    return None;
                }
                let mut tcursor = body.walk();
                let elem_expr = body
                    .named_children(&mut tcursor)
                    .filter(|ch| !ch.kind().ends_with("comment"))
                    .nth(idx)?;
                let elem_prefix = self.elem_expr_hint(recv, scope, hops + 1)?;
                return mapped_tuple_element_hint(
                    elem_expr,
                    &param_name,
                    &elem_prefix,
                    elem_unwrapped,
                    source,
                );
            }
        }
        // Direct tuple expression `(e0, e1, ...)`.
        if scrutinee.kind() == "tuple_expression" {
            let mut tcursor = scrutinee.walk();
            let elem_expr = scrutinee
                .named_children(&mut tcursor)
                .filter(|ch| !ch.kind().ends_with("comment"))
                .nth(idx)?;
            return self.value_hint(elem_expr, scope, hops + 1);
        }
        None
    }

    /// The deref-transparent wrappers (`Arc`, `Rc`, `Box`) `name` holds its
    /// value through, as its binder states it: a written type (a parameter's
    /// `&Arc<T>`, a `let x: Rc<T>`, a `Box<Arc<T>>`), a value built by the
    /// wrappers (`Arc::new(..)`, `Rc::clone(&x)`, `Box::new(Arc::new(..))`),
    /// or a clone of another local (that local's wrappers). See
    /// `LocalBinding::held_by`.
    pub(crate) fn binder_wrapper(
        &mut self,
        use_node: Node<'tree>,
        name: &str,
        scope: Node<'tree>,
    ) -> Option<String> {
        self.wrapper_at(use_node, name, scope, 0)
    }

    /// [`Self::binder_wrapper`], `hops` clones deep: a clone of a local is
    /// held through what that local is held through.
    fn wrapper_at(
        &mut self,
        use_node: Node<'tree>,
        name: &str,
        scope: Node<'tree>,
        hops: usize,
    ) -> Option<String> {
        if !is_plain_ident(name) || hops > MAX_CLONE_HOPS {
            return None;
        }
        let source = self.source;
        match binder_of(self, use_node, name, scope)? {
            Binder::Typed(ty) => crate::treesitter::rust_holding_wrapper(ty, source),
            Binder::Value(value) => {
                let (inner, unwrapped) = strip_unwrap(value, source);
                // An unwrapped value is no wrapper this pass can name: an
                // `x.upgrade()?` is an `Arc`/`Rc` only when `x` is a `Weak`,
                // which the resolver confirms from the initializer shape.
                if unwrapped {
                    return None;
                }
                constructed_wrapper(inner, source).or_else(|| {
                    // `let rt = rt.clone()` too: the binder search for the
                    // cloned `rt` starts before this `let`, so it finds the
                    // binding being shadowed.
                    let (node, local) = cloned_local(inner, source)?;
                    self.wrapper_at(node, &local, scope, hops + 1)
                })
            }
            _ => None,
        }
    }

    /// The last `let` in `block` before `child` that binds `name`.
    ///
    /// `Some(None)` is a `let` that binds the name in a shape this pass does
    /// not read — it shadows, so the search ends there.
    fn preceding_let(
        &mut self,
        block: Node<'tree>,
        child: Node<'tree>,
        name: &str,
    ) -> Option<Option<Binder<'tree>>> {
        let source = self.source;
        let lets = self
            .blocks
            .entry(block.id())
            .or_insert_with(|| index_block(block, source));
        // The latest preceding `let` that binds this name, or that is too large
        // to read and so may bind anything (filed under the empty name).
        let latest = |key: &str| {
            let declared = lets.get(key)?;
            let before = declared.partition_point(|(start, _)| *start < child.start_byte());
            before.checked_sub(1).map(|last| declared[last])
        };
        match (latest(name), latest("")) {
            (Some(named), Some(opaque)) if opaque.0 > named.0 => Some(None),
            (Some(named), _) => Some(named.1),
            (None, Some(_)) => Some(None),
            (None, None) => None,
        }
    }
}

/// The value wrappers [`wrapped_value_hint`] peels.
const VALUE_WRAPPERS: &[&str] = &["Rc", "Arc", "Box", "RefCell", "Cell", "Mutex", "RwLock"];

/// Whether `shape` is a value wrapper's own associated call (`Arc::new()`,
/// `std::sync::Arc::new()`): the wrapper's type, with the type of what it
/// wraps lost.
fn names_a_value_wrapper(shape: &str) -> bool {
    shape.rsplit_once("::").is_some_and(|(owner, _)| {
        VALUE_WRAPPERS.contains(&owner.rsplit("::").next().unwrap_or(owner))
    })
}

/// The initializer shape of the value a smart pointer or cell wraps:
/// `Rc::new(RefCell::new(Bag { .. }))` is a `Bag` for every method call that
/// reaches it through `borrow_mut()`, and `Arc::new(Mutex::new(Bag::new()))`
/// is whatever `Bag::new()` is. Read through `Rc`, `Arc`, `Box`, `RefCell`,
/// `Cell`, `Mutex` and `RwLock` constructors with one argument, down to a
/// struct literal or an associated-function call.
///
/// Only the *type* survives. The resolver reads `rc.borrow_mut` / `m.lock.unwrap`
/// as the wrapped value (see `rust_wrapper_chain_root`), and a call on the
/// wrapper itself that is not valid Rust cannot reach it.
fn wrapped_value_hint(call: Node, source: &str) -> Option<String> {
    let mut value = call;
    let mut wrapped = false;
    for _ in 0..MAX_PEEL {
        if value.kind() == "struct_expression" {
            if !wrapped {
                return None;
            }
            let name = rust_type_name(value.child_by_field_name("name")?, source, 0)?;
            return is_plain_ident(&name).then(|| format!("{name}{{..}}"));
        }
        if value.kind() != "call_expression" {
            return None;
        }
        let function = value.child_by_field_name("function")?;
        if function.kind() != "scoped_identifier" {
            return None;
        }
        let owner = get_node_text(function.child_by_field_name("path")?, source);
        let owner = owner.rsplit("::").next()?.trim();
        let method = get_node_text(function.child_by_field_name("name")?, source);
        if !VALUE_WRAPPERS.contains(&owner) || method != "new" {
            // The innermost expression: an associated-function call is read as
            // it always was, and anything else answers nothing.
            return wrapped
                .then(|| associated_call_hint(value, false, source))
                .flatten();
        }
        let arguments = value.child_by_field_name("arguments")?;
        if arguments.named_child_count() != 1 {
            return None;
        }
        value = arguments.named_child(0)?;
        wrapped = true;
    }
    None
}

/// `T::f()` / `T::f()?` for a call written `path::T::f(..)`, and `f()` /
/// `m::f()` (each optionally under `?`) for a free function's value.
fn associated_call_hint(call: Node, unwrapped: bool, source: &str) -> Option<String> {
    if call.kind() != "call_expression" {
        return None;
    }
    let function = call.child_by_field_name("function")?;
    let suffix = if unwrapped { "?" } else { "" };
    // `f()?` — a free function in scope. The resolver decides whether the name
    // is one: a local closure of that name is a binding, not this function.
    if function.kind() == "identifier" {
        let name = get_node_text(function, source);
        return is_plain_ident(&name).then(|| format!("{name}(){suffix}"));
    }
    if function.kind() != "scoped_identifier" {
        return None;
    }
    let path_node = function.child_by_field_name("path")?;
    let method = get_node_text(function.child_by_field_name("name")?, source);
    if !is_plain_ident(&method) {
        return None;
    }
    if let Some(type_name) = rust_path_type_name(path_node, source) {
        if type_name.starts_with(|c: char| c.is_ascii_uppercase()) && is_plain_ident(&type_name) {
            return Some(format!("{type_name}::{method}(){suffix}"));
        }
    }
    let path = get_node_text(path_node, source);
    path.split("::")
        .all(is_plain_ident)
        .then(|| format!("{path}::{method}(){suffix}"))
}

/// Extract the bare type name from a `scoped_identifier` path node, peeling
/// any turbofish `generic_type` (`TrayIconBuilder::<R>` → `TrayIconBuilder`).
fn rust_path_type_name(path_node: Node, source: &str) -> Option<String> {
    let target = if path_node.kind() == "generic_type" {
        path_node.child_by_field_name("type")?
    } else {
        path_node
    };
    let text = get_node_text(target, source);
    let tail = text.rsplit("::").next()?.trim();
    let tail = tail.split('<').next()?.trim();
    (!tail.is_empty()).then(|| tail.to_string())
}

/// `{chain}.{method}()` / `{chain}.{method}()?` for a method-call or
/// builder-chain initializer (`self.manager()`, `webview.resources_table()`,
/// `app.get_webview_window(id)?`, `Self::default().focused(true)`).
fn method_call_hint(call: Node, unwrapped: bool, source: &str) -> Option<String> {
    if call.kind() != "call_expression" {
        return None;
    }
    let function = call.child_by_field_name("function")?;
    if !matches!(function.kind(), "field_expression" | "generic_function") {
        return None;
    }
    let mut segments: Vec<String> = Vec::new();
    let mut current = call;
    for _ in 0..24 {
        while matches!(
            current.kind(),
            "parenthesized_expression" | "reference_expression" | "try_expression"
        ) {
            let inner = current
                .child_by_field_name("value")
                .or_else(|| current.named_child(0))?;
            current = inner;
        }
        match current.kind() {
            "call_expression" => {
                let mut func = current.child_by_field_name("function")?;
                if func.kind() == "generic_function" {
                    // Turbofish on typed accessors like `app.state::<T>()` or
                    // `resources_table().take::<TrayIcon<R>>(rid).ok()?`: when
                    // at the outermost call, the turbofish type argument names
                    // the returned value's type directly.
                    if segments.is_empty() {
                        if let Some(inner_fn) = func.child_by_field_name("function") {
                            let mname = if inner_fn.kind() == "field_expression" {
                                inner_fn
                                    .child_by_field_name("field")
                                    .map(|f| get_node_text(f, source))
                            } else {
                                None
                            };
                            if matches!(
                                mname.as_deref(),
                                Some(
                                    "take"
                                        | "get"
                                        | "get_mut"
                                        | "try_get"
                                        | "state"
                                        | "try_state"
                                        | "downcast"
                                        | "downcast_ref"
                                        | "downcast_mut"
                                        | "parse"
                                )
                            ) {
                                if let Some(targs) = func.child_by_field_name("type_arguments") {
                                    let mut c = targs.walk();
                                    let first_ty = targs
                                        .named_children(&mut c)
                                        .find(|ch| ch.kind() != "lifetime");
                                    if let Some(ty_node) = first_ty {
                                        if let Some(nom) =
                                            crate::treesitter::rust_type_name(ty_node, source, 0)
                                        {
                                            return Some(format!("{nom}{{..}}"));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    func = func.child_by_field_name("function")?;
                }
                match func.kind() {
                    "field_expression" => {
                        let method = get_node_text(func.child_by_field_name("field")?, source);
                        if !is_plain_ident(&method) {
                            return None;
                        }
                        segments.push(method);
                        current = func.child_by_field_name("value")?;
                    }
                    "scoped_identifier" => {
                        let path_node = func.child_by_field_name("path")?;
                        let method = get_node_text(func.child_by_field_name("name")?, source);
                        if !is_plain_ident(&method) {
                            return None;
                        }
                        let type_name = rust_path_type_name(path_node, source)?;
                        if !type_name.starts_with(|c: char| c.is_ascii_uppercase())
                            || !is_plain_ident(&type_name)
                        {
                            return None;
                        }
                        segments.push(method);
                        segments.push(type_name);
                        segments.reverse();
                        let suffix = if unwrapped { "?" } else { "" };
                        return Some(format!("{}(){suffix}", segments.join(".")));
                    }
                    _ => return None,
                }
            }
            "field_expression" => {
                let field = get_node_text(current.child_by_field_name("field")?, source);
                if !is_plain_ident(&field) {
                    return None;
                }
                segments.push(field);
                current = current.child_by_field_name("value")?;
            }
            "identifier" | "self" => {
                let name = get_node_text(current, source);
                if !is_plain_ident(&name) {
                    return None;
                }
                segments.push(name);
                segments.reverse();
                let suffix = if unwrapped { "?" } else { "" };
                return Some(format!("{}(){suffix}", segments.join(".")));
            }
            _ => return None,
        }
    }
    None
}

/// `|f|k|p` for parameter `p` of a closure that is argument `k` of `f(..)`,
/// or an unwrapped method-chain hint for `Option`/`Result` combinators like
/// `expr.and_then(|x| ..)` / `expr.map(|x| ..)`.
fn closure_argument_hint(closure: Node, param: usize, source: &str) -> Option<String> {
    let arguments = bounded_parent(closure).filter(|node| node.kind() == "arguments")?;
    let call = bounded_parent(arguments).filter(|node| node.kind() == "call_expression")?;
    let function = call.child_by_field_name("function")?;
    if function.kind() == "field_expression" && param == 0 {
        let method = get_node_text(function.child_by_field_name("field")?, source);
        if matches!(
            method.as_str(),
            "and_then" | "map" | "filter" | "inspect" | "map_or" | "map_or_else"
        ) {
            let receiver = function.child_by_field_name("value")?;
            return method_call_hint(receiver, true, source);
        }
        return None;
    }
    if function.kind() != "identifier" {
        return None;
    }
    let mut cursor = arguments.walk();
    let arg = arguments
        .named_children(&mut cursor)
        .filter(|child| !child.kind().ends_with("comment"))
        .position(|child| child.id() == closure.id())?;
    Some(format!(
        "|{}|{arg}|{param}",
        get_node_text(function, source)
    ))
}

/// Every `let` in `block`, by each name its pattern mentions.
fn index_block<'tree>(
    block: Node<'tree>,
    source: &str,
) -> HashMap<String, Vec<(usize, Option<Binder<'tree>>)>> {
    let mut lets: HashMap<String, Vec<(usize, Option<Binder<'tree>>)>> = HashMap::new();
    let mut cursor = block.walk();
    for statement in block.named_children(&mut cursor) {
        if statement.kind() != "let_declaration" {
            continue;
        }
        let Some(pattern) = statement.child_by_field_name("pattern") else {
            continue;
        };
        let Some(names) = pattern_identifiers(pattern, source) else {
            lets.entry(String::new())
                .or_default()
                .push((statement.start_byte(), None));
            continue;
        };
        for name in names {
            let binder = if simple_pattern_is(pattern, &name, source) {
                statement
                    .child_by_field_name("type")
                    .map(Binder::Typed)
                    .or_else(|| statement.child_by_field_name("value").map(Binder::Value))
            } else if let Some(field_node) = struct_pattern_field(pattern, &name, source) {
                statement
                    .child_by_field_name("value")
                    .map(|val| Binder::StructField(val, field_node))
            } else if let Some((idx, elem_unwrapped)) = tuple_pattern_index(pattern, &name, source)
            {
                statement
                    .child_by_field_name("value")
                    .map(|val| Binder::TupleElem(val, idx, elem_unwrapped))
            } else {
                None
            };
            lets.entry(name)
                .or_default()
                .push((statement.start_byte(), binder));
        }
    }
    lets
}

/// The constructor of a `Result`/`Option` pattern that unwraps its value.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unwrapper {
    Ok,
    Some,
}

/// What introduced a name, as far as this pass can say.
#[derive(Clone, Copy)]
enum Binder<'tree> {
    /// A parameter or `let` with a written type.
    Typed(Node<'tree>),
    /// An untyped `let`, with its value.
    Value(Node<'tree>),
    /// `Ok(name)` or `Some(name)` in a `match` arm or `if let`/`while let`,
    /// with the scrutinee.
    OkPattern(Node<'tree>, Unwrapper),
    /// The pattern of a `for` loop, with the iterated expression.
    Loop(Node<'tree>),
    /// An untyped parameter of a closure, with the closure and its position.
    ClosureParam(Node<'tree>, usize),
    /// A single-field enum tuple variant pattern (`Enum::Variant(name)`).
    EnumVariant(Node<'tree>),
    /// A field destructured from a struct pattern (`let S { field: name } = val`).
    StructField(Node<'tree>, Node<'tree>),
    /// An element destructured from a tuple pattern (`if let Some((Some(a), b)) = val`),
    /// recording `(scrutinee, element_index, element_unwrapped)`.
    TupleElem(Node<'tree>, usize, bool),
}

fn type_of_local<'tree>(
    binders: &mut Binders<'tree, '_>,
    use_node: Node<'tree>,
    name: &str,
    scope: Node<'tree>,
    hops: usize,
) -> Option<Node<'tree>> {
    if hops > MAX_HOPS || !is_plain_ident(name) {
        return None;
    }
    let source = binders.source;
    match binder_of(binders, use_node, name, scope)? {
        Binder::Typed(ty) => Some(ty),
        Binder::Value(value) => {
            let (inner, unwrapped) = strip_unwrap(value, source);
            if unwrapped {
                lock_guard_target(binders, inner, scope, hops)
                    .or_else(|| weak_upgrade_target(binders, inner, scope, hops))
            } else {
                None
            }
        }
        Binder::OkPattern(scrutinee, unwrapper) => {
            lock_guard_target(binders, scrutinee, scope, hops)
                .or_else(|| unwrapped_local(binders, scrutinee, unwrapper, scope, hops))
        }
        Binder::Loop(iterable) => loop_element(binders, iterable, scope, hops),
        Binder::ClosureParam(closure, index) => closure_element(binders, closure, index, hops),
        Binder::EnumVariant(_) | Binder::StructField(..) | Binder::TupleElem(..) => None,
    }
}

/// The nearest binder of `name` above `use_node`, inside `scope`.
///
/// A binder this pass cannot read — a closure parameter, a destructuring
/// `let`, an `Err(e)` arm — still **stops** the search: it shadows every outer
/// binding of the name, so answering from one further out would type the
/// wrong value.
fn binder_of<'tree>(
    binders: &mut Binders<'tree, '_>,
    use_node: Node<'tree>,
    name: &str,
    scope: Node<'tree>,
) -> Option<Binder<'tree>> {
    let source = binders.source;
    let mut child = use_node;
    for _ in 0..MAX_CLIMB {
        let parent = bounded_parent(child)?;
        if parent.id() == scope.id() {
            return parameter_binder(scope, name, source);
        }
        match parent.kind() {
            "match_arm" => {
                let pattern = parent.child_by_field_name("pattern")?;
                if pattern.id() != child.id() && pattern_mentions(pattern, name, source) {
                    let scrutinee = bounded_parent(parent)
                        .and_then(bounded_parent)
                        .filter(|node| node.kind() == "match_expression")
                        .and_then(|matched| matched.child_by_field_name("value"))?;
                    return unwrap_pattern(pattern, name, source)
                        .map(|unwrapper| Binder::OkPattern(scrutinee, unwrapper))
                        .or_else(|| {
                            enum_variant_pattern(pattern, name, source).map(Binder::EnumVariant)
                        })
                        .or_else(|| {
                            tuple_pattern_index(pattern, name, source).map(|(idx, unwrapped)| {
                                Binder::TupleElem(scrutinee, idx, unwrapped)
                            })
                        });
                }
            }
            "if_expression" | "while_expression" => {
                let condition = parent.child_by_field_name("condition")?;
                if condition.id() != child.id()
                    && condition.kind() == "let_condition"
                    && condition
                        .child_by_field_name("pattern")
                        .is_some_and(|pattern| pattern_mentions(pattern, name, source))
                {
                    // Only the body sees the pattern's binding; an `else`
                    // branch sees whatever the name meant outside.
                    let in_body = parent
                        .child_by_field_name("consequence")
                        .or_else(|| parent.child_by_field_name("body"))
                        .is_some_and(|body| body.id() == child.id());
                    if in_body {
                        let pattern = condition.child_by_field_name("pattern")?;
                        let value = condition.child_by_field_name("value")?;
                        return unwrap_pattern(pattern, name, source)
                            .map(|unwrapper| Binder::OkPattern(value, unwrapper))
                            .or_else(|| {
                                enum_variant_pattern(pattern, name, source).map(Binder::EnumVariant)
                            })
                            .or_else(|| {
                                tuple_pattern_index(pattern, name, source).map(
                                    |(idx, unwrapped)| Binder::TupleElem(value, idx, unwrapped),
                                )
                            });
                    }
                }
                if condition.kind() == "let_chain"
                    && condition.id() != child.id()
                    && pattern_mentions(condition, name, source)
                {
                    return None;
                }
            }
            "for_expression" => {
                let pattern = parent.child_by_field_name("pattern")?;
                let body = parent.child_by_field_name("body")?;
                if body.id() == child.id() && pattern_mentions(pattern, name, source) {
                    let value = parent.child_by_field_name("value")?;
                    return (pattern.kind() == "identifier"
                        && get_node_text(pattern, source) == name)
                        .then_some(Binder::Loop(value));
                }
            }
            "closure_expression" => {
                if parent
                    .child_by_field_name("parameters")
                    .is_some_and(|params| pattern_mentions(params, name, source))
                {
                    return None;
                }
            }
            "block" => {
                if let Some(found) = binders.preceding_let(parent, child, name) {
                    return found;
                }
            }
            _ => {}
        }
        child = parent;
    }
    None
}

/// A function's or closure's own parameter named `name`. A closure parameter
/// with no written type is recorded with its position, for the resolver to
/// type from the function the closure is passed to.
fn parameter_binder<'tree>(scope: Node<'tree>, name: &str, source: &str) -> Option<Binder<'tree>> {
    let params = scope.child_by_field_name("parameters")?;
    let closure = scope.kind() == "closure_expression";
    let mut cursor = params.walk();
    for (index, param) in params
        .named_children(&mut cursor)
        .filter(|param| !param.kind().ends_with("comment"))
        .enumerate()
    {
        if param.kind() == "parameter" {
            let Some(pattern) = param.child_by_field_name("pattern") else {
                continue;
            };
            if simple_pattern_is(pattern, name, source) {
                return param.child_by_field_name("type").map(Binder::Typed);
            }
        } else if closure && simple_pattern_is(param, name, source) {
            return Some(Binder::ClosureParam(scope, index));
        }
    }
    None
}

/// `name` or `mut name`, and nothing else.
///
/// A `mut_pattern` is `mutable_specifier` then the pattern, and the specifier
/// is itself a named node, so the bound pattern is the one named child that is
/// not the specifier — never "the first named child", which is the specifier.
fn simple_pattern_is(pattern: Node, name: &str, source: &str) -> bool {
    match pattern.kind() {
        "identifier" => get_node_text(pattern, source) == name,
        "mut_pattern" => {
            let mut cursor = pattern.walk();
            let mut inner = pattern
                .named_children(&mut cursor)
                .filter(|child| child.kind() != "mutable_specifier");
            match (inner.next(), inner.next()) {
                (Some(only), None) => simple_pattern_is(only, name, source),
                _ => false,
            }
        }
        _ => false,
    }
}

/// `Ok(name)` or `Some(name)` with exactly that one binding. An arm's pattern
/// arrives wrapped in a `match_pattern`, which also holds an `if` guard when
/// there is one; a guard does not change what the pattern binds.
fn unwrap_pattern(pattern: Node, name: &str, source: &str) -> Option<Unwrapper> {
    let pattern = if pattern.kind() == "match_pattern" {
        pattern.named_child(0)?
    } else {
        pattern
    };
    if pattern.kind() != "tuple_struct_pattern" {
        return None;
    }
    let constructor = get_node_text(pattern.child_by_field_name("type")?, source);
    let unwrapper = match constructor.as_str() {
        "Ok" => Unwrapper::Ok,
        "Some" => Unwrapper::Some,
        _ => return None,
    };
    let mut cursor = pattern.walk();
    let bindings: Vec<Node> = pattern
        .named_children(&mut cursor)
        .filter(|child| {
            pattern
                .child_by_field_name("type")
                .is_none_or(|ty| ty.id() != child.id())
        })
        .collect();
    matches!(bindings.as_slice(), [only] if simple_pattern_is(*only, name, source))
        .then_some(unwrapper)
}

/// If `pattern` is a single-field enum tuple-variant pattern like
/// `MenuItemKind::Check(name)` (optionally wrapped in `match_pattern` or
/// `reference_pattern`), return the `tuple_struct_pattern` node.
fn enum_variant_pattern<'tree>(
    mut pattern: Node<'tree>,
    name: &str,
    source: &str,
) -> Option<Node<'tree>> {
    for _ in 0..4 {
        match pattern.kind() {
            "match_pattern" | "reference_pattern" => {
                pattern = pattern.named_child(0)?;
            }
            _ => break,
        }
    }
    if pattern.kind() != "tuple_struct_pattern" {
        return None;
    }
    let ty = pattern.child_by_field_name("type")?;
    if ty.kind() != "scoped_identifier" {
        return None;
    }
    let mut cursor = pattern.walk();
    let bindings: Vec<Node> = pattern
        .named_children(&mut cursor)
        .filter(|child| child.id() != ty.id())
        .collect();
    matches!(bindings.as_slice(), [only] if simple_pattern_is(*only, name, source))
        .then_some(pattern)
}

/// Turn `Enum::Variant(x)` into `Enum::Variant.<variant>` for the resolver's
/// `rust_enum_variant_payloads` table.
fn enum_variant_hint(pattern: Node, source: &str) -> Option<String> {
    let ty = pattern.child_by_field_name("type")?;
    if ty.kind() != "scoped_identifier" {
        return None;
    }
    let variant = get_node_text(ty.child_by_field_name("name")?, source);
    let path_node = ty.child_by_field_name("path")?;
    let enum_name = rust_path_type_name(path_node, source)?;
    if matches!(enum_name.as_str(), "Option" | "Result")
        || !enum_name.starts_with(|c: char| c.is_ascii_uppercase())
        || !is_plain_ident(&enum_name)
        || !is_plain_ident(&variant)
    {
        return None;
    }
    Some(format!(
        "{enum_name}::{variant}{}",
        crate::model::RUST_ENUM_VARIANT_SLOT
    ))
}

/// If `pattern` is a `struct_pattern` (`Type { field, other: name, .. }`) that
/// binds `name` to a field, return the field-name node.
fn struct_pattern_field<'tree>(
    mut pattern: Node<'tree>,
    name: &str,
    source: &str,
) -> Option<Node<'tree>> {
    if pattern.kind() == "reference_pattern" {
        pattern = pattern.named_child(0)?;
    }
    if pattern.kind() != "struct_pattern" {
        return None;
    }
    let mut cursor = pattern.walk();
    for child in pattern.named_children(&mut cursor) {
        if child.kind() != "field_pattern" {
            continue;
        }
        if let Some(pat) = child.child_by_field_name("pattern") {
            if simple_pattern_is(pat, name, source) {
                return child.child_by_field_name("name");
            }
        } else if let Some(shorthand) = child.child_by_field_name("name").or_else(|| {
            let mut fc = child.walk();
            let found = child
                .named_children(&mut fc)
                .find(|c| c.kind() == "shorthand_field_identifier");
            found
        }) {
            if get_node_text(shorthand, source) == name {
                return Some(shorthand);
            }
        }
    }
    None
}

/// If `pattern` is a `tuple_pattern` (optionally wrapped in `Some(...)` or
/// `Ok(...)`) whose `idx`-th element binds `name` directly or via `Some(name)`
/// / `Ok(name)`, return `Some((idx, elem_unwrapped))`.
fn tuple_pattern_index(mut pattern: Node, name: &str, source: &str) -> Option<(usize, bool)> {
    for _ in 0..4 {
        match pattern.kind() {
            "match_pattern" | "reference_pattern" => {
                pattern = pattern.named_child(0)?;
            }
            "tuple_struct_pattern" => {
                let ctor = get_node_text(pattern.child_by_field_name("type")?, source);
                if matches!(ctor.as_str(), "Some" | "Ok") {
                    let ty = pattern.child_by_field_name("type")?;
                    let mut c = pattern.walk();
                    let inner: Vec<Node> = pattern
                        .named_children(&mut c)
                        .filter(|ch| ch.id() != ty.id())
                        .collect();
                    if let [only] = inner.as_slice() {
                        pattern = *only;
                        continue;
                    }
                }
                return None;
            }
            _ => break,
        }
    }
    if pattern.kind() != "tuple_pattern" {
        return None;
    }
    let mut cursor = pattern.walk();
    for (idx, elem) in pattern
        .named_children(&mut cursor)
        .filter(|ch| !ch.kind().ends_with("comment"))
        .enumerate()
    {
        if simple_pattern_is(elem, name, source) {
            return Some((idx, false));
        }
        if unwrap_pattern(elem, name, source).is_some() {
            return Some((idx, true));
        }
    }
    None
}

/// Build a resolver hint for a tuple element expression inside `.map(|param| (...))`,
/// substituting `param` with `elem_prefix` (e.g. `context.windows.0.<elem>`).
fn mapped_tuple_element_hint(
    mut expr: Node,
    param_name: &str,
    elem_prefix: &str,
    elem_unwrapped: bool,
    source: &str,
) -> Option<String> {
    let suffix = if elem_unwrapped { "()?" } else { "()" };
    for _ in 0..MAX_PEEL {
        match expr.kind() {
            "parenthesized_expression" | "reference_expression" | "try_expression" => {
                expr = expr
                    .child_by_field_name("value")
                    .or_else(|| expr.named_child(0))?;
            }
            "call_expression" => {
                let (recv, method, _) = method_call(expr, source)?;
                if matches!(
                    method.as_str(),
                    "clone" | "cloned" | "copied" | "as_ref" | "as_mut" | "unwrap" | "expect"
                ) {
                    expr = recv;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    // `param.webviews.iter().find(...)`
    if let Some((recv, method, _)) = method_call(expr, source) {
        if matches!(method.as_str(), "find" | "next") {
            if let Some((iter_recv, iter_method, _)) = method_call(recv, source) {
                if matches!(
                    iter_method.as_str(),
                    "iter" | "iter_mut" | "into_iter" | "values" | "values_mut"
                ) {
                    if let Some(chain) = plain_chain(iter_recv, source, 0) {
                        if let Some(rest) = chain
                            .strip_prefix(param_name)
                            .and_then(|s| s.strip_prefix('.'))
                        {
                            return Some(format!(
                                "{elem_prefix}.{rest}{}()",
                                crate::model::RUST_ELEM_SLOT
                            ));
                        }
                    }
                }
            }
        }
    }
    if let Some(chain) = plain_chain(expr, source, 0) {
        if chain == param_name {
            return Some(format!("{elem_prefix}{suffix}"));
        }
        if let Some(rest) = chain
            .strip_prefix(param_name)
            .and_then(|s| s.strip_prefix('.'))
        {
            return Some(format!("{elem_prefix}.{rest}{suffix}"));
        }
    }
    None
}

/// Whether any identifier in `pattern` spells `name`. Deliberately wider than
/// "binds": an over-match only makes the search stop early, which loses a type
/// and never invents one. A pattern too large to read is treated as
/// mentioning everything, for the same reason.
fn pattern_mentions(pattern: Node, name: &str, source: &str) -> bool {
    let mut stack = vec![pattern];
    let mut visited = 0usize;
    while let Some(node) = stack.pop() {
        visited += 1;
        if visited > MAX_PATTERN_NODES {
            return true;
        }
        if matches!(node.kind(), "identifier" | "shorthand_field_identifier")
            && get_node_text(node, source) == name
        {
            return true;
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    false
}

/// Every identifier a `let` pattern spells, for [`index_block`], or `None` for
/// a pattern too large to read — which may bind any name, so the caller files
/// it as shadowing every name after it.
fn pattern_identifiers(pattern: Node, source: &str) -> Option<Vec<String>> {
    let mut names = Vec::new();
    let mut stack = vec![pattern];
    let mut visited = 0usize;
    while let Some(node) = stack.pop() {
        visited += 1;
        if visited > MAX_PATTERN_NODES {
            return None;
        }
        if matches!(node.kind(), "identifier" | "shorthand_field_identifier") {
            names.push(get_node_text(node, source));
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    names.sort();
    names.dedup();
    Some(names)
}

/// The expression under `?`, `.await`, `&`, `(..)`, `.unwrap()`, `.expect(..)`,
/// `.as_ref()`, `.as_mut()`, `.as_deref()`, `.as_deref_mut()`, or
/// `.ok_or(..)`/`.ok_or_else(..)` (when unwrapped), and whether an unwrap occurred.
fn strip_unwrap<'tree>(mut value: Node<'tree>, source: &str) -> (Node<'tree>, bool) {
    let mut unwrapped = false;
    for _ in 0..MAX_PEEL {
        match value.kind() {
            "try_expression" => {
                let Some(inner) = value.named_child(0) else {
                    break;
                };
                value = inner;
                unwrapped = true;
                continue;
            }
            "await_expression" | "parenthesized_expression" => {
                let Some(inner) = value.named_child(0) else {
                    break;
                };
                value = inner;
                continue;
            }
            "reference_expression" => {
                let Some(inner) = value.child_by_field_name("value") else {
                    break;
                };
                value = inner;
                continue;
            }
            _ => {}
        }
        if let Some((receiver, method, args)) = method_call(value, source) {
            let arity = args.named_child_count();
            if (method == "unwrap" && arity == 0) || (method == "expect" && arity == 1) {
                value = receiver;
                unwrapped = true;
                continue;
            }
            if matches!(
                method.as_str(),
                "as_ref" | "as_mut" | "as_deref" | "as_deref_mut"
            ) && arity == 0
            {
                value = receiver;
                continue;
            }
            if unwrapped && matches!(method.as_str(), "ok_or" | "ok_or_else") && arity == 1 {
                value = receiver;
                continue;
            }
        }
        break;
    }
    (value, unwrapped)
}

fn block_tail_expr<'tree>(block: Node<'tree>) -> Option<Node<'tree>> {
    let mut cursor = block.walk();
    let last = block
        .named_children(&mut cursor)
        .filter(|child| !child.kind().ends_with("comment"))
        .last()?;
    if matches!(
        last.kind(),
        "let_declaration" | "expression_statement" | "empty_statement"
    ) {
        return None;
    }
    Some(last)
}

fn is_diverging_expr(node: Node, source: &str) -> bool {
    match node.kind() {
        "return_expression" | "break_expression" | "continue_expression" => true,
        "macro_invocation" => node
            .child_by_field_name("macro")
            .map(|m| get_node_text(m, source))
            .is_some_and(|m| {
                matches!(
                    m.as_str(),
                    "panic" | "unreachable" | "todo" | "unimplemented"
                )
            }),
        "block" => block_tail_expr(node).is_some_and(|tail| is_diverging_expr(tail, source)),
        _ => false,
    }
}

fn hint_nominal_type(hint: &str) -> Option<&str> {
    if let Some(ty) = hint.strip_suffix("{..}") {
        return is_plain_ident(ty).then_some(ty);
    }
    if let Some((owner, _)) = hint.split_once("::") {
        let bare = owner.rsplit("::").next().unwrap_or(owner);
        if bare.starts_with(|c: char| c.is_ascii_uppercase()) && is_plain_ident(bare) {
            return Some(bare);
        }
    }
    None
}

/// `receiver.method(args)`, split.
fn method_call<'tree>(
    node: Node<'tree>,
    source: &str,
) -> Option<(Node<'tree>, String, Node<'tree>)> {
    if node.kind() != "call_expression" {
        return None;
    }
    let function = node.child_by_field_name("function")?;
    if function.kind() != "field_expression" {
        return None;
    }
    let receiver = function.child_by_field_name("value")?;
    let method = get_node_text(function.child_by_field_name("field")?, source);
    let args = node.child_by_field_name("arguments")?;
    Some((receiver, method, args))
}

/// `x.lock()` / `x.read()` / `x.write()` on a local whose type is a `Mutex<T>`
/// or `RwLock<T>`: the `T` the guard derefs to. The caller has already
/// established that the `LockResult` was unwrapped.
fn lock_guard_target<'tree>(
    binders: &mut Binders<'tree, '_>,
    call: Node<'tree>,
    scope: Node<'tree>,
    hops: usize,
) -> Option<Node<'tree>> {
    let source = binders.source;
    let (receiver, method, args) = method_call(call, source)?;
    if args.named_child_count() != 0 || receiver.kind() != "identifier" {
        return None;
    }
    let lock = match method.as_str() {
        "lock" => "Mutex",
        "read" | "write" => "RwLock",
        _ => return None,
    };
    let local = get_node_text(receiver, source);
    let ty = type_of_local(binders, receiver, &local, scope, hops + 1)?;
    single_argument_of(peel(ty, source)?, &[lock], source)
}

/// The receiver of `x.upgrade()` in a value an unwrap has already been
/// peeled from, with one `.ok_or(..)` / `.ok_or_else(..)` between them peeled
/// too: `Option::ok_or*` turns `Some(v)` into `Ok(v)`, so the `?` or
/// `.unwrap()` above it hands out the same `Arc<T>` the upgrade did.
fn upgraded<'tree>(value: Node<'tree>, source: &str) -> Option<Node<'tree>> {
    let mut call = value;
    if let Some((receiver, method, args)) = method_call(call, source) {
        if matches!(method.as_str(), "ok_or" | "ok_or_else") && args.named_child_count() == 1 {
            call = receiver;
        }
    }
    let (receiver, method, args) = method_call(call, source)?;
    (method == "upgrade" && args.named_child_count() == 0).then_some(receiver)
}

/// `w.upgrade()` unwrapped, on a local or parameter whose binder types it
/// `Weak<T>` (through `&` and `Arc`/`Rc`/`Box`): the `T` the upgraded `Arc`
/// derefs to. The caller has already established the unwrap — an upgrade left
/// as an `Option` has no `T` methods and types nothing.
fn weak_upgrade_target<'tree>(
    binders: &mut Binders<'tree, '_>,
    value: Node<'tree>,
    scope: Node<'tree>,
    hops: usize,
) -> Option<Node<'tree>> {
    let source = binders.source;
    let receiver = upgraded(value, source)?;
    if receiver.kind() != "identifier" {
        return None;
    }
    let local = get_node_text(receiver, source);
    let ty = type_of_local(binders, receiver, &local, scope, hops + 1)?;
    single_argument_of(peel(ty, source)?, &["Weak"], source)
}

/// The resolver's half of an unwrapped upgrade this file cannot type alone:
/// `self.inner.runtime.upgrade().ok_or_else(..)?` names a field whose
/// declaration — and its `Weak<T>` — may be in another file. Handed on as
/// `{chain}.upgrade()?`, which the resolver reads against the
/// `{field}.upgrade` slot the declaration recorded
/// (`model::RUST_WEAK_UPGRADE`). Only a plain path of names is handed on;
/// anything with a call or an index in it is not a field chain.
fn weak_upgrade_hint(value: Node, unwrapped: bool, source: &str) -> Option<String> {
    if !unwrapped {
        return None;
    }
    let receiver = upgraded(value, source)?;
    let chain = plain_chain(receiver, source, 0)?;
    Some(format!("{chain}{}()?", crate::model::RUST_WEAK_UPGRADE))
}

/// The wrappers a value is built by, outermost first: `Arc::new(..)`,
/// `std::rc::Rc::clone(&x)`, `Box::from(..)` — an associated `new`, `clone`
/// or `from` of a deref-transparent wrapper, which returns that wrapper — and
/// `Box::new(Arc::new(..))`, `Box/Arc`, where a `new` or `from` wraps a
/// value built the same way. `Arc::from` and `Rc::from` of a box are the
/// exception: they take the box's contents (`Arc::from(Box::new(x))` is an
/// `Arc`, not an `Arc<Box<_>>`), so that box is not a layer.
fn constructed_wrapper(value: Node, source: &str) -> Option<String> {
    fn only_argument(call: Node<'_>) -> Option<Node<'_>> {
        call.child_by_field_name("arguments")
            .filter(|args| args.named_child_count() == 1)
            .and_then(|args| args.named_child(0))
    }
    let mut chain: Vec<&'static str> = Vec::new();
    let mut current = value;
    for _ in 0..16 {
        let Some((wrapper, name)) = constructed_by(current, source) else {
            break;
        };
        chain.push(wrapper);
        let argument = match name.as_str() {
            "clone" => None,
            "from" if wrapper != "Box" => {
                only_argument(current).map(|argument| match constructed_by(argument, source) {
                    Some(("Box", _)) => only_argument(argument).unwrap_or(argument),
                    _ => argument,
                })
            }
            _ => only_argument(current),
        };
        match argument {
            Some(argument) => current = argument,
            None => break,
        }
    }
    (!chain.is_empty()).then(|| chain.join("/"))
}

/// One step of [`constructed_wrapper`]: the wrapper whose associated `new`,
/// `clone` or `from` `value` calls, and which of the three.
fn constructed_by(value: Node, source: &str) -> Option<(&'static str, String)> {
    if value.kind() != "call_expression" {
        return None;
    }
    let function = value.child_by_field_name("function")?;
    if function.kind() != "scoped_identifier" {
        return None;
    }
    let owner = get_node_text(function.child_by_field_name("path")?, source);
    let owner = owner.rsplit("::").next().unwrap_or(&owner).trim();
    let name = get_node_text(function.child_by_field_name("name")?, source);
    if !matches!(name.as_str(), "new" | "clone" | "from") {
        return None;
    }
    crate::deref::RUST_DEREF_TRANSPARENT
        .iter()
        .copied()
        .find(|wrapper| *wrapper == owner)
        .map(|wrapper| (wrapper, name))
}

/// How many locals a clone is followed through (`let c = b.clone()` after
/// `let b = a.clone()`), by [`Binders::binder_hint`] and
/// [`Binders::binder_wrapper`].
const MAX_CLONE_HOPS: usize = 4;

/// The local `x` that `value` clones, `x.clone()` or `Arc::clone(&x)`, as
/// its identifier node and name: the use a binder search for `x` starts at.
fn cloned_local<'tree>(value: Node<'tree>, source: &str) -> Option<(Node<'tree>, String)> {
    let cloned = cloned_operand(value, source)?;
    let name = get_node_text(cloned, source);
    (cloned.kind() == "identifier" && name != "self").then_some((cloned, name))
}

/// `x.clone()` / `Arc::clone(&x)` on a plain path `x`, handed on as
/// `{x}.clone()` (`model::RUST_CLONE_OF`): the local is a value of `x`'s
/// type, held through `x`'s wrapper, which the resolver reads from `x`'s
/// declaration wherever it is.
fn clone_of_hint(value: Node, source: &str) -> Option<String> {
    let chain = plain_chain(cloned_operand(value, source)?, source, 0)?;
    Some(format!("{chain}{}", crate::model::RUST_CLONE_OF))
}

/// What `value` clones: `x` of `x.clone()` or of `Arc::clone(&x)` (any
/// deref-transparent wrapper's associated `clone`).
fn cloned_operand<'tree>(value: Node<'tree>, source: &str) -> Option<Node<'tree>> {
    if let Some((receiver, method, args)) = method_call(value, source) {
        return (method == "clone" && args.named_child_count() == 0).then_some(receiver);
    }
    let (_, name) = constructed_by(value, source)?;
    let args = value.child_by_field_name("arguments")?;
    if name != "clone" || args.named_child_count() != 1 {
        return None;
    }
    let argument = args.named_child(0)?;
    (argument.kind() == "reference_expression").then_some(())?;
    argument.child_by_field_name("value")
}

/// `a`, `self`, `self.a.b`: a receiver made only of a root name and field
/// accesses, spelled without whitespace.
fn plain_chain(node: Node, source: &str, depth: usize) -> Option<String> {
    if depth > MAX_PEEL {
        return None;
    }
    match node.kind() {
        "identifier" | "self" => Some(get_node_text(node, source)),
        "field_expression" => {
            let value = plain_chain(node.child_by_field_name("value")?, source, depth + 1)?;
            let field = node.child_by_field_name("field")?;
            (field.kind() == "field_identifier")
                .then(|| format!("{value}.{}", get_node_text(field, source)))
        }
        _ => None,
    }
}

/// The element a `for` loop binds over a local collection.
fn loop_element<'tree>(
    binders: &mut Binders<'tree, '_>,
    iterable: Node<'tree>,
    scope: Node<'tree>,
    hops: usize,
) -> Option<Node<'tree>> {
    let source = binders.source;
    let mut collection = iterable;
    if collection.kind() == "reference_expression" {
        collection = collection.child_by_field_name("value")?;
    } else if let Some((receiver, method, args)) = method_call(collection, source) {
        if args.named_child_count() != 0
            || !matches!(method.as_str(), "iter" | "iter_mut" | "into_iter")
        {
            return None;
        }
        collection = receiver;
    }
    if collection.kind() != "identifier" {
        return None;
    }
    let local = get_node_text(collection, source);
    if let Some(Binder::Value(value)) = binder_of(binders, collection, &local, scope) {
        if let Some(element) = vec_macro_element(value, source) {
            return Some(element);
        }
    }
    let ty = peel(
        type_of_local(binders, collection, &local, scope, hops + 1)?,
        source,
    )?;
    if ty.kind() == "array_type" {
        return ty.child_by_field_name("element");
    }
    single_argument_of(ty, &["Vec", "VecDeque", "HashSet", "BTreeSet"], source)
}

/// The `T` a pattern `Some(x)` / `Ok(x)` binds when its scrutinee is a local
/// typed `Option<T>` / `Result<T, E>`.
fn unwrapped_local<'tree>(
    binders: &mut Binders<'tree, '_>,
    scrutinee: Node<'tree>,
    unwrapper: Unwrapper,
    scope: Node<'tree>,
    hops: usize,
) -> Option<Node<'tree>> {
    let source = binders.source;
    let mut value = scrutinee;
    while matches!(
        value.kind(),
        "reference_expression" | "parenthesized_expression"
    ) {
        value = value
            .child_by_field_name("value")
            .or_else(|| value.named_child(0))?;
    }
    if value.kind() != "identifier" {
        return None;
    }
    let local = get_node_text(value, source);
    let ty = peel(
        type_of_local(binders, value, &local, scope, hops + 1)?,
        source,
    )?;
    let outer = match unwrapper {
        Unwrapper::Some => "Option",
        Unwrapper::Ok => "Result",
    };
    first_argument_of(ty, &[outer], source)
}

/// What a closure parameter is when the closure is the argument of an iterator
/// adapter over a typed local collection:
/// `items.iter().filter(|i| i.keep())` gives `i` the element type of `items`.
///
/// Only the adapters whose closure receives the item itself are read, and the
/// chain below it only through adapters that keep the item type, so a `map`
/// earlier in the chain (which changes it) answers nothing. The collection is
/// looked up from the enclosing function: the closure has no bindings of its
/// own that could name it.
fn closure_element<'tree>(
    binders: &mut Binders<'tree, '_>,
    closure: Node<'tree>,
    param: usize,
    hops: usize,
) -> Option<Node<'tree>> {
    let source = binders.source;
    let arguments = bounded_parent(closure).filter(|node| node.kind() == "arguments")?;
    let call = bounded_parent(arguments).filter(|node| node.kind() == "call_expression")?;
    let (receiver, method, _) = method_call(call, source)?;
    let mut cursor = arguments.walk();
    let arg = arguments
        .named_children(&mut cursor)
        .filter(|child| !child.kind().ends_with("comment"))
        .position(|child| child.id() == closure.id())?;
    let receives_item = match method.as_str() {
        "filter" | "take_while" | "skip_while" | "map" | "for_each" | "any" | "all" | "find"
        | "position" | "filter_map" | "flat_map" | "inspect" | "find_map" | "max_by_key"
        | "min_by_key" => arg == 0 && param == 0,
        "fold" => arg == 1 && param == 1,
        _ => false,
    };
    if !receives_item {
        return None;
    }
    let mut scope = bounded_parent(call)?;
    while scope.kind() != "function_item" {
        scope = bounded_parent(scope)?;
    }
    let mut chain = receiver;
    for _ in 0..MAX_PEEL {
        let Some((inner, adapter, args)) = method_call(chain, source) else {
            break;
        };
        if matches!(
            adapter.as_str(),
            "filter"
                | "take_while"
                | "skip_while"
                | "skip"
                | "take"
                | "rev"
                | "inspect"
                | "peekable"
                | "by_ref"
                | "step_by"
                | "cloned"
                | "copied"
        ) {
            chain = inner;
            continue;
        }
        // `v.iter()` and friends are `loop_element`'s own subject.
        if args.named_child_count() != 0
            || !matches!(adapter.as_str(), "iter" | "iter_mut" | "into_iter")
        {
            return None;
        }
        break;
    }
    loop_element(binders, chain, scope, hops)
}

/// The first element's type name in `vec![Hidden, ..]` / `vec![Hidden; n]` /
/// `vec![Bag { .. }]`, as the identifier node that spells it.
///
/// A macro body is an unstructured token tree, so this reads the tokens: a
/// capitalised identifier opening the list, followed by nothing, a separator,
/// or one `{ .. }` / `( .. )` group — a unit struct, a struct literal or a
/// tuple-struct constructor. `Hidden::new()` and `make()` follow with `::` or a
/// lowercase name and answer nothing.
fn vec_macro_element<'tree>(value: Node<'tree>, source: &str) -> Option<Node<'tree>> {
    if value.kind() != "macro_invocation"
        || get_node_text(value.child_by_field_name("macro")?, source) != "vec"
    {
        return None;
    }
    let mut cursor = value.walk();
    let tokens = value
        .named_children(&mut cursor)
        .find(|child| child.kind() == "token_tree")?;
    let first = tokens.named_child(0)?;
    if first.kind() != "identifier"
        || !get_node_text(first, source).starts_with(|c: char| c.is_ascii_uppercase())
    {
        return None;
    }
    match first.next_sibling() {
        None => Some(first),
        Some(next) if matches!(next.kind(), "," | ";" | ")" | "]" | "}") => Some(first),
        Some(next) if next.kind() == "token_tree" => Some(first),
        Some(_) => None,
    }
}

/// `&T`, `&mut T`, `*const T`, `Arc<T>`, `Rc<T>`, `Box<T>` → `T`, repeatedly.
fn peel<'tree>(mut ty: Node<'tree>, source: &str) -> Option<Node<'tree>> {
    for _ in 0..MAX_PEEL {
        match ty.kind() {
            "reference_type" | "pointer_type" => ty = ty.child_by_field_name("type")?,
            "generic_type" => {
                match single_argument_of(ty, crate::deref::RUST_DEREF_TRANSPARENT, source) {
                    Some(inner) => ty = inner,
                    None => return Some(ty),
                }
            }
            _ => return Some(ty),
        }
    }
    None
}

/// The one type argument of `Outer<T>` when `Outer` is one of `outers`.
/// Lifetimes are not type arguments; a second type argument refuses.
fn single_argument_of<'tree>(
    ty: Node<'tree>,
    outers: &[&str],
    source: &str,
) -> Option<Node<'tree>> {
    if ty.kind() != "generic_type" {
        return None;
    }
    let outer = get_node_text(ty.child_by_field_name("type")?, source);
    let bare = outer.rsplit("::").next().unwrap_or(&outer).trim();
    if !outers.contains(&bare) {
        return None;
    }
    let args = ty.child_by_field_name("type_arguments")?;
    let mut cursor = args.walk();
    let types: Vec<Node<'tree>> = args
        .named_children(&mut cursor)
        .filter(|arg| arg.kind() != "lifetime")
        .collect();
    match types.as_slice() {
        [only] => Some(*only),
        _ => None,
    }
}

/// The first type argument of `Outer<T, ..>` when `Outer` is one of `outers`:
/// the `T` of a `Result<T, E>`.
fn first_argument_of<'tree>(ty: Node<'tree>, outers: &[&str], source: &str) -> Option<Node<'tree>> {
    if ty.kind() != "generic_type" {
        return None;
    }
    let outer = get_node_text(ty.child_by_field_name("type")?, source);
    let bare = outer.rsplit("::").next().unwrap_or(&outer).trim();
    if !outers.contains(&bare) {
        return None;
    }
    let args = ty.child_by_field_name("type_arguments")?;
    let mut cursor = args.walk();
    let first = args
        .named_children(&mut cursor)
        .find(|arg| arg.kind() != "lifetime");
    first
}

fn is_plain_ident(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}
