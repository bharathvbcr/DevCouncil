//! A Rust local typed by a type its own file declares dispatches to that file's
//! method, even when other files declare a type of the same name.
//!
//! `type_methods` is keyed by the *bare* type name, so `Repo.zzwrite` declared
//! in two files is two hits and `receiver_type_method` refused both: the Go
//! package-block rule was the only namesake arm, and Rust had none. That left
//! every test module that builds its own `struct Repo` / `Harness` / `Fixture`
//! beside its own `impl` without a single caller edge whenever any other file
//! used the same name.
//!
//! Rust settles it the way Go does, and more strictly: a module cannot both
//! declare `Repo` and import another `Repo` (E0255), so a bare `Repo` written in
//! a file that declares one is that file's. The arm is deliberately narrow:
//!
//! * the type is declared in the call's own file,
//! * the method hit is in that same file (an `impl Repo` in another module does
//!   not count),
//! * the type was written **unqualified** in the binding (`other::Repo::new()`
//!   names another module's `Repo` even where this file declares its own).

use devmap_extract::extract_file;
use devmap_extract::model::Extraction;
use devmap_resolve::model::{
    Resolution, ResolutionKind, ResolutionResult, ResolvedEdge, UnresolvedClass,
};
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

fn write_calls<'a>(result: &'a ResolutionResult, source: &str) -> Vec<&'a ResolvedEdge> {
    result
        .edges
        .iter()
        .filter(|edge| {
            edge.source_symbol == source
                && format!("{:?}", edge.edge_kind) == "Calls"
                && edge.target_symbol.ends_with("Repo.zzwrite")
        })
        .collect()
}

fn unresolved_write(result: &ResolutionResult, source: &str) -> Vec<UnresolvedClass> {
    result
        .unresolved
        .iter()
        .filter(|row| row.source_symbol == source && row.callee_name == "zzwrite")
        .map(|row| row.class.clone())
        .collect()
}

const REPO_A: &str = "\
pub struct Repo;
impl Repo {
    pub fn new() -> Self { Repo }
    pub fn zzwrite(&self) {}
}
pub fn t_a() {
    let r = Repo::new();
    r.zzwrite();
}
";

const REPO_B: &str = "\
pub struct Repo;
impl Repo {
    pub fn new() -> Self { Repo }
    pub fn zzwrite(&self) {}
}
pub fn t_b() {
    let r = Repo::new();
    r.zzwrite();
}
";

#[test]
fn each_file_with_its_own_repo_binds_its_own_method() {
    let result = resolve(&[("src/a.rs", REPO_A), ("src/b.rs", REPO_B)]);
    let a = write_calls(&result, "src/a.rs::t_a");
    let b = write_calls(&result, "src/b.rs::t_b");
    assert_eq!(a.len(), 1, "a: {a:?} / unresolved {:?}", result.unresolved);
    assert_eq!(a[0].target_symbol, "src/a.rs::Repo.zzwrite");
    assert_eq!(
        a[0].resolution.as_deref().map(Resolution::kind),
        Some(ResolutionKind::ReceiverType)
    );
    assert_eq!(b.len(), 1, "b: {b:?}");
    assert_eq!(b[0].target_symbol, "src/b.rs::Repo.zzwrite");
}

#[test]
fn a_file_that_declares_no_repo_stays_unresolved() {
    let outsider = "\
pub fn t_c() {
    let r = Repo::new();
    r.zzwrite();
}
";
    let result = resolve(&[
        ("src/a.rs", REPO_A),
        ("src/b.rs", REPO_B),
        ("src/c.rs", outsider),
    ]);
    assert!(write_calls(&result, "src/c.rs::t_c").is_empty());
    assert_eq!(
        unresolved_write(&result, "src/c.rs::t_c"),
        vec![UnresolvedClass::UninferredReceiver]
    );
}

#[test]
fn a_repo_whose_method_is_declared_only_in_another_files_impl_stays_unresolved() {
    // d.rs declares `Repo` but not `zzwrite`; the two hits are a.rs's and b.rs's.
    let declares_only = "\
pub struct Repo;
pub fn t_d() {
    let r = Repo::new();
    r.zzwrite();
}
";
    let result = resolve(&[
        ("src/a.rs", REPO_A),
        ("src/b.rs", REPO_B),
        ("src/d.rs", declares_only),
    ]);
    assert!(
        write_calls(&result, "src/d.rs::t_d").is_empty(),
        "{:?}",
        write_calls(&result, "src/d.rs::t_d")
    );
}

#[test]
fn a_qualified_constructor_names_another_modules_repo() {
    // `other::Repo::new()` is not this file's `Repo`, even though this file
    // declares one with the same method.
    let qualified = "\
pub struct Repo;
impl Repo {
    pub fn zzwrite(&self) {}
}
pub fn t_q() {
    let r = other::Repo::new();
    r.zzwrite();
}
pub fn t_q2(r: &other::Repo) {
    r.zzwrite();
}
";
    let result = resolve(&[
        ("src/a.rs", REPO_A),
        ("src/b.rs", REPO_B),
        ("src/q.rs", qualified),
    ]);
    for source in ["src/q.rs::t_q", "src/q.rs::t_q2"] {
        assert!(
            write_calls(&result, source).is_empty(),
            "{source}: {:?}",
            write_calls(&result, source)
        );
    }
}

#[test]
fn a_bare_constructor_other_than_new_and_a_bare_parameter_type_both_bind() {
    let ctor = "\
pub struct Repo;
impl Repo {
    pub fn init() -> Self { Repo }
    pub fn zzwrite(&self) {}
}
pub fn t_i() {
    let r = Repo::init();
    r.zzwrite();
}
pub fn t_p(r: &Repo) {
    r.zzwrite();
}
";
    let result = resolve(&[("src/i.rs", ctor), ("src/b.rs", REPO_B)]);
    for source in ["src/i.rs::t_i", "src/i.rs::t_p"] {
        let edges = write_calls(&result, source);
        assert_eq!(edges.len(), 1, "{source}: {edges:?}");
        assert_eq!(edges[0].target_symbol, "src/i.rs::Repo.zzwrite");
    }
}

#[test]
fn a_cfg_duplicated_repo_in_one_file_still_binds_that_files_method() {
    // The later cfg copy is suffixed. Resolution still targets the unsuffixed
    // `Repo.zzwrite`, so the file has one answer; the namesake in b.rs is not it.
    let dup = "\
#[cfg(unix)]
pub struct Repo;
#[cfg(unix)]
impl Repo {
    pub fn new() -> Self { Repo }
    pub fn zzwrite(&self) {}
}
#[cfg(not(unix))]
pub struct Repo;
#[cfg(not(unix))]
impl Repo {
    pub fn new() -> Self { Repo }
    pub fn zzwrite(&self) {}
}
pub fn t_e() {
    let r = Repo::new();
    r.zzwrite();
}
";
    let result = resolve(&[("src/e.rs", dup), ("src/b.rs", REPO_B)]);
    let e = write_calls(&result, "src/e.rs::t_e");
    assert!(
        e.iter()
            .all(|edge| edge.target_symbol == "src/e.rs::Repo.zzwrite")
            && !e.is_empty(),
        "{e:?}"
    );
}

#[test]
fn two_repos_in_one_file_in_different_modules_abstain() {
    let nested = "\
mod left {
    pub struct Repo;
    impl Repo {
        pub fn new() -> Self { Repo }
        pub fn zzwrite(&self) {}
    }
}
mod right {
    pub struct Repo;
    impl Repo {
        pub fn new() -> Self { Repo }
        pub fn zzwrite(&self) {}
    }
}
pub fn t_n() {
    let r = Repo::new();
    r.zzwrite();
}
";
    let result = resolve(&[("src/n.rs", nested), ("src/b.rs", REPO_B)]);
    let n: Vec<_> = write_calls(&result, "src/n.rs::t_n")
        .into_iter()
        .map(|edge| edge.target_symbol.clone())
        .collect();
    assert!(n.is_empty(), "{n:?}");
}

#[test]
fn split_file_impl_use_super_resolves_self_field_and_bare_self_across_colliding_crates() {
    let result = resolve(&[
        (
            "crate_a/src/lib.rs",
            "\
mod state;
pub struct Engine;
impl Engine {
    pub fn tick(&self) {}
}
pub struct Dummy;
impl Dummy {
    pub fn tick(&self) {}
}
pub struct State {
    pub engine: Engine,
}
impl State {
    pub fn helper(&self) {}
}
",
        ),
        (
            "crate_a/src/state.rs",
            "\
use super::*;
mod actions;
mod direct;
",
        ),
        (
            "crate_a/src/state/actions.rs",
            "\
use super::*;
impl State {
    pub fn run(&self) {
        self.engine.tick();
        self.helper();
    }
}
impl crate::State {
    pub fn run_qualified(&self) {
        self.engine.tick();
    }
}
",
        ),
        (
            "crate_a/src/state/direct.rs",
            "\
impl crate::State {
    pub fn run_direct(&self) {
        self.engine.tick();
    }
}
",
        ),
        ("crate_b/src/lib.rs", "mod state;\n"),
        (
            "crate_b/src/state.rs",
            "\
pub struct Other;
impl Other {
    pub fn tick(&self) {}
}
pub struct State {
    pub engine: Other,
}
impl State {
    pub fn helper(&self) {}
}
",
        ),
    ]);

    let has_edge = |from: &str, to: &str| {
        result
            .edges
            .iter()
            .any(|e| e.source_symbol == from && e.target_symbol == to)
    };
    assert!(
        has_edge(
            "crate_a/src/state/actions.rs::State.run",
            "crate_a/src/lib.rs::Engine.tick"
        ),
        "self.engine.tick() in split-file impl must resolve to crate_a's Engine.tick despite crate_b::State collision; edges={:?} unresolved={:?}",
        result
            .edges
            .iter()
            .filter(|e| e.source_symbol.contains("actions.rs"))
            .map(|e| (&e.source_symbol, &e.target_symbol))
            .collect::<Vec<_>>(),
        result.unresolved
    );
    assert!(
        has_edge(
            "crate_a/src/state/actions.rs::State.run",
            "crate_a/src/lib.rs::State.helper"
        ),
        "self.helper() in split-file impl must resolve to crate_a's State.helper despite crate_b::State collision; edges={:?} unresolved={:?}",
        result
            .edges
            .iter()
            .filter(|e| e.source_symbol.contains("actions.rs"))
            .map(|e| (&e.source_symbol, &e.target_symbol))
            .collect::<Vec<_>>(),
        result.unresolved
    );
    assert!(
        has_edge(
            "crate_a/src/state/direct.rs::crate::State.run_direct",
            "crate_a/src/lib.rs::Engine.tick"
        ),
        "self.engine.tick() in split-file impl without explicit use must resolve to crate_a's Engine.tick despite crate_b::State collision; edges={:?} unresolved={:?}",
        result
            .edges
            .iter()
            .filter(|e| e.source_symbol.contains("direct.rs"))
            .map(|e| (&e.source_symbol, &e.target_symbol))
            .collect::<Vec<_>>(),
        result.unresolved
    );
}

#[test]
fn two_colliding_structs_in_same_crate_without_parent_or_import_abstain() {
    let result = resolve(&[
        (
            "crate_a/src/lib.rs",
            "mod left;\nmod right;\nmod consumer;\n",
        ),
        (
            "crate_a/src/left.rs",
            "\
pub struct EngineA;
impl EngineA {
    pub fn tick(&self) {}
}
pub struct State {
    pub engine: EngineA,
}
",
        ),
        (
            "crate_a/src/right.rs",
            "\
pub struct EngineB;
impl EngineB {
    pub fn tick(&self) {}
}
pub struct State {
    pub engine: EngineB,
}
",
        ),
        (
            "crate_a/src/consumer.rs",
            "\
impl State {
    pub fn run(&self) {
        self.engine.tick();
    }
}
",
        ),
    ]);

    let tick_edges: Vec<_> = result
        .edges
        .iter()
        .filter(|e| {
            e.source_symbol == "crate_a/src/consumer.rs::State.run"
                && e.target_symbol.ends_with(".tick")
        })
        .collect();
    assert!(
        tick_edges.is_empty(),
        "ambiguous same-crate State declarations must abstain, got {tick_edges:?}"
    );
}

#[test]
fn tuple_destructured_let_bindings_project_callee_return_types_and_chains() {
    let source = "\
pub struct Store;
impl Store {
    pub fn enqueue_pending_paths(&self) {}
}

pub struct Daemon {
    pub store: Store,
}
impl Daemon {
    pub fn drain_pending_batch(&self) -> Result<usize, ()> { Ok(1) }
    pub fn make_pair() -> (usize, Self) { (0, Daemon { store: Store }) }
    pub fn self_tuple_destructuring() {
        let (_idx, daemon) = Self::make_pair();
        daemon.store.enqueue_pending_paths();
        let _ = daemon.drain_pending_batch();
    }
}

fn budget_refused_daemon(_tag: &str) -> (std::path::PathBuf, Daemon) {
    (std::path::PathBuf::new(), Daemon { store: Store })
}

fn fallible_daemon() -> Result<(std::path::PathBuf, Daemon), ()> {
    Ok((std::path::PathBuf::new(), Daemon { store: Store }))
}

fn option_daemon() -> Option<(usize, Daemon)> {
    Some((1, Daemon { store: Store }))
}

pub fn direct_tuple_destructuring() {
    let (_root, daemon) = budget_refused_daemon(\"refusal-batch\");
    daemon.store.enqueue_pending_paths();
    let _ = daemon.drain_pending_batch();
}

pub fn unwrapped_result_tuple_destructuring() -> Result<(), ()> {
    let (_, mut daemon) = fallible_daemon()?;
    daemon.store.enqueue_pending_paths();
    let _ = daemon.drain_pending_batch();
    Ok(())
}

pub fn unwrapped_option_and_mut_wildcard_destructuring() {
    let (_, _daemon) = option_daemon().unwrap();
    let _ = _daemon.drain_pending_batch();
}

pub fn associated_function_tuple_destructuring() {
    let (mut _idx, daemon) = Daemon::make_pair();
    let _ = daemon.drain_pending_batch();
}

pub fn explicit_tuple_type_annotation() {
    let (mut _root, daemon): (usize, Daemon) = opaque_value();
    daemon.store.enqueue_pending_paths();
    let _ = daemon.drain_pending_batch();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn helper_in_mod_tests(_tag: &str) -> (std::path::PathBuf, Daemon) {
        (std::path::PathBuf::new(), Daemon { store: Store })
    }

    #[test]
    fn inside_mod_tests_tuple_destructuring() {
        let (_root, daemon) = helper_in_mod_tests(\"refusal-batch\");
        daemon.store.enqueue_pending_paths();
        let _ = daemon.drain_pending_batch();
    }
}
";
    let result = resolve(&[("src/daemon.rs", source)]);
    let has_edge = |from: &str, to: &str| {
        result
            .edges
            .iter()
            .any(|e| e.source_symbol == from && e.target_symbol == to)
    };

    for caller in [
        "src/daemon.rs::direct_tuple_destructuring",
        "src/daemon.rs::unwrapped_result_tuple_destructuring",
        "src/daemon.rs::explicit_tuple_type_annotation",
        "src/daemon.rs::inside_mod_tests_tuple_destructuring",
        "src/daemon.rs::Daemon.self_tuple_destructuring",
    ] {
        assert!(
            has_edge(caller, "src/daemon.rs::Store.enqueue_pending_paths"),
            "{caller} should resolve daemon.store.enqueue_pending_paths; unresolved={:?}",
            result.unresolved
        );
        assert!(
            has_edge(caller, "src/daemon.rs::Daemon.drain_pending_batch"),
            "{caller} should resolve daemon.drain_pending_batch; unresolved={:?}",
            result.unresolved
        );
    }

    for caller in [
        "src/daemon.rs::unwrapped_option_and_mut_wildcard_destructuring",
        "src/daemon.rs::associated_function_tuple_destructuring",
    ] {
        assert!(
            has_edge(caller, "src/daemon.rs::Daemon.drain_pending_batch"),
            "{caller} should resolve daemon.drain_pending_batch; unresolved={:?}",
            result.unresolved
        );
    }
}

#[test]
fn tuple_destructured_fallbacks_and_edge_cases_safely_abstain() {
    let source = "\
pub struct Daemon;
impl Daemon {
    pub fn drain_pending_batch(&self) {}
}

type OpaquePair = (usize, Daemon);

fn returns_non_tuple() -> Daemon { Daemon }
fn returns_result_tuple() -> Result<(usize, Daemon), ()> { Ok((0, Daemon)) }
fn returns_opaque_alias() -> OpaquePair { (0, Daemon) }
fn returns_nested_tuple() -> ((usize, Daemon), Daemon) { ((0, Daemon), Daemon) }
fn returns_short_tuple() -> (usize,) { (0,) }
fn returns_pair() -> (usize, Daemon) { (0, Daemon) }

pub fn ununwrapped_result_abstains(daemon: Daemon) {
    let (_a, daemon) = returns_result_tuple();
    daemon.drain_pending_batch();
}

pub fn non_tuple_return_abstains(daemon: Daemon) {
    let (_a, daemon) = returns_non_tuple();
    daemon.drain_pending_batch();
}

pub fn opaque_alias_abstains(daemon: Daemon) {
    let (_a, daemon) = returns_opaque_alias();
    daemon.drain_pending_batch();
}

pub fn nested_tuple_pattern_abstains_for_inner_binding(daemon: Daemon) {
    let ((_a, daemon), _outer) = returns_nested_tuple();
    daemon.drain_pending_batch();
}

pub fn out_of_bounds_tuple_slot_abstains(daemon: Daemon) {
    let (_a, daemon) = returns_short_tuple();
    daemon.drain_pending_batch();
}

pub fn out_of_bounds_explicit_annotation_abstains(daemon: Daemon) {
    let (_a, daemon): (usize,) = opaque_value();
    daemon.drain_pending_batch();
}

pub fn local_shadowing_callee_abstains() {
    let returns_pair = || (0usize, 1usize);
    let (_a, daemon) = returns_pair();
    daemon.drain_pending_batch();
}
";
    let result = resolve(&[("src/fallback.rs", source)]);
    for caller in [
        "src/fallback.rs::ununwrapped_result_abstains",
        "src/fallback.rs::non_tuple_return_abstains",
        "src/fallback.rs::opaque_alias_abstains",
        "src/fallback.rs::nested_tuple_pattern_abstains_for_inner_binding",
        "src/fallback.rs::out_of_bounds_tuple_slot_abstains",
        "src/fallback.rs::out_of_bounds_explicit_annotation_abstains",
        "src/fallback.rs::local_shadowing_callee_abstains",
    ] {
        let hits: Vec<_> = result
            .edges
            .iter()
            .filter(|e| {
                e.source_symbol == caller
                    && e.target_symbol == "src/fallback.rs::Daemon.drain_pending_batch"
            })
            .collect();
        assert!(
            hits.is_empty(),
            "{caller} must abstain (and shadow outer parameter), got {hits:?}"
        );
    }
}
