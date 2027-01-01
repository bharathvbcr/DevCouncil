//! Rust call-result, `.unwrap()`/`.expect()`/`.unwrap_or*()`, and `?`
//! try-operator propagation tests.
//!
//! Verifies:
//! 1. Direct `Result` / `Option` call-results classify as `UnresolvedClass::Builtin`.
//! 2. Other `RUST_PRELUDE_TYPES` call-results (`String`, `Vec`, post-`?` `String`)
//!    classify as `UnresolvedClass::Builtin`.
//! 3. Post-`.unwrap()`, `.expect()`, `.unwrap_or()`, `.unwrap_or_else()`, and
//!    `.unwrap_or_default()` repo-local chains peel `Result<T, E>` / `Option<T>`
//!    and resolve methods/fields on `T`.
//! 4. Single-step and multi-step `?` try-operator chains peel `Result`/`Option`
//!    (including `Self` and `RUST_DEREF_TRANSPARENT` wrappers like `Arc<T>`).
//! 5. Soundness guardrails: `std::` chains with repo-local extension traits stay
//!    fail-open (`UninferredReceiver`), repo-declared types shadowing a prelude
//!    name veto `Builtin`, and `Vec<T>` never implicitly unwraps to `T`.
//! 6. Existing `Weak::upgrade`, lock-guard (`lock().unwrap()`), and single-hop
//!    `f(..)?` behavior continues to pass without regression.

use devmap_extract::extract_file;
use devmap_extract::model::Extraction;
use devmap_resolve::model::{ResolutionResult, UnresolvedClass};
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

fn has_edge(res: &ResolutionResult, target_suffix: &str) -> bool {
    res.edges
        .iter()
        .any(|edge| edge.target_symbol.ends_with(target_suffix))
}

fn unresolved_classes<'a>(
    res: &'a ResolutionResult,
    callee: &str,
    receiver_substr: &str,
) -> Vec<&'a UnresolvedClass> {
    res.unresolved
        .iter()
        .filter(|row| {
            row.callee_name == callee
                && row
                    .receiver
                    .as_deref()
                    .is_some_and(|r| r.contains(receiver_substr))
        })
        .map(|row| &row.class)
        .collect()
}

#[test]
fn direct_result_and_option_call_results_classify_as_builtin() {
    let res = resolve(&[
        (
            "src/store.rs",
            r#"
pub struct MyErr;
pub type Result<T> = std::result::Result<T, MyErr>;

pub struct Store;
impl Store {
    pub fn open(path: &str) -> Result<Self> {
        let _ = path;
        Ok(Store)
    }
}

pub struct Resolver;
pub struct Output;
impl Resolver {
    pub fn resolve_all(&self) -> std::result::Result<Output, MyErr> {
        Ok(Output)
    }
}

pub fn open_for_read(path: &str) -> Result<Store> {
    Store::open(path)
}

pub fn find_item(id: u32) -> Option<Store> {
    let _ = id;
    Some(Store)
}
"#,
        ),
        (
            "src/caller.rs",
            r#"
use crate::store::{find_item, open_for_read, Resolver, Store};

// Declaring `unwrap`, `expect`, `is_some` elsewhere in the Rust corpus ensures
// these misses do not short-circuit at `NoNamesake` and must be classified by
// the call-result prelude rung.
pub struct Decoy;
impl Decoy {
    pub fn unwrap(&self) {}
    pub fn expect(&self, _m: &str) {}
    pub fn is_some(&self) -> bool { false }
}

pub fn drive(resolver: &Resolver) {
    let _a = Store::open("db").unwrap();
    let _b = resolver.resolve_all().unwrap();
    let _c = open_for_read("db").expect("open");
    let _d = find_item(1).is_some();
}
"#,
        ),
    ]);

    for (callee, recv) in [
        ("unwrap", "Store.open"),
        ("unwrap", "resolver.resolve_all"),
        ("expect", "open_for_read"),
        ("is_some", "find_item"),
    ] {
        let classes = unresolved_classes(&res, callee, recv);
        assert!(
            !classes.is_empty(),
            "expected unresolved row for `{recv}.{callee}()`"
        );
        for class in classes {
            assert!(
                matches!(class, UnresolvedClass::Builtin),
                "expected Builtin for `{recv}.{callee}()`, got {class:?}"
            );
        }
    }
}

#[test]
fn other_prelude_call_results_classify_as_builtin() {
    let res = resolve(&[
        (
            "src/helpers.rs",
            r#"
pub struct Item;
pub struct Err;

pub fn get_name() -> String {
    String::new()
}

pub fn collect_items() -> Vec<Item> {
    Vec::new()
}

pub fn git_text() -> Result<String, Err> {
    Ok(String::new())
}
"#,
        ),
        (
            "src/caller.rs",
            r#"
use crate::helpers::{collect_items, get_name, git_text, Err};

pub struct Decoy;
impl Decoy {
    pub fn trim(&self) -> &str { "" }
    pub fn len(&self) -> usize { 0 }
}

pub fn drive() -> Result<(), Err> {
    let _s = get_name().trim();
    let _n = collect_items().len();
    let _g = git_text()?.trim();
    Ok(())
}
"#,
        ),
    ]);

    for (callee, recv) in [
        ("trim", "get_name"),
        ("len", "collect_items"),
        ("trim", "git_text?"),
    ] {
        let classes = unresolved_classes(&res, callee, recv);
        assert!(
            !classes.is_empty(),
            "expected unresolved row for `{recv}.{callee}()`"
        );
        for class in classes {
            assert!(
                matches!(class, UnresolvedClass::Builtin),
                "expected Builtin for `{recv}.{callee}()`, got {class:?}"
            );
        }
    }
}

#[test]
fn post_unwrap_and_expect_repo_local_chains_resolve() {
    let res = resolve(&[
        (
            "src/store.rs",
            r#"
pub struct Err;
pub struct Store;
impl Store {
    pub fn open(path: &str) -> Result<Self, Err> {
        let _ = path;
        Ok(Store)
    }
    pub fn query(&self) -> u32 { 42 }
    pub fn ping(&self) {}
    pub fn pong(&self) {}
    pub fn check(&self) {}
}

pub struct Edge;
pub struct ResolutionOutput {
    pub edges: Vec<Edge>,
}

pub struct Engine;
impl Engine {
    pub fn resolve_all(&self) -> Result<ResolutionOutput, Err> {
        Ok(ResolutionOutput { edges: Vec::new() })
    }
    pub fn store(&self) -> Result<Store, Err> {
        Ok(Store)
    }
    pub fn run_self(&self) {
        self.store().unwrap().check();
    }
}

pub fn find_store() -> Option<Store> {
    Some(Store)
}
"#,
        ),
        (
            "src/caller.rs",
            r#"
use crate::store::{find_store, Engine, Store};

pub struct Decoy;
impl Decoy {
    pub fn len(&self) -> usize { 0 }
    pub fn query(&self) -> u32 { 0 }
    pub fn ping(&self) {}
    pub fn pong(&self) {}
    pub fn check(&self) {}
}

pub fn drive(engine: &Engine, fallback: Store) {
    let _q = Store::open("db").unwrap().query();
    let _n = engine.resolve_all().expect("resolution").edges.len();
    find_store().unwrap_or(fallback).ping();
    find_store().unwrap_or_else(|| Store).pong();
    find_store().unwrap_or_default().query();
}
"#,
        ),
    ]);

    assert!(
        has_edge(&res, "Store.query"),
        "Store::open().unwrap().query() should resolve to Store.query"
    );
    assert!(
        has_edge(&res, "Store.ping"),
        "find_store().unwrap_or(..).ping() should resolve to Store.ping"
    );
    assert!(
        has_edge(&res, "Store.pong"),
        "find_store().unwrap_or_else(..).pong() should resolve to Store.pong"
    );
    assert!(
        has_edge(&res, "Store.check"),
        "self.store().unwrap().check() should resolve to Store.check"
    );
    let len_classes = unresolved_classes(&res, "len", "edges");
    assert!(
        !len_classes.is_empty()
            && len_classes
                .iter()
                .all(|c| matches!(c, UnresolvedClass::Builtin)),
        "engine.resolve_all().expect(..).edges.len() should classify as Builtin, got {len_classes:?}"
    );
}

#[test]
fn single_and_multi_step_try_operator_chains_resolve() {
    let res = resolve(&[
        (
            "src/chain.rs",
            r#"
use std::sync::Arc;

pub struct Err;
pub struct PlainStore;
impl PlainStore {
    pub fn query(&self) -> u32 { 1 }
}

pub struct OpenStore;
impl OpenStore {
    pub fn require_plain(&self) -> Result<PlainStore, Err> {
        Ok(PlainStore)
    }
}

pub fn open_for_read() -> Result<OpenStore, Err> {
    Ok(OpenStore)
}

pub fn get_nested() -> Result<Option<PlainStore>, Err> {
    Ok(Some(PlainStore))
}

pub fn get_arc() -> Result<Arc<PlainStore>, Err> {
    Ok(Arc::new(PlainStore))
}
"#,
        ),
        (
            "src/caller.rs",
            r#"
use crate::chain::{get_arc, get_nested, open_for_read, Err};

pub struct Decoy;
impl Decoy {
    pub fn require_plain(&self) {}
    pub fn query(&self) -> u32 { 0 }
}

pub fn drive() -> Result<(), Err> {
    let _p = open_for_read()?.require_plain()?.query();
    let _n = get_nested()?.unwrap().query();
    let _a = get_arc()?.query();
    Ok(())
}
"#,
        ),
    ]);

    assert!(
        has_edge(&res, "OpenStore.require_plain"),
        "open_for_read()?.require_plain() should resolve to OpenStore.require_plain"
    );
    assert!(
        has_edge(&res, "PlainStore.query"),
        "multi-step `?` and `Arc` unwrap chains should resolve to PlainStore.query"
    );
    let query_edges = res
        .edges
        .iter()
        .filter(|e| e.target_symbol.ends_with("PlainStore.query"))
        .count();
    assert_eq!(
        query_edges, 3,
        "expected all 3 PlainStore.query calls (multi-step ?, nested ? + unwrap, Arc ?) to resolve, got {query_edges}"
    );
}

#[test]
fn negative_std_extension_traits_stay_fail_open_and_shadowed_prelude_vetoes_builtin() {
    let res = resolve(&[
        (
            "ext.rs",
            r#"
pub trait CmdExt {
    fn output_locked(&mut self);
}
impl CmdExt for std::process::Command {
    fn output_locked(&mut self) {}
}

pub trait StrExt {
    fn qualified_by(&self);
}
impl StrExt for String {
    fn qualified_by(&self) {}
}

pub fn drive_std(mut s: String) {
    std::process::Command::new("git")
        .args(["status"])
        .current_dir(".")
        .output_locked();
    std::mem::take(&mut s).qualified_by();
}
"#,
        ),
        (
            "shadow.rs",
            r#"
pub struct Vec;
pub struct String;
pub struct Result;

pub fn make_vec() -> Vec { Vec }
pub fn make_str() -> String { String }
pub fn make_res() -> Result { Result }

pub struct Decoy;
impl Decoy {
    pub fn push(&self) {}
    pub fn trim(&self) {}
    pub fn unwrap(&self) {}
}

pub fn drive_shadow() {
    make_vec().push();
    make_str().trim();
    make_res().unwrap();
}
"#,
        ),
    ]);

    for (callee, recv) in [
        ("output_locked", "Command"),
        ("qualified_by", "std::mem.take"),
    ] {
        let classes = unresolved_classes(&res, callee, recv);
        assert!(
            !classes.is_empty(),
            "expected unresolved row for `{recv}..{callee}()`"
        );
        for class in classes {
            assert!(
                matches!(class, UnresolvedClass::UninferredReceiver),
                "std:: extension trait call `{recv}..{callee}()` must stay fail-open (UninferredReceiver), got {class:?}"
            );
        }
    }

    for (callee, recv) in [
        ("push", "make_vec"),
        ("trim", "make_str"),
        ("unwrap", "make_res"),
    ] {
        let classes = unresolved_classes(&res, callee, recv);
        assert!(
            !classes.is_empty(),
            "expected unresolved row for shadowed `{recv}.{callee}()`"
        );
        for class in classes {
            assert!(
                !matches!(class, UnresolvedClass::Builtin),
                "shadowed prelude type `{recv}.{callee}()` must veto Builtin, got {class:?}"
            );
        }
    }
}

#[test]
fn weak_upgrade_and_lock_guard_chains_do_not_regress() {
    let res = resolve(&[(
        "guards.rs",
        r#"
use std::sync::{Arc, Mutex, Weak};

pub struct Target;
impl Target {
    pub fn ping(&self) {}
    pub fn pong(&self) {}
    pub fn buzz(&self) {}
}

pub fn drive(w: Weak<Target>, m: Mutex<Target>) -> Option<()> {
    w.upgrade()?.ping();
    w.upgrade().unwrap().pong();
    m.lock().unwrap().buzz();
    Some(())
}
"#,
    )]);

    assert!(
        has_edge(&res, "Target.ping"),
        "w.upgrade()?.ping() must still resolve"
    );
    assert!(
        has_edge(&res, "Target.pong"),
        "w.upgrade().unwrap().pong() must still resolve"
    );
    assert!(
        has_edge(&res, "Target.buzz"),
        "m.lock().unwrap().buzz() must still resolve"
    );
}

#[test]
fn local_expect_rebinding_and_method_returned_mutex_unwrap_or_else_resolve() {
    let res = resolve(&[
        (
            "Cargo.toml",
            "[package]\nname = \"p\"\nversion = \"0.1.0\"\n",
        ),
        ("src/lib.rs", "mod display;\nmod driver;\n"),
        (
            "src/display.rs",
            r#"
pub struct BuildDisplay;
impl BuildDisplay {
    pub fn diagnostic(&self) {}
}

pub struct BuildProgress {
    pub display: BuildDisplay,
}

pub struct PoolInner;
impl PoolInner {
    pub fn query_method(&self) -> u32 { 1 }
    pub fn query_field(&self) -> u32 { 2 }
}

pub struct Decoy;
impl Decoy {
    pub fn diagnostic(&self) {}
    pub fn query_method(&self) -> u32 { 0 }
    pub fn query_field(&self) -> u32 { 0 }
}
"#,
        ),
        (
            "src/driver.rs",
            r#"
use std::sync::Mutex;
use crate::display::{BuildProgress, PoolInner};

pub struct App {
    pub pool_field: Mutex<PoolInner>,
}

impl App {
    pub fn pool(&self) -> &Mutex<PoolInner> {
        &self.pool_field
    }

    pub fn run(&self, progress: Option<&BuildProgress>, fallback: &BuildProgress) {
        let progress = progress.expect("main supplies a build reporter");
        progress.display.diagnostic();
        let recovered = Some(fallback).unwrap_or_else(|| fallback);
        let _ = recovered;
        let _a = self.pool().lock().unwrap_or_else(|e| e.into_inner()).query_method();
        let _b = self.pool_field.lock().unwrap_or_else(|e| e.into_inner()).query_field();
    }
}
"#,
        ),
    ]);

    let call_edges: Vec<&str> = res
        .edges
        .iter()
        .filter(|e| {
            e.edge_kind == devmap_extract::model::EdgeKind::Calls
                && e.source_file == "src/driver.rs"
        })
        .map(|e| e.target_symbol.as_str())
        .collect();
    assert!(
        call_edges.iter().any(|s| s.ends_with("BuildDisplay.diagnostic")),
        "rebound `let progress = progress.expect(..); progress.display.diagnostic()` should resolve, got {call_edges:?}"
    );
    assert!(
        call_edges.iter().any(|s| s.ends_with("PoolInner.query_method")),
        "method-returned Mutex unwrap_or_else chain should resolve to PoolInner.query_method, got {call_edges:?}"
    );
    assert!(
        call_edges.iter().any(|s| s.ends_with("PoolInner.query_field")),
        "field-rooted Mutex unwrap_or_else chain should resolve to PoolInner.query_field, got {call_edges:?}"
    );
}
