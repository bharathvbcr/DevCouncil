//! Rust receiver and path accuracy at its core: the shapes the S1 accuracy
//! fixture rows (`rust/testdata/accuracy/rust`) pin one construct at a time,
//! stated here as the smallest source that shows each one, with the near miss
//! each rule must keep refusing.

use devmap_extract::extract_file;
use devmap_extract::model::Extraction;
use devmap_resolve::Resolver;

struct Resolved {
    edges: Vec<(String, String, String)>,
    /// `(source, target, confidence in thousandths)` for every edge.
    tiers: Vec<(String, String, i64)>,
    unresolved: Vec<(String, String)>,
    /// `(source, callee, class label)` for every ledger row.
    classes: Vec<(String, String, &'static str)>,
    /// `(source, callee, class label, reason)` for every ledger row.
    reasons: Vec<(String, String, &'static str, String)>,
}

fn resolve(files: &[(&str, &str)]) -> Resolved {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, body)| extract_file(path, body))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let result = resolver.resolve_all(&extractions).expect("resolution");
    Resolved {
        tiers: result
            .edges
            .iter()
            .map(|edge| {
                (
                    edge.source_symbol.clone(),
                    edge.target_symbol.clone(),
                    edge.confidence.to_millis(),
                )
            })
            .collect(),
        classes: result
            .unresolved
            .iter()
            .map(|row| {
                (
                    row.source_symbol.clone(),
                    row.callee_name.clone(),
                    row.class.label(),
                )
            })
            .collect(),
        reasons: result
            .unresolved
            .iter()
            .map(|row| {
                let reason = match row.resolution.as_ref() {
                    devmap_resolve::model::Resolution::Unresolved { reason } => reason.clone(),
                    other => format!("{other:?}"),
                };
                (
                    row.source_symbol.clone(),
                    row.callee_name.clone(),
                    row.class.label(),
                    reason,
                )
            })
            .collect(),
        edges: result
            .edges
            .into_iter()
            .map(|edge| {
                (
                    edge.source_symbol,
                    edge.target_symbol,
                    format!("{:?}", edge.edge_kind),
                )
            })
            .collect(),
        unresolved: result
            .unresolved
            .into_iter()
            .map(|row| (row.source_symbol, row.callee_name))
            .collect(),
    }
}

impl Resolved {
    fn has(&self, source: &str, target: &str) -> bool {
        self.edges
            .iter()
            .any(|(from, to, _)| from == source && to == target)
    }

    /// The highest confidence of any edge from `source` to `target`.
    fn tier(&self, source: &str, target: &str) -> Option<i64> {
        self.tiers
            .iter()
            .filter(|(from, to, _)| from == source && to == target)
            .map(|(_, _, millis)| *millis)
            .max()
    }

    fn class_of(&self, source: &str, callee: &str) -> Vec<&'static str> {
        self.classes
            .iter()
            .filter(|(from, name, _)| from == source && name == callee)
            .map(|(_, _, class)| *class)
            .collect()
    }

    fn rows_of(&self, source: &str, callee: &str) -> Vec<(&'static str, &str)> {
        self.reasons
            .iter()
            .filter(|(from, name, _, _)| from == source && name == callee)
            .map(|(_, _, class, reason)| (*class, reason.as_str()))
            .collect()
    }
}

#[test]
fn self_dot_f_on_a_foreign_type_is_not_the_free_function_but_self_path_f_is() {
    let src = "\
use std::process::Command;
pub fn spawn(c: &mut Command) { c.spawn(); }
pub trait Ext { fn run_ext(&mut self); }
impl Ext for Command {
    fn run_ext(&mut self) { self.spawn(); }
}
pub fn via_path() { self::spawn_here(); }
fn spawn_here() {}
";
    let r = resolve(&[("a.rs", src)]);
    assert!(
        !r.has("a.rs::Command.run_ext", "a.rs::spawn"),
        "self.spawn() on a foreign type bound the free fn: {:?}",
        r.edges
    );
    assert!(
        r.has("a.rs::via_path", "a.rs::spawn_here"),
        "`self::f()` is a module path and still binds: {:?}",
        r.edges
    );
}

#[test]
fn a_method_name_inside_macro_arguments_is_not_a_reference_to_a_free_fn() {
    let src = "\
pub struct Gauge;
impl Gauge { pub fn level(&self) -> u8 { 1 } }
pub fn level() -> u8 { 0 }
pub fn probe(g: &Gauge) { assert_eq!(g.level(), 1); }
";
    let r = resolve(&[("a.rs", src)]);
    assert!(r.has("a.rs::probe", "a.rs::Gauge.level"), "{:?}", r.edges);
    assert!(!r.has("a.rs::probe", "a.rs::level"), "{:?}", r.edges);
}

#[test]
fn a_call_inside_a_closure_in_a_same_name_let_binds_the_outer_item_but_a_captured_local_does_not() {
    let src = "\
fn find(x: u8) -> Option<u8> { Some(x) }
pub fn outer(opt: Option<u8>) -> u8 {
    let (n, find) = (1, opt.and_then(|p| find(p)));
    n + find.unwrap_or(0)
}
pub fn shadowed(opt: Option<u8>) -> u8 {
    let (n, find) = (1, opt.map(|find: fn(u8) -> u8| find(1)));
    n + find.unwrap_or(0)
}
";
    let r = resolve(&[("a.rs", src)]);
    assert!(r.has("a.rs::outer", "a.rs::find"), "{:?}", r.edges);
    assert!(!r.has("a.rs::shadowed", "a.rs::find"), "{:?}", r.edges);
}

#[test]
fn an_inline_module_path_binds_this_files_function_and_a_crate_path_does_not() {
    let src = "\
mod fast { pub fn gated() -> u8 { 3 } }
pub fn spawn() {}
pub fn caller() -> u8 {
    tokio::spawn();
    fast::gated()
}
";
    let r = resolve(&[("a.rs", src)]);
    assert!(r.has("a.rs::caller", "a.rs::gated"), "{:?}", r.edges);
    assert!(
        !r.has("a.rs::caller", "a.rs::spawn"),
        "`tokio::spawn()` is another crate's: {:?}",
        r.edges
    );
}

#[test]
fn a_method_is_found_through_deref_and_a_type_declaring_it_stops_the_walk() {
    let src = "\
use std::ops::Deref;
pub struct Inner;
impl Inner { pub fn only_inner(&self) {} pub fn shared(&self) {} }
pub struct Guard(Inner);
impl Deref for Guard { type Target = Inner; fn deref(&self) -> &Inner { &self.0 } }
impl Guard { pub fn shared(&self) {} }
pub fn use_it(g: Guard) { g.only_inner(); g.shared(); }
";
    let r = resolve(&[("a.rs", src)]);
    assert!(
        r.has("a.rs::use_it", "a.rs::Inner.only_inner"),
        "{:?}",
        r.edges
    );
    assert!(r.has("a.rs::use_it", "a.rs::Guard.shared"), "{:?}", r.edges);
    assert!(
        !r.has("a.rs::use_it", "a.rs::Inner.shared"),
        "{:?}",
        r.edges
    );
}

#[test]
fn closure_and_pattern_receivers_take_the_element_type() {
    let src = "\
pub struct Item { v: i32 }
impl Item { pub fn keep(&self) -> bool { self.v > 0 } pub fn score(&self) -> i32 { self.v } }
pub fn chain(items: &[Item]) -> i32 {
    items.iter().filter(|i| i.keep()).map(|i| i.score()).sum()
}
pub fn some(opt: Option<Item>) -> i32 {
    if let Some(it) = opt { it.score() } else { 0 }
}
pub fn after_map(items: &[Item]) -> usize {
    items.iter().map(|i| i.score()).filter(|n| n.abs() > 1).count()
}
";
    let r = resolve(&[("a.rs", src)]);
    assert!(r.has("a.rs::chain", "a.rs::Item.keep"), "{:?}", r.edges);
    assert!(r.has("a.rs::chain", "a.rs::Item.score"), "{:?}", r.edges);
    assert!(r.has("a.rs::some", "a.rs::Item.score"), "{:?}", r.edges);
}

#[test]
fn a_free_function_value_types_its_receiver_through_question_mark_and_module_paths() {
    let src = "\
pub struct Out;
impl Out { pub fn read(&self) -> u8 { 1 } }
pub fn make() -> Out { Out }
pub fn try_make() -> Result<Out, String> { Ok(Out) }
mod sub { pub fn nested() -> super::Out { super::Out } }
pub fn go() -> Result<u8, String> {
    let a = make().read();
    let b = try_make()?.read();
    let c = sub::nested().read();
    Ok(a + b + c)
}
pub fn not_unwrapped() { let _ = try_make().read(); }
";
    let r = resolve(&[("a.rs", src)]);
    assert!(r.has("a.rs::go", "a.rs::Out.read"), "{:?}", r.edges);
    assert!(
        !r.has("a.rs::not_unwrapped", "a.rs::Out.read"),
        "a Result is not an Out until `?` unwraps it: {:?}",
        r.edges
    );
}

#[test]
fn guard_chains_and_wrapper_constructors_reach_the_wrapped_type() {
    let src = "\
use std::{cell::RefCell, rc::Rc, sync::{Arc, Mutex}};
pub struct Bag { n: u8 }
impl Bag { pub fn push(&mut self) {} }
pub fn go() {
    let rc = Rc::new(RefCell::new(Bag { n: 0 }));
    rc.borrow_mut().push();
    let m = Arc::new(Mutex::new(Bag { n: 0 }));
    m.lock().unwrap().push();
}
";
    let r = resolve(&[("a.rs", src)]);
    assert!(r.has("a.rs::go", "a.rs::Bag.push"), "{:?}", r.edges);
}

#[test]
fn a_literal_receiver_binds_one_extension_method_and_abstains_between_two() {
    let one = "\
pub trait StrExt { fn shout(&self) -> String; }
impl StrExt for str { fn shout(&self) -> String { self.to_uppercase() } }
pub fn go() -> String { \"abc\".shout() }
";
    let r = resolve(&[("a.rs", one)]);
    assert!(r.has("a.rs::go", "a.rs::str.shout"), "{:?}", r.edges);
    let two = "\
pub trait StrExt { fn shout(&self) -> String; }
impl StrExt for str { fn shout(&self) -> String { self.to_uppercase() } }
impl StrExt for String { fn shout(&self) -> String { self.to_uppercase() } }
pub fn go() -> String { \"abc\".shout() }
";
    let r = resolve(&[("a.rs", two)]);
    assert!(
        !r.edges.iter().any(|(from, _, _)| from == "a.rs::go"
            && r.edges
                .iter()
                .any(|(f, t, _)| f == from && t.ends_with(".shout"))),
        "two impls answer a string literal: {:?}",
        r.edges
    );
}

#[test]
fn generate_handler_lists_are_references_by_path() {
    let main = "\
mod commands;
fn main() {
    tauri::Builder::default().invoke_handler(tauri::generate_handler![
        commands::cmd_a,
        #[cfg(debug_assertions)]
        commands::cmd_b,
    ]);
}
";
    let commands = "pub fn cmd_a() {}\nfn cmd_b() {}\n";
    let r = resolve(&[("main.rs", main), ("commands.rs", commands)]);
    assert!(
        r.has("main.rs::main", "commands.rs::cmd_a"),
        "{:?}",
        r.edges
    );
    assert!(
        r.has("main.rs::main", "commands.rs::cmd_b"),
        "{:?}",
        r.edges
    );
}

#[test]
fn a_local_macro_invocation_makes_the_calls_its_rules_make() {
    let src = "\
pub fn emit(m: &str) -> usize { m.len() }
macro_rules! log { ($m:expr) => { $crate::emit($m) }; }
pub fn caller() -> usize { log!(\"x\") }
";
    let r = resolve(&[("src/lib.rs", src)]);
    assert!(
        r.has("src/lib.rs::caller", "src/lib.rs::emit"),
        "{:?}",
        r.edges
    );
}

#[test]
fn implicit_operator_calls_bind_when_the_type_is_stated_and_leave_no_row_otherwise() {
    let src = "\
use std::ops::Add;
#[derive(Clone, Copy)]
pub struct V(pub i32);
impl Add for V { type Output = V; fn add(self, o: V) -> V { V(self.0 + o.0) } }
pub struct Res;
impl Drop for Res { fn drop(&mut self) {} }
pub fn go(a: i32, b: i32) -> i32 {
    let s = V(1) + V(2);
    let _r = Res;
    a + b + s.0
}
";
    let r = resolve(&[("a.rs", src)]);
    assert!(r.has("a.rs::go", "a.rs::V.add"), "{:?}", r.edges);
    assert!(r.has("a.rs::go", "a.rs::Res.drop"), "{:?}", r.edges);
    assert!(
        !r.unresolved
            .iter()
            .any(|(from, callee)| from == "a.rs::go" && matches!(callee.as_str(), "add" | "drop")),
        "an operator candidate that binds nothing must not be recorded: {:?}",
        r.unresolved
    );
}

#[test]
fn inline_module_twins_share_one_identity() {
    let twins = "\
mod alpha { pub fn twin() -> u8 { 1 } }
mod beta { pub fn twin() -> u8 { 2 } }
pub fn go() -> u8 { alpha::twin() }
";
    let r = resolve(&[("a.rs", twins)]);
    // One node stands for both functions (DIVERGENCES: inline-module twins), so
    // the path binds that node; it cannot say which module's function it is.
    assert!(r.has("a.rs::go", "a.rs::twin"), "{:?}", r.edges);
}

#[test]
fn a_question_mark_into_a_declared_error_type_is_a_candidate_from_call_below_the_high_tier() {
    let src = "\
pub struct MyErr;
impl From<std::num::ParseIntError> for MyErr { fn from(_: std::num::ParseIntError) -> Self { MyErr } }
pub fn go(s: &str) -> Result<i32, MyErr> { Ok(s.parse::<i32>()?) }
fn own() -> Result<i32, MyErr> { Ok(1) }
pub fn identity() -> Result<i32, MyErr> { Ok(own()?) }
pub fn in_closure(v: &[&str]) -> Result<Vec<i32>, MyErr> {
    Ok(v.iter().map(|s| -> Result<i32, std::num::ParseIntError> { Ok(s.parse::<i32>()?) }).filter_map(Result::ok).collect())
}
pub fn optional(s: &str) -> Option<i32> { let n = s.parse::<i32>().ok()?; Some(n) }
";
    let r = resolve(&[("a.rs", src)]);
    // The operand's error type is not known, so the conversion is a candidate:
    // an edge a walk follows, never a HIGH claim, since `?` on a value that is
    // already a `MyErr` runs the identity conversion instead.
    let tier = r.tier("a.rs::go", "a.rs::MyErr.from");
    assert!(
        tier.is_some_and(|millis| millis < 900),
        "`?` into Result<_, MyErr> is a below-HIGH candidate call to MyErr::from, got {tier:?}: {:?}",
        r.tiers
    );
    // A same-file function whose own error type is `MyErr` is the identity.
    assert!(
        !r.has("a.rs::identity", "a.rs::MyErr.from"),
        "{:?}",
        r.edges
    );
    // A closure returns its own type, not the function's.
    assert!(
        !r.has("a.rs::in_closure", "a.rs::MyErr.from"),
        "{:?}",
        r.edges
    );
    // `?` on an Option converts nothing.
    assert!(
        !r.has("a.rs::optional", "a.rs::MyErr.from"),
        "{:?}",
        r.edges
    );
    assert!(
        r.class_of("a.rs::identity", "from").is_empty(),
        "a candidate that binds nothing leaves no row: {:?}",
        r.classes
    );
}

#[test]
fn a_blanket_impl_answers_a_receiver_whose_type_declares_no_such_method() {
    let src = "\
use std::fmt::Display;
pub trait Describe { fn describe(&self) -> String; }
impl<T: Display> Describe for T { fn describe(&self) -> String { format!(\"<{}>\", self) } }
pub struct Own;
impl Own { pub fn describe(&self) -> String { String::new() } }
pub struct Plain;
impl std::fmt::Display for Plain { fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { Ok(()) } }
pub fn literal() -> String { 5.describe() }
pub fn typed(p: Plain) -> String { p.describe() }
pub fn own(o: Own) -> String { o.describe() }
";
    let r = resolve(&[("a.rs", src)]);
    assert!(r.has("a.rs::literal", "a.rs::T.describe"), "{:?}", r.edges);
    assert!(r.has("a.rs::typed", "a.rs::T.describe"), "{:?}", r.edges);
    // A type that declares the method itself answers before any blanket impl.
    assert!(r.has("a.rs::own", "a.rs::Own.describe"), "{:?}", r.edges);
    assert!(!r.has("a.rs::own", "a.rs::T.describe"), "{:?}", r.edges);
    // The bound is not checked, so a blanket answer is the only candidate, not
    // a type that names it: HIGH, below the deterministic tier `own` earns.
    assert_eq!(
        r.tier("a.rs::literal", "a.rs::T.describe"),
        Some(900),
        "{:?}",
        r.tiers
    );
    assert_eq!(
        r.tier("a.rs::typed", "a.rs::T.describe"),
        Some(900),
        "{:?}",
        r.tiers
    );
    assert_eq!(
        r.tier("a.rs::own", "a.rs::Own.describe"),
        Some(1000),
        "{:?}",
        r.tiers
    );

    let two = "\
pub trait A { fn shared(&self) -> u8; }
pub trait B { fn shared(&self) -> u8; }
impl<T: Copy> A for T { fn shared(&self) -> u8 { 1 } }
impl<U: Clone> B for U { fn shared(&self) -> u8 { 2 } }
pub fn go() -> u8 { 5.shared() }
";
    let r = resolve(&[("a.rs", two)]);
    assert!(
        !r.edges
            .iter()
            .any(|(from, to, _)| from == "a.rs::go" && to.ends_with(".shared")),
        "two blanket impls answer: {:?}",
        r.edges
    );
}

#[test]
fn a_receiver_whose_known_type_declares_no_such_member_is_an_unresolved_member() {
    let src = "\
pub struct Known;
impl Known { pub fn present(&self) {} }
pub struct Other;
impl Other { pub fn absent(&self) {} }
pub fn go(k: Known) { k.absent(); }
";
    let r = resolve(&[("a.rs", src)]);
    assert_eq!(
        r.class_of("a.rs::go", "absent"),
        vec!["unresolved_member"],
        "{:?}",
        r.classes
    );
}

#[test]
fn a_call_through_a_const_function_pointer_calls_the_function_it_names() {
    let src = "\
pub fn helper() -> u8 { 24 }
mod inner { pub fn nested() -> u8 { 1 } }
pub const FPTR: fn() -> u8 = helper;
pub static SPTR: fn() -> u8 = inner::nested;
pub const CLOSURE: fn() -> u8 = || 3;
pub fn go() -> u8 { FPTR() + SPTR() + CLOSURE() }
";
    let r = resolve(&[("a.rs", src)]);
    assert!(r.has("a.rs::go", "a.rs::FPTR"), "{:?}", r.edges);
    assert!(r.has("a.rs::go", "a.rs::helper"), "{:?}", r.edges);
    assert!(r.has("a.rs::go", "a.rs::nested"), "{:?}", r.edges);
}

#[test]
fn a_macro_rules_definition_is_a_macro_symbol_that_its_invocations_reference() {
    let src = "\
macro_rules! twice { ($e:expr) => { $e + $e }; }
pub fn log() -> u8 { 1 }
pub fn go() -> u8 { twice!(2) }
";
    let ext = extract_file("a.rs", src);
    let twice = ext
        .symbols
        .iter()
        .find(|symbol| symbol.qualified_name == "a.rs::twice")
        .unwrap_or_else(|| panic!("no macro symbol: {:?}", ext.symbols));
    assert_eq!(twice.kind, devmap_extract::model::SymbolKind::Macro);
    assert!(!twice.is_exported, "not `#[macro_export]`");

    let elsewhere = "pub fn other() -> u8 { twice!(3) }\n";
    let r = resolve(&[("a.rs", src), ("c.rs", elsewhere)]);
    assert!(r.has("a.rs::go", "a.rs::twice"), "{:?}", r.edges);
    // Pinned limit (DIVERGENCES): an invocation in a file that does not define
    // the macro is not linked, and leaves no ledger row either.
    assert!(!r.has("c.rs::other", "a.rs::twice"), "{:?}", r.edges);
    assert!(
        r.class_of("c.rs::other", "twice").is_empty(),
        "{:?}",
        r.classes
    );

    // The macro is no call target, and no namesake: `log()` is how a function
    // is called, so a macro `log` neither takes the call nor makes the one
    // function of that name ambiguous.
    let named_like_macro = "\
macro_rules! log { () => { 0 }; }
pub fn go() -> u8 { log() }
";
    let r = resolve(&[("m.rs", named_like_macro), ("a.rs", src)]);
    assert!(!r.has("m.rs::go", "m.rs::log"), "{:?}", r.edges);
    assert!(r.has("m.rs::go", "a.rs::log"), "{:?}", r.edges);
}

#[test]
fn a_non_ascii_self_path_reference_binds_to_module_function() {
    let src = "\
fn 帮助() {}\n\
fn helper() {}\n\
pub fn via_path() {\n\
    let named = self::帮助;\n\
    let ascii = self::helper;\n\
}\n\
";
    let r = resolve(&[("weird/名字.rs", src)]);
    assert!(
        r.edges.iter().any(|(from, to, kind)| {
            kind == "References" && from == "weird/名字.rs::via_path" && to == "weird/名字.rs::帮助"
        }),
        "self::帮助 must resolve to module function: {:?}",
        r.edges
    );
    assert!(
        r.edges.iter().any(|(from, to, kind)| {
            kind == "References"
                && from == "weird/名字.rs::via_path"
                && to == "weird/名字.rs::helper"
        }),
        "self::helper must resolve to module function: {:?}",
        r.edges
    );
}

#[test]
fn matching_and_constructing_prelude_std_and_user_variants_does_not_classify_as_local_binding() {
    let src = "\
use std::cmp::Reverse;

pub enum Ev {
    Ping(u32),
    Pong,
}

pub struct Boxed(pub u32);

pub fn prelude_and_closure(opt: Option<u32>, res: Result<u32, u32>) -> (Option<u32>, Result<u32, u32>) {
    let a = if let Some(v) = opt {
        let f = || Some(v + 1);
        f()
    } else {
        None
    };
    let b = match res {
        Ok(v) => {
            let f = || Ok(v);
            f()
        }
        Err(e) => Err(e),
    };
    (a, b)
}

pub fn reverse_match_and_build(r: Reverse<u32>) -> Reverse<u32> {
    let Reverse(v) = r;
    Reverse(v + 1)
}

pub fn user_variant_and_tuple_struct(ev: Ev, b: Boxed) -> (Ev, Boxed) {
    use Ev::Ping;
    let next_ev = match ev {
        Ping(n) => Ping(n + 1),
        Ev::Pong => Ev::Pong,
    };
    let Boxed(x) = b;
    (next_ev, Boxed(x + 1))
}
";
    let r = resolve(&[("a.rs", src)]);

    for callee in ["Some", "Ok", "Err"] {
        let rows: Vec<_> = r
            .reasons
            .iter()
            .filter(|(from, name, _, _)| {
                from.starts_with("a.rs::prelude_and_closure") && name == callee
            })
            .collect();
        assert!(
            !rows.is_empty(),
            "expected unresolved builtin rows for {callee}: {:?}",
            r.reasons
        );
        for (_, _, class, reason) in rows {
            assert_eq!(
                *class, "builtin",
                "{callee} must classify as builtin, not {class} ({reason})"
            );
            assert!(
                !reason.contains("local binding"),
                "{callee} must not carry a local-binding reason: {reason}"
            );
        }
    }

    let rev_rows = r.rows_of("a.rs::reverse_match_and_build", "Reverse");
    assert!(
        !rev_rows.is_empty(),
        "expected unresolved external row for Reverse: {:?}",
        r.reasons
    );
    for (class, reason) in rev_rows {
        assert_ne!(
            class, "local_binding",
            "Reverse must not classify as local_binding ({reason})"
        );
        assert!(
            !reason.contains("local binding"),
            "Reverse must not carry a local-binding reason: {reason}"
        );
    }

    let ping_rows = r.rows_of("a.rs::user_variant_and_tuple_struct", "Ping");
    for (class, reason) in &ping_rows {
        assert_ne!(
            *class, "local_binding",
            "user enum variant Ping must not classify as local_binding ({reason})"
        );
    }
    assert!(
        r.has("a.rs::user_variant_and_tuple_struct", "a.rs::Boxed"),
        "tuple struct Boxed constructor should resolve to a.rs::Boxed, got edges {:?} unresolved {:?}",
        r.edges,
        r.reasons
    );
}

#[test]
fn closure_captured_local_shadowing_builtin_classifies_consistently_as_local_binding() {
    let src = "\
pub fn shadow_in_closure(items: &[u32]) {
    let Some = |x: u32| x + 1;
    let call_it = || Some(41);
    let _ = call_it();
    let _: Vec<_> = items
        .iter()
        .map(|&v| {
            let Ok = |x: u32| x + 1;
            Ok(v)
        })
        .collect();
    let f = |Err: fn(u32) -> u32| Err(1);
    let _ = f(|x| x);
}
";
    let r = resolve(&[("a.rs", src)]);
    for callee in ["Some", "Ok", "Err"] {
        let rows: Vec<_> = r
            .reasons
            .iter()
            .filter(|(from, name, _, _)| {
                from.starts_with("a.rs::shadow_in_closure") && name == callee
            })
            .collect();
        assert!(
            !rows.is_empty(),
            "expected unresolved row for closure-scoped local `{callee}`: {:?}",
            r.reasons
        );
        for (_, _, class, reason) in rows {
            assert_eq!(
                *class, "local_binding",
                "closure-scoped local `{callee}` must classify as local_binding, not {class} ({reason})"
            );
            assert!(
                reason.contains("local binding"),
                "expected local-binding reason for `{callee}`, got: {reason}"
            );
        }
    }
}

#[test]
fn rust_tuple_struct_self_0_and_indexed_field_calls_resolve() {
    let src = "\
pub struct Inner;
impl Inner {
    pub fn run(&self) {}
}

pub struct Other;
impl Other {
    pub fn ping(&self) {}
}

pub struct Wrapper(pub Inner, pub std::sync::Arc<Other>);
impl Wrapper {
    pub fn forward(&self) {
        self.0.run();
        self.1.ping();
    }
}

pub fn call_via_param(w: &Wrapper) {
    w.0.run();
}
";
    let r = resolve(&[("a.rs", src)]);
    assert!(
        r.has("a.rs::Wrapper.forward", "a.rs::Inner.run"),
        "self.0.run() must resolve to Inner.run, got edges {:?} unresolved {:?}",
        r.edges,
        r.reasons
    );
    assert!(
        r.has("a.rs::Wrapper.forward", "a.rs::Other.ping"),
        "self.1.ping() through Arc must resolve to Other.ping, got edges {:?} unresolved {:?}",
        r.edges,
        r.reasons
    );
    assert!(
        r.has("a.rs::call_via_param", "a.rs::Inner.run"),
        "w.0.run() must resolve to Inner.run, got edges {:?} unresolved {:?}",
        r.edges,
        r.reasons
    );
}

#[test]
fn rust_string_and_numeric_literal_receivers_classify_as_builtin_while_keeping_extension_traits() {
    let src = "\
pub struct Fake;
impl Fake {
    pub fn to_string(&self) {}
    pub fn trim(&self) {}
    pub fn len(&self) -> usize { 0 }
    pub fn checked_add(&self, _n: u32) -> Option<u32> { None }
    pub fn abs(&self) -> f64 { 0.0 }
}

pub trait StrExt {
    fn custom_ext(&self);
}
impl StrExt for str {
    fn custom_ext(&self) {}
}

pub fn check_literals(s: String) {
    let _ = \"hello\".to_string();
    let _ = r#\"raw\"#.trim();
    let _ = b\"bytes\".len();
    let _ = 42u32.checked_add(1);
    let _ = 3.14f64.abs();
    \"hello\".custom_ext();
    s.as_str().custom_ext();
}
";
    let r = resolve(&[("a.rs", src)]);
    for callee in ["to_string", "trim", "len", "checked_add", "abs"] {
        assert_eq!(
            r.class_of("a.rs::check_literals", callee),
            vec!["builtin"],
            "literal receiver call `{callee}` must classify as builtin, got {:?}",
            r.rows_of("a.rs::check_literals", callee)
        );
    }
    assert!(
        r.has("a.rs::check_literals", "a.rs::str.custom_ext"),
        "extension-trait call on string literal must still resolve, got edges {:?} unresolved {:?}",
        r.edges,
        r.reasons
    );
}

#[test]
fn rust_generic_and_lifetime_constructor_and_free_fn_returns_resolve_while_containers_stay_refused()
{
    let sub_rs = "\
pub struct Item;
pub struct Rt;
pub struct App<R>(std::marker::PhantomData<R>);
impl<R> App<R> {
    pub fn run(&self) {}
}
";
    let main_rs = "\
pub struct LineBufferReader<'b, R> {
    _marker: std::marker::PhantomData<(&'b (), R)>,
}
impl<'b, R> LineBufferReader<'b, R> {
    pub fn new() -> LineBufferReader<'b, R> {
        todo!()
    }
    pub fn bstr(&self) -> &[u8] { &[] }
}

pub struct EventLoop<T>(std::marker::PhantomData<T>);
impl EventLoop<()> {
    pub fn new() -> EventLoop<()> { todo!() }
    pub fn run(&self) {}
}

pub struct EventName<S>(std::marker::PhantomData<S>);
impl<S> EventName<S> {
    pub fn new() -> crate::Result<EventName<S>> { todo!() }
    pub fn as_str(&self) -> &str { \"\" }
}

pub struct Harness<'a>(&'a str);
impl<'a> Harness<'a> {
    pub fn query(&self) {}
}
pub fn open_harness<'a>() -> Harness<'a> { todo!() }

pub struct Response<T>(std::marker::PhantomData<T>);
impl<T> Response<T> {
    pub fn status(&self) {}
}
pub fn fetch_response() -> Response<sub::Item> { todo!() }

pub fn mock_app() -> sub::App<sub::Rt> { todo!() }

pub struct Node<'a>(&'a str);
impl<'a> Node<'a> {
    pub fn kind(&self) {}
}
pub fn bounded_parent<'a>() -> Option<Node<'a>> { None }

pub struct Outcome;
impl Outcome {
    pub fn finish(&self) {}
}
pub fn list_outcomes() -> Vec<Outcome> { Vec::new() }
pub fn fallible_outcome() -> Result<Outcome, String> { Err(String::new()) }
pub fn locked_outcome() -> std::sync::Mutex<Outcome> { todo!() }

pub fn exercise() -> Result<(), String> {
    let reader = LineBufferReader::new();
    let _ = reader.bstr();

    let el = EventLoop::new();
    el.run();

    let ev = EventName::new().unwrap();
    let _ = ev.as_str();

    let h = open_harness();
    h.query();

    let resp = fetch_response();
    resp.status();

    let app = mock_app();
    app.run();

    let node = bounded_parent().unwrap();
    node.kind();

    let v = list_outcomes();
    v.finish();

    let res = fallible_outcome();
    res.finish();

    let m = locked_outcome();
    m.finish();

    Ok(())
}
";
    let r = resolve(&[("src/sub.rs", sub_rs), ("src/main.rs", main_rs)]);
    for (target, label) in [
        (
            "src/main.rs::LineBufferReader.bstr",
            "LineBufferReader<'b, R> constructor",
        ),
        ("src/main.rs::EventLoop.run", "EventLoop<()> constructor"),
        (
            "src/main.rs::EventName.as_str",
            "unwrapped crate::Result<EventName<S>> constructor",
        ),
        ("src/main.rs::Harness.query", "Harness<'a> free fn"),
        (
            "src/main.rs::Response.status",
            "Response<sub::Item> free fn",
        ),
        (
            "src/sub.rs::App.run",
            "sub::App<sub::Rt> module-qualified free fn",
        ),
        (
            "src/main.rs::Node.kind",
            "unwrapped Option<Node<'a>> free fn",
        ),
    ] {
        assert!(
            r.has("src/main.rs::exercise", target),
            "{label} must resolve to {target}, got edges {:?} unresolved {:?}",
            r.edges,
            r.reasons
        );
    }
    assert!(
        !r.has("src/main.rs::exercise", "src/main.rs::Outcome.finish"),
        "container wrappers (Vec, un-unwrapped Result, Mutex) must not resolve to Outcome.finish: {:?}",
        r.edges
    );
}

/// A return type written by path names the type at that path. A repository
/// type that only shares its last segment is another type.
#[test]
fn a_path_qualified_return_type_is_not_a_repository_namesake() {
    let lock_rs = "\
pub struct MutexGuard<T>(T);
impl<T> MutexGuard<T> { pub fn len(&self) -> usize { 0 } }
pub struct Response<T>(T);
impl<T> Response<T> {
    pub fn status(&self) {}
    pub fn mk() -> http::Response<u8> { todo!() }
}
pub struct Plain;
impl Plain { pub fn poke(&self) {} }
pub struct App<T>(T);
impl<T> App<T> { pub fn run(&self) {} }
pub struct Holder;
impl Holder {
    pub fn resp(&self) -> http::Response<u8> { todo!() }
    pub fn plain(&self) -> other::Plain { todo!() }
    pub fn app(&self) -> crate::lock::App<u8> { todo!() }
}
";
    let imp_rs = "\
use http::Response;
pub fn imported() -> Response<u8> { todo!() }
";
    let lib_rs = "\
mod lock;
mod imp;
use crate::lock as lk;
use http as h;
use lock::Holder;
use crate::deep::cell::{self};
pub use crate::deep::cell as cellar;
mod deep;
fn guard() -> std::sync::MutexGuard<'static, Vec<u8>> { todo!() }
fn resp() -> http::Response<u8> { todo!() }
fn aliased() -> h::Response<u8> { todo!() }
fn plain() -> other::Plain { todo!() }
fn maybe() -> Option<http::Response<u8>> { None }
fn child() -> lock::App<u8> { todo!() }
fn renamed() -> lk::App<u8> { todo!() }
fn rooted() -> crate::lock::App<u8> { todo!() }
fn handled() -> cell::Pod<u8> { todo!() }
fn reexported() -> crate::cellar::Pod<u8> { todo!() }
pub fn no_guard() { let g = guard(); g.len(); }
pub fn no_resp() { let g = resp(); g.status(); }
pub fn no_aliased() { let g = aliased(); g.status(); }
pub fn no_plain() { let g = plain(); g.poke(); }
pub fn no_maybe() { let g = maybe().unwrap(); g.status(); }
pub fn no_imported() { let g = imp::imported(); g.status(); }
pub fn no_imported_chain() { imp::imported().status(); }
pub fn no_constructor() { use lock::Response; let g = Response::mk(); g.status(); }
pub fn no_method(h: &Holder) { h.resp().status(); }
pub fn no_plain_method(h: &Holder) { h.plain().poke(); }
pub fn ok_child() { let g = child(); g.run(); }
pub fn ok_renamed() { let g = renamed(); g.run(); }
pub fn ok_rooted() { let g = rooted(); g.run(); }
pub fn ok_method(h: &Holder) { h.app().run(); }
pub fn ok_handled() { let g = handled(); g.open(); }
pub fn ok_reexported() { let g = reexported(); g.open(); }
";
    let r = resolve(&[
        ("src/lib.rs", lib_rs),
        ("src/lock.rs", lock_rs),
        ("src/imp.rs", imp_rs),
        ("src/deep/mod.rs", "pub mod cell;\n"),
        (
            "src/deep/cell.rs",
            "pub struct Pod<T>(T);\nimpl<T> Pod<T> { pub fn open(&self) {} }\n",
        ),
    ]);
    for caller in ["ok_handled", "ok_reexported"] {
        assert!(
            r.has(
                &format!("src/lib.rs::{caller}"),
                "src/deep/cell.rs::Pod.open"
            ),
            "{caller} must reach Pod.open: {:?} {:?}",
            r.edges,
            r.reasons
        );
    }
    for caller in ["ok_child", "ok_renamed", "ok_rooted", "ok_method"] {
        assert!(
            r.has(&format!("src/lib.rs::{caller}"), "src/lock.rs::App.run"),
            "{caller} must reach App.run: {:?} {:?}",
            r.edges,
            r.reasons
        );
    }
    let namesakes = [
        "src/lock.rs::MutexGuard.len",
        "src/lock.rs::Response.status",
        "src/lock.rs::Plain.poke",
    ];
    let wrong: Vec<_> = r
        .edges
        .iter()
        .filter(|(_, target, kind)| kind == "Calls" && namesakes.contains(&target.as_str()))
        .collect();
    assert!(wrong.is_empty(), "bound to a namesake: {wrong:?}");
}

/// A crate root whose names a macro may supply still names its own types.
#[test]
fn a_path_through_a_macro_bearing_module_still_reaches_its_type() {
    let lib_rs = "\
mod app;
mod page;
cfg_rt! { pub use app::App; }
pub use http::Page;
fn mk() -> crate::App<u8> { todo!() }
fn mk_page() -> crate::Page<u8> { todo!() }
pub fn go() { let a = mk(); a.run(); }
pub fn go_page() { let p = mk_page(); p.turn(); }
";
    let app_rs = "pub struct App<T>(T);\nimpl<T> App<T> { pub fn run(&self) {} }\n";
    let page_rs = "pub struct Page<T>(T);\nimpl<T> Page<T> { pub fn turn(&self) {} }\n";
    let r = resolve(&[
        ("src/lib.rs", lib_rs),
        ("src/app.rs", app_rs),
        ("src/page.rs", page_rs),
    ]);
    assert!(
        r.has("src/lib.rs::go", "src/app.rs::App.run"),
        "{:?} {:?}",
        r.edges,
        r.reasons
    );
    assert!(
        !r.has("src/lib.rs::go_page", "src/page.rs::Page.turn"),
        "crate::Page is http's: {:?}",
        r.edges
    );
}

/// A crate that declares its own `HashMap` means that one; a file that writes
/// the standard library's does not.
#[test]
fn a_repository_that_declares_a_std_collection_name_keeps_its_edges() {
    for name in ["HashMap", "VecDeque", "BTreeMap", "HashSet", "BTreeSet"] {
        let lib_rs = "\
mod std_user;
pub struct NAME<K, V>(K, V);
impl<K, V> NAME<K, V> {
    pub fn probe_it(&self) {}
    pub fn again(&self) -> NAME<K, V> { todo!() }
}
pub fn go_chain(m: &NAME<u8, u8>) { m.again().probe_it(); }
pub fn mk_opt() -> Option<NAME<u8, u8>> { None }
pub fn go_opt() { let m = mk_opt().unwrap(); m.probe_it(); }
"
        .replace("NAME", name);
        let std_rs = "\
use std::collections::NAME;
pub fn mk_std() -> Option<NAME<u8, u8>> { None }
pub fn go_std() { let m = mk_std().unwrap(); m.probe_it(); }
pub fn mk_path() -> Option<std::collections::NAME<u8, u8>> { None }
pub fn go_path() { let m = mk_path().unwrap(); m.probe_it(); }
"
        .replace("NAME", name);
        let r = resolve(&[("src/lib.rs", &lib_rs), ("src/std_user.rs", &std_rs)]);
        let probe = format!("src/lib.rs::{name}.probe_it");
        for caller in ["go_chain", "go_opt"] {
            assert!(
                r.has(&format!("src/lib.rs::{caller}"), &probe),
                "{name} {caller}: {:?} {:?}",
                r.edges,
                r.reasons
            );
        }
        for caller in ["go_std", "go_path"] {
            assert!(
                !r.has(&format!("src/std_user.rs::{caller}"), &probe),
                "{name} {caller} means the standard library's: {:?}",
                r.edges
            );
        }
    }
}

/// `p.read()` on a raw pointer is the pointer's own `read`.
#[test]
fn a_raw_pointer_return_does_not_lend_its_pointees_methods() {
    let r = resolve(&[(
        "src/lib.rs",
        "\
pub struct Slot<T>(T);
impl<T> Slot<T> {
    pub fn read(&self) {}
    pub fn next(&self) -> *mut Slot<u8> { todo!() }
    pub fn head() -> *mut Slot<u8> { todo!() }
}
pub fn raw() -> *const Slot<u8> { todo!() }
pub fn maybe() -> Option<*mut Slot<u8>> { None }
pub fn by_ref() -> &'static Slot<u8> { todo!() }
pub fn go() { let p = raw(); unsafe { p.read(); } }
pub fn go_maybe() { let p = maybe().unwrap(); unsafe { p.read(); } }
pub fn go_head() { let p = Slot::head(); unsafe { p.read(); } }
pub fn go_next(s: &Slot<u8>) { unsafe { s.next().read(); } }
pub fn ok_ref() { let p = by_ref(); p.read(); }
",
    )]);
    let readers: Vec<&str> = r
        .edges
        .iter()
        .filter(|(_, target, kind)| kind == "Calls" && target == "src/lib.rs::Slot.read")
        .map(|(source, _, _)| source.as_str())
        .collect();
    assert_eq!(readers, ["src/lib.rs::ok_ref"], "{:?}", r.reasons);
}

/// `ziplike::ziplike(1)` and `ziplike(1).step()` have the same receiver text.
/// A generic return type on the function must not hide the module's functions.
#[test]
fn a_module_named_after_a_generic_function_keeps_its_calls() {
    let r = resolve(&[
        (
            "src/lib.rs",
            "\
mod ziplike;
pub mod fut;
pub use ziplike::ziplike;
pub fn go() { ziplike::ziplike(1); }
pub fn go_other() { ziplike::helper(); }
pub fn go_value() { ziplike(1).step(); }
",
        ),
        (
            "src/ziplike.rs",
            "\
pub struct Zip<T>(T);
impl<T> Zip<T> { pub fn step(&self) {} }
pub fn ziplike<T>(t: T) -> Zip<T> { Zip(t) }
pub fn helper() {}
",
        ),
        (
            "src/fut/mod.rs",
            "pub mod join;\npub mod all;\npub use join::join;\n",
        ),
        (
            "src/fut/join.rs",
            "\
pub struct Join<T>(T);
pub fn join<T>(t: T) -> Join<T> { Join(t) }
pub(crate) fn pin_all() {}
",
        ),
        (
            "src/fut/all.rs",
            "use super::join;\npub fn go_all() { join::pin_all(); }\n",
        ),
    ]);
    for (source, target) in [
        ("src/lib.rs::go", "src/ziplike.rs::ziplike"),
        ("src/lib.rs::go_other", "src/ziplike.rs::helper"),
        ("src/lib.rs::go_value", "src/ziplike.rs::Zip.step"),
        ("src/fut/all.rs::go_all", "src/fut/join.rs::pin_all"),
    ] {
        assert!(
            r.has(source, target),
            "{source} -> {target}: {:?} {:?}",
            r.edges,
            r.reasons
        );
    }
}

/// `w::x::Thing` beside an inline `mod w { pub mod x; }` is this crate's type,
/// and a name an inline module re-exports from another crate is not.
#[test]
fn a_return_type_path_through_an_inline_module_reaches_its_type() {
    let r = resolve(&[
        (
            "src/lib.rs",
            "\
mod w { pub mod x; }
mod gen { include!(\"gen_x.rs\"); }
mod out { pub use http::Page; }
pub fn a() -> w::x::Thing<u8> { todo!() }
pub fn go() { let t = a(); t.act(); }
pub fn g() -> gen::Gen { todo!() }
pub fn go_gen() { let t = g(); t.act(); }
pub fn p() -> out::Page<u8> { todo!() }
pub fn no_page() { let t = p(); t.turn(); }
pub fn q() -> crate::out::Page<u8> { todo!() }
pub fn no_rooted_page() { let t = q(); t.turn(); }
",
        ),
        (
            "src/w/x.rs",
            "pub struct Thing<T>(T);\nimpl<T> Thing<T> { pub fn act(&self) {} }\n",
        ),
        (
            "src/gen_x.rs",
            "pub struct Gen;\nimpl Gen { pub fn act(&self) {} }\n",
        ),
        (
            "src/page.rs",
            "pub struct Page<T>(T);\nimpl<T> Page<T> { pub fn turn(&self) {} }\n",
        ),
    ]);
    for (source, target) in [
        ("src/lib.rs::go", "src/w/x.rs::Thing.act"),
        ("src/lib.rs::go_gen", "src/gen_x.rs::Gen.act"),
    ] {
        assert!(
            r.has(source, target),
            "{source} -> {target}: {:?} {:?}",
            r.edges,
            r.reasons
        );
    }
    for source in ["src/lib.rs::no_page", "src/lib.rs::no_rooted_page"] {
        assert!(
            !r.has(source, "src/page.rs::Page.turn"),
            "{source} means http's Page: {:?}",
            r.edges
        );
    }
}
